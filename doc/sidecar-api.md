# Sidecar HTTP / SSE API Reference

Default listen address: `http://127.0.0.1:8787` (`openharness serve --host 127.0.0.1 --port 8787`).

If `--auth-token <secret>` (or `OPENHARNESS_SERVER_TOKEN`) is configured, every route except `GET /healthz` (and `/api/health`) requires either:

- `Authorization: Bearer <secret>`
- `X-OpenHarness-Token: <secret>`

## Endpoints

### `GET /healthz` (alias `GET /api/health`)

Returns service liveness metadata:

```json
{
  "ok": true,
  "service": "openharness",
  "version": "0.2.0",
  "workspace": "/path/to/workspace",
  "auth_required": false,
  "recovered_turns": 0
}
```

### `POST /v1/sessions`

Creates a durable session (`201 Created`).

Request body (all fields optional):

```json
{
  "title": "Fix parser bug",
  "permission_ruleset": "plan_only",
  "complexity": "engineering",
  "max_steps": 24,
  "required_files": ["ANALYSIS_REPORT.md"]
}
```

### `GET /v1/sessions` and `GET /v1/sessions/{session_id}`

Lists sessions or returns full session state (`messages`, `artifacts`, `executions`, `metadata`).

### `GET /v1/sessions/{session_id}/artifacts/{artifact_id}?offset=0&limit=100`

Returns a paginated, line-numbered slice of a folded large tool output artifact.

### `POST /v1/sessions/{session_id}/turns`

Submits a turn. Set `"async": true` (default) for `202 Accepted` with `events_url`, or `"async": false` to block until completion (`200 OK`).

Supported fields:

- `prompt` (required string)
- `async` (bool, default `true`)
- `provider`, `model`, `base_url`, `api_key`, `wire_api`
- `complexity` (`quick` | `inspection` | `engineering` | `multi_file` | `benchmark`)
- `max_steps` (u64 explicit override)
- `permission_ruleset` (`plan_only` | `readonly` | `full` | `none`)
- `permission_rules` (`[{"tool":"write","action":"ask","pattern":"*.rs"}]`)
- `required_files`, `required_commands`
- `fold_max_bytes`, `fold_max_lines`
- `remaining_step_warn_threshold`, `repeat_call_threshold`, `inspection_loop_threshold`

### `GET /v1/turns/{turn_id}`

Returns the current durable `TurnStateSnapshot`: `status`, `answer`, `steps`, `tool_calls`, `usage`, `closeout_status`, `missing_artifacts`, `pending_approvals`, `warnings`, `folded_artifacts`, `guard_metrics`, `error`.

### `GET /v1/turns/{turn_id}/events`

Server-Sent Events (`text/event-stream`) stream of `SidecarEvent` envelopes:

```text
id: 1
event: turn/started
data: {"event_id":"evt:...","sequence":1,"method":"turn/started","params":{...}}
```

Resume & control options:

- `Last-Event-ID: <seq>` header or `?cursor=<seq>` query parameter: replays only events with `sequence > cursor`.
- `?follow=false`: returns buffered events and closes immediately.
- `?timeout_ms=<ms>`: maximum live wait window (default `30000`, max `300000`).

Event methods:
`turn/started`, `item/agentMessage/delta`, `item/toolCall/started`, `item/toolCall/completed`, `item/toolCall/failed`, `tool/output_folded`, `guard/warning`, `turn/approval_requested`, `turn/approval_resolved`, `turn/completed`, `turn/failed`, `turn/cancelled`.

### `POST /v1/turns/{turn_id}/approvals/{request_id}`

Resolves a pending approval request and resumes the paused turn:

```json
{ "decision": "approve" }
```

or

```json
{ "decision": "deny", "reason": "read-only review" }
```

### `POST /v1/turns/{turn_id}/cancel`

Idempotently cancels a running or approval-paused turn. Returns `200 OK` with `already_terminal: true` if the turn has already finished or been cancelled.
