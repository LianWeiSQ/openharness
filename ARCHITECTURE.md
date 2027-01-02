# OpenHarness architecture · v0.4.0

OpenHarness runs a coding agent inside a Rust application or behind a CLI or HTTP/SSE sidecar. The host controls access to the workspace. The runtime verifies assets, applies that policy to each turn and records the outcome. [Agent-Eval](https://github.com/LianWeiSQ/agent-eval) can use those records to evaluate a candidate and decide which snapshot to admit. Both repositories can run independently.

```mermaid
flowchart LR
    B["openharness.bundle.v3"] --> V["Verify and pin assets"]
    V --> C["Resolve turn settings"]
    H["Host policy and client options"] --> C
    C --> R["Leased turn loop"]
    R --> G["Permission and approval checks"]
    G --> T["Workspace tools"]
    T --> R
    R --> L["Session ledger and SSE"]
    R --> J["StandardTrajectory 2.1"]
    J --> E["Agent-Eval change gate"]
    E --> P["Operator selects candidate or approved parent"]
    P --> B
```

## Admission and execution

A fresh CLI workspace and a default sidecar start with `guarded-fix` and `strict`. Plain `init` writes that choice to `.openharness.toml`. Check existing workspaces for explicit settings when [upgrading](CHANGELOG.md).

| Preset | Ruleset | Step limit | Input tokens | Behavior |
| --- | --- | ---: | ---: | --- |
| [guarded-fix](bundles/guarded-fix/preset.toml) | `plan_only` | 24 | 32,000 | Read and inspect. Request approval before edits, writes and shell commands. |
| [repo-doctor](bundles/repo-doctor/preset.toml) | `readonly` | 12 | 16,384 | Inspect the repository with read-only tools. |
| [sandbox](bundles/sandbox/preset.toml) | `full` | 48 | 128,000 | Use the slim tool list in an externally isolated environment. |

The operator can explicitly select `--sandbox` or `--preset sandbox`. A strict launch or a workspace pinned to `strict = true` rejects full access. The preset provides no OS isolation. Treat approved commands as code running with the host process's privileges.

1. **Resolve settings.** For overridable fields the precedence is **built-in defaults < verified snapshot < CLI flags < HTTP session options**. The host also reads workspace defaults, such as a bundle pin. An HTTP turn may refine the session's values for that turn. For example, `max_steps` can move from 24 to 17 in a snapshot, 15 at launch and 13 in a session. A turn requesting 11 uses 11 and the next inherits 13.
2. **Enforce host policy.** A conflicting CLI selection fails before launch. An HTTP attempt to change the strict host's preset or permissions, inject rules or replace the mounted assets returns `403 policy_override_forbidden`. A client cannot widen an active command policy or bypass snapshot `[runtime]` caps. Strict hosts disable custom tool and lifecycle hook registration and reject snapshots containing those executable assets.
3. **Lease the session.** One turn owns the session lease from admission through finalization. A heartbeat renews it during approvals. A fencing token protects writes against stale owners. Concurrent HTTP admission returns `409 lease_conflict`.
4. **Run the turn.** `ContextPack` projects the ledger into a bounded model input. Oversized outputs fold into paged artifacts. `ExecutionGuard` tracks remaining steps, repeated calls and closeout requirements. The permission manager returns `allow`, `ask` or `deny`. A sidecar pauses on `ask` until a decision arrives. Headless `run` denies by default and `--yes` approves requests subject to the other restrictions.
5. **Persist the outcome.** Session messages, events, artifacts and effect receipts survive the turn. WAL recovery can repair torn JSONL tails, and the sidecar marks interrupted work on restart. See the [kernel guide](doc/architecture.md) for details.

## Snapshot loading and rollback

### One loader for defaults and external assets

[The preset registry](crates/core/src/presets.rs) looks for `bundles/<name>/` relative to the **process working directory**. If a default directory is missing, the runtime verifies its embedded copy. A present but corrupt or incomplete directory fails verification. The process caches the verified defaults.

`--bundle` selects an external directory. [VerifiedAssetBundle](crates/core/src/bundle.rs) validates it through the same verifier and overlays its settings on the matching base. The host pins verified bytes for its lifetime. Publish a new directory and restart with it to change configuration without recompiling. Alternatively, `--bundle-library` resolves a verified parent chain for a routed turn. The two flags are mutually exclusive.

| v3 path | Manifest role | What the turn uses |
| --- | --- | --- |
| `preset.toml` | `preset` | Named preset, permissions, tool surface, budgets, fold limits, guard thresholds and hygiene settings |
| `system_prompt.txt` | `system_prompt` | Base instruction, taking precedence over an inline preset prompt |
| `policy.toml` | `policy` | Preset pin, command restrictions, runtime caps and experience opt-in |
| `skills/<name>/SKILL.md` and supporting files | `skills` | Verified catalog and text served by `read` at `bundle://skills/…`. List every file separately. |
| `tool_descriptions.json` | `tool_descriptions` | Descriptions of existing built-ins only. Unknown names and schema changes fail validation. |
| `experiences.jsonl` | `experiences` | Scoped strategy records. Recall requires `enabled = true` under `[experience]` in a verified policy. |

The three shipped snapshots include the preset, prompt and policy. Recall defaults to off. Workspace stores and client options cannot turn it on by themselves. `--no-experience` suppresses recall even when a snapshot opts in.

### Integrity and lineage

The [reference manifest](bundles/guarded-fix/manifest.json) has twelve fields. `schema_version` is `openharness.bundle.v3`. `bundle_id`, `version`, `issuer`, `created_at_ms` and `gate_summary` describe the revision. `domain`, `domain_scope` and `preset` describe where to use it. `parent_sha256` identifies the parent or is null at the root.

Each entry in `files` has a relative `path`, a `role`, a byte count (`bytes`) and a lowercase SHA-256 of the raw file (`sha256`). `bundle_sha256` hashes the canonical JSON of the ordered `files` array. Verification rejects duplicate paths, traversal, executable files and mismatched sizes or hashes. The inventory digest leaves issuer, scope and parent metadata outside its coverage. Keep a trusted copy of the complete manifest and the gate decision.

1. Publish a candidate separately from its parent. Verify it with `openharness doctor --bundle` and run each candidate in a separate workspace and session root.
2. Compare the resulting trajectories. `RollbackWatchdog` records health and a parent recommendation when appropriate. For routed turns, degradation can also quarantine a bundle. The operator or gate owns the deployment decision.
3. To restore a pinned snapshot, stop the host. Match the rejected child's `parent_sha256` against the recorded approved revision. Check the target with `bundle verify --strict` and back up local assets.
4. Run `bundle rollback` with `--to-bundle` and the trusted `--expected-sha256`. The CLI checks the target digest and restores tools, hooks, experience data and applicable workspace settings. It preserves session history and does not revert source edits. Restart with the verified parent and check `GET /v1/policy`. See the [rollback drill](README.md#asset-snapshots--rollback).

## StandardTrajectory 2.1

On finalization, [the runtime](crates/core/src/runtime.rs) appends one redacted JSON object under the lease to `<session-root>/<session-id>/trajectory.jsonl`. The default root is `.openharness/sessions` inside the workspace. Each row identifies `schema_version` (`"2.1"`), `engine_type` (`"openharness"`), `session_id` and `turn_id`. It includes `usage`, `stop_reason`, `lineage`, `watchdog`, `tool_results` and `kernel_protection`, plus `routing` for a routed turn.

The turn response and terminal SSE `params` expose the same protection fields. The SSE envelope keeps `openharness.sidecar_event.v1` and protocol version 2. See the [HTTP/SSE contract](doc/sidecar-api.md) for the wire format.

### Recomputing the effective configuration fingerprint

[config_fingerprint.rs](crates/core/src/config_fingerprint.rs) builds `kernel_protection.harness_config_summary` from an allowlist after merging settings and before dynamic recall. It includes effective permissions and strict mode, step and time limits, context and compaction budgets, folding, guard and hygiene settings, command policy limits, tool surface, recall settings and the selected bundle digest. Routed turns add the selected chain and effective digest.

The summary uses digests for ordered permission rules, command policy contents, required files and commands, the redacted system prompt including its skill catalog, mounted skill contents, tool descriptions and active scope. Session and turn IDs, workspace paths, credentials, provider endpoints, model IDs, sampling settings and the user prompt are excluded.

To verify `kernel_protection.harness_config_sha256`, serialize **only the complete summary** with [canonical_json_fingerprint](crates/protocol/src/sidecar.rs). It recursively sorts object keys, preserves array order, encodes compact UTF-8 JSON with `serde_json` and returns the lowercase SHA-256. Keep numeric values and types intact. The bundle digest identifies the file inventory. The configuration digest also reflects effective overrides.

### Classifying failures

[The classifier](crates/tools/src/error_class.rs) uses structured error kinds and flags first, then return codes and deterministic diagnostic rules. A successful `ToolResult` omits `error_class`. Failed results use the [shared vocabulary](crates/protocol/src/tool_error_class.rs).

| Class | Example |
| --- | --- |
| `env.timeout` | Command deadline or exit 124 |
| `env.network` | Connection or DNS failure |
| `env.missing_dependency` | Missing executable, module or exit 127 |
| `env.sandbox_denied` | Operating system sandbox denial |
| `usage.invalid_args` | Malformed tool arguments |
| `usage.path_not_found` | Missing input file or artifact |
| `guard.policy_block` | Workspace boundary, approval or policy denial |
| `guard.hook_veto` | Lifecycle hook veto |
| `unknown` | No applicable rule |

`tool_results` keeps the step, call ID, tool name and optional class without argument or output text. `kernel_protection.tool_error_classes` is a sparse per-turn count map. It can also count malformed calls or hook failures outside a regular result. Use the final counts once per turn.

For an A/B comparison, pin task inputs, model, sampling and environment separately. Verify both fingerprints and compare their summaries to isolate the intended change. Then compare outcomes, usage and error classes. For example, a rise in `env.missing_dependency` warrants checking the runner image before attributing a regression to a prompt.
