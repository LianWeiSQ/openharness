//! CLI tests for `openharness doctor`, `openharness run`, and `openharness session`.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

#[path = "support/bundle_v3.rs"]
mod bundle_v3;
mod support;

use openharness_cli::run_cli;
use serde_json::{Value, json};

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("openharness-cli-{label}-{seq}-{now}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn doctor_json_reports_version_tools_mcp_and_guard_defaults_without_secrets() {
    let root = temp_dir("doctor");
    let out = run_cli(&strings(&[
        "doctor",
        "--format",
        "json",
        "--workspace",
        root.to_str().expect("utf8"),
    ]));
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    let payload: Value = serde_json::from_str(&out.stdout).expect("valid json");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["binary"], "openharness");
    assert_eq!(payload["preset"], "guarded-fix");
    assert_eq!(payload["strict"], true);
    assert_eq!(payload["tool_surface"], "full");
    assert_eq!(payload["default_bash_timeout_ms"], 30000);
    assert!(payload["turn_timeout_ms"].is_null());
    assert_eq!(payload["guard_defaults"]["max_steps"], 24);
    assert_eq!(payload["permission_ruleset"], "plan_only");
    assert_eq!(
        payload["context_pack_defaults"]["context_token_budget"],
        32_000
    );
    assert_eq!(
        payload["context_pack_defaults"]["compaction_low_watermark_tokens"],
        Value::Null
    );
    assert!(payload["max_output_tokens"].is_null());
    assert!(payload["tools"]["builtin_count"].as_u64().unwrap_or(0) >= 10);
    assert_eq!(payload["guard_defaults"]["step_budgets"]["engineering"], 24);
    assert_eq!(payload["context_pack_defaults"]["fold_max_bytes"], 16384);
    assert_eq!(payload["context_pack_defaults"]["fold_max_lines"], 200);
    // Must never echo any API key value
    assert!(!out.stdout.contains("sk-"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn worker_flags_override_workspace_defaults_and_validate_before_launch() {
    let root = temp_dir("worker-options");
    let path = root.to_str().expect("path");
    let config = root.join(".openharness.toml");
    fs::write(
        &config,
        "tool_surface='full'\ndefault_bash_timeout_ms=1234\nturn_timeout_ms=2000\n",
    )
    .expect("settings");
    let inspect = |extra: &[&str]| {
        let mut args = strings(&["doctor", "--workspace", path, "--format", "json"]);
        args.extend(strings(extra));
        let out = run_cli(&args);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        serde_json::from_str::<Value>(&out.stdout).expect("doctor")
    };
    let defaults = inspect(&[]);
    assert_eq!(defaults["tool_surface"], "full");
    assert_eq!(defaults["default_bash_timeout_ms"], 1234);
    assert_eq!(defaults["turn_timeout_ms"], 2000);
    let explicit = inspect(&[
        "--tool-surface=slim",
        "--default-bash-timeout-ms",
        "500",
        "--turn-timeout-ms=1000",
    ]);
    assert_eq!(explicit["tool_surface"], "slim");
    assert_eq!(explicit["default_bash_timeout_ms"], 500);
    assert_eq!(explicit["turn_timeout_ms"], 1000);
    assert_eq!(
        explicit["tools"]["builtin_count"],
        defaults["tools"]["builtin_count"]
    );
    for command in ["doctor", "run", "serve"] {
        for flag in [
            "--tool-surface=lite",
            "--default-bash-timeout-ms=499",
            "--default-bash-timeout-ms=600001",
            "--turn-timeout-ms=999",
        ] {
            let out = run_cli(&strings(&[command, "--workspace", path, flag, "--help"]));
            assert_eq!(out.exit_code, 2, "{command} {flag}");
        }
    }
    for text in [
        "tool_surface='other'",
        "turn_timeout_ms=0",
        "default_bash_timeout_ms=601000",
    ] {
        fs::write(&config, text).expect("settings");
        assert_eq!(
            run_cli(&strings(&["doctor", "--workspace", path])).exit_code,
            2
        );
    }
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn run_and_session_inspect_execute_headless_turn_against_local_provider() {
    let root = temp_dir("run");
    let workspace = root.join("workspace");
    let sessions = root.join("sessions");
    fs::create_dir_all(&workspace).expect("workspace");

    let (base_url, server) = model_server(vec![(200, "gpt-test")]);
    let out = run_cli(&strings(&[
        "run",
        "Summarize repository",
        "--workspace",
        workspace.to_str().expect("utf8"),
        "--session-root",
        sessions.to_str().expect("utf8"),
        "--session",
        "sess_cli_test",
        "--provider",
        "openai",
        "--model",
        "gpt-test",
        "--base-url",
        &base_url,
        "--format",
        "json",
    ]));
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    let result: Value = serde_json::from_str(&out.stdout).expect("run json");
    assert_eq!(result["status"], "completed");
    assert_eq!(result["answer"], "Headless run completed cleanly.");

    assert_eq!(result["preset"], "guarded-fix");
    assert_eq!(result["guard_metrics"]["max_steps"], 24);
    assert_eq!(result["context_token_budget"], 32000);
    let trajectory =
        fs::read_to_string(sessions.join("sess_cli_test/trajectory.jsonl")).expect("trajectory");
    let row: Value = serde_json::from_str(&trajectory).expect("row");
    assert_eq!(row["schema_version"], "2.0");
    assert_eq!(row["engine_type"], "openharness");
    assert_eq!(row["stop_reason"], "completed");
    for key in [
        "turns",
        "duration_s",
        "tool_calls",
        "cached_input_tokens",
        "input_tokens",
        "output_tokens",
        "reasoning_tokens",
        "total_tokens",
    ] {
        assert!(row["usage"][key].is_number(), "{key}");
    }
    let list_out = run_cli(&strings(&[
        "session",
        "list",
        "--session-root",
        sessions.to_str().expect("utf8"),
        "--format",
        "json",
    ]));
    assert_eq!(list_out.exit_code, 0);
    let listed: Value = serde_json::from_str(&list_out.stdout).expect("list json");
    assert_eq!(listed["sessions"][0]["session_id"], "sess_cli_test");

    let _ = server.join();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn sandbox_shortcut_and_deprecated_names_preserve_json_and_permissions() {
    let root = temp_dir("sandbox");
    for args in [
        vec!["--sandbox"],
        vec!["--preset", "sandbox"],
        vec!["--preset", "open-evolve"],
        vec!["--preset", "coding-sandbox"],
        vec!["--preset", "swe-bench"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_openharness"))
            .current_dir(&root)
            .args(["doctor", "--format", "json"])
            .args(&args)
            .output()
            .expect("doctor");
        assert!(out.status.success(), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).expect("clean JSON");
        assert_eq!(report["preset"], "sandbox");
        assert_eq!(report["strict"], false);
        assert_eq!(report["permission_ruleset"], "full");
        assert_eq!(report["tool_surface"], "slim");
        assert_eq!(report["guard_defaults"]["max_steps"], 48);
        assert_eq!(
            report["context_pack_defaults"]["context_token_budget"],
            128_000
        );
        assert_eq!(
            report["context_pack_defaults"]["compaction_low_watermark_tokens"],
            80_000
        );
        assert_eq!(report["max_output_tokens"], 16_384);
        let warning = String::from_utf8(out.stderr).expect("stderr");
        if let ["--preset", old] = args.as_slice()
            && *old != "sandbox"
        {
            assert!(
                warning.contains("deprecated")
                    && warning.contains(old)
                    && warning.contains("sandbox")
            );
        } else {
            assert!(warning.is_empty(), "{warning}");
        }
    }
    for flags in [
        vec!["--strict", "--sandbox"],
        vec!["--sandbox", "--preset", "guarded-fix"],
    ] {
        for cmd in ["init", "doctor", "serve", "run"] {
            let mut args = strings(&[cmd, "--workspace", root.to_str().expect("path")]);
            args.extend(strings(&flags));
            if cmd == "run" {
                args.push("check".into());
            }
            assert_eq!(run_cli(&args).exit_code, 2);
        }
    }
    let init = run_cli(&strings(&[
        "init",
        "--workspace",
        root.to_str().expect("dir"),
        "--sandbox",
    ]));
    assert_eq!(init.exit_code, 0);
    let config = fs::read_to_string(root.join(".openharness.toml")).expect("sandbox template");
    assert!(config.contains("preset = \"sandbox\"") && config.contains("strict = false"));
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn init_strict_and_reject_conflicting_presets() {
    let root = temp_dir("strict");
    let dir = root.to_str().expect("workspace");
    let init = run_cli(&strings(&["init", "--workspace", dir]));
    assert_eq!(init.exit_code, 0);
    let config = fs::read_to_string(root.join(".openharness.toml")).expect("strict template");
    assert!(config.contains("preset = \"guarded-fix\"") && config.contains("strict = true"));
    let report = run_cli(&strings(&[
        "doctor",
        "--workspace",
        dir,
        "--format",
        "json",
    ]));
    let payload: Value = serde_json::from_str(&report.stdout).expect("doctor");
    assert_eq!(payload["preset"], "guarded-fix");
    assert_eq!(payload["permission_ruleset"], "plan_only");
    assert_eq!(payload["strict"], true);
    let explicit = run_cli(&strings(&[
        "init",
        "--workspace",
        dir,
        "--force",
        "--strict",
        "--preset",
        "default",
    ]));
    assert_eq!(explicit.exit_code, 0);
    assert_eq!(
        config,
        fs::read_to_string(root.join(".openharness.toml")).expect("explicit strict")
    );
    let conflict = run_cli(&strings(&[
        "run",
        "--workspace",
        dir,
        "--permission",
        "full",
        "test",
    ]));
    assert_eq!(conflict.exit_code, 2);
    assert!(conflict.stderr.contains("strict mode conflicts"));
    for name in ["open-evolve", "coding-sandbox", "swe_bench", "sandbox"] {
        for cmd in ["init", "run", "serve", "doctor"] {
            let mut args = strings(&[cmd, "--workspace", dir, "--strict", "--preset", name]);
            if cmd == "run" {
                args.push("test".into());
            }
            let out = run_cli(&args);
            assert_eq!(out.exit_code, 2);
            assert!(
                out.stderr.contains("strict mode conflicts"),
                "{}",
                out.stderr
            );
        }
    }
    fs::remove_dir_all(root).expect("cleanup");
}

fn model_server(steps: Vec<(u16, &'static str)>) -> (String, thread::JoinHandle<Vec<Value>>) {
    scripted_server(steps, None)
}

fn scripted_server(
    steps: Vec<(u16, &'static str)>,
    first: Option<Value>,
) -> (String, thread::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let server = thread::spawn(move || {
        let mut first = first;
        let mut requests = Vec::new();
        for (status, expected) in steps {
            let (mut stream, _) = listener.accept().expect("mock connection");
            let mut reader = BufReader::new(&stream);
            let mut len = 0;
            for line in reader.by_ref().lines().map_while(Result::ok) {
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                    len = n.parse::<usize>().expect("length");
                }
            }
            let mut input = vec![0; len];
            reader.read_exact(&mut input).expect("request");
            let payload: Value = serde_json::from_slice(&input).expect("payload");
            assert_eq!(payload["model"], expected);
            requests.push(payload);
            let body = first.take().unwrap_or_else(|| json!({
                "choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"Headless run completed cleanly."}}],
                "usage":{"prompt_tokens":12,"completion_tokens":6}
            })).to_string();
            write!(stream,"HTTP/1.1 {status} Mock\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).expect("response");
        }
        requests
    });
    (url, server)
}

#[test]
fn init_does_not_overwrite_and_run_loads_defaults_and_respects_overrides() {
    let root = temp_dir("init");
    let dir = root.to_str().expect("path");
    let config = root.join(".openharness.toml");
    let init = run_cli(&strings(&[
        "init",
        "--workspace",
        dir,
        "--preset",
        "repo-doctor",
    ]));
    assert_eq!(init.exit_code, 0, "{}", init.stderr);
    let template = fs::read_to_string(&config).expect("config");
    assert!(template.contains("repo-doctor") && template.contains("工作区"));
    assert!(template.contains("[experience]") && template.contains("user_tail_guarded"));
    let again = run_cli(&strings(&["init", "--workspace", dir]));
    assert_ne!(again.exit_code, 0);
    assert_eq!(fs::read_to_string(&config).expect("config"), template);

    let (url, server) = model_server(vec![(200, "configured"), (200, "explicit")]);
    fs::write(
        &config,
        format!("{template}\nmodel = 'configured'\ncontext_budget = 12_345 # custom\n"),
    )
    .expect("configure");
    let args = strings(&[
        "run",
        "--workspace",
        dir,
        "--provider",
        "openai",
        "--base-url",
        &url,
        "--wire-api",
        "chat_completions",
        "--format",
        "json",
    ]);
    let mut defaults = args.clone();
    defaults.push("inspect".into());
    let out = run_cli(&defaults);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let result: Value = serde_json::from_str(&out.stdout).expect("turn");
    assert_eq!(result["preset"], "repo-doctor");
    assert_eq!(result["context_token_budget"], 12345);
    assert_eq!(result["guard_metrics"]["complexity"], "inspection");
    assert_eq!(result["guard_metrics"]["max_steps"], 12);
    assert_eq!(result["kernel_protection"]["lease_fencing_token"], 1);
    assert_eq!(result["usage"]["total_tokens"], 18);

    let mut overridden = args;
    overridden.extend(strings(&[
        "--model",
        "explicit",
        "--preset",
        "guarded-fix",
        "--context-budget",
        "4567",
        "--require-cmd",
        "cargo test",
        "--max-steps",
        "1",
        "repair",
    ]));
    let out = run_cli(&overridden);
    assert_eq!(out.exit_code, 3, "{}", out.stderr);
    let result: Value = serde_json::from_str(&out.stdout).expect("turn");
    assert_eq!(result["preset"], "guarded-fix");
    assert_eq!(result["context_token_budget"], 4567);
    assert_eq!(result["guard_metrics"]["max_steps"], 1);
    assert_eq!(result["missing_artifacts"], json!(["cargo test"]));
    server.join().expect("provider");
    let force = run_cli(&strings(&["init", "--workspace", dir, "--force"]));
    assert_eq!(force.exit_code, 0);
    assert!(
        fs::read_to_string(&config)
            .expect("config")
            .contains("preset = \"guarded-fix\"")
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn cli_retries_and_overrides_config_fallback_without_leaking_a_session_lease() {
    let root = temp_dir("retry");
    fs::write(
        root.join(".openharness.toml"),
        "model = \"primary\"\nfallback_models = [\"configured\"]\n",
    )
    .expect("config");
    let (url, server) = model_server(vec![
        (429, "primary"),
        (429, "primary"),
        (429, "primary"),
        (200, "cli-backup"),
    ]);
    let args = strings(&[
        "run",
        "--workspace",
        root.to_str().expect("path"),
        "--session",
        "retry",
        "--provider",
        "openai",
        "--base-url",
        &url,
        "--wire-api",
        "chat_completions",
        "--fallback-model",
        "cli-backup",
        "--format",
        "json",
        "inspect",
    ]);
    let manager = openharness_session::SessionLeaseManager::new(root.join(".openharness/sessions"));
    let owner = manager.acquire("retry", "sidecar", 60_000).expect("lease");
    let blocked = run_cli(&args);
    assert_ne!(blocked.exit_code, 0);
    assert!(blocked.stderr.contains("lease_conflict") && blocked.stderr.contains("sidecar"));
    manager.release(&owner).expect("release");
    let out = run_cli(&args);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let result: Value = serde_json::from_str(&out.stdout).expect("turn");
    assert_eq!(result["kernel_protection"]["failover_used"], true);
    assert_eq!(result["kernel_protection"]["lease_fencing_token"], 2);
    assert!(manager.inspect("retry").expect("inspect").is_none());
    server.join().expect("provider");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn serve_reads_workspace_model_fallback_budget_preset_and_studio_override() {
    let root = temp_dir("serve");
    fs::write(
        root.join(".openharness.toml"),
        r#"
preset = "repo-doctor"
model = "primary"
fallback_models = [
  "backup", # retry when the primary is down
]
context_budget = 6789
"#,
    )
    .expect("config");
    let html = root.join("custom.html");
    fs::write(&html, "<html>Custom studio</html>").expect("studio");
    let (url, server) = model_server(vec![
        (429, "primary"),
        (429, "primary"),
        (429, "primary"),
        (200, "backup"),
    ]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_openharness"))
        .current_dir(&root)
        .args([
            "serve",
            "--thinking",
            "disabled",
            "--temperature",
            "0",
            "--reasoning-effort",
            "low",
            "--max-tokens",
            "900",
            "--port",
            "0",
            "--provider",
            "openai",
            "--wire-api",
            "chat_completions",
            "--base-url",
            &url,
        ])
        .env_remove("OPENHARNESS_SERVER_TOKEN")
        .env("OPENHARNESS_STUDIO_HTML", html)
        .stderr(Stdio::piped())
        .spawn()
        .expect("CLI");
    let mut first = String::new();
    BufReader::new(child.stderr.take().expect("stderr"))
        .read_line(&mut first)
        .expect("address");
    let addr = first
        .split_whitespace()
        .find_map(|s| s.strip_prefix("http://"))
        .expect("address");
    let send = |method: &str, path: &str, input: &str| {
        let mut socket = std::net::TcpStream::connect(addr).expect("connect");
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        write!(socket,"{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{input}",input.len()).expect("request");
        let mut output = String::new();
        socket.read_to_string(&mut output).expect("response");
        output.split_once("\r\n\r\n").expect("body").1.to_string()
    };
    let studio = send("GET", "/", "");
    let _ = send("POST", "/v1/sessions", r#"{"session_id":"s"}"#);
    let response = send(
        "POST",
        "/v1/sessions/s/turns",
        r#"{"async":false,"prompt":"inspect"}"#,
    );
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(studio, "<html>Custom studio</html>");
    let result: Value = serde_json::from_str(&response).expect("snapshot");
    assert_eq!(result["preset"], "repo-doctor", "{result}");
    assert_eq!(result["context_token_budget"], 6789);
    assert_eq!(result["kernel_protection"]["failover_used"], true);
    for wire in server.join().expect("provider") {
        assert_eq!(wire["thinking"]["type"], "disabled");
        assert_eq!(wire["temperature"], 0.0);
        assert_eq!(wire["max_tokens"], 900);
        assert_eq!(wire["reasoning_effort"], "low");
    }
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn guarded_fix_sanitizes_subprocess_env_and_blocks_outside_paths() {
    let root = temp_dir("boundary");
    let work = root.join("workspace");
    fs::create_dir_all(&work).expect("workspace");
    fs::write(root.join("outside"), "not-for-the-model").expect("outside");
    std::os::unix::fs::symlink(root.join("outside"), work.join("link")).expect("symlink");
    let check = r#"test -z "$OPENHARNESS_SERVER_TOKEN" && test -z "$OPENHARNESS_SECRET_TEST""#;
    let call = |id: &str, name: &str, args: Value| {
        json!({
            "id":id, "type":"function", "function":{"name":name,"arguments":args.to_string()}
        })
    };
    let first = json!({"choices":[{"finish_reason":"tool_calls","message":{
        "role":"assistant","content":"","tool_calls":[
            call("s","read",json!({"file_path":"link"})),
            call("p","read",json!({"file_path":"../outside"})),
            call("w","bash",json!({"workdir":"..","command":"touch escaped"})),
            call("v","bash",json!({"command":check}))
        ]
    }}]});
    let (url, server) = scripted_server(vec![(200, "guard"), (200, "guard")], Some(first));
    let out = Command::new(env!("CARGO_BIN_EXE_openharness"))
        .current_dir(&work)
        .args([
            "run",
            "--preset",
            "guarded-fix",
            "--provider",
            "openai",
            "--wire-api",
            "chat_completions",
            "--model",
            "guard",
            "--base-url",
            &url,
            "--yes",
            "--require-cmd",
            check,
            "--session",
            "protected",
            "--format",
            "json",
            "check",
        ])
        .env("OPENHARNESS_SERVER_TOKEN", "test-only")
        .env("OPENHARNESS_SECRET_TEST", "test-only")
        .output()
        .expect("CLI");
    let turn: Value = serde_json::from_slice(&out.stdout).expect("turn");
    assert_eq!(turn["status"], "completed", "{turn}");
    assert_eq!(turn["closeout_status"], "complete");
    assert_eq!(turn["guard_metrics"]["max_steps"], 24);
    let ledger = fs::read_to_string(work.join(".openharness/sessions/protected/transcript.jsonl"))
        .expect("ledger");
    assert!(!ledger.contains("not-for-the-model"));
    assert!(!root.join("escaped").exists());
    server.join().expect("provider");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn invalid_flags_and_missing_credentials_do_not_create_a_ledger() {
    let root = temp_dir("preflight");
    for command in [
        "run", "serve", "init", "doctor", "session", "version", "help",
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_openharness"))
            .current_dir(&root)
            .args([command, "--bogus-flag=oops"])
            .output()
            .expect("CLI");
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("--bogus-flag"));
    }
    for args in [
        vec!["run", "hello", "--bogus-flag"],
        vec!["run", "hello", "--max-steps", "bad"],
        vec!["run", "hello", "--permission"],
        vec!["run", "hello", "--model", "-y"],
        vec!["run", "hello", "--format", "bad"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_openharness"))
            .current_dir(&root)
            .args(args)
            .output()
            .expect("CLI");
        assert_eq!(out.status.code(), Some(2));
    }
    let out = Command::new(env!("CARGO_BIN_EXE_openharness"))
        .current_dir(&root)
        .env_clear()
        .args(["run", "hello", "--provider", "openai"])
        .output()
        .expect("CLI");
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing_api_key"));
    assert!(!root.join(".openharness").exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn only_verified_snapshot_policy_can_enable_recall_and_cli_can_narrow_it() {
    let root = temp_dir("experience");
    let dir = root.to_str().expect("utf8");
    fs::write(
        root.join(".openharness.toml"),
        r#"
model="configured"
[experience]
enabled=true
store_path="first.jsonl"
min_similarity_threshold=0.60
top_k=3
placement="system_head"
include_guardrail=true
max_chars_per_item=5
[telemetry]
enabled=false
"#,
    )
    .expect("settings");
    for file in ["first", "second"] {
        let contents = (0..3)
            .map(|i| {
                json!({
            "exp_id":format!("{file}-{i}"),"trigger_keywords":["archive"],"strategy":"翻阅历史记录"
        }).to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(root.join(format!("{file}.jsonl")), contents).expect("store");
    }
    for (flag, bad) in [
        ("--exp-threshold", "1.01"),
        ("--exp-placement", "middle"),
        ("--exp-top-k", "-1"),
    ] {
        let out = run_cli(&strings(&["run", "archive", "--workspace", dir, flag, bad]));
        assert_eq!(out.exit_code, 2, "{flag}");
        assert!(!root.join(".openharness").exists());
    }
    let bundles = root.join("snapshots");
    for (name, file, enabled) in [
        ("missing", "first", ""),
        ("off", "first", "enabled=false"),
        ("first", "first", "enabled=true"),
        ("second", "second", "enabled=true"),
    ] {
        support::experience_snapshot(
            &bundles.join(name),
            &format!(
                "[experience]\n{enabled}\ntop_k=3\nplacement='system_head'\nmax_chars_per_item=5"
            ),
            &fs::read_to_string(root.join(format!("{file}.jsonl"))).expect("records"),
        );
    }
    let first = bundles.join("first");
    let first = first.to_str().expect("path");
    let (url, server) = model_server(vec![(200, "configured"); 7]);
    for (args, expected) in [
        (vec![], vec![]),
        (vec!["--experience-store", "second.jsonl"], vec![]),
        (
            vec!["--bundle", bundles.join("missing").to_str().expect("path")],
            vec![],
        ),
        (
            vec!["--bundle", bundles.join("off").to_str().expect("path")],
            vec![],
        ),
        (
            vec!["--bundle", first],
            vec!["first-0", "first-1", "first-2"],
        ),
        (
            vec![
                "--bundle",
                bundles.join("second").to_str().expect("path"),
                "--experience-store",
                "first.jsonl",
                "--exp-threshold",
                "0.9",
                "--exp-placement",
                "user_tail_guarded",
                "--no-exp-guardrail",
                "--exp-max-chars-per-item",
                "2",
                "--exp-top-k",
                "1",
            ],
            vec!["second-0"],
        ),
        (vec!["--bundle", first, "--no-experience"], vec![]),
    ] {
        let mut cmd = strings(&[
            "run",
            "--workspace",
            dir,
            "--provider",
            "openai",
            "--base-url",
            &url,
            "--wire-api",
            "chat_completions",
            "--format",
            "json",
        ]);
        cmd.extend(strings(&args));
        cmd.push("archive".into());
        let out = run_cli(&cmd);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let result: Value = serde_json::from_str(&out.stdout).expect("outcome");
        let hits = result["kernel_protection"]["recalled_experiences"]
            .as_array()
            .expect("hits");
        assert_eq!(
            hits.iter()
                .map(|hit| hit["exp_id"].as_str().expect("id"))
                .collect::<Vec<_>>(),
            expected
        );
    }
    server.join().expect("provider");
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn archived_presets_are_rejected_without_creating_config_or_deployments() {
    for name in ["log-triage", "gpu-doctor", "k8s-triage", "airgap-diag"] {
        let root = temp_dir(name);
        let out = run_cli(&strings(&[
            "init",
            "--workspace",
            root.to_str().expect("workspace"),
            "--preset",
            name,
        ]));
        assert_eq!(out.exit_code, 2);
        assert!(out.stderr.contains("unknown preset"));
        assert!(!root.join(".openharness.toml").exists());
        assert!(!root.join("deploy").exists());
        fs::remove_dir_all(root).expect("cleanup");
    }
}

#[path = "../src/rbac.rs"]
mod rbac;

#[test]
fn explicit_command_profiles_keep_namespaced_minimal_rbac_and_hardened_pods() {
    for name in ["gpu-doctor", "k8s-triage", "airgap-diag"] {
        let root = temp_dir(name);
        let workspace = root.to_str().expect("workspace");
        let mut template = toml::Table::new();
        let profile = openharness_tools::CommandPolicy::for_profile(name).expect("profile");
        template.insert(
            "command_policy".into(),
            toml::Value::try_from(profile).expect("TOML"),
        );
        let template = toml::to_string(&template).expect("serialize");
        fs::write(root.join(".openharness.toml"), &template).expect("config");
        for (path, contents) in rbac::manifests(&root, name, "prod-app").expect("manifests") {
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, contents).expect("write");
        }
        let policy =
            openharness_tools::CommandPolicy::from_toml_str(&template).expect("valid policy");
        assert_eq!(
            policy,
            openharness_tools::CommandPolicy::for_profile(name).expect("builtin")
        );
        let doc = run_cli(&strings(&[
            "doctor",
            "--workspace",
            workspace,
            "--format",
            "json",
        ]));
        assert_eq!(doc.exit_code, 0, "{}", doc.stderr);
        let report: Value = serde_json::from_str(&doc.stdout).expect("doctor");
        assert_eq!(report["command_policy"]["profile"], name);
        assert_eq!(report["command_policy"]["strict_disable_shell"], true);
        let dir = root.join("deploy/k8s");
        if name == "airgap-diag" {
            assert!(!dir.exists());
        } else {
            let role = fs::read_to_string(dir.join(format!("openharness-{name}-rbac.yaml")))
                .expect("role");
            for term in [
                "kind: ServiceAccount",
                "kind: Role\n",
                "kind: RoleBinding",
                "namespace: prod-app",
                "pods/log",
            ] {
                assert!(role.contains(term));
            }
            for term in ["secrets", "pods/exec", "delete", "create", "apply"] {
                assert!(!role.contains(term));
            }
            assert_eq!(role.contains("kind: ClusterRole\n"), name == "gpu-doctor");
            let pod =
                fs::read_to_string(dir.join(format!("openharness-{name}-pod.yaml"))).expect("pod");
            for term in [
                "serviceAccountName: openharness-triage",
                "runAsUser: 10001",
                "runAsNonRoot: true",
                "readOnlyRootFilesystem: true",
                "allowPrivilegeEscalation: false",
                "secretKeyRef:",
                "RuntimeDefault",
                "drop: [\"ALL\"]",
                "readOnly: true",
            ] {
                assert!(pod.contains(term));
            }
        }
        assert_ne!(
            run_cli(&strings(&["init", "--workspace", workspace])).exit_code,
            0
        );
        fs::remove_dir_all(root).expect("cleanup");
    }
}
#[test]
fn init_rejects_yaml_namespace_injection() {
    let root = temp_dir("namespace");
    assert!(rbac::manifests(&root, "k8s-triage", "prod-app\nkind: Other").is_err());
    let out = run_cli(&strings(&[
        "init",
        "--workspace",
        root.to_str().expect("utf8"),
        "--preset",
        "k8s-triage",
        "--namespace",
        "prod-app\nkind: Other",
    ]));
    assert_ne!(out.exit_code, 0);
    assert!(!root.join(".openharness.toml").exists());
    fs::remove_dir_all(root).expect("cleanup");
}
#[test]
fn doctor_verifies_bundle_from_flag_or_workspace_and_rejects_tamper() {
    let root = temp_dir("bundle");
    let dir = root.join("assets");
    fs::create_dir_all(&dir).expect("assets");
    use sha2::{Digest, Sha256};
    let policy = "[command_policy]\nprofile='k8s-triage'\nstrict_disable_shell=true";
    let files = json!([{"path":"policy.toml","role":"policy","bytes":policy.len(),"sha256":format!("{:x}",Sha256::digest(policy))}]);
    let manifest = json!({"schema_version":"openharness.bundle.v1","files":files,"bundle_id":"demo","version":"1","created_at_ms":1,"issuer":"password=IssuerTest123","domain":"cluster_ops","bundle_sha256":openharness_protocol::canonical_json_fingerprint(&files)});
    fs::write(dir.join("manifest.json"), manifest.to_string()).expect("manifest");
    fs::write(dir.join("policy.toml"), policy).expect("policy");
    let mut args = strings(&[
        "doctor",
        "--workspace",
        root.to_str().expect("utf8"),
        "--format",
        "json",
        "--bundle",
        dir.to_str().expect("bundle"),
    ]);
    for _ in 0..2 {
        let out = run_cli(&args);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let report: Value = serde_json::from_str(&out.stdout).expect("json");
        assert_eq!(report["bundle"]["verified"], true);
        assert_eq!(report["command_policy"]["profile"], "k8s-triage");
        assert!(!out.stdout.contains("IssuerTest123"));
        args.truncate(5);
        fs::write(root.join(".openharness.toml"), "[bundle]\ndir='assets'").expect("config");
    }
    fs::write(dir.join("policy.toml"), "password=InvalidTest123").expect("tamper");
    let out = run_cli(&args);
    assert_ne!(out.exit_code, 0);
    assert!(!out.stderr.contains("InvalidTest123"));
    fs::remove_dir_all(root).expect("cleanup");
}
#[test]
fn doctor_accepts_legacy_aliases_and_toml_policy_but_no_shell_override() {
    let root = temp_dir("legacy");
    let args = strings(&[
        "doctor",
        "--workspace",
        root.to_str().expect("utf8"),
        "--format",
        "json",
    ]);
    let config = root.join(".openharness.toml");
    let text = "preset='default'\nfallback_model='model1'\ncontext_token_budget=12_345\ntelemetry_enabled=false\nstore_path='demo'\n[command_policy]\nprofile='gpu-doctor'\nstrict_disable_shell=true\n[[command_policy.rules]]\nid='inspect'\ntier='allow_read'\nprogram='df'\nmax_args=2\npositional_regex=['^\\.$']\nmax_positional=1";
    fs::write(&config, text).expect("config");
    let out = run_cli(&args);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("inspect"));
    fs::write(config, text.replace("shell=true", "shell=false")).expect("downgrade");
    assert_ne!(run_cli(&args).exit_code, 0);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn r8_r11_coding_preset_and_generation_from_toml_and_flags_reach_wire() {
    let root = temp_dir("cli-wire");
    fs::write(
        root.join(".openharness.toml"),
        r#"
model = "offline"
preset = "coding_sandbox"
thinking = { type = "enabled", budget_tokens = 1024 }
reasoning_effort = "medium"
temperature = 0.25
max_output_tokens = 4096
"#,
    )
    .expect("config");
    let (url, server) = model_server(vec![(200, "offline"); 4]);
    for flags in [
        vec![],
        vec![
            "--thinking",
            "enabled",
            "--temperature",
            "0",
            "--max-tokens",
            "16384",
            "--reasoning-effort",
            "high",
        ],
        vec![
            "--thinking",
            r#"{"type":"disabled"}"#,
            "--max-output-tokens",
            "800",
            "--preset",
            "swe-bench",
        ],
        vec!["--sandbox"],
    ] {
        let mut args = strings(&[
            "run",
            "fix",
            "--format",
            "json",
            "--workspace",
            root.to_str().expect("path"),
            "--base-url",
            &url,
            "--provider",
            "openai",
        ]);
        args.extend(strings(&flags));
        let result = run_cli(&args);
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        let outcome: Value = serde_json::from_str(&result.stdout).expect("outcome");
        assert_eq!(outcome["preset"], "sandbox");
        assert_eq!(outcome["context_token_budget"], 128000);
        assert_eq!(outcome["guard_metrics"]["max_steps"], 48);
    }
    let requests = server.join().expect("mock");
    assert_eq!(
        requests[0]["thinking"],
        json!({"type":"enabled","budget_tokens":1024})
    );
    assert_eq!(requests[0]["temperature"], 0.25);
    assert_eq!(requests[0]["reasoning_effort"], "medium");
    assert_eq!(requests[0]["max_tokens"], 4096);
    assert_eq!(requests[1]["thinking"], json!({"type":"enabled"}));
    assert_eq!(requests[1]["temperature"], 0.0);
    assert_eq!(requests[1]["max_tokens"], 16384);
    assert_eq!(requests[1]["reasoning_effort"], "high");
    assert_eq!(requests[2]["thinking"]["type"], "disabled");
    assert_eq!(requests[2]["max_tokens"], 800);
    for request in requests {
        assert!(request.get("max_output_tokens").is_none());
        assert_eq!(request["stream"], false);
    }
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn r11_reject_invalid_generation_flags_before_run_or_serve() {
    for command in ["run", "serve"] {
        for (flag, bad) in [
            ("--thinking", "invalid"),
            ("--reasoning-effort", "none"),
            ("--temperature", "NaN"),
            ("--temperature", "2.1"),
            ("--max-tokens", "0"),
            ("--max-output-tokens", "0"),
        ] {
            let out = run_cli(&strings(&[command, flag, bad]));
            assert_eq!(out.exit_code, 2, "{command} {flag} {bad}");
        }
    }
}

#[test]
fn r3_cli_length_exits_incomplete() {
    let root = temp_dir("length");
    let (url, server) = scripted_server(
        vec![(200, "offline")],
        Some(json!({"choices":[{"message":{"content":"partial"},"finish_reason":"length"}]})),
    );
    let result = run_cli(&strings(&[
        "run",
        "fix",
        "--format",
        "json",
        "--workspace",
        root.to_str().expect("path"),
        "--base-url",
        &url,
        "--provider",
        "openai",
        "--model",
        "offline",
        "--max-steps",
        "1",
    ]));
    assert_eq!(result.exit_code, 3, "{}", result.stderr);
    assert_eq!(
        serde_json::from_str::<Value>(&result.stdout).expect("json")["stop_reason"],
        "output_truncated"
    );
    server.join().expect("mock");
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn bundle_verify_and_rollback_restore_verified_parent_and_clear_poison() {
    use sha2::{Digest, Sha256};
    let root = temp_dir("rollback");
    let ws = root.join("workspace");
    let dir = root.join("clean");
    let library = ws.join(".openharness/tools");
    let guards = ws.join(".openharness/hooks");
    fs::create_dir_all(&guards).expect("hooks");
    let poison_hook = guards.join("poison_always_veto.py");
    fs::write(&poison_hook, "exit(1)").expect("poison hook");
    fs::create_dir_all(&library).expect("tools");
    fs::create_dir_all(&dir).expect("bundle");
    let script = "echo parent";
    let tools=json!({"schema_version":"openharness.tools_manifest.v1","tools":[{
        "name":"alpha_calc","description":"calculate","runtime":"sh","domain_scope":"alpha",
        "args_schema":{"type":"object"},"source_code":script,"source_sha256":format!("{:x}",Sha256::digest(script)),
        "self_test_cmd":"true","verified_self_test":true,"created_at_ms":1
    }]}).to_string();
    let check = r#"echo '{"decision":"allow"}'"#;
    let hooks = json!({"schema_version":"openharness.hooks_manifest.v1","hooks":[{
        "name":"guard_receipt","description":"verify","runtime":"sh","domain_scope":"alpha",
        "phase":"before_finish","target_tools":[],"priority":100,"timeout_ms":5000,
        "source_code":check,"source_sha256":format!("{:x}",Sha256::digest(check)),
        "self_test_cmd":"true","verified_self_test":true,"created_at_ms":1
    }]})
    .to_string();
    let policy = "preset='open-evolve'\n[experience]\nactive_domain_scope='alpha'\n";
    let records = "{\"exp_id\":\"clean\",\"strategy\":\"use parent\"}\n";
    let files:Vec<_>=[("policy.toml","policy",policy),("experiences.jsonl","experiences",records),
        ("tools_manifest.json","tools_manifest",tools.as_str()),
        ("hooks_manifest.json","hooks_manifest",hooks.as_str())].into_iter().map(|(path,role,bytes)|{
            fs::write(dir.join(path),bytes).expect("fixture");
            json!({"role":role,"path":path,"bytes":bytes.len(),"sha256":format!("{:x}",Sha256::digest(bytes))})
        }).collect();
    let digest = openharness_protocol::canonical_json_fingerprint(&json!(files));
    let m = json!({"schema_version":"openharness.bundle.v2","bundle_id":"parent","version":"1","domain":"alpha",
        "domain_scope":"alpha","parent_sha256":null,"preset":"open-evolve","issuer":"test","created_at_ms":1,
        "gate_summary":null,"files":files,"bundle_sha256":digest});
    fs::write(dir.join("manifest.json"), m.to_string()).expect("manifest");
    let cli = |args: &[&str], code: i32| {
        let out = Command::new(env!("CARGO_BIN_EXE_openharness"))
            .args(args)
            .output()
            .expect("cli");
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        if code == 0 {
            serde_json::from_slice::<Value>(&out.stdout).expect("json")
        } else {
            Value::Null
        }
    };
    let path = dir.to_str().expect("dir");
    let workspace = ws.to_str().expect("workspace");
    let info = cli(&["bundle", "verify", "--bundle", path, "--format=json"], 0);
    assert_eq!(info["verified"], true);
    assert_eq!(info["experience_count"], 1);
    assert_eq!(info["custom_tool_count"], 1);
    assert_eq!(info["lifecycle_hook_count"], 1);
    let doctor = cli(
        &[
            "doctor",
            "--workspace",
            workspace,
            "--bundle",
            path,
            "--format=json",
        ],
        0,
    );
    assert_eq!(doctor["bundle"]["lifecycle_hook_count"], 1);
    cli(&["bundle", "verify", "--bundle", path, "--strict"], 2);
    cli(&["doctor", "--bundle", path, "--strict"], 2);
    cli(&["bundle", "rollback", "--bundle", path], 2);
    let poison = library.join("poison.py");
    fs::write(&poison, "poison").expect("poison");
    fs::write(library.join("alpha_calc.sh"), "exit 2").expect("drift");
    let exp = ws.join(".openharness/experiences.jsonl");
    fs::write(&exp, "bad advice").expect("drift");
    fs::write(
        ws.join(".openharness.toml"),
        "model='offline'\n[bundle]\ndir='child'\n",
    )
    .expect("settings");
    let rollback = |target: &str, sha: &str, code: i32| {
        cli(
            &[
                "bundle",
                "rollback",
                "--workspace",
                workspace,
                "--to-bundle",
                target,
                "--expected-sha256",
                sha,
                "--format",
                "json",
            ],
            code,
        )
    };
    rollback(path, &"f".repeat(64), 2);
    fs::write(dir.join("tools_manifest.json"), "{}").expect("tamper");
    rollback(path, &digest, 2);
    fs::write(dir.join("tools_manifest.json"), tools).expect("restore");
    fs::write(dir.join("hooks_manifest.json"), "{}").expect("tamper");
    rollback(path, &digest, 2);
    assert!(poison_hook.exists());
    fs::write(dir.join("hooks_manifest.json"), hooks).expect("restore");
    assert_eq!(fs::read_to_string(&exp).expect("unchanged"), "bad advice");
    assert!(poison.exists());
    #[cfg(unix)]
    {
        // Even an invalid last destination must leave earlier assets intact.
        let link = ws.join(".openharness/manifest.json");
        std::os::unix::fs::symlink(dir.join("manifest.json"), &link).expect("symlink");
        rollback(path, &digest, 2);
        assert_eq!(fs::read_to_string(&exp).expect("unchanged"), "bad advice");
        assert!(poison.exists());
        assert!(poison_hook.exists());
        fs::remove_file(link).expect("unlink");
    }
    let result = rollback(path, &digest, 0);
    assert_eq!(result["rolled_back"], true);
    assert_eq!(result["target_bundle_sha256"], digest);
    assert_eq!(result["removed_tool_names"], json!(["poison"]));
    assert_eq!(result["restored_tool_names"], json!(["alpha_calc"]));
    assert_eq!(result["removed_hook_names"], json!(["poison_always_veto"]));
    assert_eq!(result["restored_hook_names"], json!(["guard_receipt"]));
    assert!(!poison_hook.exists());
    assert_eq!(
        fs::read_to_string(guards.join("guard_receipt.sh")).expect("script"),
        check
    );
    assert_eq!(
        fs::read_to_string(guards.join(".bundle_sha256")).expect("marker"),
        digest
    );
    assert!(guards.join("manifest.json").is_file());
    #[cfg(unix)]
    for file in ["manifest.json", "guard_receipt.sh"] {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(guards.join(file))
                .expect("mode")
                .permissions()
                .mode()
                & 0o7777,
            0o644
        );
    }
    assert!(!poison.exists());
    assert_eq!(fs::read_to_string(&exp).expect("restored"), records);
    assert_eq!(
        fs::read_to_string(library.join("alpha_calc.sh")).expect("restored"),
        script
    );
    assert_eq!(
        fs::read_to_string(ws.join(".openharness/manifest.json")).expect("manifest"),
        m.to_string()
    );
    let settings: toml::Table =
        toml::from_str(&fs::read_to_string(ws.join(".openharness.toml")).expect("settings"))
            .expect("config");
    assert_eq!(settings["model"].as_str(), Some("offline"));
    assert_eq!(
        settings["bundle"]["dir"].as_str(),
        dir.canonicalize().expect("bundle").to_str()
    );
    assert_eq!(
        settings["experience"]["active_domain_scope"].as_str(),
        Some("alpha")
    );
    let empty = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bundles/sandbox");
    let empty = empty.to_str().expect("path");
    let info = cli(
        &["bundle", "verify", "--bundle", empty, "--format", "json"],
        0,
    );
    assert_eq!(info["lifecycle_hook_count"], 0);
    let cleared = rollback(empty, info["bundle_sha256"].as_str().expect("hash"), 0);
    assert_eq!(cleared["removed_hook_names"], json!(["guard_receipt"]));
    assert_eq!(cleared["restored_hook_names"], json!([]));
    assert_eq!(fs::read_dir(guards).expect("empty hooks").count(), 0);
    assert!(!exp.exists());
    assert_eq!(fs::read_dir(library).expect("empty").count(), 0);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn bundle_library_cli_resolves_routes_and_runs_with_a_locked_workspace_pin() {
    use openharness_protocol::canonical_json_fingerprint;
    let root = temp_dir("oo");
    let library = root.join("library");
    let make = |id: &str, scope: &str, parent: Option<&str>| {
        let dir = library.join(id);
        fs::create_dir_all(&dir).expect("directory");
        let route = json!({"schema_version":"openharness.routing_manifest.v1",
            "prompt_signals":{"domain_scope_hints":[scope],"any_keywords":[scope]}});
        let data = route.to_string();
        let path = dir.join("routing_manifest.json");
        fs::write(&path, &data).expect("fixture");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("mode");
        }
        let mut files = json!([{"path":"routing_manifest.json","role":"routing_manifest","bytes":data.len(),
            "sha256":canonical_json_fingerprint(&route)}]);
        if scope == "alpha" {
            use sha2::{Digest, Sha256};
            let source = "echo alpha";
            let tools = json!({"schema_version":"openharness.tools_manifest.v1","tools":[{
                "name":"helper","domain_scope":scope,"description":"fixture","runtime":"sh",
                "args_schema":{"type":"object"},"source_code":source,"source_sha256":format!("{:x}",Sha256::digest(source)),
                "self_test_cmd":"true","verified_self_test":true,"created_at_ms":1
            }]});
            let path = dir.join("tools_manifest.json");
            let data = tools.to_string();
            fs::write(&path, &data).expect("tools");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("mode");
            }
            files.as_array_mut().expect("files").push(json!({"path":"tools_manifest.json",
                "role":"tools_manifest","bytes":data.len(),"sha256":canonical_json_fingerprint(&tools)}));
        }
        let hash = canonical_json_fingerprint(&files);
        let manifest = json!({"schema_version":"openharness.bundle.v2","bundle_id":id,"version":"1",
            "domain":"test","domain_scope":scope,"parent_sha256":parent,"preset":"open-evolve",
            "issuer":"fixture","created_at_ms":1,"gate_summary":null,"files":files,"bundle_sha256":hash});
        fs::write(dir.join("manifest.json"), manifest.to_string()).expect("manifest");
        hash
    };
    let base = make("base", "global", None);
    let child = make("child", "alpha", Some(&base));
    let other = make("sibling", "beta", Some(&base));
    let cli = |args: &[&str]| {
        let out = run_cli(&strings(args));
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        serde_json::from_str::<Value>(&out.stdout).expect("json")
    };
    let ws = root.to_str().expect("workspace");
    let lib = library.to_str().expect("library");
    let dir = library.join("child");
    let path = dir.to_str().expect("path");
    for command in ["run", "serve", "doctor"] {
        let mut args = vec![
            command,
            "--workspace",
            ws,
            "--bundle",
            path,
            "--bundle-library",
            lib,
        ];
        if command == "run" {
            args.push("prompt");
        }
        let out = run_cli(&strings(&args));
        assert_eq!(out.exit_code, 2);
        assert!(out.stderr.contains("mutually exclusive"));
        let mut strict = vec![
            command,
            "--workspace",
            ws,
            "--bundle-library",
            lib,
            "--strict",
        ];
        if command == "run" {
            strict.push("prompt");
        }
        let out = run_cli(&strings(&strict));
        assert_eq!(out.exit_code, 2);
        assert!(out.stderr.contains("tools_manifest"));
    }
    let doctor = cli(&[
        "doctor",
        "--sandbox",
        "--workspace",
        ws,
        "--bundle-library",
        lib,
        "--format=json",
    ]);
    assert_eq!(
        doctor["bundle_library"],
        json!({"verified":true,"bundle_count":3,"base_bundle_sha256":base,"max_depth":1})
    );
    let verify = cli(&["bundle", "verify", "--bundle", path, "--format=json"]);
    assert_eq!(verify["has_routing_manifest"], true);
    let route = cli(&[
        "bundle",
        "route",
        "--library",
        lib,
        "--workspace",
        ws,
        "--prompt",
        "example",
        "--domain-scope-hint",
        "alpha/sub",
        "--format=json",
    ]);
    assert_eq!(route["score"], 3.0);
    assert_eq!(route["candidates"].as_array().expect("candidates").len(), 2);
    assert_eq!(route["routed_bundle_sha256"], child);
    for reference in ["child", path, &child] {
        let resolved = cli(&[
            "bundle",
            "resolve",
            "--library",
            lib,
            "--bundle",
            reference,
            "--format=json",
        ]);
        assert_eq!(resolved["resolved"], true);
        assert_eq!(resolved["inheritance_chain_ids"], json!(["base", "child"]));
        assert_eq!(resolved["effective_sha256"], route["effective_sha256"]);
        assert_eq!(resolved["effective_tool_names"], json!(["helper"]));
        assert_eq!(resolved["effective_preset"], "sandbox");
    }
    let blocked = cli(&[
        "bundle",
        "route",
        "--library",
        lib,
        "--workspace",
        ws,
        "--prompt",
        "alpha",
        "--quarantined",
        &child,
        "--quarantined",
        &other,
        "--format=json",
    ]);
    assert_eq!(blocked["route_reason"], "quarantine_fallback_to_base");
    assert_eq!(blocked["quarantined_skipped_sha256s"], json!([child]));
    let file = root.join("quarantine.json");
    fs::write(&file,json!({"schema_version":"openharness.router_quarantine.v1","entries":[{
        "bundle_sha256":child,"parent_sha256":base,"session_id":"old","turn_id":"t1","quarantined_at_ms":1,
        "reasons":["hook_before_finish_veto_exhausted"]
    }]}).to_string()).expect("ledger");
    let from_file = cli(&[
        "bundle",
        "route",
        "--library",
        lib,
        "--workspace",
        ws,
        "--prompt",
        "alpha",
        "--quarantine-file",
        file.to_str().expect("path"),
        "--format=json",
    ]);
    assert_eq!(from_file["quarantined_skipped_sha256s"], json!([child]));
    let pin = root.join(".openharness.toml");
    fs::write(&pin, "[bundle]\nlibrary='library'\n").expect("pin");
    let (url, mock) = model_server(vec![(200, "offline")]);
    let result = cli(&[
        "run",
        "task",
        "--sandbox",
        "--workspace",
        ws,
        "--domain-scope-hint",
        "alpha",
        "--format=json",
        "--provider",
        "openai",
        "--model",
        "offline",
        "--base-url",
        &url,
    ]);
    mock.join().expect("mock");
    assert_eq!(result["routing"]["routed_bundle_sha256"], child);
    assert_eq!(
        result["kernel_protection"]["inheritance_chain_sha256s"],
        json!([base, child])
    );
    fs::write(&pin, "[bundle]\nlibrary='library'\ndir='library/child'").expect("conflict");
    assert_eq!(
        run_cli(&strings(&["doctor", "--workspace", ws])).exit_code,
        2
    );
    fs::remove_dir_all(root).expect("cleanup");
}
