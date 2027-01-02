# OpenHarness

OpenHarness v0.4.0 is an embeddable Rust runtime for production coding agents and the reference runtime for the [Agent-Eval](https://github.com/LianWeiSQ/agent-eval) change gate. Use the CLI, link the Rust crates or connect over HTTP/SSE.

- [Run with approvals](#how-to-run-strict-by-default) for writes and shell commands by default.
- [Inspect StandardTrajectory 2.1](#what-standardtrajectory-21-records) to verify the effective configuration and see why tools failed.
- [Load a verified snapshot](#asset-snapshots--rollback) without rebuilding and restore an approved parent if results regress.

> **Chinese Overview · 中文导览**　OpenHarness 是可独立嵌入的编程智能体运行时。默认在写文件和执行命令前请求审批。每轮轨迹记录可复算的配置指纹与工具失败分类，供 Agent-Eval 对比变更。新配置通过不可变快照发布，发现退化时可沿父快照谱系退回已准入版本。

## How to Run (Strict by Default)

Start in the repository root with a current stable Rust toolchain, port 8787 free and a clean shell without provider, telemetry or sidecar authentication settings. Keep this terminal open.

```sh
cargo build --locked --release --bin openharness
export PATH="$PWD/target/release:$PATH"
openharness --version
work=$(mktemp -d /tmp/openharness.XXXXXXXX)
openharness init --workspace "$work"
openharness doctor --workspace "$work" --format json
openharness serve --workspace "$work"
```

In a second terminal at the repository root, run this Python 3.10+ demo. It starts a loopback model, approves one write to `DEMO_NOTE.txt` in the temporary workspace and resumes the event stream. No provider key is needed.

```sh
OPENHARNESS_URL=http://127.0.0.1:8787 python3 examples/01_sidecar_approval_sse.py
```

| Preset | Steps | Permissions |
| --- | ---: | --- |
| `guarded-fix` (default) | 24 | `strict` allows reads and requires explicit approval for edits, writes and shell commands. |
| `repo-doctor` | 12 | Read-only repository inspection. |
| `sandbox` | 48 | Full access. Use `--sandbox` or `--preset sandbox` only in an externally isolated workspace. |

Experience recall is off by default. Only a verified snapshot policy can enable it. Headless `run` denies approval requests unless you supply `--yes`. Review existing workspace settings before [upgrading](CHANGELOG.md).

## What StandardTrajectory 2.1 Records

After the demo, stop the sidecar with Ctrl+C. In the first terminal, inspect the session and its single turn.

```sh
openharness session list --workspace "$work" --format json
cat "$work"/.openharness/sessions/*/trajectory.jsonl | python3 -m json.tool --json-lines
```

Each finalized turn records usage, stop reason, lineage and tool results. The trajectory, turn response and terminal SSE event (`params`) share `kernel_protection`.

- `kernel_protection.harness_config_sha256` hashes the redacted `harness_config_summary` after merging built-in defaults < verified snapshot < CLI flags < HTTP session options. A turn can override session defaults within host policy. The summary excludes session IDs, workspace paths, credentials, model IDs and sampling parameters.
- Failed tools carry `ToolResult.error_class`. The nine deterministic values are `env.timeout`, `env.network`, `env.missing_dependency`, `env.sandbox_denied`, `usage.invalid_args`, `usage.path_not_found`, `guard.policy_block`, `guard.hook_veto` and `unknown`. `kernel_protection.tool_error_classes` counts them per turn.

Look for `"max_steps": 4` in the summary. The demo requests four steps while the preset allows 24 by default. For an A/B gate, hold the task, environment, model and sampling settings fixed. Agent-Eval can recompute each fingerprint, check which settings changed and compare failure counts alongside outcomes.

## Asset Snapshots & Rollback

An immutable `openharness.bundle.v3` directory holds `preset.toml`, `system_prompt.txt` and `policy.toml`, with optional `skills/` and `tool_descriptions.json`. Publish changes in a new directory, verify its manifest and start a new process with `--bundle`. No rebuild is required.

For rollback, stop the host and match the child's `parent_sha256` to a trusted approval record. Verify that parent and pin its recorded digest during restore. Back up local assets first. Rollback replaces workspace tools, hooks and experience data, preserves the session ledger and leaves source edits in place.

This drill restores the shipped `guarded-fix` root in the temporary workspace. It has no parent of its own. Restart with the restored directory and stop with Ctrl+C when finished.

```sh
openharness doctor --bundle bundles/guarded-fix --workspace "$work" --format json
openharness bundle verify --strict --bundle bundles/guarded-fix --format json
openharness bundle rollback --workspace "$work" --to-bundle bundles/guarded-fix \
  --expected-sha256 61edbbe198a2101c061f4c673fc025ad9fb147a1f3143684f9ffa1379245aad0 --format json
openharness serve --workspace "$work" --bundle bundles/guarded-fix
```

## Roadmap

The following features are planned for later releases.

- **v0.5** — A `run_manifest`, regression tasks exported from real failures with `session export-task` and delayed feedback through `/outcome`.
- **v1.0** — Step-k branching and replay from the write-ahead log, percentage-based shadow and canary rollouts, snapshot signing and deterministic code guardrails for admission.

## Integration guides

[Architecture and file contracts](ARCHITECTURE.md) · [Crate and SDK map](MODULES.md) · [HTTP/SSE API](doc/sidecar-api.md) · [Python](sdk/python/openharness.py) · [TypeScript](sdk/ts/openharness.ts)

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
