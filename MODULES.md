# OpenHarness module map · v0.4.0

The [Cargo workspace](Cargo.toml) contains seven crates. The CLI, the HTTP/SSE sidecar and Rust embedders share the same turn loop. See [Architecture](ARCHITECTURE.md) for the execution sequence and file contracts.

## Workspace crates

The last column lists direct dependencies within the workspace. Short names refer to the corresponding `openharness-` crates.

| Crate and entry point | Responsibility | Depends on |
| --- | --- | --- |
| [openharness-protocol](crates/protocol/src/protocol.rs) | Message and tool types, `ToolResult`, permissions, usage, sidecar events and canonical JSON hashing | — |
| [openharness-provider](crates/provider/src/provider.rs) | Provider request adapters, streaming, tool call decoding, retries and failover | protocol |
| [openharness-session](crates/session/src/session_store.rs) | File-backed session ledger, leases, write-ahead log, execution state, effect receipts, artifacts and trajectory appends | protocol |
| [openharness-tools](crates/tools/src/toolkit.rs) | Built-in tool execution, workspace and command boundaries, subprocess limits, redaction and failure classification | protocol |
| [openharness-core](crates/core/src/lib.rs) | Snapshot verification, turn settings, context projection, guard checks, tools, telemetry and turn finalization | protocol, provider, session, tools |
| [openharness-http](crates/http/src/lib.rs) | HTTP/SSE server, session and turn state, approval decisions, event cursors and startup recovery | core, protocol, provider, session, tools |
| [openharness-cli](crates/cli/src/lib.rs) | The [openharness binary](crates/cli/src/main.rs) dispatches `init`, `doctor`, `run`, `serve`, `session` and `bundle` | http, core, protocol, provider, session, tools |

## Following a turn through the code

| Stage | Where to look |
| --- | --- |
| Host configuration | [CLI settings](crates/cli/src/config.rs) read workspace defaults, pins and flags. [HTTP options](crates/http/src/options.rs) validate session and turn overrides against host policy. |
| Snapshot selection | [presets.rs](crates/core/src/presets.rs) verifies disk defaults or embedded copies. [bundle.rs](crates/core/src/bundle.rs) validates files, roles and policy. [bundle_router.rs](crates/core/src/bundle_router.rs) resolves library inheritance, routing and quarantine. |
| Admission | [turn_lease.rs](crates/core/src/turn_lease.rs) acquires and renews the [session lease](crates/session/src/lease.rs). [permissions.rs](crates/protocol/src/permissions.rs) evaluates ordered rules. |
| Fingerprint | [config_fingerprint.rs](crates/core/src/config_fingerprint.rs) builds the effective configuration allowlist. [sidecar.rs](crates/protocol/src/sidecar.rs) defines `KernelProtection`, `SidecarEvent` and `canonical_json_fingerprint`. |
| Model context | [lib.rs](crates/core/src/lib.rs) builds `ContextPack`. [compaction.rs](crates/core/src/compaction.rs), [folding.rs](crates/core/src/folding.rs) and [experience.rs](crates/core/src/experience.rs) handle budgets, oversized output and opt-in recall. |
| Execution | [runtime.rs](crates/core/src/runtime.rs) runs the turn. [guard.rs](crates/core/src/guard.rs) enforces step, repetition and closeout checks. [turn_tools.rs](crates/core/src/turn_tools.rs) dispatches allowed calls and tracks effects. |
| Failures | [error_class.rs](crates/tools/src/error_class.rs) applies deterministic rules. [tool_error_class.rs](crates/protocol/src/tool_error_class.rs) defines the nine legal values. Core records `error_class` and increments `tool_error_classes`. |
| Finalization | [watchdog.rs](crates/core/src/watchdog.rs) assesses degradation. Core emits StandardTrajectory 2.1 and a terminal event. [session_store.rs](crates/session/src/session_store.rs) appends the row under the lease. |
| Recovery and restore | [wal.rs](crates/session/src/wal.rs), [durable_engine.rs](crates/session/src/durable_engine.rs) and [effect_receipts.rs](crates/session/src/effect_receipts.rs) handle interrupted work. [bundle_cmd.rs](crates/cli/src/bundle_cmd.rs) verifies and restores an operator-selected snapshot. |

## Snapshot assets

The three `openharness.bundle.v3` roots are [guarded-fix](bundles/guarded-fix/), [repo-doctor](bundles/repo-doctor/) and [sandbox](bundles/sandbox/). Each contains `manifest.json`, `preset.toml`, `system_prompt.txt` and `policy.toml`. External v3 directories can also include `BundleFileRole::Skills` (`skills`) for individually listed files under `skills/` and `BundleFileRole::ToolDescriptions` (`tool_descriptions`) for `tool_descriptions.json`. [CLI integration tests](crates/cli/tests/support/bundle_v3.rs) exercise verification, overrides and fingerprinting against a loopback model.

## Embedding and examples

- **Rust** — [The embedding example](crates/core/examples/embed_guard_and_fold.rs) runs `run_agent_turn` with a scripted driver. Use `SidecarServer::spawn` for an in-process HTTP server.
- **Python** — [OpenHarnessClient](sdk/python/openharness.py) uses the standard library. [Tests](sdk/python/test_openharness_sdk.py) cover the client and a live local sidecar.
- **TypeScript** — [OpenHarnessClient](sdk/ts/openharness.ts) uses Web `fetch` and streams. [Node tests](sdk/ts/openharness.test.mjs) cover preset resolution and session defaults.
- **HTTP/SSE** — See the [API guide](doc/sidecar-api.md), [approval and resume demo](examples/01_sidecar_approval_sse.py), [folding and loop guard demo](examples/02_context_fold_and_guard.py) and [guarded fix demo](examples/03_guarded_repo_bugfix.py).
- **Studio** — The [existing console](crates/http/assets/studio.html) remains available through [studio.rs](crates/http/src/studio.rs). Feature development is frozen.
