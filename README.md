# OpenHarness

OpenHarness runs a coding or diagnostics agent as a single Rust executable, `openharness`. Use it from a terminal, connect a host app over HTTP/SSE, or open OpenHarness Studio in a browser. The runtime keeps a durable record of each turn and can load verified experience from earlier work.

**Strict by default.** `guarded-fix` asks for approval before writes and shell commands. Use `--sandbox` only in an externally isolated workspace. Check older workspaces for explicit full-access settings before upgrading. See the [v0.4 migration guide](CHANGELOG.md).

> 中文导览　默认使用 `guarded-fix`，写文件与执行 shell 需要审批。仅在外部隔离环境中显式选择 `--sandbox`。经验召回需要已验证快照的策略显式开启。

## Try it offline

Build from the repository root. The doctor and bundle verifier run locally. The two Python examples start loopback model servers and exercise real approvals, SSE, artifact paging and loop detection.

```sh
cargo build --release --bin openharness
./target/release/openharness doctor --format json
./target/release/openharness doctor --bundle bundles/guarded-fix --format json
python3 examples/01_sidecar_approval_sse.py
python3 examples/02_context_fold_and_guard.py
```

## Choose a workspace

These commands assume `openharness` is on your `PATH`. Set `OPENHARNESS_PROVIDER`, `OPENHARNESS_MODEL`, `OPENHARNESS_BASE_URL`, `OPENHARNESS_WIRE_API` and `OPENHARNESS_API_KEY` as needed for your provider. Keep credentials in the environment. A live turn can incur provider charges.

```sh
openharness init --workspace ./scratch
openharness serve --workspace ./scratch
```

Open [OpenHarness Studio](http://127.0.0.1:8787/). A plain `init` writes `strict = true` and `preset = "guarded-fix"`. A strict host locks its preset and permissions. Both `--strict` and a pinned `strict = true` conflict with `--sandbox`, `--preset sandbox` and `--permission full`.

| Preset | Steps | How it runs |
| --- | ---: | --- |
| `guarded-fix` (default) | 24 | Reads allowed, edits and shell require approval |
| `repo-doctor` | 12 | Read-only repository inspection |
| `sandbox` | 48 | Full access in an externally isolated workspace. Select with `--sandbox` or `--preset sandbox` |

```sh
openharness run --preset repo-doctor --format json "Review the workspace layout"
openharness run --strict --require-cmd "cargo test" "Fix the failing unit test"
openharness session list --format json
```

The headless CLI denies approval requests unless the operator passes `--yes`. For individual decisions use Studio or an SDK. For configured command profiles the host policy remains in force even when clients request broader permissions. A request to relax the command policy returns `403 policy_override_forbidden`.

## How experience carries across episodes

OpenHarness and Agent-Eval support recursive self-improvement (RSI) across a sequence of tasks. The difference between generations is what the next episode can reuse and how an operator can undo a bad change.

- **First generation** is a single episode. A coding agent without persistent experience can solve one task yet repeat the same environment mistake on the next.
- **Second generation** evaluates a run, mines a rule and injects it once. Reusing that rule indefinitely risks selection drift, negative transfer across domains and accumulation of harmful advice.
- **Controlled iteration across episodes 1 through N** keeps a traceable branch of verified snapshots across episodes. A later check can reject a candidate and restore the last healthy branch.

```mermaid
flowchart LR
  A["First generation · one episode"] --> B["Second generation · evaluate, mine, inject"]
  B --> C["1 to N · repeat with scoped memory and rollback"]
  C --> R["OpenHarness · execute and record"]
  R -->|"StandardTrajectory 2.0 JSONL"| E["Agent-Eval · check and select"]
  E -->|"openharness.bundle.v2 · .openharness snapshot"| R
```

Four mechanisms support this loop.

1. **Local tools.** The fixed `custom_tool` interface can register, list, invoke and remove scoped Python or shell scripts. Registration requires a successful self-test. The model sees the same top-level tools throughout the turn.
2. **Three memory tiers.** `ContextPack` folds large results and compacts at 128k down to 80k input tokens. Scoped experience supplies relevant procedures. Verified scripts in `.openharness/tools/` carry executable knowledge between episodes.
3. **Independent branches.** Each `.openharness` snapshot declares a `domain_scope` and a `parent_sha256` so candidates can share a parent without mixing their files.
4. **Rollback on delayed feedback.** The separate `Agent-Eval` runner owns evaluation and selects the last healthy snapshot when later checks detect drift. The Rust runtime verifies the selected directory before loading it.

The two repositories exchange **only** the trajectory and snapshot contracts above. The runtime also supports optional redacted Langfuse observations. See [architecture and file formats](ARCHITECTURE.md) for the division of responsibilities.

## Mount a snapshot and opt in to recall

```sh
openharness doctor --bundle ./candidate.openharness --format json
openharness serve --bundle ./candidate.openharness
```

A v2 snapshot can include `tools_manifest.json` with source, per-script hashes and self-test records. Only use trusted snapshots in an isolated workspace. With full permissions, registration runs `self_test_cmd` against `$OPENHARNESS_CUSTOM_TOOL_SCRIPT`. Invocation passes JSON arguments through stdin and `OPENHARNESS_TOOL_ARGS_JSON`. Strict and shell-disabled policies reject snapshots containing tools.

`RollbackWatchdog` records health, reasons and a parent digest recommendation in the turn snapshot and trajectory. To restore a trusted parent, stop the sidecar, verify the parent digest against your records and run the following commands.

```sh
openharness bundle verify --bundle ./parent.openharness --format json
openharness bundle rollback --workspace . --to-bundle ./parent.openharness \
  --expected-sha256 "$PARENT_SHA256" --format json
```

Rollback replaces the workspace tool library and experience bank, including local additions. It preserves the session ledger. Restart the sidecar with `--bundle ./parent.openharness` to use the restored lineage.

Recall defaults to off. To opt in, include `experiences.jsonl` and `policy.toml` in a verified snapshot and declare both files in its manifest. A workspace store or HTTP request alone cannot enable recall. Each record needs an `exp_id` and a `strategy`. Add `domain_scope` and `trigger_keywords` for retrieval.

```toml
# Inside the snapshot's policy.toml
[experience]
enabled = true
active_domain_scope = "coding/python"
top_k = 1
min_similarity_threshold = 0.60
max_chars_per_item = 200
placement = "user_tail_guarded"
include_guardrail = true
```

With this scope the runtime accepts `coding/python`, its parent `coding` and `global`. It excludes `coding/rust` and `ops/k8s`. Recall never grants tool permissions. The session ledger keeps the original conversation. Look in `.openharness/sessions/<id>/trajectory.jsonl` for the redacted usage, stop reason and recalled IDs.

## Connect a host application

- The [Python SDK](sdk/python/openharness.py) and [TypeScript SDK](sdk/ts/openharness.ts) export `OpenHarnessClient` and `OpenHarnessError`. Both choose `guarded-fix` for new unlocked sessions. Request `sandbox` explicitly on an isolated sandbox host. Pass `preset=None` in Python or `preset: null` in TypeScript to inherit server defaults.
- Bind the sidecar to loopback and set `OPENHARNESS_SERVER_TOKEN`. Send `X-OpenHarness-Token` or `Authorization: Bearer <token>`.
- `openharness init` writes `.openharness.toml`. Each workspace stores its ledger in `.openharness/sessions` and local procedures in `.openharness/experiences.jsonl`.
- Use `OPENHARNESS_BIN` to point examples at a local build. `OPENHARNESS_URL` lets the SSE example connect to a running sidecar.
- The optional exporter activates with a complete pair of `OPENHARNESS_LANGFUSE_PUBLIC_KEY` and `OPENHARNESS_LANGFUSE_SECRET_KEY`. Verify `OPENHARNESS_LANGFUSE_HOST` first or set `[telemetry] enabled = false` in the workspace configuration. See [telemetry settings](doc/sidecar-api.md#langfuse-telemetry).

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin openharness
cargo run -p openharness-core --example embed_guard_and_fold
python3 -m unittest sdk/python/test_openharness_sdk.py
```

[Crate map](MODULES.md) · [Kernel internals](doc/architecture.md) · [Scenario playbooks and SDK examples](doc/scenarios.md) · [HTTP and SSE reference](doc/sidecar-api.md) · [Offline guarded fix](examples/03_guarded_repo_bugfix.py) · [Crash recovery benchmark](examples/04_kill9_chaos_recovery_benchmark.py)

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
