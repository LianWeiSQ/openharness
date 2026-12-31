//! Rigorous integration and invariant tests for Issue #92:
//! - Multi-turn token-budgeted `ContextPack` micro-compaction (35+ steps)
//! - Semantic anchor preservation (`required_files`, `required_commands`, folded `artifact_id`,
//!   explicit user constraints, and unresolved errors)
//! - Strict mathematical `tool_call` <-> `tool_result` atomic pair pruning invariants across
//!   parallel multi-tool calls and extreme token budget sweeps
//! - End-to-end `run_agent_turn` integration keeping `SessionStore` ledger 100% lossless

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use openharness_core::{
    AllowAllApprovalGate, CloseoutCheckResult, CloseoutSpec, CloseoutStatus, CompactionContext,
    ContextBudgetConfig, ContextPackBuilder, ContextPackInput, GuardWarning, MicroCompactor,
    ProjectionViolationKind, ScriptedModelDriver, SemanticAnchorKind, ToolOutputFoldConfig,
    TurnConfig, TurnStatus, estimate_message_tokens, estimate_prompt_tokens, estimate_tokens,
    fold_tool_output, partition_atomic_units, run_agent_turn, validate_projection_invariants,
};
use openharness_protocol::{
    ChatMessage, PermissionManager, PermissionRuleset, Role, SidecarEvent, ToolCall, Usage,
};
use openharness_provider::ProviderStepResponse;
use openharness_session::{FileSessionStore, Session};
use openharness_tools::Toolkit;
use serde_json::{Value, json};

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("openharness-compaction-{label}-{seq}-{now}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn assistant_with_calls(text: &str, calls: Vec<(&str, &str, Value)>) -> ChatMessage {
    let mut msg = ChatMessage::new(Role::Assistant, text);
    let arr: Vec<Value> = calls
        .into_iter()
        .map(|(call_id, name, input)| {
            json!({
                "call_id": call_id,
                "name": name,
                "input": input,
            })
        })
        .collect();
    msg.metadata
        .insert("tool_calls".to_string(), Value::Array(arr));
    msg
}

fn tool_result_msg(call_id: &str, name: &str, content: impl Into<String>) -> ChatMessage {
    let mut msg = ChatMessage::new(Role::Tool, content);
    msg.name = Some(name.to_string());
    msg.tool_call_id = Some(call_id.to_string());
    msg
}

fn step_with_calls(text: &str, calls: Vec<ToolCall>) -> ProviderStepResponse {
    ProviderStepResponse {
        text: text.to_string(),
        tool_calls: calls,
        finish_reason: "tool_calls".to_string(),
        usage: Usage {
            input_tokens: 120,
            output_tokens: 45,
            cost: 0.001,
        },
        events: Vec::new(),
    }
}

fn final_step(text: &str) -> ProviderStepResponse {
    ProviderStepResponse {
        text: text.to_string(),
        tool_calls: Vec::new(),
        finish_reason: "stop".to_string(),
        usage: Usage {
            input_tokens: 90,
            output_tokens: 30,
            cost: 0.0005,
        },
        events: Vec::new(),
    }
}

#[test]
fn thirty_five_step_session_compacts_within_budget_preserving_head_tail_and_immutable_ledger() {
    let mut ledger = Vec::new();
    ledger.push(ChatMessage::new(
        Role::System,
        "You are OpenHarness kernel engineer. Keep invariants intact.",
    ));
    ledger.push(ChatMessage::new(
        Role::User,
        "Refactor crates/core compaction engine.\nMUST NOT touch Cargo.lock.\n严禁修改 crates/core 以外的文件。",
    ));

    // Build 35 multi-turn tool steps with realistic verbose outputs.
    for step in 1..=35_usize {
        let call_id = format!("call_step_{step:02}");
        if step == 7 {
            // Step 7: initial compile failure that gets resolved at step 12.
            ledger.push(assistant_with_calls(
                "Running cargo test to verify baseline.",
                vec![(
                    &call_id,
                    "bash",
                    json!({"command": "cargo test -p openharness-core"}),
                )],
            ));
            ledger.push(tool_result_msg(
                &call_id,
                "bash",
                "ERROR: test failed in crates/core/src/compaction.rs: missing anchor check",
            ));
        } else if step == 12 {
            // Step 12: same command succeeds -> resolves step 7 error.
            ledger.push(assistant_with_calls(
                "Re-running cargo test after fix.",
                vec![(
                    &call_id,
                    "bash",
                    json!({"command": "cargo test -p openharness-core"}),
                )],
            ));
            ledger.push(tool_result_msg(
                &call_id,
                "bash",
                "test result: ok. 27 passed; 0 failed;\n".repeat(12),
            ));
        } else if step == 15 {
            // Step 15: folded large output producing durable artifact_id.
            ledger.push(assistant_with_calls(
                "Reading large diagnostic trace.",
                vec![(&call_id, "bash", json!({"command": "cat logs/trace.log"}))],
            ));
            let mut folded_msg = tool_result_msg(
                &call_id,
                "bash",
                "[TOOL OUTPUT FOLDED | tool=bash | artifact_id=art_trace_0015 | total_bytes=98304 | total_lines=1420]\n--- head ---\n1: boot ok\n[READ GUIDANCE] call read_artifact",
            );
            folded_msg
                .metadata
                .insert("artifact_id".to_string(), json!("art_trace_0015"));
            folded_msg
                .metadata
                .insert("original_bytes".to_string(), json!(98_304));
            folded_msg
                .metadata
                .insert("original_lines".to_string(), json!(1_420));
            ledger.push(folded_msg);
        } else if step % 3 == 0 {
            let file_path = format!("crates/core/src/module_{step:02}.rs");
            ledger.push(assistant_with_calls(
                &format!("Applying edit at step {step}."),
                vec![(
                    &call_id,
                    "edit",
                    json!({"file_path": file_path, "old": "foo", "new": "bar"}),
                )],
            ));
            ledger.push(tool_result_msg(
                &call_id,
                "edit",
                format!(
                    "Edited {file_path} successfully.\n{}",
                    "diff context line with code symbols fn(a: &str) -> Result<()> { Ok(()) }\n"
                        .repeat(10)
                ),
            ));
        } else {
            let file_path = format!("crates/core/src/inspect_{step:02}.rs");
            ledger.push(assistant_with_calls(
                &format!("Inspecting {file_path} at step {step}."),
                vec![(&call_id, "read", json!({"file_path": file_path}))],
            ));
            ledger.push(tool_result_msg(
                &call_id,
                "read",
                format!(
                    "File {file_path} contents:\n{}",
                    "pub fn helper(input: &[u8]) -> usize { input.len() }\n".repeat(12)
                ),
            ));
        }
    }

    let original_ledger_snapshot = ledger.clone();
    let cfg = ContextBudgetConfig::new(2_400, 400, 4); // effective input budget = 2_000
    let compactor = MicroCompactor::new(cfg.clone());
    let ctx = CompactionContext {
        system_prompt: Some("Kernel runtime system instructions.".to_string()),
        closeout_spec: Some(CloseoutSpec {
            required_files: vec!["crates/core/src/compaction.rs".to_string()],
            required_commands: vec!["cargo test -p openharness-core".to_string()],
        }),
        closeout_check: Some(CloseoutCheckResult {
            status: CloseoutStatus::Incomplete,
            missing_files: vec!["crates/core/src/compaction.rs".to_string()],
            missing_commands: Vec::new(),
        }),
        ..CompactionContext::default()
    };

    let projection = compactor.compact(&ledger, &ctx);

    // 1. Source ledger is untouched (immutability guarantee).
    assert_eq!(ledger, original_ledger_snapshot);
    assert_eq!(ledger.len(), 2 + 35 * 2);

    // 2. Compaction fired and strictly compressed prompt tokens within effective budget.
    println!(
        "35-step compaction metrics: original_tokens={}, projected_tokens={}, effective_budget={}, compacted_units={}, tail_units={}, anchors={}",
        projection.original_tokens,
        projection.projected_tokens,
        projection.effective_input_budget,
        projection.compacted_unit_count,
        projection.tail_unit_count,
        projection.anchors.len()
    );
    assert!(projection.compacted);
    assert!(!projection.budget_exceeded);
    assert!(
        projection.original_tokens > projection.effective_input_budget,
        "expected 35-step history ({}) to exceed budget ({})",
        projection.original_tokens,
        projection.effective_input_budget
    );
    assert!(
        projection.projected_tokens <= cfg.effective_input_budget(),
        "projected tokens {} exceeded effective budget {}",
        projection.projected_tokens,
        cfg.effective_input_budget()
    );
    assert!(
        projection.projected_tokens < projection.original_tokens / 3,
        "expected significant compression: {} -> {}",
        projection.original_tokens,
        projection.projected_tokens
    );

    // 3. Three-segment structure: Pinned Head (2) + Middle Epoch Summary (1) + Recent Tail (4 steps = 8 msgs).
    assert_eq!(projection.pinned_head_message_count, 2);
    assert_eq!(projection.messages[0], ledger[0]);
    assert_eq!(projection.messages[1], ledger[1]);
    assert_eq!(projection.tail_unit_count, 4);
    assert_eq!(projection.compacted_unit_count, 31);
    assert_eq!(projection.messages.len(), 2 + 1 + 4 * 2);

    // Verify tail messages match the exact last 4 steps verbatim.
    let expected_tail = &ledger[ledger.len() - 8..];
    assert_eq!(&projection.messages[3..], expected_tail);

    // 4. Epoch summary preserves tools, files, artifacts, resolved errors, and semantic anchors.
    let summary = projection
        .epoch_summary
        .as_ref()
        .expect("epoch summary present");
    assert!(summary.tools_called.contains_key("read"));
    assert!(summary.tools_called.contains_key("edit"));
    assert!(summary.tools_called.contains_key("bash"));
    assert!(
        summary
            .files_modified
            .contains(&"crates/core/src/module_03.rs".to_string())
    );
    assert!(
        summary
            .files_read
            .contains(&"crates/core/src/inspect_01.rs".to_string())
    );
    assert!(
        summary
            .artifacts
            .iter()
            .any(|a| a.artifact_id == "art_trace_0015")
    );
    assert!(
        summary
            .errors_resolved
            .iter()
            .any(|e| e.contains("cargo test -p openharness-core"))
    );
    assert!(summary.rendered_text.contains("art_trace_0015"));
    assert!(
        summary
            .rendered_text
            .contains("crates/core/src/compaction.rs")
    );
    assert!(
        summary
            .rendered_text
            .contains("cargo test -p openharness-core")
    );
    assert!(summary.rendered_text.contains("MUST NOT touch Cargo.lock"));

    // 5. Strict pair invariants pass with zero orphans or dangling calls.
    let report = validate_projection_invariants(&projection.messages).expect("invariants valid");
    assert_eq!(report.tool_exchange_count, 4);
    assert_eq!(report.paired_tool_calls, 4);
    assert_eq!(report.orphan_tool_results, 0);
    assert_eq!(report.dangling_tool_calls, 0);
}

#[test]
fn semantic_anchors_preserve_artifacts_closeout_progress_constraints_and_unresolved_errors() {
    let root = temp_dir("anchors");
    let store = FileSessionStore::new(root.join("sessions"));

    // Produce a real folded artifact via fold_tool_output.
    let big_output = (1..=300)
        .map(|i| format!("compiler-diag-{i:04}: warning unused variable in crates/core/src/lib.rs"))
        .collect::<Vec<_>>()
        .join("\n");
    let fold_cfg = ToolOutputFoldConfig {
        max_bytes: 2048,
        max_lines: 100,
        head_lines: 8,
        tail_lines: 4,
        max_line_chars: 160,
    };
    let folded = fold_tool_output(
        &store,
        "sess_anchor",
        "run_anchor",
        "c_fold_1",
        "bash",
        &big_output,
        &fold_cfg,
    )
    .expect("fold succeeds");
    assert!(folded.folded);
    let artifact = folded.artifact.expect("artifact created");

    let mut messages = vec![ChatMessage::new(
        Role::User,
        "Deliver ANALYSIS_REPORT.md and pass clippy.\nConstraint: zero new external crates.\n必须保留所有既有公开 API。",
    )];

    // Step 1: Folded artifact tool call (will be compacted into middle epoch).
    messages.push(assistant_with_calls(
        "Running verbose build diagnostic.",
        vec![("c_fold_1", "bash", json!({"command": "cargo check --all"}))],
    ));
    let mut folded_tool_msg = tool_result_msg("c_fold_1", "bash", folded.projected_content);
    folded_tool_msg
        .metadata
        .insert("artifact_id".to_string(), json!(artifact.artifact_id));
    folded_tool_msg
        .metadata
        .insert("original_bytes".to_string(), json!(folded.original_bytes));
    folded_tool_msg
        .metadata
        .insert("original_lines".to_string(), json!(folded.original_lines));
    messages.push(folded_tool_msg);

    // Step 2: Unresolved error (never retried successfully).
    messages.push(assistant_with_calls(
        "Editing locked config.",
        vec![("c_err_1", "write", json!({"file_path": "docs/locked.md"}))],
    ));
    let mut err_msg = tool_result_msg(
        "c_err_1",
        "write",
        "ERROR: Permission denied for tool `write` (docs/locked.md)",
    );
    err_msg
        .metadata
        .insert("permission_denied".to_string(), json!(true));
    messages.push(err_msg);

    // Steps 3..=16: filler steps to push steps 1-2 deep into the compacted middle epoch.
    for i in 3..=16_usize {
        let cid = format!("c_fill_{i:02}");
        messages.push(assistant_with_calls(
            &format!("Inspecting file {i}"),
            vec![(&cid, "read", json!({"file_path": format!("src/f_{i}.rs")}))],
        ));
        messages.push(tool_result_msg(
            &cid,
            "read",
            "line of rust code with symbols `Vec<String>` and UTF-8 中文注释\n".repeat(14),
        ));
    }

    let ctx = CompactionContext {
        user_constraints: vec!["Only edit files under crates/core/".to_string()],
        closeout_spec: Some(CloseoutSpec {
            required_files: vec!["ANALYSIS_REPORT.md".to_string(), "SUMMARY.md".to_string()],
            required_commands: vec![
                "cargo clippy --workspace --all-targets -- -D warnings".to_string(),
                "cargo test --workspace".to_string(),
            ],
        }),
        closeout_check: Some(CloseoutCheckResult {
            status: CloseoutStatus::Incomplete,
            missing_files: vec!["ANALYSIS_REPORT.md".to_string()],
            missing_commands: vec!["cargo test --workspace".to_string()],
        }),
        folded_artifacts: vec![artifact.clone()],
        guard_warnings: vec![GuardWarning {
            code: "inspection_loop_detected".to_string(),
            severity: "warning".to_string(),
            message: "Read-heavy inspection loop detected".to_string(),
            steering_prompt: None,
            metrics: BTreeMap::new(),
        }],
        ..CompactionContext::default()
    };

    let compactor = MicroCompactor::new(ContextBudgetConfig::new(1_600, 200, 2));
    let projection = compactor.compact(&messages, &ctx);

    assert!(projection.compacted);
    assert!(projection.projected_tokens <= compactor.config().effective_input_budget());

    let summary_text = &projection
        .epoch_summary
        .as_ref()
        .expect("epoch summary")
        .rendered_text;

    // 100% of required anchors must appear in both structured anchors and rendered summary.
    assert!(projection.anchors.iter().any(|a| {
        a.kind == SemanticAnchorKind::FoldedArtifact
            && a.metadata.get("artifact_id").and_then(Value::as_str)
                == Some(artifact.artifact_id.as_str())
    }));
    assert!(summary_text.contains(&artifact.artifact_id));

    assert!(projection.anchors.iter().any(|a| {
        a.kind == SemanticAnchorKind::RequiredFile
            && a.key == "required_file:ANALYSIS_REPORT.md"
            && a.status.as_deref() == Some("pending")
    }));
    assert!(projection.anchors.iter().any(|a| {
        a.kind == SemanticAnchorKind::RequiredFile
            && a.key == "required_file:SUMMARY.md"
            && a.status.as_deref() == Some("completed")
    }));
    assert!(summary_text.contains("ANALYSIS_REPORT.md"));
    assert!(summary_text.contains("SUMMARY.md"));

    assert!(projection.anchors.iter().any(|a| {
        a.kind == SemanticAnchorKind::RequiredCommand
            && a.key == "required_command:cargo clippy --workspace --all-targets -- -D warnings"
            && a.status.as_deref() == Some("passed")
    }));
    assert!(projection.anchors.iter().any(|a| {
        a.kind == SemanticAnchorKind::RequiredCommand
            && a.key == "required_command:cargo test --workspace"
            && a.status.as_deref() == Some("pending")
    }));
    assert!(summary_text.contains("cargo test --workspace"));

    assert!(projection.anchors.iter().any(|a| {
        a.kind == SemanticAnchorKind::UnresolvedError && a.key == "error:write:docs/locked.md"
    }));
    assert!(summary_text.contains("docs/locked.md"));

    assert!(projection.anchors.iter().any(|a| {
        a.kind == SemanticAnchorKind::UserConstraint
            && a.summary.contains("Only edit files under crates/core/")
    }));
    assert!(projection.anchors.iter().any(|a| {
        a.kind == SemanticAnchorKind::UserConstraint
            && a.summary.contains("必须保留所有既有公开 API")
    }));

    validate_projection_invariants(&projection.messages).expect("invariants hold");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn parallel_tool_calls_maintain_strict_atomic_pair_invariants_across_extreme_budget_sweep() {
    let mut messages = vec![
        ChatMessage::new(Role::System, "Parallel tool execution system prompt."),
        ChatMessage::new(
            Role::User,
            "Inspect all modules in parallel and produce report.",
        ),
    ];

    // Create 12 steps, each issuing 2, 3, or 4 parallel tool_calls in a single Assistant turn.
    let mut expected_group_sizes: BTreeMap<String, usize> = BTreeMap::new();
    for step in 1..=12_usize {
        let fanout = (step % 3) + 2; // 2, 3, or 4 parallel tool calls per step
        let mut calls = Vec::new();
        let mut call_ids = Vec::new();
        for k in 1..=fanout {
            let cid = format!("p_s{step:02}_c{k}");
            call_ids.push(cid.clone());
            calls.push((
                cid,
                "read",
                json!({"file_path": format!("crates/core/src/p_{step}_{k}.rs")}),
            ));
        }
        for cid in &call_ids {
            expected_group_sizes.insert(cid.clone(), fanout);
        }
        let call_refs: Vec<(&str, &str, Value)> = calls
            .iter()
            .map(|(cid, name, input)| (cid.as_str(), *name, input.clone()))
            .collect();
        messages.push(assistant_with_calls(
            &format!("Parallel batch {step} with {fanout} calls."),
            call_refs,
        ));
        for (k, cid) in call_ids.iter().enumerate() {
            messages.push(tool_result_msg(
                cid,
                "read",
                format!(
                    "Result {step}.{k}: {}",
                    "payload data chunk with symbols & utf8 内容 ".repeat(16)
                ),
            ));
        }
    }

    // Sweep across extreme tiny, medium, and large token budgets.
    let budgets = [
        0_u64, 16, 32, 64, 128, 192, 256, 384, 512, 768, 1_024, 1_536, 2_048, 3_072, 4_096, 8_192,
    ];
    let ctx = CompactionContext {
        closeout_spec: Some(CloseoutSpec {
            required_files: vec!["REPORT.md".to_string()],
            required_commands: Vec::new(),
        }),
        ..CompactionContext::default()
    };

    for &max_tokens in &budgets {
        for &recent_turns in &[0_usize, 1, 2, 4, 8] {
            let cfg = ContextBudgetConfig::new(max_tokens, 0, recent_turns);
            let projection = MicroCompactor::new(cfg).compact(&messages, &ctx);

            // 1. Pinned Head (System + Initial User Goal) is NEVER dropped.
            assert!(
                projection.messages.len() >= 2,
                "budget={max_tokens}, recent={recent_turns} dropped pinned head"
            );
            assert_eq!(projection.messages[0], messages[0]);
            assert_eq!(projection.messages[1], messages[1]);

            // 2. Mathematical invariant check: ZERO orphaned tool results, ZERO dangling tool calls.
            let report = validate_projection_invariants(&projection.messages).unwrap_or_else(|e| {
                panic!("invariant failed at budget={max_tokens}, recent={recent_turns}: {e}")
            });
            assert_eq!(report.orphan_tool_results, 0);
            assert_eq!(report.dangling_tool_calls, 0);

            // 3. Atomic group integrity: every surviving Assistant(tool_calls) MUST retain its
            // FULL parallel fanout (never sliced to a partial subset of parallel calls).
            for msg in &projection.messages {
                if msg.role == Role::Assistant
                    && let Some(arr) = msg.metadata.get("tool_calls").and_then(Value::as_array)
                {
                    let first_id = arr[0]["call_id"].as_str().expect("call_id");
                    let expected_len = expected_group_sizes[first_id];
                    assert_eq!(
                        arr.len(),
                        expected_len,
                        "parallel tool group split at budget={max_tokens}, recent={recent_turns}"
                    );
                }
            }

            // 4. Token budget check whenever headroom exceeds pinned head.
            let head_tokens =
                estimate_message_tokens(&messages[0]) + estimate_message_tokens(&messages[1]);
            if max_tokens >= head_tokens {
                assert!(
                    projection.projected_tokens <= max_tokens,
                    "budget={max_tokens}, recent={recent_turns}: projected {} > max {}",
                    projection.projected_tokens,
                    max_tokens
                );
            }
        }
    }
}

#[test]
fn invariant_validator_catches_all_malformed_tool_sequences_and_partition_repairs_them() {
    // 1. Reversed order (Tool before Assistant)
    let mut reversed_tool = tool_result_msg("c_rev", "read", "data");
    reversed_tool.tool_call_id = Some("c_rev".to_string());
    let reversed_asst = assistant_with_calls("", vec![("c_rev", "read", json!({}))]);
    let reversed = vec![
        ChatMessage::new(Role::User, "start"),
        reversed_tool,
        reversed_asst,
    ];
    let err = validate_projection_invariants(&reversed).expect_err("reversed order must fail");
    assert!(
        err.violations
            .iter()
            .any(|v| v.kind == ProjectionViolationKind::OrphanedToolResult)
    );
    assert!(
        err.violations
            .iter()
            .any(|v| v.kind == ProjectionViolationKind::DanglingToolCall)
    );

    // 2. Partial parallel response (2 calls declared, only 1 answered) + duplicate call_id
    let corrupt = vec![
        ChatMessage::new(Role::User, "goal"),
        assistant_with_calls(
            "Calling two tools",
            vec![
                ("c_ok", "read", json!({"file_path": "a.rs"})),
                ("c_missing", "read", json!({"file_path": "b.rs"})),
            ],
        ),
        tool_result_msg("c_ok", "read", "content a"),
        tool_result_msg("c_ok", "read", "duplicate result for c_ok"),
        tool_result_msg("c_ghost", "ls", "orphan result"),
    ];
    let err2 = validate_projection_invariants(&corrupt).expect_err("corrupt stream must fail");
    assert!(
        err2.violations
            .iter()
            .any(|v| v.kind == ProjectionViolationKind::OrphanedToolResult)
    );

    // partition_atomic_units repairs corrupt streams deterministically into valid atomic units
    let (units, repaired) = partition_atomic_units(&corrupt);
    assert!(repaired >= 3);
    let flattened: Vec<ChatMessage> = units.into_iter().flat_map(|u| u.messages).collect();
    let report = validate_projection_invariants(&flattened).expect("repaired sequence valid");
    assert_eq!(report.tool_exchange_count, 1);
    assert_eq!(report.paired_tool_calls, 1);
}

#[test]
fn reused_ids_keep_parallel_results_local_and_the_latest_exchange_under_pressure() {
    let messages = vec![
        ChatMessage::new(Role::User, "first"),
        assistant_with_calls(
            "",
            vec![
                ("read_1", "read", json!({"file_path":"old.rs"})),
                ("call_oh_replay_1", "read", json!({"file_path":"other.rs"})),
            ],
        ),
        tool_result_msg("call_oh_replay_1", "read", "other"),
        tool_result_msg("read_1", "read", "old output ".repeat(3000)),
        ChatMessage::new(Role::Assistant, "first complete"),
        ChatMessage::new(Role::User, "second"),
        assistant_with_calls(
            "",
            vec![("read_1", "read", json!({"file_path":"current.rs"}))],
        ),
        tool_result_msg("read_1", "read", "current result"),
        ChatMessage::new(Role::User, "budget warning"),
    ];
    let (units, repairs) = partition_atomic_units(&messages);
    assert_eq!(repairs, 0);
    let projection: Vec<_> = units.into_iter().flat_map(|u| u.messages).collect();
    assert_eq!(
        validate_projection_invariants(&projection)
            .expect("unique pairs")
            .paired_tool_calls,
        3
    );
    assert_eq!(
        projection[2].tool_call_id.as_deref(),
        Some("call_oh_replay_1")
    );
    assert_eq!(
        projection[1].metadata["tool_calls"][0]["call_id"],
        projection[3].tool_call_id.as_deref().expect("old alias")
    );
    assert_eq!(messages[3].tool_call_id.as_deref(), Some("read_1"));
    let compacted = MicroCompactor::new(ContextBudgetConfig::new(2000, 0, 3))
        .compact(&messages, &CompactionContext::default());
    assert!(compacted.compacted);
    assert_eq!(compacted.repaired_orphan_count, 0);
    assert!(compacted.messages.ends_with(&messages[5..]));
    assert_eq!(compacted.invariants.paired_tool_calls, 1);
}

#[test]
fn interrupted_call_cannot_claim_a_result_from_another_exchange() {
    let messages = vec![
        assistant_with_calls("", vec![("old", "read", json!({}))]),
        ChatMessage::new(Role::User, "new task"),
        tool_result_msg("old", "read", "late orphan"),
        assistant_with_calls("", vec![("current", "read", json!({}))]),
        tool_result_msg("current", "read", "current result"),
    ];
    let (units, repairs) = partition_atomic_units(&messages);
    assert_eq!(repairs, 2);
    assert_eq!(units.len(), 2);
    assert_eq!(units[1].messages, &messages[3..]);
}

#[test]
fn runtime_32_step_turn_triggers_compaction_keeps_store_lossless_and_preserves_anchors() {
    let root = temp_dir("runtime-32steps");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");

    // Seed files including one large file that will trigger fold_tool_output.
    let large_content = (1..=260)
        .map(|i| {
            format!(
                "metric-row-{i:04}: subsystem=compaction latency_us={}",
                i * 7
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(workspace.join("large_metrics.log"), &large_content).expect("write large log");
    for i in 1..=28_usize {
        let body = format!(
            "// module {i}\npub fn step_{i}() -> &'static str {{ \"payload_{i}_中文测试_{}\" }}\n",
            "x".repeat(180)
        );
        fs::write(workspace.join(format!("mod_{i:02}.rs")), body).expect("write module");
    }

    let store = FileSessionStore::new(root.join("sessions"));
    let mut session = Session::new("sess_rt_32", &workspace);
    let toolkit = Toolkit::with_builtins();

    let mut cfg = TurnConfig::new(
        &workspace,
        &session.id,
        "turn_rt_32",
        "Inspect large_metrics.log and all modules, then write FINAL_REPORT.md.\nMUST keep all tests green.",
    );
    cfg.apply_preset("sandbox").expect("sandbox");
    cfg.tool_surface = Some(openharness_core::ToolSurface::Full);
    cfg.system_prompt = Some("You are an autonomous Rust kernel engineer.".to_string());
    cfg.guard.explicit_max_steps = Some(34);
    cfg.guard.inspection_loop_threshold = 40; // avoid inspection loop steering noise in this test
    cfg.guard.remaining_step_warn_threshold = 0;
    cfg.guard.closeout = CloseoutSpec {
        required_files: vec!["FINAL_REPORT.md".to_string()],
        required_commands: Vec::new(),
    };
    cfg.fold = ToolOutputFoldConfig {
        max_bytes: 2048,
        max_lines: 100,
        head_lines: 10,
        tail_lines: 5,
        max_line_chars: 160,
    };
    cfg.compaction = Some(ContextBudgetConfig::new(3_500, 300, 3));

    // Script 32 steps: step 1 reads large_metrics.log (folded -> artifact_id),
    // steps 2..=29 read mod_01..mod_28, step 30 writes FINAL_REPORT.md, step 31 finishes.
    let mut scripted_steps = Vec::new();
    scripted_steps.push(step_with_calls(
        "Reading large metrics log.",
        vec![ToolCall {
            call_id: "rt_c_01".to_string(),
            name: "read".to_string(),
            input: json!({"file_path": "large_metrics.log"}),
        }],
    ));
    for i in 1..=28_usize {
        scripted_steps.push(step_with_calls(
            &format!("Inspecting mod_{i:02}.rs"),
            vec![ToolCall {
                call_id: format!("rt_c_{:02}", i + 1),
                name: "read".to_string(),
                input: json!({"file_path": format!("mod_{i:02}.rs")}),
            }],
        ));
    }
    scripted_steps.push(step_with_calls(
        "Writing closeout deliverable FINAL_REPORT.md.",
        vec![ToolCall {
            call_id: "rt_c_write_report".to_string(),
            name: "write".to_string(),
            input: json!({
                "file_path": "FINAL_REPORT.md",
                "content": "# Final Report\nAll 28 modules and folded metrics analyzed.\n"
            }),
        }],
    ));
    scripted_steps.push(final_step(
        "Completed 31-step analysis and wrote FINAL_REPORT.md.",
    ));

    let mut driver = ScriptedModelDriver::new(scripted_steps);
    let mut events: Vec<SidecarEvent> = Vec::new();
    let cancel = Arc::new(AtomicBool::new(false));

    let outcome = run_agent_turn(
        &cfg,
        &store,
        &mut session,
        PermissionManager::from_ruleset(PermissionRuleset::Full),
        &toolkit,
        &mut driver,
        &mut AllowAllApprovalGate,
        &cancel,
        &mut |evt| events.push(evt),
    )
    .expect("31-step turn succeeds");

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.closeout_status, CloseoutStatus::Complete);
    assert_eq!(outcome.steps, 31);
    assert_eq!(outcome.folded_artifacts.len(), 1);
    let folded_artifact_id = outcome.folded_artifacts[0].artifact_id.clone();
    assert!(
        outcome.compactions > 0,
        "expected micro-compaction to trigger during 31-step turn"
    );
    assert!(events.iter().any(|e| e.method == "context/compacted"));

    // Every single model call observed by the driver MUST satisfy strict tool-pair invariants.
    let mut saw_compacted_step_with_anchors = false;
    for (step_idx, seen) in driver.seen_messages.iter().enumerate() {
        validate_projection_invariants(seen).unwrap_or_else(|err| {
            panic!(
                "step {} violated projection invariants: {err}",
                step_idx + 1
            )
        });
        if seen.iter().any(|m| {
            m.metadata.get("compaction_epoch").and_then(Value::as_bool) == Some(true)
                && m.content.contains(&folded_artifact_id)
                && m.content.contains("FINAL_REPORT.md")
        }) {
            saw_compacted_step_with_anchors = true;
        }
    }
    assert!(
        saw_compacted_step_with_anchors,
        "expected compacted projection on later steps to retain artifact_id `{folded_artifact_id}` and `FINAL_REPORT.md` anchor"
    );

    // Durable session ledger in memory & persisted in FileSessionStore remains 100% lossless!
    // 1 initial user + 30*(assistant + tool) + 1 final assistant = 62 messages.
    assert_eq!(session.messages.len(), 62);
    let persisted = store
        .load_session(&session.id)
        .expect("load durable session");
    assert_eq!(persisted.messages.len(), 62);

    // Verify full prompt token count (including all active tool schemas) stayed within effective budget.
    let last_seen = driver.seen_messages.last().expect("last seen messages");
    let active_tools = toolkit.get_all_tools("local");
    let final_prompt_tokens =
        estimate_prompt_tokens(cfg.system_prompt.as_deref(), last_seen, &active_tools);
    let effective_budget = cfg
        .compaction
        .as_ref()
        .expect("compaction cfg")
        .effective_input_budget();
    assert!(
        final_prompt_tokens <= effective_budget,
        "final step tokens (with tool schemas) {final_prompt_tokens} exceeded effective budget {effective_budget}"
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn utf8_multilingual_compaction_and_context_pack_adapter_never_panic_on_char_boundaries() {
    let cjk_body = "这是中文长文本测试，包含全角标点（）、Rust代码 `Result<Vec<String>, Error>` 以及 emoji 🚀。\n"
        .repeat(30);
    assert!(estimate_tokens(&cjk_body) > 400);

    let mut messages = vec![ChatMessage::new(
        Role::User,
        "请分析以下中文日志。\n严禁破坏 UTF-8 字符边界。",
    )];
    for i in 1..=10_usize {
        let cid = format!("zh_{i:02}");
        messages.push(assistant_with_calls(
            &format!("第 {i} 步读取日志"),
            vec![(&cid, "read", json!({"file_path": format!("日志_{i}.txt")}))],
        ));
        messages.push(tool_result_msg(&cid, "read", cjk_body.clone()));
    }

    let pack = ContextPackBuilder::new(None).build(ContextPackInput {
        messages: messages.clone(),
        ..ContextPackInput::default()
    });

    // Sweep tight budgets including tiny thresholds that trigger hard char-boundary fitting.
    let mut distinct_budgets = BTreeSet::new();
    for budget in [40_u64, 80, 120, 200, 400, 900, 1_800] {
        distinct_budgets.insert(budget);
        let compactor = MicroCompactor::new(ContextBudgetConfig::new(budget, 0, 2));
        let proj = compactor.compact_pack(&pack, &CompactionContext::default());
        validate_projection_invariants(&proj.messages).expect("valid utf8 projection");
        assert!(proj.pinned_head_message_count >= 1);
    }
    assert_eq!(distinct_budgets.len(), 7);
}

#[test]
fn coding_budget_overrides_rederive_dependent_watermarks() {
    let mut turn = TurnConfig::new(".", "session", "turn", "task");
    turn.apply_preset("sandbox").expect("preset");
    turn.set_context_budget(None, None, None);
    let budget = turn.compaction.as_ref().expect("preset budget");
    assert_eq!(budget.high_watermark_tokens, Some(128_000));
    assert_eq!(budget.low_watermark_tokens, Some(80_000));

    turn.set_context_budget(None, Some(64_000), None);
    let budget = turn.compaction.as_ref().expect("high override");
    assert_eq!(budget.effective_high_watermark(), 64_000);
    assert_eq!(budget.effective_low_watermark(), 40_000);
    assert_eq!(budget.low_watermark_tokens, None);

    turn.set_context_budget(None, None, Some(35_000));
    let budget = turn.compaction.as_ref().expect("low override");
    assert_eq!(budget.effective_high_watermark(), 64_000);
    assert_eq!(budget.effective_low_watermark(), 35_000);

    turn.apply_preset("sandbox").expect("preset");
    turn.set_context_budget(Some(32_000), None, None);
    let budget = turn.compaction.as_ref().expect("limit override");
    assert_eq!(budget.high_watermark_tokens, None);
    assert_eq!(budget.low_watermark_tokens, None);
    assert_eq!(budget.effective_high_watermark(), 32_000);
    assert_eq!(budget.effective_low_watermark(), 20_000);
}

#[test]
fn r6_hysteresis_freezes_the_summary_and_appends_until_the_next_crossing() {
    let budget = ContextBudgetConfig::from_input_limit(2400).with_watermarks(2400, 1200);
    assert_eq!(
        ContextBudgetConfig::from_input_limit(128000).effective_low_watermark(),
        80000
    );
    assert_eq!(
        ContextBudgetConfig::from_input_limit(3500).effective_low_watermark(),
        3500
    );
    let compactor = MicroCompactor::new(budget);
    let mut state = openharness_core::CompactionHysteresisState::default();
    let mut ledger = vec![ChatMessage::new(Role::User, "task")];
    let mut previous = ledger.clone();
    let mut crossings = Vec::new();
    for step in 1..=15 {
        let mut msg = ChatMessage::new(Role::Assistant, format!("{step} {}", "a".repeat(900)));
        msg.metadata
            .insert("reasoning_content".into(), json!("b".repeat(160)));
        assert!(estimate_message_tokens(&msg) > 265);
        let active = estimate_prompt_tokens(None, &previous, &[]) + estimate_message_tokens(&msg);
        ledger.push(msg);
        let projection = compactor.compact_with_hysteresis(
            &ledger,
            &CompactionContext::default(),
            None,
            &mut state,
        );
        assert_eq!(
            projection.compacted,
            active > 2400,
            "step {step} with {active} tokens"
        );
        if projection.compacted {
            crossings.push(step);
            assert!(projection.projected_tokens <= 1200);
            assert_eq!(
                projection.messages[1],
                state.frozen_summary.as_ref().expect("frozen").1
            );
        } else {
            assert_eq!(
                serde_json::to_vec(&projection.messages[..previous.len()]).expect("prefix"),
                serde_json::to_vec(&previous).expect("previous")
            );
            assert_eq!(projection.projected_tokens, active);
        }
        previous = projection.messages;
    }
    assert_eq!(crossings.len(), 2, "crossings {crossings:?}");
    assert!(crossings[1] - crossings[0] >= 5);
    let reset = compactor.compact_with_hysteresis(
        &ledger[..1],
        &CompactionContext::default(),
        None,
        &mut state,
    );
    assert_eq!(reset.messages, ledger[..1]);
    assert!(state.frozen_summary.is_none());
}

fn parallel_reads(ids: [&str; 3]) -> ProviderStepResponse {
    step_with_calls(
        "",
        ids.into_iter()
            .zip(["first", "second", "third"])
            .map(|(id, file)| ToolCall {
                name: "read".into(),
                call_id: id.into(),
                input: json!({"file_path":file}),
            })
            .collect(),
    )
}

#[test]
fn r9_parallel_order_ids_independent_folding_and_atomic_compaction() {
    for (ids, expected) in [
        (
            ["call_z", "call_a", "call_m"],
            ["call_z", "call_a", "call_m"],
        ),
        (
            ["call_z", "", "call_z"],
            ["call_z", "call_s1_1", "call_z__dup_2"],
        ),
    ] {
        let root = temp_dir("parallel");
        let store = FileSessionStore::new(root.join("sessions"));
        for file in ["first", "second", "third"] {
            fs::write(
                root.join(file),
                format!("{file}\n").repeat(if file == "second" { 1 } else { 350 }),
            )
            .expect("fixture");
        }
        let mut session = Session::new("batch", &root);
        let cfg = TurnConfig::new(&root, "batch", "turn", "read three files");
        let mut driver = ScriptedModelDriver::new(vec![parallel_reads(ids), final_step("ok")]);
        let result = run_agent_turn(
            &cfg,
            &store,
            &mut session,
            PermissionManager::from_ruleset(PermissionRuleset::Full),
            &Toolkit::with_builtins(),
            &mut driver,
            &mut AllowAllApprovalGate,
            &Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .expect("batch");
        assert_eq!((result.steps, result.tool_calls), (2, 3));
        assert_eq!(result.folded_artifacts.len(), 2);
        assert_ne!(
            result.folded_artifacts[0].artifact_id,
            result.folded_artifacts[1].artifact_id
        );
        assert_eq!(result.folded_artifacts[0].tool_call_id, expected[0]);
        assert_eq!(result.folded_artifacts[1].tool_call_id, expected[2]);
        for messages in [
            &session.messages,
            &driver.seen_messages[1],
            &store.load_session("batch").expect("load").messages,
        ] {
            let order = messages
                .iter()
                .filter_map(|m| m.tool_call_id.as_deref())
                .collect::<Vec<_>>();
            assert_eq!(order, expected);
            let calls = messages[1].metadata["tool_calls"]
                .as_array()
                .expect("calls");
            assert_eq!(
                calls
                    .iter()
                    .map(|c| c["call_id"].as_str().expect("id"))
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                validate_projection_invariants(messages)
                    .expect("valid")
                    .paired_tool_calls,
                3
            );
        }
        let compactor = MicroCompactor::new(
            ContextBudgetConfig::from_input_limit(1200).with_watermarks(1200, 600),
        );
        let mut state = Default::default();
        let mut ledger = session.messages.clone();
        ledger.push(ChatMessage::new(Role::Assistant, "heavy".repeat(2000)));
        let projected = compactor.compact_with_hysteresis(
            &ledger,
            &CompactionContext::default(),
            None,
            &mut state,
        );
        assert!(projected.compacted);
        let report = validate_projection_invariants(&projected.messages).expect("atomic");
        assert!(matches!(report.paired_tool_calls, 0 | 3));
        fs::remove_dir_all(root).expect("clean up");
    }
}

#[test]
fn r9_cancel_mid_batch_then_resume_with_valid_pairs() {
    let root = temp_dir("interrupt");
    let store = FileSessionStore::new(root.join("sessions"));
    fs::write(root.join("first"), "data\n".repeat(300)).expect("fixture");
    let mut session = Session::new("cancel", &root);
    let mut cfg = TurnConfig::new(&root, "cancel", "first_turn", "inspect");
    let mut driver =
        ScriptedModelDriver::new(vec![parallel_reads(["z", "a", "m"]), final_step("resumed")]);
    let cancel = Arc::new(AtomicBool::new(false));
    let result = run_agent_turn(
        &cfg,
        &store,
        &mut session,
        PermissionManager::from_ruleset(PermissionRuleset::Full),
        &Toolkit::with_builtins(),
        &mut driver,
        &mut AllowAllApprovalGate,
        &cancel,
        &mut |event| {
            if event.method == "tool/output_folded" {
                cancel.store(true, Ordering::SeqCst);
            }
        },
    )
    .expect("interrupt");
    assert_eq!(result.status, TurnStatus::Cancelled);
    assert_eq!(result.tool_calls, 1);
    assert_eq!(
        session
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .count(),
        1
    );
    cfg.turn_id = "resume".into();
    cfg.prompt = "continue".into();
    cancel.store(false, Ordering::SeqCst);
    let mut session = store.load_session("cancel").expect("load");
    let outcome = run_agent_turn(
        &cfg,
        &store,
        &mut session,
        cfg.permissions(),
        &Toolkit::with_builtins(),
        &mut driver,
        &mut AllowAllApprovalGate,
        &cancel,
        &mut |_| {},
    )
    .expect("resume");
    assert_eq!(outcome.status, TurnStatus::Completed);
    validate_projection_invariants(&driver.seen_messages[1])
        .expect("valid pairs after cancellation");
    fs::remove_dir_all(root).expect("clean up");
}
