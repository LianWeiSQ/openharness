#!/usr/bin/env python3
"""Example 2: ContextPack Large Tool-Output Folding & ExecutionGuard Loop Detection.

Demonstrates against a live `openharness serve` instance (zero external dependencies):
1. Oversized tool output (320 lines > threshold) is folded into a durable session artifact
   with a head/tail summary and retrieved paginated via `/v1/sessions/{id}/artifacts/{aid}`.
2. Three consecutive identical tool calls are intercepted by `ExecutionGuard`
   (`repeat_tool_call_blocked`) before burning additional steps.
"""

from __future__ import annotations

import http.server
import json
import os
import shutil
import socketserver
import subprocess
import tempfile
import threading
import time
import urllib.request


class LoopAndBigOutputProvider(http.server.BaseHTTPRequestHandler):
    step = 0

    def log_message(self, format: str, *args: object) -> None:
        return

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length", "0"))
        _ = self.rfile.read(length)
        LoopAndBigOutputProvider.step += 1
        step = LoopAndBigOutputProvider.step
        if step == 1:
            # First tool call: read a 320-line log file (triggers ContextPack folding)
            call = {
                "id": "call_read_big",
                "type": "function",
                "function": {"name": "read", "arguments": json.dumps({"file_path": "server.log"})},
            }
            payload = {
                "id": f"chatcmpl-{step}",
                "choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [call]}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 15},
            }
        elif step in (2, 3, 4):
            # Intentionally repeat the exact same call 3 times to trigger ExecutionGuard repeat-loop block
            call = {
                "id": f"call_repeat_{step}",
                "type": "function",
                "function": {"name": "ls", "arguments": "{}"},
            }
            payload = {
                "id": f"chatcmpl-{step}",
                "choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [call]}}],
                "usage": {"prompt_tokens": 40, "completion_tokens": 10},
            }
        else:
            payload = {
                "id": f"chatcmpl-{step}",
                "choices": [
                    {
                        "finish_reason": "stop",
                        "message": {
                            "role": "assistant",
                            "content": "Folded large log and recovered after ExecutionGuard blocked the repeat loop.",
                        },
                    }
                ],
                "usage": {"prompt_tokens": 60, "completion_tokens": 18},
            }
        body = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def http_json(url: str, method: str = "GET", payload: dict | None = None) -> dict:
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers = {"Content-Type": "application/json"} if data is not None else {}
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    with urllib.request.urlopen(req, timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))


def main() -> None:
    mock_server = socketserver.TCPServer(("127.0.0.1", 0), LoopAndBigOutputProvider)
    mock_port = mock_server.server_address[1]
    threading.Thread(target=mock_server.serve_forever, daemon=True).start()

    tmpdir = tempfile.mkdtemp(prefix="openharness-ex2-")
    log_path = os.path.join(tmpdir, "server.log")
    with open(log_path, "w", encoding="utf-8") as fh:
        for i in range(1, 321):
            fh.write(f"log-entry-{i:04d} level=INFO component=sidecar payload=steady\n")

    bin_path = os.environ.get("OPENHARNESS_BIN", "./target/release/openharness")
    if not os.path.exists(bin_path):
        bin_path = "./target/debug/openharness"

    port = 18790
    base_url = f"http://127.0.0.1:{port}"
    proc = subprocess.Popen(
        [
            bin_path,
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--workspace",
            tmpdir,
            "--permission",
            "full",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        for _ in range(80):
            try:
                if http_json(f"{base_url}/healthz").get("ok"):
                    break
            except Exception:
                time.sleep(0.05)

        session = http_json(
            f"{base_url}/v1/sessions",
            method="POST",
            payload={"title": "ContextFold + ExecutionGuard Example"},
        )
        session_id = session["session_id"]

        snap = http_json(
            f"{base_url}/v1/sessions/{session_id}/turns",
            method="POST",
            payload={
                "prompt": "Inspect server.log",
                "async": False,
                "provider": "openai",
                "model": "demo-model",
                "base_url": f"http://127.0.0.1:{mock_port}",
                "wire_api": "chat_completions",
                "fold_max_lines": 100,
                "fold_max_bytes": 4096,
                "repeat_call_threshold": 3,
                "max_steps": 8,
            },
        )
        artifact = snap["folded_artifacts"][0]
        print(
            f"1) ContextPack folded large output -> artifact_id={artifact['artifact_id']} "
            f"({artifact['lines']} lines, {artifact['bytes']} bytes)"
        )
        sliced = http_json(
            f"{base_url}/v1/sessions/{session_id}/artifacts/{artifact['artifact_id']}?offset=150&limit=3"
        )
        print("2) Paginated artifact slice (lines 151..153):")
        print(sliced["content"])

        warning_codes = [w["code"] for w in snap["warnings"]]
        print(
            f"3) ExecutionGuard warnings={warning_codes} "
            f"repeat_blocks={snap['guard_metrics']['repeat_blocks']}"
        )
        print(f"4) Final answer: {snap['answer']}")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
        mock_server.shutdown()
        shutil.rmtree(tmpdir, ignore_errors=True)


if __name__ == "__main__":
    main()
