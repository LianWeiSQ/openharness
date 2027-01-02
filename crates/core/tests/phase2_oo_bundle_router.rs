//! Verified fixtures and a real, deterministic multi-turn workspace with no network.
use openharness_core::{
    BundleError, BundleLibrary, DenyAllApprovalGate, QuarantineLedger, ScriptedModelDriver,
    TurnConfig, TurnOutcome, VerifiedAssetBundle, run_agent_turn,
};
use openharness_protocol::{
    BundleRouteReason::*, SidecarEvent, TurnStopReason, canonical_json_fingerprint,
    is_scope_refinement,
};
use openharness_provider::ProviderStepResponse;
use openharness_session::{FileSessionStore, Session};
use openharness_tools::Toolkit;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

fn write(path: &Path, data: &str) {
    fs::write(path, data).expect("write fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).expect("fixture mode");
    }
}

fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s))
}

fn script(name: &str, scope: &str, source: &str) -> Value {
    json!({"name":name,"domain_scope":scope,"runtime":"sh","description":"fixture",
        "self_test_cmd":"true","source_code":source,"source_sha256":digest(source),
        "verified_self_test":true,"created_at_ms":1})
}
fn tool(scope: &str) -> Value {
    let mut record = script("helper", scope, &format!("echo {scope}"));
    record["args_schema"] = json!({"type":"object"});
    record
}
fn hook(name: &str, priority: u32, block: bool) -> Value {
    let source = if block {
        r#"echo '{"decision":"block","reason":"veto"}'"#
    } else {
        r#"echo '{"decision":"allow"}'"#
    };
    let mut record = script(name, "global", source);
    record["phase"] = json!("before_finish");
    record["priority"] = json!(priority);
    record["timeout_ms"] = json!(5000);
    record
}

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "oo-library-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).expect("root");
        fs::create_dir(root.join("lib")).expect("lib");
        fs::create_dir(root.join("sessions")).expect("sessions");
        Self(root)
    }
    fn lib(&self) -> PathBuf {
        self.0.join("lib")
    }
    fn load(&self) -> Result<BundleLibrary, BundleError> {
        BundleLibrary::load_and_verify(&self.lib(), false)
    }
    fn node(&self, id: &str, scope: &str, parent: Option<&str>, spec: Value) -> String {
        let dir = self.lib().join(id);
        fs::create_dir_all(&dir).expect("node");
        let mut files = Vec::new();
        let mut file = |role: &str, path: &str, data: String| {
            write(&dir.join(path), &data);
            files.push(json!({"role":role,"path":path,"bytes":data.len(),"sha256":digest(&data)}));
        };
        let preset = spec["preset"].as_str().unwrap_or("sandbox");
        let policy = spec["policy"].as_str().unwrap_or_default();
        file(
            "policy",
            "policy.toml",
            format!("# {id}\npreset='{preset}'\n{policy}"),
        );
        if let Some(mut route) = spec.get("route").cloned() {
            route["schema_version"] = json!("openharness.routing_manifest.v1");
            file(
                "routing_manifest",
                "routing_manifest.json",
                route.to_string(),
            );
        }
        if let Some(tools) = spec.get("tools") {
            file(
                "tools_manifest",
                "tools_manifest.json",
                json!({"schema_version":"openharness.tools_manifest.v1","tools":tools}).to_string(),
            );
        }
        if let Some(hooks) = spec.get("hooks") {
            file(
                "hooks_manifest",
                "hooks_manifest.json",
                json!({"schema_version":"openharness.hooks_manifest.v1","hooks":hooks}).to_string(),
            );
        }
        if let Some(records) = spec["experiences"].as_array() {
            file(
                "experiences",
                "experiences.jsonl",
                records
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        let sha = canonical_json_fingerprint(&json!(files));
        write(&dir.join("manifest.json"),&json!({"schema_version":"openharness.bundle.v2","bundle_id":id,
            "domain":"test","domain_scope":scope,"version":"1","created_at_ms":1,"issuer":"fixture",
            "gate_summary":null,"parent_sha256":parent,"preset":preset,"bundle_sha256":sha,"files":files}).to_string());
        sha
    }
    fn edit(&self, id: &str, key: &str, value: Value) {
        let path = self.lib().join(id).join("manifest.json");
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(&path).expect("read")).expect("outer");
        manifest[key] = value;
        write(&path, &manifest.to_string());
    }
    fn run(&self, lib: &BundleLibrary, id: &str, prompt: &str) -> (TurnOutcome, Vec<SidecarEvent>) {
        let sessions = self.0.join("sessions");
        let mut cfg = TurnConfig::new(&self.0, id, id, prompt);
        cfg.apply_preset("sandbox").expect("sandbox");
        if let Some(policy) = lib
            .prepare_turn(&mut cfg, &sessions, None)
            .expect("prepare")
        {
            policy.apply(&mut cfg);
        }
        let mut driver = ScriptedModelDriver::new(
            (0..3)
                .map(|_| ProviderStepResponse {
                    text: "done".into(),
                    tool_calls: vec![],
                    finish_reason: "stop".into(),
                    usage: Default::default(),
                    events: vec![],
                })
                .collect(),
        );
        let mut events = vec![];
        let out = run_agent_turn(
            &cfg,
            &FileSessionStore::new(&sessions),
            &mut Session::new(id, &self.0),
            cfg.permissions(),
            &Toolkit::with_builtins(),
            &mut driver,
            &mut DenyAllApprovalGate,
            &std::sync::Arc::new(AtomicBool::new(false)),
            &mut |e| events.push(e),
        )
        .expect("turn");
        (out, events)
    }
}

#[test]
fn effective_assets_replace_remove_and_reintroduce_in_stable_order() {
    let f = Fixture::new();
    let base=f.node("base","global",None,json!({
        "tools":[tool("global")],"hooks":[hook("first",15,false),hook("second",20,false)],
        "experiences":[{"exp_id":"z","strategy":"remove"},{"exp_id":"a","strategy":"old"},
            {"exp_id":"retired","strategy":"must not reappear"}],
        "policy":"[experience]\ntop_k=3\n[runtime]\nmax_steps=11\nmax_before_finish_vetoes_per_turn=2"
    }));
    let parent = f.node(
        "child",
        "domain",
        Some(&base),
        json!({
            "tools":[tool("domain")],"hooks":[hook("second",10,false),hook("early",10,false)],
            "experiences":[{"exp_id":"a","strategy":"updated","domain_scope":"domain"},
                {"exp_id":"retired","strategy":"removed","status":"deprecated"}],
            "route":{"disabled_inherited_experiences":["z"]},"policy":"[runtime]\nmax_steps=9"
        }),
    );
    let leaf = f.node(
        "leaf",
        "domain/a",
        Some(&parent),
        json!({
            "route":{"disabled_inherited_tools":["helper"],"disabled_inherited_hooks":["first"]}
        }),
    );
    f.node(
        "more",
        "domain/a",
        Some(&leaf),
        json!({"tools":[tool("domain/a")]}),
    );
    f.node(
        "reset",
        "domain",
        Some(&parent),
        json!({"route":{"inherit_from_parent":false}}),
    );
    let lib = f.load().expect("tree");
    let child = lib.resolve(&parent).expect("child");
    assert_eq!(child.hook_names(), ["early", "second", "first"]);
    assert_eq!(
        child.tools_manifest.as_ref().expect("tools").tools[0].source_code,
        "echo domain"
    );
    let resolved = lib.resolve("leaf").expect("leaf");
    assert_eq!(resolved.inheritance_chain_sha256s, [base, parent, leaf]);
    assert_eq!(resolved.inheritance_chain_ids, ["base", "child", "leaf"]);
    assert!(resolved.tool_names().is_empty());
    assert_eq!(resolved.hook_names(), ["early", "second"]);
    assert_eq!(resolved.disabled_tool_names, ["helper"]);
    assert_eq!(resolved.disabled_hook_names, ["first"]);
    assert_eq!(
        resolved.experience_config.active_domain_scope.as_deref(),
        Some("domain/a")
    );
    assert_eq!(resolved.experience_config.top_k, 3);
    assert_eq!(resolved.experience_bank.records().len(), 1);
    let exp = resolved.experience_bank.records().next().expect("card");
    assert_eq!(exp.strategy, "updated");
    assert_eq!(exp.domain_scope.as_deref(), Some("domain"));
    let more = lib.resolve("more").expect("more");
    assert_eq!(more.tool_names(), ["helper"]);
    assert!(more.disabled_tool_names.is_empty());
    let reset = lib.resolve("reset").expect("reset");
    assert!(reset.tool_names().is_empty() && reset.hook_names().is_empty());
    assert_eq!(reset.experience_bank.records().len(), 0);
    let policy = reset.runtime_policy.as_ref().expect("runtime");
    assert_eq!(
        (policy.max_steps, policy.max_before_finish_vetoes_per_turn),
        (Some(9), Some(2))
    );
    assert_eq!(
        resolved.effective_sha256,
        f.load()
            .expect("reload")
            .resolve("leaf")
            .expect("leaf")
            .effective_sha256
    );
    assert!(BundleLibrary::load_and_verify(&f.lib(), true).is_err());
}

#[test]
fn all_edges_must_be_verified_even_when_asset_inheritance_is_off() {
    let f = Fixture::new();
    let root = f.node("base", "global", None, json!({}));
    let a = f.node("a", "ops/cluster", Some(&root), json!({}));
    let b = f.node(
        "b",
        "ops/cluster/sub",
        Some(&a),
        json!({"route":{"inherit_from_parent":false}}),
    );
    for scope in ["global", "ops", "ops/cluster2", "ops/other"] {
        assert!(!is_scope_refinement("ops/cluster", scope));
        f.edit("b", "domain_scope", json!(scope));
        assert!(matches!(
            f.load(),
            Err(BundleError::InvalidInheritanceScope { .. })
        ));
    }
    f.edit("b", "domain_scope", json!("ops/cluster"));
    f.edit("b", "parent_sha256", json!("f".repeat(64)));
    assert!(matches!(
        f.load(),
        Err(BundleError::MissingParentBundle { .. })
    ));
    VerifiedAssetBundle::load_and_verify(&f.lib().join("b")).expect("standalone");
    f.edit("b", "parent_sha256", json!(a));
    f.edit("a", "parent_sha256", json!(b));
    assert!(matches!(f.load(), Err(BundleError::InheritanceCycle(_))));
    f.edit("a", "parent_sha256", json!(root));
    let mut previous = b;
    for depth in 3..=8 {
        previous = f.node(
            &format!("level-{depth}"),
            "ops/cluster",
            Some(&previous),
            json!({}),
        );
    }
    f.load().expect("eight");
    f.node("deep", "ops/cluster", Some(&previous), json!({}));
    assert!(matches!(
        f.load(),
        Err(BundleError::InheritanceDepthExceeded { max: 8, actual: 9 })
    ));
}

#[test]
fn library_layout_and_ancestor_hash_are_checked_before_routing() {
    let f = Fixture::new();
    assert!(matches!(f.load(), Err(BundleError::InvalidLibrary(_))));
    let base = f.node("base", "global", None, json!({}));
    f.node("other", "global", None, json!({}));
    assert!(matches!(f.load(), Err(BundleError::InvalidLibrary(_))));
    f.edit("other", "parent_sha256", json!(base));
    f.edit("other", "bundle_id", json!("base"));
    assert!(matches!(f.load(), Err(BundleError::InvalidLibrary(_))));
    f.edit("other", "bundle_id", json!("other"));
    write(&f.lib().join("extra"), "noise");
    assert!(matches!(f.load(), Err(BundleError::InvalidLibrary(_))));
    fs::remove_file(f.lib().join("extra")).expect("remove");
    #[cfg(unix)]
    {
        let alias = f.lib().join("alias");
        std::os::unix::fs::symlink(f.lib().join("other"), &alias).expect("alias");
        assert!(matches!(f.load(), Err(BundleError::InvalidLibrary(_))));
        fs::remove_file(alias).expect("remove");
    }
    write(&f.lib().join("base/policy.toml"), "changed");
    assert!(matches!(
        f.load(),
        Err(BundleError::ChecksumMismatch { .. })
    ));
}

#[test]
fn permissions_shell_and_explicit_runtime_budgets_cannot_be_widened() {
    for (parent, child) in [
        (
            json!({"preset":"repo-doctor"}),
            json!({"preset":"guarded-fix"}),
        ),
        (json!({"preset":"guarded-fix"}), json!({"preset":"sandbox"})),
        (
            json!({"policy":"[runtime]\nmax_steps=5"}),
            json!({"policy":"[runtime]\nmax_steps=6"}),
        ),
        (
            json!({"policy":"[runtime]\nmax_before_finish_vetoes_per_turn=1"}),
            json!({"policy":"[runtime]\nmax_before_finish_vetoes_per_turn=3"}),
        ),
        (
            json!({"policy":"[command_policy]\nstrict_disable_shell=true"}),
            json!({"policy":"[command_policy]\nstrict_disable_shell=false"}),
        ),
        (
            json!({"policy":"[command_policy]\ndefault_timeout_ms=1000"}),
            json!({"policy":"[command_policy]\ndefault_timeout_ms=2000"}),
        ),
    ] {
        let f = Fixture::new();
        let base = f.node("base", "global", None, parent.clone());
        let mid = f.node("mid", "ops", Some(&base), parent);
        let mut child = child;
        child["route"] = json!({"inherit_from_parent":false});
        f.node("child", "ops", Some(&mid), child);
        assert!(matches!(
            f.load(),
            Err(BundleError::PolicyEscalationForbidden(_))
        ));
    }
    for preset in ["k8s-triage", "gpu-doctor", "airgap-diag"] {
        let f = Fixture::new();
        let base = f.node("base", "global", None, json!({"policy":format!("[command_policy]\nprofile='{preset}'\nstrict_disable_shell=true")}));
        f.node("child", "ops", Some(&base), json!({"preset":"repo-doctor"}));
        assert!(matches!(
            f.load(),
            Err(BundleError::PolicyEscalationForbidden(_))
        ));
    }
    let f = Fixture::new();
    let base = f.node(
        "base",
        "global",
        None,
        json!({"policy":"[command_policy]\ndefault_timeout_ms=2500"}),
    );
    f.node(
        "child",
        "ops",
        Some(&base),
        json!({"policy":"[command_policy]\ndefault_timeout_ms=1500\ndisabled_tools=['write']"}),
    );
    f.load().expect("narrower subset");
}

#[test]
fn bad_records_and_tombstone_conflicts_fail_closed() {
    let f = Fixture::new();
    let base = f.node("base", "global", None, json!({}));
    for spec in [
        json!({"tools":[tool("beta")]}),
        json!({"tools":[tool("alpha")],"route":{"disabled_inherited_tools":["helper"]}}),
        json!({"hooks":[hook("guard",1,false)],"route":{"disabled_inherited_hooks":["guard"]}}),
        json!({"experiences":[{"exp_id":"x","strategy":"use"}],"route":{"disabled_inherited_experiences":["x"]}}),
        json!({"policy":"[runtime]\nmax_steps=257"}),
        json!({"policy":"[runtime]\nmax_before_finish_vetoes_per_turn=0"}),
    ] {
        f.node("child", "alpha", Some(&base), spec);
        assert!(f.load().is_err());
    }
}

#[test]
fn bounded_signals_quantize_and_gate_before_probing() {
    let f = Fixture::new();
    let base = f.node("base", "global", None, json!({}));
    f.node("child","alpha",Some(&base),json!({"route":{
        "min_score":10.625,
        "prompt_signals":{"domain_scope_hints":["alpha"],"any_keywords":["Beta","beta","absent"],
            "all_keywords":["go"],"exclude_keywords":["stop"],"regex_patterns":["v[0-9]+"]},
        "workspace_probes":[{"kind":"file_exists","path":"task.json"},
            {"kind":"json_key_equals","path":"task.json","json_key":"type","expected":4,"weight":0.1254},
            {"kind":"dir_exists","path":"sessions"},{"kind":"file_contains","path":"task.json","substring":"type"}]
    }}));
    write(&f.0.join("task.json"), r#"{"type":4}"#);
    let lib = f.load().expect("lib");
    let route = |prompt: &str, hint: Option<&str>| {
        lib.route(&f.0, prompt, hint, &BTreeSet::new())
            .expect("route")
    };
    let yes = route("GO beta v2", Some("alpha/sub"));
    assert_eq!(yes.trace.route_reason, MatchedSubclass);
    assert_eq!(yes.trace.score, 10.625);
    assert_eq!(yes.candidates[0].score_millis, 10625);
    for prompt in ["beta v2", "GO beta v2 STOP"] {
        let excluded = route(prompt, Some("alpha"));
        assert!(excluded.candidates[0].disqualified);
        assert_eq!(excluded.candidates[0].score_millis, 0);
        assert_eq!(excluded.trace.route_reason, OodFallbackToBase);
        assert!(excluded.trace.ood_fallback_to_base);
    }
    assert_eq!(
        route("go beta v2", Some("global"))
            .trace
            .routed_bundle_sha256,
        base
    );
}

#[test]
fn probes_do_not_disclose_credentials_escaped_files_or_unbounded_content() {
    let f = Fixture::new();
    let base = f.node("base", "global", None, json!({}));
    fs::create_dir(f.0.join(".git")).expect("git");
    let mut probes = vec![];
    for name in [".env", "kubeconfig", "id_rsa", ".git/credentials"] {
        write(&f.0.join(name), "fixture");
        probes.push(json!({"kind":"file_exists","path":name}));
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(f.0.parent().expect("parent"), f.0.join("escape"))
            .expect("symlink");
        probes.push(json!({"kind":"dir_exists","path":"escape"}));
    }
    let large = format!("{}{}end", r#"{"k":1}"#, " ".repeat(16 * 1024));
    write(&f.0.join("long"), &large);
    probes.push(json!({"kind":"file_contains","path":"long","substring":"end"}));
    probes.push(json!({"kind":"json_key_equals","path":"long","json_key":"k","expected":1}));
    f.node(
        "child",
        "alpha",
        Some(&base),
        json!({"route":{"workspace_probes":probes}}),
    );
    let lib = f.load().expect("lib");
    let result = lib
        .route(&f.0, "test", None, &BTreeSet::new())
        .expect("route");
    assert_eq!(result.candidates[0].score_millis, 0);
    assert_eq!(result.trace.route_reason, OodFallbackToBase);
}

#[test]
fn routing_manifests_are_bounded_secret_free_and_v2_only() {
    let f = Fixture::new();
    let base = f.node("base", "global", None, json!({}));
    for route in [
        json!({"min_score":0}),
        json!({"priority":1001}),
        json!({"unknown":1}),
        json!({"prompt_signals":{"regex_patterns":["(?=a)"]}}),
        json!({"prompt_signals":{"regex_patterns":[r"(a)\1"]}}),
        json!({"prompt_signals":{"any_keywords":vec!["x";33]}}),
        json!({"workspace_probes":[{"kind":"file_exists","path":"a/b/c/d/e"}]}),
        json!({"workspace_probes":[{"kind":"file_contains","path":"../task","substring":"x"}]}),
        json!({"workspace_probes":[{"kind":"file_exists","path":"task","weight":11}]}),
        json!({"workspace_probes":[{"kind":"json_key_equals","path":"task","json_key":"k","expected":null}]}),
    ] {
        f.node("child", "alpha", Some(&base), json!({"route":route}));
        assert!(matches!(f.load(), Err(BundleError::InvalidManifest(_))));
    }
    f.node(
        "child",
        "alpha",
        Some(&base),
        json!({"route":{"prompt_signals":{"any_keywords":["password=fixture_example"]}}}),
    );
    assert_eq!(
        f.load().expect_err("secret"),
        BundleError::InvalidManifest("secret detected in routing_manifest.json".into())
    );
    f.node("child", "alpha", Some(&base), json!({"route":{}}));
    f.edit("child", "schema_version", json!("openharness.bundle.v1"));
    assert!(VerifiedAssetBundle::load_and_verify(&f.lib().join("child")).is_err());
}

#[test]
fn deterministic_ranking_filters_only_eligible_descendants_in_order() {
    let f = Fixture::new();
    let base = f.node("base", "global", None, json!({"route":{"min_score":0}}));
    let spec =
        |priority| json!({"route":{"priority":priority,"prompt_signals":{"any_keywords":["job"]}}});
    let first = f.node("a", "a", Some(&base), spec(20));
    let second = f.node("b", "b", Some(&base), spec(20));
    let high = f.node("c", "c", Some(&base), spec(300));
    let deep = f.node("deep", "c/sub", Some(&high), spec(1));
    let lib = f.load().expect("lib");
    let route = |skipped| lib.route(&f.0, "job", None, &skipped).expect("route").trace;
    assert_eq!(route(BTreeSet::new()).routed_bundle_sha256, deep);
    let parent = route(BTreeSet::from([deep.clone()]));
    assert_eq!(parent.routed_bundle_sha256, high);
    assert_eq!(parent.route_reason, QuarantineFallbackToAncestor);
    let sibling = route(BTreeSet::from([high.clone()]));
    assert_eq!(
        sibling.routed_bundle_sha256,
        *std::cmp::min(&first, &second)
    );
    assert_eq!(sibling.quarantined_skipped_sha256s, [deep, high.clone()]);
    assert_eq!(sibling.route_reason, MatchedSubclass);
    let fallback = route(BTreeSet::from([first, second, high]));
    assert_eq!(fallback.route_reason, QuarantineFallbackToBase);
    assert!(!fallback.ood_fallback_to_base);
    assert_eq!(fallback.routed_bundle_sha256, base);
}

#[cfg(unix)]
#[test]
fn all_three_manifest_modes_and_ledger_symlinks_fail_safely() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let f = Fixture::new();
    f.node(
        "base",
        "global",
        None,
        json!({"route":{},"tools":[],"hooks":[]}),
    );
    for name in ["tools", "hooks", "routing"] {
        let path = f.lib().join(format!("base/{name}_manifest.json"));
        for mode in [
            0o600, 0o640, 0o664, 0o444, 0o666, 0o662, 0o1644, 0o2644, 0o4644, 0o755, 0o644,
        ] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod");
            let actual_mode = fs::metadata(&path)
                .expect("stat manifest")
                .permissions()
                .mode()
                & 0o7777;
            // chmod can silently clear S_ISGID when the file inherits a group
            // the test user does not belong to, as in macOS /tmp.
            if mode == 0o2644 && actual_mode != mode {
                continue;
            }
            assert_eq!(
                actual_mode, mode,
                "{name} manifest requested {mode:#o}, got {actual_mode:#o}"
            );
            let result = f.load();
            if mode & 0o111 != 0 {
                assert!(matches!(
                    result,
                    Err(BundleError::ExecutableFileForbidden(_))
                ));
            } else if mode & 0o7002 != 0 {
                assert!(matches!(result, Err(BundleError::InvalidManifest(_))));
            } else {
                result.expect("portable mode");
            }
        }
    }
    let root = f.0.join("sessions");
    for suffix in ["lock", "json"] {
        let path = root.join(format!(".bundle_router_quarantine.{suffix}"));
        symlink(f.lib().join("base/manifest.json"), &path).expect("symlink");
        assert!(QuarantineLedger::quarantined(&root).is_err());
        fs::remove_file(path).expect("unlink");
    }
}

#[test]
fn fresh_workspace_records_explicit_tool_tombstones_without_mounting_empty_hooks() {
    let f = Fixture::new();
    let base = f.node("base", "global", None, json!({"tools":[tool("global")]}));
    let sha = f.node(
        "child",
        "a",
        Some(&base),
        json!({"route":{
            "disabled_inherited_tools":["helper"], "prompt_signals":{"any_keywords":["alpha"]}
        }}),
    );
    f.run(&f.load().expect("library"), "first", "alpha");
    let tools = f.0.join(".openharness/tools");
    let manifest: Value =
        serde_json::from_slice(&fs::read(tools.join("manifest.json")).expect("tools"))
            .expect("json");
    assert_eq!(manifest["tools"], json!([]));
    assert_eq!(
        fs::read_to_string(tools.join(".bundle_sha256")).expect("marker"),
        sha
    );
    assert!(!f.0.join(".openharness/hooks").exists());
}

#[test]
fn watchdog_persists_quarantine_switches_workspaces_and_never_quarantines_base() {
    let f = Fixture::new();
    let base = f.node(
        "base",
        "global",
        None,
        json!({"tools":[tool("global")],"hooks":[hook("guard",15,true)]}),
    );
    let alpha = f.node(
        "alpha",
        "a",
        Some(&base),
        json!({"tools":[tool("a")],"hooks":[hook("guard",15,false)],
        "route":{"prompt_signals":{"any_keywords":["alpha"]}}}),
    );
    let healthy = f.node(
        "healthy",
        "b",
        Some(&base),
        json!({"route":{"disabled_inherited_tools":["helper"],
        "disabled_inherited_hooks":["guard"],"prompt_signals":{"any_keywords":["beta"]}}}),
    );
    let poison = f.node(
        "poison",
        "b",
        Some(&healthy),
        json!({"hooks":[hook("bad",1,true)],
        "route":{"prompt_signals":{"any_keywords":["beta"]}}}),
    );
    let lib = f.load().expect("library");
    let ledger = f.0.join("sessions/.bundle_router_quarantine.json");
    let (root, events) = f.run(&lib, "ood", "unknown");
    assert_eq!(root.stop_reason, TurnStopReason::HookVetoExhausted);
    assert!(root.watchdog.degradation_detected);
    assert!(!events.iter().any(|e| e.method == "bundle/quarantined"));
    assert!(!ledger.exists());
    let (a, _) = f.run(&lib, "first", "alpha");
    assert_eq!(a.stop_reason, TurnStopReason::Completed);
    assert_eq!(
        fs::read_to_string(f.0.join(".openharness/tools/helper.sh")).expect("helper"),
        "echo a"
    );
    let (drift, events) = f.run(&lib, "drift", "beta");
    assert_eq!(drift.stop_reason, TurnStopReason::HookVetoExhausted);
    assert_eq!(
        drift.watchdog.recommended_rollback_sha256,
        Some(healthy.clone())
    );
    assert!(
        events
            .iter()
            .any(|e| e.method == "bundle/routed" && e.params["routed_bundle_sha256"] == poison)
    );
    assert!(
        events
            .iter()
            .any(|e| e.method == "bundle/quarantined" && e.params["parent_sha256"] == healthy)
    );
    let tools = f.0.join(".openharness/tools");
    assert!(!tools.join("helper.sh").exists());
    let empty: Value =
        serde_json::from_slice(&fs::read(tools.join("manifest.json")).expect("tools"))
            .expect("json");
    assert_eq!(empty["tools"], json!([]));
    assert_eq!(
        fs::read_to_string(tools.join(".bundle_sha256")).expect("marker"),
        poison
    );
    let stored: Value =
        serde_json::from_slice(&fs::read(&ledger).expect("ledger")).expect("ledger");
    assert_eq!(stored["entries"][0]["bundle_sha256"], poison);
    assert_eq!(
        stored["entries"][0]["reasons"],
        json!(["hook_before_finish_veto_exhausted"])
    );
    let reopened = f.load().expect("read-only library");
    let (after, _) = f.run(&reopened, "after", "beta");
    assert_eq!(
        after.kernel_protection.route_reason,
        Some(QuarantineFallbackToAncestor)
    );
    assert_eq!(
        after.kernel_protection.quarantined_skipped_sha256s,
        [poison]
    );
    assert_eq!(after.kernel_protection.active_bundle_sha256, Some(healthy));
    assert!(!after.watchdog.degradation_detected);
    assert!(!f.0.join(".openharness/hooks/bad.sh").exists());
    let (other, _) = f.run(&reopened, "other", "alpha");
    assert_eq!(other.kernel_protection.active_bundle_sha256, Some(alpha));
    assert!(
        other
            .kernel_protection
            .quarantined_skipped_sha256s
            .is_empty()
    );
    for turn in [a, drift, after, other] {
        assert_eq!(
            turn.kernel_protection.tools_sha256,
            root.kernel_protection.tools_sha256
        );
    }
}

#[test]
fn concurrent_sessions_preserve_every_quarantine_entry() {
    let f = Fixture::new();
    let base = f.node("base", "global", None, json!({}));
    let sessions = f.0.join("sessions");
    let names = ["alpha", "beta", "gamma", "delta"];
    let expected = names
        .iter()
        .map(|id| {
            f.node(
                id,
                id,
                Some(&base),
                json!({"route":{"prompt_signals":{"all_keywords":[id]}}}),
            )
        })
        .collect::<BTreeSet<_>>();
    let library = f.load().expect("verified");
    let barrier = std::sync::Barrier::new(names.len());
    std::thread::scope(|threads| {
        for id in names {
            let workspace = f.0.join(id);
            fs::create_dir(&workspace).expect("workspace");
            let mut turn = TurnConfig::new(&workspace, id, id, id);
            turn.apply_preset("sandbox").expect("sandbox");
            library
                .prepare_turn(&mut turn, &sessions, None)
                .expect("route");
            let store = FileSessionStore::new(&sessions);
            let start = &barrier;
            threads.spawn(move || {
                let mut driver =
                    ScriptedModelDriver::from_results(vec![Err("fixture error".into())]);
                start.wait();
                let outcome = run_agent_turn(
                    &turn,
                    &store,
                    &mut Session::new(id, &workspace),
                    turn.permissions(),
                    &Toolkit::with_builtins(),
                    &mut driver,
                    &mut DenyAllApprovalGate,
                    &std::sync::Arc::new(AtomicBool::new(false)),
                    &mut |_| {},
                )
                .expect("turn");
                assert!(outcome.watchdog.degradation_detected);
            });
        }
    });
    assert_eq!(
        QuarantineLedger::quarantined(&sessions).expect("ledger"),
        expected
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            sessions
                .join(".bundle_router_quarantine.json")
                .metadata()
                .expect("ledger")
                .permissions()
                .mode()
                & 0o7777,
            0o644
        );
    }
}

#[test]
fn routed_permission_and_budget_caps_survive_explicit_overrides() {
    use openharness_protocol::PermissionRuleset;
    let f = Fixture::new();
    let base = f.node(
        "base",
        "global",
        None,
        json!({"policy":"[runtime]\nmax_steps=7"}),
    );
    f.node(
        "child",
        "alpha",
        Some(&base),
        json!({
            "preset":"repo-doctor","route":{"prompt_signals":{"any_keywords":["inspect"]}},
            "policy":"[runtime]\nmax_before_finish_vetoes_per_turn=1"
        }),
    );
    let library = f.load().expect("lib");
    let sessions = f.0.join("sessions");
    let mut turn = TurnConfig::new(&f.0, "session", "turn", "inspect");
    turn.apply_preset("repo-doctor").expect("preset");
    turn.permission_ruleset = PermissionRuleset::Full;
    let runtime = library
        .prepare_turn(&mut turn, &sessions, None)
        .expect("route")
        .expect("runtime");
    turn.set_budget(None, Some(64));
    runtime.apply(&mut turn);
    assert_eq!(turn.permission_ruleset, PermissionRuleset::Readonly);
    assert_eq!(turn.guard.explicit_max_steps, Some(7));
    assert_eq!(turn.max_before_finish_vetoes_per_turn, 1);
    let (root, _) = f.run(&library, "default", "other");
    let (child, _) = f.run(&library, "locked", "inspect");
    let resolved = library.resolve("child").expect("child");
    let summary = &child.kernel_protection.harness_config_summary;
    assert_eq!(
        summary["lineage_sha256s"],
        json!(resolved.inheritance_chain_sha256s)
    );
    assert_eq!(summary["effective_sha256"], resolved.effective_sha256);
    assert_eq!(summary["max_steps"], 7);
    assert_eq!(summary["max_before_finish_vetoes_per_turn"], 1);
    assert_ne!(
        root.kernel_protection.harness_config_sha256,
        child.kernel_protection.harness_config_sha256
    );
    assert!(!f.0.join(".openharness").exists());
    assert_eq!(
        root.kernel_protection.tools_sha256,
        child.kernel_protection.tools_sha256
    );
    assert!(
        library
            .check_paths(&f.0, &f.lib().join("sessions"))
            .is_err()
    );
    f.edit("base", "issuer", json!("password=fixture_only"));
    assert!(matches!(f.load(), Err(BundleError::InvalidManifest(_))));
}

#[test]
fn routed_recall_needs_an_explicit_policy_and_honors_child_opt_out() {
    let f = Fixture::new();
    let base = f.node("base", "global", None, json!({
        "experiences":[{"exp_id":"hit","strategy":"inspect build output","trigger_keywords":["build"]}],
        "policy":"[experience]\ntop_k=2"
    }));
    let enabled = f.node(
        "enabled",
        "code",
        Some(&base),
        json!({
            "route":{"prompt_signals":{"any_keywords":["compile"]}},
            "policy":"[experience]\nenabled=true"
        }),
    );
    f.node(
        "disabled",
        "code/test",
        Some(&enabled),
        json!({
            "route":{"prompt_signals":{"any_keywords":["unittest"]},"priority":100},
            "policy":"[experience]\nenabled=false"
        }),
    );
    let library = f.load().expect("library");
    for (id, prompt, hits) in [
        ("base", "build", 0),
        ("enabled", "build compile", 1),
        ("disabled", "build unittest", 0),
    ] {
        let (turn, _) = f.run(&library, id, prompt);
        assert_eq!(
            turn.kernel_protection.domain_scope.as_deref(),
            Some(match id {
                "enabled" => "code",
                "disabled" => "code/test",
                _ => "global",
            })
        );
        assert_eq!(
            turn.kernel_protection.recalled_experiences.len(),
            hits,
            "{id}"
        );
    }
}
