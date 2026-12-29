# OpenHarness architecture

OpenHarness is the Rust runtime. The CLI `openharness`, the HTTP/SSE sidecar and Rust embedders call the same leased turn loop. `Agent-Eval` is a separate Python evaluator. Either repository can be built, tested and used without importing the other. The [kernel guide](doc/architecture.md) describes the turn loop and [MODULES.md](MODULES.md) maps its seven crates.

## From one task to a sequence of tasks

Recursive self-improvement (RSI) depends on how the system stores, tests and revises a learned procedure between tasks.

| Generation | What survives the episode | Failure to watch for |
| --- | --- | --- |
| First generation · single-episode shell | An agent such as Pi, Claude Code, DSH or legacy OpenHarness can be run with no cross-episode experience. | The next run repeats the same discovery work. |
| Second generation · single static correction | An evaluator mines a previous run and injects a prompt, plugin or experience once. | Selecting advice on the same small development set causes self-referential selection drift. Rules leak across domains and bad advice accumulates without a reliable way to undo it. |
| Episodes 1 to N · controlled iteration | Across episodes 1 through N, candidates have a scope, a verifiable file inventory and a parent. The evaluator can compare siblings and restore a known good state. | Periodic checks must catch drift, negative transfer and poisoned advice before advancing a branch. |

```mermaid
flowchart TB
  subgraph runtime["OpenHarness · Rust"]
    V["VerifiedAssetBundle"] --> M["Scoped ExperienceBank"]
    M --> R["AgentRuntime · open-evolve or strict"]
    R --> G["ExecutionGuard and bounded tools"]
    G --> R
    R --> T["Fenced session ledger and redaction"]
  end
  subgraph eval["Agent-Eval · Python"]
    A["Black-box adapters · openharness, pi, claude-code, dsh, codex"] --> S["StatefulEpisodeRunner · 1..N"]
    S --> E["Learning, retention and rollback checks"]
    E --> P["Select candidate or restore healthy parent"]
  end
  T -->|"StandardTrajectory 2.0 JSONL"| A
  P -->|"openharness.bundle.v2 directory"| V
  T -.->|"optional ingestion"| L["Langfuse"]
```

## Four mechanisms

### 1. Build and use tools during a task

`open-evolve` lets an agent inspect a problem, write a small probe, run it and keep a useful script in the workspace. A single `custom_tool` schema multiplexes register, list, invoke and remove. A successful registration stages a script, runs a bounded self-test and publishes it with a SHA-256 digest. Each invocation checks the digest and passes the script path directly to `python3` or `sh`. Adding a script leaves the model's tool list and `kernel_protection.tools_sha256` unchanged.

The default uses `Full`, a 48-step `multi_file` budget, a 16,384-token output cap, an inspection threshold of 8 and a repeat threshold of 3. The handover check flags stray scratch files and unrelated test edits. The operator can start `--strict` to use `guarded-fix` and `PlanOnly`. Cluster profiles disable the shell and evaluate structured argument lists. An HTTP client can narrow a namespace restriction. It cannot weaken the host or session command policy.

Workspace paths are resolved through symlinks. Credential files, Git configuration and hooks are protected. The shell preflight checks literal operands and redirections, blocks `git push` and checks deletion targets before spawning. It understands quotes and here-documents. Interpreters can compute paths and execute code at runtime, so **use an OS sandbox** for untrusted programs. The runtime strips sensitive subprocess variables and redacts secrets from model projections and exports.

### 2. Keep three kinds of memory separate

1. **Working context.** `ContextPack` projects the durable messages into the provider budget. Large results fold into paged artifacts. On crossing 128,000 tokens, compaction targets 80,000, reducing repeated compactions. The last step retains the tool schema and `tool_choice="auto"`. This preserves the prefix that providers can cache. The client discards final-step tool calls and emits `ignored_tool_calls`.
2. **Scoped experience.** A local or verified JSONL bank holds strategies and evidence IDs. Both prompt and error retrieval filter before top-k selection, including embedding matches. A record's effective scope is its `domain_scope`, then legacy `domain`, then `global`. For `coding/python`, eligible records have the same scope, a whole-segment ancestor such as `coding`, or `global`. Siblings, descendants and partial names such as `cod` are excluded. An unset or `global` active scope permits all records. A scoped host rejects conflicting HTTP overrides. By default, advice is appended to the projected user message once per turn.
3. **Procedural tools.** A verified `tools_manifest.json` stores source as JSON data under the `tools_manifest` role. Mounting a new digest replaces `.openharness/tools/` with non-executable scripts and a manifest. Tools inherit the same scope visibility as experience. A child scope cannot overwrite an ancestor's tool.

An exclusive session lease and increasing fencing token protect writes. JSONL WAL recovery repairs a torn tail after a crash. Effect receipts protect retries. The ledger retains the messages used to build each projection. The snapshot file digest and parent describe the branch used by the turn.

### 3. Fork a candidate without changing its parent

Keep one directory per snapshot, for example `trial-a.openharness/` and `trial-b.openharness/`. Both can name the same healthy parent. Give each trial a separate workspace and session root. Keep the directory immutable after verification. Evaluate each branch against the same held-out checks and keep the candidate's digest alongside the result.

### 4. Roll back when evidence arrives late

The evaluator owns the active branch and the last known healthy digest. At a sparse verification point it compares learning slope, retention across domains and recovery after a poisoned candidate. If the gate fails, the evaluator marks the candidate rejected or rolled back, restores the healthy parent and checks the next episode. The Rust runtime verifies the directory selected for each launch. A failed verification prevents startup. The Rust `RollbackWatchdog` scores guard and command failures at the end of each turn. It retains the last three summaries for the active digest in a fenced `watchdog_state.json`. Two consecutive failed custom invocations trigger a `watchdog/degradation_detected` event before the terminal event. The recommendation points to the active parent when one exists. The evaluator decides whether to run `openharness bundle rollback` and restart the host. HTTP clients cannot change the mounted bundle.

## Two file contracts

### Upward · StandardTrajectory 2.0

For each finished turn the runtime appends one redacted JSON object to `<session-root>/<session-id>/trajectory.jsonl` under the session lease. The default root is `.openharness/sessions`. The top-level `lineage` and `watchdog` fields carry the active branch and assessment. Session snapshots expose the same lineage and the latest assessment as `latest_watchdog`. The following example shows a subset of the fields.

```json
{
  "schema_version": "2.0",
  "engine_type": "openharness",
  "session_id": "example",
  "turn_id": "turn-1",
  "usage": {
    "input_tokens": 1540, "cached_input_tokens": 1200, "output_tokens": 90,
    "reasoning_tokens": 20, "total_tokens": 1630, "duration_s": 1.4,
    "turns": 2, "tool_calls": 1
  },
  "stop_reason": "completed",
  "kernel_protection": {
    "active_bundle_sha256": null, "parent_sha256": null, "domain_scope": "coding/python",
    "recalled_experiences": [{"exp_id": "parse-1", "domain_scope": "coding"}]
  }
}
```

`turns` counts model steps. Cached tokens are part of input and reasoning tokens are part of output. The stop reason is `completed`, `step_budget_exhausted`, `output_truncated`, `closeout_artifacts_missing`, `cancelled` or `failed`. The evaluator also recognizes `pi`, `claude-code`, `dsh` and `codex`. Optional Langfuse `POST /api/public/ingestion` observations use the same protection counters. `SecretRedactor` scrubs exports before they leave the runtime.

### Downward · openharness.bundle.v2

Pass an unpacked `*.openharness/` directory to `openharness doctor --bundle`, `openharness run --bundle` or `openharness serve --bundle`. [Open Evolve](bundles/open-evolve/manifest.json) and [Kubernetes triage](bundles/k8s-triage/manifest.json) contain working manifests.

| Manifest field | Interpretation |
| --- | --- |
| `schema_version`, `bundle_id`, `version` | `openharness.bundle.v2` and the publisher's identity for this revision |
| `issuer`, `created_at_ms`, `gate_summary` | Provenance, time and optional gate evidence |
| `domain`, `domain_scope`, `preset` | Domain, required nonempty scope and optional built-in preset |
| `parent_sha256` | Null for a root or 64 lowercase hexadecimal characters naming the parent |
| `files` | Ordered entries with relative `path`, `role`, `bytes` and lowercase file `sha256` |
| `bundle_sha256` | SHA-256 of the canonical JSON encoding of `files` |

Canonical encoding uses compact UTF-8 JSON, sorted object keys, no extra whitespace and original array order. The digest covers the file inventory. It does not authenticate the issuer, parent or scope. Trust the distribution channel or pin the entire manifest separately. The evaluator must maintain the acyclic parent graph.

An Agent-Eval snapshot lists `policy.toml` and `experiences.jsonl` in `files`. The eight reference bundles list their preset data and any prompt or cluster policy instead. Both use the same twelve manifest fields and checksum algorithm.

The verifier rejects path escapes, duplicate paths, executable files and digest mismatches. It consumes the verified bytes for `policy.toml` and `experiences.jsonl`. Built-in `preset.toml` and `system_prompt.txt` files are embedded at build time. Runtime selection uses the registered preset name. RBAC YAML is checked as data only. Legacy `openharness.bundle.v1` remains readable with `domain` as the missing scope and no parent by default.
