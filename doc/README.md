# OpenHarness Documentation

## Core Guides & References

- [README](../README.md) — Project overview, local setup, SDKs and CLI, and defense-in-depth capabilities
- [MODULES](../MODULES.md) — 7-crate dependency DAG, Studio asset, SDKs, and embedding boundaries
- [Scenario Playbooks](scenarios.md) — End-to-end CLI, Web Studio, and 5-line Python/TypeScript guides for `repo-doctor`, `guarded-fix`, and `log-triage`
- [Sidecar HTTP/SSE API](sidecar-api.md) — Complete HTTP/SSE endpoints (`GET /`, `/v1/presets`, sessions, turns, approvals, artifact slices), `409 lease_conflict`, `NormalizedUsage`, and `KernelProtection` schemas
- [Runtime and evaluation](../ARCHITECTURE.md) — Snapshot lineage and the two file contracts
- [Kernel architecture](architecture.md) — Kernel internals (`ContextPack`, `ExecutionGuard`, durable ledger, and Sidecar runtime)

## Interactive Console, Embed SDKs & Runnable Examples

- [OpenHarness Studio (`studio.html`)](../crates/http/assets/studio.html) — Single-file (<55 KB, zero-dependency) interactive Web Console served at `GET /` and `GET /studio`
- [Python Embed SDK (`openharness.py`)](../sdk/python/openharness.py) & [E2E Test Suite](../sdk/python/test_openharness_sdk.py) — Zero-dependency stdlib Python Sidecar client
- [TypeScript Embed SDK (`openharness.ts`)](../sdk/ts/openharness.ts) — Zero-dependency Web `fetch` TypeScript Sidecar client
- [Example 01: Sidecar Approval + SSE Resume](../examples/01_sidecar_approval_sse.py)
- [Example 02: ContextPack Folding + Loop Guard](../examples/02_context_fold_and_guard.py)
- [Example 03: Guarded Repo Bugfix (Flagship Offline Demo)](../examples/03_guarded_repo_bugfix.py)
