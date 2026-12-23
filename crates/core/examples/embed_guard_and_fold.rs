//! Embedded Rust example: ContextPack large-output folding + ExecutionGuard repeat-loop interception.
//!
//! Run with: `cargo run -p openharness-core --example embed_guard_and_fold`

use std::{
    fs,
    sync::{Arc, atomic::AtomicBool},
    time::{SystemTime, UNIX_EPOCH},
};

use openharness_core::{
    AllowAllApprovalGate, ExecutionGuardConfig, ScriptedModelDriver, TaskComplexity,
    ToolOutputFoldConfig, TurnConfig, run_agent_turn,
};
use openharness_protocol::{PermissionManager, PermissionRuleset, ToolCall, Usage};
use openharness_provider::ProviderStepResponse;
use openharness_session::{FileSessionStore, Session};
use openharness_tools::Toolkit;
use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let root = std::env::temp_dir().join(format!("openharness-embed-example-{ts}"));
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace)?;

    let big_log = (1..=260)
        .map(|i| format!("entry-{i:04}: subsystem=kernel status=ok"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(workspace.join("metrics.log"), &big_log)?;

    let store = FileSessionStore::new(root.join("sessions"));
    let mut session = Session::new("sess_embed", &workspace);
    let toolkit = Toolkit::with_builtins();

    let mut cfg = TurnConfig::new(
        &workspace,
        &session.id,
        "turn_embed_1",
        "Inspect metrics.log",
    );
    cfg.guard = ExecutionGuardConfig {
        complexity: TaskComplexity::Inspection,
        repeat_call_threshold: 3,
        ..ExecutionGuardConfig::default()
    };
    cfg.fold = ToolOutputFoldConfig {
        max_bytes: 4096,
        max_lines: 100,
        head_lines: 10,
        tail_lines: 5,
        max_line_chars: 160,
    };

    let mut driver = ScriptedModelDriver::new(vec![
        ProviderStepResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                call_id: "c_read".to_string(),
                name: "read".to_string(),
                input: json!({"file_path": "metrics.log"}),
            }],
            finish_reason: "tool_calls".to_string(),
            usage: Usage::default(),
            events: Vec::new(),
        },
        ProviderStepResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                call_id: "c_ls_1".to_string(),
                name: "ls".to_string(),
                input: json!({}),
            }],
            finish_reason: "tool_calls".to_string(),
            usage: Usage::default(),
            events: Vec::new(),
        },
        ProviderStepResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                call_id: "c_ls_2".to_string(),
                name: "ls".to_string(),
                input: json!({}),
            }],
            finish_reason: "tool_calls".to_string(),
            usage: Usage::default(),
            events: Vec::new(),
        },
        ProviderStepResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                call_id: "c_ls_3".to_string(),
                name: "ls".to_string(),
                input: json!({}),
            }],
            finish_reason: "tool_calls".to_string(),
            usage: Usage::default(),
            events: Vec::new(),
        },
        ProviderStepResponse {
            text: "Inspected metrics.log and finished after repeat-loop guard.".to_string(),
            tool_calls: Vec::new(),
            finish_reason: "stop".to_string(),
            usage: Usage::default(),
            events: Vec::new(),
        },
    ]);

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
        &mut |evt| {
            if matches!(evt.method.as_str(), "tool/output_folded" | "guard/warning") {
                println!("[event] {} -> {}", evt.method, evt.params);
            }
        },
    )?;

    println!(
        "status={} steps={} folded_artifacts={} repeat_blocks={}",
        outcome.status.as_str(),
        outcome.steps,
        outcome.folded_artifacts.len(),
        outcome.guard_metrics.repeat_blocks
    );
    let _ = fs::remove_dir_all(root);
    Ok(())
}
