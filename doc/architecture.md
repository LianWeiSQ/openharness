# OpenHarness kernel internals

The CLI and sidecar use the same Rust turn loop. For the policy model, snapshot lineage and trajectory contract, see [Architecture](../ARCHITECTURE.md). For source files and entry points, see [Modules](../MODULES.md).

## From admission to the first model request

1. The host selects a verified snapshot. The default `guarded-fix` preset enables `strict` and uses `plan_only`. HTTP session and turn requests are checked against host restrictions.
2. `TurnLease` acquires exclusive ownership before the runtime loads the transcript. A heartbeat keeps the lease alive while a model or approver is responding. Each write checks a fencing token.
3. `TurnConfig::prepare_inputs` redacts the user prompt and the system prompt with its skill catalog. It prepares the effective settings summary and its fingerprint before dynamic recall. Recall is off unless a verified snapshot opts in.

## Ledger and model context

The session store keeps messages, events, execution state and tool artifacts. `ContextPack` projects a bounded history for the model. It preserves tool call and result pairs, and records the projection hashes and receipt. The three shipped presets fold tool output above 16 KiB or 200 lines. A short head and tail replace the oversized output in context. The model can page through the stored artifact with `read_artifact`.

Compaction and folding have separate limits. Compaction reduces accumulated history when the token budget is reached. Folding limits a single result. The `sandbox` preset uses 128,000 and 80,000 tokens as high and low watermarks.

## Execution and approval

`ExecutionGuard` applies the step budget and detects repeated calls and long inspection sequences. The default budgets are 24 steps for `guarded-fix`, 12 for `repo-doctor` and 48 for `sandbox`. Explicit limits remain subject to snapshot caps. The final text-only step keeps tool schemas available for prefix stability and discards any calls returned for that step.

The permission manager evaluates `allow`, `ask` and `deny`. In a default sidecar, edits, writes and shell commands suspend execution at `ApprovalGate`. The client receives `turn/approval_requested` and submits a decision. The CLI denies these requests unless launched with `--yes`. Workspace boundaries and command policies still apply after approval.

The runtime records failures with the [shared nine-class vocabulary](../ARCHITECTURE.md#classifying-failures). Before completion it checks that required files exist and are nonempty, and that required commands succeeded. Missing deliverables can trigger a follow-up while steps remain. An unresolved closeout ends with `incomplete`.

## Finalization and recovery

The runtime appends a redacted StandardTrajectory 2.1 row to `trajectory.jsonl` under the session lease. Terminal SSE events include the same configuration fingerprint and per-turn error counts. The sidecar persists snapshots and resumable event logs under `turns/<turn_id>.snapshot.json` and `turns/<turn_id>.events.jsonl`. After an unclean shutdown, WAL recovery handles torn tails and the sidecar marks unfinished work as interrupted. Effect receipts let the runtime recognize previously recorded effects during retries.
