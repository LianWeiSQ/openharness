# OpenHarness Modules

OpenHarness is organized into 7 layered Rust crates under `crates/` with a strict acyclic dependency graph:

```text
openharness-cli  ──▶  openharness-http  ──▶  openharness-core
                                               ├──▶ openharness-provider ──▶ openharness-protocol
                                               ├──▶ openharness-session  ──▶ openharness-protocol
                                               └──▶ openharness-tools    ──▶ openharness-protocol
```

| Directory | Crate | Ownership |
| --- | --- | --- |
| `crates/protocol` | `openharness-protocol` | Shared message, tool, permission (`PermissionManager`), task contract, and Sidecar SSE event types |
| `crates/provider` | `openharness-provider` | OpenAI (Chat Completions + Responses), Anthropic, and Gemini payload builders, stream normalizers, and blocking HTTP client |
| `crates/session` | `openharness-session` | Durable JSONL session/message/part/event ledger, artifact store (`artifacts/<id>.txt`), and durable execution lifecycle & recovery |
| `crates/tools` | `openharness-tools` | Tool registry, governance manifest, built-in workspace tools (`read`, `write`, `edit`, `glob`, `grep`, `ls`, `bash`, `web_fetch`, `code_search`, `read_artifact`, `todoread`, `todowrite`), and MCP bridge (`mcp` module) |
| `crates/core` | `openharness-core` | Deterministic `ContextPack`, oversized tool-output folding + pair integrity, `ExecutionGuard` (adaptive step budgets, remaining-step warnings, repeat & read-heavy loop guards, closeout verification), and unified `AgentLoop` |
| `crates/http` | `openharness-http` | Zero-framework-bloat HTTP/SSE sidecar server (`TcpListener`), cursor-resumable SSE streams, approval gate suspension/resume, idempotent cancel, and startup turn recovery |
| `crates/cli` | `openharness-cli` | Single `openharness` binary exposing `serve`, `run`, `doctor`, and `session` |

## Embedding Boundaries

- **Rust library embedding**: depend on `openharness-core` (and optionally `openharness-http` to embed the sidecar server in-process via `SidecarServer::spawn`).
- **Process sidecar embedding**: run the single `openharness serve` binary and integrate over JSON HTTP + SSE (`Last-Event-ID`).
