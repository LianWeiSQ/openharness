# Sidecar HTTP / SSE API Reference

Run `openharness serve` to listen on `http://127.0.0.1:8787`. In v0.4.0 a fresh host starts with `guarded-fix`, `strict = true` and recall off. An empty session request inherits the host. Reads are allowed and writes, edits and shell commands require approval.

For a local walkthrough with a loopback model, see the [quickstart](../README.md#how-to-run-strict-by-default). For the fields shared by turn responses, SSE and the on-disk trajectory, see [StandardTrajectory 2.1](#standardtrajectory-21).

## Authentication

If `--auth-token <secret>` (or `OPENHARNESS_SERVER_TOKEN`) is configured:

- **Unauthenticated entry points**: `GET /`, `GET /studio`, `GET /healthz`, and `GET /api/health` remain open so browsers can load the Studio UI shell (and configure the token) and orchestrators can probe liveness.
- **Protected `/v1/*` routes**: every `/v1/*` endpoint requires either:
  - `Authorization: Bearer <secret>`
  - `X-OpenHarness-Token: <secret>`
  Missing or mismatched tokens return `401 Unauthorized` (`{"error":"unauthorized","code":"unauthorized"}`).

---

## Endpoints

### `GET /` (alias `GET /studio`)

Serves the single-file interactive **OpenHarness Studio** Web Console (`Content-Type: text/html; charset=utf-8`).

Asset resolution order:

1. `OPENHARNESS_STUDIO_HTML` environment variable (explicit file path override)
2. `<workspace>/crates/http/assets/studio.html` (resolved inside `WorkspaceBoundary`)
3. `<executable_dir>/crates/http/assets/studio.html`
4. Studio HTML embedded in the executable when no external file is available

---

### `GET /healthz` (alias `GET /api/health`)

Returns service liveness metadata and startup crash-recovery count:

```json
{
  "ok": true,
  "service": "openharness",
  "binary": "openharness",
  "version": "0.4.0",
  "workspace": "/path/to/workspace",
  "auth_required": false,
  "recovered_turns": 0,
  "telemetry_exported_events": 0,
  "telemetry_dropped_events": 0,
  "telemetry_export_errors": 0
}
```

### Langfuse telemetry

The optional exporter targets **self-hosted v2/v3** instances that support `POST /api/public/ingestion`. [Langfuse Cloud removed trace ingestion on this route](https://langfuse.com/faq/all/deprecated-api-migration#ingestion). Use a trusted destination and HTTPS for remote hosts.

Set both `OPENHARNESS_LANGFUSE_PUBLIC_KEY` and `OPENHARNESS_LANGFUSE_SECRET_KEY` in the server environment to enable export automatically. The equivalent `LANGFUSE_PUBLIC_KEY` and `LANGFUSE_SECRET_KEY` variables are fallbacks. Keys are only read from the environment. Place the following section at the end of `.openharness.toml` and set `enabled = false` to opt out. Flat configurations can use `telemetry_enabled`, `langfuse_host`, `flush_interval_ms` and `max_queue_size`.

```toml
[telemetry]
# enabled = false
langfuse_host = "http://127.0.0.1:3000"
flush_interval_ms = 500
max_queue_size = 1024
```

`--langfuse-host` overrides `OPENHARNESS_LANGFUSE_HOST`, then `LANGFUSE_HOST`, then the workspace setting. The example shows the defaults. The queue accepts 1 to 65,536 events. A worker sends batches of up to 32 events at the configured interval or when a turn finishes. The exporter scrubs text before enqueueing and clips string fields after 16 KiB. Events above 64 KiB, queue overflow and rejected events count as drops. A failed or partially accepted batch increments the error counter. Turns never wait for the receiver. A single-use CLI process waits up to 1,500 ms at exit.

Session and turn requests can set `trace_id` (or `metadata.trace_id`), `recalled_experience_ids` (or `metadata.recalled_experience_ids`), and per-session / per-turn `experience` recall configuration. A turn override wins over session defaults. The default trace ID is the session ID. Each turn contributes a root span with its preset, stop reason, recalled experience IDs, and protection counters. Child observations cover provider usage, tool and MCP execution, folded artifacts, guard warnings and approval decisions. Both prompt and final answer are exported after redaction.

`GET /healthz` and `GET /v1/turns/{turn_id}` report live process-wide counters. Read them again after asynchronous delivery to see acknowledgements. `openharness doctor --format json` reports `telemetry.configured` and `telemetry.langfuse_host` without sending a request. Its counters start at zero in its own process.

---

### `GET /v1/presets`

Returns the three built-in presets. The response also includes folding, guard and prompt defaults. Selected fields are shown below.

```json
{
  "presets": [
    {"name":"guarded-fix","permission_ruleset":"plan_only","max_steps":24,"context_token_budget":32000},
    {"name":"repo-doctor","permission_ruleset":"readonly","max_steps":12,"context_token_budget":16384},
    {"name":"sandbox","permission_ruleset":"full","max_steps":48,"context_token_budget":128000}
  ]
}
```

A default sidecar uses `guarded-fix` and requires approval for edits and shell commands. Start with `--sandbox` or `--preset sandbox` in an externally isolated workspace for full access. See the [migration guide](../CHANGELOG.md) for deprecated names.

---

### Verified runtime snapshots

`run`, `serve` and `doctor` select one of the three defaults from `bundles/<name>/` relative to the process working directory. If the directory is missing, the same verifier reads its embedded copy. A present but incomplete or corrupt directory fails verification. The sidecar pins verified bytes at startup. Restart it with the updated directory for new sessions. No rebuild is needed.

For settings supported at multiple levels, the order from lowest to highest priority is **built-in default < verified snapshot (pinned or routed) < CLI option < HTTP session or turn option**. An explicit turn field wins over the session field for that turn. For example, a snapshot with `max_steps = 17`, a launch with `--max-steps 15`, a session with `"max_steps": 13` and a turn with `"max_steps": 11` yields 11 steps. A later turn without that field inherits 13. `--context-budget`, `--max-tokens`, `--system-prompt` and `--tool-surface` also override snapshot defaults.

Security restrictions remain in force at every level. A pinned preset must match an explicit CLI selection. Strict hosts reject full permissions and conflicting CLI settings before launch. A conflicting HTTP request returns **403** with `policy_override_forbidden`. Routing preserves tighter host permissions, disabled tools, and command policy restrictions. The `[runtime]` limits in `policy.toml` are hard caps even when a request supplies a larger step budget. Only an explicit snapshot policy can enable recall.

#### Preparing a v3 directory

Start with a copy of `bundles/guarded-fix/`. The v3 manifest uses the twelve v2 fields with `"schema_version": "openharness.bundle.v3"`. Each entry in `files` has a canonical relative `path`, a `role`, its UTF-8 byte count `bytes` and lowercase `sha256`. Recalculate each changed entry, then set `bundle_sha256` to the SHA-256 of the compact JSON encoding of the entire `files` array with sorted object keys and unchanged array order. This verifies integrity. Use a trusted source for the snapshot.

| Path | Role | Effect |
| --- | --- | --- |
| `preset.toml` | `preset` | Complete scenario definition. Includes permissions, tool surface, complexity, step and context budgets, optional high and low compaction watermarks, fold limits, guard thresholds, output limit, hygiene and command policy defaults. |
| `system_prompt.txt` | `system_prompt` | Base system prompt. Takes precedence over an inline `default_system_prompt` in the same snapshot. |
| `policy.toml` | `policy` | Preset pin, command policy, runtime caps and opt-in experience policy. |
| `skills/<name>/SKILL.md` and supporting text files | `skills` | Register every file under `skills/` individually. A document needs YAML frontmatter with `name` and `description`. The model sees the catalog and can call the existing `read` tool with `{"file_path":"bundle://skills/<name>/SKILL.md"}`. Only verified bytes are accessible through this prefix. Symlinks, traversal and unlisted files are rejected. |
| `tool_descriptions.json` | `tool_descriptions` | Optional map such as `{"read":{"description":"Read a source file."},"edit":"Replace text."}`. Only top-level description text for registered built-ins is accepted. Unknown names, schema fields and parameter changes fail verification. |

To verify the directory offline and inspect each path, role, byte count and digest, run either command below.

```sh
openharness doctor --bundle bundles/guarded-fix
openharness doctor --bundle bundles/guarded-fix --format json
```

The JSON inventory is in `bundle.files`. A checksum mismatch exits with code 2. Existing v1 and v2 directories keep their digest and named-preset semantics. A v1 global base can supply the library fallback. Routing manifests require v2 or v3. In a routed chain, child snapshots can replace the preset and prompt, override descriptions by tool name and replace Skill files by relative path.

### `GET /v1/policy`

This read-only route uses the same authentication as other `/v1/*` routes and describes the host configuration. Session and turn restrictions do not change the response. The response excludes provider settings, credentials, command patterns, experience content and file paths.

| Field | Meaning |
| --- | --- |
| `strict`, `preset` | The default values are `true` and `"guarded-fix"`. |
| `enabled`, `host_locked` | `enabled` describes command policy only. `host_locked` is true for a strict host, an active command policy or a verified bundle library. A default host returns `enabled: false` and `host_locked: true`. |
| `profile`, `strict_disable_shell`, `disabled_tools` | Profile name, shell restriction and disabled tools. The profile is null when disabled. |
| `default_action`, `denied_resources` | Active policies default to `deny`. The resource list includes mandatory denials. |
| `allow_read_rules`, `ask_remediate_rules` | IDs of rules that allow reads or request remediation approval. |
| `bundle` | Null or a verified asset summary with `bundle_id`, `version` and `bundle_sha256`. |

Python `get_policy()` and TypeScript `getPolicy()` (alias `get_policy()`) return `{"enabled": false}` for a 404 from an older server. Authentication and other errors propagate. Check for a locked profile before relying on host-level enforcement.

With no explicit preset or policy options, `run_with_approval` and `runWithApproval` use `guarded-fix` for a new unlocked session. They inherit a locked host or resumed session's defaults. Python callers can explicitly pass `preset=None` to inherit the server defaults.

#### Session and turn policy fields

The server checks both `POST /v1/sessions` and `POST /v1/sessions/{session_id}/turns` before applying overrides. On a strict host, omit policy fields to inherit the locked settings. A request for `{"permission_ruleset":"full"}`, a different preset, custom `permission_rules` or client-supplied snapshot files returns **403 policy_override_forbidden**.

```json
{
  "code": "policy_override_forbidden",
  "error": "The request conflicts with the host or session command policy."
}
```

Only the host can select a bundle, skills or tool descriptions. A client cannot widen a locked slim tool list or extend explicit host or session timeouts. On hosts with a command policy, use `command_policy_profile` only for the matching profile and omit `preset`. A nonempty `allowed_namespaces` list can narrow existing permissions. Clearing or widening a restriction returns 403. A namespace list without a policy returns 400.

---

### `GET /v1/experiences`

Lists records from the active snapshot when its `policy.toml` explicitly sets `enabled = true` under `[experience]`. The default list is empty. An example response follows.

```json
{
  "experiences": [
    {
      "exp_id": "exp_pricing_boundary_01",
      "source_trace_ids": ["tr_langfuse_91a4f"],
      "trigger_keywords": ["pricing", "tier", "boundary", "10000"],
      "tool_error_fingerprint": "AssertionError:9999!=9000",
      "scenario_summary": "Inclusive tier threshold check in pricing boundary calculation",
      "pitfall": "Strict `>` comparison skips exact boundary values such as 10000 cents",
      "strategy": "Check inclusive `>=` boundary conditions and verify exact threshold unit tests before closing out.",
      "status": "active"
    }
  ]
}
```

---

### `POST /v1/sessions`

Creates a durable session (`201 Created`) and persists optional session-level turn defaults. Send `{}` for the host defaults. On a fresh host the effective ruleset is `plan_only`, with 24 steps and a 32,000-token input budget. A request cannot enable experience recall without an opted-in, verified snapshot.

- If `workspace` is supplied, it is validated against the server's `WorkspaceBoundary` (paths escaping the root return `400 invalid_request`).
- Re-creating an existing `session_id` returns `409 Conflict` (`{"code":"session_exists","error":"session already exists"}`).

Request body (all fields optional):

```json
{
  "session_id": "sess_custom_01",
  "title": "Fix parser boundary bug",
  "preset": "guarded-fix",
  "permission_ruleset": "plan_only",
  "complexity": "engineering",
  "max_steps": 24,
  "context_token_budget": 24000,
  "fold_max_bytes": 16384,
  "fold_max_lines": 200,
  "fallback_models": ["backup-model"],
  "required_files": ["ANALYSIS_REPORT.md"],
  "required_commands": ["cargo test"],
  "trace_id": "tr_eval_case_01",
  "experience": {
    "min_similarity_threshold": 0.60,
    "top_k": 1,
    "max_chars_per_item": 200,
    "placement": "user_tail_guarded",
    "include_guardrail": true
  }
}
```

Accepted field aliases on both `POST /v1/sessions` and `POST /v1/sessions/{session_id}/turns`:

- `context_budget` → `context_token_budget`
- `permission` → `permission_ruleset`
- `fallback_model` or `fallback_endpoints` → `fallback_models`

---

### `GET /v1/sessions` and `GET /v1/sessions/{session_id}`

- `GET /v1/sessions`: lists persisted sessions (`session_id`, `workspace`, `status`, `message_count`, `metadata`).
- `GET /v1/sessions/{session_id}`: returns full durable session state (`session_id`, `workspace`, `status`, `messages`, `artifacts`, `executions`, `metadata`). Note that `executions` is serialized as an **`execution_id`-keyed JSON object/map** (`BTreeMap<String, DurableExecutionRecord>`, not an array), where each turn execution record carries its synchronized `status` and `stop_reason`:

```json
{
  "session_id": "sess_1766563190000_1",
  "workspace": "/path/to/workspace",
  "status": "stop",
  "messages": [
    { "role": "user", "content": "Fix the boundary bug in pricing.py and run unit tests.", "metadata": {} }
  ],
  "artifacts": [],
  "executions": {
    "turn_1766563200000_1": {
      "schema_version": "openagent.execution.v1",
      "execution_id": "turn_1766563200000_1",
      "session_id": "sess_1766563190000_1",
      "kind": "turn",
      "status": "completed",
      "stop_reason": "completed",
      "phase": "finalize",
      "attempt": 1,
      "idempotency_key": "turn:turn_1766563200000_1",
      "created_at_ms": 1766563200000,
      "updated_at_ms": 1766563202450,
      "metadata": {
        "prompt": "Fix the boundary bug in pricing.py and run unit tests."
      }
    }
  },
  "metadata": {
    "preset": "guarded-fix"
  }
}
```

---

### `GET /v1/sessions/{session_id}/artifacts/{artifact_id}?offset=0&limit=100`

Returns a paginated, 1-indexed line-numbered `ArtifactSlice` of an oversized tool output folded out of model context (`limit` clamped to `1..=2000`):

```json
{
  "artifact_id": "art_call_read_1c4aaae64192",
  "total_bytes": 18420,
  "total_lines": 244,
  "offset_line": 0,
  "limit_lines": 100,
  "returned_lines": 100,
  "has_more": true,
  "content": "1: <file>\n2: 00001| 2026-12-24T12:00:01Z ERROR ..."
}
```

---

### `POST /v1/sessions/{session_id}/turns`

Admits and executes a turn under an exclusive cross-process `SessionLease`.

#### Modes & Status Codes

- **Asynchronous mode (`"async": true`, default)** — returns `202 Accepted` with the initial `lease_fencing_token`, configuration fingerprint and SSE stream path. The following excerpt omits the configuration fields for brevity.
  ```json
  {
    "turn_id": "turn_1766563200000_1",
    "session_id": "sess_1766563190000_1",
    "status": "queued",
    "preset": "guarded-fix",
    "kernel_protection": {
      "lease_fencing_token": 1,
      "tool_error_classes": {},
      "effect_receipt_hits": 0,
      "policy_blocked_commands": 0,
      "redacted_secrets_count": 0,
      "compaction_runs": 0,
      "compacted_tokens_saved": 0,
      "failover_used": false
    },
    "events_url": "/v1/turns/turn_1766563200000_1/events"
  }
  ```
- **Synchronous mode (`"async": false` or `?async=false`)** — waits for turn execution and returns `200 OK` with `TurnStateSnapshot`. When a synchronous turn suspends on an `ask` tool approval gate without an interactive waiter, it returns promptly with `status: "awaiting_approval"`, `stop_reason: "awaiting_approval"`, and `pending_approvals` populated rather than hanging the HTTP connection indefinitely, allowing the caller to resolve the approval via `POST /v1/turns/{turn_id}/approvals/{request_id}`.
- **Concurrent session lease conflict (`409 Conflict`)** — only one turn may hold a session lease at a time across CLI and Sidecar processes. Concurrent turn submissions against an active session receive:
  ```json
  {
    "error": "session lease conflict for 'sess_...': currently held by 'turn_...' (fencing_token=1, expires_at_ms=1766563500000)",
    "code": "lease_conflict",
    "active_lease": {
      "session_id": "sess_1766563190000_1",
      "holder_id": "turn_1766563200000_1",
      "fencing_token": 1,
      "expires_at_ms": 1766563500000
    }
  }
  ```
- **`turn_id` idempotency**: re-submitting a completed `turn_id` with the same `session_id` and `prompt` returns `200 OK` with the stored snapshot; colliding with an in-flight or different turn returns `409 Conflict` (`code: "turn_conflict"`).

#### Supported Request Fields

- `prompt` (required non-empty string)
- `turn_id` (optional caller-assigned turn identifier)
- `async` (bool, default `true`)
- `preset` (a name from `GET /v1/presets`), `command_policy_profile` and `allowed_namespaces` follow the [session and turn policy rules](#session-and-turn-policy-fields).
- `provider`, `model`, `base_url`, `api_key`, `wire_api` (`"chat_completions"` | `"responses"`). Custom per-request `base_url` overrides do not inherit ambient server API keys unless `api_key` is explicitly provided; per-request `api_key` values are never persisted to disk.
- `fallback_models` (aliases `fallback_model`, `fallback_endpoints`): ordered failover chain accepting model name strings (inheriting the primary endpoint) or full endpoint objects:
  ```json
  {
    "fallback_models": [
      "backup-model",
      {
        "model": "alternate-model",
        "provider": "openai",
        "base_url": "http://127.0.0.1:9000/v1"
      }
    ]
  }
  ```
- `system_prompt` (optional system instruction override)
- `context_token_budget` (alias `context_budget`, positive integer input token budget for `MicroCompactor`)
- `complexity` (`"quick"` | `"inspection"` | `"engineering"` | `"multi_file"` | `"benchmark"`)
- `max_steps` (positive integer explicit step budget override)
- `permission_ruleset` (alias `permission`: `"plan_only"` | `"readonly"` | `"full"` | `"none"`)
- `permission_rules` (`[{"tool":"write","action":"ask","pattern":"*.rs"}]`) on hosts that permit custom rules. Strict hosts reject this field.
- `required_files`, `required_commands` (closeout deliverables verified by `ExecutionGuard`)
- `fold_max_bytes`, `fold_max_lines` (`ContextPack` single-output folding thresholds)
- `remaining_step_warn_threshold`, `repeat_call_threshold`, `inspection_loop_threshold`
- `trace_id` (optional trace correlation ID forwarded to Langfuse telemetry; also accepted at `metadata.trace_id`)
- `experience` (optional turn settings for snapshot recall)
  - `enabled` (a client can opt out, but cannot enable recall without an explicit snapshot policy)
  - `min_similarity_threshold` (float in `0.0..=1.0`, default `0.60`)
  - `active_domain_scope` (a scoped host rejects conflicting overrides with 403)
  - `top_k` (positive integer, default `1`)
  - `max_chars_per_item` (positive integer character cap per recalled strategy, default `200`)
  - `placement` (`"user_tail_guarded"` default — appends hints after the user prompt so system prompt KV cache prefixes remain unchanged; or `"system_head"` for placement ablation)
  - `include_guardrail` (bool, default `true` — wraps recalled hints with explicit reference-only guardrail framing; never modifies tool permissions)

---

### `GET /v1/turns/{turn_id}`

Returns the durable `TurnStateSnapshot` (`200 OK`). It includes the prompt and answer, status, step and tool counts, `usage`, `kernel_protection`, `watchdog`, closeout information, warnings, folded artifacts and pending approvals. A synchronous submission also returns this shape. The following excerpt shows selected fields from the [approval demo](../examples/01_sidecar_approval_sse.py) with v0.4.0 defaults and a four-step turn limit.

```json
{
  "status": "completed",
  "stop_reason": "completed",
  "preset": "guarded-fix",
  "context_token_budget": 32000,
  "steps": 2,
  "tool_calls": 1,
  "pending_approvals": [],
  "kernel_protection": {
    "harness_config_sha256": "fdb634ae04da7f622783fe6bcb1b85d6301b0e36a22e9fcf3f4e1f1c5c1f5ae4",
    "harness_config_summary": {
      "strict": true,
      "permission_ruleset": "PLAN_ONLY",
      "max_steps": 4,
      "context_token_budget": 32000
    },
    "tool_error_classes": {},
    "recalled_experiences": []
  }
}
```

The `usage` object in the turn and terminal event uses [NormalizedUsage](../crates/provider/src/resilience.rs). It reports `input_tokens`, `cached_input_tokens`, `cache_creation_input_tokens`, `uncached_input_tokens`, `output_tokens`, `reasoning_tokens`, `total_tokens`, `cost` and optional `latency_ms`. The trajectory adds `duration_s`, `turns` (model steps) and `tool_calls`.

#### StandardTrajectory 2.1

The fingerprint above covers the **complete** summary returned by the server. The excerpt shows only four of its fields. The session request uses `plan_only` and the summary serializes the resolved enum as `PLAN_ONLY`.

| Location | Field containing the protection record |
| --- | --- |
| Accepted turn (`202`) | `kernel_protection` with initial counters |
| Synchronous turn response and `GET /v1/turns/{turn_id}` | `kernel_protection` with current counters |
| Terminal SSE event | `params.kernel_protection` with final counters |
| Finalized `trajectory.jsonl` row (`schema_version: "2.1"`) | `kernel_protection` with final counters |

- `harness_config_summary` is an allowlist of effective settings, including permissions, limits, guard and compaction settings, tool surface, recall configuration and asset digests. Session IDs, workspace paths, credentials, model IDs and sampling options are excluded. Sensitive free text is represented by digests.
- `harness_config_sha256` is the lowercase SHA-256 of the complete canonical summary after all permitted overrides. [Recompute it](../ARCHITECTURE.md#recomputing-the-effective-configuration-fingerprint) before comparing configurations. `active_bundle_sha256` and `parent_sha256` describe snapshot lineage independently of CLI and HTTP overrides.
- `tool_error_classes` is a sparse map of cumulative counts for this turn, such as `{"guard.policy_block":1,"usage.path_not_found":2}`. An empty map means no classified failures. Read the last value once per turn to avoid double counting on SSE resume.

A failed `ToolResult` carries `error_class`. A successful result omits it. The trajectory records the class on `tool_results[]` alongside `step`, `call_id` and `name`. Failed tool events can carry `params.error_class`. Errors such as malformed calls and hook vetoes may count even without a regular result. The deterministic [classifier](../crates/tools/src/error_class.rs) uses exactly nine values.

| Value | Meaning |
| --- | --- |
| `env.timeout` | Execution deadline reached |
| `env.network` | Network connection or name resolution failure |
| `env.missing_dependency` | Required executable or package unavailable |
| `env.sandbox_denied` | OS sandbox denied the operation |
| `usage.invalid_args` | Malformed input or bad parameters |
| `usage.path_not_found` | Requested path or artifact missing |
| `guard.policy_block` | Approval denied, policy enforced or workspace boundary crossed |
| `guard.hook_veto` | Lifecycle hook vetoed an action |
| `unknown` | Failure matched no rule |

The SSE envelope still uses `schema_version: "openharness.sidecar_event.v1"` and `protocol_version: 2`. Consumers reading older records should tolerate absent configuration fields and counts.

#### Stop reasons

`stop_reason` is absent while queued or running. An approval pause records `awaiting_approval` on the snapshot and execution record. Resolve the request to continue the same turn. For finalized turns, check both `status` and `stop_reason` in the snapshot and terminal event. An incomplete turn also uses the `turn/completed` event.

| `stop_reason` | Corresponding `status` | Meaning |
| --- | --- | --- |
| `"completed"` | `"completed"` | Model finished cleanly and all required closeout deliverables passed |
| `"awaiting_approval"` | `"waiting_approval"` (async) or `"awaiting_approval"` (sync) | Pending approval. Read `pending_approvals` and submit a decision. |
| `"output_truncated"` | `"incomplete"` | A truncated model response could no longer be retried |
| `"hook_veto_exhausted"` | `"incomplete"` | A finish veto exhausted retries or remaining steps |
| `"step_budget_exhausted"` | `"incomplete"` | Turn exhausted `max_steps` before producing a complete final answer |
| `"closeout_artifacts_missing"` | `"incomplete"` | Turn ended with missing or failing `required_files` / `required_commands` |
| `"cancelled"` | `"cancelled"` | Turn was cancelled via `POST /v1/turns/{turn_id}/cancel` or shutdown |
| `"failed"` | `"failed"` | Unrecoverable provider or runtime error (`error` populated) |
| `"interrupted"` | `"interrupted"` | In-flight turn recovered as interrupted after an unclean process restart |

---

### `GET /v1/turns/{turn_id}/events`

Server-Sent Events (`text/event-stream; charset=utf-8`) stream of `SidecarEvent` envelopes persisted in `turns/{turn_id}.events.jsonl`:

```text
id: 1
event: turn/started
data: {"event_id":"evt:sess_1:turn_1:1","schema_version":"openharness.sidecar_event.v1","protocol_version":2,"session_id":"sess_1","turn_id":"turn_1","sequence":1,"method":"turn/started","params":{...},"created_at_ms":1766563200010}
```

Resume & control options:

- `Last-Event-ID: <seq>` request header or `?cursor=<seq>` (alias `?last_event_id=<seq>`): replays only events with `sequence > cursor` without duplication.
- `?follow=false`: flushes currently buffered events after `cursor` and closes immediately.
- `?timeout_ms=<ms>`: maximum live wait window per connection (default `30000`, max `300000`), emitting `: ping` comments every 5 seconds while idle.

Event `method` catalog:

- The lifecycle starts with `turn/started`. The runtime emits `turn/completed`, `turn/failed` or `turn/cancelled` on finalization. Read `params.stop_reason`, `params.usage` and [`params.kernel_protection`](#standardtrajectory-21). After a crash, check the recovered snapshot for `interrupted` even if the event log ends early.
- Agent output: `item/agentMessage/delta`
- Tool execution: `item/toolCall/started`, `item/toolCall/completed`, `item/toolCall/failed`
- Context folding, compaction & experience recall: `tool/output_folded`, `context/compacted`, `experience/recalled`
- Guardrails and approvals include `guard/warning`, `policy/command_blocked`, `turn/approval_requested` and `turn/approval_resolved`.

A blocked command produces `policy/command_blocked` before a subprocess starts. Its `params` include `step`, `call_id`, `tool`, `code`, `reason`, optional `rule_id` and the cumulative `kernel_protection.policy_blocked_commands` counter. Use the counter from the event or snapshot when resuming a stream to avoid double counting.

For a recovery action, `turn/approval_requested` and the corresponding `pending_approvals` record include `risk_tier` (`remediate`), `policy_rule_id`, `command_preview` and `risk_summary`. These fields are optional on other approvals. Review the target and risk before replying. The decision payload stays the same.

---

### `POST /v1/turns/{turn_id}/approvals/{request_id}`

Resolves a pending tool approval request and resumes the paused turn (`200 OK`):

```json
{ "decision": "approve" }
```

or

```json
{ "decision": "deny", "reason": "mutations locked during release freeze" }
```

Returns `409 Conflict` with `code: "approval_already_resolved"` if the request was already decided, or `code: "turn_finished"` if the turn has already terminated.

---

### `POST /v1/turns/{turn_id}/cancel`

Idempotently cancels a running or approval-paused turn (`200 OK`):

```json
{
  "ok": true,
  "turn_id": "turn_1766563200000_1",
  "status": "cancelling",
  "already_terminal": false
}
```
