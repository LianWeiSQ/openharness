# Changelog

## Unreleased / v0.4.0

### Breaking Changes

- **Strict by default.** `init`, `serve`, `run` and new SDK sessions now use `guarded-fix` (24 steps, 32,000 input tokens). Reads are allowed. Edits and shell commands require approval. The headless CLI denies these requests unless you pass `--yes`. Use the sidecar for individual decisions. A strict host rejects attempts to change its preset or grant full permissions.
- **Three built-in presets remain.** Eight presets became three. Four scenarios were archived (`log-triage`, `k8s-triage`, `gpu-doctor`, `airgap-diag`) and merging two full-access presets removed the fifth entry. Use `repo-doctor` for read-only work. For the former log settings, set `context_token_budget=8192`, `fold_max_bytes=8192`, `fold_max_lines=120` and `repeat_call_threshold=2` on a read-only session. The archive tag `v0.3-presets-archive` preserves the old files. Review any command policies separately before migrating.
- **Explicit sandbox access.** `open-evolve`, `coding-sandbox` and `swe-bench` select `sandbox` with a deprecation warning on stderr for one release. Replace these names in workspace settings, snapshots and clients. In particular, older generated workspaces may still name a full-access preset. To adopt the new default, set `preset = "guarded-fix"` and `strict = true` in `.openharness.toml`.
- **Recall is off by default.** A workspace JSONL file, `--experience-store`, workspace settings and HTTP overrides cannot enable recall. Include `experiences.jsonl` and the policy below in a trusted snapshot, update its file hashes, sizes and bundle digest, and load it with `--bundle <dir>` or a verified bundle library. Use `--no-experience` to suppress even explicitly enabled recall.

```toml
# policy.toml
[experience]
enabled = true
```

### Migrating full-access jobs

Use an externally isolated workspace. The preset itself provides no OS isolation. Start a fresh workspace with `openharness init --sandbox`, or use `openharness serve --sandbox` or `openharness run --preset sandbox "your task"` in an unpinned workspace. Remove any conflicting `strict = true` setting only in that isolated workspace. For SDK calls against a sandbox host, pass `preset="sandbox"` in Python or `{ preset: "sandbox" }` in TypeScript. New unlocked sessions otherwise request `guarded-fix`.

The sandbox keeps full permissions, the slim tool list, the 48-step budget and 128,000/80,000 token watermarks. Its task-specific instructions live in `bundles/sandbox/system_prompt.txt`. The default prompt covers preserving user changes, protecting credentials, avoiding remote pushes, cleaning up temporary files and reporting verification.
