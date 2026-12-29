#!/usr/bin/env python3
"""Example 3: Guarded Repo Bugfix (Secret Redaction + Inline Approval + Closeout Check).

Zero API key required — runs offline against a real `./target/release/openharness serve`
and the zero-dependency Python SDK (`sdk/python/openharness.py`):

1. Seeds a temporary Python project with:
   - `.env` blocked directly at the `WorkspaceBoundary` credential guard (`sensitive_file_denied`)
   - `config.toml` containing accidentally hardcoded fake OpenAI & GitHub tokens (scrubbed
     to `[REDACTED:API_KEY]` and `[REDACTED:GITHUB_TOKEN]` before reaching the LLM)
   - `pricing.py` containing an off-by-one `>` vs `>=` tier discount bug
   - `test_pricing.py` unit test suite that initially fails
2. Runs `OpenHarnessClient.run_with_approval(..., preset="guarded-fix")` with
   `required_commands=["python3 -m unittest test_pricing.py"]`:
   - `read` on `.env` and `pricing.py` runs automatically; `.env` secrets arrive at
     the model scrubbed as `[REDACTED:API_KEY]` and `[REDACTED:GITHUB_TOKEN]`
   - `write` on `pricing.py` pauses the turn (`turn/approval_requested`) and resumes
     after `on_approval` approves the patch
   - Premature stop before running tests is intercepted by `ExecutionGuard` closeout
   - `bash` test verification pauses for approval, executes `unittest`, and completes
     the turn with `closeout_status == "complete"`

Usage:
    python3 examples/03_guarded_repo_bugfix.py
"""

from __future__ import annotations

import http.server
import json
import os
from pathlib import Path
import shutil
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[1]
SDK_PATH = REPO_ROOT / "sdk" / "python"
if str(SDK_PATH) not in sys.path:
    sys.path.insert(0, str(SDK_PATH))

from openharness import OpenHarnessClient  # noqa: E402

FAKE_OPENAI_KEY = "sk-proj-" + "DemoFakeSecretKey1234567890AbCdEfGh"
FAKE_GH_TOKEN = "ghp_" + "DemoFakeGitHubToken1234567890AbCdEf"

BUGGY_PRICING_PY = """\
def apply_tier_discount(order_cents: int) -> int:
    \"\"\"Applies a 10% discount on orders of $100.00 (10_000 cents) or more.\"\"\"
    if order_cents > 10_000:  # BUG: off-by-one excludes exact 10_000 threshold
        return int(order_cents * 0.9)
    return order_cents
"""

FIXED_PRICING_PY = """\
def apply_tier_discount(order_cents: int) -> int:
    \"\"\"Applies a 10% discount on orders of $100.00 (10_000 cents) or more.\"\"\"
    if order_cents >= 10_000:
        return int(order_cents * 0.9)
    return order_cents
"""

TEST_PRICING_PY = """\
import unittest
from pricing import apply_tier_discount


class PricingTierTests(unittest.TestCase):
    def test_below_threshold_unchanged(self) -> None:
        self.assertEqual(apply_tier_discount(9_999), 9_999)

    def test_exact_hundred_dollar_boundary_discounted(self) -> None:
        self.assertEqual(apply_tier_discount(10_000), 9_000)

    def test_above_threshold_discounted(self) -> None:
        self.assertEqual(apply_tier_discount(20_000), 18_000)


if __name__ == "__main__":
    unittest.main()
"""


class _ThreadingTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True


class GuardedBugfixMockLLM(http.server.BaseHTTPRequestHandler):
    step = 0
    saw_env_boundary_block = False
    saw_redacted_api_key = False
    saw_redacted_github_token = False
    saw_raw_secret = False
    saw_closeout_steering = False

    def log_message(self, format: str, *args: object) -> None:
        return

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length", "0"))
        raw_body = self.rfile.read(length).decode("utf-8")
        if FAKE_OPENAI_KEY in raw_body or FAKE_GH_TOKEN in raw_body:
            GuardedBugfixMockLLM.saw_raw_secret = True
        if "sensitive_file_denied" in raw_body:
            GuardedBugfixMockLLM.saw_env_boundary_block = True
        if "[REDACTED:API_KEY]" in raw_body:
            GuardedBugfixMockLLM.saw_redacted_api_key = True
        if "[REDACTED:GITHUB_TOKEN]" in raw_body:
            GuardedBugfixMockLLM.saw_redacted_github_token = True
        if "[CLOSEOUT CHECK]" in raw_body:
            GuardedBugfixMockLLM.saw_closeout_steering = True

        GuardedBugfixMockLLM.step += 1
        step = GuardedBugfixMockLLM.step

        if step == 1:
            # Auto-allowed read-only inspection of .env, config.toml, and pricing.py
            payload = self._tool_response(
                step,
                [
                    ("call_read_env", "read", {"file_path": ".env"}),
                    ("call_read_cfg", "read", {"file_path": "config.toml"}),
                    ("call_read_src", "read", {"file_path": "pricing.py"}),
                ],
            )
        elif step == 2:
            # Mutating write -> pauses on `turn/approval_requested` under `plan_only`
            payload = self._tool_response(
                step,
                [
                    (
                        "call_write_fix",
                        "write",
                        {"file_path": "pricing.py", "content": FIXED_PRICING_PY},
                    )
                ],
            )
        elif step == 3:
            # Attempt premature stop before running required verification tests
            payload = self._text_response(
                step, "Patched pricing.py to use >= 10_000."
            )
        elif step == 4:
            # ExecutionGuard closeout check steers model to run required test command
            payload = self._tool_response(
                step,
                [
                    (
                        "call_run_tests",
                        "bash",
                        {"command": "python3 -m unittest test_pricing.py -v"},
                    )
                ],
            )
        else:
            payload = self._text_response(
                step,
                "Fixed the >= 10_000 boundary bug in pricing.py and verified all 3 unit tests pass.",
            )

        body = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    @staticmethod
    def _tool_response(
        step: int, calls: list[tuple[str, str, dict[str, Any]]]
    ) -> dict[str, Any]:
        return {
            "id": f"chatcmpl-bugfix-{step}",
            "choices": [
                {
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            {
                                "id": cid,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": json.dumps(args),
                                },
                            }
                            for cid, name, args in calls
                        ],
                    },
                }
            ],
            "usage": {"prompt_tokens": 48, "completion_tokens": 20},
        }

    @staticmethod
    def _text_response(step: int, text: str) -> dict[str, Any]:
        return {
            "id": f"chatcmpl-bugfix-{step}",
            "choices": [
                {
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": text},
                }
            ],
            "usage": {"prompt_tokens": 64, "completion_tokens": 18},
        }


def _find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _resolve_binary() -> Path:
    env_bin = os.environ.get("OPENHARNESS_BIN")
    if env_bin and Path(env_bin).is_file():
        return Path(env_bin)
    for candidate in (
        REPO_ROOT / "target" / "release" / "openharness",
        REPO_ROOT / "target" / "debug" / "openharness",
    ):
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(
        "openharness binary not found; build it first with `cargo build --release --bin openharness`"
    )


def main() -> None:
    mock_server = _ThreadingTCPServer(("127.0.0.1", 0), GuardedBugfixMockLLM)
    mock_port = int(mock_server.server_address[1])
    threading.Thread(target=mock_server.serve_forever, daemon=True).start()

    tmpdir = tempfile.mkdtemp(prefix="openharness-ex3-bugfix-")
    workspace = Path(tmpdir)
    (workspace / ".env").write_text(
        f"APP_ENV=staging\nOPENAI_API_KEY={FAKE_OPENAI_KEY}\n",
        encoding="utf-8",
    )
    (workspace / "config.toml").write_text(
        f'[billing]\ncurrency = "USD"\nfallback_api_key = "{FAKE_OPENAI_KEY}"\ndeploy_token = "{FAKE_GH_TOKEN}"\n',
        encoding="utf-8",
    )
    (workspace / "pricing.py").write_text(BUGGY_PRICING_PY, encoding="utf-8")
    (workspace / "test_pricing.py").write_text(TEST_PRICING_PY, encoding="utf-8")

    bin_path = _resolve_binary()
    sidecar_port = _find_free_port()
    base_url = f"http://127.0.0.1:{sidecar_port}"
    proc = subprocess.Popen(
        [
            str(bin_path),
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            str(sidecar_port),
            "--workspace",
            tmpdir,
            "--permission",
            "plan_only",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

    try:
        client = OpenHarnessClient(base_url)
        for _ in range(100):
            try:
                if client.health().get("ok"):
                    break
            except Exception:
                time.sleep(0.05)

        print(f"1) Sidecar ready at {base_url} (workspace={workspace.name})")
        approved_tools: list[str] = []

        def approve_guarded_actions(req: dict[str, Any]) -> bool:
            tool = req["tool_name"]
            pattern = req["pattern"]
            approved_tools.append(tool)
            print(f"   [Approval Gate] approving tool={tool!r} target={pattern!r}")
            return tool in {"write", "bash"}

        # 5-line host integration with preset="guarded-fix" + required_commands
        turn = client.run_with_approval(
            "Inspect config and fix the $100 boundary bug in pricing.py, then run unit tests.",
            preset="guarded-fix",
            required_commands=["python3 -m unittest test_pricing.py"],
            on_approval=approve_guarded_actions,
            provider="openai",
            model="demo-bugfix-model",
            base_url=f"http://127.0.0.1:{mock_port}",
            wire_api="chat_completions",
        )

        print(
            "2) Credential Guard & Redactor check: "
            f"env_boundary_blocked={GuardedBugfixMockLLM.saw_env_boundary_block} "
            f"api_key_redacted={GuardedBugfixMockLLM.saw_redacted_api_key} "
            f"github_token_redacted={GuardedBugfixMockLLM.saw_redacted_github_token} "
            f"raw_secret_leaked={GuardedBugfixMockLLM.saw_raw_secret}"
        )
        print(
            "3) Closeout & Approval check: "
            f"approved_tools={approved_tools} "
            f"closeout_steered={GuardedBugfixMockLLM.saw_closeout_steering} "
            f"closeout_status={turn['closeout_status']!r}"
        )
        print(f"4) Turn status={turn['status']!r} steps={turn['steps']} answer={turn['answer']!r}")

        assert not GuardedBugfixMockLLM.saw_raw_secret, "raw secret leaked to LLM!"
        assert GuardedBugfixMockLLM.saw_env_boundary_block, "expected .env boundary block"
        assert GuardedBugfixMockLLM.saw_redacted_api_key, "expected [REDACTED:API_KEY]"
        assert GuardedBugfixMockLLM.saw_redacted_github_token, "expected [REDACTED:GITHUB_TOKEN]"
        assert approved_tools == ["write", "bash"], f"unexpected approvals: {approved_tools}"
        assert GuardedBugfixMockLLM.saw_closeout_steering, "expected closeout check steering"
        assert turn["closeout_status"] == "complete"
        assert turn["status"] == "completed"
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=4)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2)
        mock_server.shutdown()
        mock_server.server_close()
        shutil.rmtree(tmpdir, ignore_errors=True)


if __name__ == "__main__":
    main()
