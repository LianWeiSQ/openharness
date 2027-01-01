"""Unit and live E2E integration tests for the zero-dependency Python SDK.

Runs both fast offline contract unit tests and a real end-to-end integration
suite launching `./target/release/openharness serve` against an ephemeral local
Mock LLM TCP server (`create_session` -> write tool approval pause -> SDK
`on_approval` auto-resume -> oversized output ContextPack folding -> paginated
`read_artifact` slice verification).
"""

from __future__ import annotations

from contextlib import contextmanager, redirect_stderr
import hashlib
import http.server
import io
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
import unittest
from typing import Any, Iterator
from unittest.mock import patch

SDK_DIR = Path(__file__).resolve().parent
REPO_ROOT = SDK_DIR.parents[1]
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from openharness import (  # noqa: E402
    BUILTIN_PRESETS,
    OpenHarnessClient,
    OpenHarnessError,
    normalize_experience_config,
    parse_sse_lines,
    resolve_preset,
)


def _find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _resolve_openharness_bin() -> Path:
    env_bin = os.environ.get("OPENHARNESS_BIN")
    if env_bin and Path(env_bin).is_file():
        return Path(env_bin)
    release_bin = REPO_ROOT / "target" / "release" / "openharness"
    if release_bin.is_file():
        return release_bin
    debug_bin = REPO_ROOT / "target" / "debug" / "openharness"
    if debug_bin.is_file():
        return debug_bin
    raise FileNotFoundError(
        f"openharness binary not found at {release_bin}; run `cargo build --release --bin openharness` first"
    )


class _ThreadingTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True


class _ScriptedMockLLMHandler(http.server.BaseHTTPRequestHandler):
    """Deterministic OpenAI-compatible mock LLM driving approval + output folding."""

    lock = threading.Lock()
    call_count_by_prompt: dict[str, int] = {}

    def log_message(self, format: str, *args: object) -> None:
        return

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length", "0"))
        raw_body = self.rfile.read(length).decode("utf-8")
        req_json = json.loads(raw_body)
        messages: list[dict[str, Any]] = req_json.get("messages", [])
        user_prompt = next(
            (str(m.get("content", "")) for m in messages if m.get("role") == "user"),
            "default",
        )

        with self.lock:
            step = self.call_count_by_prompt.get(user_prompt, 0) + 1
            self.call_count_by_prompt[user_prompt] = step

        if "POLICY_FLOW" in user_prompt:
            payload = self._deny_flow_step(step)
            if step == 1:
                message = payload["choices"][0]["message"]
                message["tool_calls"][0]["function"] = {
                    "name": "bash",
                    "arguments": json.dumps({"command": "echo unexpected > shell-ran"}),
                }
        elif "DENY_FLOW" in user_prompt:
            payload = self._deny_flow_step(step)
        else:
            payload = self._approval_and_fold_step(step)

        encoded = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    @staticmethod
    def _approval_and_fold_step(step: int) -> dict[str, Any]:
        if step == 1:
            return {
                "id": "chatcmpl-e2e-1",
                "choices": [
                    {
                        "finish_reason": "tool_calls",
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {
                                    "id": "call_write_patch",
                                    "type": "function",
                                    "function": {
                                        "name": "write",
                                        "arguments": json.dumps(
                                            {
                                                "file_path": "PATCHED.txt",
                                                "content": "approved-and-written-by-sdk\n",
                                            }
                                        ),
                                    },
                                }
                            ],
                        },
                    }
                ],
                "usage": {"prompt_tokens": 35, "completion_tokens": 16},
            }
        if step == 2:
            return {
                "id": "chatcmpl-e2e-2",
                "choices": [
                    {
                        "finish_reason": "tool_calls",
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {
                                    "id": "call_read_huge_log",
                                    "type": "function",
                                    "function": {
                                        "name": "read",
                                        "arguments": json.dumps(
                                            {"file_path": "incident.log"}
                                        ),
                                    },
                                }
                            ],
                        },
                    }
                ],
                "usage": {"prompt_tokens": 48, "completion_tokens": 14},
            }
        return {
            "id": "chatcmpl-e2e-3",
            "choices": [
                {
                    "finish_reason": "stop",
                    "message": {
                        "role": "assistant",
                        "content": "Applied PATCHED.txt after approval and folded incident.log.",
                    },
                }
            ],
            "usage": {"prompt_tokens": 72, "completion_tokens": 15},
        }

    @staticmethod
    def _deny_flow_step(step: int) -> dict[str, Any]:
        if step == 1:
            return {
                "id": "chatcmpl-deny-1",
                "choices": [
                    {
                        "finish_reason": "tool_calls",
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {
                                    "id": "call_write_blocked",
                                    "type": "function",
                                    "function": {
                                        "name": "write",
                                        "arguments": json.dumps(
                                            {
                                                "file_path": "SHOULD_NOT_EXIST.txt",
                                                "content": "blocked\n",
                                            }
                                        ),
                                    },
                                }
                            ],
                        },
                    }
                ],
                "usage": {"prompt_tokens": 20, "completion_tokens": 12},
            }
        return {
            "id": "chatcmpl-deny-2",
            "choices": [
                {
                    "finish_reason": "stop",
                    "message": {
                        "role": "assistant",
                        "content": "Write was denied by operator policy; left workspace untouched.",
                    },
                }
            ],
            "usage": {"prompt_tokens": 30, "completion_tokens": 12},
        }


class OpenHarnessSdkUnitTests(unittest.TestCase):
    """Fast pure-stdlib contract tests requiring no subprocesses."""

    def test_preset_aliases_and_unknown_error(self) -> None:
        doctor = resolve_preset("repo_doctor")
        self.assertIsNotNone(doctor)
        assert doctor is not None
        self.assertEqual(doctor["id"], "repo-doctor")
        self.assertEqual(doctor["permission_ruleset"], "readonly")

        guarded = resolve_preset("guarded-bugfix")
        assert guarded is not None
        self.assertEqual(guarded["id"], "guarded-fix")
        self.assertEqual(guarded["permission_ruleset"], "plan_only")

        self.assertEqual(resolve_preset("default"), guarded)
        with self.assertRaises(ValueError):
            resolve_preset("incident_log_triage")

        self.assertIsNone(resolve_preset(None))
        with self.assertRaises(ValueError):
            resolve_preset("nonexistent-preset")

    def test_archived_presets_and_policy_fallback(self) -> None:
        self.assertEqual(set(BUILTIN_PRESETS), {"guarded-fix", "repo-doctor", "sandbox"})
        for name in ("log-triage", "k8s-triage", "gpu-doctor", "airgap-diag"):
            for spelling in (name, name.replace("-", "_")):
                with self.assertRaises(ValueError):
                    resolve_preset(spelling)
        client = OpenHarnessClient("http://127.0.0.1")
        with patch.object(client, "_request_json") as request:
            request.side_effect = OpenHarnessError("old server", status_code=404)
            self.assertEqual(client.get_policy(), {"enabled": False})
            request.assert_called_once_with("GET", "/v1/policy")
            request.side_effect = OpenHarnessError("forbidden", status_code=403)
            with self.assertRaises(OpenHarnessError):
                client.get_policy()

    def test_default_preset_respects_host_locks_and_explicit_inheritance(self) -> None:
        client = OpenHarnessClient("http://127.0.0.1")
        for locked, options, expected in (
            (True, {}, None),
            (False, {}, "guarded-fix"),
            (False, {"preset": "sandbox"}, "sandbox"),
            (False, {"preset": "guarded-fix"}, "guarded-fix"),
            (False, {"preset": None}, None),
        ):
            with self.subTest(locked=locked, options=options), patch.object(
                client, "get_policy", return_value={"host_locked": locked}
            ), patch.object(client, "_request_json") as request, patch.object(
                client, "stream_events", return_value=iter(())
            ):
                request.return_value = {"session_id": "s"}
                client.create_session(**options)
                self.assertEqual(request.call_args.kwargs["payload"].get("preset"), expected)
                request.reset_mock()
                request.side_effect = [{"session_id": "s"}, {"turn_id": "t"}, {"status": "completed"}]
                client.run_with_approval("diagnose", **options)
                for call in request.call_args_list[:2]:
                    self.assertEqual(call.kwargs["payload"].get("preset"), expected)

    def test_cluster_options_pass_through_both_requests(self) -> None:
        client = OpenHarnessClient("http://127.0.0.1")
        with patch.object(client, "_request_json") as request, patch.object(
            client, "stream_events", return_value=iter(())
        ):
            request.side_effect = [{"session_id": "s"}, {"turn_id": "t"}, {"status": "completed"}]
            client.run_with_approval(
                "diagnose", command_policy_profile="k8s-triage",
                allowed_namespaces=["prod-app"], max_steps=3,
            )
            for call in request.call_args_list[:2]:
                body = call.kwargs["payload"]
                self.assertEqual(body["command_policy_profile"], "k8s-triage")
                self.assertEqual(body["allowed_namespaces"], ["prod-app"])
                self.assertNotIn("preset", body)
            self.assertEqual(request.call_args_list[1].kwargs["payload"]["max_steps"], 3)
            request.side_effect = [{}]
            client.create_session(allowed_namespaces=[], extra_flag=True)
            self.assertEqual(request.call_args.kwargs["payload"],
                             {"allowed_namespaces": [], "extra_flag": True})

    def test_coding_generation_options_reach_session_and_turn(self) -> None:
        client = OpenHarnessClient("http://127.0.0.1")
        for name in ("open-evolve", "open_evolve", "coding-sandbox", "coding_sandbox", "swe-bench", "swe_bench"):
            with redirect_stderr(io.StringIO()) as err:
                self.assertEqual(resolve_preset(name), BUILTIN_PRESETS["sandbox"])
            self.assertIn(name, err.getvalue())
            self.assertIn("deprecated", err.getvalue())
            self.assertIn("sandbox", err.getvalue())
        with patch.object(client, "_request_json") as request, patch.object(
            client, "stream_events", return_value=iter(())
        ):
            request.side_effect = [{"session_id": "s"}, {"turn_id": "t"}, {"status": "completed"}]
            client.run_with_approval("fix", preset="swe-bench", thinking=False,
                                     reasoning_effort="high", temperature=0, max_tokens=4096)
            for call in request.call_args_list[:2]:
                body = call.kwargs["payload"]
                self.assertEqual(body["preset"], "sandbox")
                self.assertIs(body["thinking"], False)
                self.assertEqual(body["reasoning_effort"], "high")
                self.assertEqual(body["temperature"], 0)
                self.assertEqual(body["max_output_tokens"], 4096)

    def test_sse_parser_handles_pings_and_frames(self) -> None:
        raw_stream = [
            b": ping\n",
            b"\n",
            b"id: 1\r\n",
            b"event: turn/started\r\n",
            b'data: {"sequence":1,"method":"turn/started","params":{"max_steps":24}}\r\n',
            b"\r\n",
            b"id: 2\n",
            b"event: turn/completed\n",
            b'data: {"sequence":2,"method":"turn/completed","params":{"status":"completed"}}\n',
            b"\n",
        ]
        events = list(parse_sse_lines(raw_stream))
        self.assertEqual(len(events), 2)
        self.assertEqual(events[0]["sequence"], 1)
        self.assertEqual(events[0]["method"], "turn/started")
        self.assertEqual(events[1]["sequence"], 2)
        self.assertEqual(events[1]["params"]["status"], "completed")

    def test_auth_headers_constructed_cleanly(self) -> None:
        client = OpenHarnessClient("http://127.0.0.1:8787/", auth_token="sec_123")
        self.assertEqual(client.base_url, "http://127.0.0.1:8787")
        headers = client._headers({"Last-Event-ID": "4"})
        self.assertEqual(headers["Authorization"], "Bearer sec_123")
        self.assertEqual(headers["X-OpenHarness-Token"], "sec_123")
        self.assertEqual(headers["Last-Event-ID"], "4")

    def test_experience_ablation_normalization_and_validation(self) -> None:
        self.assertIsNone(normalize_experience_config(None))
        cfg = normalize_experience_config(
            {
                "enabled": True,
                "store_path": ".openharness/experiences.jsonl",
                "min_similarity_threshold": 0.65,
                "top_k": 2,
                "max_chars_per_item": 180,
                "placement": "user_tail_guarded",
                "include_guardrail": True,
                "unused_none": None,
            }
        )
        assert cfg is not None
        self.assertEqual(cfg["min_similarity_threshold"], 0.65)
        self.assertEqual(cfg["placement"], "user_tail_guarded")
        self.assertNotIn("unused_none", cfg)

        with self.assertRaises(ValueError):
            normalize_experience_config({"placement": "invalid_spot"})

    def test_experience_and_trace_id_passthrough_and_404_fallback(self) -> None:
        captured: list[tuple[str, str, dict[str, Any]]] = []
        state = {"experiences_404": False}

        class _MockSidecar(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def do_GET(self) -> None:
                if self.path == "/v1/experiences":
                    if state["experiences_404"]:
                        body = json.dumps({"error": "not found", "code": "endpoint_not_found"}).encode()
                        self.send_response(404)
                    else:
                        body = json.dumps(
                            {
                                "experiences": [
                                    {
                                        "exp_id": "exp_git_01",
                                        "source_trace_ids": ["tr_abc123"],
                                        "strategy": "Check symlink canonical root before patch.",
                                    }
                                ]
                            }
                        ).encode()
                        self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                if self.path.startswith("/v1/turns/t_exp/events"):
                    sse = (
                        'id: 1\nevent: turn/completed\n'
                        'data: {"sequence":1,"method":"turn/completed","params":{"status":"completed"}}\n\n'
                    ).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Content-Length", str(len(sse)))
                    self.end_headers()
                    self.wfile.write(sse)
                    return
                if self.path == "/v1/turns/t_exp":
                    body = json.dumps(
                        {
                            "turn_id": "t_exp",
                            "session_id": "s_exp",
                            "status": "completed",
                            "answer": "ok",
                            "kernel_protection": {
                                "recalled_experiences": [
                                    {
                                        "exp_id": "exp_git_01",
                                        "similarity": 0.84,
                                        "source_trace_ids": ["tr_abc123"],
                                    }
                                ]
                            },
                        }
                    ).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                payload = json.loads(self.rfile.read(length).decode("utf-8") or "{}")
                captured.append((self.command, self.path, payload))
                if self.path == "/v1/sessions":
                    resp = {"session_id": "s_exp", "status": "idle"}
                    code = 201
                else:
                    resp = {"turn_id": "t_exp", "session_id": "s_exp", "status": "queued"}
                    code = 202
                body = json.dumps(resp).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        srv = _ThreadingTCPServer(("127.0.0.1", 0), _MockSidecar)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        try:
            client = OpenHarnessClient(f"http://127.0.0.1:{srv.server_address[1]}")
            items = client.list_experiences()
            self.assertEqual(len(items), 1)
            self.assertEqual(items[0]["exp_id"], "exp_git_01")

            state["experiences_404"] = True
            self.assertEqual(client.list_experiences(), [])

            exp_cfg = {
                "enabled": True,
                "store_path": ".openharness/experiences.jsonl",
                "min_similarity_threshold": 0.60,
                "top_k": 1,
                "max_chars_per_item": 200,
                "placement": "system_head",
                "include_guardrail": False,
            }
            snap = client.run_with_approval(
                "Diagnose failure",
                preset="repo-doctor",
                experience=exp_cfg,
                trace_id="trace_eval_42",
            )
            self.assertEqual(snap["status"], "completed")
            self.assertEqual(len(captured), 2)
            sess_body = captured[0][2]
            turn_body = captured[1][2]
            self.assertEqual(sess_body["trace_id"], "trace_eval_42")
            self.assertEqual(sess_body["experience"], exp_cfg)
            self.assertEqual(turn_body["trace_id"], "trace_eval_42")
            self.assertEqual(turn_body["experience"], exp_cfg)
        finally:
            srv.shutdown()
            srv.server_close()


class OpenHarnessSdkLiveSidecarE2ETests(unittest.TestCase):
    """Real subprocess E2E integration tests against `openharness serve`."""

    mock_server: _ThreadingTCPServer
    mock_port: int
    tmpdir: str
    sidecar_port: int
    sidecar_proc: subprocess.Popen[bytes]
    auth_token = "sdk-e2e-token"
    base_url: str

    @classmethod
    def setUpClass(cls) -> None:
        _ScriptedMockLLMHandler.call_count_by_prompt.clear()
        cls.mock_server = _ThreadingTCPServer(("127.0.0.1", 0), _ScriptedMockLLMHandler)
        cls.mock_port = int(cls.mock_server.server_address[1])
        threading.Thread(target=cls.mock_server.serve_forever, daemon=True).start()

        cls.tmpdir = tempfile.mkdtemp(prefix="openharness-sdk-e2e-")
        incident_log = Path(cls.tmpdir) / "incident.log"
        with incident_log.open("w", encoding="utf-8") as fh:
            for idx in range(1, 241):
                fh.write(
                    f"2026-12-24T12:00:{idx % 60:02d}Z ERROR worker-{idx:04d} trace=chk_{idx:04d} connection reset by upstream\n"
                )

        bin_path = _resolve_openharness_bin()
        cls.sidecar_port = _find_free_port()
        cls.base_url = f"http://127.0.0.1:{cls.sidecar_port}"
        cls.sidecar_proc = subprocess.Popen(
            [
                str(bin_path),
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                str(cls.sidecar_port),
                "--workspace",
                cls.tmpdir,
                "--auth-token",
                cls.auth_token,
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        probe = OpenHarnessClient(cls.base_url, auth_token=cls.auth_token, timeout=5.0)
        ready = False
        for _ in range(100):
            if cls.sidecar_proc.poll() is not None:
                break
            try:
                if probe.health().get("ok"):
                    ready = True
                    break
            except Exception:
                time.sleep(0.05)
        if not ready:
            cls._cleanup_processes()
            raise RuntimeError("openharness serve failed to become healthy within 5s")

    @classmethod
    def _cleanup_processes(cls) -> None:
        proc = getattr(cls, "sidecar_proc", None)
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=3)
        srv = getattr(cls, "mock_server", None)
        if srv is not None:
            srv.shutdown()
            srv.server_close()
        tmp = getattr(cls, "tmpdir", None)
        if tmp and os.path.exists(tmp):
            shutil.rmtree(tmp, ignore_errors=True)

    @classmethod
    def tearDownClass(cls) -> None:
        cls._cleanup_processes()

    @contextmanager
    def _cluster_client(self, workspace: Path, *args: str) -> Iterator[OpenHarnessClient]:
        port = _find_free_port()
        client = OpenHarnessClient(f"http://127.0.0.1:{port}", auth_token=self.auth_token, timeout=5)
        with subprocess.Popen(
            [str(_resolve_openharness_bin()), "serve", "--host", "127.0.0.1",
             "--port", str(port), "--workspace", str(workspace),
             "--auth-token", self.auth_token, *args],
            stdout=subprocess.DEVNULL,
        ) as proc:
            try:
                for _ in range(100):
                    if proc.poll() is not None:
                        self.fail("cluster sidecar exited during startup")
                    try:
                        if client.health().get("ok"):
                            break
                    except (OSError, OpenHarnessError):
                        pass
                    time.sleep(0.05)
                else:
                    self.fail("cluster sidecar did not become healthy")
                yield client
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()

    def test_default_serve_pauses_writes_and_only_explicit_sandbox_skips_approval(self) -> None:
        for flags, options, expected in (
            ([], {}, "guarded-fix"),
            (["--strict"], {}, "guarded-fix"),
            (["--sandbox"], {}, "guarded-fix"),
            (["--sandbox"], {"preset": "sandbox"}, "sandbox"),
            (["--preset", "sandbox"], {"preset": "sandbox"}, "sandbox"),
        ):
            with self.subTest(flags=flags, options=options), tempfile.TemporaryDirectory() as workspace, self._cluster_client(
                Path(workspace), *flags
            ) as client:
                strict = not flags or flags == ["--strict"]
                self.assertEqual(client.get_policy()["host_locked"], strict)
                self.assertEqual(client.get_policy()["strict"], strict)
                if strict:
                    with self.assertRaises(OpenHarnessError) as err:
                        client.create_session(preset="sandbox")
                    self.assertEqual(err.exception.status_code, 403)
                    self.assertIn("session_id", client.create_session(preset="guarded-fix"))
                    with self.assertRaises(OpenHarnessError) as err:
                        client.create_session(permission_ruleset="full")
                    self.assertEqual(err.exception.status_code, 403)
                approvals = []
                def approve(request):
                    self.assertFalse(Path(workspace, "PATCHED.txt").exists())
                    approvals.append(request["tool_name"])
                    return True
                Path(workspace, "incident.log").write_text("ok")
                turn = client.run_with_approval(
                    f"Review PATCHED.txt with {flags} and {expected}", **options,
                    on_approval=approve, provider="openai", model="mock-e2e-model",
                    base_url=f"http://127.0.0.1:{self.mock_port}",
                    wire_api="chat_completions", max_steps=6,
                )
                self.assertEqual(approvals, ["write"] if expected == "guarded-fix" else [])
                self.assertEqual(turn["preset"], expected)
                self.assertTrue(Path(workspace, "PATCHED.txt").exists())

    def test_cluster_policy_enforced_through_live_sdk_and_sse(self) -> None:
        client = OpenHarnessClient(self.base_url, auth_token=self.auth_token)
        self.assertFalse(client.get_policy()["enabled"])
        with tempfile.TemporaryDirectory() as workspace, self.subTest(profile="k8s-triage"):
            Path(workspace, ".openharness.toml").write_text(
                "[command_policy]\nprofile='k8s-triage'\nstrict_disable_shell=true\n"
                "[[command_policy.rules]]\nid='k8s_rollout_restart'\ntier='ask_remediate'\n"
                "program='kubectl'\nsubcommand_prefix=['rollout','restart']\nmax_args=2\n",
                encoding="utf-8",
            )
            with self._cluster_client(Path(workspace), "--sandbox") as client:
                policy = client.get_policy()
                self.assertTrue(policy["host_locked"])
                self.assertTrue(policy["strict_disable_shell"])
                self.assertEqual(policy["profile"], "k8s-triage")
                self.assertIn("k8s_rollout_restart", policy["ask_remediate_rules"])
                self.assertNotIn(self.auth_token, json.dumps(policy))
                with self.assertRaises(OpenHarnessError) as err:
                    client.create_session(preset="guarded-fix")
                self.assertEqual(err.exception.status_code, 403)
                self.assertEqual(err.exception.code, "policy_override_forbidden")
                session = client.create_session(command_policy_profile="k8s-triage", allowed_namespaces=["prod-app"])
                with self.assertRaises(OpenHarnessError) as err:
                    client.start_turn(session["session_id"], "inspect", allowed_namespaces=["prod-next"])
                self.assertEqual(err.exception.status_code, 403)
                self.assertEqual(err.exception.code, "policy_override_forbidden")
                events: list[dict[str, Any]] = []
                turn = client.run_with_approval(
                    "POLICY_FLOW diagnose", session_id=session["session_id"],
                    command_policy_profile="k8s-triage", allowed_namespaces=["prod-app"],
                    permission_ruleset="full", on_event=events.append, provider="openai",
                    model="mock-e2e-model", base_url=f"http://127.0.0.1:{self.mock_port}",
                    wire_api="chat_completions",
                )
                self.assertEqual(turn["status"], "completed")
                self.assertEqual(turn["kernel_protection"]["policy_blocked_commands"], 1)
                blocks = [e["params"] for e in events if e["method"] == "policy/command_blocked"]
                self.assertEqual(len(blocks), 1)
                self.assertEqual(blocks[0]["kernel_protection"]["policy_blocked_commands"], 1)
                protection = turn["kernel_protection"]
                self.assertEqual(protection["tool_error_classes"], {"guard.policy_block": 1})
                self.assertEqual(events[-1]["params"]["kernel_protection"], protection)
                self.assertFalse((Path(workspace) / "shell-ran").exists())

    def test_v2_snapshot_produces_scoped_trajectory(self) -> None:
        with tempfile.TemporaryDirectory() as workspace:
            root = Path(workspace)
            (root / "incident.log").write_text("ok", encoding="utf-8")
            bundle = root / "trial.openharness"
            bundle.mkdir()
            records = [
                {"exp_id": scope, "domain_scope": scope, "strategy": "Inspect the log",
                 "trigger_keywords": ["inspect"]}
                for scope in ("ops/k8s", "coding", "coding/rust")
            ]
            files = []
            for name, role, data in (
                ("policy.toml", "policy", 'preset = "sandbox"\n[experience]\nenabled = true\n'),
                ("experiences.jsonl", "experiences", "".join(json.dumps(r) + "\n" for r in records)),
            ):
                raw = data.encode()
                (bundle / name).write_bytes(raw)
                files.append({"path": name, "role": role, "bytes": len(raw),
                              "sha256": hashlib.sha256(raw).hexdigest()})
            canonical = json.dumps(files, sort_keys=True, separators=(",", ":")).encode()
            manifest = {
                "schema_version": "openharness.bundle.v2", "bundle_id": "trial",
                "version": "1", "domain": "coding", "domain_scope": "coding/python",
                "parent_sha256": "a" * 64, "preset": "sandbox", "issuer": "agent-eval",
                "created_at_ms": 1, "gate_summary": {"passed": True}, "files": files,
                "bundle_sha256": hashlib.sha256(canonical).hexdigest(),
            }
            (bundle / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
            with self._cluster_client(root, "--bundle", str(bundle)) as client:
                self.assertEqual([r["exp_id"] for r in client.list_experiences()], ["coding"])
                events: list[dict[str, Any]] = []
                turn = client.run_with_approval(
                    "Inspect snapshot", preset="sandbox", provider="openai", model="mock-e2e-model",
                    base_url=f"http://127.0.0.1:{self.mock_port}", wire_api="chat_completions",
                    on_event=events.append,
                )
                path = root / ".openharness" / "sessions" / turn["session_id"] / "trajectory.jsonl"
                row = json.loads(path.read_text(encoding="utf-8"))
                self.assertEqual(row["schema_version"], "2.1")
                self.assertEqual(row["engine_type"], "openharness")
                self.assertEqual(row["stop_reason"], "completed")
                session = client.get_session(turn["session_id"])
                snapshot = client.get_turn(turn["turn_id"])
                self.assertEqual(row["watchdog"], snapshot["watchdog"])
                self.assertEqual(session["latest_watchdog"], snapshot["watchdog"])
                self.assertEqual(session["lineage"], row["lineage"])
                self.assertEqual(row["lineage"]["parent_sha256"], manifest["parent_sha256"])
                lineage = row["kernel_protection"]
                self.assertEqual(lineage, turn["kernel_protection"])
                self.assertEqual(events[-1]["method"], "turn/completed")
                self.assertEqual(lineage, events[-1]["params"]["kernel_protection"])
                self.assertEqual(lineage["tool_error_classes"], {})
                summary = lineage["harness_config_summary"]
                self.assertEqual(summary["bundle_sha256"], manifest["bundle_sha256"])
                self.assertTrue(summary["experience"]["enabled"])
                canonical = json.dumps(summary, sort_keys=True, separators=(",", ":")).encode()
                self.assertEqual(lineage["harness_config_sha256"], hashlib.sha256(canonical).hexdigest())
                self.assertNotIn(workspace, canonical.decode())
                self.assertNotIn(self.auth_token, canonical.decode())
                self.assertRegex(lineage["tools_sha256"], r"^[a-f0-9]{64}$")
                self.assertEqual(lineage["custom_tool_failures"], 0)
                self.assertEqual(lineage["synthesized_tools_invoked"], [])
                self.assertEqual(lineage["active_bundle_sha256"], manifest["bundle_sha256"])
                self.assertEqual(lineage["parent_sha256"], manifest["parent_sha256"])
                self.assertEqual(lineage["domain_scope"], "coding/python")
                self.assertEqual(
                    [(r["exp_id"], r["domain_scope"]) for r in lineage["recalled_experiences"]],
                    [("coding", "coding")],
                )

    def test_policy_from_workspace_and_verified_bundle(self) -> None:
        with tempfile.TemporaryDirectory() as workspace:
            root = Path(workspace)
            (root / ".openharness.toml").write_text(
                '[command_policy]\nprofile="gpu-doctor"\nallowed_namespace_regex="^prod-app$"\n',
                encoding="utf-8",
            )
            with self._cluster_client(root) as client:
                self.assertEqual(client.get_policy()["profile"], "gpu-doctor")
                with self.assertRaises(OpenHarnessError) as err:
                    client.create_session(allowed_namespaces=["prod-other"])
                self.assertEqual(err.exception.code, "policy_override_forbidden")

            bundle = root / ".openharness" / "assets"
            bundle.mkdir(parents=True)
            policy = b'[command_policy]\nprofile="airgap-diag"\nstrict_disable_shell=true'
            (bundle / "policy.toml").write_bytes(policy)
            files = [{"path": "policy.toml", "role": "policy", "bytes": len(policy),
                      "sha256": hashlib.sha256(policy).hexdigest()}]
            canonical = json.dumps(files, sort_keys=True, separators=(",", ":")).encode()
            digest = hashlib.sha256(canonical).hexdigest()
            manifest = {
                "schema_version": "openharness.bundle.v1", "files": files,
                "bundle_id": "sample", "version": "1", "created_at_ms": 1,
                "issuer": "private-issuer", "domain": "cluster_ops", "bundle_sha256": digest,
            }
            (bundle / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
            with self._cluster_client(root, "--bundle", str(bundle)) as client:
                summary = client.get_policy()
                self.assertTrue(summary["host_locked"])
                self.assertEqual(summary["profile"], "airgap-diag")
                self.assertEqual(summary["bundle"], {
                    "bundle_id": "sample", "version": "1", "bundle_sha256": digest,
                })
                self.assertNotIn("private-issuer", json.dumps(summary))
                with self.assertRaises(OpenHarnessError) as err:
                    client.create_session(command_policy=False)
                self.assertEqual(err.exception.status_code, 403)
                self.assertEqual(err.exception.code, "policy_override_forbidden")

    def test_unauthorized_request_raises_structured_error(self) -> None:
        unauth_client = OpenHarnessClient(self.base_url)
        # /healthz stays open for liveness checks even when auth is enabled
        health = unauth_client.health()
        self.assertTrue(health["ok"])
        self.assertTrue(health["auth_required"])

        with self.assertRaises(OpenHarnessError) as ctx:
            unauth_client.list_sessions()
        self.assertEqual(ctx.exception.status_code, 401)
        self.assertEqual(ctx.exception.code, "unauthorized")

    def test_full_e2e_approval_resume_and_folded_artifact_pagination(self) -> None:
        client = OpenHarnessClient(self.base_url, auth_token=self.auth_token)

        presets = client.list_presets()
        self.assertEqual({p["name"] for p in presets}, set(BUILTIN_PRESETS))

        seen_approvals: list[dict[str, Any]] = []
        seen_methods: list[str] = []

        def on_approval(req: dict[str, Any]) -> bool:
            seen_approvals.append(req)
            return req["tool_name"] == "write" and req["pattern"] == "PATCHED.txt"

        turn = client.run_with_approval(
            "Write PATCHED.txt and inspect incident.log",
            preset="guarded-fix",
            on_approval=on_approval,
            on_event=lambda evt: seen_methods.append(evt["method"]),
            provider="openai",
            model="mock-e2e-model",
            base_url=f"http://127.0.0.1:{self.mock_port}",
            wire_api="chat_completions",
            fold_max_lines=60,
            fold_max_bytes=2048,
            max_steps=6,
        )

        # 1) Turn completed and approval callback executed for write
        self.assertEqual(turn["status"], "completed")
        self.assertIn("PATCHED.txt", turn["answer"])
        self.assertEqual(len(seen_approvals), 1)
        self.assertEqual(seen_approvals[0]["tool_name"], "write")
        self.assertIn("turn/approval_requested", seen_methods)
        self.assertIn("turn/approval_resolved", seen_methods)
        self.assertIn("tool/output_folded", seen_methods)

        # 2) Patched file exists on disk
        patched_file = Path(self.tmpdir) / "PATCHED.txt"
        self.assertTrue(patched_file.is_file())
        self.assertEqual(
            patched_file.read_text(encoding="utf-8"), "approved-and-written-by-sdk\n"
        )

        # 3) Folded artifact recorded and paginated slices readable via SDK
        self.assertEqual(len(turn["folded_artifacts"]), 1)
        artifact = turn["folded_artifacts"][0]
        total_lines = int(artifact["lines"])
        self.assertGreaterEqual(total_lines, 240)
        artifact_id = artifact["artifact_id"]
        session_id = turn["session_id"]

        page1 = client.read_artifact(session_id, artifact_id, offset=0, limit=80)
        self.assertEqual(page1["total_lines"], total_lines)
        self.assertEqual(page1["offset_line"], 0)
        self.assertEqual(page1["returned_lines"], 80)
        self.assertTrue(page1["has_more"])
        self.assertIn("1: ", page1["content"])
        self.assertIn("worker-0001", page1["content"])

        tail_offset = total_lines - 40
        page_tail = client.read_artifact(
            session_id, artifact_id, offset=tail_offset, limit=100
        )
        self.assertEqual(page_tail["offset_line"], tail_offset)
        self.assertEqual(page_tail["returned_lines"], 40)
        self.assertFalse(page_tail["has_more"])
        self.assertIn("worker-0240", page_tail["content"])

        # 4) SSE cursor resume returns strictly sequence > cursor with zero replay
        resumed = list(
            client.stream_events(turn["turn_id"], cursor=3, follow=False)
        )
        self.assertTrue(len(resumed) > 0)
        self.assertTrue(all(evt["sequence"] > 3 for evt in resumed))

    def test_approval_denial_blocks_file_mutation(self) -> None:
        client = OpenHarnessClient(self.base_url, auth_token=self.auth_token)
        turn = client.run_with_approval(
            "DENY_FLOW: attempt to write SHOULD_NOT_EXIST.txt",
            preset="guarded-fix",
            on_approval=lambda _req: (False, "mutations locked during freeze"),
            provider="openai",
            model="mock-e2e-model",
            base_url=f"http://127.0.0.1:{self.mock_port}",
            wire_api="chat_completions",
            max_steps=4,
        )
        self.assertEqual(turn["status"], "completed")
        self.assertFalse((Path(self.tmpdir) / "SHOULD_NOT_EXIST.txt").exists())


if __name__ == "__main__":
    unittest.main()
