# Changelog

## [0.4.0] - 2027-01-02

### Breaking Changes

**OH-1 · Strict by default.** New workspaces, CLI runs and sidecars default to `guarded-fix` with `strict` enabled, 24 steps and a 32,000-token input budget. Reads are allowed. File writes, edits and shell commands require approval. Headless `run` denies requests unless invoked with `--yes`. Use the sidecar or an SDK for individual decisions. The neutral default prompt covers preserving user changes, protecting credentials, avoiding remote pushes, cleaning up temporary files and reporting verification.

- **Existing workspaces.** Check explicit settings before upgrading. Set `preset = "guarded-fix"` and `strict = true` in `.openharness.toml` to adopt the new default. Start with `openharness serve --strict`. A strict host rejects full access and conflicting HTTP overrides return `403 policy_override_forbidden`.
- **Three presets remain.** Choose `guarded-fix` for approved changes, `repo-doctor` for read-only diagnostics or `sandbox` for externally isolated jobs. The former `log-triage`, `k8s-triage`, `gpu-doctor` and `airgap-diag` presets are archived under `v0.3-presets-archive`. Review command policies separately. For the former log limits, launch `openharness serve --preset repo-doctor` and set `context_token_budget=8192`, `fold_max_bytes=8192`, `fold_max_lines=120` and `repeat_call_threshold=2` in the session.
- **Full-access migration.** The deprecated aliases `open-evolve`, `coding-sandbox` and `swe-bench` resolve to `sandbox` with a warning for one release. Replace them in workspace settings, snapshots and clients. Use `openharness init --sandbox` in a fresh, externally isolated workspace or `openharness serve --preset sandbox` in an isolated workspace without a strict pin. This preset retains the slim tool list, 48 steps and 128,000/80,000 token watermarks. It provides no OS isolation.
- **SDK migration.** With no explicit policy, new SDK sessions inherit a locked host or request `guarded-fix` on an unlocked host. For a full-access job on a sandbox host pass `preset="sandbox"` in Python or `{ preset: "sandbox" }` in TypeScript. A client cannot unlock a strict host.
- **Experience recall is off.** A workspace file, `--experience-store` or an HTTP request alone cannot enable recall. Include `experiences.jsonl` in a verified snapshot, set `enabled = true` under `[experience]` in `policy.toml` and regenerate the file entries and bundle digest. Load with `--bundle` or a verified library. `--no-experience` disables recall even when the snapshot opts in.

### Runtime snapshots (OH-2)

- `openharness.bundle.v3` loads `preset.toml`, `system_prompt.txt`, `policy.toml`, individually listed `skills/` files and `tool_descriptions.json` from verified bytes. Start a new process to load a new revision without rebuilding. The three defaults use the same verifier with an embedded fallback for a missing default directory.
- For overridable settings, precedence is built-in defaults < verified snapshot < CLI flags < HTTP session options. A turn may override session defaults within policy limits. `openharness doctor --bundle` reports the verified inventory. Use the approved `parent_sha256` and `bundle rollback --expected-sha256` to restore a prior revision.

### StandardTrajectory 2.1 (OH-3)

- Each finalized turn records the redacted `kernel_protection.harness_config_summary` and its canonical JSON digest `kernel_protection.harness_config_sha256`. The turn response and terminal SSE event expose the same fields. Compare effective configuration across runs and track the model, sampling and task environment separately.
- Consumers of earlier trajectories should handle missing fingerprints. The sidecar event envelope remains `openharness.sidecar_event.v1` with protocol version 2.

### Tool failure attribution (OH-4)

- Deterministic rules attach `ToolResult.error_class` to failures and aggregate counts in `kernel_protection.tool_error_classes`. Successful calls omit the field. The [nine classes](ARCHITECTURE.md#classifying-failures) are `env.timeout`, `env.network`, `env.missing_dependency`, `env.sandbox_denied`, `usage.invalid_args`, `usage.path_not_found`, `guard.policy_block`, `guard.hook_veto` and `unknown`.
