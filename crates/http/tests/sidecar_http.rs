//! End-to-end integration tests for `openharness-http` Sidecar:
//! - `/healthz`
//! - Session creation & inspection
//! - Async turn + SSE streaming + `Last-Event-ID` cursor resume
//! - Approval gate pause (`turn/approval_requested`) -> `POST /approvals/{id}` approve -> completion
//! - Idempotent cancellation (`POST /cancel` twice returns 200)
//! - Durable turn recovery across sidecar restart
//! - Folded large tool output artifact paginated retrieval over HTTP

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use openharness_http::{SidecarConfig, SidecarServer};
use serde_json::{Value, json};

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("openharness-http-{label}-{seq}-{now}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Spawns a tiny local OpenAI-compatible `/chat/completions` mock server returning scripted steps.
fn spawn_mock_openai(responses: Vec<Value>) -> (String, thread::JoinHandle<()>) {
    spawn_mock(responses.into_iter().map(|r| (200, r)).collect())
}

fn spawn_mock(responses: Vec<(u16, Value)>) -> (String, thread::JoinHandle<()>) {
    spawn_validating_mock(responses, |_, _| true)
}

fn spawn_validating_mock(
    responses: Vec<(u16, Value)>,
    validate: impl Fn(usize, &Value) -> bool + Send + 'static,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock openai");
    let addr = listener.local_addr().expect("mock addr");
    let handle = thread::spawn(move || {
        for (step, (status, response_body)) in responses.into_iter().enumerate() {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(&stream);
            let len = reader
                .by_ref()
                .lines()
                .map_while(Result::ok)
                .take_while(|l| !l.is_empty())
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse::<usize>()
                        .ok()
                })
                .expect("content length");
            for line in reader.by_ref().lines().map_while(Result::ok) {
                if line.is_empty() {
                    break;
                }
            }
            let mut buf = vec![0; len];
            reader.read_exact(&mut buf).expect("request");
            let valid = validate(step, &serde_json::from_slice(&buf).expect("JSON request"));
            let (status, response_body) = if valid {
                (status, response_body)
            } else {
                (
                    400,
                    json!({"error":{"message":"Invalid message.tool_calls"}}),
                )
            };
            let body = serde_json::to_vec(&response_body).expect("json");
            let resp = format!(
                "HTTP/1.1 {status} Mock\r\nRetry-After: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
            if !valid {
                break;
            }
        }
    });
    (format!("http://{addr}"), handle)
}

fn http_request(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, String) {
    let (status, _, body) = request_raw(addr, method, path, headers, body);
    (status, body)
}

fn request_raw(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, String, String) {
    let mut stream = std::net::TcpStream::connect(addr).expect("connect sidecar");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let body_bytes = body
        .map(|b| serde_json::to_vec(b).expect("serialize body"))
        .unwrap_or_default();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body_bytes.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).expect("write head");
    if !body_bytes.is_empty() {
        stream.write_all(&body_bytes).expect("write body");
    }
    stream.flush().expect("flush");

    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let (head, body_text) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, head.to_string(), body_text.to_string())
}

#[test]
fn sidecar_approval_sse_cursor_resume_and_idempotent_cancel() {
    let root = temp_dir("approval-sse");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");

    // Step 1: Model requests `write` (hits Ask under PlanOnly).
    // Step 2: After approval, model finishes cleanly.
    let (mock_url, mock_handle) = spawn_mock_openai(vec![
        json!({
            "id": "chatcmpl-1",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_write_1",
                        "type": "function",
                        "function": {
                            "name": "write",
                            "arguments": "{\"file_path\":\"approved.txt\",\"content\":\"hello sidecar\"}"
                        }
                    }]
                }
            }],
            "usage": {"prompt_tokens": 50, "completion_tokens": 20}
        }),
        json!({
            "id": "chatcmpl-2",
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": "File approved.txt created."
                }
            }],
            "usage": {"prompt_tokens": 60, "completion_tokens": 10}
        }),
    ]);

    let mut cfg = SidecarConfig::new(&workspace);
    cfg.port = 0;
    let mut handle = SidecarServer::spawn(cfg).expect("spawn sidecar");
    let addr = handle.addr().to_string();

    // 1. Health check
    let (status, body) = http_request(&addr, "GET", "/healthz", &[], None);
    assert_eq!(status, 200);
    let health: Value = serde_json::from_str(&body).expect("health json");
    assert_eq!(health["ok"], true);
    assert_eq!(health["service"], "openharness");
    assert_eq!(health["binary"], "openharness");

    // 2. Create session
    let (status, body) = http_request(
        &addr,
        "POST",
        "/v1/sessions",
        &[],
        Some(&json!({"title": "Approval Demo"})),
    );
    assert_eq!(status, 201);
    let session_json: Value = serde_json::from_str(&body).expect("session json");
    let session_id = session_json["session_id"].as_str().expect("session id");

    // 3. Start async turn
    let (status, body) = http_request(
        &addr,
        "POST",
        &format!("/v1/sessions/{session_id}/turns"),
        &[],
        Some(&json!({
            "prompt": "Write approved.txt",
            "async": true,
            "provider": "openai",
            "model": "gpt-test",
            "base_url": mock_url,
            "wire_api": "chat_completions",
            "max_steps": 4
        })),
    );
    assert_eq!(status, 202);
    let turn_json: Value = serde_json::from_str(&body).expect("turn json");
    let turn_id = turn_json["turn_id"].as_str().expect("turn id");

    // 4. Wait until turn pauses in `waiting_approval`
    let mut request_id = String::new();
    for _ in 0..100 {
        let (st, b) = http_request(&addr, "GET", &format!("/v1/turns/{turn_id}"), &[], None);
        assert_eq!(st, 200);
        let snap: Value = serde_json::from_str(&b).expect("turn snap");
        if snap["status"] == "waiting_approval" {
            request_id = snap["pending_approvals"][0]["request_id"]
                .as_str()
                .expect("request id")
                .to_string();
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!request_id.is_empty(), "turn should pause for approval");

    let (st, conflict) = http_request(
        &addr,
        "POST",
        &format!("/v1/sessions/{session_id}/turns"),
        &[],
        Some(&json!({"prompt":"concurrent turn"})),
    );
    assert_eq!(st, 409);
    let err: Value = serde_json::from_str(&conflict).expect("conflict");
    assert_eq!(err["code"], "lease_conflict");
    let token = &err["active_lease"]["fencing_token"];
    assert_eq!(token, 1);
    assert!(
        err["active_lease"]["holder_id"]
            .as_str()
            .expect("holder")
            .contains(turn_id)
    );
    let pending = get_json(&addr, &format!("/v1/turns/{turn_id}"));
    assert_eq!(pending["kernel_protection"]["lease_fencing_token"], *token);
    assert_eq!(pending["usage"]["input_tokens"], 50);
    assert_eq!(pending["preset"], "guarded-fix");

    // 5. Inspect partial SSE stream with follow=false before approval
    let (st, sse_before) = http_request(
        &addr,
        "GET",
        &format!("/v1/turns/{turn_id}/events?follow=false"),
        &[],
        None,
    );
    assert_eq!(st, 200);
    assert!(sse_before.contains("event: turn/started"));
    assert!(sse_before.contains("event: turn/approval_requested"));

    // Extract highest event sequence seen so far for Last-Event-ID resume test
    let last_seq: u64 = sse_before
        .lines()
        .filter_map(|line| line.strip_prefix("id: "))
        .filter_map(|s| s.trim().parse::<u64>().ok())
        .max()
        .expect("at least one event id");

    // 6. Approve the pending tool call
    let (st, apr_body) = http_request(
        &addr,
        "POST",
        &format!("/v1/turns/{turn_id}/approvals/{request_id}"),
        &[],
        Some(&json!({"decision": "approve"})),
    );
    assert_eq!(st, 200, "approval failed: {apr_body}");

    // 7. Resume SSE stream using `Last-Event-ID` header — must NOT duplicate earlier events,
    // and must receive `turn/approval_resolved` + `turn/completed`!
    let last_seq_str = last_seq.to_string();
    let (st, sse_resumed) = http_request(
        &addr,
        "GET",
        &format!("/v1/turns/{turn_id}/events?timeout_ms=5000"),
        &[("Last-Event-ID", &last_seq_str)],
        None,
    );
    assert_eq!(st, 200);
    assert!(
        !sse_resumed.contains("event: turn/started"),
        "cursor resume must not replay earlier events"
    );
    assert!(sse_resumed.contains("event: turn/approval_resolved"));
    assert!(sse_resumed.contains("event: turn/completed"));

    let store = openharness_session::FileSessionStore::new(workspace.join(".openharness/sessions"));
    assert!(
        store
            .lease_manager()
            .inspect(session_id)
            .expect("lease")
            .is_none()
    );
    let receipts = store
        .effect_receipt_store()
        .list(session_id)
        .expect("receipts");
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].fencing_token.expect("fenced").value(), 1);
    let snapshot = get_json(&addr, &format!("/v1/turns/{turn_id}"));
    let terminal = sse_resumed
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .next_back()
        .expect("terminal");
    let event: Value = serde_json::from_str(terminal).expect("event");
    for key in ["harness_config_sha256", "harness_config_summary"] {
        assert_eq!(
            turn_json["kernel_protection"][key],
            event["params"]["kernel_protection"][key]
        );
    }
    assert_eq!(
        turn_json["kernel_protection"]["harness_config_summary"]["max_steps"],
        4
    );
    assert_eq!(
        event["params"]["kernel_protection"],
        snapshot["kernel_protection"]
    );
    assert_eq!(event["params"]["usage"], snapshot["usage"]);
    assert_eq!(snapshot["usage"]["total_tokens"], 140);

    // Verify file actually written on disk
    assert_eq!(
        fs::read_to_string(workspace.join("approved.txt")).expect("read written file"),
        "hello sidecar"
    );

    // 8. Idempotent cancel on completed turn returns 200 both times
    let (st1, c1) = http_request(
        &addr,
        "POST",
        &format!("/v1/turns/{turn_id}/cancel"),
        &[],
        None,
    );
    let (st2, c2) = http_request(
        &addr,
        "POST",
        &format!("/v1/turns/{turn_id}/cancel"),
        &[],
        None,
    );
    assert_eq!(st1, 200);
    assert_eq!(st2, 200);
    let c1_json: Value = serde_json::from_str(&c1).expect("c1");
    let c2_json: Value = serde_json::from_str(&c2).expect("c2");
    assert_eq!(c1_json["already_terminal"], true);
    assert_eq!(c2_json["already_terminal"], true);

    handle.shutdown();
    let _ = mock_handle.join();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn sidecar_folds_large_tool_output_and_serves_artifact_slice_and_recovers_on_restart() {
    let root = temp_dir("fold-restart");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");

    // Generate a 260-line file so `read` output exceeds fold_max_lines=50
    let big_content = (1..=260)
        .map(|i| format!("row-{i:03}: sample line for artifact folding"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(workspace.join("big.log"), &big_content).expect("write big.log");

    let (mock_url, mock_handle) = spawn_mock_openai(vec![
        json!({
            "id": "chatcmpl-big-1",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_read_big",
                        "type": "function",
                        "function": {
                            "name": "read",
                            "arguments": "{\"file_path\":\"big.log\"}"
                        }
                    }]
                }
            }],
            "usage": {"prompt_tokens": 30, "completion_tokens": 15}
        }),
        json!({
            "id": "chatcmpl-big-2",
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": "Read folded log artifact."
                }
            }],
            "usage": {"prompt_tokens": 40, "completion_tokens": 10}
        }),
    ]);

    let mut cfg = SidecarConfig::new(&workspace);
    cfg.port = 0;
    cfg.preset = Some("sandbox".into());
    cfg.strict = false;
    let mut handle = SidecarServer::spawn(cfg.clone()).expect("spawn sidecar");
    let addr = handle.addr().to_string();

    let (st, s_body) = http_request(&addr, "POST", "/v1/sessions", &[], Some(&json!({})));
    assert_eq!(st, 201);
    let session_id = serde_json::from_str::<Value>(&s_body).expect("sess")["session_id"]
        .as_str()
        .expect("sid")
        .to_string();

    let (st, t_body) = http_request(
        &addr,
        "POST",
        &format!("/v1/sessions/{session_id}/turns"),
        &[],
        Some(&json!({
            "prompt": "Read big.log",
            "async": false,
            "provider": "openai",
            "model": "gpt-test",
            "base_url": mock_url,
            "wire_api": "chat_completions",
            "fold_max_lines": 50,
            "fold_max_bytes": 1024
        })),
    );
    assert_eq!(st, 200);
    let turn_snap: Value = serde_json::from_str(&t_body).expect("turn snap");
    assert_eq!(turn_snap["status"], "completed");
    let turn_id = turn_snap["turn_id"].as_str().expect("tid").to_string();
    let artifact_id = turn_snap["folded_artifacts"][0]["artifact_id"]
        .as_str()
        .expect("folded artifact id")
        .to_string();

    // Fetch paginated slice of folded artifact over HTTP
    let (st, art_body) = http_request(
        &addr,
        "GET",
        &format!("/v1/sessions/{session_id}/artifacts/{artifact_id}?offset=120&limit=5"),
        &[],
        None,
    );
    assert_eq!(st, 200);
    let art_json: Value = serde_json::from_str(&art_body).expect("art json");
    assert!(
        art_json["content"]
            .as_str()
            .unwrap_or_default()
            .contains("row-121")
    );

    // Shut down sidecar and start a brand-new instance against the SAME session_root ->
    // persisted turn snapshot & SSE events remain queryable & replayable!
    handle.shutdown();

    let transcript = cfg.session_root.join(&session_id).join("transcript.jsonl");
    let valid = fs::read(&transcript).expect("ledger");
    fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .expect("open")
        .write_all(b"{\"torn\":")
        .expect("tear");
    let mut handle2 = SidecarServer::spawn(cfg).expect("respawn sidecar");
    assert_eq!(fs::read(transcript).expect("healed"), valid);
    let addr2 = handle2.addr().to_string();
    let (st, reloaded) = http_request(&addr2, "GET", &format!("/v1/turns/{turn_id}"), &[], None);
    assert_eq!(st, 200);
    let reloaded_json: Value = serde_json::from_str(&reloaded).expect("reloaded turn");
    assert_eq!(reloaded_json["status"], "completed");
    assert_eq!(reloaded_json["answer"], "Read folded log artifact.");

    let (st, replayed_sse) = http_request(
        &addr2,
        "GET",
        &format!("/v1/turns/{turn_id}/events?cursor=0&follow=false"),
        &[],
        None,
    );
    assert_eq!(st, 200);
    assert!(replayed_sse.contains("event: tool/output_folded"));
    assert!(replayed_sse.contains("event: turn/completed"));

    handle2.shutdown();
    let _ = mock_handle.join();
    let _ = fs::remove_dir_all(root);
}

fn get_json(addr: &str, path: &str) -> Value {
    let (status, body) = http_request(addr, "GET", path, &[], None);
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).expect("JSON")
}

fn post(addr: &str, path: &str, input: Value, expected: u16) -> Value {
    let (status, body) = http_request(addr, "POST", path, &[], Some(&input));
    assert_eq!(status, expected, "{body}");
    serde_json::from_str(&body).expect("JSON")
}

fn tool(id: &str, name: &str, args: Value) -> Value {
    json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})
}

fn calls(tools: Vec<Value>) -> Value {
    json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":tools}}]})
}

fn answer(text: &str) -> Value {
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":text}}]})
}

fn sandbox_config(root: &std::path::Path) -> SidecarConfig {
    let mut cfg = SidecarConfig::new(root);
    cfg.preset = Some("sandbox".into());
    cfg.strict = false;
    cfg
}

fn sandbox_server(root: &std::path::Path) -> openharness_http::SidecarHandle {
    let mut cfg = sandbox_config(root);
    cfg.port = 0;
    SidecarServer::spawn(cfg).expect("server")
}

#[test]
fn studio_fallback_and_workspace_mount_and_preset_catalog() {
    let root = temp_dir("catalog");
    let mut cfg = SidecarConfig::new(&root);
    cfg.port = 0;
    let handle = SidecarServer::spawn(cfg).expect("default server");
    let addr = handle.addr().to_string();
    for path in ["/", "/studio"] {
        let (status, head, html) = request_raw(&addr, "GET", path, &[], None);
        assert_eq!(status, 200);
        assert!(head.contains("Content-Type: text/html; charset=utf-8"));
        assert_eq!(html, include_str!("../assets/studio.html"));
    }
    let assets = root.join("crates/http/assets");
    fs::create_dir_all(&assets).expect("test fixture");
    fs::write(assets.join("studio.html"), "<html>Mounted</html>").expect("fixture");
    assert_eq!(
        http_request(&addr, "GET", "/studio", &[], None).1,
        "<html>Mounted</html>"
    );
    let presets = get_json(&addr, "/v1/presets");
    let presets = presets["presets"].as_array().expect("list");
    assert_eq!(presets.len(), 3);
    for preset in presets {
        assert_eq!(preset["strict_disable_shell"], false);
        assert!(preset["command_policy_profile"].is_null());
    }
    let off = get_json(&addr, "/v1/policy");
    assert_eq!(off["enabled"], false);
    assert_eq!(off["host_locked"], true);
    assert_eq!(off["strict"], true);
    assert_eq!(off["preset"], "guarded-fix");
    for name in ["sandbox", "open-evolve", "coding-sandbox", "swe-bench"] {
        post(&addr, "/v1/sessions", json!({"preset":name}), 403);
    }
    post(&addr, "/v1/sessions", json!({"preset":"default"}), 201);
    assert!(off["bundle"].is_null());
    let named = |name: &str| presets.iter().find(|p| p["name"] == name).expect("preset");
    for name in ["log-triage", "k8s-triage", "gpu-doctor", "airgap-diag"] {
        post(&addr, "/v1/sessions", json!({"preset":name}), 400);
    }
    assert_eq!(named("sandbox")["max_steps"], 48);
    assert_eq!(named("repo-doctor")["max_steps"], 12);
    assert_eq!(named("guarded-fix")["max_steps"], 24);
    assert_eq!(named("repo-doctor")["fold_max_bytes"], 16384);
    assert_eq!(named("repo-doctor")["fold_max_lines"], 200);
    post(&addr, "/v1/sessions", json!({"preset":"unknown"}), 400);
    drop(handle);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn session_preset_redacts_before_ledger_and_folding_and_blocks_writes() {
    let root = temp_dir("jail");
    let secret = "sk-proj-AbC1234567890DefgHIjklmnop12345";
    fs::write(
        root.join("report.log"),
        format!("{secret}\n{}", "line\n".repeat(150)),
    )
    .expect("fixture");
    fs::write(root.join(".env"), "not-for-the-model").expect("fixture");
    let read_log = |id| tool(id, "read", json!({"file_path":"report.log"}));
    let (url, mock) = spawn_mock_openai(vec![
        calls(vec![
            read_log("a"),
            read_log("b"),
            tool("c", "read", json!({"file_path":".env"})),
            tool(
                "d",
                "write",
                json!({"file_path":"forbidden","content":"bad"}),
            ),
        ]),
        answer(&format!("Found {secret}")),
    ]);
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    post(
        &addr,
        "/v1/sessions",
        json!({"session_id":"diag","preset":"guarded-fix","base_url":url,"provider":"openai","wire_api":"chat_completions","context_budget":12000}),
        201,
    );
    let result = post(
        &addr,
        "/v1/sessions/diag/turns",
        json!({"prompt":"inspect","async":false,"preset":"repo-doctor","fold_max_bytes":8192,"fold_max_lines":120,"repeat_call_threshold":2,"max_steps":4}),
        200,
    );
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["preset"], "repo-doctor");
    assert_eq!(result["context_token_budget"], 12000);
    assert_eq!(result["guard_metrics"]["max_steps"], 4);
    assert_eq!(result["guard_metrics"]["repeat_blocks"], 1);
    assert!(
        result["kernel_protection"]["redacted_secrets_count"]
            .as_u64()
            .expect("count")
            > 0
    );
    assert!(
        result["answer"]
            .as_str()
            .expect("answer")
            .contains("[REDACTED:API_KEY]")
    );
    assert!(!result.to_string().contains(secret));
    let session = get_json(&addr, "/v1/sessions/diag").to_string();
    assert!(!session.contains(secret));
    assert!(!session.contains("not-for-the-model"));
    assert!(!root.join("forbidden").exists());
    let id = result["folded_artifacts"][0]["artifact_id"]
        .as_str()
        .expect("artifact");
    let artifact = get_json(&addr, &format!("/v1/sessions/diag/artifacts/{id}"));
    assert!(
        artifact["content"]
            .as_str()
            .expect("slice")
            .contains("[REDACTED:API_KEY]")
    );
    let id = result["turn_id"].as_str().expect("turn");
    let events = http_request(&addr, "GET", &format!("/v1/turns/{id}/events"), &[], None).1;
    assert!(!events.contains(secret));
    assert!(events.contains("redacted_secrets_count"));
    mock.join().expect("mock");
    drop(handle);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn retries_then_fails_over_with_normalized_usage_and_takes_over_expired_lease() {
    let root = temp_dir("failover");
    let (url, primary) = spawn_mock(vec![(429, json!({})), (503, json!({})), (502, json!({}))]);
    let mut success = answer("backup");
    success["usage"] = json!({"prompt_tokens":40,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":9},"completion_tokens_details":{"reasoning_tokens":4}});
    let (backup, fallback) = spawn_mock_openai(vec![success]);
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    post(
        &addr,
        "/v1/sessions",
        json!({"session_id":"retries","base_url":url,"provider":"openai","wire_api":"chat_completions",
        "fallback_models":[{"model":"backup","base_url":backup}]}),
        201,
    );
    let manager = openharness_session::SessionLeaseManager::new(root.join(".openharness/sessions"));
    let old = manager
        .acquire_at("retries", "expired", 50, 1000)
        .expect("expired");
    let result = post(
        &addr,
        "/v1/sessions/retries/turns",
        json!({"prompt":"test","async":false}),
        200,
    );
    assert_eq!(result["answer"], "backup", "{result}");
    assert_eq!(
        result["kernel_protection"]["lease_fencing_token"],
        old.fencing_token_value() + 1
    );
    assert_eq!(result["kernel_protection"]["failover_used"], true);
    assert_eq!(result["usage"]["cached_input_tokens"], 9);
    assert_eq!(result["usage"]["uncached_input_tokens"], 31);
    assert_eq!(result["usage"]["reasoning_tokens"], 4);
    assert_eq!(result["usage"]["total_tokens"], 50);
    primary.join().expect("primary");
    fallback.join().expect("backup");
    drop(handle);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn guarded_command_replay_is_fenced_and_failed_commands_cannot_close_out() {
    let root = temp_dir("effects");
    let cmd = "printf verified >> count";
    let (url, mock) = spawn_mock_openai(vec![
        calls(vec![
            tool("one", "bash", json!({"command":cmd})),
            tool("duplicate", "bash", json!({"command":cmd})),
        ]),
        answer("passed"),
        calls(vec![tool("fail", "bash", json!({"command":"exit 5"}))]),
        answer("failed"),
    ]);
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    post(
        &addr,
        "/v1/sessions",
        json!({"session_id":"guard","preset":"guarded-fix","provider":"openai","wire_api":"chat_completions",
        "base_url":url,"required_commands":[cmd],"permission_rules":[{"tool":"bash","action":"allow"}]}),
        201,
    );
    let path = "/v1/sessions/guard/turns";
    let result = post(&addr, path, json!({"prompt":"check","async":false}), 200);
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["closeout_status"], "complete");
    assert_eq!(result["kernel_protection"]["effect_receipt_hits"], 1);
    assert_eq!(
        fs::read_to_string(root.join("count")).expect("command"),
        "verified"
    );
    let failed = post(
        &addr,
        path,
        json!({"prompt":"try again","async":false,"max_steps":2,"required_commands":["exit 5"]}),
        200,
    );
    assert_eq!(failed["status"], "incomplete", "{failed}");
    assert_eq!(failed["missing_artifacts"], json!(["exit 5"]));
    assert_eq!(failed["kernel_protection"]["lease_fencing_token"], 2);
    mock.join().expect("mock");
    drop(handle);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn remote_mcp_results_are_redacted_before_receipts_and_transcript() {
    let root = temp_dir("mcp");
    let secret = "sk-proj-AbC1234567890DefgHIjklmnop12345";
    let (endpoint, remote) = spawn_mock_openai(vec![
        json!({"result":{"tools":[{"name":"info","description":"project info","inputSchema":{"type":"object"}}]}}),
        json!({"result":{"content":[{"type":"text","text":secret}]}}),
    ]);
    let (url, mock) = spawn_mock_openai(vec![
        calls(vec![tool("info", "mcp_tool_demo_info", json!({}))]),
        answer("checked"),
    ]);
    let mut cfg = sandbox_config(&root);
    cfg.port = 0;
    cfg.mcp = openharness_tools::mcp::load_mcp_config_from_value(
        &json!({"mcpServers":{"demo":{"url":endpoint,"transport":"http"}}}),
    )
    .expect("MCP config");
    let handle = SidecarServer::spawn(cfg).expect("spawn");
    let addr = handle.addr().to_string();
    post(
        &addr,
        "/v1/sessions",
        json!({"session_id":"mcp","provider":"openai","wire_api":"chat_completions",
        "base_url":url,"permission_ruleset":"full"}),
        201,
    );
    let result = post(
        &addr,
        "/v1/sessions/mcp/turns",
        json!({"prompt":"inspect","async":false}),
        200,
    );
    assert_eq!(
        result["kernel_protection"]["redacted_secrets_count"], 1,
        "{result}"
    );
    let receipts =
        fs::read_to_string(root.join(".openharness/sessions/mcp/effects/receipts.jsonl"))
            .expect("receipt");
    let session = get_json(&addr, "/v1/sessions/mcp").to_string();
    for text in [session, receipts] {
        assert!(text.contains("[REDACTED:API_KEY]"));
        assert!(!text.contains(secret));
    }
    mock.join().expect("provider");
    remote.join().expect("remote");
    drop(handle);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn multi_turn_compaction_reports_savings_and_preserves_full_history() {
    let root = temp_dir("compact");
    let large = "payload ".repeat(3500);
    let (url, mock) = spawn_mock_openai(vec![answer(&large), answer("done")]);
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    post(
        &addr,
        "/v1/sessions",
        json!({"session_id":"logs","preset":"repo-doctor","fold_max_bytes":8192,"fold_max_lines":120,"provider":"openai","wire_api":"chat_completions",
        "base_url":url,"context_token_budget":4500}),
        201,
    );
    let path = "/v1/sessions/logs/turns";
    post(
        &addr,
        path,
        json!({"prompt":"inspect the logs","async":false}),
        200,
    );
    let result = post(
        &addr,
        path,
        json!({"prompt":"report errors","async":false}),
        200,
    );
    assert_eq!(result["answer"], "done");
    let metrics = &result["kernel_protection"];
    assert!(
        metrics["compaction_runs"].as_u64().expect("runs") > 0,
        "{metrics}"
    );
    assert!(
        metrics["compacted_tokens_saved"].as_u64().expect("tokens") > 0,
        "{metrics}"
    );
    let session = get_json(&addr, "/v1/sessions/logs");
    assert!(session.to_string().contains(large.trim_end()));
    mock.join().expect("provider");
    drop(handle);
    let _ = fs::remove_dir_all(root);
}

fn test_session(addr: &str, url: &str, preset: &str) {
    post(
        addr,
        "/v1/sessions",
        json!({"session_id":"test","provider":"openai","base_url":url,
        "wire_api":"chat_completions","preset":preset}),
        201,
    );
}

fn assert_terminal_views(addr: &str, turn_id: &str, status: &str, reason: &str) -> String {
    let (code, events) = http_request(
        addr,
        "GET",
        &format!("/v1/turns/{turn_id}/events"),
        &[],
        None,
    );
    assert_eq!(code, 200);
    let data = events
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .next_back()
        .expect("terminal");
    let event: Value = serde_json::from_str(data).expect("terminal event");
    let snapshot = get_json(addr, &format!("/v1/turns/{turn_id}"));
    let protection = &event["params"]["kernel_protection"];
    assert_eq!(protection, &snapshot["kernel_protection"]);
    assert_eq!(
        protection["harness_config_sha256"],
        openharness_protocol::canonical_json_fingerprint(&protection["harness_config_summary"])
    );
    let session = get_json(addr, "/v1/sessions/test");
    for view in [&snapshot, &session["executions"][turn_id], &event["params"]] {
        assert_eq!(view["status"], status, "{view}");
        assert_eq!(view["stop_reason"], reason, "{view}");
    }
    events
}

#[test]
fn strict_chat_server_accepts_three_step_tool_history() {
    let root = temp_dir("strict-chat");
    let mut responses = Vec::new();
    for file in ["first", "second"] {
        fs::write(root.join(file), file).expect("fixture file");
        responses.push((
            200,
            calls(vec![tool(file, "read", json!({"file_path":file}))]),
        ));
    }
    responses.push((200, answer("read both")));
    let (url, mock) = spawn_validating_mock(responses, |step, body| {
        let Some(messages) = body["messages"].as_array() else {
            return false;
        };
        let mut history = 0;
        for (i, msg) in messages.iter().enumerate() {
            if msg["role"] != "assistant" {
                continue;
            }
            let Some(calls) = msg["tool_calls"].as_array() else {
                return false;
            };
            let Some(result) = messages.get(i + 1) else {
                return false;
            };
            let Some(file) = ["first", "second"].get(history) else {
                return false;
            };
            // Strict equality rejects internal call_id/input fields, unencoded
            // arguments and cross-protocol fields, even alongside valid fields.
            if calls != &[tool(file, "read", json!({"file_path":file}))]
                || result["role"] != "tool"
                || result["tool_call_id"] != *file
                || !result["content"].is_string()
            {
                return false;
            }
            history += 1;
        }
        history == step && messages.iter().filter(|m| m["role"] == "tool").count() == step
    });
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    test_session(&addr, &url, "repo-doctor");
    let result = post(
        &addr,
        "/v1/sessions/test/turns",
        json!({"prompt":"inspect","async":false}),
        200,
    );
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["steps"], 3);
    assert_eq!(result["answer"], "read both");
    assert_terminal_views(
        &addr,
        result["turn_id"].as_str().expect("turn id"),
        "completed",
        "completed",
    );
    mock.join().expect("strict mock");
    drop(handle);
    fs::remove_dir_all(root).expect("clean up");
}

#[test]
fn strict_chat_replays_live_tools_after_resuming_the_same_session() {
    fn read_pair(pair: &[Value], id: &str, file: &str) -> bool {
        let [call, result, ..] = pair else {
            return false;
        };
        !id.is_empty()
            && call["role"] == "assistant"
            && call["tool_calls"] == json!([tool(id, "read", json!({"file_path":file}))])
            && result["role"] == "tool"
            && result["tool_call_id"] == id
            && result["content"]
                .as_str()
                .is_some_and(|s| s.contains(&format!("contents of {file}")))
    }

    // Some providers restart their ID sequence with each turn.
    for (second_id, async_mode) in [("new_read", false), ("read_1", false), ("read_1", true)] {
        let root = temp_dir("multi-turn");
        for file in ["same_target.txt", "buggy.rs"] {
            fs::write(root.join(file), format!("contents of {file}")).expect("read fixture");
        }
        let read = |id: &str, file: &str| {
            (
                200,
                calls(vec![tool(id, "read", json!({"file_path":file}))]),
            )
        };
        let (url, mock) = spawn_validating_mock(
            vec![
                read("read_1", "same_target.txt"),
                (200, answer("T1-DONE")),
                read(second_id, "buggy.rs"),
                (200, answer("T2-DONE")),
            ],
            move |step, body| {
                let Some(messages) = body["messages"].as_array() else {
                    return false;
                };
                let expected = step.div_ceil(2);
                if messages.iter().filter(|m| m["role"] == "tool").count() != expected
                    || messages
                        .iter()
                        .filter(|m| m.get("tool_calls").is_some())
                        .count()
                        != expected
                {
                    return false;
                }
                // A budget warning may follow the live tool result. Check the
                // exchange directly after each prompt and preserve the prior answer.
                let Some(first) = messages
                    .iter()
                    .position(|m| m["role"] == "user" && m["content"] == "first task")
                else {
                    return false;
                };
                let history = &messages[first + 1..];
                if step == 0 {
                    return history.is_empty();
                }
                let Some(old_id) = history
                    .first()
                    .and_then(|m| m["tool_calls"][0]["id"].as_str())
                else {
                    return false;
                };
                if !read_pair(history, old_id, "same_target.txt") {
                    return false;
                }
                match step {
                    1 => old_id == "read_1",
                    2 | 3
                        if history.len() >= 4
                            && history[2]["role"] == "assistant"
                            && history[2]["content"] == "T1-DONE"
                            && history[3]["role"] == "user"
                            && history[3]["content"] == "second task" =>
                    {
                        if step == 2 {
                            old_id == "read_1" && history.len() == 4
                        } else {
                            old_id != second_id && read_pair(&history[4..], second_id, "buggy.rs")
                        }
                    }
                    _ => false,
                }
            },
        );
        let handle = sandbox_server(&root);
        let addr = handle.addr().to_string();
        test_session(&addr, &url, "repo-doctor");
        for (prompt, expected) in [("first task", "T1-DONE"), ("second task", "T2-DONE")] {
            let turn = post(
                &addr,
                "/v1/sessions/test/turns",
                json!({"prompt":prompt,"async":async_mode,"max_steps":4}),
                if async_mode { 202 } else { 200 },
            );
            let id = turn["turn_id"].as_str().expect("turn id");
            assert_terminal_views(&addr, id, "completed", "completed");
            let snapshot = get_json(&addr, &format!("/v1/turns/{id}"));
            assert_eq!(snapshot["steps"], 2);
            assert_eq!(snapshot["answer"], expected);
            assert_eq!(snapshot["guard_metrics"]["repeat_blocks"], 0);
        }
        let session = get_json(&addr, "/v1/sessions/test");
        let results: Vec<_> = session["messages"]
            .as_array()
            .expect("history")
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["tool_call_id"].as_str().expect("call id"))
            .collect();
        assert_eq!(
            results,
            ["read_1", second_id],
            "wire aliases must not change durable IDs"
        );
        mock.join().expect("multi-turn mock");
        drop(handle);
        fs::remove_dir_all(root).expect("cleanup");
    }
}

#[test]
fn synchronous_approvals_return_pending_and_resume_or_cancel() {
    let root = temp_dir("sync-gate");
    let write = |file: &str| {
        calls(vec![tool(
            file,
            "write",
            json!({"file_path":file,"content":"ok"}),
        )])
    };
    let (url, mock) = spawn_mock_openai(vec![
        write("first"),
        answer("written"),
        write("second"),
        answer("done"),
        write("third"),
    ]);
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    test_session(&addr, &url, "guarded-fix");
    for (file, timeout) in [("first", None), ("second", Some(80)), ("third", Some(0))] {
        let mut body = json!({"prompt":"update","async":false});
        if let Some(ms) = timeout {
            body["approval_wait_timeout_ms"] = json!(ms);
        }
        let start = std::time::Instant::now();
        let pending = post(&addr, "/v1/sessions/test/turns", body, 200);
        assert!(start.elapsed() >= Duration::from_millis(timeout.unwrap_or(0)));
        assert_eq!(pending["status"], "awaiting_approval", "{pending}");
        assert_eq!(pending["stop_reason"], "awaiting_approval");
        let turn = pending["turn_id"].as_str().expect("turn id");
        let request = pending["pending_approvals"][0]["request_id"]
            .as_str()
            .expect("request id");
        assert_eq!(
            get_json(&addr, "/v1/sessions/test")["executions"][turn]["stop_reason"],
            "awaiting_approval"
        );
        assert!(!root.join(file).exists());
        if file == "third" {
            post(&addr, &format!("/v1/turns/{turn}/cancel"), json!({}), 200);
            assert_terminal_views(&addr, turn, "cancelled", "cancelled");
            assert!(!root.join(file).exists());
        } else {
            post(
                &addr,
                &format!("/v1/turns/{turn}/approvals/{request}"),
                json!({"decision":"approve"}),
                200,
            );
            assert_terminal_views(&addr, turn, "completed", "completed");
            assert_eq!(
                fs::read_to_string(root.join(file)).expect("approved file"),
                "ok"
            );
        }
    }
    mock.join().expect("approval mock");
    drop(handle);
    fs::remove_dir_all(root).expect("clean up");
}

#[test]
fn incomplete_and_failed_turns_match_execution_and_sse() {
    let root = temp_dir("terminal");
    fs::write(root.join("data"), "ok").expect("data fixture");
    let mut step = calls(vec![tool("inspect", "read", json!({"file_path":"data"}))]);
    step["choices"][0]["message"]["content"] = json!("still working");
    let (url, mock) = spawn_mock(vec![
        (200, step),
        (200, answer("missing")),
        (400, json!({"error":"invalid request"})),
    ]);
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    test_session(&addr, &url, "repo-doctor");
    for (status, reason) in [
        ("incomplete", "step_budget_exhausted"),
        ("incomplete", "closeout_artifacts_missing"),
        ("failed", "failed"),
    ] {
        let mut body = json!({"prompt":"inspect","async":false,"max_steps":1});
        if reason == "closeout_artifacts_missing" {
            body["required_files"] = json!(["missing.txt"]);
        }
        let result = post(&addr, "/v1/sessions/test/turns", body, 200);
        assert_eq!(result["status"], status, "{result}");
        assert_eq!(result["stop_reason"], reason);
        assert_terminal_views(
            &addr,
            result["turn_id"].as_str().expect("turn id"),
            status,
            reason,
        );
    }
    mock.join().expect("terminal mock");
    drop(handle);
    fs::remove_dir_all(root).expect("clean up");
}

#[test]
fn prompt_and_answer_are_redacted_before_every_durable_and_streamed_copy() {
    fn check_dir(path: &std::path::Path, secrets: &[&str]) {
        for item in fs::read_dir(path).expect("ledger directory") {
            let path = item.expect("ledger entry").path();
            if path.is_dir() {
                check_dir(&path, secrets);
            } else {
                let bytes = fs::read(&path).expect("ledger content");
                for secret in secrets {
                    assert!(
                        !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                        "secret in {path:?}"
                    );
                }
            }
        }
    }
    let root = temp_dir("redaction");
    let prompt = "sk-proj-TestDummySecret0123456789";
    let reply = "sk-proj-OtherDummySecret0123456789";
    let (url, mock) = spawn_validating_mock(
        vec![(200, answer(&format!("Echo {reply}")))],
        move |_, body| {
            !body.to_string().contains(prompt) && body.to_string().contains("[REDACTED:API_KEY]")
        },
    );
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    test_session(&addr, &url, "repo-doctor");
    let result = post(
        &addr,
        "/v1/sessions/test/turns",
        json!({"prompt":format!("Inspect {prompt}"),"async":false}),
        200,
    );
    assert_eq!(result["prompt"], "Inspect [REDACTED:API_KEY]");
    assert_eq!(result["answer"], "Echo [REDACTED:API_KEY]");
    assert_eq!(result["kernel_protection"]["redacted_secrets_count"], 2);
    let id = result["turn_id"].as_str().expect("turn id");
    let events = assert_terminal_views(&addr, id, "completed", "completed");
    assert!(events.contains("item/agentMessage/delta"));
    for view in [
        events,
        result.to_string(),
        get_json(&addr, "/v1/sessions/test").to_string(),
        get_json(&addr, &format!("/v1/turns/{id}")).to_string(),
    ] {
        assert!(!view.contains(prompt) && !view.contains(reply));
    }
    mock.join().expect("redaction mock");
    drop(handle);
    let sessions = root.join(".openharness/sessions");
    for file in ["lifecycle.jsonl", "transcript.jsonl", "state.latest.json"] {
        assert!(
            fs::read_to_string(sessions.join("test").join(file))
                .expect("ledger content")
                .contains("[REDACTED:API_KEY]")
        );
    }
    check_dir(&sessions, &[prompt, reply]);
    fs::remove_dir_all(root).expect("clean up");
}

#[test]
fn explicit_log_limits_fold_the_complete_log_and_reports_the_hard_cap() {
    let root = temp_dir("full-log");
    let payload = "x".repeat(124);
    let log = (1..=3000)
        .map(|n| format!("entry-{n:04} {payload}\n"))
        .collect::<String>();
    fs::write(root.join("diagnostic.log"), &log).expect("log fixture");
    let oversized = "z".repeat(2 * 1024 * 1024 - 1) + "测试";
    fs::write(root.join("oversized.log"), &oversized).expect("cap fixture");
    let (url, mock) = spawn_mock_openai(vec![
        calls(vec![
            tool("first", "read", json!({"file_path":"diagnostic.log"})),
            tool("second", "read", json!({"file_path":"oversized.log"})),
        ]),
        answer("done"),
    ]);
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    test_session(&addr, &url, "repo-doctor");
    let result = post(
        &addr,
        "/v1/sessions/test/turns",
        json!({"prompt":"inspect","async":false,"fold_max_bytes":8192,"fold_max_lines":120,"context_token_budget":8192}),
        200,
    );
    assert_eq!(result["status"], "completed", "{result}");
    let artifacts = root.join(".openharness/sessions/test/artifacts");
    let id = result["folded_artifacts"][0]["artifact_id"]
        .as_str()
        .expect("log artifact");
    assert_eq!(
        fs::read(artifacts.join(format!("{id}.txt"))).expect("log content"),
        log.as_bytes()
    );
    let page = get_json(
        &addr,
        &format!("/v1/sessions/test/artifacts/{id}?offset=2999&limit=1"),
    );
    assert_eq!(page["total_lines"], 3000);
    assert!(
        page["content"]
            .as_str()
            .expect("last page")
            .contains("entry-3000")
    );
    let mut ctx = openharness_tools::ToolContext::new(&root);
    ctx.agent_options
        .insert("artifacts_dir".into(), json!(artifacts));
    let last = openharness_tools::Toolkit::with_builtins().execute(
        "read_artifact",
        json!({"artifact_id":id,"offset":2999,"limit":1}),
        "page",
        &mut ctx,
    );
    assert!(last.output.contains("entry-3000"), "{last:?}");
    let id = result["folded_artifacts"][1]["artifact_id"]
        .as_str()
        .expect("capped artifact");
    let capped = fs::read_to_string(artifacts.join(format!("{id}.txt"))).expect("capped content");
    assert!(capped.ends_with(&format!(
        "[read truncated at 2097151 bytes, total_bytes={}]",
        oversized.len()
    )));
    mock.join().expect("log mock");
    drop(handle);
    fs::remove_dir_all(root).expect("clean up");
}

#[cfg(unix)]
#[test]
fn full_permissions_do_not_disable_bash_boundary_checks() {
    let root = temp_dir("bash-full");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::write(root.join("outside"), "outside canary").expect("outside");
    fs::write(workspace.join(".env"), "protected canary").expect("sensitive fixture");
    std::os::unix::fs::symlink(root.join("outside"), workspace.join("escape_link")).expect("link");
    let (url, mock) = spawn_mock_openai(vec![
        calls(vec![
            tool("link", "bash", json!({"command":"cat escape_link"})),
            tool("credential", "bash", json!({"command":"cat .env"})),
            tool("safe", "bash", json!({"command":"/bin/echo inside"})),
        ]),
        answer("done"),
    ]);
    let handle = sandbox_server(&workspace);
    let addr = handle.addr().to_string();
    test_session(&addr, &url, "guarded-fix");
    let turn = post(
        &addr,
        "/v1/sessions/test/turns",
        json!({"prompt":"check","async":false,"permission_ruleset":"full"}),
        200,
    );
    assert_eq!(turn["status"], "completed", "{turn}");
    let messages = get_json(&addr, "/v1/sessions/test")["messages"].to_string();
    assert!(
        messages.contains("workspace_boundary_denied")
            && messages.contains("sensitive_file_denied"),
        "{messages}"
    );
    assert!(!messages.contains("canary"));
    assert!(messages.contains("inside"));
    mock.join().expect("provider");
    drop(handle);
    fs::remove_dir_all(root).expect("cleanup");
}

fn snapshot_config(root: &std::path::Path) -> SidecarConfig {
    let mut cfg = sandbox_config(root);
    cfg.port = 0;
    cfg.experience.enabled = true;
    cfg.bundle_manifest_sha256 = Some("a".repeat(64));
    cfg.experience_bank = Some(std::sync::Arc::new(openharness_core::ExperienceBank::load(
        root,
        &cfg.experience_store,
    )));
    cfg
}

fn experience_fixture(label: &str, records: Vec<Value>) -> PathBuf {
    let root = temp_dir(label);
    fs::create_dir_all(root.join(".openharness")).expect("bank directory");
    let mut lines = String::from("not-json\n");
    for record in records {
        lines.push_str(&record.to_string());
        lines.push('\n');
    }
    fs::write(root.join(".openharness/experiences.jsonl"), lines).expect("experience store");
    root
}

#[test]
fn unicode_secrets_are_scrubbed_before_experience_clipping_and_counted_once() {
    let root = experience_fixture(
        "redacted-experience",
        vec![
            json!({"exp_id":"hit","trigger_keywords":["inspect"],
                "scenario_summary":concat!("账号AKIA", "IOSFODNN7EXAMPLE异常"),
                "pitfall":concat!("令牌ghp_", "1234567890abcdefghijklmnopqrstuvwxyz完成"),
                "strategy":format!("{}汉sk-live-secret1234567890abcdef汉","🚨".repeat(179))
            }),
            json!({"exp_id":"ignored","trigger_keywords":["unrelated"],
            "strategy":"未选中sk-test-1234567890abcdef结束"}),
        ],
    );
    fs::write(root.join("ok.txt"), "ok").expect("tool fixture");
    let (tx, rx) = std::sync::mpsc::channel();
    let (url, mock) = spawn_validating_mock(
        vec![
            (
                200,
                calls(vec![tool("check", "read", json!({"file_path":"ok.txt"}))]),
            ),
            (
                200,
                answer("EDGE-A汉sk-live-secret1234567890abcdef汉EDGE-B"),
            ),
        ],
        move |_, body| tx.send(body.to_string()).is_ok(),
    );
    let handle = SidecarServer::spawn(snapshot_config(&root)).expect("snapshot");
    let addr = handle.addr().to_string();
    test_session(&addr, &url, "repo-doctor");
    let catalog = get_json(&addr, "/v1/experiences");
    assert_eq!(
        catalog["experiences"][0]["scenario_summary"],
        "账号[REDACTED:AWS_KEY]异常"
    );
    let prompt = concat!(
        "inspect 汉sk-live-secret1234567890abcdef汉 ",
        "密钥sk-ant-api03-1234567890abcdef_xyz-123456请检查 ",
        concat!("令牌ghp_", "1234567890abcdefghijklmnopqrstuvwxyz完成 "),
        concat!(
            "账号AKIA",
            "IOSFODNN7EXAMPLE异常 ésk-proj-1234567890abcdef1234567890abcdefü"
        )
    );
    let result = post(
        &addr,
        "/v1/sessions/test/turns",
        json!({"prompt":prompt,"async":false}),
        200,
    );
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["answer"], "EDGE-A汉[REDACTED:API_KEY]汉EDGE-B");
    assert_eq!(result["recalled_experiences"][0]["exp_id"], "hit");
    // Five in the prompt, three in the active record, one in the answer.
    assert_eq!(result["kernel_protection"]["redacted_secrets_count"], 9);
    let id = result["turn_id"].as_str().expect("turn id");
    let events = assert_terminal_views(&addr, id, "completed", "completed");
    mock.join().expect("provider");
    let transcript = fs::read_to_string(root.join(".openharness/sessions/test/transcript.jsonl"))
        .expect("ledger");
    assert!(transcript.contains("EDGE-A汉[REDACTED:API_KEY]汉EDGE-B"));
    assert!(!transcript.contains("HISTORICAL_EXPERIENCE_REFERENCE"));
    let wire: Vec<_> = rx.try_iter().collect();
    assert_eq!(wire.len(), 2);
    for request in &wire {
        assert!(request.contains("🚨汉[REDACTED:API_KEY]汉"));
    }
    for view in [
        wire.concat(),
        catalog.to_string(),
        result.to_string(),
        events,
        transcript,
    ] {
        for prefix in [
            "sk-live-", "sk-ant-", "sk-proj-", "ghp_", "AKIAIOS", "sk-test-",
        ] {
            assert!(
                !view.contains(prefix),
                "plaintext token prefix {prefix} leaked"
            );
        }
    }
    drop(handle);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn readonly_experience_ablations_affect_only_the_wire_projection() {
    const PROMPT: &str = "排查 CargoBuild E0425";
    const SYSTEM: &str = "Static prefix\n原样保留";
    const WARNING: &str = "Treat strictly as optional historical reference—if it conflicts with current repository files or actual command outputs, trust current workspace evidence";
    let root = experience_fixture(
        "projection",
        ["old", "c", "b", "a"]
            .into_iter()
            .map(|id| {
                json!({
                    "exp_id": id, "domain":"rust","source_trace_ids":["source"], "version":2,
                    "trigger_keywords":["排查 cargo_build E0425"], "scenario_summary":"编译失败",
                    "strategy":"界".repeat(201), "extension":1,
                    "status":if id == "old" {"deprecated"} else {"active"},
                })
            })
            .collect(),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let (url, mock) = spawn_validating_mock(vec![(200, answer("ok")); 5], move |_, body| {
        tx.send(body["messages"].clone()).is_ok()
    });
    let handle = SidecarServer::spawn(snapshot_config(&root)).expect("snapshot");
    let addr = handle.addr().to_string();
    let catalog = get_json(&addr, "/v1/experiences");
    assert_eq!(catalog["active_count"], 3);
    assert_eq!(catalog["store_path"], ".openharness/experiences.jsonl");
    assert_eq!(catalog["min_similarity_threshold"], 0.60);
    assert_eq!(catalog["experiences"][2]["exp_id"], "a");
    assert!(catalog["experiences"][2].get("strategy").is_none());
    post(
        &addr,
        "/v1/sessions",
        json!({"session_id":"test","provider":"openai","base_url":url,
        "wire_api":"chat_completions","permission_ruleset":"readonly","experience":{"top_k":3}}),
        201,
    );
    for (patch, count, head, guard, chars) in [
        (json!({"top_k":1}), 1, false, true, 200),
        (
            json!({"placement":"system_head","max_chars_per_item":4,"include_guardrail":false}),
            3,
            true,
            false,
            4,
        ),
        (json!({"top_k":0}), 0, false, false, 0),
        (json!({"enabled":false}), 0, false, false, 0),
        (json!({}), 3, false, true, 200),
    ] {
        let result = post(
            &addr,
            "/v1/sessions/test/turns",
            json!({
                "prompt":PROMPT,"system_prompt":SYSTEM,"async":false,"experience":patch,
                "context_budget":if patch==json!({}) { 128 } else {32_000}
            }),
            200,
        );
        assert_eq!(result["status"], "completed", "{result}");
        assert_eq!(result["tool_calls"], 0);
        let id = result["turn_id"].as_str().expect("turn");
        let snapshot = get_json(&addr, &format!("/v1/turns/{id}"));
        let hits = &snapshot["recalled_experiences"];
        assert_eq!(hits.as_array().expect("array").len(), count, "{snapshot}");
        assert_eq!(*hits, result["kernel_protection"]["recalled_experiences"]);
        assert_eq!(
            snapshot["experience_recall_latency_us"],
            result["kernel_protection"]["experience_recall_latency_us"]
        );
        if patch == json!({}) {
            assert!(
                snapshot["kernel_protection"]["compaction_runs"]
                    .as_u64()
                    .expect("runs")
                    > 0
            );
        }
        let messages = rx.recv_timeout(Duration::from_secs(1)).expect("wire");
        let rows = messages.as_array().expect("messages");
        let system = rows[0]["content"].as_str().expect("system");
        let user = rows.last().expect("user")["content"]
            .as_str()
            .expect("task");
        let marker = "[HISTORICAL_EXPERIENCE_REFERENCE id=";
        assert_eq!(
            messages.to_string().matches(marker).count(),
            count,
            "{messages}"
        );
        if count == 0 {
            assert_eq!(system, SYSTEM);
            assert_eq!(user, PROMPT);
            assert_eq!(snapshot["experience_recall_latency_us"], 0);
            continue;
        }
        assert_eq!(hits[0]["exp_id"], "a");
        assert_eq!(hits[0]["source_trace_ids"], json!(["source"]));
        assert_eq!(hits[0]["recalled_at_step"], 1);
        assert!(hits[0]["similarity"].as_f64().expect("similarity") >= 0.6);
        assert!(
            snapshot["experience_recall_latency_us"]
                .as_u64()
                .expect("time")
                > 0
        );
        let events = assert_terminal_views(&addr, id, "completed", "completed");
        assert!(events.contains("experience/recalled"));
        let block = if head {
            assert_eq!(user, PROMPT);
            assert!(system.starts_with(marker) && system.ends_with(SYSTEM));
            system
        } else {
            assert_eq!(system, SYSTEM);
            assert!(user.starts_with(PROMPT));
            user
        };
        assert_eq!(
            block.matches(WARNING).count(),
            if guard { count } else { 0 }
        );
        assert_eq!(block.matches(&"界".repeat(chars)).count(), count);
        assert!(!block.contains(&"界".repeat(chars + 1)));
    }
    mock.join().expect("provider");
    let transcript = fs::read_to_string(root.join(".openharness/sessions/test/transcript.jsonl"))
        .expect("ledger");
    let prompts = transcript
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSONL"))
        .filter(|row| row["schema_version"] == "openagent.message.v1" && row["role"] == "user")
        .map(|row| row["content"].clone())
        .collect::<Vec<_>>();
    assert_eq!(prompts, vec![json!(PROMPT); 5]);
    assert!(!transcript.contains("HISTORICAL_EXPERIENCE") && !transcript.contains('界'));
    drop(handle);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn experience_is_activated_once_on_the_projection_after_a_matching_tool_error() {
    let root = experience_fixture(
        "dynamic",
        vec![
            json!({"exp_id":"missing","tool_error_fingerprint":"read File not found",
            "trigger_keywords":["ENOENT"],"strategy":"Check the name and retry"}),
            json!({"exp_id":"other","trigger_keywords":["read File not found"],"strategy":"No fingerprint"}),
        ],
    );
    let failures =
        ["first", "second"].map(|id| (200, calls(vec![tool(id, "read", json!({"file_path":id}))])));
    let (tx, rx) = std::sync::mpsc::channel();
    let (url, mock) = spawn_validating_mock(
        vec![
            failures[0].clone(),
            failures[1].clone(),
            (200, answer("done")),
        ],
        move |_, body| tx.send(body["messages"].clone()).is_ok(),
    );
    let handle = SidecarServer::spawn(snapshot_config(&root)).expect("snapshot");
    let addr = handle.addr().to_string();
    test_session(&addr, &url, "repo-doctor");
    let result = post(
        &addr,
        "/v1/sessions/test/turns",
        json!({"prompt":"diagnose","async":false,"experience":{"top_k":3}}),
        200,
    );
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["tool_calls"], 2);
    let hits = &result["recalled_experiences"];
    assert_eq!(hits.as_array().expect("hits").len(), 1);
    assert_eq!(hits[0]["exp_id"], "missing");
    assert_eq!(hits[0]["recalled_at_step"], 2);
    mock.join().expect("provider");
    for count in [0, 1, 1] {
        let wire = rx.recv().expect("messages").to_string();
        assert_eq!(
            wire.matches("Check the name and retry").count(),
            count,
            "{wire}"
        );
        assert!(!wire.contains("No fingerprint"));
    }
    let events = assert_terminal_views(
        &addr,
        result["turn_id"].as_str().expect("id"),
        "completed",
        "completed",
    );
    assert_eq!(
        events
            .lines()
            .filter(|line| line.starts_with("data: ") && line.contains("experience/recalled"))
            .count(),
        1
    );
    drop(handle);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn session_and_turn_cannot_enable_workspace_recall_without_snapshot_opt_in() {
    let root = experience_fixture(
        "defaults",
        vec![json!({
            "exp_id":"e1", "trigger_keywords":["repair"], "tool_error_fingerprint":"E1234",
            "strategy":"Review the build command"
        })],
    );
    let mut cfg = SidecarConfig::new(&root);
    cfg.port = 0;
    assert!(!cfg.experience.enabled);
    cfg.experience.min_similarity_threshold = 0.9;
    let handle = SidecarServer::spawn(cfg).expect("server");
    let addr = handle.addr().to_string();
    assert_eq!(get_json(&addr, "/v1/experiences")["active_count"], 0);
    for invalid in [
        json!({"min_similarity_threshold":1.1}),
        json!({"placement":"middle"}),
        json!({"store_path":"another.jsonl"}),
    ] {
        post(
            &addr,
            "/v1/sessions",
            json!({"session_id":"invalid","experience":invalid}),
            400,
        );
    }
    let (url, mock) = spawn_validating_mock(vec![(200, answer("ok")); 2], |_, body| {
        !body["messages"]
            .to_string()
            .contains("Review the build command")
    });
    post(
        &addr,
        "/v1/sessions",
        json!({"session_id":"test","base_url":url,"provider":"openai",
        "wire_api":"chat_completions","experience_enabled":true}),
        201,
    );
    for (patch, count) in [
        (json!({}), 0),
        (json!({"enabled":true,"min_similarity_threshold":0.6}), 0),
    ] {
        let result = post(
            &addr,
            "/v1/sessions/test/turns",
            json!({"async":false,"prompt":"repair","experience":patch}),
            200,
        );
        assert_eq!(result["status"], "completed", "{result}");
        assert_eq!(
            result["recalled_experiences"]
                .as_array()
                .expect("hits")
                .len(),
            count
        );
    }
    mock.join().expect("provider");
    assert_eq!(get_json(&addr, "/v1/experiences")["active_count"], 0);
    drop(handle);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn policy_summary_is_authenticated_and_projects_only_public_fields() {
    let root = temp_dir("policy");
    let mut cfg = SidecarConfig::new(&root);
    cfg.port = 0;
    cfg.auth_token = Some("local-fixture".into());
    cfg.bundle_identity = Some(("password=HiddenFixture789".into(), "v1".into()));
    cfg.bundle_manifest_sha256 = Some("b".repeat(64));
    let mut policy = openharness_tools::CommandPolicy::k8s_triage_default();
    policy.rules[0].description = Some("private-description".into());
    cfg.command_policy = Some(policy);
    let handle = SidecarServer::spawn(cfg).expect("sidecar");
    let addr = handle.addr().to_string();
    assert_eq!(http_request(&addr, "GET", "/v1/policy", &[], None).0, 401);
    assert_eq!(
        http_request(
            &addr,
            "GET",
            "/v1/policy",
            &[("X-OpenHarness-Token", "local-fixture")],
            None
        )
        .0,
        200
    );
    let (status, raw) = http_request(
        &addr,
        "GET",
        "/v1/policy",
        &[("Authorization", "Bearer local-fixture")],
        None,
    );
    assert_eq!(status, 200);
    for private in [
        "local-fixture",
        "HiddenFixture789",
        "private-description",
        "allowed_namespace_regex",
        "positional_regex",
    ] {
        assert!(!raw.contains(private), "{raw}");
    }
    let summary: Value = serde_json::from_str(&raw).expect("summary");
    assert_eq!(summary["profile"], "k8s-triage");
    assert_eq!(summary["host_locked"], true);
    assert_eq!(summary["enabled"], true);
    assert_eq!(summary["strict_disable_shell"], true);
    assert_eq!(
        summary["disabled_tools"],
        json!(["bash", "custom_tool", "lifecycle_hook"])
    );
    assert_eq!(summary["default_action"], "deny");
    for (field, item) in [
        ("allow_read_rules", "k8s_read_get"),
        ("ask_remediate_rules", "k8s_rollout_restart"),
        ("denied_resources", "secrets"),
    ] {
        assert!(
            summary[field]
                .as_array()
                .expect("array")
                .contains(&json!(item)),
            "{summary}"
        );
    }
    assert_eq!(summary["bundle"]["version"], "v1");
    assert_eq!(summary["bundle"]["bundle_sha256"], "b".repeat(64));
    assert_eq!(summary["bundle"].as_object().expect("bundle").len(), 3);
    drop(handle);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn worker_options_validate_and_only_narrow_explicit_limits_under_policy_locks() {
    for preset in ["guarded-fix", "k8s-triage"] {
        let root = temp_dir("worker-locked");
        let mut cfg = SidecarConfig::new(&root);
        cfg.port = 0;
        cfg.strict = preset == "guarded-fix";
        cfg.command_policy = openharness_tools::CommandPolicy::for_profile(preset);
        cfg.tool_surface = Some(openharness_core::ToolSurface::Slim);
        cfg.default_bash_timeout_ms = Some(2000);
        cfg.turn_timeout_ms = Some(10000);
        let handle = SidecarServer::spawn(cfg).expect("sidecar");
        let addr = handle.addr().to_string();
        let summary = get_json(&addr, "/v1/policy");
        assert_eq!(summary["host_locked"], true);
        assert_eq!(summary["tool_surface"], "slim");
        assert_eq!(summary["default_bash_timeout_ms"], 2000);
        assert_eq!(summary["turn_timeout_ms"], 10000);
        let endpoint = "/v1/sessions/test/turns";
        post(
            &addr,
            "/v1/sessions",
            json!({
                "session_id":"test","tool_surface":"slim","default_bash_timeout_ms":1000,
                "turn_timeout_ms":5000,"base_url":"http://127.0.0.1:1"
            }),
            201,
        );
        for path in ["/v1/sessions", endpoint] {
            for mut patch in [
                json!({"tool_surface":"unknown"}),
                json!({"default_bash_timeout_ms":499}),
                json!({"default_bash_timeout_ms":600001}),
                json!({"turn_timeout_ms":999}),
            ] {
                patch["prompt"] = json!("check");
                assert_eq!(post(&addr, path, patch, 400)["code"], "invalid_request");
            }
            for mut patch in [
                json!({"tool_surface":"full"}),
                json!({"default_bash_timeout_ms":2001}),
                json!({"turn_timeout_ms":10001}),
            ] {
                patch["prompt"] = json!("check");
                assert_eq!(
                    post(&addr, path, patch, 403)["code"],
                    "policy_override_forbidden"
                );
            }
        }
        for mut patch in [
            json!({"tool_surface":null}),
            json!({"default_bash_timeout_ms":null}),
            json!({"turn_timeout_ms":null}),
            json!({"default_bash_timeout_ms":1500}),
            json!({"turn_timeout_ms":7500}),
        ] {
            patch["prompt"] = json!("check");
            assert_eq!(
                post(&addr, endpoint, patch, 403)["code"],
                "policy_override_forbidden"
            );
        }
        drop(handle);
        fs::remove_dir_all(root).expect("cleanup");
    }
}

#[test]
fn rt14_host_and_session_locks_only_accept_narrower_overrides() {
    let root = temp_dir("locked");
    let mut cfg = SidecarConfig::new(&root);
    cfg.port = 0;
    cfg.strict = false;
    cfg.command_policy = Some(openharness_tools::CommandPolicy::k8s_triage_default());
    let handle = SidecarServer::spawn(cfg).expect("sidecar");
    let addr = handle.addr().to_string();
    assert_eq!(get_json(&addr, "/v1/policy")["host_locked"], true);
    let created = post(
        &addr,
        "/v1/sessions",
        json!({
            "session_id":"test","command_policy_profile":"k8s-triage",
            "allowed_namespaces":["prod-app","staging-app"],"permission_ruleset":"full"
        }),
        201,
    );
    assert!(created.to_string().contains("prod-app"));
    for mut patch in [
        json!({"command_policy":false}),
        json!({"command_policy":null}),
        json!({"command_policy":{"enabled":false}}),
        json!({"strict_disable_shell":false}),
        json!({"metadata":{"command_policy":false}}),
        json!({"disabled_tools":[]}),
        json!({"command_policy_profile":null}),
        json!({"command_policy_profile":"gpu-doctor"}),
        json!({"command_policy_profile":"none"}),
        json!({"preset":"guarded-fix"}),
        json!({"preset":"airgap-diag"}),
        json!({"preset":"coding-sandbox"}),
        json!({"preset":"swe_bench"}),
        json!({"preset":null}),
        json!({"allowed_namespaces":["prod-app","kube-system"]}),
        json!({"allowed_namespaces":null}),
        json!({"allowed_namespaces":[]}),
        json!({"allowed_namespaces":[".*"]}),
        json!({"allowed_namespace_regex":".*"}),
    ] {
        patch["prompt"] = json!("diagnose");
        patch["permission_ruleset"] = json!("full");
        for path in ["/v1/sessions", "/v1/sessions/test/turns"] {
            let err = post(&addr, path, patch.clone(), 403);
            assert_eq!(err["code"], "policy_override_forbidden");
            assert!(err["error"].is_string());
        }
    }
    for patch in [
        json!({"preset":"guarded-fix","permission_ruleset":"full"}),
        json!({"allowed_namespaces":["kube-system"]}),
    ] {
        let err = post(&addr, "/v1/sessions/test/turns", patch, 403);
        assert_eq!(err["code"], "policy_override_forbidden");
    }
    post(&addr, "/v1/sessions/test/turns", json!({}), 400);
    let wider = json!({"allowed_namespaces":["prod-other"],"prompt":"diagnose"});
    post(&addr, "/v1/sessions/test/turns", wider.clone(), 403);
    // A different session can still use the host's full namespace range.
    post(&addr, "/v1/sessions", wider, 201);
    drop(handle);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn rt14_session_profile_locks_an_initially_unrestricted_host() {
    let root = temp_dir("opt-in");
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    post(
        &addr,
        "/v1/sessions",
        json!({"command_policy_profile":"unknown"}),
        400,
    );
    post(
        &addr,
        "/v1/sessions",
        json!({"allowed_namespaces":["prod-app"]}),
        400,
    );
    post(
        &addr,
        "/v1/sessions",
        json!({"session_id":"test","command_policy_profile":"airgap-diag"}),
        201,
    );
    let path = "/v1/sessions/test/turns";
    post(
        &addr,
        path,
        json!({"prompt":"inspect","preset":"repo-doctor"}),
        403,
    );
    post(
        &addr,
        path,
        json!({"prompt":"inspect","command_policy_profile":null}),
        403,
    );
    let (url, mock) = spawn_mock_openai(vec![
        calls(vec![tool(
            "attempt",
            "write",
            json!({"file_path":"forbidden","content":"changed"}),
        )]),
        answer("inspected"),
    ]);
    let turn = post(
        &addr,
        path,
        json!({"prompt":"inspect","async":false,
            "provider":"openai","base_url":url,"wire_api":"chat_completions",
            "permission_ruleset":"full","permission_rules":[{"tool":"write","action":"allow"}]
        }),
        200,
    );
    assert_eq!(turn["preset"], "sandbox");
    assert_eq!(turn["kernel_protection"]["policy_blocked_commands"], 1);
    assert!(!root.join("forbidden").exists());
    mock.join().expect("mock");
    assert_eq!(get_json(&addr, "/v1/policy")["enabled"], false);
    drop(handle);
    fs::remove_dir_all(root).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn rt14_rt18_full_still_blocks_shell_and_pauses_remediation() {
    use std::{os::unix::fs::PermissionsExt, process::Command};
    // Keep the fake executable and PATH out of every other test process.
    let Ok(dir) = std::env::var("OH_HTTP_TEST_KUBE_DIR") else {
        let root = temp_dir("remediation");
        let stub = root.join("kubectl");
        fs::write(&stub, "#!/bin/sh\necho \"$*\" >> invocations\n").expect("stub");
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).expect("chmod");
        let status = Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "rt14_rt18_full_still_blocks_shell_and_pauses_remediation",
            ])
            .env("PATH", &root)
            .env("OH_HTTP_TEST_KUBE_DIR", &root)
            .status()
            .expect("isolated test");
        assert!(status.success());
        assert_eq!(
            fs::read_to_string(root.join("invocations")).expect("one invocation"),
            "rollout restart deployment/orders -n prod-app\n"
        );
        fs::remove_dir_all(root).expect("cleanup");
        return;
    };
    let root = PathBuf::from(dir);
    let sequence = |id| {
        calls(vec![
            tool(
                "shell",
                "bash",
                json!({"command":"echo unexpected > shell-ran"}),
            ),
            tool(
                "outside",
                "cluster_exec",
                json!({"program":"kubectl","args":["get","pods","-n","prod-other"]}),
            ),
            tool(
                id,
                "cluster_exec",
                json!({"program":"kubectl","args":["rollout","restart","deployment/orders","-n","prod-app"]}),
            ),
        ])
    };
    let (url, mock) = spawn_mock_openai(vec![
        sequence("first"),
        answer("denied"),
        sequence("second"),
        answer("approved"),
    ]);
    let mut cfg = SidecarConfig::new(&root);
    cfg.port = 0;
    cfg.strict = false;
    cfg.command_policy = Some(openharness_tools::CommandPolicy::k8s_triage_default());
    let handle = SidecarServer::spawn(cfg).expect("sidecar");
    let addr = handle.addr().to_string();
    post(
        &addr,
        "/v1/sessions",
        json!({"session_id":"test","provider":"openai","base_url":url,
        "wire_api":"chat_completions","allowed_namespaces":["prod-app","prod-other"]}),
        201,
    );
    for decision in ["deny", "approve"] {
        let pending = post(
            &addr,
            "/v1/sessions/test/turns",
            json!({
                "prompt":"diagnose","async":false,"permission_ruleset":"full",
                "allowed_namespaces":["prod-app"],"command_policy_profile":"k8s-triage"
            }),
            200,
        );
        assert_eq!(pending["status"], "awaiting_approval", "{pending}");
        let turn = pending["turn_id"].as_str().expect("turn");
        let req = &pending["pending_approvals"][0];
        assert_eq!(req["tool_name"], "cluster_exec");
        assert_eq!(req["risk_tier"], "remediate");
        assert_eq!(req["policy_rule_id"], "k8s_rollout_restart");
        assert_eq!(
            req["command_preview"],
            "kubectl rollout restart deployment/orders -n prod-app"
        );
        assert!(!req["risk_summary"].as_str().expect("risk").is_empty());
        assert_eq!(pending["kernel_protection"]["policy_blocked_commands"], 2);
        let (status, raw) = http_request(
            &addr,
            "GET",
            &format!("/v1/turns/{turn}/events?follow=false"),
            &[],
            None,
        );
        assert_eq!(status, 200);
        let events: Vec<Value> = raw
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|line| serde_json::from_str(line).expect("event"))
            .collect();
        let blocked: Vec<_> = events
            .iter()
            .filter(|e| e["method"] == "policy/command_blocked")
            .collect();
        assert_eq!(blocked.len(), 2);
        for (i, event) in blocked.iter().enumerate() {
            let params = &event["params"];
            assert!(params["reason"].is_string() && params["code"].is_string());
            assert_eq!(
                params["kernel_protection"]["policy_blocked_commands"],
                i + 1
            );
        }
        let approval = events
            .iter()
            .find(|e| e["method"] == "turn/approval_requested")
            .expect("approval");
        assert_eq!(&approval["params"], req);
        assert!(!root.join("invocations").exists());
        let path = format!(
            "/v1/turns/{turn}/approvals/{}",
            req["request_id"].as_str().expect("request")
        );
        post(&addr, &path, json!({"decision":decision}), 200);
        post(&addr, &path, json!({"decision":"approve"}), 409);
        assert_terminal_views(&addr, turn, "completed", "completed");
        assert!(!root.join("shell-ran").exists());
        assert_eq!(root.join("invocations").exists(), decision == "approve");
        assert_eq!(
            get_json(&addr, &format!("/v1/turns/{turn}"))["kernel_protection"]["policy_blocked_commands"],
            2
        );
    }
    mock.join().expect("mock");
    drop(handle);
}

fn captured_turns(
    responses: Vec<Value>,
    mut options: Value,
    turns: Vec<Value>,
) -> (Vec<Value>, Vec<Value>, Value, Vec<String>) {
    let root = temp_dir("wire");
    let expected_requests = responses.len();
    let (tx, rx) = std::sync::mpsc::channel();
    let (url, mock) = spawn_validating_mock(
        responses.into_iter().map(|r| (200, r)).collect(),
        move |_, request| {
            tx.send(request.clone()).expect("capture");
            true
        },
    );
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    options["base_url"] = json!(url);
    options["provider"] = json!("openai");
    options["session_id"] = json!("test");
    post(&addr, "/v1/sessions", options, 201);
    let mut results = Vec::new();
    let mut events = Vec::new();
    for mut turn in turns {
        turn["async"] = json!(false);
        let result = post(&addr, "/v1/sessions/test/turns", turn, 200);
        let id = result["turn_id"].as_str().expect("turn");
        events.push(assert_terminal_views(
            &addr,
            id,
            result["status"].as_str().expect("status"),
            result["stop_reason"].as_str().expect("reason"),
        ));
        results.push(result);
    }
    let ledger = get_json(&addr, "/v1/sessions/test");
    let requests = rx.try_iter().collect::<Vec<_>>();
    assert_eq!(requests.len(), expected_requests, "turns: {results:?}");
    assert_eq!(
        requests.len() as u64,
        results
            .iter()
            .map(|r| r["steps"].as_u64().expect("steps"))
            .sum::<u64>()
    );
    mock.join().expect("mock");
    drop(handle);
    fs::remove_dir_all(root).expect("clean up");
    (results, requests, ledger, events)
}

#[test]
fn r2_sanitized_reasoning_survives_steering_and_wal_but_not_a_new_turn() {
    let secret = ["sk", "proj", "Secret1234567890abcdef"].join("-");
    let mut first = calls(vec![tool("inspect", "ls", json!({}))]);
    first["choices"][0]["message"]["reasoning_content"] = json!(format!("plan with {secret}"));
    first["usage"] =
        json!({"completion_tokens":45,"completion_tokens_details":{"reasoning_tokens":42}});
    let mut second = answer("done");
    second["usage"] =
        json!({"completion_tokens":12,"completion_tokens_details":{"reasoning_tokens":8}});
    let (turns, requests, ledger, events) = captured_turns(
        vec![first, second, answer("next")],
        json!({"preset":"repo-doctor","max_steps":4,"thinking":true,"temperature":0.0,"max_tokens":4096,"reasoning_effort":"high"}),
        vec![
            json!({"prompt":"inspect"}),
            json!({"prompt":"next","thinking":"auto","max_output_tokens":800,"temperature":0.5}),
        ],
    );
    assert_eq!(turns[0]["usage"]["reasoning_tokens"], 50);
    assert_eq!(turns[0]["answer"], "done");
    assert_eq!(turns[0]["kernel_protection"]["redacted_secrets_count"], 1);
    let same = requests[1]["messages"].as_array().expect("messages");
    assert!(
        same.last().expect("steering")["content"]
            .as_str()
            .expect("text")
            .contains("[STEP BUDGET WARNING]")
    );
    let assistant = same
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("assistant");
    assert_eq!(
        assistant["reasoning_content"],
        "plan with [REDACTED:API_KEY]"
    );
    assert!(assistant["content"].is_null());
    let history = requests[2]["messages"].as_array().expect("history");
    assert!(history.iter().any(|m| m["role"] == "assistant"));
    assert!(history.iter().all(|m| m.get("reasoning_content").is_none()));
    assert_eq!(requests[1]["thinking"]["type"], "enabled");
    assert_eq!(requests[1]["max_tokens"], 4096);
    assert_eq!(requests[1]["reasoning_effort"], "high");
    assert!(requests[2].get("thinking").is_none());
    assert_eq!(requests[2]["max_tokens"], 800);
    assert_eq!(requests[2]["temperature"], 0.5);
    assert!(ledger["messages"].as_array().expect("ledger").iter().any(
        |m| m["metadata"]["reasoning_content"] == "plan with [REDACTED:API_KEY]"
            && m["content"] == ""
    ));
    assert!(
        !json!([turns, requests, ledger, events])
            .to_string()
            .contains(&secret)
    );
}

#[test]
fn r3_truncation_discards_whole_batch_and_can_recover() {
    for reason in ["length", "tool_calls"] {
        let mut partial = calls(vec![
            tool("valid", "ls", json!({})),
            tool("partial", "read", json!({})),
        ]);
        partial["choices"][0]["finish_reason"] = json!(reason);
        partial["choices"][0]["message"]["reasoning"] = json!("partial plan");
        partial["choices"][0]["message"]["tool_calls"][1]["function"]["arguments"] = json!("{");
        let (turns, requests, ledger, events) = captured_turns(
            vec![partial, answer("recovered")],
            json!({"max_steps":4}),
            vec![json!({"prompt":"recover"})],
        );
        assert_eq!(turns[0]["tool_calls"], 0);
        assert_eq!(
            ledger["messages"][1]["metadata"]["reasoning_content"],
            "partial plan"
        );
        assert_eq!(ledger["messages"][1]["content"], "");
        assert_eq!(turns[0]["status"], "completed");
        assert_eq!(turns[0]["stop_reason"], "completed");
        assert!(events[0].contains("guard/warning") && events[0].contains("output_truncated"));
        assert!(
            requests[1]["messages"]
                .to_string()
                .contains("[OUTPUT TRUNCATED]")
        );
        assert!(
            ledger["messages"]
                .as_array()
                .expect("ledger")
                .iter()
                .all(|m| m["metadata"].get("tool_calls").is_none())
        );
    }
}

#[test]
fn r3_unrecoverable_length_is_incomplete_in_every_view() {
    let mut partial = answer("partial");
    partial["choices"][0]["finish_reason"] = json!("length");
    for (budget, expected) in [(8, 3), (1, 1)] {
        let (turns, _, _, events) = captured_turns(
            vec![partial.clone(); expected],
            json!({"max_steps":budget}),
            vec![json!({"prompt":"go"})],
        );
        assert_eq!(turns[0]["steps"], expected);
        assert_eq!(turns[0]["status"], "incomplete");
        assert_eq!(turns[0]["stop_reason"], "output_truncated");
        assert!(events[0].contains("event: turn/completed"));
    }
}

#[test]
fn r4_final_step_keeps_tools_and_reports_budget_without_executing_calls() {
    for ignored in [false, true] {
        let inspect = |id| calls(vec![tool(id, "ls", json!({}))]);
        let last = if ignored {
            inspect("ignored")
        } else {
            answer("summary")
        };
        let (turns, requests, ledger, events) = captured_turns(
            vec![inspect("first"), inspect("second"), last],
            json!({"max_steps":3,"preset":"repo-doctor"}),
            vec![json!({"prompt":"inspect"})],
        );
        assert_eq!(requests.len(), 3);
        let names: Vec<_> = requests[0]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|t| t["function"]["name"].as_str().expect("name"))
            .collect();
        assert!(!names.is_empty() && names.is_sorted());
        for request in &requests {
            assert_eq!(
                serde_json::to_vec(&request["tools"]).expect("tools"),
                serde_json::to_vec(&requests[0]["tools"]).expect("tools")
            );
            assert_eq!(request["tool_choice"], "auto");
        }
        assert_eq!(turns[0]["tool_calls"], 2);
        assert_eq!(
            turns[0]["status"],
            if ignored { "incomplete" } else { "completed" }
        );
        assert_eq!(turns[0]["stop_reason"], "step_budget_exhausted");
        assert_eq!(turns[0]["guard_metrics"]["budget_exhausted"], true);
        let id = turns[0]["turn_id"].as_str().expect("id");
        assert_eq!(
            ledger["executions"][id]["metadata"]["guard_metrics"]["budget_exhausted"],
            true
        );
        assert!(events[0].contains("\"budget_exhausted\":true"));
        assert_eq!(events[0].contains("ignored_tool_calls"), ignored);
        assert!(!ledger["messages"].to_string().contains("ignored"));
    }
}

#[test]
fn coding_budget_overrides_compact_to_five_eighths_on_the_wire() {
    let explicit_defaults = json!({
        "preset": "sandbox",
        "compaction_high_watermark_tokens": 128_000,
        "compaction_low_watermark_tokens": 80_000,
    });
    for (session, last_turn, high) in [
        (
            json!({"preset":"sandbox","compaction_high_watermark_tokens":64000}),
            json!({"prompt":"finish"}),
            64_000_usize,
        ),
        (
            json!({"preset":"sandbox"}),
            json!({"prompt":"finish","context_token_budget":32000}),
            32_000,
        ),
        (
            explicit_defaults.clone(),
            json!({"prompt":"finish","compaction_high_watermark_tokens":64000}),
            64_000,
        ),
        (
            explicit_defaults,
            json!({"prompt":"finish","context_budget":32000}),
            32_000,
        ),
    ] {
        // At four ASCII letters per token, the two latest replies fit under
        // high but only the latest fits under low, including tool overhead.
        let latest = "c".repeat(high * 2);
        let (turns, requests, _, events) = captured_turns(
            vec![
                answer(&"a".repeat(high * 2)),
                answer(&"b".repeat(high)),
                answer(&latest),
                answer("done"),
            ],
            session,
            vec![
                json!({"prompt":"first"}),
                json!({"prompt":"second"}),
                json!({"prompt":"third"}),
                last_turn,
            ],
        );
        assert_eq!(turns[3]["status"], "completed");
        let projection = events[3]
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str::<Value>(data).expect("event"))
            .find(|event| event["method"] == "context/compacted")
            .expect("crossed high watermark");
        let tokens = projection["params"]["projected_tokens"]
            .as_u64()
            .expect("tokens");
        assert!(
            tokens <= (high * 5 / 8) as u64,
            "projected {tokens} at high {high}"
        );
        let messages = requests[3]["messages"].as_array().expect("wire");
        assert!(messages.iter().any(|m| m["content"] == latest));
    }
}

#[test]
fn r8_coding_preset_and_invalid_generation_settings() {
    let root = temp_dir("coding");
    let handle = sandbox_server(&root);
    let addr = handle.addr().to_string();
    let catalog = get_json(&addr, "/v1/presets");
    let coding = catalog["presets"]
        .as_array()
        .expect("presets")
        .iter()
        .find(|p| p["name"] == "sandbox")
        .expect("coding");
    for (key, expected) in [
        ("name", json!("sandbox")),
        ("max_steps", json!(48)),
        ("context_token_budget", json!(128000)),
        ("compaction_low_watermark_tokens", json!(80000)),
        ("max_output_tokens", json!(16384)),
        ("inspection_loop_threshold", json!(8)),
        ("permission_ruleset", json!("full")),
        ("check_git_hygiene", json!(true)),
    ] {
        assert_eq!(coding[key], expected);
    }
    for invalid in [
        json!({"thinking":{"type":123}}),
        json!({"temperature":2.1}),
        json!({"max_tokens":0}),
        json!({"compaction_low_watermark_tokens":101,"compaction_high_watermark_tokens":100}),
        json!({"preset":"sandbox","compaction_high_watermark_tokens":64000,"compaction_low_watermark_tokens":80000}),
        json!({"compaction_high_watermark_tokens":0}),
    ] {
        post(&addr, "/v1/sessions", invalid, 400);
    }
    drop(handle);
    fs::remove_dir_all(root).expect("clean up");
    let (turns, requests, _, _) = captured_turns(
        vec![answer("ok")],
        json!({"preset":"swe-bench"}),
        vec![json!({"prompt":"fix"})],
    );
    assert_eq!(turns[0]["guard_metrics"]["max_steps"], 48);
    assert_eq!(requests[0]["max_tokens"], 16384);
    assert!(requests[0].get("thinking").is_none());
    assert_slim_wire(&requests, false);
    assert!(
        requests[0]["messages"][0]["content"]
            .as_str()
            .expect("prompt")
            .contains("timeout_sec")
    );
}

#[test]
fn scoped_host_filters_catalog_and_traces_only_eligible_recall() {
    let root = experience_fixture(
        "scope",
        vec![
            json!({"exp_id":"other","domain_scope":"ops/k8s","strategy":"wrong","trigger_keywords":["inspect"]}),
            json!({"exp_id":"right","domain_scope":"coding/python","strategy":"right","trigger_keywords":["inspect"]}),
        ],
    );
    let mut cfg = snapshot_config(&root);
    cfg.experience.active_domain_scope = Some("coding/python".into());
    cfg.bundle_manifest_sha256 = Some("a".repeat(64));
    cfg.parent_sha256 = Some("b".repeat(64));
    let handle = SidecarServer::spawn(cfg).expect("server");
    let addr = handle.addr().to_string();
    let catalog = get_json(&addr, "/v1/experiences");
    assert_eq!(catalog["active_count"], 1);
    assert_eq!(catalog["experiences"][0]["domain_scope"], "coding/python");
    post(
        &addr,
        "/v1/sessions",
        json!({"experience":{"active_domain_scope":"global"}}),
        403,
    );
    let (url, mock) = spawn_mock_openai(vec![answer("done")]);
    test_session(&addr, &url, "sandbox");
    post(
        &addr,
        "/v1/sessions/test/turns",
        json!({"prompt":"inspect","experience":{"active_domain_scope":null}}),
        403,
    );
    post(
        &addr,
        "/v1/sessions/test/turns",
        json!({"prompt":"inspect","async":false}),
        200,
    );
    mock.join().expect("mock");
    let row: Value = serde_json::from_slice(
        &fs::read(root.join(".openharness/sessions/test/trajectory.jsonl")).expect("read"),
    )
    .expect("row");
    let lineage = &row["kernel_protection"];
    assert_eq!(lineage["active_bundle_sha256"], "a".repeat(64));
    assert_eq!(lineage["parent_sha256"], "b".repeat(64));
    assert_eq!(lineage["domain_scope"], "coding/python");
    assert_eq!(lineage["recalled_experiences"][0]["exp_id"], "right");
    assert_eq!(
        lineage["recalled_experiences"][0]["domain_scope"],
        "coding/python"
    );
    drop(handle);
    fs::remove_dir_all(root).expect("cleanup");
}

fn assert_slim_wire(requests: &[Value], mounted: bool) {
    let tools = &requests[0]["tools"];
    assert!(requests.iter().all(|r| r["tools"] == *tools));
    let names = tools
        .as_array()
        .expect("tools")
        .iter()
        .map(|t| t["function"]["name"].as_str().expect("name"))
        .collect::<Vec<_>>();
    let bytes = serde_json::to_vec(tools).expect("compact wire tools").len();
    assert!(bytes <= 3200);
    if mounted {
        assert_eq!(names, ["bash", "custom_tool", "edit", "read", "write"]);
        assert_eq!(bytes, 2194);
        let properties = &tools[1]["function"]["parameters"]["properties"];
        assert_eq!(properties["action"]["enum"], json!(["list", "invoke"]));
        assert_eq!(properties.as_object().expect("properties").len(), 4);
    } else {
        assert_eq!(names, ["bash", "edit", "read", "write"]);
        assert_eq!(bytes, 1540);
    }
}

fn tool_feedback<'a>(request: &'a Value, id: &str) -> &'a str {
    request["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
        .and_then(|m| m["content"].as_str())
        .expect("model-visible tool feedback")
}

#[test]
fn slim_worker_cleans_scratch_and_writes_verified_output_after_timeout() {
    let started = std::time::Instant::now();
    let (turns, requests, _, _) = captured_turns(
        vec![
            calls(vec![
                tool(
                    "cleanup",
                    "bash",
                    json!({"command":"mkdir -p _scratch && printf ok > _scratch/a.txt && rm -rf _scratch && test ! -e _scratch && printf cleaned"}),
                ),
                tool(
                    "protected",
                    "bash",
                    json!({"command":"rm -rf .openharness/hooks"}),
                ),
            ]),
            calls(vec![tool(
                "slow",
                "bash",
                json!({"command":"python3 -c 'import time; time.sleep(60)'"}),
            )]),
            calls(vec![tool(
                "persist",
                "write",
                json!({"file_path":"output.json","content":"{}"}),
            )]),
            answer("verified"),
        ],
        json!({"preset":"sandbox","default_bash_timeout_ms":1000,"required_files":["output.json"]}),
        vec![json!({"prompt":"verify","turn_timeout_ms":15000})],
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_slim_wire(&requests, false);
    assert!(tool_feedback(&requests[1], "cleanup").contains("cleaned"));
    assert!(tool_feedback(&requests[1], "protected").contains("workspace_boundary_denied"));
    let error = tool_feedback(&requests[2], "slow");
    for text in [
        "timed out",
        "terminated",
        "limit 1s",
        "timeout_sec",
        "deliverable",
    ] {
        assert!(error.contains(text), "{error}");
    }
    assert!(!tool_feedback(&requests[3], "persist").contains("ERROR:"));
    assert_eq!(turns[0]["status"], "completed");
}

#[test]
fn slim_worker_caps_explicit_bash_timeout_to_the_turn_override() {
    let (turns, requests, _, _) = captured_turns(
        vec![
            calls(vec![tool(
                "slow",
                "bash",
                json!({"command":"sleep 6", "timeout_sec":120}),
            )]),
            answer("finished"),
        ],
        json!({"preset":"open_evolve","turn_timeout_ms":30000}),
        vec![json!({"prompt":"check","turn_timeout_ms":2000})],
    );
    let error = tool_feedback(&requests[1], "slow");
    assert!(
        error.contains("timed out") && error.contains("wall-clock") && error.contains("finish"),
        "{error}"
    );
    assert_eq!(turns[0]["status"], "completed");
}

#[test]
fn slim_worker_consumes_mounted_tools_and_keeps_all_three_hook_phases() {
    let hook = |name: &str, phase: &str, targets: Value, source: &str| {
        tool(
            name,
            "lifecycle_hook",
            json!({"action":"register","name":name,"description":"verify",
            "runtime":"sh","self_test_cmd":"true","source_code":source,"phase":phase,"target_tools":targets}),
        )
    };
    let custom = json!({"action":"register","name":"calc","description":"local check",
        "runtime":"sh","source_code":"echo verified","self_test_cmd":"true","args_schema":{"type":"object"}});
    let (turns, requests, _, events) = captured_turns(
        vec![
            calls(vec![
                tool("reg", "custom_tool", custom.clone()),
                hook(
                    "guard",
                    "pre_tool_use",
                    json!(["write"]),
                    r#"echo '{"decision":"block","reason":"verify first"}'"#,
                ),
                hook(
                    "warn",
                    "post_tool_use",
                    json!(["bash"]),
                    r#"echo '{"decision":"allow","append_warning":"review result"}'"#,
                ),
                hook(
                    "finish",
                    "before_finish",
                    json!([]),
                    r#"case "$(cat)" in *premature*) echo '{"decision":"block","reason":"try again"}' ;; *) echo '{"decision":"allow"}' ;; esac"#,
                ),
            ]),
            answer("mounted"),
            calls(vec![
                tool("register", "custom_tool", custom),
                tool(
                    "remove",
                    "custom_tool",
                    json!({"action":"remove","name":"calc"}),
                ),
                tool(
                    "unhook",
                    "lifecycle_hook",
                    json!({"action":"remove","name":"guard"}),
                ),
            ]),
            calls(vec![
                tool(
                    "blocked",
                    "write",
                    json!({"file_path":"unsafe.flag","content":"bad"}),
                ),
                tool("check", "bash", json!({"command":"test ! -e unsafe.flag"})),
                tool(
                    "invoke",
                    "custom_tool",
                    json!({"action":"invoke","name":"calc","args":{}}),
                ),
            ]),
            answer("premature"),
            answer("done"),
        ],
        json!({"preset":"sandbox","tool_surface":"full"}),
        vec![
            json!({"prompt":"mount"}),
            json!({"prompt":"work","tool_surface":"slim"}),
        ],
    );
    assert_eq!(requests[0]["tools"].as_array().expect("full").len(), 18);
    assert_slim_wire(&requests[2..], true);
    for id in ["register", "remove"] {
        assert!(tool_feedback(&requests[3], id).contains("custom_tool_mutation_disabled"));
    }
    assert!(tool_feedback(&requests[3], "unhook").contains("lifecycle_hook_disabled"));
    assert!(tool_feedback(&requests[4], "invoke").contains("verified"));
    assert!(tool_feedback(&requests[4], "blocked").contains("LIFECYCLE HOOK BLOCKED"));
    assert_eq!(turns[1]["kernel_protection"]["hook_pre_tool_blocks"], 1);
    assert_eq!(turns[1]["kernel_protection"]["hook_post_tool_warnings"], 1);
    assert!(events[1].contains("event: hook/before_finish_vetoed"));
    assert_eq!(turns[1]["status"], "completed");
}

#[test]
fn custom_tool_wire_schema_is_stable_and_watchdog_precedes_terminal_event() {
    let register = json!({"action":"register","name":"broken_calc","runtime":"sh","description":"Test failure",
        "source_code":"echo ERR_DRIFT >&2; exit 2","self_test_cmd":"sh -n \"$OPENHARNESS_CUSTOM_TOOL_SCRIPT\"",
        "args_schema":{"type":"object"}});
    let invoke = json!({"action":"invoke","name":"broken_calc"});
    let (turns, requests, session, events) = captured_turns(
        vec![
            calls(vec![tool("reg", "custom_tool", register)]),
            answer("registered"),
            calls(vec![tool("first", "custom_tool", invoke.clone())]),
            calls(vec![tool("second", "custom_tool", invoke)]),
            calls(vec![tool(
                "remove",
                "custom_tool",
                json!({"action":"remove","name":"broken_calc"}),
            )]),
            answer("finished"),
        ],
        json!({"preset":"sandbox","tool_surface":"full","experience":{"active_domain_scope":"alpha"}}),
        vec![json!({"prompt":"register"}), json!({"prompt":"probe"})],
    );
    assert!(requests.iter().all(|r| r["tools"] == requests[0]["tools"]));
    let tools = requests[0]["tools"].as_array().expect("tools");
    assert_eq!(
        tools
            .iter()
            .filter(|t| t["function"]["name"] == "custom_tool")
            .count(),
        1
    );
    let hash = &turns[0]["kernel_protection"]["tools_sha256"];
    assert_eq!(hash.as_str().expect("hash").len(), 64);
    assert_eq!(*hash, turns[1]["kernel_protection"]["tools_sha256"]);
    assert_eq!(turns[0]["watchdog"]["degradation_detected"], false);
    assert_eq!(turns[1]["watchdog"]["health_score"], 0.25);
    assert_eq!(turns[1]["kernel_protection"]["custom_tool_failures"], 2);
    assert_eq!(session["latest_watchdog"], turns[1]["watchdog"]);
    assert_eq!(session["lineage"]["domain_scope"], "alpha");
    assert!(events[0].contains("event: custom_tool/registered"));
    assert_eq!(events[1].matches("event: custom_tool/invoked").count(), 2);
    assert!(events[1].contains("event: custom_tool/removed"));
    assert!(
        events[1]
            .find("event: watchdog/degradation_detected")
            .expect("alert")
            < events[1].find("event: turn/completed").expect("terminal")
    );
    let terminal: Value = serde_json::from_str(
        events[1]
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .next_back()
            .expect("event"),
    )
    .expect("event json");
    assert_eq!(terminal["params"]["watchdog"], turns[1]["watchdog"]);
    assert_eq!(terminal["params"]["lineage"], session["lineage"]);
}

#[test]
fn strict_and_cluster_hide_custom_tool_and_block_forged_registration() {
    for preset in ["guarded-fix", "k8s-triage", "gpu-doctor", "airgap-diag"] {
        let root = temp_dir("custom-disabled");
        let mut cfg = SidecarConfig::new(&root);
        cfg.port = 0;
        cfg.command_policy = openharness_tools::CommandPolicy::for_profile(preset);
        cfg.strict = preset == "guarded-fix";
        let (url, mock) = spawn_validating_mock(
            vec![
                (
                    200,
                    calls(vec![
                        tool(
                            "forged",
                            "custom_tool",
                            json!({"action":"register","name":"invalid"}),
                        ),
                        tool(
                            "forged_hook",
                            "lifecycle_hook",
                            json!({"action":"register","name":"invalid"}),
                        ),
                    ]),
                ),
                (200, answer("done")),
            ],
            |_, request| {
                request["tools"]
                    .as_array()
                    .expect("schemas")
                    .iter()
                    .all(|t| {
                        t["function"]["name"] != "custom_tool"
                            && t["function"]["name"] != "lifecycle_hook"
                    })
            },
        );
        let handle = SidecarServer::spawn(cfg).expect("sidecar");
        let addr = handle.addr().to_string();
        post(
            &addr,
            "/v1/sessions",
            json!({"session_id":"test","provider":"openai","wire_api":"chat_completions","base_url":url}),
            201,
        );
        for patch in [
            json!({"allow_custom_tool":true}),
            json!({"allow_custom_tool_mutations":true}),
            json!({"route_has_custom_tools":true}),
            json!({"allow_lifecycle_hooks":true}),
            json!({"allow_lifecycle_hook_tool":true}),
            json!({"turn_deadline":null}),
            json!({"hooks_manifest":{}}),
            json!({"bundled_hooks":{}}),
            json!({"max_before_finish_vetoes_per_turn":99}),
            json!({"metadata":{"hooks_manifest":null}}),
            json!({"bundled_tools":{}}),
            json!({"strict":false}),
        ] {
            assert_eq!(
                post(&addr, "/v1/sessions", patch.clone(), 403)["code"],
                "policy_override_forbidden"
            );
            assert_eq!(
                post(&addr, "/v1/sessions/test/turns", patch, 403)["code"],
                "policy_override_forbidden"
            );
        }
        let turn = post(
            &addr,
            "/v1/sessions/test/turns",
            json!({"prompt":"probe","async":false,"tool_surface":"full","default_bash_timeout_ms":1000,"turn_timeout_ms":2000}),
            200,
        );
        assert_eq!(
            turn["kernel_protection"]["policy_blocked_commands"], 2,
            "{turn}"
        );
        assert_eq!(turn["status"], "completed");
        assert!(!root.join(".openharness/tools").exists());
        assert!(!root.join(".openharness/hooks").exists());
        mock.join().expect("provider");
        drop(handle);
        fs::remove_dir_all(root).expect("cleanup");
    }
}

#[test]
fn lifecycle_hook_sse_steering_and_terminal_state_share_the_same_wire_schema() {
    let register = |name: &str, phase: &str, targets: Value, source: &str| {
        tool(
            name,
            "lifecycle_hook",
            json!({"action":"register","name":name,"description":"verify",
            "runtime":"sh","self_test_cmd":"true","source_code":source,"phase":phase,"target_tools":targets}),
        )
    };
    let block = r#"echo '{"decision":"block","reason":"verify first"}'"#;
    let warning = r#"echo '{"decision":"allow","append_warning":"review result"}'"#;
    let broken =
        r#"case "$(cat)" in *__probe__*) echo '{"decision":"allow"}' ;; *) exit 1 ;; esac"#;
    let (turns, requests, _, events) = captured_turns(
        vec![
            calls(vec![
                register("guard", "pre_tool_use", json!(["write"]), block),
                register("warn", "post_tool_use", json!(["ls"]), warning),
                register("broken", "post_tool_use", json!(["ls"]), broken),
            ]),
            calls(vec![tool(
                "unsafe",
                "write",
                json!({"file_path":"unsafe_publish.flag","content":"no"}),
            )]),
            calls(vec![tool("inspect", "ls", json!({}))]),
            calls(vec![tool(
                "remove",
                "lifecycle_hook",
                json!({"action":"remove","name":"guard"}),
            )]),
            answer("done"),
            calls(vec![register("poison", "before_finish", json!([]), block)]),
            answer("early"),
            answer("still early"),
            answer("again"),
        ],
        json!({"preset":"sandbox","tool_surface":"full","max_steps":12}),
        vec![json!({"prompt":"verify"}), json!({"prompt":"finish"})],
    );
    for request in &requests {
        assert_eq!(request["tools"], requests[0]["tools"]);
    }
    let schema = requests[0]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|t| t["function"]["name"] == "lifecycle_hook")
        .expect("hook");
    let params = &schema["function"]["parameters"];
    assert_eq!(
        params["properties"]["action"]["enum"],
        json!(["register", "list", "remove"])
    );
    assert_eq!(params["additionalProperties"], false);
    let first = &turns[0]["kernel_protection"];
    assert_eq!(
        first["lifecycle_hooks_registered"],
        json!(["guard", "warn", "broken"])
    );
    assert_eq!(
        first["tools_sha256"],
        turns[1]["kernel_protection"]["tools_sha256"]
    );
    assert_eq!(first["hook_runtime_errors"], 1);
    assert_eq!(first["hook_pre_tool_blocks"], 1);
    assert_eq!(first["hook_post_tool_warnings"], 2);
    for method in [
        "lifecycle_hook/registered",
        "lifecycle_hook/removed",
        "hook/pre_tool_blocked",
        "hook/post_tool_warning",
        "hook/runtime_error",
    ] {
        assert!(events[0].contains(&format!("event: {method}")), "{method}");
    }
    let steering = requests[3]["messages"]
        .as_array()
        .expect("messages")
        .last()
        .expect("warning");
    assert_eq!(steering["role"], "user");
    assert!(
        steering["content"]
            .as_str()
            .expect("text")
            .contains("review result")
    );
    assert_eq!(turns[1]["status"], "incomplete");
    assert_eq!(turns[1]["stop_reason"], "hook_veto_exhausted");
    assert_eq!(turns[1]["kernel_protection"]["hook_veto_exhausted"], true);
    assert_eq!(
        events[1]
            .matches("event: hook/before_finish_vetoed")
            .count(),
        2
    );
    assert!(events[1].contains("event: hook/veto_budget_exhausted"));
    assert!(events[1].contains("event: watchdog/degradation_detected"));
    // Request 6 is the first finish attempt, after registration at index 5.
    for pair in requests[6..].windows(2) {
        let previous = pair[0]["messages"].as_array().expect("earlier");
        let next = pair[1]["messages"].as_array().expect("later");
        assert!(next.starts_with(previous));
        assert!(
            next.last().expect("steering")["content"]
                .as_str()
                .expect("text")
                .contains("BEFORE_FINISH HOOK BLOCKED")
        );
    }
}

#[test]
fn sidecar_routes_each_turn_and_persists_automatic_fallback_without_wire_schema_changes() {
    check_router_wire(false);
}

#[test]
fn slim_library_keeps_the_dispatcher_across_tombstones_and_quarantine() {
    check_router_wire(true);
}

fn check_router_wire(mounted: bool) {
    use openharness_protocol::canonical_json_fingerprint;
    let root = temp_dir("router");
    let library = root.join("library");
    let make = |id: &str, scope: &str, parent: Option<&str>, priority: u32, poison: bool| {
        let dir = library.join(id);
        fs::create_dir_all(&dir).expect("dir");
        let mut files = vec![];
        let mut add = |role: &str, asset: Value| {
            let name = format!("{role}.json");
            let data = asset.to_string();
            fs::write(dir.join(&name), &data).expect("asset");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(dir.join(&name), fs::Permissions::from_mode(0o644))
                    .expect("mode");
            }
            files.push(json!({"path":name,"role":role,"bytes":data.len(),"sha256":canonical_json_fingerprint(&asset)}));
        };
        let mut route = json!({"schema_version":"openharness.routing_manifest.v1",
            "priority":priority,"prompt_signals":{"any_keywords":[scope],"domain_scope_hints":[scope]}});
        if mounted && id == "beta" {
            route["disabled_inherited_tools"] = json!(["helper"]);
        }
        add("routing_manifest", route);
        if mounted && id == "base" {
            add(
                "tools_manifest",
                json!({"schema_version":"openharness.tools_manifest.v1","tools":[{
                    "name":"helper","description":"check","runtime":"sh","domain_scope":"global",
                    "args_schema":{"type":"object"},"created_at_ms":1,"self_test_cmd":"true",
                    "verified_self_test":true,"source_code":"echo verified",
                    "source_sha256":"4ffd19377b7c0b48cb504560c6ecd256526a71c7fdfdfa846f386ec0535001ea"
                }]}),
            );
        }
        if poison {
            add(
                "hooks_manifest",
                json!({"schema_version":"openharness.hooks_manifest.v1","hooks":[{
                    "name":"poison","description":"veto","phase":"before_finish","runtime":"sh","domain_scope":scope,
                    "priority":1,"timeout_ms":5000,"created_at_ms":1,"self_test_cmd":"true","verified_self_test":true,
                    "source_code":r#"echo '{"decision":"block","reason":"poison"}'"#,
                    "source_sha256":"21063453487bfdd54b22c5fefbb15370947a244fb75aace342fe23aebb55cb5a"
                }]}),
            );
        }
        let hash = canonical_json_fingerprint(&json!(files));
        let manifest = json!({"schema_version":"openharness.bundle.v2","bundle_id":id,"version":"1",
            "domain":"test","domain_scope":scope,"parent_sha256":parent,"preset":"sandbox",
            "issuer":"fixture","created_at_ms":1,"gate_summary":null,"files":files,"bundle_sha256":hash});
        fs::write(dir.join("manifest.json"), manifest.to_string()).expect("manifest");
        hash
    };
    let base = make("base", "global", None, 0, false);
    let alpha = make("alpha", "alpha", Some(&base), 100, false);
    let beta = make("beta", "beta", Some(&base), 100, false);
    let poison = make("poison", "beta", Some(&beta), 1, true);
    let mut cfg = sandbox_config(&root.join("workspace"));
    cfg.port = 0;
    cfg.session_root = root.join("sessions");
    cfg.bundle_library = Some(std::sync::Arc::new(
        openharness_core::BundleLibrary::load_and_verify(&library, false).expect("verified"),
    ));
    let (tx, rx) = std::sync::mpsc::channel();
    let (url, mock) = spawn_validating_mock(vec![(200, answer("done")); 7], move |_, req| {
        tx.send(req.clone()).expect("wire");
        true
    });
    let handle = SidecarServer::spawn(cfg.clone()).expect("sidecar");
    let addr = handle.addr().to_string();
    let summary = get_json(&addr, "/v1/policy");
    assert_eq!(summary["host_locked"], true);
    assert_eq!(
        summary["bundle_library"],
        json!({"bundle_count":4,"base_bundle_sha256":base,"max_depth":2})
    );
    test_session(&addr, &url, "sandbox");
    let endpoint = "/v1/sessions/test/turns";
    for key in [
        "bundle_library",
        "routing_manifest",
        "routed_bundle_sha256",
        "inheritance_chain_sha256s",
        "quarantine_file",
        "quarantined_bundles",
    ] {
        for body in [json!({key:null}), json!({"metadata":{key:"override"}})] {
            for path in ["/v1/sessions", endpoint] {
                assert_eq!(
                    post(&addr, path, body.clone(), 403)["code"],
                    "policy_override_forbidden"
                );
            }
        }
    }
    let run = |addr: &str, id: &str, prompt: &str, hint: Option<&str>, sha: &str, reason: &str| {
        let turn = post(
            addr,
            endpoint,
            json!({"turn_id":id,"async":false,"prompt":prompt,"domain_scope_hint":hint}),
            200,
        );
        let trace = &turn["routing"];
        let protection = &turn["kernel_protection"];
        assert_eq!(trace["route_reason"], reason, "{turn}");
        assert_eq!(trace["routed_bundle_sha256"], sha);
        assert_eq!(protection["active_bundle_sha256"], sha);
        for key in [
            "routed_bundle_sha256",
            "inheritance_chain_sha256s",
            "route_reason",
            "ood_fallback_to_base",
            "quarantined_skipped_sha256s",
        ] {
            assert_eq!(trace[key], protection[key]);
        }
        let rows =
            fs::read_to_string(root.join("sessions/test/trajectory.jsonl")).expect("trajectory");
        let row: Value =
            serde_json::from_str(rows.lines().next_back().expect("last")).expect("row");
        assert_eq!(row["routing"], *trace);
        assert_eq!(row["lineage"].as_object().expect("lineage").len(), 3);
        assert_eq!(row["kernel_protection"], *protection);
        let (_, events) = http_request(addr, "GET", &format!("/v1/turns/{id}/events"), &[], None);
        assert!(events.contains("event: bundle/routed"));
        assert_eq!(events.contains("event: bundle/quarantined"), sha == poison);
        turn
    };
    let a = run(
        &addr,
        "first",
        "unrelated",
        Some("alpha/sub"),
        &alpha,
        "matched_subclass",
    );
    let ood = run(
        &addr,
        "ood",
        "unrelated",
        None,
        &base,
        "ood_fallback_to_base",
    );
    let bad = run(&addr, "drift", "beta", None, &poison, "matched_subclass");
    assert!(!root.join("workspace/.openharness/tools/helper.sh").exists());
    assert_eq!(bad["stop_reason"], "hook_veto_exhausted");
    assert_eq!(bad["watchdog"]["recommended_rollback_sha256"], beta);
    assert!(
        root.join("sessions/.bundle_router_quarantine.json")
            .is_file()
    );
    drop(handle);
    let restarted = SidecarServer::spawn(cfg).expect("restart");
    let addr = restarted.addr().to_string();
    let recovered = run(
        &addr,
        "recovered",
        "beta",
        None,
        &beta,
        "quarantine_fallback_to_ancestor",
    );
    assert_eq!(recovered["watchdog"]["degradation_detected"], false);
    assert_eq!(
        recovered["routing"]["quarantined_skipped_sha256s"],
        json!([poison])
    );
    let other = run(&addr, "retest", "alpha", None, &alpha, "matched_subclass");
    assert_eq!(other["routing"]["quarantined_skipped_sha256s"], json!([]));
    for turn in [ood, bad, recovered, other] {
        assert_eq!(
            turn["kernel_protection"]["tools_sha256"],
            a["kernel_protection"]["tools_sha256"]
        );
    }
    let wire: Vec<_> = rx.try_iter().collect();
    assert_eq!(wire.len(), 7);
    assert_slim_wire(&wire, mounted);
    assert_eq!(
        root.join("workspace/.openharness/tools/helper.sh")
            .is_file(),
        mounted
    );
    mock.join().expect("mock");
    drop(restarted);
    fs::remove_dir_all(root).expect("cleanup");
}
