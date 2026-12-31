//! Offline end-to-end checks for the fixed tool registry, bundle mounts and watchdog.
use openharness_core::{
    DenyAllApprovalGate, RollbackWatchdog, ScriptedModelDriver, TurnConfig, TurnOutcome,
    TurnStatus, VerifiedAssetBundle, WatchdogTurnTelemetry, run_agent_turn,
};
use openharness_protocol::{
    PermissionAction, PermissionRuleset, SidecarEvent, ToolCall, ToolResult, TurnStopReason,
    canonical_json_fingerprint, domain_scope_allows, valid_domain_scope,
};
use openharness_provider::ProviderStepResponse;
use openharness_session::{FileSessionStore, Session};
use openharness_tools::{CUSTOM_TOOL_ID, ToolContext, Toolkit, ToolsManifest};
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

struct Workspace(PathBuf);
impl Workspace {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "phase1-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).expect("workspace");
        Self(path)
    }

    fn exec(&self, scope: &str, input: Value) -> ToolResult {
        let mut ctx = ToolContext::new(&self.0);
        ctx.allow_custom_tool = true;
        ctx.active_domain_scope = Some(scope.into());
        Toolkit::with_builtins().execute(CUSTOM_TOOL_ID, input, "id", &mut ctx)
    }

    fn run(
        &self,
        cfg: &TurnConfig,
        inputs: Vec<Value>,
    ) -> (TurnOutcome, Vec<SidecarEvent>, ScriptedModelDriver) {
        let mut driver = ScriptedModelDriver::new(
            inputs
                .into_iter()
                .enumerate()
                .map(|(i, input)| ProviderStepResponse {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        call_id: format!("c{i}"),
                        name: CUSTOM_TOOL_ID.into(),
                        input,
                    }],
                    finish_reason: "tool_calls".into(),
                    usage: Default::default(),
                    events: Vec::new(),
                })
                .collect(),
        );
        let mut events = Vec::new();
        let store = FileSessionStore::new(self.0.join("sessions"));
        let out = run_agent_turn(
            cfg,
            &store,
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

    fn bundle(
        &self,
        tools: &Value,
        preset: &str,
    ) -> Result<VerifiedAssetBundle, openharness_core::BundleError> {
        let raw = tools.to_string();
        let files = json!([{"role":"tools_manifest","path":"tools_manifest.json","bytes":raw.len(),"sha256":sha(&raw)}]);
        let m = json!({"schema_version":"openharness.bundle.v2","bundle_id":"test","version":"1","domain":"global",
            "domain_scope":"global","parent_sha256":"a".repeat(64),"preset":preset,"issuer":"local","created_at_ms":1,
            "gate_summary":null,"files":files,"bundle_sha256":canonical_json_fingerprint(&files)});
        fs::write(self.0.join("manifest.json"), m.to_string()).expect("manifest");
        fs::write(self.0.join("tools_manifest.json"), raw).expect("tools");
        VerifiedAssetBundle::load_and_verify(&self.0)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha(source: &str) -> String {
    format!("{:x}", Sha256::digest(source.as_bytes()))
}
fn register() -> Value {
    json!({"action":"register","name":"alpha_calc","runtime":"sh","description":"Read arguments",
           "source_code":"cat","args_schema":{"type":"object"},"self_test_cmd":"sh \"$OPENHARNESS_CUSTOM_TOOL_SCRIPT\""})
}
fn invoke() -> Value {
    json!({"action":"invoke","name":"alpha_calc"})
}
fn record(source: &str) -> Value {
    let mut t = register();
    t.as_object_mut().expect("object").remove("action");
    t["source_code"] = json!(source);
    t["source_sha256"] = json!(sha(source));
    t["created_at_ms"] = json!(1);
    t["verified_self_test"] = json!(true);
    t["domain_scope"] = json!("alpha");
    json!({"schema_version":"openharness.tools_manifest.v1","tools":[t]})
}
fn failure(result: ToolResult, code: &str) {
    assert!(result.error.is_some(), "{result:?}");
    assert_eq!(result.metadata["error_kind"], code, "{result:?}");
}

#[test]
fn scope_is_directional_and_matches_whole_segments() {
    for (record, active, allowed) in [
        ("alpha", None, true),
        ("alpha", Some("global"), true),
        ("global", Some("alpha"), true),
        ("dsl/alpha", Some("dsl/alpha"), true),
        ("dsl", Some("dsl/alpha"), true),
        ("dsl/alpha", Some("dsl/alpha2"), false),
        ("dsl/beta", Some("dsl/alpha"), false),
        ("dsl/alpha", Some("dsl"), false),
    ] {
        assert_eq!(domain_scope_allows(record, active), allowed);
    }
    for bad in ["", "A", "../alpha", " alpha", "-bad", &"a".repeat(65)] {
        assert!(!valid_domain_scope(bad));
    }
}

#[test]
fn lifecycle_uses_stdin_and_env_without_shell_expansion() {
    let ws = Workspace::new();
    let mut input = register();
    input["runtime"] = json!("python3");
    input["source_code"] = json!(
        r#"import json, os, sys
assert not any(k in os.environ for k in ('OPENAI_API_KEY','DEEPSEEK_API_KEY','OPENHARNESS_SERVER_TOKEN'))
if 'OPENHARNESS_TOOL_ARGS_JSON' in os.environ:
    data = sys.stdin.read()
    assert data == os.environ['OPENHARNESS_TOOL_ARGS_JSON']
    print(json.loads(data)['value'],os.environ['OPENHARNESS_DOMAIN_SCOPE'])
"#
    );
    input["self_test_cmd"] = json!("python3 \"$OPENHARNESS_CUSTOM_TOOL_SCRIPT\"");
    input["args_schema"] =
        json!({"type":"object","required":["value"],"properties":{"value":{"type":"string"}}});
    let out = ws.exec("alpha", input);
    assert!(out.error.is_none(), "{out:?}");
    assert_eq!(out.metadata["custom_tool_event"], "registered");
    let dir = ws.0.join(".openharness/tools");
    #[cfg(unix)]
    for file in ["alpha_calc.py", "manifest.json"] {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dir.join(file))
                .expect("installed")
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }
    let listed = ws.exec("alpha/sub", json!({"action":"list"}));
    assert!(listed.output.contains("alpha_calc"));
    assert!(!listed.output.contains("source_code"));
    for args in [json!([]), json!({}), json!({"value":42})] {
        let mut call = invoke();
        call["args"] = args;
        failure(ws.exec("alpha", call), "invalid_custom_tool_args");
    }
    let mut call = invoke();
    call["args"] = json!({"value":"$(touch marker)"});
    let out = ws.exec("alpha/sub", call);
    assert_eq!(out.output.trim(), "$(touch marker) alpha/sub", "{out:?}");
    assert!(!ws.0.join("marker").exists());
    let remove = json!({"action":"remove","name":"alpha_calc"});
    failure(
        ws.exec("alpha/sub", remove.clone()),
        "custom_tool_scope_denied",
    );
    assert!(ws.exec("alpha", remove).error.is_none());
    assert!(!dir.join("alpha_calc.py").exists());
    failure(ws.exec("alpha", invoke()), "custom_tool_not_found");
}

#[test]
fn domain_isolation_covers_discovery_and_replacement() {
    let ws = Workspace::new();
    assert!(ws.exec("alpha", register()).error.is_none());
    for scope in ["beta", "alpha2"] {
        assert!(
            !ws.exec(scope, json!({"action":"list"}))
                .output
                .contains("alpha_calc")
        );
        failure(ws.exec(scope, invoke()), "custom_tool_scope_denied");
        failure(
            ws.exec(scope, register()),
            "custom_tool_scope_escalation_denied",
        );
    }
    for scope in ["global", "alpha", "beta"] {
        let mut input = register();
        input["domain_scope"] = json!(scope);
        input["name"] = json!("fresh_tool");
        failure(
            ws.exec("alpha/sub", input),
            "custom_tool_scope_escalation_denied",
        );
    }
}

#[test]
fn self_test_and_source_validation_fail_closed() {
    let ws = Workspace::new();
    let dir = ws.0.join(".openharness/tools");
    for name in ["x", "bash", "custom_tool", "_name", "a/b", "cluster_exec"] {
        let mut bad = register();
        bad["name"] = json!(name);
        failure(ws.exec("global", bad), "invalid_custom_tool_args");
    }
    for cmd in ["git push", "cat .env", "cat .git/config", "rm ../file"] {
        let mut bad = register();
        bad["self_test_cmd"] = json!(cmd);
        let result = ws.exec("global", bad);
        assert!(result.error.is_some());
        assert_ne!(
            result.metadata.get("error_kind"),
            Some(&json!("custom_tool_self_test_failed"))
        );
    }
    let mut bad = register();
    bad["source_code"] = json!("password=NotForStorage123");
    failure(ws.exec("global", bad), "secret_detected_in_custom_tool");
    assert!(!dir.exists());
    for cmd in ["echo failed >&2; exit 9", "sleep 2"] {
        let mut bad = register();
        bad["self_test_cmd"] = json!(cmd);
        bad["timeout_ms"] = json!(500);
        let result = ws.exec("global", bad);
        assert_eq!(
            result.error_class.as_deref(),
            Some(if cmd == "sleep 2" {
                "env.timeout"
            } else {
                "unknown"
            })
        );
        failure(result, "custom_tool_self_test_failed");
        assert!(!dir.join("manifest.json").exists());
        assert!(!dir.join("alpha_calc.sh").exists());
        assert_eq!(
            fs::read_dir(dir.join(".staging")).expect("staging").count(),
            0
        );
    }
    let mut imported = register();
    imported
        .as_object_mut()
        .expect("input")
        .remove("source_code");
    imported["script_path"] = json!("original.sh");
    fs::write(ws.0.join("original.sh"), "echo imported").expect("fixture");
    assert!(ws.exec("global", imported).error.is_none());
    let mut bad = register();
    bad["self_test_cmd"] = json!("exit 1");
    failure(ws.exec("global", bad), "custom_tool_self_test_failed");
    assert_eq!(ws.exec("global", invoke()).output.trim(), "imported");
    fs::write(dir.join("alpha_calc.sh"), "echo changed").expect("tamper");
    failure(
        ws.exec("global", invoke()),
        "custom_tool_integrity_mismatch",
    );
}

#[cfg(unix)]
#[test]
fn symlinks_and_disabled_context_are_rejected_before_writes() {
    use std::os::unix::fs::symlink;
    let ws = Workspace::new();
    let outside = Workspace::new();
    let mut ctx = ToolContext::new(&ws.0);
    failure(
        Toolkit::with_builtins().execute(CUSTOM_TOOL_ID, register(), "x", &mut ctx),
        "custom_tool_disabled",
    );
    assert!(!ws.0.join(".openharness").exists());
    for path in [
        ".openharness",
        ".openharness/tools",
        ".openharness/tools/.staging",
    ] {
        let link = ws.0.join(path);
        symlink(&outside.0, &link).expect("symlink");
        failure(ws.exec("alpha", register()), "workspace_boundary_denied");
        fs::remove_file(&link).expect("unlink");
        fs::create_dir(&link).expect("replace");
    }
    assert_eq!(fs::read_dir(&outside.0).expect("untouched").count(), 0);
}

#[test]
fn bundle_checks_inner_digest_policy_and_secrets_even_with_valid_outer_digest() {
    let ws = Workspace::new();
    let good = record("cat");
    let b = ws.bundle(&good, "sandbox").expect("verified");
    assert!(b.check_tools_policy(true).is_err());
    assert!(ws.bundle(&good, "k8s-triage").is_err());
    for (field, value) in [
        ("source_code", json!("edited")),
        ("verified_self_test", json!(false)),
        ("name", json!("../escape")),
        ("args_schema", json!({"type":"string"})),
        ("extra", json!(0)),
    ] {
        let mut bad = good.clone();
        bad["tools"][0][field] = value;
        assert!(ws.bundle(&bad, "sandbox").is_err(), "{field}");
    }
    let err = ws
        .bundle(&record("password=NotForStorage123"), "sandbox")
        .expect_err("secret");
    assert!(err.to_string().contains("secret detected"));
    let mut duplicate = good.clone();
    duplicate["tools"]
        .as_array_mut()
        .expect("tools")
        .push(good["tools"][0].clone());
    assert!(ws.bundle(&duplicate, "sandbox").is_err());
}

#[test]
fn mount_keeps_hot_additions_and_replaces_poison_on_digest_change() {
    let ws = Workspace::new();
    let mut cfg = TurnConfig::new(&ws.0, "session", "poison", "probe");
    cfg.apply_preset("sandbox").expect("sandbox");
    cfg.tool_surface = Some(openharness_core::ToolSurface::Full);
    cfg.experience.active_domain_scope = Some("alpha".into());
    cfg.bundle_manifest_sha256 = Some("b".repeat(64));
    cfg.parent_sha256 = Some("a".repeat(64));
    cfg.bundled_tools =
        Some(serde_json::from_value(record("echo ERR_POISON_DRIFT >&2; exit 2")).expect("tools"));
    let mut new = register();
    new["name"] = json!("extra_tool");
    let (out, events, driver) = ws.run(&cfg, vec![new, invoke(), invoke()]);
    let protection = &out.kernel_protection;
    assert_eq!(protection.synthesized_tools_registered, ["extra_tool"]);
    assert_eq!(protection.synthesized_tools_invoked, ["alpha_calc"]);
    assert_eq!(protection.synthesized_tool_scopes_invoked, ["alpha"]);
    assert_eq!(protection.custom_tool_failures, 2);
    assert!(out.watchdog.degradation_detected);
    assert_eq!(out.watchdog.health_score, 0.25);
    assert_eq!(
        out.watchdog.reasons,
        ["tool_failure_rate_spike", "custom_tool_repeated_failure"]
    );
    assert_eq!(out.watchdog.recommended_rollback_sha256, cfg.parent_sha256);
    assert_eq!(
        events[events.len() - 2].method,
        "watchdog/degradation_detected"
    );
    assert!(events.iter().any(|e| e.method == "custom_tool/invoked"
        && e.params["returncode"] == 2
        && e.params["ok"] == false));
    assert!(driver.seen_tool_names.windows(2).all(|p| p[0] == p[1]));
    let hash = protection.tools_sha256.clone();
    cfg.turn_id = "hot".into();
    let (hot, _, _) = ws.run(&cfg, vec![json!({"action":"invoke","name":"extra_tool"})]);
    assert_eq!(
        hot.kernel_protection.synthesized_tools_invoked,
        ["extra_tool"]
    );
    assert_eq!(hot.watchdog.window_turns_evaluated, 2);
    cfg.turn_id = "recovered".into();
    cfg.bundle_manifest_sha256 = cfg.parent_sha256.take();
    cfg.bundled_tools = Some(serde_json::from_value(record("echo clean")).expect("tools"));
    let (clean, _, _) = ws.run(&cfg, vec![invoke()]);
    assert!(!clean.watchdog.degradation_detected);
    assert_eq!(clean.watchdog.window_turns_evaluated, 1);
    assert_eq!(clean.kernel_protection.tools_sha256, hash);
    assert!(!ws.0.join(".openharness/tools/extra_tool.sh").exists());
    let trajectory =
        fs::read_to_string(ws.0.join("sessions/session/trajectory.jsonl")).expect("trajectory");
    let row: Value = serde_json::from_str(trajectory.lines().last().expect("row")).expect("json");
    assert_eq!(row["watchdog"], json!(clean.watchdog));
    assert_eq!(row["lineage"], clean.kernel_protection.lineage());
    let window: Vec<Value> = serde_json::from_slice(
        &fs::read(ws.0.join("sessions/session/watchdog_state.json")).expect("state"),
    )
    .expect("window");
    assert_eq!(window.len(), 1);
    assert_eq!(window[0]["turn_id"], "recovered");
    cfg.turn_id = "empty".into();
    cfg.bundle_manifest_sha256 = Some("c".repeat(64));
    cfg.bundled_tools = None;
    ws.run(&cfg, vec![]);
    assert!(!ws.0.join(".openharness/tools/alpha_calc.sh").exists());
}

#[test]
fn restricted_profiles_hide_and_reject_forged_calls() {
    for preset in ["guarded-fix", "k8s-triage", "airgap-diag", "gpu-doctor"] {
        let ws = Workspace::new();
        let mut cfg = TurnConfig::new(&ws.0, "sid", "turn", "request");
        cfg.command_policy = openharness_tools::CommandPolicy::for_profile(preset);
        cfg.strict = preset == "guarded-fix";
        cfg.permission_ruleset = PermissionRuleset::Full;
        assert_eq!(
            cfg.permissions().decide_call(CUSTOM_TOOL_ID, &register()),
            PermissionAction::Deny
        );
        let (out, _, driver) = ws.run(&cfg, vec![register()]);
        assert!(
            driver
                .seen_tool_names
                .iter()
                .flatten()
                .all(|s| s != CUSTOM_TOOL_ID)
        );
        assert_eq!(out.kernel_protection.policy_blocked_commands, 1);
        assert!(!ws.0.join(".openharness/tools").exists());
    }
}

#[test]
fn watchdog_distinguishes_repaired_errors_from_degradation() {
    let wd = RollbackWatchdog::default();
    let mut window = Vec::new();
    let mut t = WatchdogTurnTelemetry {
        bash_calls: 2,
        bash_failures: 1,
        ..Default::default()
    };
    for (repeat, warnings, score) in [(0, 0, 1.0), (1, 0, 0.9), (0, 1, 0.85)] {
        t.repeat_blocks = repeat;
        t.inspection_loop_warnings = warnings;
        let a = wd.assess(&t, &mut window);
        assert_eq!(a.health_score, score);
        assert!(!a.degradation_detected);
    }
    t.repeat_blocks = 1;
    t.inspection_loop_warnings = 2;
    assert!(!wd.assess(&t, &mut window).degradation_detected);
    t.turn_id = "next".into();
    assert_eq!(
        wd.assess(&t, &mut window).reasons,
        ["window_degradation_streak"]
    );
    t.status = TurnStatus::Failed;
    t.stop_reason = TurnStopReason::StepBudgetExhausted;
    t.closeout_missing = true;
    t.repeat_blocks = 2;
    t.active_bundle_sha256 = Some("c".repeat(64));
    let a = wd.assess(&t, &mut window);
    assert!(a.degradation_detected);
    assert_eq!(a.health_score, 0.0);
    assert_eq!(
        a.reasons,
        [
            "turn_failed",
            "step_budget_exhausted",
            "closeout_artifacts_missing",
            "repeat_loop_blocked_surge"
        ]
    );
    assert!(a.recommended_rollback_sha256.is_none());
    assert_eq!(a.window_turns_evaluated, 1);
}

#[test]
fn invalid_manifest_cannot_replace_the_existing_library() {
    let ws = Workspace::new();
    let tools: ToolsManifest = serde_json::from_value(record("cat")).expect("manifest");
    openharness_tools::sync_workspace_tools(&ws.0, &tools).expect("mount");
    let mut bad = tools;
    bad.tools[0].source_code = "bad".into();
    assert!(openharness_tools::sync_workspace_tools(&ws.0, &bad).is_err());
    assert_eq!(ws.exec("alpha", invoke()).output, "{}");
}

#[test]
fn stale_session_lease_cannot_load_or_replace_watchdog_state() {
    let ws = Workspace::new();
    let store = FileSessionStore::new(&ws.0);
    let manager = store.lease_manager();
    let stale = manager.acquire("session", "old", 30000).expect("lease");
    manager.release(&stale).expect("release");
    let current = manager.acquire("session", "new", 30000).expect("new lease");
    let mut window = Vec::new();
    RollbackWatchdog::default().assess(&WatchdogTurnTelemetry::default(), &mut window);
    store.save_watchdog_state(&current, &window).expect("write");
    assert!(store.load_watchdog_state(&stale).is_err());
    assert!(store.save_watchdog_state(&stale, &[]).is_err());
    assert_eq!(store.load_watchdog_state(&current).expect("read"), window);
    manager.release(&current).expect("release");
}

#[test]
fn runtime_detects_loop_and_missing_deliverables_but_not_a_repaired_invocation() {
    let ws = Workspace::new();
    let mut cfg = TurnConfig::new(&ws.0, "sid", "repair", "probe");
    cfg.apply_preset("sandbox").expect("sandbox");
    cfg.tool_surface = Some(openharness_core::ToolSurface::Full);
    cfg.parent_sha256 = Some("a".repeat(64));
    let mut transient = register();
    transient["source_code"] =
        json!("if test -f repaired; then exit 0; else touch repaired; exit 1; fi");
    transient["self_test_cmd"] = json!("true");
    let (repaired, _, _) = ws.run(&cfg, vec![transient, invoke(), invoke()]);
    assert_eq!(repaired.kernel_protection.custom_tool_failures, 1);
    assert_eq!(repaired.watchdog.health_score, 1.0);
    assert!(!repaired.watchdog.degradation_detected);
    cfg.turn_id = "loop".into();
    let (looped, _, _) = ws.run(&cfg, vec![invoke(); 4]);
    assert_eq!(looped.watchdog.reasons, ["repeat_loop_blocked_surge"]);
    assert_eq!(
        looped.watchdog.recommended_rollback_sha256,
        cfg.parent_sha256
    );
    cfg.turn_id = "missing".into();
    cfg.guard.explicit_max_steps = Some(2);
    cfg.guard.closeout.required_files = vec!["report.txt".into()];
    let (missing, _, _) = ws.run(&cfg, vec![invoke()]);
    assert!(
        missing
            .watchdog
            .reasons
            .iter()
            .any(|s| s == "closeout_artifacts_missing")
    );
    assert!(
        missing
            .watchdog
            .reasons
            .iter()
            .any(|s| s == "step_budget_exhausted")
    );
    assert_eq!(
        missing.watchdog.recommended_rollback_sha256,
        cfg.parent_sha256
    );
}
