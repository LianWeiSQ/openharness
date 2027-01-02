# OpenHarness documentation

## Running and embedding

- [Quickstart](../README.md) — Build the CLI, start a strict sidecar and run a loopback approval demo.
- [Scenario guides](scenarios.md) — Select a preset, inspect a repository, approve a fix or page through folded output.
- [HTTP/SSE reference](sidecar-api.md) — Create sessions, resolve approvals, resume events and inspect turn records.
- [Module map](../MODULES.md) — Find the Rust crates, [Python client](../sdk/python/openharness.py) and [TypeScript client](../sdk/ts/openharness.ts).
- [Migration notes](../CHANGELOG.md) — Review v0.4.0 defaults and update existing hosts and clients.

## Configuration and diagnostics

- [Architecture](../ARCHITECTURE.md) — Verify v3 snapshots, restore an approved parent and compare StandardTrajectory 2.1 fingerprints.
- [Kernel internals](architecture.md) — Follow a turn from admission through context projection, approval, finalization and recovery.
- [Approval and SSE resume](../examples/01_sidecar_approval_sse.py), [context folding and loop detection](../examples/02_context_fold_and_guard.py) and [guarded repository fix](../examples/03_guarded_repo_bugfix.py) use loopback models.
