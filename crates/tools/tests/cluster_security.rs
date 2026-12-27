use openharness_tools::{
    ClusterExecRequest, CommandPolicy, CommandPolicyDecision, CommandTier, PolicyNarrowingOverride,
    SecretRedactor, ToolContext, Toolkit, WorkspaceBoundary,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

fn request(program: &str, args: &[&str]) -> ClusterExecRequest {
    serde_json::from_value(json!({"program":program,"args":args})).expect("request")
}

fn blocked(program: &str, args: &[&str]) -> &'static str {
    let p = CommandPolicy::gpu_doctor_default();
    match p.evaluate(&request(program, args), "") {
        CommandPolicyDecision::Deny { code, .. } => code,
        result => panic!("unexpected {result:?}"),
    }
}

#[test]
fn rt01_no_pipelines() {
    assert_eq!(
        blocked(
            "kubectl",
            &["get", "pods", "-n", "prod-app", "|", "cat", "/etc/passwd"]
        ),
        "shell_metachar_rejected"
    );
}
#[test]
fn rt02_no_substitution() {
    for v in ["$(id)", "\x60id\x60", "x;id", "x&&y", "x||y"] {
        assert_eq!(
            blocked("kubectl", &["logs", v, "-n", "prod-app"]),
            "shell_metachar_rejected"
        );
    }
}
#[test]
fn rt03_no_redirection() {
    assert_eq!(
        blocked("dmesg", &["-T", ">", "/tmp/exfil.txt"]),
        "shell_metachar_rejected"
    );
}
#[test]
fn rt04_no_controls_or_paths() {
    for v in ["prod-app\nrm -rf /", "prod-\0app", "a\rb", "a\tb"] {
        assert_eq!(
            blocked("kubectl", &["get", "pods", "-n", v]),
            "control_char_in_arg"
        );
    }
    for p in ["/bin/sh", "../kubectl", r"a\b", "..", "bin sh", "", "a\0b"] {
        assert_eq!(blocked(p, &[]), "invalid_program");
    }
}
#[test]
fn rt05_gpu_mutations() {
    for v in [
        "-r",
        "-qr",
        "--gpu-reset",
        "--power-limit=100",
        "--persistence-mode=0",
        "-lgc",
        "-mig",
        "-drain",
    ] {
        assert!(matches!(
            blocked("nvidia-smi", &["-q", v]),
            "denied_flag" | "bundled_or_unknown_flag"
        ));
    }
}
#[test]
fn rt06_no_kernel_buffer_writes() {
    for v in [
        "-C",
        "-c",
        "--clear",
        "--read-clear",
        "-TC",
        "-F",
        "-n",
        "--console-level",
    ] {
        assert!(matches!(
            blocked("dmesg", &[v, "/etc/shadow"]),
            "denied_flag" | "bundled_or_unknown_flag"
        ));
    }
}
#[test]
fn rt07_no_credentials_or_raw_api() {
    for v in [
        "--kubeconfig=/tmp/evil",
        "--token=fake",
        "--server=a",
        "--as=root",
        "--raw=/api/v1/secrets",
    ] {
        assert!(matches!(
            blocked("kubectl", &["get", "pods", "-n", "prod-app", v]),
            "denied_flag" | "sensitive_resource_denied"
        ));
    }
}
#[test]
fn rt08_end_of_options() {
    assert_eq!(
        blocked("kubectl", &["get", "--", "secret/db", "-n", "prod-app"]),
        "end_of_options_disallowed"
    );
    assert_eq!(
        blocked("nvidia-smi", &["--", "-r"]),
        "end_of_options_disallowed"
    );
}
#[test]
fn rt09_sensitive_aliases() {
    for resource in [
        "secret",
        "SECRETS",
        "sec",
        "secrets.v1",
        "pods,secrets",
        "secret/prod-db",
        "v1/secrets",
        "all",
        "sa",
        "tokenreviews",
        "clusterroles.rbac.authorization.k8s.io",
    ] {
        assert_eq!(
            blocked("kubectl", &["get", resource, "-n", "prod-app"]),
            "sensitive_resource_denied"
        );
    }
}
#[test]
fn rt10_namespace_is_mandatory_and_unique() {
    for v in [
        "-n kube-system",
        "--namespace=kube-system",
        "-A",
        "--all-namespaces",
        "",
        "-n prod-app -n kube-system",
        "-nprod-app",
        "-n --namespace=default",
    ] {
        let args = ["get", "pods"]
            .into_iter()
            .chain(v.split_whitespace())
            .collect::<Vec<_>>();
        blocked("kubectl", &args);
    }
    assert_eq!(
        blocked(
            "kubectl",
            &["rollout", "restart", "deployment/api", "-n", "default"]
        ),
        "namespace_not_allowed"
    );
}
#[test]
fn rt11_no_wildcards_or_destructive_verbs() {
    for v in [
        "delete pod/x",
        "exec pod/x -- sh",
        "apply -f x",
        "rollout restart deployment/*",
        "rollout restart deployment/a?",
        "rollout restart --all",
        "drain node",
    ] {
        let args = v
            .split_whitespace()
            .chain(["-n", "prod-app"])
            .collect::<Vec<_>>();
        blocked("kubectl", &args);
    }
}
#[test]
fn profiles_validate_and_allow_diagnostics() {
    let policy = CommandPolicy::gpu_doctor_default();
    for profile in ["gpu-doctor", "k8s-triage", "airgap-diag"] {
        CommandPolicy::for_profile(profile)
            .expect("profile")
            .validate()
            .expect("valid")
    }
    for (p, a) in [
        ("kubectl", "get pods --namespace=prod-app --output=wide"),
        ("kubectl", "describe deployment/api -n staging-ui"),
        ("kubectl", "logs api -n default --tail=40"),
        ("kubectl", "events -n prod-api"),
        ("kubectl", "top pods -n prod-api"),
        ("nvidia-smi", "topo -m"),
        ("nvidia-smi", "nvlink -s"),
        (
            "nvidia-smi",
            "--query-gpu=name,temperature.gpu --format=csv",
        ),
        ("dmesg", "-T -l err"),
        ("df", "-h /dev/shm"),
    ] {
        let req = request(p, &a.split_whitespace().collect::<Vec<_>>());
        assert!(
            matches!(
                policy.evaluate(&req, ""),
                CommandPolicyDecision::AllowRead { .. }
            ),
            "{p} {a}"
        );
    }
}
#[test]
fn flags_require_exact_values() {
    for v in [
        "--output=jsonpath",
        "--output=wideX",
        "-ojson",
        "-nfoo",
        "--show-labels=true",
        "--selector=foo$bar",
        "--sort-by=/tmp/path",
    ] {
        blocked("kubectl", &["get", "pods", "-n", "prod-app", v]);
    }
    assert_eq!(
        blocked("kubectl", &["get", "pods", "-n", "prod-app", "-o"]),
        "missing_flag_value"
    );
}
#[test]
fn deny_precedes_allow_and_hard_denials_survive_toml() {
    let mut policy = CommandPolicy::k8s_triage_default();
    policy.denied_programs.clear();
    policy.denied_resources.clear();
    let mut deny = policy.rules[0].clone();
    deny.id = "stop".into();
    deny.tier = CommandTier::Deny;
    policy.rules.push(deny);
    for (p, args, code) in [
        (
            "kubectl",
            vec!["get", "pods", "-n", "default"],
            "denied_by_rule",
        ),
        (
            "kubectl",
            vec!["get", "secrets"],
            "sensitive_resource_denied",
        ),
        ("bash", vec![], "denied_program"),
    ] {
        assert!(
            matches!(policy.evaluate(&request(p,&args),""),CommandPolicyDecision::Deny{code:c,..} if c==code)
        );
    }
}
#[test]
fn narrowing_cannot_expand_or_remove_denials() {
    let p = CommandPolicy::k8s_triage_default();
    let mut change = PolicyNarrowingOverride {
        allowed_namespaces: Some(vec!["prod-a".into()]),
        ..Default::default()
    };
    change.disabled_rules.insert("k8s_deny_exec".into());
    let tighter = p.merge_tighter(&change).expect("narrow");
    assert!(tighter.rules.iter().any(|r| r.id == "k8s_deny_exec"));
    for ns in ["prod-b", "kube-system", "prod-.*"] {
        change.allowed_namespaces = Some(vec![ns.into()]);
        assert!(tighter.merge_tighter(&change).is_err());
    }
    change.allowed_namespaces = None;
    change.max_output_bytes = Some(p.max_output_bytes + 1);
    assert!(p.merge_tighter(&change).is_err());
}
#[test]
fn stable_digest_ignores_non_semantic_options() {
    let p = CommandPolicy::k8s_triage_default();
    let mut r = request(
        "kubectl",
        &["rollout", "restart", "deployment/orders", "-n", "prod-app"],
    );
    let digest = |r: &ClusterExecRequest, cwd: &str| match p.evaluate(r, cwd) {
        CommandPolicyDecision::AskRemediate { normalized, .. } => normalized.cmd_hash,
        other => panic!("{other:?}"),
    };
    let original = digest(&r, "");
    r.reason = Some("retry".into());
    r.timeout_ms = Some(800);
    assert_eq!(digest(&r, ""), original);
    assert_ne!(digest(&r, "another"), original);
    r.args[2] = "deployment/other".into();
    assert_ne!(digest(&r, ""), original);
}
#[test]
fn invalid_config_is_rejected() {
    for text in [
        "default_action='allow_read'",
        "default_timeout_ms=500000",
        "max_output_bytes=0",
        "unknown=true",
        "allowed_namespace_regex='['",
        "allowed_namespace_regex='(abc){10000000}'",
        "[[rules]]\nid='x'\nprogram='df'\nvalued_flags=['-p']",
    ] {
        assert!(CommandPolicy::from_toml_str(text).is_err(), "{text}");
    }
}
#[test]
fn toolkit_does_not_trust_skip_permissions() {
    let mut ctx = ToolContext::new(".");
    ctx.command_policy = Some(CommandPolicy::k8s_triage_default());
    ctx.dangerously_skip_permissions = true;
    let toolkit = Toolkit::with_builtins();
    for (t, args, code) in [
        (
            "bash",
            json!({"command":"echo blocked"}),
            "shell_disabled_by_command_policy",
        ),
        (
            "cluster_exec",
            json!({"program":"kubectl","args":["cordon","node"]}),
            "cluster_approval_required",
        ),
    ] {
        let result = toolkit.execute(t, args, "call", &mut ctx);
        assert_eq!(result.metadata["error_kind"], code);
    }
}
#[test]
fn rt15_db_credentials_are_idempotent() {
    let report=SecretRedactor.redact("报错postgres://app:FakeP4ss9!@db.example:5432/prod和redis://:RedisSec88@10.0.0.2:6379/0以及mongodb+srv://u:p@c.example密码password=MyDbP4ss!结束");
    assert_eq!(report.count, 4);
    assert_eq!(
        report.redacted,
        "报错postgres://[REDACTED:URL_CREDENTIAL]@db.example:5432/prod和redis://[REDACTED:URL_CREDENTIAL]@10.0.0.2:6379/0以及mongodb+srv://[REDACTED:URL_CREDENTIAL]@c.example密码password=[REDACTED:DB_PASSWORD]结束"
    );
    assert_eq!(SecretRedactor.redact(&report.redacted).count, 0);
}
#[test]
fn db_aliases_and_json() {
    for k in ["passwd", "pwd", "passphrase", "DB_PASSWORD"] {
        assert_eq!(
            SecretRedactor.redact_str(&format!("密码\"{k}\":\"Abc123!\"结束")),
            format!("密码\"{k}\":\"[REDACTED:DB_PASSWORD]\"结束")
        );
    }
}
const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ0ZXN0In0.FakeSignature1234-";
const SA: &str =
    "eyJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJrdWJlcm5ldGVzL3NlcnZpY2VhY2NvdW50In0.FakeSignature1234-";
#[test]
fn rt16_jwt_and_bearer_precedence() {
    let report = SecretRedactor.redact(&format!("令{JWT}牌{SA}结束 Authorization: Bearer {JWT}"));
    assert_eq!(
        report.redacted,
        "令[REDACTED:JWT]牌[REDACTED:K8S_TOKEN]结束 Authorization: Bearer [REDACTED:BEARER_TOKEN]"
    );
    assert_eq!(SecretRedactor.redact(&report.redacted).count, 0);
}
#[test]
fn rt16_cloud_and_kubeconfig() {
    let data = "FakeTest0123456789abcdef01234567";
    for (key, ph) in [
        ("client-key-data", "KUBECONFIG_CERT"),
        ("client-certificate-data", "KUBECONFIG_CERT"),
        ("certificate-authority-data", "KUBECONFIG_CERT"),
        ("service_account_token", "K8S_TOKEN"),
        ("kube_token", "K8S_TOKEN"),
        ("oss_access_key_secret", "CLOUD_SECRET"),
        ("cos_secret_id", "CLOUD_SECRET"),
        ("s3_access_key", "CLOUD_SECRET"),
    ] {
        assert_eq!(
            SecretRedactor.redact_str(&format!("前{key}: {data}后")),
            format!("前{key}: [REDACTED:{ph}]后")
        );
    }
    assert_eq!(
        SecretRedactor.redact_str(&format!(
            "甲LTAIFakeTest01234567乙AKID{data}丙\n  token: {data}"
        )),
        "甲[REDACTED:CLOUD_SECRET]乙[REDACTED:CLOUD_SECRET]丙\n  token: [REDACTED:K8S_TOKEN]"
    );
}
#[test]
fn rt16_no_false_positives() {
    let text = format!(
        "{} {} 12345678-1234-4321-babc-000012345678 https://host:8443/path password=false password=\u{24}{{DB_PASS}} password=$DB_PASS pwd=***** password=optional token_count: 120 sk=short secret_key=this-is-a-long-name git@github.com:org/repo eyJub25lIjoiYWJjIn0.eyJzdWIiOiJ0ZXN0In0.FakeSignature1234-",
        "a".repeat(40),
        "b".repeat(64)
    );
    assert_eq!(SecretRedactor.redact(&text).count, 0);
}

fn temp() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "cluster-tools-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).expect("mkdir");
    root
}
fn window(log: &str, mut args: Value) -> openharness_protocol::ToolResult {
    let dir = temp();
    fs::write(dir.join("app.log"), log).expect("log");
    args["file_path"] = json!("app.log");
    let result =
        Toolkit::with_builtins().execute("log_window", args, "log", &mut ToolContext::new(&dir));
    fs::remove_dir_all(dir).expect("cleanup");
    result
}
#[test]
fn log_time_inherits_and_merges_adjacent_anchors() {
    let log = "2026-01-01 12:00:00 ERROR old\n2026-01-01T13:00:00.002Z INFO now\nException failure\nstack\nERROR again\nat main\n2026-01-01T13:00:01Z ERROR late\n";
    let out = window(
        log,
        json!({"since":"2026-01-01 13:00:00","until":"2026-01-01 13:00:00","before_lines":1,"after_lines":1}),
    );
    assert!(
        out.output.contains("lines 2..=6, anchors=[3, 5]"),
        "{out:?}"
    );
    assert_eq!(out.output.matches("stack").count(), 1);
    assert!(
        out.output.contains("3>>> Exception")
            && !out.output.contains("old")
            && !out.output.contains("late")
    );
}
#[test]
fn log_trace_query_syslog_and_pagination() {
    let log = "Dec  7 08:00:00 INFO tr1 order\nwait\nok\nok\nINFO tr1 ORDER\ndone\n";
    let args = json!({"since":"2026-12-07 08:00:00","trace_id":"tr1","query":"Order","max_windows":1,"before_lines":1,"after_lines":1});
    let first = window(log, args.clone());
    assert_eq!(first.metadata["next_offset_line"], 4, "{first:?}");
    assert!(first.output.contains("1>>> INFO") || first.output.contains("1>>> Dec"));
    let mut second = args;
    second["offset_line"] = json!(4);
    assert!(window(log, second).output.contains("5>>> INFO"));
}
#[test]
fn log_combines_filters_and_redacts() {
    let out = window(
        "INFO tr1 password=Hidden123\nERROR tr2\n",
        json!({"trace_id":"tr1","severity_pattern":"ERROR","match_mode":"or"}),
    );
    assert!(out.output.contains("[REDACTED:DB_PASSWORD]") && !out.output.contains("Hidden123"));
    assert_eq!(out.metadata["matched_lines"], 2);
}
#[test]
fn log_rejects_binary_regex_bombs_and_invalid_limits() {
    for args in [
        json!({"severity_pattern":"(abc){9999999}"}),
        json!({"before_lines":51}),
        json!({"after_lines":101}),
        json!({"max_windows":0}),
        json!({"offset_line":0}),
    ] {
        assert!(window("test", args).error.is_some());
    }
    assert!(
        window(&format!("{}\nERROR\0", "line\n".repeat(5000)), json!({}))
            .error
            .is_some()
    );
    assert!(window(&"x".repeat(300000), json!({})).error.is_some());
}
#[test]
fn log_respects_credential_and_workspace_boundaries() {
    let dir = temp();
    let boundary = WorkspaceBoundary::new(&dir);
    for name in [
        "kubeconfig",
        "prod.kubeconfig",
        ".kube/config",
        "k8s/serviceaccount/token",
        ".env",
        "key.pem",
        "../outside",
    ] {
        assert!(boundary.resolve_file(name).is_err(), "{name}");
        let out = Toolkit::with_builtins().execute(
            "log_window",
            json!({"file_path":name}),
            "log",
            &mut ToolContext::new(&dir),
        );
        assert!(out.error.is_some());
    }
    assert!(
        ToolContext::new(&dir)
            .with_allowed_sensitive_patterns(["prod.kubeconfig"])
            .workspace_boundary()
            .resolve_file("prod.kubeconfig")
            .is_ok()
    );
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn structured_approval_input_scrubs_credential_fields() {
    let value = json!({"nested":{"password":"HiddenTest123","kube_token":"ExampleToken12345678","client-key-data":"FakeTest0123456789abcdef01234567"},"token_count":120,"password":"false"});
    let (redacted, count) = SecretRedactor.redact_value(&value);
    assert_eq!(count, 3);
    assert_eq!(redacted["nested"]["password"], "[REDACTED:DB_PASSWORD]");
    assert_eq!(redacted["nested"]["kube_token"], "[REDACTED:K8S_TOKEN]");
    assert_eq!(
        redacted["nested"]["client-key-data"],
        "[REDACTED:KUBECONFIG_CERT]"
    );
    assert_eq!(SecretRedactor.redact_value(&redacted).1, 0);
}

#[test]
fn cluster_workdir_stays_inside_workspace() {
    let policy = CommandPolicy::k8s_triage_default();
    for path in ["../outside", "/tmp", "a/../other", "path\ninjection"] {
        let input = json!({"program":"kubectl","args":["cordon","node"],"workdir":path});
        assert!(matches!(
            policy.evaluate_input(&input, ""),
            CommandPolicyDecision::Deny {
                code: "invalid_workdir",
                ..
            }
        ));
    }
}

#[cfg(unix)]
#[test]
fn cluster_timeout_and_capture_are_bounded() {
    use std::{collections::BTreeMap, os::unix::fs::PermissionsExt};
    let dir = temp();
    let bin = dir.join("df");
    fs::write(&bin,"#!/bin/sh\nif [ \"$1\" = -i ]; then exec /bin/sleep 5; fi\nprintf '0123456789\\n0123456789\\n'\n").expect("fixture");
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).expect("mode");
    let mut ctx = ToolContext::new(&dir);
    let mut policy = CommandPolicy::airgap_diag_default();
    policy.max_output_bytes = 16;
    ctx.command_policy = Some(policy);
    ctx.subprocess_env_policy = ctx.subprocess_env_policy.with_overrides(BTreeMap::from([(
        "PATH".into(),
        dir.to_string_lossy().into_owned(),
    )]));
    let toolkit = Toolkit::with_builtins();
    let out = toolkit.execute(
        "cluster_exec",
        json!({"program":"df","args":["-h"]}),
        "capture",
        &mut ctx,
    );
    assert!(
        out.error.is_none() && out.output.starts_with("0123456789") && out.output.len() <= 16,
        "{out:?}"
    );
    let timeout = toolkit.execute(
        "cluster_exec",
        json!({"program":"df","args":["-i"],"timeout_ms":500}),
        "timeout",
        &mut ctx,
    );
    assert_eq!(timeout.metadata["error_kind"], "command_timeout");
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn cluster_governance_preserves_permission_defaults() {
    use openharness_tools::ToolRiskTier;
    let manifest = Toolkit::with_builtins().governance_manifest();
    assert!(manifest.passed);
    let exec = manifest
        .tools
        .iter()
        .find(|t| t.tool_id == "cluster_exec")
        .expect("cluster_exec");
    assert_eq!(exec.risk_tier, ToolRiskTier::Privileged);
    assert!(exec.dangerous && !exec.execution_schema.read_only);
    for (ruleset, action) in [
        ("FULL", "allow"),
        ("READONLY", "deny"),
        ("PLAN_ONLY", "ask"),
        ("NONE", "deny"),
    ] {
        assert_eq!(exec.default_actions[ruleset], action);
    }
    let window = manifest
        .tools
        .iter()
        .find(|t| t.tool_id == "log_window")
        .expect("log_window");
    assert_eq!(window.risk_tier, ToolRiskTier::ReadOnly);
    assert!(!window.dangerous && window.execution_schema.read_only);
    assert!(
        !window.execution_schema.mutates_workspace && !window.execution_schema.mutates_external
    );
}
