# OpenHarness

OpenHarness packages a Rust agent runtime, an HTTP/SSE sidecar and a browser console in one executable. It supports repository tasks, log analysis and policy-controlled cluster diagnostics.

> **中文导览** OpenHarness 将 Rust Agent Runtime、HTTP/SSE Sidecar 和 Studio 控台打包为单个可执行文件。六个预设涵盖代码仓体检、审批修复、日志排障、Kubernetes 排障、GPU 诊断和离线诊断。集群预设禁用自由 Shell，恢复操作须经审批。Python 和 TypeScript SDK 均无第三方运行时依赖。

---

## 30-Second Quickstart

Build the single `openharness` binary once (or place a prebuilt binary on `PATH`):

```bash
cargo build --release --bin openharness
```

### 1. Visual Studio Mode (Interactive Console & Inline Approval)

Initialize workspace defaults and start the Sidecar server:

```bash
./target/release/openharness init --preset guarded-fix
./target/release/openharness serve --host 127.0.0.1 --port 8787
```

Open **`http://127.0.0.1:8787/`** (or `/studio`) in your browser to load the bundled single-file **OpenHarness Studio** ([crates/http/assets/studio.html](crates/http/assets/studio.html), resolved from `OPENHARNESS_STUDIO_HTML`, workspace, or executable directory, with an embedded copy as fallback):

- Choose from six presets synced with `GET /v1/presets`. On a policy-locked sidecar, Studio shows the active profile and compatible preset.
- Inspect formatted tool arguments inline and click **Approve** or **Deny** whenever file edits or shell commands pause on an approval gate (`POST /v1/turns/{turn_id}/approvals/{request_id}`).
- Browse paginated, line-numbered raw slices of folded multi-thousand-line tool outputs in the right-hand drawer, alongside live `kernel_protection` counters, **Experience & Trace** provenance (`exp_id`, similarity score, and clickable `http://127.0.0.1:3000/trace/<id>` Langfuse trace links), and telemetry export counters.

### 2. 5-Line Host App Embedding (Zero-Dependency Python & TypeScript SDKs)

Drop [sdk/python/openharness.py](sdk/python/openharness.py) (Python stdlib `urllib`/`json` only) or [sdk/ts/openharness.ts](sdk/ts/openharness.ts) (standard Web `fetch` only—Node 18+, Bun, Deno, Next.js, Tauri, or browser) into any application with zero package installation:

**Python**:

```python
from openharness import OpenHarnessClient

client = OpenHarnessClient("http://127.0.0.1:8787")
turn = client.run_with_approval(
    "Fix the boundary bug in pricing.py and run unit tests.",
    preset="guarded-fix",
    required_commands=["python3 -m unittest test_pricing.py"],
    on_approval=lambda req: req["tool_name"] in {"write", "edit", "bash"},
)
print(turn["status"], turn["closeout_status"], turn["answer"])
```

**TypeScript**:

```ts
import { OpenHarnessClient } from "./sdk/ts/openharness";

const client = new OpenHarnessClient("http://127.0.0.1:8787");
const turn = await client.runWithApproval("Fix the boundary bug in pricing.py and run tests.", {
  preset: "guarded-fix",
  required_commands: ["npm test"],
  onApproval: async (req) => ["write", "edit", "bash"].includes(req.tool_name),
});
console.log(turn.status, turn.kernel_protection, turn.answer);
```

### 3. Headless CLI & CI Presets

```bash
# Zero-secret environment, provider, built-in tool, MCP, and guardrail check
./target/release/openharness doctor --format json

# Read-only repository health and risk scan
./target/release/openharness run "Scan repository structure and config risks" \
  --preset repo-doctor

# Guarded fix with ordered model failover, input token budget, and required verification command
./target/release/openharness run "Fix the off-by-one bug and verify tests pass" \
  --preset guarded-fix \
  --fallback-model gpt-4.1-mini \
  --context-budget 24000 \
  --require-cmd "cargo test" \
  --yes

# Large incident log triage with 8 KiB output folding and JSON outcome report
./target/release/openharness run "Isolate the first root-cause stack trace in server.log" \
  --preset log-triage \
  --format json
```

---

## Scenario Presets

Discoverable via `GET /v1/presets`, selectable via `--preset <name>`, `.openharness.toml`, or `"preset"` on `POST /v1/sessions` and `POST /v1/sessions/{id}/turns`. Host and session command policies constrain the request. Full walkthroughs are in [doc/scenarios.md](doc/scenarios.md).

| Preset | Permissions | Step Budget | Input Token Budget | Output Fold Threshold | Target Workflow |
| --- | --- | --- | --- | --- | --- |
| `repo-doctor` | `readonly` | `inspection` (`12` steps) | `16,384` tokens | `16 KiB` / `200` lines | Read-only repository layout, bug risk, and config inspection with secret redaction |
| `guarded-fix` | `plan_only` | `engineering` (`24` steps) | `32,000` tokens | `16 KiB` / `200` lines | Auto-allow reads; pause file edits and commands for approval; verify `required_commands` / `required_files` |
| `log-triage` | `readonly` | `inspection` (`12` steps) | `8,192` tokens | `8 KiB` / `120` lines | Multi-thousand-line error log triage with early folding and paginated `read_artifact` slices |
| `k8s-triage` | `plan_only` | `engineering` (16 steps) | 16,384 tokens | 8 KiB / 120 lines | Inspect workloads and approve targeted rollout recovery |
| `gpu-doctor` | `plan_only` | `engineering` (16 steps) | 16,384 tokens | 8 KiB / 120 lines | Investigate GPU faults and review node isolation requests |
| `airgap-diag` | `readonly` | `inspection` (14 steps) | 12,000 tokens | 8 KiB / 120 lines | Inspect local log windows and disk usage |

In a fresh workspace, `openharness init --preset k8s-triage --namespace prod-app` writes `.openharness.toml` and puts namespaced RBAC and Pod examples under `deploy/k8s/`. Review the namespace rules, workload patch permissions and deployment inputs before use. The [cluster playbooks](doc/scenarios.md#cluster-diagnostics) also describe GPU and offline diagnostics and the `.openharness` asset bundle format.

Start `openharness serve --preset k8s-triage` to lock the host. Query `GET /v1/policy` with Python `get_policy()` or TypeScript `getPolicy()`. Sessions and turns may narrow `allowed_namespaces`. Attempts to weaken the policy return `403 policy_override_forbidden`. Cluster presets disable free-form shell execution. Approved recovery uses structured arguments and a per-turn effect receipt.

---

## Defense-in-Depth Kernel Capabilities

| Subsystem | Landed Runtime Mechanisms |
| --- | --- |
| **`ContextPack` & `MicroCompactor`** | Decouples the on-disk session ledger from model-facing context projections. Oversized single-tool outputs are written to `artifacts/<artifact_id>.txt` and replaced with a head/tail digest plus paginated `read_artifact` instructions. Multi-turn `MicroCompactor` enforces input token budgets while preserving semantic anchors (closeout specs, succeeded verification commands, folded artifact IDs, and guard warnings) and strict `tool_call` / `tool_result` pair integrity. |
| **`ExecutionGuard` & Approval / Closeout Gates** | Adaptive step budgets (`quick=4`, `inspection=8`, `engineering=24`, `multi_file=36`, `benchmark=80`) with explicit `max_steps` override; pre-exhaustion `remaining_tool_steps_low` warnings reserving the final step for text-only synthesis; canonical `repeat_tool_call_blocked` and `inspection_loop_detected` loop guards; `allow / ask / deny` rules suspending `ask` calls via `turn/approval_requested`; closeout checks verifying `required_files` and `required_commands` before completion. |
| **`WorkspaceBoundary` & `SecretRedactor`** | Canonical path and symlink jail blocking parent traversal (`../`), out-of-root symlinks, symlink loops, and direct reads of sensitive credential files (`.env`, SSH private keys, `.git/credentials`, `auth.json`, `*.pem`). Deterministic `SecretRedactor` scrubs leaked API keys, GitHub/AWS/Bearer tokens, PEM keys, and URL credentials (`[REDACTED:...]`) before receipt storage, artifact folding, session persistence, and model projection. `SubprocessEnvPolicy` strips host secrets from child processes. |
| **`SessionLease`, Crash-Safe WAL & `EffectReceiptStore`** | Cross-process exclusive `SessionLease` with monotonic `FencingToken`s fences all session and turn writes—concurrent turn submissions against an active session fail closed with `HTTP 409` (`code: "lease_conflict"`, `active_lease`). `JsonlWal` automatically truncates `SIGKILL`-torn trailing frames on startup recovery, and `EffectReceiptStore` records idempotent tool execution receipts to prevent duplicate side effects across crash recovery. |
| **Provider Resilience & Normalized Usage** | Typed `ProviderErrorKind` classification (`rate_limited`, `transient_upstream`, `context_window_exceeded`, `authentication_failed`, `invalid_request`, `malformed_stream`), bounded exponential backoff honoring `Retry-After` headers, ordered multi-endpoint `FailoverChain` (`--fallback-model` / `fallback_models`), and cross-vendor `NormalizedUsage` accounting (`cached_input_tokens`, `cache_creation_input_tokens`, `uncached_input_tokens`, `reasoning_tokens`, `latency_ms`). |
| **Native Zero-Permission Experience Recall (`[experience]`)** | Hybrid BM25 + error-fingerprint retrieval over `.openharness/experiences.jsonl` with strict `min_similarity_threshold` gating, concise `max_chars_per_item` cap, cache-preserving `user_tail_guarded` placement (never altering tool permissions or system prompt prefixes by default), and end-to-end `source_trace_ids` provenance surfaced in `kernel_protection.recalled_experiences`, Studio UI, and Langfuse traces. |

---

## Native Experience Recall (`[experience]`)

OpenHarness supports optional, zero-permission experience retrieval from a local JSONL experience bank (`.openharness/experiences.jsonl`). Recalled items provide concise diagnostic hints without granting tool permissions, overriding `PermissionManager` rulesets, or mutating the static system prompt prefix (preserving upstream KV prompt caching when `placement = "user_tail_guarded"`).

Configure `[experience]` in `.openharness.toml` or pass per-session / per-turn overrides via the HTTP API and Python / TypeScript SDKs for controlled A/B and ablation runs:

```toml
[experience]
enabled = true
store_path = ".openharness/experiences.jsonl"
min_similarity_threshold = 0.60
top_k = 1
max_chars_per_item = 200
placement = "user_tail_guarded" # or "system_head" for placement ablation
include_guardrail = true
```

---

## Optional Langfuse telemetry

For a **self-hosted Langfuse v2/v3** deployment that accepts `POST /api/public/ingestion`, set `OPENHARNESS_LANGFUSE_PUBLIC_KEY` and `OPENHARNESS_LANGFUSE_SECRET_KEY` in the process environment. The shorter `LANGFUSE_PUBLIC_KEY` and `LANGFUSE_SECRET_KEY` names also work. With both keys present, `run` and `serve` automatically export redacted prompts, answers and observations. Check the destination before using a new workspace. [Langfuse Cloud retired this ingestion route for traces](https://langfuse.com/faq/all/deprecated-api-migration#ingestion).

Add this section after the flat settings in `.openharness.toml`. Set `enabled = false` to disable export even when keys are present.

```toml
[telemetry]
langfuse_host = "http://127.0.0.1:3000"
flush_interval_ms = 500
max_queue_size = 1024
```

Host precedence is `--langfuse-host`, `OPENHARNESS_LANGFUSE_HOST`, `LANGFUSE_HOST`, then the file and the loopback default above. Use HTTPS for remote endpoints. Run `openharness doctor --format json` to check the selected host and configuration. See [Sidecar telemetry](doc/sidecar-api.md#langfuse-telemetry) for correlation IDs and delivery counters.

## Architecture

```text
  Web Studio (/ , /studio)  │  5-Line Python & TS SDKs  │  CLI & CI (init | run | doctor)
                            └─────────────┬─────────────┘
                                          ▼  HTTP JSON + SSE (Last-Event-ID / ?cursor= resume)
  ┌───────────────────────────────────────────────────────────────────────────────────┐
  │  openharness (single Rust executable: init | serve | run | doctor | session)      │
  │  ┌─────────────────────────────────────────────────────────────────────────────┐  │
  │  │ openharness-http  (TcpListener Sidecar, /v1/presets, Studio UI, Approvals)  │  │
  │  └──────────────────────────────────────┬──────────────────────────────────────┘  │
  │                                         ▼                                         │
  │  ┌─────────────────────────────────────────────────────────────────────────────┐  │
  │  │ openharness-core  (Leased AgentLoop, Scenario Presets, ContextPack,         │  │
  │  │                    MicroCompactor, ToolOutputFolding, ExecutionGuard)       │  │
  │  └──────────────┬───────────────────────┬───────────────────────┬──────────────┘  │
  │                 ▼                       ▼                       ▼                 │
  │     openharness-provider       openharness-session      openharness-tools         │
  │     (OpenAI / Anthropic /      (SessionLease fencing,   (WorkspaceBoundary jail,  │
  │      Gemini, Retry-After        crash-safe JsonlWal,     SecretRedactor, env      │
  │      backoff, FailoverChain,    EffectReceiptStore,      scrubbing, built-in      │
  │      NormalizedUsage)           folded ArtifactStore)    tools + MCP bridge)      │
  │                 └───────────────────────┴───────────────────────┘                 │
  │                                         ▼                                         │
  │                               openharness-protocol                                │
  │              (Contracts, PermissionManager, KernelProtection, SSE)                │
  └───────────────────────────────────────────────────────────────────────────────────┘
```

---

## Repository Layout

See [MODULES.md](MODULES.md) and [doc/README.md](doc/README.md) for module boundaries and design docs.

| Path | Component | Responsibility |
| --- | --- | --- |
| `crates/protocol` | `openharness-protocol` | Message/tool schemas, `PermissionManager`, `KernelProtection`, Sidecar SSE envelopes |
| `crates/provider` | `openharness-provider` | OpenAI (Chat & Responses), Anthropic, Gemini adapters, `RetryPolicy`, `FailoverChain`, `NormalizedUsage` |
| `crates/session` | `openharness-session` | `SessionLease` fencing, `JsonlWal` recovery, `EffectReceiptStore`, JSONL session ledger, `artifacts/` store |
| `crates/tools` | `openharness-tools` | `WorkspaceBoundary` symlink jail, `SecretRedactor`, `SubprocessEnvPolicy`, built-in tools, MCP bridge |
| `crates/core` | `openharness-core` | `ContextPack`, `MicroCompactor`, output folding, `ExecutionGuard`, `PRESETS`, unified leased `AgentLoop` |
| `crates/http` | `openharness-http` | Zero-framework HTTP/SSE Sidecar, `/v1/presets` and `/v1/policy`, inline approval pause/resume, Studio HTML serving |
| `crates/cli` | `openharness-cli` | Single `openharness` CLI (`init`, `serve`, `run`, `doctor`, `session`) and `.openharness.toml` loader |
| [crates/http/assets/studio.html](crates/http/assets/studio.html) | `OpenHarness Studio` | Single-file (<55 KB, zero-CDN) bilingual paper/dark Web Console with inline approvals, Experience & Langfuse trace provenance, and artifact slice viewer |
| [sdk/python/openharness.py](sdk/python/openharness.py) | Python Embed SDK | Zero-dependency stdlib Python client (`OpenHarnessClient`, `run_with_approval`, `list_experiences`) + [test_openharness_sdk.py](sdk/python/test_openharness_sdk.py) |
| [sdk/ts/openharness.ts](sdk/ts/openharness.ts) | TypeScript Embed SDK | Zero-dependency Web `fetch` TypeScript client (`OpenHarnessClient`, `runWithApproval`, `listExperiences`) |
| [doc/scenarios.md](doc/scenarios.md) | Scenario Guide | End-to-end CLI, Web Studio, and 5-line Python/TS playbooks for repository, log and cluster diagnostics |

---

## Runnable Zero-Key Examples

All Python examples and SDK integration tests use only the Python standard library and spin up a local mock LLM server against a real `openharness serve` process—no external API keys required:

```bash
# Example 1: Durable session -> Async turn -> SSE stream -> Approval Gate -> Last-Event-ID resume
python3 examples/01_sidecar_approval_sse.py

# Example 2: Oversized tool output folding -> Paginated artifact slice -> ExecutionGuard repeat-loop block
python3 examples/02_context_fold_and_guard.py

# Example 3: Guarded Repo Bugfix (.env boundary block + secret redaction + patch/test approvals + closeout check)
python3 examples/03_guarded_repo_bugfix.py

# Example 4 (G3 Chaos Benchmark): 20 rounds of real mid-turn SIGKILL (kill -9) + torn WAL tail self-healing
python3 examples/04_kill9_chaos_recovery_benchmark.py --rounds 20

# Python SDK unit + live `openharness serve` E2E test suite
python3 -m unittest discover -s sdk/python -p 'test_*.py' -v

# Rust library in-process embedding example
cargo run -p openharness-core --example embed_guard_and_fold
```

---

## HTTP / SSE Sidecar Quick Reference

Complete request/response schemas, status codes, and SSE event payloads are documented in [doc/sidecar-api.md](doc/sidecar-api.md).

| Method & Path | Description |
| --- | --- |
| `GET /` (alias `GET /studio`) | Serve embedded **OpenHarness Studio** Web Console (`OPENHARNESS_STUDIO_HTML` or `crates/http/assets/studio.html`) |
| `GET /healthz` (alias `GET /api/health`) | Liveness probe (`ok`, `version`, `workspace`, `auth_required`, `recovered_turns`) |
| `GET /v1/presets` | List six scenario presets, command policy profiles and budget defaults |
| `GET /v1/policy` | Inspect host policy, read and approval rule IDs, and verified bundle metadata |
| `GET /v1/experiences` | List active experience bank entries (`exp_id`, `source_trace_ids`, `trigger_keywords`, `strategy`) |
| `POST /v1/sessions` | Create a durable session with optional `preset`, `command_policy_profile`, `allowed_namespaces`, `permission_ruleset`, `context_token_budget`, `fallback_models`, `experience`, `trace_id` |
| `GET /v1/sessions` | List persisted sessions |
| `GET /v1/sessions/{session_id}` | Inspect full session state, messages, folded `artifacts`, and `execution_id`-keyed `executions` map |
| `GET /v1/sessions/{session_id}/artifacts/{artifact_id}` | Read paginated line-numbered slice (`?offset=0&limit=100`) of a folded tool output |
| `POST /v1/sessions/{session_id}/turns` | Submit a turn (`202` async with `events_url`, `200` sync, or `409 lease_conflict` on concurrent active turn) |
| `GET /v1/turns/{turn_id}` | Read `TurnStateSnapshot` (`status`, `stop_reason`, `usage`, `kernel_protection`, `pending_approvals`, `warnings`, `answer`) |
| `GET /v1/turns/{turn_id}/events` | Stream `SidecarEvent` SSE frames with `Last-Event-ID` / `?cursor=` resume |
| `POST /v1/turns/{turn_id}/approvals/{request_id}` | Approve or deny a paused tool call (`{"decision":"approve"\|"deny","reason":"..."}`) |
| `POST /v1/turns/{turn_id}/cancel` | Idempotently cancel a running or approval-paused turn |

---

## Build & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin openharness
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
