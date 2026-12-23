//! CLI tests for `openharness doctor`, `openharness run`, and `openharness session`.

use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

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
    assert!(payload["tools"]["builtin_count"].as_u64().unwrap_or(0) >= 10);
    assert_eq!(payload["guard_defaults"]["step_budgets"]["engineering"], 24);
    assert_eq!(payload["context_pack_defaults"]["fold_max_bytes"], 16384);
    assert_eq!(payload["context_pack_defaults"]["fold_max_lines"], 200);
    // Must never echo any API key value
    assert!(!out.stdout.contains("sk-"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn run_and_session_inspect_execute_headless_turn_against_local_provider() {
    let root = temp_dir("run");
    let workspace = root.join("workspace");
    let sessions = root.join("sessions");
    fs::create_dir_all(&workspace).expect("workspace");

    // Local OpenAI-compatible mock responding with a single completion
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let mock_addr = listener.local_addr().expect("addr");
    let server = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = serde_json::to_vec(&json!({
                "id": "chatcmpl-cli-1",
                "choices": [{
                    "finish_reason": "stop",
                    "message": {
                        "role": "assistant",
                        "content": "Headless run completed cleanly."
                    }
                }],
                "usage": {"prompt_tokens": 12, "completion_tokens": 6}
            }))
            .expect("json");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(&body);
        }
    });

    let base_url = format!("http://{mock_addr}");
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
