#!/usr/bin/env python3
"""Example 1: Sidecar HTTP + SSE Approval Flow (zero external dependencies).

Demonstrates:
1. Creating a durable session on `openharness serve`
2. Submitting an async turn and streaming SSE events
3. Pausing safely on `turn/approval_requested` for a controlled `write` tool call
4. Submitting `POST /v1/turns/{turn_id}/approvals/{request_id}` (`approve`)
5. Resuming SSE with `Last-Event-ID` until `turn/completed`

Run against an existing sidecar:
    OPENHARNESS_URL=http://127.0.0.1:8787 python3 examples/01_sidecar_approval_sse.py

Or let the script start a temporary `./target/release/openharness serve` automatically:
    python3 examples/01_sidecar_approval_sse.py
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


class MockProviderHandler(http.server.BaseHTTPRequestHandler):
    step = 0

    def log_message(self, format: str, *args: object) -> None:
        return

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length", "0"))
        _ = self.rfile.read(length)
        MockProviderHandler.step += 1
        if MockProviderHandler.step == 1:
            payload = {
                "id": "chatcmpl-demo-1",
                "choices": [
                    {
                        "finish_reason": "tool_calls",
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {
                                    "id": "call_write_demo",
                                    "type": "function",
                                    "function": {
                                        "name": "write",
                                        "arguments": json.dumps(
                                            {
                                                "file_path": "DEMO_NOTE.txt",
                                                "content": "Written after operator approval via OpenHarness SSE Sidecar.\n",
                                            }
                                        ),
                                    },
                                }
                            ],
                        },
                    }
                ],
                "usage": {"prompt_tokens": 42, "completion_tokens": 18},
            }
        else:
            payload = {
                "id": "chatcmpl-demo-2",
                "choices": [
                    {
                        "finish_reason": "stop",
                        "message": {
                            "role": "assistant",
                            "content": "Created DEMO_NOTE.txt after receiving approval.",
                        },
                    }
                ],
                "usage": {"prompt_tokens": 64, "completion_tokens": 12},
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


def read_sse_events(url: str, last_event_id: int | None = None) -> list[tuple[int, str, dict]]:
    headers = {}
    if last_event_id is not None:
        headers["Last-Event-ID"] = str(last_event_id)
    req = urllib.request.Request(url, headers=headers, method="GET")
    events: list[tuple[int, str, dict]] = []
    with urllib.request.urlopen(req, timeout=15) as resp:
        cur_id = 0
        cur_event = ""
        for raw_line in resp:
            line = raw_line.decode("utf-8").rstrip("\r\n")
            if line.startswith("id: "):
                cur_id = int(line[4:].strip())
            elif line.startswith("event: "):
                cur_event = line[7:].strip()
            elif line.startswith("data: "):
                events.append((cur_id, cur_event, json.loads(line[6:])))
    return events


def main() -> None:
    mock_server = socketserver.TCPServer(("127.0.0.1", 0), MockProviderHandler)
    mock_port = mock_server.server_address[1]
    mock_thread = threading.Thread(target=mock_server.serve_forever, daemon=True)
    mock_thread.start()

    tmpdir = tempfile.mkdtemp(prefix="openharness-ex1-")
    proc: subprocess.Popen | None = None
    try:
        base_url = os.environ.get("OPENHARNESS_URL", "").rstrip("/")
        if not base_url:
            bin_path = os.environ.get(
                "OPENHARNESS_BIN", "./target/release/openharness"
            )
            if not os.path.exists(bin_path):
                bin_path = "./target/debug/openharness"
            port = 18789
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
                    "plan_only",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            for _ in range(80):
                try:
                    health = http_json(f"{base_url}/healthz")
                    if health.get("ok"):
                        break
                except Exception:
                    time.sleep(0.05)

        print("1) Health:", http_json(f"{base_url}/healthz"))

        session = http_json(
            f"{base_url}/v1/sessions",
            method="POST",
            payload={"title": "SSE Approval Example", "permission_ruleset": "plan_only"},
        )
        session_id = session["session_id"]
        print(f"2) Created session: {session_id}")

        turn = http_json(
            f"{base_url}/v1/sessions/{session_id}/turns",
            method="POST",
            payload={
                "prompt": "Write DEMO_NOTE.txt",
                "async": True,
                "provider": "openai",
                "model": "demo-model",
                "base_url": f"http://127.0.0.1:{mock_port}",
                "wire_api": "chat_completions",
                "max_steps": 4,
            },
        )
        turn_id = turn["turn_id"]
        print(f"3) Submitted async turn: {turn_id}")

        request_id = ""
        for _ in range(80):
            snap = http_json(f"{base_url}/v1/turns/{turn_id}")
            if snap["status"] == "waiting_approval":
                request_id = snap["pending_approvals"][0]["request_id"]
                print(
                    f"4) Turn paused for approval: request_id={request_id} tool={snap['pending_approvals'][0]['tool_name']}"
                )
                break
            time.sleep(0.05)

        before = read_sse_events(f"{base_url}/v1/turns/{turn_id}/events?follow=false")
        last_seq = before[-1][0]
        print(f"5) SSE events before approval ({len(before)}): {[e[1] for e in before]}")

        approved = http_json(
            f"{base_url}/v1/turns/{turn_id}/approvals/{request_id}",
            method="POST",
            payload={"decision": "approve"},
        )
        print(f"6) Approved tool call: ok={approved['ok']}")

        resumed = read_sse_events(
            f"{base_url}/v1/turns/{turn_id}/events?timeout_ms=5000",
            last_event_id=last_seq,
        )
        print(
            f"7) Resumed SSE after Last-Event-ID={last_seq}: {[e[1] for e in resumed]}"
        )
        final_snap = http_json(f"{base_url}/v1/turns/{turn_id}")
        print(f"8) Final status={final_snap['status']} answer={final_snap['answer']!r}")
    finally:
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
        mock_server.shutdown()
        shutil.rmtree(tmpdir, ignore_errors=True)


if __name__ == "__main__":
    main()
