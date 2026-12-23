# OpenHarness

An embeddable, lightweight Rust Agent Runtime kernel and HTTP/SSE sidecar packaged as a single `openharness` binary.

> **中文导览**：OpenHarness 是一个可嵌入的轻量 Rust Agent Runtime 内核与独立 HTTP/SSE Sidecar（单二进制 `openharness`）。核心聚焦于：确定性上下文预算与超长工具输出折叠（`ContextPack`）、运行时预算/防死循环/审批/终态产物护栏（`ExecutionGuard`），以及支持断连游标续传（`Last-Event-ID`）的标准 HTTP/SSE 持久回合服务。

## Architecture

```text
  Client / Host App / CLI / CI Script
                 │
                 ▼  HTTP JSON + SSE (Last-Event-ID resume)
  ┌──────────────────────────────────────────────────────────┐
  │  openharness (single binary: serve | run | doctor)       │
  │  ┌────────────────────────────────────────────────────┐  │
  │  │ openharness-http  (HTTP/SSE Sidecar & Turn Worker) │  │
  │  └─────────────────────────┬──────────────────────────┘  │
  │                            ▼                             │
  │  ┌────────────────────────────────────────────────────┐  │
  │  │ openharness-core  (AgentLoop, ContextPack,         │  │
  │  │                    ExecutionGuard, Folding)        │  │
  │  └───────┬──────────────────┬──────────────────┬──────┘  │
  │          ▼                  ▼                  ▼         │
  │  openharness-provider  openharness-session  openharness-tools
  │  (OpenAI / Anthropic   (Durable JSONL       (Built-in tools
  │   / Gemini adapters)    ledger & artifacts)  + MCP bridge)
  │          └──────────────────┴──────────────────┘         │
  │                            ▼                             │
  │                  openharness-protocol                    │
  │            (Contracts, Permissions, SSE Types)           │
  └──────────────────────────────────────────────────────────┘
```

## Core Capabilities

1. **Deterministic `ContextPack` & Oversized Tool-Output Folding**
   - Separates the durable session ledger on disk from the model-facing context projection.
   - When a tool or MCP call returns output above the configured threshold (default: `16 KiB` or `200` lines), raw output is persisted to a session artifact (`artifacts/<artifact_id>.txt`) and the model receives a head/tail summary, total byte/line counts, and paginated `read_artifact` instructions.
   - Enforces strict `tool_call` / `tool_result` pair integrity so context trimming never leaves orphaned tool results or dangling calls.
2. **`ExecutionGuard` Runtime Guardrails & Budgets**
   - **Adaptive step budgets** by task complexity (`quick=4`, `inspection=8`, `engineering=24`, `multi_file=36`, `benchmark=80`) with explicit `--max-steps` / `max_steps` override support.
   - **Remaining-step runtime warnings** (`remaining_tool_steps_low`) before tool budget exhaustion, reserving the final step for text-only convergence.
   - **Loop detection**: intercepts consecutive repeated identical tool calls (`repeat_tool_call_blocked`) and warns on read-heavy inspection streaks without edits or verification (`inspection_loop_detected`), resetting on mutation or post-patch verification.
   - **Permission rulesets, approval gate & closeout checks**: supports tool-level `allow / ask / deny` rules; suspends turns on `ask` with `turn/approval_requested` SSE events; verifies required closeout deliverables (`required_files`, `required_commands`) before marking a turn complete.
3. **Standard HTTP + SSE Sidecar & Durable Turn Recovery**
   - Pure-Rust HTTP/SSE server over `std::net::TcpListener` with zero external web framework overhead.
   - Durable append-only JSONL session and execution ledgers; SSE event streams support cursor resume via `Last-Event-ID` or `?cursor=`.

## Workspace Crates

See [MODULES.md](MODULES.md) for ownership details.

| Directory | Crate | Responsibility |
| --- | --- | --- |
| `crates/protocol` | `openharness-protocol` | Shared message/tool contracts, `PermissionManager`, SSE event envelopes |
| `crates/provider` | `openharness-provider` | OpenAI (Chat & Responses), Anthropic, Gemini adapters and HTTP client |
| `crates/session` | `openharness-session` | Durable JSONL session/execution ledgers, artifact store, recovery |
| `crates/tools` | `openharness-tools` | Workspace tools (`read`, `write`, `edit`, `glob`, `grep`, `ls`, `bash`, `web_fetch`, `read_artifact`) and MCP bridge |
| `crates/core` | `openharness-core` | `ContextPack`, tool-output folding, `ExecutionGuard`, unified `AgentLoop` |
| `crates/http` | `openharness-http` | HTTP/SSE sidecar server, approval pause/resume, idempotent cancel |
| `crates/cli` | `openharness-cli` | Single `openharness` binary (`serve`, `run`, `doctor`, `session`) |

## 30-Second Quickstart

### Build & Self-Check

```bash
cargo build --release --bin openharness

# Zero-secret environment, tool, MCP, and guardrail default check
./target/release/openharness doctor --format json
```

### Headless CLI Turn

```bash
export OPENAI_API_KEY="your-key"
./target/release/openharness run "List the crates in this workspace" --complexity inspection
```

### HTTP/SSE Sidecar

```bash
# Start sidecar
./target/release/openharness serve --host 127.0.0.1 --port 8787

# Health check
curl -s http://127.0.0.1:8787/healthz

# Create session
curl -s -X POST http://127.0.0.1:8787/v1/sessions \
  -H "Content-Type: application/json" \
  -d '{"title":"demo","permission_ruleset":"plan_only"}'
```

### Runnable Zero-Key Examples

Both Python examples use only the Python standard library and spin up a local mock provider endpoint so you can inspect the full sidecar lifecycle offline:

```bash
# Example 1: Session -> Async Turn -> SSE stream -> Approval Gate -> Last-Event-ID resume
python3 examples/01_sidecar_approval_sse.py

# Example 2: Oversized tool output folding -> Paginated artifact read -> Repeat-loop block
python3 examples/02_context_fold_and_guard.py

# Rust library embedding example
cargo run -p openharness-core --example embed_guard_and_fold
```

## HTTP / SSE API Quick Reference

Full schema details are in [doc/sidecar-api.md](doc/sidecar-api.md).

| Method & Path | Description |
| --- | --- |
| `GET /healthz` | Liveness check (`ok`, version, workspace, recovered turn count) |
| `POST /v1/sessions` | Create a durable session |
| `GET /v1/sessions` | List durable sessions |
| `GET /v1/sessions/{session_id}` | Read session state, messages, artifacts, and executions |
| `GET /v1/sessions/{session_id}/artifacts/{artifact_id}` | Read paginated slice (`?offset=&limit=`) of a folded tool output |
| `POST /v1/sessions/{session_id}/turns` | Submit a turn (`async: true` returns `202`, `async: false` blocks to completion) |
| `GET /v1/turns/{turn_id}` | Inspect turn status, pending approvals, warnings, closeout status, answer |
| `GET /v1/turns/{turn_id}/events` | SSE event stream (`Last-Event-ID` header or `?cursor=` resume, `?follow=false` snapshot) |
| `POST /v1/turns/{turn_id}/approvals/{request_id}` | Resolve a pending approval (`{"decision":"approve"\|"deny"}`) |
| `POST /v1/turns/{turn_id}/cancel` | Idempotent turn cancellation |

## Measured Footprint (v0.2 Refactor)

All figures below were measured directly on macOS arm64 (`rustc 1.96.0`, `cargo build --release --bin openharness`):

| Metric | Before (v0.1) | After (v0.2) | Delta |
| --- | --- | --- | --- |
| Workspace crates | 15 (+ standalone `desktop/src-tauri`) | 7 | -53.3% |
| Rust source & test LOC | 120,517 | 35,029 | -70.9% |
| Release binary size (`openharness`, stripped) | — (split `openagent` + `openagent-http-runtime` + `openagent-tui`) | 6,991,184 bytes (6.67 MiB) | Single binary |
| `openharness doctor --format json` startup | — | 6.21 ms median (3.55 ms min, 5 warm runs) | Sub-10 ms |
| Test suite (`cargo test --workspace`) | — | 103 unique tests (105 test runs), 0 failed | 100% pass |

## Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin openharness
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
