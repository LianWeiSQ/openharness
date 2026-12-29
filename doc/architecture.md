# OpenHarness kernel internals

See the [top-level architecture](../ARCHITECTURE.md) for the three memory tiers, snapshot lineage, rollback and trajectory formats.

OpenHarness is a self-contained Rust agent runtime designed to run either embedded as a Rust library (`openharness-core` / `openharness-http`) or out-of-process as a single-binary HTTP/SSE sidecar (`openharness serve`).

## 1. Durable Session Ledger vs. Model Context Projection (`ContextPack`)

The runtime separates what is persisted on disk from what is sent to a model provider:

- **Durable Ledger (`openharness-session`)**: stores append-only messages, events, parts, durable execution lifecycle records (`lifecycle.jsonl`), and raw tool output artifacts (`artifacts/<artifact_id>.txt`).
- **Context Projection (`openharness-core::ContextPackBuilder`)**: builds a deterministic, budget-checked message projection (`pack_hash`, `provider_input_hash`, `receipt`) for each model step.
- **Oversized Tool-Output Folding (`openharness-core::folding`)**: when a tool or MCP call exceeds `max_bytes` (default `16 KiB`) or `max_lines` (default `200`), raw output is written to the session artifact store and replaced in the model projection by a head/tail summary with total byte/line counts and `read_artifact` pagination instructions.
- **Pair Integrity (`enforce_tool_pair_integrity`)**: guarantees the projected history never contains orphaned `Role::Tool` results or dangling assistant `tool_calls`.

## 2. `ExecutionGuard` Runtime Controls

`openharness-core::guard::ExecutionGuard` enforces runtime safety and convergence on every step:

1. **Adaptive Step Budgets (`TaskComplexity`)**:
   - `quick`: 4 steps
   - `inspection`: 8 steps
   - `engineering` (base tier): 24 steps
   - `multi_file`: 36 steps before preset overrides. The default `open-evolve` preset sets 48
   - `benchmark`: 80 steps
   - Explicit `max_steps` overrides always take precedence.
2. **Remaining-Step Warnings & Final Text-Only Step**:
   - When `max_steps > 1`, the final request keeps the full tools schema and `tool_choice=auto`. The runtime discards calls and emits `ignored_tool_calls`.
   - When `remaining_tool_steps <= remaining_step_warn_threshold` (default `2`), `ExecutionGuard` emits a `remaining_tool_steps_low` warning and injects a convergence steering prompt.
3. **Loop Guards**:
   - **Repeated identical tool calls**: canonicalizes `(tool_name, sha256(canonical_json(input)))` and blocks execution once consecutive identical calls hit `repeat_call_threshold` (default `3`), emitting `repeat_tool_call_blocked`.
   - **Read-heavy inspection streaks**: classifies `read`, `read_artifact`, `grep`, `glob`, `ls`, `code_search`, and read-only `bash` commands (`git status`, `git diff`, `cat`, etc.) as inspection; warns (`inspection_loop_detected`) at `inspection_loop_threshold` (5 in the base guard, 8 in open-evolve) and resets on edits, writes, or verification after a patch.
4. **Permissions, Approval Gate & Closeout Checks**:
   - Tool calls are evaluated against `PermissionManager` (`allow`, `ask`, `deny`).
   - Calls matching `ask` suspend the turn via `ApprovalGate` and emit `turn/approval_requested`.
   - Before accepting a final answer, `CloseoutSpec` checks `required_files` (present and non-empty) and `required_commands` (previously succeeded). If missing and tool steps remain, a follow-up prompt is injected; if no tool steps remain, the turn completes with status `incomplete` and emits `closeout_artifacts_missing`.

## 3. Sidecar HTTP/SSE Layer

`openharness-http` runs on `std::net::TcpListener` with per-connection threads, a condition-variable event bus, and disk-backed turn snapshots (`turns/<turn_id>.snapshot.json`) plus event logs (`turns/<turn_id>.events.jsonl`). On startup, interrupted turns from prior crashes are reconciled cleanly via `DurableExecutionStore::recover_session`.
