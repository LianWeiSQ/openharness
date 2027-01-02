//! Deterministic integration tests for OpenHarness lean kernel capabilities:
//! - ContextPack large tool output folding + artifact read + tool_call/tool_result pair integrity
//! - ExecutionGuard adaptive step budgets (Issue #1)
//! - Remaining-step runtime warnings & final text-only step (Issue #2)
//! - Required closeout artifact verification & approval gate (Issue #3)
//! - Read-heavy inspection loop & repeat identical tool-call loop detection (Issue #4)

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use openharness_core::{
    AllowAllApprovalGate, ApprovalOutcome, CloseoutSpec, CloseoutStatus, DenyAllApprovalGate,
    ExecutionGuard, ExecutionGuardConfig, FnApprovalGate, ScriptedModelDriver, TaskComplexity,
    ToolActionKind, ToolCallGuardDecision, ToolOutputFoldConfig, TurnConfig, TurnStatus,
    classify_tool_action, enforce_tool_pair_integrity, fold_tool_output, resolve_step_budget,
    run_agent_turn,
};
use openharness_protocol::{
    ChatMessage, PermissionAction, PermissionManager, PermissionRuleset, Role, SidecarEvent,
    ToolCall, Usage, permission_rule,
};
use openharness_provider::ProviderStepResponse;
use openharness_session::{FileSessionStore, Session};
use openharness_tools::Toolkit;
use serde_json::json;

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("openharness-{label}-{seq}-{now}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn step_with_calls(text: &str, calls: Vec<ToolCall>) -> ProviderStepResponse {
    ProviderStepResponse {
        text: text.to_string(),
        tool_calls: calls,
        finish_reason: "tool_calls".to_string(),
        usage: Usage {
            input_tokens: 100,
            output_tokens: 40,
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
            input_tokens: 80,
            output_tokens: 30,
            cost: 0.0005,
        },
        events: Vec::new(),
    }
}

#[test]
fn issue_1_adaptive_step_budgets_and_explicit_override() {
    assert_eq!(
        resolve_step_budget(TaskComplexity::Quick, None).max_steps,
        4
    );
    assert_eq!(
        resolve_step_budget(TaskComplexity::Inspection, None).max_steps,
        8
    );
    assert_eq!(
        resolve_step_budget(TaskComplexity::Engineering, None).max_steps,
        24
    );
    assert_eq!(
        resolve_step_budget(TaskComplexity::MultiFile, None).max_steps,
        36
    );
    assert_eq!(
        resolve_step_budget(TaskComplexity::Benchmark, None).max_steps,
        80
    );

    let overridden = resolve_step_budget(TaskComplexity::Quick, Some(15));
    assert_eq!(overridden.max_steps, 15);
    assert!(overridden.explicit_override);
    assert_eq!(overridden.complexity, TaskComplexity::Quick);
}

#[test]
fn issue_2_remaining_step_warning_and_final_text_only_step() {
    let root = temp_dir("issue2-budget");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::write(workspace.join("a.txt"), "hello").expect("write a");
    fs::write(workspace.join("b.txt"), "world").expect("write b");

    let store = FileSessionStore::new(root.join("sessions"));
    let mut session = Session::new("sess_issue2", &workspace);
    let toolkit = Toolkit::with_builtins();

    // max_steps = 4, warn_threshold = 2 -> tool steps are 1, 2, 3; step 4 is text-only!
    let mut config = TurnConfig::new(&workspace, &session.id, "turn_issue2", "Inspect files");
    config.guard.explicit_max_steps = Some(4);
    config.guard.remaining_step_warn_threshold = 2;

    let mut driver = ScriptedModelDriver::new(vec![
        step_with_calls(
            "",
            vec![ToolCall {
                call_id: "c1".to_string(),
                name: "read".to_string(),
                input: json!({"file_path": "a.txt"}),
            }],
        ),
        step_with_calls(
            "",
            vec![ToolCall {
                call_id: "c2".to_string(),
                name: "read".to_string(),
                input: json!({"file_path": "b.txt"}),
            }],
        ),
        step_with_calls(
            "",
            vec![ToolCall {
                call_id: "c3".to_string(),
                name: "ls".to_string(),
                input: json!({}),
            }],
        ),
        final_step("Final converged summary."),
    ]);

    let mut events: Vec<SidecarEvent> = Vec::new();
    let cancel = Arc::new(AtomicBool::new(false));
    let outcome = run_agent_turn(
        &config,
        &store,
        &mut session,
        PermissionManager::from_ruleset(PermissionRuleset::Full),
        &toolkit,
        &mut driver,
        &mut AllowAllApprovalGate,
        &cancel,
        &mut |evt| events.push(evt),
    )
    .expect("turn runs");

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.answer, "Final converged summary.");
    // Warnings fired when remaining_tool_steps <= 2 (at steps 1, 2, 3)
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.code == "remaining_tool_steps_low")
    );
    // Keep the same provider prefix for client-side text-only finalization.
    assert_eq!(driver.seen_tool_names.len(), 4);
    assert!(!driver.seen_tool_names[0].is_empty());
    assert_eq!(driver.seen_tool_names[3], driver.seen_tool_names[0]);
    // Steering prompt injected before step 4
    let step4_msgs = &driver.seen_messages[3];
    assert!(
        step4_msgs
            .iter()
            .any(|m| m.content.contains("[STEP BUDGET WARNING]"))
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn final_text_only_preserves_tools_and_ignores_model_tool_calls() {
    let root = temp_dir("ignored-closeout");
    let store = FileSessionStore::new(root.join("sessions"));
    let mut session = Session::new("closeout", &root);
    let mut config = TurnConfig::new(&root, &session.id, "turn", "Inspect files");
    config.guard.explicit_max_steps = Some(4);
    let mut steps = (1..=3)
        .map(|i| {
            step_with_calls(
                "",
                vec![ToolCall {
                    call_id: format!("call{i}"),
                    name: "ls".into(),
                    input: json!({"path":"."}),
                }],
            )
        })
        .collect::<Vec<_>>();
    steps.push(step_with_calls(
        "",
        vec![ToolCall {
            call_id: "ignored".into(),
            name: "write".into(),
            input: json!({"file_path":"unexpected.txt", "content":"should not be written"}),
        }],
    ));
    let mut driver = ScriptedModelDriver::new(steps);
    let outcome = run_agent_turn(
        &config,
        &store,
        &mut session,
        config.permissions(),
        &Toolkit::with_builtins(),
        &mut driver,
        &mut AllowAllApprovalGate,
        &Arc::new(AtomicBool::new(false)),
        &mut |_| {},
    )
    .expect("turn");
    assert!(!driver.seen_tool_names[0].is_empty());
    assert_eq!(driver.seen_tool_names[3], driver.seen_tool_names[0]);
    assert!(!root.join("unexpected.txt").exists());
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.code == "ignored_tool_calls")
    );
    assert_eq!(
        outcome.stop_reason,
        openharness_protocol::TurnStopReason::StepBudgetExhausted
    );
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn issue_3_closeout_missing_nudges_and_marks_incomplete_when_exhausted() {
    let root = temp_dir("issue3-closeout");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let store = FileSessionStore::new(root.join("sessions"));
    let toolkit = Toolkit::with_builtins();
    let cancel = Arc::new(AtomicBool::new(false));

    // Case A: Model tries to finish before writing ANALYSIS_REPORT.md, gets nudged, then writes it.
    let mut session_a = Session::new("sess_closeout_ok", &workspace);
    let mut cfg_a = TurnConfig::new(&workspace, &session_a.id, "turn_a", "Write report");
    cfg_a.guard.explicit_max_steps = Some(5);
    cfg_a.guard.closeout = CloseoutSpec {
        required_files: vec!["ANALYSIS_REPORT.md".to_string()],
        required_commands: Vec::new(),
    };
    let mut driver_a = ScriptedModelDriver::new(vec![
        final_step("I would write the report."),
        step_with_calls(
            "",
            vec![ToolCall {
                call_id: "w1".to_string(),
                name: "write".to_string(),
                input: json!({
                    "file_path": "ANALYSIS_REPORT.md",
                    "content": "# Report\nAll checks passed.\n"
                }),
            }],
        ),
        final_step("ANALYSIS_REPORT.md written."),
    ]);
    let outcome_a = run_agent_turn(
        &cfg_a,
        &store,
        &mut session_a,
        PermissionManager::from_ruleset(PermissionRuleset::Full),
        &toolkit,
        &mut driver_a,
        &mut AllowAllApprovalGate,
        &cancel,
        &mut |_| {},
    )
    .expect("turn a runs");

    assert_eq!(outcome_a.status, TurnStatus::Completed);
    assert_eq!(outcome_a.closeout_status, CloseoutStatus::Complete);
    assert!(outcome_a.missing_artifacts.is_empty());
    assert!(workspace.join("ANALYSIS_REPORT.md").is_file());

    // Case B: Model never creates REQUIRED_SUMMARY.md and runs out of budget -> Incomplete!
    let mut session_b = Session::new("sess_closeout_fail", &workspace);
    let mut cfg_b = TurnConfig::new(&workspace, &session_b.id, "turn_b", "Write summary");
    cfg_b.guard.explicit_max_steps = Some(2);
    cfg_b.guard.closeout = CloseoutSpec {
        required_files: vec!["REQUIRED_SUMMARY.md".to_string()],
        required_commands: Vec::new(),
    };
    let mut driver_b = ScriptedModelDriver::new(vec![
        final_step("Tried step 1 without creating file."),
        final_step("Still did not create file on final step."),
    ]);
    let outcome_b = run_agent_turn(
        &cfg_b,
        &store,
        &mut session_b,
        PermissionManager::from_ruleset(PermissionRuleset::Full),
        &toolkit,
        &mut driver_b,
        &mut AllowAllApprovalGate,
        &cancel,
        &mut |_| {},
    )
    .expect("turn b runs");

    assert_eq!(outcome_b.status, TurnStatus::Incomplete);
    assert_eq!(outcome_b.closeout_status, CloseoutStatus::Incomplete);
    assert_eq!(outcome_b.missing_artifacts, vec!["REQUIRED_SUMMARY.md"]);
    assert!(
        outcome_b
            .warnings
            .iter()
            .any(|w| w.code == "closeout_artifacts_missing")
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn issue_3_approval_gate_suspends_and_resumes_on_approve_or_deny() {
    let root = temp_dir("issue3-approval");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let store = FileSessionStore::new(root.join("sessions"));
    let toolkit = Toolkit::with_builtins();
    let cancel = Arc::new(AtomicBool::new(false));

    let mut permissions = PermissionManager::new();
    permissions.add_rule(permission_rule("read", PermissionAction::Allow, None));
    permissions.add_rule(permission_rule("write", PermissionAction::Ask, None));
    permissions.add_rule(permission_rule("bash", PermissionAction::Deny, None));

    let mut session = Session::new("sess_approval", &workspace);
    let mut cfg = TurnConfig::new(&workspace, &session.id, "turn_apr", "Create hello.txt");
    cfg.guard.explicit_max_steps = Some(4);

    let mut driver = ScriptedModelDriver::new(vec![
        step_with_calls(
            "",
            vec![ToolCall {
                call_id: "c_write".to_string(),
                name: "write".to_string(),
                input: json!({"file_path": "hello.txt", "content": "approved!"}),
            }],
        ),
        final_step("Created hello.txt after approval."),
    ]);

    let mut events = Vec::new();
    let mut gate = FnApprovalGate(|req: openharness_protocol::ApprovalRequestRecord| {
        assert_eq!(req.tool_name, "write");
        assert_eq!(req.pattern, "hello.txt");
        ApprovalOutcome::Approved
    });

    let outcome = run_agent_turn(
        &cfg,
        &store,
        &mut session,
        permissions.clone(),
        &toolkit,
        &mut driver,
        &mut gate,
        &cancel,
        &mut |evt| events.push(evt),
    )
    .expect("approved turn runs");

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(
        fs::read_to_string(workspace.join("hello.txt")).expect("read hello"),
        "approved!"
    );
    assert!(events.iter().any(|e| e.method == "turn/approval_requested"));
    assert!(events.iter().any(|e| e.method == "turn/approval_resolved"));

    // Deny gate blocks write tool cleanly without touching disk
    let mut session_deny = Session::new("sess_deny", &workspace);
    let mut cfg_deny = TurnConfig::new(&workspace, &session_deny.id, "turn_deny", "Write blocked");
    cfg_deny.guard.explicit_max_steps = Some(3);
    let mut driver_deny = ScriptedModelDriver::new(vec![
        step_with_calls(
            "",
            vec![ToolCall {
                call_id: "c_write_2".to_string(),
                name: "write".to_string(),
                input: json!({"file_path": "blocked.txt", "content": "nope"}),
            }],
        ),
        final_step("Blocked cleanly."),
    ]);
    let outcome_deny = run_agent_turn(
        &cfg_deny,
        &store,
        &mut session_deny,
        permissions,
        &toolkit,
        &mut driver_deny,
        &mut DenyAllApprovalGate,
        &cancel,
        &mut |_| {},
    )
    .expect("denied turn runs");
    assert_eq!(outcome_deny.status, TurnStatus::Completed);
    assert_eq!(
        json!(outcome_deny.kernel_protection.tool_error_classes),
        json!({"guard.policy_block":1})
    );
    assert!(!workspace.join("blocked.txt").exists());

    let _ = fs::remove_dir_all(root);
}

#[test]
fn issue_4_detects_repeat_call_loop_and_read_heavy_inspection_loop_with_patch_reset() {
    assert_eq!(
        classify_tool_action("read", &json!({"file_path": "a.rs"})),
        ToolActionKind::Inspection
    );
    assert_eq!(
        classify_tool_action("bash", &json!({"command": "git status"})),
        ToolActionKind::Inspection
    );
    assert_eq!(
        classify_tool_action("bash", &json!({"command": "cargo test"})),
        ToolActionKind::Verification
    );
    assert_eq!(
        classify_tool_action("edit", &json!({"file_path": "a.rs"})),
        ToolActionKind::Mutation
    );

    let cfg = ExecutionGuardConfig {
        repeat_call_threshold: 3,
        inspection_loop_threshold: 3,
        ..ExecutionGuardConfig::default()
    };
    let mut guard = ExecutionGuard::with_ruleset(cfg, PermissionRuleset::Full);

    // 1. Repeat identical call detection (blocked on 3rd consecutive identical call)
    assert_eq!(
        guard.before_tool_call("read", &json!({"file_path": "a.rs"})),
        ToolCallGuardDecision::Allow
    );
    assert_eq!(
        guard.before_tool_call("read", &json!({"file_path": "a.rs"})),
        ToolCallGuardDecision::Allow
    );
    assert!(matches!(
        guard.before_tool_call("read", &json!({"file_path": "a.rs"})),
        ToolCallGuardDecision::BlockedRepeatLoop { streak: 3, .. }
    ));

    // 2. Read-heavy inspection loop detection across distinct files (streak = 3 -> warning)
    assert!(
        guard
            .after_step_tools(1, &[("read".into(), json!({"file_path": "a.rs"}), true)])
            .is_none()
    );
    assert!(
        guard
            .after_step_tools(2, &[("grep".into(), json!({"pattern": "foo"}), true)])
            .is_none()
    );
    let warn = guard
        .after_step_tools(3, &[("bash".into(), json!({"command": "git diff"}), true)])
        .expect("inspection loop warning should fire on step 3");
    assert_eq!(warn.code, "inspection_loop_detected");
    assert_eq!(guard.metrics().inspection_streak, 3);

    // 3. Patch/edit resets inspection streak and sets patch_seen = true
    assert!(
        guard
            .after_step_tools(4, &[("write".into(), json!({"file_path": "a.rs"}), true)])
            .is_none()
    );
    assert_eq!(guard.metrics().inspection_streak, 0);
    assert!(guard.metrics().patch_seen);
}

#[test]
fn context_pack_folds_large_tool_output_to_artifact_and_preserves_tool_pairs() {
    let root = temp_dir("context-fold");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let store = FileSessionStore::new(root.join("sessions"));

    // Create a large 350-line output (> 200 line threshold)
    let raw_large = (1..=350)
        .map(|i| format!("log-line-{i:04}: payload data for context folding verification"))
        .collect::<Vec<_>>()
        .join("\n");
    let fold_cfg = ToolOutputFoldConfig {
        max_bytes: 16 * 1024,
        max_lines: 200,
        head_lines: 10,
        tail_lines: 5,
        max_line_chars: 240,
    };

    let folded = fold_tool_output(
        &store,
        "sess_fold",
        "run_fold",
        "call_big_1",
        "bash",
        &raw_large,
        &fold_cfg,
    )
    .expect("folding succeeds");

    assert!(folded.folded);
    assert_eq!(folded.original_lines, 350);
    assert_eq!(folded.original_bytes, raw_large.len());
    let artifact = folded.artifact.expect("artifact record persisted");
    assert!(folded.projected_content.contains("[TOOL OUTPUT FOLDED"));
    assert!(folded.projected_content.contains(&artifact.artifact_id));
    assert!(folded.projected_content.contains("log-line-0001"));
    assert!(folded.projected_content.contains("log-line-0350"));
    assert!(folded.projected_content.contains("read_artifact"));
    assert!(folded.projected_content.len() < raw_large.len() / 5);

    // Read omitted middle slice back from durable artifact store
    let slice = store
        .read_artifact_slice("sess_fold", &artifact.artifact_id, 150, 5)
        .expect("read artifact slice");
    assert_eq!(slice.total_lines, 350);
    assert!(slice.content.contains("151: log-line-0151"));
    assert!(slice.has_more);

    // Verify tool_call / tool_result pair integrity removes orphans and keeps paired calls intact
    let mut assistant_paired = ChatMessage::new(Role::Assistant, "");
    assistant_paired.metadata.insert(
        "tool_calls".to_string(),
        json!([
            {"call_id": "call_ok", "name": "read", "input": {}},
            {"call_id": "call_dangling", "name": "ls", "input": {}}
        ]),
    );
    let mut tool_ok = ChatMessage::new(Role::Tool, "ok output");
    tool_ok.tool_call_id = Some("call_ok".to_string());
    let mut tool_orphan = ChatMessage::new(Role::Tool, "orphan output");
    tool_orphan.tool_call_id = Some("call_missing_assistant".to_string());

    let repaired = enforce_tool_pair_integrity(vec![
        ChatMessage::new(Role::User, "hi"),
        assistant_paired,
        tool_ok,
        tool_orphan,
    ]);
    assert_eq!(repaired.len(), 3);
    assert_eq!(
        repaired[1].metadata["tool_calls"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(repaired[1].metadata["tool_calls"][0]["call_id"], "call_ok");
    assert_eq!(repaired[2].tool_call_id.as_deref(), Some("call_ok"));

    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn loopback_provider_persists_timeout_and_policy_block_in_one_turn() {
    use openharness_core::HttpModelDriver;
    use openharness_protocol::ToolResult;
    use openharness_tools::CommandPolicy;
    use serde_json::Value;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        thread,
    };

    let root = temp_dir("tool-errors");
    let store = FileSessionStore::new(root.join("sessions"));
    let mut session = Session::new("errors", &root);
    let mut cfg = TurnConfig::new(&root, "errors", "first", "run checks");
    cfg.permission_ruleset = PermissionRuleset::Full;
    cfg.default_bash_timeout_ms = Some(500);
    cfg.command_policy = Some(CommandPolicy {
        strict_disable_shell: false,
        disabled_tools: ["write".into()].into(),
        ..Default::default()
    });

    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
    let mut driver = HttpModelDriver::new(
        serde_json::from_value(json!({
            "provider":"openai", "model":"loopback", "api_key":"",
            "base_url":format!("http://{}",listener.local_addr().expect("address")),
            "timeout_ms":5000
        }))
        .expect("provider config"),
    );
    let server = thread::spawn(move || {
        let call = |id: &str, name: &str, input: Value| {
            json!({
                "id":id,"type":"function","function":{"name":name,"arguments":input.to_string()}
            })
        };
        for choice in [
            json!({"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[
                call("slow","bash",json!({"command":"sleep 3"})),
                call("blocked","write",json!({"file_path":"forbidden","content":"do not persist"})),
                call("ok","ls",json!({}))
            ]}}),
            json!({"finish_reason":"stop","message":{"role":"assistant","content":"done"}}),
        ] {
            let (mut stream, _) = listener.accept().expect("request");
            let mut reader = BufReader::new(&stream);
            let mut length = 0;
            for line in reader.by_ref().lines().map_while(Result::ok) {
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                    length = n.parse().expect("length");
                }
            }
            reader.read_exact(&mut vec![0; length]).expect("body");
            let body = json!({"choices":[choice]}).to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).expect("response");
        }
    });
    let mut events = Vec::new();
    let outcome = run_agent_turn(
        &cfg,
        &store,
        &mut session,
        cfg.permissions(),
        &Toolkit::with_builtins(),
        &mut driver,
        &mut DenyAllApprovalGate,
        &Arc::new(AtomicBool::new(false)),
        &mut |event| events.push(event),
    )
    .expect("loopback turn");
    assert_eq!(outcome.status, TurnStatus::Completed, "{outcome:?}");
    server.join().expect("loopback server");
    let expected = json!({"env.timeout":1,"guard.policy_block":1});
    let failed: Vec<_> = events
        .iter()
        .filter(|event| event.method == "item/toolCall/failed")
        .map(|event| event.params["error_class"].as_str().expect("failure class"))
        .collect();
    assert_eq!(failed, ["env.timeout", "guard.policy_block"]);
    assert_eq!(
        json!(outcome.kernel_protection.tool_error_classes),
        expected
    );
    assert_eq!(
        events.last().expect("terminal").params["kernel_protection"]["tool_error_classes"],
        expected
    );
    assert!(!root.join("forbidden").exists());
    let receipts = store
        .effect_receipt_store()
        .list("errors")
        .expect("receipts");
    assert_eq!(receipts.len(), 1);
    let result: ToolResult =
        serde_json::from_value(receipts[0].result.clone().expect("receipt")).expect("result");
    assert_eq!(result.error_class.as_deref(), Some("env.timeout"));
    assert_eq!(result.metadata["timeout_source"], "default");
    let raw =
        fs::read_to_string(root.join("sessions/errors/trajectory.jsonl")).expect("trajectory");
    assert!(!raw.contains("do not persist") && !raw.contains("sleep 3"));
    let row: Value = serde_json::from_str(&raw).expect("one row");
    assert_eq!(row["schema_version"], "2.1");
    assert_eq!(row["kernel_protection"]["tool_error_classes"], expected);
    let protection = &row["kernel_protection"];
    assert_eq!(protection, &json!(outcome.kernel_protection));
    assert_eq!(
        protection,
        &events.last().expect("terminal").params["kernel_protection"]
    );
    let summary = &protection["harness_config_summary"];
    assert_eq!(summary["default_bash_timeout_ms"], 500);
    assert_eq!(summary["command_policy"]["strict_disable_shell"], false);
    assert_eq!(
        protection["harness_config_sha256"],
        openharness_protocol::canonical_json_fingerprint(summary)
    );
    assert_eq!(
        row["tool_results"],
        json!([
            {"step":1,"call_id":"slow","name":"bash","error_class":"env.timeout"},
            {"step":1,"call_id":"blocked","name":"write","error_class":"guard.policy_block"},
            {"step":1,"call_id":"ok","name":"ls"}
        ])
    );
    let tools: Vec<_> = session
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    assert_eq!(tools[0].metadata["error_class"], "env.timeout");
    assert_eq!(tools[1].metadata["error_class"], "guard.policy_block");
    assert!(!tools[2].metadata.contains_key("error_class"));
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn malformed_arguments_are_counted_without_executing_or_leaking_the_batch() {
    let root = temp_dir("bad-arguments");
    let store = FileSessionStore::new(root.join("sessions"));
    let mut session = Session::new("errors", &root);
    let mut cfg = TurnConfig::new(&root, "errors", "invalid", "try again");
    let events = openharness_provider::normalize_openai_chat_response(&json!({
        "choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[
            {"id":"bad","function":{"name":"read","arguments":"{broken_input"}}
        ]}}]
    }));
    let invalid = ProviderStepResponse {
        events,
        ..final_step("")
    };
    for (id, steps, expected) in [
        (
            "invalid",
            vec![invalid, final_step("recovered")],
            json!({"usage.invalid_args":1}),
        ),
        ("clean", vec![final_step("done")], json!({})),
    ] {
        cfg.turn_id = id.into();
        let outcome = run_agent_turn(
            &cfg,
            &store,
            &mut session,
            cfg.permissions(),
            &Toolkit::with_builtins(),
            &mut ScriptedModelDriver::new(steps),
            &mut DenyAllApprovalGate,
            &Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .expect("turn");
        assert_eq!(outcome.tool_calls, 0);
        assert_eq!(
            json!(outcome.kernel_protection.tool_error_classes),
            expected
        );
    }
    let raw =
        fs::read_to_string(root.join("sessions/errors/trajectory.jsonl")).expect("trajectory");
    assert!(!raw.contains("broken_input"));
    assert_eq!(raw.lines().count(), 2);
    fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn r7_runtime_infers_seconds_for_bare_timeout() {
    let root = temp_dir("bare-seconds");
    let store = FileSessionStore::new(root.join("sessions"));
    let mut session = Session::new("seconds", &root);
    let cfg = TurnConfig::new(&root, "seconds", "turn", "wait briefly");
    let mut driver = ScriptedModelDriver::new(vec![
        step_with_calls(
            "",
            vec![ToolCall {
                call_id: "wait".into(),
                name: "bash".into(),
                input: json!({"command":"sleep 0.2 && printf survived","timeout":2}),
            }],
        ),
        final_step("ok"),
    ]);
    run_agent_turn(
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
    .expect("turn");
    let result = driver.seen_messages[1]
        .iter()
        .find(|m| m.role == Role::Tool)
        .expect("tool");
    assert_eq!(result.content, "survived");
    fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn r10_handover_nudges_once_and_respects_requested_tests() {
    let root = temp_dir("handover");
    let workspace = root.join("work");
    fs::create_dir_all(workspace.join("tests")).expect("tests");
    fs::write(workspace.join("tests/test_sample.py"), "# baseline\n").expect("fixture");
    for args in [vec!["init", "-q"], vec!["add", "tests/test_sample.py"]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&workspace)
                .status()
                .expect("git")
                .success()
        );
    }
    let store = FileSessionStore::new(root.join("sessions"));
    let mut session = Session::new("handover", &workspace);
    let mut cfg = TurnConfig::new(&workspace, "handover", "first", "repair the source");
    cfg.apply_preset("sandbox").expect("coding");
    let mut driver = ScriptedModelDriver::new(vec![
        step_with_calls(
            "",
            vec![ToolCall {
                call_id: "debug".into(),
                name: "bash".into(),
                input: json!({"command":"printf debug > repro.py && printf modified > tests/test_sample.py"}),
            }],
        ),
        final_step("first"),
        final_step("second"),
    ]);
    let outcome = run_agent_turn(
        &cfg,
        &store,
        &mut session,
        cfg.permissions(),
        &Toolkit::with_builtins(),
        &mut driver,
        &mut AllowAllApprovalGate,
        &Arc::new(AtomicBool::new(false)),
        &mut |_| {},
    )
    .expect("turn");
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.answer, "second");
    assert_eq!(outcome.steps, 3);
    let warnings = outcome
        .warnings
        .iter()
        .filter(|w| w.code == "handover_hygiene_warning")
        .collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        warnings[0].metrics["untracked_temp_files"],
        json!(["repro.py"])
    );
    assert_eq!(
        warnings[0].metrics["modified_test_files"],
        json!(["tests/test_sample.py"])
    );
    let steering = driver.seen_messages[2].last().expect("nudge");
    assert_eq!(steering.metadata["synthetic_steering"], true);
    assert!(steering.content.contains("[HANDOVER HYGIENE CHECK]"));
    assert_eq!(
        fs::read_to_string(workspace.join("tests/test_sample.py")).expect("file"),
        "modified"
    );
    fs::remove_file(workspace.join("repro.py")).expect("cleanup");
    for (idx, prompt) in ["add tests", "modify tests/test_sample.py", "fix"]
        .iter()
        .enumerate()
    {
        cfg.turn_id = format!("next{idx}");
        cfg.prompt = (*prompt).into();
        cfg.handover_hygiene.allow_test_file_edits = idx == 2;
        let result = run_agent_turn(
            &cfg,
            &store,
            &mut session,
            cfg.permissions(),
            &Toolkit::with_builtins(),
            &mut driver,
            &mut AllowAllApprovalGate,
            &Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .expect("turn");
        assert_eq!(result.steps, 1);
        assert!(result.warnings.is_empty());
    }
    fs::remove_dir_all(root).expect("cleanup");
}
