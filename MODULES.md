# OpenHarness Modules

OpenHarness is organized into 7 layered Rust crates under `crates/` with a strict acyclic dependency graph, paired with a single-file embedded Web Console and zero-dependency host SDKs:

```text
openharness-cli  ──▶  openharness-http  ──▶  openharness-core
                                               ├──▶ openharness-provider ──▶ openharness-protocol
                                               ├──▶ openharness-session  ──▶ openharness-protocol
                                               └──▶ openharness-tools    ──▶ openharness-protocol
```

## Rust Workspace Crates

| Directory | Crate | Ownership |
| --- | --- | --- |
| `crates/protocol` | `openharness-protocol` | Shared message, tool, permission (`PermissionManager`), task contract, `KernelProtection`, and Sidecar SSE event types |
| `crates/provider` | `openharness-provider` | OpenAI (Chat Completions + Responses), Anthropic, and Gemini adapters, typed `ProviderErrorKind`, bounded `Retry-After` `RetryPolicy`, multi-endpoint `FailoverChain`, and `NormalizedUsage` accounting |
| `crates/session` | `openharness-session` | Cross-process `SessionLease` & monotonic `FencingToken`s, crash-safe `JsonlWal` torn-tail recovery, `EffectReceiptStore` idempotent tool receipts, JSONL session ledger, and folded `artifacts/` store |
| `crates/tools` | `openharness-tools` | `WorkspaceBoundary` canonical path/symlink jail & credential-file guard, deterministic `SecretRedactor`, `SubprocessEnvPolicy`, `CommandPolicy`, shell-free `cluster_exec`, streaming `log_window`, built-in workspace tools (`read`, `write`, `edit`, `glob`, `grep`, `ls`, `bash`, `web_fetch`, `code_search`, `read_artifact`, `todoread`, `todowrite`), and MCP bridge |
| `crates/core` | `openharness-core` | Deterministic `ContextPack`, multi-turn `MicroCompactor`, oversized tool-output folding + pair integrity, `ExecutionGuard` (adaptive step budgets, remaining-step warnings, repeat & read-heavy loop guards, approval gate, closeout verification), `VerifiedAssetBundle`, command-policy checks and remediation receipts, eight built-in `PRESETS` (`open-evolve`, `coding-sandbox`, `repo-doctor`, `guarded-fix`, `log-triage`, `k8s-triage`, `gpu-doctor`, `airgap-diag`), and unified leased `AgentLoop` |
| `crates/http` | `openharness-http` | Zero-framework HTTP/SSE sidecar server (`TcpListener`), `GET /` & `/studio` Web Console serving, `GET /v1/presets`, read-only `GET /v1/policy`, `403 policy_override_forbidden` for attempts to relax host or session policy, cursor-resumable SSE streams (`Last-Event-ID` / `?cursor=`), inline approval pause/resume, `409 lease_conflict` admission fencing, and startup recovery |
| `crates/cli` | `openharness-cli` | Single `openharness` binary exposing `init` (workspace TOML and Kubernetes RBAC/Pod examples), `serve`, `run`, `doctor` with `--bundle` verification, and `session` |

The [snapshot and trajectory contracts](ARCHITECTURE.md) describe the handoff to the evaluator. [Scenario bundles](bundles/) contain the eight embedded TOML presets, prompts and cluster policies.

## Web Console, Embed SDKs & Playbooks

| Path | Component | Ownership |
| --- | --- | --- |
| [crates/http/assets/studio.html](crates/http/assets/studio.html) | `OpenHarness Studio` | Single-file (<55 KB, zero external dependencies) interactive Web Console with paper-light / soft-dark themes, bilingual ZH/EN toggle, one-click scenario preset cards, policy block counts, remediation approval cards, paginated artifact slice viewer, and `kernel_protection` telemetry |
| [sdk/python/openharness.py](sdk/python/openharness.py) | Python Embed SDK | Pure-stdlib (`urllib`, `json`) 5-line Python Sidecar client (`OpenHarnessClient`, `get_policy`, `run_with_approval`, `stream_events`, `read_artifact`) |
| [sdk/python/test_openharness_sdk.py](sdk/python/test_openharness_sdk.py) | Python SDK Tests | Contract unit tests and live subprocess E2E integration tests against `openharness serve` |
| [sdk/ts/openharness.ts](sdk/ts/openharness.ts) | TypeScript Embed SDK | Standard Web `fetch` 5-line TypeScript client (`OpenHarnessClient`, `getPolicy`, `runWithApproval`, `streamEvents`, `readArtifact`) for Node 18+, Bun, Deno, Next.js, Tauri, and browsers |
| [examples/03_guarded_repo_bugfix.py](examples/03_guarded_repo_bugfix.py) | Flagship Offline Demo | Zero-API-key end-to-end demo covering `.env` boundary protection, `SecretRedactor`, inline `write`/`bash` approvals, and `required_commands` closeout verification |
| [doc/scenarios.md](doc/scenarios.md) | Scenario Playbooks | CLI, Web Studio, and 5-line Python/TypeScript walkthroughs for eight presets, Kubernetes RBAC generation and verified assets |

## Embedding Boundaries

- **Interactive Web Studio**: run `openharness init && openharness serve` and open `http://127.0.0.1:8787/` (or override the asset path via `OPENHARNESS_STUDIO_HTML`).
- **Process sidecar + 5-line SDK embedding**: spawn or connect to `openharness serve` from any host service, desktop app, or web backend via [sdk/python/openharness.py](sdk/python/openharness.py), [sdk/ts/openharness.ts](sdk/ts/openharness.ts), or raw HTTP JSON + SSE ([doc/sidecar-api.md](doc/sidecar-api.md)).
- **Rust library embedding**: depend directly on `openharness-core` (and optionally `openharness-http` to spawn an in-process sidecar via `SidecarServer::spawn`).
