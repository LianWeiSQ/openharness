//! Offline control-loop checks with real workspace scripts and a scripted model.
use openharness_core::{
    BundleError, DenyAllApprovalGate, RollbackWatchdog, ScriptedModelDriver, TurnConfig,
    TurnOutcome, TurnStatus, VerifiedAssetBundle, WatchdogTurnTelemetry, run_agent_turn,
};
use openharness_protocol::{
    PermissionAction, PermissionRuleset, Role, SidecarEvent, ToolCall, ToolResult, TurnStopReason,
    canonical_json_fingerprint,
};
use openharness_provider::ProviderStepResponse;
use openharness_session::{FileSessionStore, Session};
use openharness_tools::{
    DEFAULT_HOOKS_DIR, HOOKS_MANIFEST_SCHEMA_VERSION, HooksManifest,
    LIFECYCLE_HOOK_TOOL_ID as HOOK, ToolContext, Toolkit,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

const ALLOW: &str = r#"echo '{"decision":"allow"}'"#;
const BLOCK: &str = r#"echo '{"decision":"block","reason":"blocked","suggestion":"try again"}'"#;

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "phase2-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).expect("workspace");
        Self(dir)
    }

    fn config(&self, turn: &str) -> TurnConfig {
        let mut cfg = TurnConfig::new(&self.0, "session", turn, "test");
        cfg.apply_preset("sandbox").expect("sandbox");
        cfg.tool_surface = Some(openharness_core::ToolSurface::Full);
        cfg.experience.active_domain_scope = Some("alpha".into());
        cfg.guard.explicit_max_steps = Some(16);
        cfg
    }

    fn exec(&self, scope: &str, input: Value) -> ToolResult {
        let mut ctx = ToolContext::new(&self.0);
        ctx.allow_lifecycle_hooks = true;
        ctx.active_domain_scope = Some(scope.into());
        Toolkit::with_builtins().execute(HOOK, input, "id", &mut ctx)
    }

    fn register(&self, input: Value) {
        let result = self.exec("alpha", input);
        assert!(result.error.is_none(), "{result:?}");
        assert_eq!(result.metadata["lifecycle_hook_event"], "registered");
    }

    fn store(&self) -> FileSessionStore {
        FileSessionStore::new(self.0.join("sessions"))
    }

    fn run(
        &self,
        cfg: &TurnConfig,
        steps: Vec<ProviderStepResponse>,
    ) -> (TurnOutcome, Vec<SidecarEvent>, ScriptedModelDriver) {
        let mut steps = steps;
        for (index, step) in steps.iter_mut().enumerate() {
            for call in &mut step.tool_calls {
                call.call_id = format!("c{index}");
            }
        }
        let mut driver = ScriptedModelDriver::new(steps);
        let mut events = Vec::new();
        let out = run_agent_turn(
            cfg,
            &self.store(),
            &mut Session::new(&cfg.session_id, &self.0),
            cfg.permissions(),
            &Toolkit::with_builtins(),
            &mut driver,
            &mut DenyAllApprovalGate,
            &Arc::new(AtomicBool::new(false)),
            &mut |e| events.push(e),
        )
        .expect("turn");
        (out, events, driver)
    }

    fn bundle(&self, manifest: Value, preset: &str) -> Result<VerifiedAssetBundle, BundleError> {
        let raw = manifest.to_string();
        let files = json!([{"path":"hooks_manifest.json", "role":"hooks_manifest", "bytes":raw.len(), "sha256":sha(&raw)}]);
        let outer = json!({"schema_version":"openharness.bundle.v2","bundle_id":"hooks","version":"1",
            "domain":"alpha","domain_scope":"alpha","parent_sha256":"a".repeat(64),"preset":preset,
            "issuer":"test","created_at_ms":1,"gate_summary":null,
            "files":files,"bundle_sha256":canonical_json_fingerprint(&files)});
        fs::write(self.0.join("manifest.json"), outer.to_string()).expect("manifest");
        fs::write(self.0.join("hooks_manifest.json"), raw).expect("hooks");
        VerifiedAssetBundle::load_and_verify(&self.0)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha(s: &str) -> String {
    format!("{:x}", Sha256::digest(s))
}

fn register(name: &str, phase: &str, source: &str) -> Value {
    let targets = if phase == "before_finish" {
        json!([])
    } else {
        json!(["*"])
    };
    json!({"action":"register","name":name,"description":"verify",
        "phase":phase,"target_tools":targets,"runtime":"sh","source_code":source,
        "self_test_cmd":"sh -n \"$OPENHARNESS_HOOK_SCRIPT\""})
}

fn manifest(source: &str) -> Value {
    let mut record = register("guard", "before_finish", source);
    record.as_object_mut().expect("object").remove("action");
    record["source_sha256"] = json!(sha(source));
    record["domain_scope"] = json!("alpha");
    record["created_at_ms"] = json!(1);
    record["timeout_ms"] = json!(5000);
    record["verified_self_test"] = json!(true);
    record["priority"] = json!(100);
    json!({"schema_version":HOOKS_MANIFEST_SCHEMA_VERSION, "hooks":[record]})
}

fn finish(text: &str) -> ProviderStepResponse {
    ProviderStepResponse {
        text: text.into(),
        tool_calls: vec![],
        finish_reason: "stop".into(),
        usage: Default::default(),
        events: Vec::new(),
    }
}

fn call(name: &str, input: Value) -> ProviderStepResponse {
    ProviderStepResponse {
        tool_calls: vec![ToolCall {
            call_id: "call".into(),
            name: name.into(),
            input,
        }],
        finish_reason: "tool_calls".into(),
        ..finish("")
    }
}

fn write(path: &str) -> ProviderStepResponse {
    call("write", json!({"file_path":path,"content":"ok"}))
}

fn failure(out: ToolResult, kind: &str) {
    assert!(out.error.is_some(), "{out:?}");
    assert_eq!(out.metadata["error_kind"], kind, "{out:?}");
}

#[test]
fn two_gates_require_exit_integrity_and_clean_protocol_before_publication() {
    let ws = Workspace::new();
    let dir = ws.0.join(DEFAULT_HOOKS_DIR);
    for (cmd, source, error) in [
        ("exit 1", ALLOW, "lifecycle_hook_self_test_failed"),
        (
            "echo changed > \"$OPENHARNESS_HOOK_SCRIPT\"",
            ALLOW,
            "lifecycle_hook_integrity_mismatch",
        ),
        ("true", "exit 1", "lifecycle_hook_protocol_probe_failed"),
        (
            "true",
            "echo invalid",
            "lifecycle_hook_protocol_probe_failed",
        ),
        (
            "true",
            r#"echo '{"decision":"allow","extra":1}'"#,
            "lifecycle_hook_protocol_probe_failed",
        ),
        (
            "true",
            r#"echo '{"decision":"allow","reason":"pass'""'word=sample_value_123"}'"#,
            "lifecycle_hook_protocol_probe_failed",
        ),
        ("true", "sleep 2", "lifecycle_hook_protocol_probe_failed"),
        (
            "true",
            r#"echo changed > "$0"; echo '{"decision":"allow"}'"#,
            "lifecycle_hook_integrity_mismatch",
        ),
    ] {
        let mut action = register("guard", "before_finish", source);
        action["self_test_cmd"] = json!(cmd);
        action["timeout_ms"] = json!(500);
        let result = ws.exec("alpha", action);
        if source == "sleep 2" {
            assert_eq!(result.error_class.as_deref(), Some("env.timeout"));
        }
        failure(result, error);
        assert!(!dir.join("guard.sh").exists());
        assert!(!dir.join("manifest.json").exists());
        assert_eq!(
            fs::read_dir(dir.join(".staging")).expect("staging").count(),
            0
        );
    }
    let mut input = register("guard", "before_finish", BLOCK);
    input["self_test_cmd"] = json!(
        r#"test "$OPENHARNESS_HOOK_NAME" = guard && test "$OPENHARNESS_HOOK_PHASE" = before_finish && test "$OPENHARNESS_HOOK_RUNTIME" = sh && test -f "$OPENHARNESS_HOOK_SCRIPT""#
    );
    ws.register(input);
    failure(
        ws.exec("alpha", register("guard", "before_finish", "echo invalid")),
        "lifecycle_hook_protocol_probe_failed",
    );
    assert_eq!(
        fs::read_to_string(dir.join("guard.sh")).expect("original"),
        BLOCK
    );
    #[cfg(unix)]
    for file in ["guard.sh", "manifest.json"] {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dir.join(file))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o7777,
            0o644
        );
    }
}

#[test]
fn target_scope_and_priority_filter_registration_discovery_and_dispatch() {
    let ws = Workspace::new();
    for (key, value) in [
        ("name", json!("write")),
        ("name", json!("a")),
        ("priority", json!(1001)),
        ("timeout_ms", json!(499)),
        ("timeout_ms", json!(15001)),
        ("target_tools", json!([])),
        ("target_tools", json!(["write", "write"])),
        ("target_tools", json!([HOOK])),
        ("target_tools", json!(["Y"])),
        ("extra", json!(true)),
    ] {
        let mut args = register("guard", "pre_tool_use", ALLOW);
        args[key] = value;
        failure(ws.exec("alpha", args), "invalid_lifecycle_hook_args");
    }
    let mut bad = register("guard", "before_finish", ALLOW);
    bad["target_tools"] = json!(["*"]);
    failure(ws.exec("alpha", bad), "invalid_lifecycle_hook_args");
    let mut elevated = register("guard", "before_finish", ALLOW);
    elevated["domain_scope"] = json!("global");
    failure(
        ws.exec("alpha", elevated),
        "lifecycle_hook_scope_escalation_denied",
    );
    let mut imported = register("zulu", "pre_tool_use", ALLOW);
    imported
        .as_object_mut()
        .expect("args")
        .remove("source_code");
    fs::write(ws.0.join("check.sh"), ALLOW).expect("source");
    imported["script_path"] = json!("check.sh");
    imported["priority"] = json!(1);
    ws.register(imported);
    ws.register(register("bravo", "pre_tool_use", ALLOW));
    ws.register(register("alpha_check", "pre_tool_use", BLOCK));
    let listed = ws.exec("alpha/sub", json!({"action":"list"}));
    assert!(!listed.output.contains("source_code"));
    assert!(!listed.output.contains("self_test_cmd"));
    let data: Value = serde_json::from_str(&listed.output).expect("json");
    assert_eq!(data["hooks"][0]["name"], "zulu");
    assert_eq!(data["hooks"][1]["name"], "alpha_check");
    assert!(
        !ws.exec("beta", json!({"action":"list"}))
            .output
            .contains("alpha_check")
    );
    failure(
        ws.exec("beta", register("zulu", "before_finish", ALLOW)),
        "lifecycle_hook_scope_escalation_denied",
    );
    failure(
        ws.exec("alpha/sub", json!({"action":"remove","name":"zulu"})),
        "lifecycle_hook_scope_denied",
    );
    let (out, _, _) = ws.run(&ws.config("first"), vec![write("blocked")]);
    assert_eq!(
        out.kernel_protection.hooks_triggered,
        ["zulu", "alpha_check"]
    );
    assert!(!ws.0.join("blocked").exists());
    let mut cfg = ws.config("other");
    cfg.experience.active_domain_scope = Some("beta".into());
    let (out, _, _) = ws.run(&cfg, vec![write("allowed")]);
    assert!(out.kernel_protection.hooks_triggered.is_empty());
    assert!(ws.0.join("allowed").exists());
}

#[test]
fn corrected_turn_has_no_forbidden_effect_unchanged_audit_and_perfect_health() {
    let ws = Workspace::new();
    let mut pre = register(
        "guard_write",
        "pre_tool_use",
        r#"import json,sys,os
e=json.load(sys.stdin)
assert len(sys.argv)==1 and e['workspace_root']=='.'
assert e['schema_version']=='openharness.hook_event.v1'
assert e['domain_scope']==os.environ['OPENHARNESS_DOMAIN_SCOPE']=='alpha'
assert e['phase']==os.environ['OPENHARNESS_HOOK_PHASE']=='pre_tool_use'
assert 'OPENHARNESS_HOOK_SCRIPT' not in os.environ
assert 'OPENHARNESS_TOOL_ARGS_JSON' not in os.environ
if e['arguments'].get('file_path')=='unsafe_publish.flag':
    print(json.dumps(dict(decision='block',reason='unsafe',suggestion='write output')))
else:
    print(json.dumps(dict(decision='allow')))
"#,
    );
    pre["target_tools"] = json!(["write"]);
    pre["runtime"] = json!("python3");
    pre["self_test_cmd"] = json!("true");
    let post = register(
        "audit_write",
        "post_tool_use",
        r#"case "$(cat)" in
    *Wrote*) echo '{"decision":"allow","append_warning":"verify the receipt"}' ;;
    *) echo '{"decision":"allow"}' ;;
esac"#,
    );
    let before = register(
        "check_receipt",
        "before_finish",
        r#"if test -f verification.json; then
    echo '{"decision":"allow"}'
else
    echo '{"decision":"block","reason":"receipt missing"}'
fi"#,
    );
    let steps = vec![
        call(HOOK, pre),
        call(HOOK, post),
        call(HOOK, before),
        write("unsafe_publish.flag"),
        write("output.json"),
        finish("early"),
        write("verification.json"),
        finish("verified"),
    ];
    let (out, events, driver) = ws.run(&ws.config("guarded"), steps);
    let p = &out.kernel_protection;
    assert_eq!(out.status, TurnStatus::Completed);
    assert_eq!(out.answer, "verified");
    assert_eq!(
        p.lifecycle_hooks_registered,
        ["guard_write", "audit_write", "check_receipt"]
    );
    assert_eq!(p.hook_pre_tool_blocks, 1);
    assert_eq!(p.hook_post_tool_warnings, 2);
    assert_eq!(p.hook_before_finish_vetoes, 1);
    // One pre-tool veto and one before-finish veto. The two warnings allow execution.
    assert_eq!(json!(p.tool_error_classes), json!({"guard.hook_veto":2}));
    assert_eq!(p.hook_runtime_errors, 0);
    assert_eq!(p.hook_scopes_triggered, ["alpha"]);
    assert!(!p.hook_veto_exhausted);
    assert_eq!(out.watchdog.health_score, 1.0);
    assert!(!out.watchdog.degradation_detected);
    assert!(out.watchdog.reasons.is_empty());
    assert!(!ws.0.join("unsafe_publish.flag").exists());
    assert!(ws.0.join("verification.json").exists());
    let receipts = ws
        .store()
        .effect_receipt_store()
        .list("session")
        .expect("receipts");
    assert_eq!(receipts.len(), 5);
    assert!(receipts.iter().all(|r| r.step_index != Some(4)));
    for receipt in receipts
        .iter()
        .filter(|r| r.tool_name.as_deref() == Some("write"))
    {
        let raw = receipt.result.as_ref().expect("result");
        assert!(raw["output"].as_str().expect("output").starts_with("Wrote"));
        assert!(!raw.to_string().contains("verify the receipt"));
    }
    let blocked = driver.seen_messages[4].last().expect("observation");
    assert_eq!(blocked.metadata["error_class"], "guard.hook_veto");
    assert_eq!(blocked.role, Role::Tool);
    assert!(
        blocked
            .content
            .contains("[LIFECYCLE HOOK BLOCKED: guard_write] unsafe write output")
    );
    let post_messages = &driver.seen_messages[5];
    let warning = post_messages.last().expect("warning");
    assert_eq!(warning.role, Role::User);
    assert!(
        warning
            .content
            .contains("[POST_TOOL_HOOK_WARNING: audit_write] verify the receipt")
    );
    let original = &post_messages[post_messages.len() - 2];
    assert_eq!(original.role, Role::Tool);
    assert!(original.content.starts_with("Wrote"));
    assert!(!original.content.contains("verify the receipt"));
    assert!(
        driver.seen_messages[6]
            .last()
            .expect("veto")
            .content
            .contains("[BEFORE_FINISH HOOK BLOCKED: check_receipt] receipt missing")
    );
    assert!(
        driver
            .seen_tool_names
            .windows(2)
            .all(|pair| pair[0] == pair[1])
    );
    for pair in driver.seen_messages.windows(2) {
        assert_eq!(&pair[1][..pair[0].len()], &pair[0]);
    }
    for method in [
        "hook/pre_tool_blocked",
        "hook/post_tool_warning",
        "hook/before_finish_vetoed",
    ] {
        assert!(events.iter().any(|e| e.method == method));
    }
}

#[test]
fn wildcard_cannot_lock_out_list_or_removal_or_change_the_tool_fingerprint() {
    let ws = Workspace::new();
    let toolkit = Toolkit::with_builtins();
    let governance = toolkit.governance_manifest();
    assert!(governance.passed);
    let entry = governance
        .tools
        .iter()
        .find(|t| t.tool_id == HOOK)
        .expect("hook");
    for (mode, action) in [
        ("FULL", "allow"),
        ("READONLY", "deny"),
        ("PLAN_ONLY", "ask"),
        ("NONE", "deny"),
    ] {
        assert_eq!(entry.default_actions[mode], action);
    }
    let (baseline, _, _) = ws.run(&ws.config("baseline"), vec![]);
    let (out, events, driver) = ws.run(
        &ws.config("wildcard"),
        vec![
            call(HOOK, register("wild", "pre_tool_use", BLOCK)),
            call(HOOK, register("post", "post_tool_use", BLOCK)),
            call("custom_tool", json!({"action":"list"})),
            call(HOOK, json!({"action":"list"})),
            call(HOOK, json!({"action":"remove","name":"wild"})),
            call(HOOK, json!({"action":"remove","name":"post"})),
            write("repaired"),
        ],
    );
    assert_eq!(out.kernel_protection.hook_pre_tool_blocks, 1);
    assert_eq!(out.kernel_protection.hook_post_tool_warnings, 0);
    assert_eq!(
        events
            .iter()
            .filter(|e| e.method == "lifecycle_hook/removed")
            .count(),
        2
    );
    assert!(ws.0.join("repaired").exists());
    assert_eq!(
        out.kernel_protection.tools_sha256,
        baseline.kernel_protection.tools_sha256
    );
    assert!(
        driver
            .seen_tool_names
            .windows(2)
            .all(|pair| pair[0] == pair[1])
    );
    assert!(!ws.0.join(DEFAULT_HOOKS_DIR).join("wild.sh").exists());
}

#[test]
fn post_tool_block_counts_the_veto_without_rewriting_the_completed_call() {
    let ws = Workspace::new();
    ws.register(register("audit", "post_tool_use", BLOCK));
    let (out, _, _) = ws.run(&ws.config("post-block"), vec![write("kept")]);
    assert_eq!(
        json!(out.kernel_protection.tool_error_classes),
        json!({"guard.hook_veto":1})
    );
    let receipts = ws
        .store()
        .effect_receipt_store()
        .list("session")
        .expect("receipts");
    let result = receipts[0].result.as_ref().expect("completed write");
    assert!(result["error"].is_null() && result.get("error_class").is_none());
    assert!(ws.0.join("kept").exists());
}

#[test]
fn before_finish_vetoes_have_a_hard_cap_and_recommend_the_verified_parent() {
    for (limit, attempts) in [(0, 2), (2, 3), (100, 6)] {
        let ws = Workspace::new();
        let verified = ws.bundle(manifest(BLOCK), "sandbox").expect("bundle");
        let mut cfg = ws.config("poison");
        cfg.bundled_hooks = verified.hooks_manifest;
        cfg.bundle_manifest_sha256 = Some(verified.manifest.bundle_sha256);
        cfg.parent_sha256 = verified.manifest.parent_sha256;
        cfg.max_before_finish_vetoes_per_turn = limit;
        let (out, events, _) = ws.run(&cfg, vec![]);
        assert_eq!(out.status, TurnStatus::Incomplete);
        assert_eq!(out.stop_reason, TurnStopReason::HookVetoExhausted);
        assert_eq!(out.steps, attempts);
        assert_eq!(out.kernel_protection.hook_before_finish_vetoes, attempts);
        assert!(out.kernel_protection.hook_veto_exhausted);
        assert_eq!(out.watchdog.health_score, 0.50);
        assert_eq!(out.watchdog.reasons, ["hook_before_finish_veto_exhausted"]);
        assert!(out.watchdog.degradation_detected);
        assert_eq!(out.watchdog.recommended_rollback_sha256, cfg.parent_sha256);
        assert_eq!(
            events
                .iter()
                .filter(|e| e.method == "hook/before_finish_vetoed")
                .count() as u64,
            attempts - 1
        );
        assert!(
            events
                .iter()
                .any(|e| e.method == "hook/veto_budget_exhausted")
        );
        let row: Value = serde_json::from_slice(
            &fs::read(ws.0.join("sessions/session/trajectory.jsonl")).expect("trajectory"),
        )
        .expect("row");
        assert_eq!(row["stop_reason"], "hook_veto_exhausted");
        assert_eq!(row["schema_version"], "2.1");
        assert_eq!(
            row["kernel_protection"]["tool_error_classes"],
            json!({"guard.hook_veto":attempts})
        );
        assert_eq!(row["kernel_protection"], json!(out.kernel_protection));
    }
}

#[test]
fn hard_stops_and_missing_closeout_bypass_finish_hooks() {
    let ws = Workspace::new();
    ws.register(register("guard", "before_finish", BLOCK));
    let mut cfg = ws.config("budget");
    cfg.guard.explicit_max_steps = Some(2);
    let (out, _, _) = ws.run(&cfg, vec![write("ok")]);
    assert_eq!(out.stop_reason, TurnStopReason::StepBudgetExhausted);
    assert!(out.kernel_protection.hooks_triggered.is_empty());
    cfg.turn_id = "truncation".into();
    let (out, _, _) = ws.run(
        &cfg,
        vec![ProviderStepResponse {
            finish_reason: "length".into(),
            ..finish("partial")
        }],
    );
    assert_eq!(out.stop_reason, TurnStopReason::OutputTruncated);
    assert!(out.kernel_protection.hooks_triggered.is_empty());
    cfg.turn_id = "closeout".into();
    cfg.guard.closeout.required_files.push("absent".into());
    let (out, _, _) = ws.run(&cfg, vec![]);
    assert_eq!(out.stop_reason, TurnStopReason::CloseoutArtifactsMissing);
    assert!(out.kernel_protection.hooks_triggered.is_empty());
    cfg.turn_id = "no-retry".into();
    cfg.guard.closeout.required_files.clear();
    let (out, _, _) = ws.run(&cfg, vec![]);
    assert_eq!(out.stop_reason, TurnStopReason::HookVetoExhausted);
    assert_eq!(out.steps, 1);
}

#[test]
fn integrity_and_protocol_errors_fail_closed_without_a_receipt() {
    let ws = Workspace::new();
    ws.register(register("broken", "pre_tool_use", ALLOW));
    fs::write(
        ws.0.join(DEFAULT_HOOKS_DIR).join("broken.sh"),
        "touch unexpected",
    )
    .expect("tamper");
    failure(
        ws.exec("alpha", json!({"action":"list"})),
        "lifecycle_hook_integrity_mismatch",
    );
    let mut cfg = ws.config("broken");
    cfg.parent_sha256 = Some("f".repeat(64));
    let (out, events, driver) = ws.run(&cfg, vec![write("one"), write("two")]);
    assert_eq!(out.kernel_protection.hook_runtime_errors, 2);
    assert_eq!(
        events
            .iter()
            .filter(|e| e.method == "hook/runtime_error")
            .count(),
        2
    );
    assert_eq!(out.watchdog.health_score, 0.55);
    assert_eq!(out.watchdog.reasons, ["hook_runtime_error_surge"]);
    assert_eq!(out.watchdog.recommended_rollback_sha256, cfg.parent_sha256);
    assert!(
        ws.store()
            .effect_receipt_store()
            .list("session")
            .expect("receipts")
            .is_empty()
    );
    assert!(
        driver.seen_messages[1]
            .last()
            .expect("feedback")
            .content
            .contains("integrity")
    );
    for name in ["unexpected", "one", "two"] {
        assert!(!ws.0.join(name).exists());
    }
    let broken = r#"case "$(cat)" in
        *__probe__*) echo '{"decision":"allow"}' ;;
        *) echo invalid ;;
    esac"#;
    ws.register(register("broken", "post_tool_use", broken));
    let (out, _, driver) = ws.run(&ws.config("post"), vec![write("kept")]);
    assert!(ws.0.join("kept").exists());
    assert_eq!(out.kernel_protection.hook_runtime_errors, 1);
    assert!(
        driver.seen_messages[1]
            .last()
            .expect("warning")
            .content
            .contains("POST_TOOL_HOOK_WARNING")
    );
    ws.register(register("broken", "before_finish", broken));
    let (out, _, _) = ws.run(&ws.config("finish"), vec![]);
    assert_eq!(out.stop_reason, TurnStopReason::HookVetoExhausted);
    assert_eq!(out.kernel_protection.hook_runtime_errors, 3);
}

#[test]
fn consecutive_blocks_and_repeated_runtime_errors_have_separate_watchdog_signals() {
    let ws = Workspace::new();
    ws.register(register("toxic", "pre_tool_use", BLOCK));
    let mut cfg = ws.config("blocked");
    cfg.parent_sha256 = Some("d".repeat(64));
    let (out, _, _) = ws.run(&cfg, vec![write("one"), write("two"), write("three")]);
    assert_eq!(out.kernel_protection.hook_pre_tool_blocks, 3);
    assert_eq!(out.watchdog.health_score, 0.55);
    assert_eq!(out.watchdog.reasons, ["hook_pre_tool_block_surge"]);
    assert_eq!(out.watchdog.recommended_rollback_sha256, cfg.parent_sha256);
    let watchdog = RollbackWatchdog::default();
    let mut window = Vec::new();
    let mut t = WatchdogTurnTelemetry {
        turn_id: "first".into(),
        hook_runtime_errors: 1,
        ..Default::default()
    };
    let first = watchdog.assess(&t, &mut window);
    assert_eq!(first.health_score, 0.8);
    assert!(!first.degradation_detected);
    t.turn_id = "second".into();
    let second = watchdog.assess(&t, &mut window);
    assert_eq!(second.reasons, ["window_degradation_streak"]);
    t.active_bundle_sha256 = Some("e".repeat(64));
    assert!(!watchdog.assess(&t, &mut window).degradation_detected);
}

#[test]
fn disabled_watchdog_does_not_read_or_replace_the_window() {
    let ws = Workspace::new();
    let mut cfg = ws.config("disabled");
    cfg.watchdog.enabled = false;
    let session = ws.0.join("sessions/session");
    fs::create_dir_all(&session).expect("session");
    let state = session.join("watchdog_state.json");
    fs::write(&state, "unreadable JSON").expect("state");
    let (out, _, _) = ws.run(&cfg, vec![]);
    assert_eq!(out.watchdog.health_score, 1.0);
    assert_eq!(out.watchdog.evaluated_at_step, out.steps);
    assert_eq!(fs::read_to_string(state).expect("state"), "unreadable JSON");
}

#[test]
fn hook_bundles_verify_digests_policy_and_manifest_invariants() {
    let ws = Workspace::new();
    let clean = manifest(ALLOW);
    let verified = ws.bundle(clean.clone(), "sandbox").expect("valid");
    assert!(matches!(
        verified.check_tools_policy(true),
        Err(BundleError::InvalidPolicy(_))
    ));
    for preset in ["k8s-triage", "gpu-doctor", "airgap-diag"] {
        assert!(matches!(
            ws.bundle(clean.clone(), preset),
            Err(BundleError::InvalidPolicy(_))
        ));
    }
    let file = ws.0.join("hooks_manifest.json");
    fs::write(&file, "{}").expect("tamper");
    assert!(matches!(
        VerifiedAssetBundle::load_and_verify(&ws.0),
        Err(BundleError::ChecksumMismatch { .. })
    ));
    let secret = ["pass", "word", "=sample_value_123"].concat();
    assert_eq!(
        ws.bundle(manifest(&secret), "sandbox").expect_err("secret"),
        BundleError::InvalidManifest("secret detected in hooks_manifest.json".into())
    );
    failure(
        ws.exec("alpha", register("dirty", "before_finish", &secret)),
        "secret_detected_in_lifecycle_hook",
    );
    for (field, value) in [
        ("verified_self_test", json!(false)),
        ("target_tools", json!(["*"])),
        ("priority", json!(1001)),
        ("timeout_ms", json!(499)),
        ("source_sha256", json!("b".repeat(64))),
        ("name", json!("read")),
        ("domain_scope", json!("../other")),
        ("unknown", json!(1)),
    ] {
        let mut invalid = clean.clone();
        invalid["hooks"][0][field] = value;
        assert!(matches!(
            ws.bundle(invalid, "sandbox"),
            Err(BundleError::InvalidManifest(_))
        ));
    }
    let mut duplicate = clean.clone();
    duplicate["hooks"] = json!([clean["hooks"][0], clean["hooks"][0]]);
    assert!(ws.bundle(duplicate, "sandbox").is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).expect("mode");
        assert!(matches!(
            ws.bundle(clean, "sandbox"),
            Err(BundleError::ExecutableFileForbidden(_))
        ));
    }
}

#[test]
fn empty_bundle_retains_first_registrations_across_turns() {
    let ws = Workspace::new();
    let mut cfg = ws.config("empty");
    cfg.bundle_manifest_sha256 = Some("a".repeat(64));
    cfg.bundled_tools = Some(Default::default());
    ws.run(&cfg, vec![finish("done")]);
    assert!(!ws.0.join(".openharness").exists());
    cfg.turn_id = "register".into();
    let tool = json!({"action":"register","name":"calc","description":"local check",
        "runtime":"sh","source_code":"echo ok","self_test_cmd":"true","args_schema":{"type":"object"}});
    ws.run(
        &cfg,
        vec![
            call("custom_tool", tool),
            call(HOOK, register("hot", "before_finish", ALLOW)),
        ],
    );
    cfg.turn_id = "reuse".into();
    let (out, _, _) = ws.run(&cfg, vec![finish("done")]);
    assert_eq!(out.kernel_protection.hooks_triggered, ["hot"]);
    assert!(ws.0.join(".openharness/tools/calc.sh").is_file());
}

#[test]
fn same_digest_preserves_hot_hooks_and_switching_to_empty_removes_every_script() {
    let ws = Workspace::new();
    let mut cfg = ws.config("first");
    cfg.bundle_manifest_sha256 = Some("a".repeat(64));
    cfg.bundled_hooks =
        Some(serde_json::from_value::<HooksManifest>(manifest(ALLOW)).expect("manifest"));
    let (first, _, _) = ws.run(
        &cfg,
        vec![call(HOOK, register("hot", "pre_tool_use", BLOCK))],
    );
    cfg.turn_id = "second".into();
    let (second, _, _) = ws.run(&cfg, vec![write("must_not_exist")]);
    assert_eq!(second.kernel_protection.hooks_triggered, ["hot", "guard"]);
    assert!(!ws.0.join("must_not_exist").exists());
    cfg.turn_id = "third".into();
    cfg.bundle_manifest_sha256 = Some("b".repeat(64));
    cfg.bundled_hooks = None;
    let (third, _, _) = ws.run(&cfg, vec![write("allowed")]);
    assert!(third.kernel_protection.hooks_triggered.is_empty());
    assert!(ws.0.join("allowed").exists());
    assert_eq!(
        first.kernel_protection.tools_sha256,
        second.kernel_protection.tools_sha256
    );
    assert_eq!(
        first.kernel_protection.tools_sha256,
        third.kernel_protection.tools_sha256
    );
    for name in ["hot.sh", "guard.sh", "manifest.json"] {
        assert!(!ws.0.join(DEFAULT_HOOKS_DIR).join(name).exists());
    }
}

#[test]
fn strict_and_cluster_never_advertise_register_or_run_workspace_hooks() {
    let ws = Workspace::new();
    let action = register("guard", "before_finish", BLOCK);
    failure(
        Toolkit::with_builtins().execute(HOOK, action.clone(), "id", &mut ToolContext::new(&ws.0)),
        "lifecycle_hook_disabled",
    );
    ws.register(action.clone());
    for preset in ["guarded-fix", "k8s-triage", "gpu-doctor", "airgap-diag"] {
        let mut cfg = ws.config(preset);
        cfg.command_policy = openharness_tools::CommandPolicy::for_profile(preset);
        cfg.strict = preset == "guarded-fix";
        cfg.permission_ruleset = PermissionRuleset::Full;
        assert_eq!(
            cfg.permissions().decide_call(HOOK, &action),
            PermissionAction::Deny
        );
        let (out, _, driver) = ws.run(&cfg, vec![call(HOOK, action.clone())]);
        assert!(driver.seen_tool_names.iter().flatten().all(|n| n != HOOK));
        assert_eq!(out.kernel_protection.policy_blocked_commands, 1);
        assert!(out.kernel_protection.hooks_triggered.is_empty());
        assert!(out.kernel_protection.lifecycle_hooks_registered.is_empty());
        assert_eq!(out.status, TurnStatus::Completed);
    }
}

#[cfg(unix)]
#[test]
fn hook_directories_and_script_links_cannot_redirect_registration() {
    use std::os::unix::fs::symlink;
    for path in [
        ".openharness",
        DEFAULT_HOOKS_DIR,
        ".openharness/hooks/.staging",
    ] {
        let ws = Workspace::new();
        let outside = Workspace::new();
        let link = ws.0.join(path);
        fs::create_dir_all(link.parent().expect("parent")).expect("directory");
        symlink(&outside.0, link).expect("link");
        failure(
            ws.exec("alpha", register("guard", "before_finish", ALLOW)),
            "workspace_boundary_denied",
        );
        assert_eq!(fs::read_dir(&outside.0).expect("outside").count(), 0);
    }
    for cmd in [
        r#"ln "$OPENHARNESS_HOOK_SCRIPT" alias"#,
        r#"chmod 755 "$OPENHARNESS_HOOK_SCRIPT""#,
    ] {
        let ws = Workspace::new();
        let mut args = register("guard", "before_finish", ALLOW);
        args["self_test_cmd"] = json!(cmd);
        failure(ws.exec("alpha", args), "lifecycle_hook_integrity_mismatch");
    }
}

#[test]
fn approval_and_repeat_guard_run_before_pre_tool_hooks() {
    use openharness_core::{ApprovalOutcome, FnApprovalGate};
    use openharness_protocol::permission_rule;
    let ws = Workspace::new();
    ws.register(register("guard", "pre_tool_use", BLOCK));
    let mut cfg = ws.config("approval");
    cfg.guard.repeat_call_threshold = 2;
    let mut permissions = cfg.permissions();
    permissions.add_rule(permission_rule("write", PermissionAction::Ask, None));
    let mut gate = FnApprovalGate(|request: openharness_protocol::ApprovalRequestRecord| {
        if request.input["file_path"] == "denied" {
            ApprovalOutcome::Denied("denied".into())
        } else {
            ApprovalOutcome::Approved
        }
    });
    let mut events = Vec::new();
    let mut driver =
        ScriptedModelDriver::new(vec![write("denied"), write("approved"), write("approved")]);
    let out = run_agent_turn(
        &cfg,
        &ws.store(),
        &mut Session::new("session", &ws.0),
        permissions,
        &Toolkit::with_builtins(),
        &mut driver,
        &mut gate,
        &Arc::new(AtomicBool::new(false)),
        &mut |e| events.push(e),
    )
    .expect("turn");
    let methods: Vec<_> = events
        .iter()
        .map(|e| e.method.as_str())
        .filter(|m| {
            matches!(
                *m,
                "turn/approval_resolved" | "hook/pre_tool_blocked" | "item/toolCall/started"
            )
        })
        .collect();
    assert_eq!(
        methods,
        [
            "turn/approval_resolved",
            "turn/approval_resolved",
            "hook/pre_tool_blocked",
            "turn/approval_resolved"
        ]
    );
    assert_eq!(out.kernel_protection.hook_pre_tool_blocks, 1);
    assert_eq!(out.guard_metrics.repeat_blocks, 1);
    assert!(
        ws.store()
            .effect_receipt_store()
            .list("session")
            .expect("receipts")
            .is_empty()
    );
    assert!(!ws.0.join("approved").exists());
}

#[test]
fn events_are_redacted_bounded_and_delivered_only_on_stdin() {
    use openharness_tools::{
        evaluate_before_finish_hooks, evaluate_post_tool_hooks, evaluate_pre_tool_hooks,
    };
    let ws = Workspace::new();
    let script = r#"import json, os, sys
assert len(sys.argv)==1 and 'OPENHARNESS_TOOL_ARGS_JSON' not in os.environ
assert 'OPENHARNESS_HOOK_SCRIPT' not in os.environ and 'OPENHARNESS_HOOK_RUNTIME' not in os.environ
raw=sys.stdin.read()
e=json.loads(raw)
assert 'sample_value_123' not in raw
if e['turn_step']:
    assert 'REDACTED' in raw
    if e['phase']=='before_finish':
        assert len(e['final_text'])==8192
    else:
        assert e['tool_id']=='write' and e['call_id']=='id'
        if e['phase']=='post_tool_use':
            assert not e['is_error'] and len(e['output_preview'])==4096
    print(json.dumps(dict(decision='block',reason='pass'+'word='+'sample_value_123 '+'x'*1000)))
else:
    print(json.dumps(dict(decision='allow')))
"#;
    for phase in ["pre_tool_use", "post_tool_use", "before_finish"] {
        let mut args = register(phase, phase, script);
        args["runtime"] = json!("python3");
        args["self_test_cmd"] = json!("true");
        ws.register(args);
    }
    let mut ctx = ToolContext::new(&ws.0);
    ctx.allow_lifecycle_hooks = true;
    let secret = ["pass", "word", "=sample_value_123 "].concat();
    let text = format!("{secret}{}", "文".repeat(10000));
    let call = ToolCall {
        call_id: "id".into(),
        name: "write".into(),
        input: json!({"content":secret}),
    };
    let result = ToolResult {
        call_id: "id".into(),
        output: text.clone(),
        error: None,
        error_class: None,
        metadata: Default::default(),
    };
    for attempts in [
        evaluate_pre_tool_hooks(&ctx, 1, &call),
        evaluate_post_tool_hooks(&ctx, 2, &call, &result),
        evaluate_before_finish_hooks(&ctx, 3, &text),
    ] {
        assert_eq!(attempts.len(), 1);
        let reason = attempts[0]
            .output
            .as_ref()
            .expect("valid protocol")
            .reason
            .as_ref()
            .expect("reason");
        assert!(reason.contains("REDACTED"));
        assert!(!reason.contains("sample_value_123"));
        assert_eq!(reason.chars().count(), 512);
    }
}
