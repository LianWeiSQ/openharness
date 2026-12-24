#!/usr/bin/env python3
"""Example 4 (Experiment Group G3): 20-Round `SIGKILL` (`kill -9`) Chaos Recovery Benchmark.

Destructive fault-injection benchmark against a real `./target/release/openharness serve`
binary in an isolated `/tmp` sandbox (zero external dependencies, zero API keys).

Per round (`1..=rounds`, default 20):
1. Starts `openharness serve` (PID A) and submits an async multi-step mutating turn on a
   durable session (`write` checkpoint + duplicate `bash` append testing `EffectReceiptStore`).
2. Reads initial live SSE cursor (`sequence = 1`), waits until Step 1 commits its disk mutation
   and enters Step 2, adds randomized jitter, and kills PID A with `os.kill(pid, signal.SIGKILL)`.
3. Injects unterminated torn trailing JSONL fragments (simulating `SIGKILL` mid-`write(2)`)
   across active session WAL files (`transcript.jsonl`, `lifecycle.jsonl`,
   `effects/receipts.jsonl`, and `turns/<turn_id>.events.jsonl`).
4. Simulates orphaned lease TTL expiry and immediately restarts a fresh `openharness serve`
   (PID B) on the exact same `--workspace` and `--session-root`, measuring startup recovery
   latency and verifying all three G3 invariants:
   - Metric 1 (WAL Self-Healing & Honest Convergence): 100% `/healthz` & `/v1/sessions/{id}`
     deserialization success, 0% JSONL corruption, crashed turn marked `interrupted`.
   - Metric 2 (Lease Fencing & Expired-Lease Takeover): live concurrent turn rejected with
     `HTTP 409 lease_conflict`; recovery turn takes over the same `session_id` with strictly
     monotonic `lease_fencing_token` (`token_after == token_before + 1`) and ordered messages.
   - Metric 3 (Idempotent Side-Effects & `Last-Event-ID` SSE Resume): `EffectReceiptStore`
     and turn idempotency prevent duplicate mutations (`0` duplicate lines in `side_effects.log`),
     and `Last-Event-ID` cursor resume returns all committed pre-crash Step 1 events.

Usage:
    python3 examples/04_kill9_chaos_recovery_benchmark.py --rounds 20
    python3 examples/04_kill9_chaos_recovery_benchmark.py --rounds 20 --json-out /tmp/g3_report.json
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
from pathlib import Path
import random
import shutil
import signal
import socket
import socketserver
import statistics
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

from openharness import OpenHarnessClient, OpenHarnessError  # noqa: E402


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


class _ThreadingTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True


class _ChaosCoordinator:
    """Thread-safe state shared between the benchmark harness and scripted Mock Provider."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.step_counts: dict[str, int] = {}
        self.step2_entered = threading.Event()
        self.step2_release = threading.Event()
        self.recover_hold_entered = threading.Event()
        self.recover_hold_release = threading.Event()
        self.active_crash_marker = ""
        self.active_recover_marker = ""

    def reset_for_round(self, round_idx: int) -> tuple[str, str]:
        with self.lock:
            crash_marker = f"G3_CRASH_ROUND_{round_idx:02d}"
            recover_marker = f"G3_RECOVER_ROUND_{round_idx:02d}"
            self.active_crash_marker = crash_marker
            self.active_recover_marker = recover_marker
            self.step_counts[crash_marker] = 0
            self.step_counts[recover_marker] = 0
            self.step2_entered.clear()
            self.step2_release.clear()
            self.recover_hold_entered.clear()
            self.recover_hold_release.clear()
            return crash_marker, recover_marker


def _make_mock_handler(coord: _ChaosCoordinator) -> type[http.server.BaseHTTPRequestHandler]:
    class ChaosMockProvider(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            return

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length).decode("utf-8", errors="replace")
            body = json.loads(raw)
            messages = body.get("messages", [])
            last_user = ""
            for msg in reversed(messages):
                if msg.get("role") == "user":
                    content = str(msg.get("content", ""))
                    if content.startswith("G3_"):
                        last_user = content
                        break

            with coord.lock:
                step = coord.step_counts.get(last_user, 0) + 1
                coord.step_counts[last_user] = step

            if last_user.startswith("G3_CRASH_ROUND_"):
                round_tag = last_user.rsplit("_", 1)[-1]
                if step == 1:
                    # Step 1: 1 file write + 2 identical mutating bash calls in the same step
                    # so EffectReceiptStore commits on call 1 and replays receipt on call 2!
                    cmd = f"echo r{round_tag}_committed >> side_effects.log"
                    calls = [
                        (
                            f"call_w_{round_tag}",
                            "write",
                            {
                                "file_path": f"checkpoints/r{round_tag}.txt",
                                "content": f"checkpoint-round-{round_tag}\n",
                            },
                        ),
                        (f"call_b1_{round_tag}", "bash", {"command": cmd}),
                        (f"call_b2_{round_tag}", "bash", {"command": cmd}),
                    ]
                    payload = self._tool_calls_payload(f"crash-{round_tag}-s1", calls)
                else:
                    # Step 2: Step 1 side effects & WAL frames are now on disk; notify SIGKILL injector!
                    coord.step2_entered.set()
                    coord.step2_release.wait(timeout=3.0)
                    payload = self._text_payload(
                        f"crash-{round_tag}-s2", f"should-be-killed-before-finishing-{round_tag}"
                    )
            elif last_user.startswith("G3_RECOVER_ROUND_"):
                round_tag = last_user.rsplit("_", 1)[-1]
                if step == 1:
                    # Hold briefly until the harness fires a concurrent turn to verify 409 lease_conflict
                    coord.recover_hold_entered.set()
                    coord.recover_hold_release.wait(timeout=3.0)
                    payload = self._tool_calls_payload(
                        f"rec-{round_tag}-s1",
                        [
                            (
                                f"call_rec_w_{round_tag}",
                                "write",
                                {
                                    "file_path": f"checkpoints/r{round_tag}_recovered.txt",
                                    "content": f"recovered-round-{round_tag}\n",
                                },
                            )
                        ],
                    )
                else:
                    payload = self._text_payload(
                        f"rec-{round_tag}-s2", f"RECOVERED_OK_R{round_tag}"
                    )
            else:
                payload = self._text_payload("fallback", "ok")

            encoded = json.dumps(payload).encode("utf-8")
            try:
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)
            except (BrokenPipeError, ConnectionResetError):
                # Expected when SIGKILL terminates `openharness serve` mid-socket-read!
                return

        @staticmethod
        def _tool_calls_payload(
            resp_id: str, calls: list[tuple[str, str, dict[str, Any]]]
        ) -> dict[str, Any]:
            return {
                "id": resp_id,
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
                "usage": {"prompt_tokens": 36, "completion_tokens": 18},
            }

        @staticmethod
        def _text_payload(resp_id: str, text: str) -> dict[str, Any]:
            return {
                "id": resp_id,
                "choices": [
                    {
                        "finish_reason": "stop",
                        "message": {"role": "assistant", "content": text},
                    }
                ],
                "usage": {"prompt_tokens": 44, "completion_tokens": 12},
            }

    return ChaosMockProvider


def _spawn_sidecar(
    bin_path: Path, port: int, workspace: Path, session_root: Path
) -> subprocess.Popen[bytes]:
    return subprocess.Popen(
        [
            str(bin_path),
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--workspace",
            str(workspace),
            "--session-root",
            str(session_root),
            "--permission",
            "full",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def _wait_sidecar_ready(
    client: OpenHarnessClient, proc: subprocess.Popen[bytes], timeout_s: float = 5.0
) -> dict[str, Any]:
    deadline = time.perf_counter() + timeout_s
    last_err: Exception | None = None
    while time.perf_counter() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"openharness serve exited prematurely (rc={proc.returncode})")
        try:
            health = client.health()
            if health.get("ok"):
                return health
        except Exception as exc:
            last_err = exc
        time.sleep(0.01)
    raise RuntimeError(f"openharness serve failed health check within {timeout_s}s: {last_err}")


def _terminate_cleanly(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=3)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=2)


def _inject_torn_wal_tails(
    session_dir: Path, turn_id: str, round_idx: int, rng: random.Random
) -> list[str]:
    """Appends non-newline-terminated partial JSON bytes to active WAL files."""
    candidates = [
        session_dir / "transcript.jsonl",
        session_dir / "lifecycle.jsonl",
        session_dir / "effects" / "receipts.jsonl",
        session_dir / "turns" / f"{turn_id}.events.jsonl",
    ]
    existing = [p for p in candidates if p.is_file()]
    if not existing:
        return []
    count = rng.randint(1, len(existing))
    chosen = rng.sample(existing, k=count)
    injected: list[str] = []
    for wal_file in chosen:
        torn_fragment = (
            f'{{"schema_version":"torn.frame.v1","round":{round_idx},"partial":"sigkill_mid_write'
        ).encode("utf-8")
        with wal_file.open("ab") as fh:
            fh.write(torn_fragment)
            fh.flush()
        injected.append(str(wal_file.relative_to(session_dir)))
    return injected


def _verify_all_jsonl_clean(session_dir: Path) -> tuple[bool, int]:
    """Verifies every `.jsonl` file in `session_dir` parses 100% cleanly line-by-line."""
    parsed_lines = 0
    for jsonl_path in session_dir.rglob("*.jsonl"):
        raw_text = jsonl_path.read_text(encoding="utf-8")
        for line in raw_text.splitlines():
            if not line.strip():
                continue
            _ = json.loads(line)
            parsed_lines += 1
    return True, parsed_lines


def _expire_orphaned_leases(session_dir: Path) -> int:
    """Fast-forwards orphaned session and execution lease `expires_at_ms` to simulate TTL expiry."""
    now_ms = int(time.time() * 1000)
    lease_file = session_dir / "lease.json"
    data = json.loads(lease_file.read_text(encoding="utf-8"))
    assert data.get("active") is True, f"expected orphaned active lease after SIGKILL: {data}"
    token_before = int(data["fencing_token"])
    data["expires_at_ms"] = now_ms - 5
    tmp_path = session_dir / "lease.json.chaos_tmp"
    tmp_path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    os.replace(tmp_path, lease_file)

    lifecycle_path = session_dir / "lifecycle.jsonl"
    if lifecycle_path.is_file():
        updated_lines: list[str] = []
        for raw_line in lifecycle_path.read_text(encoding="utf-8").splitlines():
            if not raw_line.strip():
                continue
            ev = json.loads(raw_line)
            rec = ev.get("record") or {}
            rec_lease = rec.get("lease")
            if isinstance(rec_lease, dict) and "expires_at_ms" in rec_lease:
                rec_lease["expires_at_ms"] = now_ms - 5
            updated_lines.append(json.dumps(ev, separators=(",", ":")))
        tmp_lc = session_dir / "lifecycle.jsonl.chaos_tmp"
        tmp_lc.write_text("\n".join(updated_lines) + "\n", encoding="utf-8")
        os.replace(tmp_lc, lifecycle_path)
    return token_before


def run_benchmark(rounds: int = 20, seed: int = 20261224) -> dict[str, Any]:
    if rounds < 1:
        raise ValueError("--rounds must be >= 1")

    bin_path = _resolve_binary()
    rng = random.Random(seed)
    coord = _ChaosCoordinator()
    mock_server = _ThreadingTCPServer(("127.0.0.1", 0), _make_mock_handler(coord))
    mock_port = int(mock_server.server_address[1])
    mock_url = f"http://127.0.0.1:{mock_port}"
    threading.Thread(target=mock_server.serve_forever, daemon=True).start()

    sandbox_root = Path(tempfile.mkdtemp(prefix="oh-g3-kill9-chaos-"))
    workspace = sandbox_root / "workspace"
    session_root = sandbox_root / "sessions"
    workspace.mkdir(parents=True, exist_ok=True)
    session_root.mkdir(parents=True, exist_ok=True)

    active_procs: list[subprocess.Popen[bytes]] = []
    created_sessions: set[str] = set()
    round_records: list[dict[str, Any]] = []

    try:
        for r in range(1, rounds + 1):
            # Rotate across 4 durable sessions so each session survives multiple consecutive kill -9 cycles
            session_id = f"sess_g3_{(r - 1) % 4 + 1:02d}"
            crash_turn_id = f"turn_crash_r{r:02d}"
            recover_turn_id = f"turn_recover_r{r:02d}"
            crash_prompt, recover_prompt = coord.reset_for_round(r)

            # 1) Launch Sidecar Instance A
            port_a = _find_free_port()
            proc_a = _spawn_sidecar(bin_path, port_a, workspace, session_root)
            active_procs.append(proc_a)
            client_a = OpenHarnessClient(f"http://127.0.0.1:{port_a}", timeout=5.0)
            _wait_sidecar_ready(client_a, proc_a)

            if session_id not in created_sessions:
                client_a.create_session(
                    session_id=session_id,
                    title=f"G3 Chaos Session {session_id}",
                    permission_ruleset="full",
                )
                created_sessions.add(session_id)

            # 2) Start multi-step mutating Turn A
            client_a.start_turn(
                session_id,
                crash_prompt,
                turn_id=crash_turn_id,
                async_mode=True,
                permission_ruleset="full",
                provider="openai",
                model="chaos-mock-v1",
                base_url=mock_url,
                wire_api="chat_completions",
                max_steps=6,
            )

            # Wait until Step 1 has flushed disk mutations/receipts/events and entered Step 2
            if not coord.step2_entered.wait(timeout=5.0):
                raise RuntimeError(f"Round {r}: Turn A did not reach Step 2 before timeout")

            # Capture pre-crash initial cursor (`sequence = 1`) before SIGKILL
            early_events = list(
                client_a.stream_events(crash_turn_id, cursor=0, follow=False)
            )
            pre_crash_cursor = 1 if early_events else 0

            # Randomized mid-flight jitter (2..18 ms), then real OS `SIGKILL` (`kill -9`)!
            time.sleep(rng.uniform(0.002, 0.018))
            pid_killed = proc_a.pid
            os.kill(pid_killed, signal.SIGKILL)
            exit_rc = proc_a.wait(timeout=3.0)
            coord.step2_release.set()
            assert exit_rc == -int(signal.SIGKILL), f"expected SIGKILL rc, got {exit_rc}"

            session_dir = session_root / session_id
            fencing_token_before = _expire_orphaned_leases(session_dir)
            torn_targets = _inject_torn_wal_tails(session_dir, crash_turn_id, r, rng)

            # 3) Immediately restart fresh Sidecar Instance B on the SAME workspace & session_root
            port_b = _find_free_port()
            t_rec_start = time.perf_counter()
            proc_b = _spawn_sidecar(bin_path, port_b, workspace, session_root)
            active_procs.append(proc_b)
            client_b = OpenHarnessClient(f"http://127.0.0.1:{port_b}", timeout=5.0)
            health_b = _wait_sidecar_ready(client_b, proc_b)
            sess_snap_after_crash = client_b.get_session(session_id)
            recovery_ms = (time.perf_counter() - t_rec_start) * 1000.0

            # Verify Metric 1: WAL torn-tail healing & honest `interrupted` convergence
            wal_clean, valid_wal_lines = _verify_all_jsonl_clean(session_dir)
            crashed_turn_snap = client_b.get_turn(crash_turn_id)
            exec_map = sess_snap_after_crash.get("executions") or {}
            exec_rec = exec_map.get(crash_turn_id) or {}
            wal_healed_ok = (
                bool(health_b.get("ok"))
                and int(health_b.get("recovered_turns", 0)) >= 1
                and wal_clean
                and crashed_turn_snap.get("status") == "interrupted"
                and crashed_turn_snap.get("stop_reason") == "interrupted"
                and exec_rec.get("recovery") in {"retry", "interrupt", "resume"}
            )

            # Verify Metric 2: Expired-lease monotonic takeover (+1) + live 409 lease_conflict fencing
            client_b.start_turn(
                session_id,
                recover_prompt,
                turn_id=recover_turn_id,
                async_mode=True,
                permission_ruleset="full",
                provider="openai",
                model="chaos-mock-v1",
                base_url=mock_url,
                wire_api="chat_completions",
                max_steps=6,
            )
            if not coord.recover_hold_entered.wait(timeout=5.0):
                raise RuntimeError(f"Round {r}: Recovery turn did not enter Step 1")

            fenced_409 = False
            try:
                client_b.start_turn(
                    session_id,
                    "concurrent_intruder",
                    turn_id=f"turn_intruder_r{r:02d}",
                    async_mode=True,
                    provider="openai",
                    model="chaos-mock-v1",
                    base_url=mock_url,
                )
            except OpenHarnessError as exc:
                fenced_409 = exc.status_code == 409 and exc.code == "lease_conflict"
            finally:
                coord.recover_hold_release.set()

            for _ in range(150):
                rec_snap = client_b.get_turn(recover_turn_id)
                if rec_snap.get("status") in {"completed", "failed", "incomplete"}:
                    break
                time.sleep(0.02)

            fencing_token_after = int(
                (rec_snap.get("kernel_protection") or {}).get("lease_fencing_token", 0)
            )
            sess_final = client_b.get_session(session_id)
            final_msgs = sess_final.get("messages") or []
            lease_takeover_ok = (
                fenced_409
                and rec_snap.get("status") == "completed"
                and f"RECOVERED_OK_R{r:02d}" in str(rec_snap.get("answer", ""))
                and fencing_token_after == fencing_token_before + 1
                and len(final_msgs) >= 2
                and (workspace / "checkpoints" / f"r{r:02d}_recovered.txt").is_file()
            )

            # Verify Metric 3a: Idempotent retry + EffectReceiptStore prevented duplicate bash mutation
            retry_snap = client_b.start_turn(
                session_id,
                crash_prompt,
                turn_id=crash_turn_id,
                async_mode=False,
                permission_ruleset="full",
                provider="openai",
                model="chaos-mock-v1",
                base_url=mock_url,
                wire_api="chat_completions",
            )
            side_effects_path = workspace / "side_effects.log"
            effect_lines = (
                side_effects_path.read_text(encoding="utf-8").splitlines()
                if side_effects_path.is_file()
                else []
            )
            round_effect_occurrences = sum(
                1 for ln in effect_lines if ln.strip() == f"r{r:02d}_committed"
            )

            # Verify Metric 3b: SSE `Last-Event-ID` cursor resume recovers all committed Step 1 events
            resumed_events = list(
                client_b.stream_events(
                    crash_turn_id, cursor=pre_crash_cursor, follow=False
                )
            )
            receipt_hits_in_events = max(
                (
                    int(
                        (ev.get("params") or {})
                        .get("kernel_protection", {})
                        .get("effect_receipt_hits", 0)
                    )
                    for ev in resumed_events
                ),
                default=0,
            )
            idempotency_and_sse_ok = (
                retry_snap.get("status") == "interrupted"
                and round_effect_occurrences == 1
                and receipt_hits_in_events >= 1
                and len(resumed_events) >= 4
                and all(int(ev.get("sequence", 0)) > pre_crash_cursor for ev in resumed_events)
            )

            _terminate_cleanly(proc_b)

            round_passed = wal_healed_ok and lease_takeover_ok and idempotency_and_sse_ok
            round_records.append(
                {
                    "round": r,
                    "session_id": session_id,
                    "killed_pid": pid_killed,
                    "torn_wal_files_injected": torn_targets,
                    "valid_wal_lines_after_heal": valid_wal_lines,
                    "recovery_ms": round(recovery_ms, 2),
                    "fencing_token_before": fencing_token_before,
                    "fencing_token_after": fencing_token_after,
                    "concurrent_409_fenced": fenced_409,
                    "effect_occurrences_on_disk": round_effect_occurrences,
                    "effect_receipt_hits": receipt_hits_in_events,
                    "resumed_sse_events": len(resumed_events),
                    "wal_healed_ok": wal_healed_ok,
                    "lease_takeover_ok": lease_takeover_ok,
                    "idempotency_and_sse_ok": idempotency_and_sse_ok,
                    "passed": round_passed,
                }
            )
    finally:
        for proc in active_procs:
            _terminate_cleanly(proc)
        mock_server.shutdown()
        mock_server.server_close()
        shutil.rmtree(sandbox_root, ignore_errors=True)

    latencies = [float(rec["recovery_ms"]) for rec in round_records]
    sorted_lat = sorted(latencies)
    p95_idx = min(len(sorted_lat) - 1, max(0, int(len(sorted_lat) * 0.95) - 1))
    passed_rounds = sum(1 for rec in round_records if rec["passed"])
    wal_ok_count = sum(1 for rec in round_records if rec["wal_healed_ok"])
    lease_ok_count = sum(1 for rec in round_records if rec["lease_takeover_ok"])
    idem_ok_count = sum(1 for rec in round_records if rec["idempotency_and_sse_ok"])
    dup_effects = sum(
        max(0, int(rec["effect_occurrences_on_disk"]) - 1) for rec in round_records
    )

    return {
        "experiment_group": "G3_kill9_chaos_fault_injection",
        "binary": str(bin_path),
        "rounds": rounds,
        "seed": seed,
        "passed_rounds": passed_rounds,
        "success_rate_pct": round((passed_rounds / rounds) * 100.0, 2),
        "ledger_corruption_rate_pct": round(
            ((rounds - wal_ok_count) / rounds) * 100.0, 2
        ),
        "metrics": {
            "wal_self_heal_and_recovery_passed": wal_ok_count,
            "lease_fencing_and_takeover_passed": lease_ok_count,
            "idempotency_and_sse_resume_passed": idem_ok_count,
            "duplicate_side_effects_total": dup_effects,
            "effect_receipt_replay_hits_total": sum(
                int(rec["effect_receipt_hits"]) for rec in round_records
            ),
            "recovery_latency_ms": {
                "mean": round(statistics.mean(latencies), 2),
                "median": round(statistics.median(latencies), 2),
                "min": round(min(latencies), 2),
                "p95": round(sorted_lat[p95_idx], 2),
                "max": round(max(latencies), 2),
            },
        },
        "rounds_detail": round_records,
    }


def _print_summary_table(report: dict[str, Any]) -> None:
    rounds = report["rounds"]
    m = report["metrics"]
    lat = m["recovery_latency_ms"]
    print("=" * 78)
    print(f"OpenHarness G3 Chaos Benchmark — {rounds}-Round SIGKILL (kill -9) Recovery")
    print("=" * 78)
    print(f"{'Metric':<46} | {'Result':<28}")
    print("-" * 78)
    print(
        f"{'Overall G3 Chaos Pass Rate':<46} | "
        f"{report['passed_rounds']}/{rounds} ({report['success_rate_pct']:.1f}%)"
    )
    print(
        f"{'1. WAL Torn-Tail Heal & Honest Convergence':<46} | "
        f"{m['wal_self_heal_and_recovery_passed']}/{rounds} (corruption {report['ledger_corruption_rate_pct']:.1f}%)"
    )
    print(
        f"{'2. Expired Lease Takeover & 409 Active Fencing':<46} | "
        f"{m['lease_fencing_and_takeover_passed']}/{rounds} (monotonic token +1)"
    )
    print(
        f"{'3. EffectReceipt Idempotency & SSE Resume':<46} | "
        f"{m['idempotency_and_sse_passed'] if 'idempotency_and_sse_passed' in m else m['idempotency_and_sse_resume_passed']}/{rounds} "
        f"(dup effects: {m['duplicate_side_effects_total']}, receipt hits: {m['effect_receipt_replay_hits_total']})"
    )
    print(
        f"{'Restart & WAL Recovery Latency (ms)':<46} | "
        f"mean={lat['mean']:.2f}  p50={lat['median']:.2f}  p95={lat['p95']:.2f}  max={lat['max']:.2f}"
    )
    print("=" * 78)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="G3 20-round SIGKILL (kill -9) chaos recovery benchmark for OpenHarness."
    )
    parser.add_argument(
        "--rounds", type=int, default=20, help="Number of SIGKILL chaos rounds (default: 20)"
    )
    parser.add_argument(
        "--seed", type=int, default=20261224, help="Deterministic RNG seed for jitter/WAL fault injection"
    )
    parser.add_argument(
        "--json-out", type=str, default="", help="Optional file path to write structured JSON benchmark report"
    )
    args = parser.parse_args()

    report = run_benchmark(rounds=args.rounds, seed=args.seed)
    _print_summary_table(report)

    if args.json_out:
        out_path = Path(args.json_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote structured G3 report to {out_path}")

    if report["passed_rounds"] != report["rounds"]:
        failed = [r for r in report["rounds_detail"] if not r["passed"]]
        raise SystemExit(f"G3 chaos benchmark failed rounds: {failed}")


if __name__ == "__main__":
    main()
