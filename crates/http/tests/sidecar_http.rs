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
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use openharness_http::{SidecarConfig, SidecarServer};
use openharness_protocol::PermissionRuleset;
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
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock openai");
    let addr = listener.local_addr().expect("mock addr");
    let handle = thread::spawn(move || {
        for response_body in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf);
            let body = serde_json::to_vec(&response_body).expect("json");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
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
    (status, body_text.to_string())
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
    cfg.permission_ruleset = PermissionRuleset::PlanOnly;
    let mut handle = SidecarServer::spawn(cfg).expect("spawn sidecar");
    let addr = handle.addr().to_string();

    // 1. Health check
    let (status, body) = http_request(&addr, "GET", "/healthz", &[], None);
    assert_eq!(status, 200);
    let health: Value = serde_json::from_str(&body).expect("health json");
    assert_eq!(health["ok"], true);
    assert_eq!(health["service"], "openharness");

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
    cfg.permission_ruleset = PermissionRuleset::Full;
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

    let mut handle2 = SidecarServer::spawn(cfg).expect("respawn sidecar");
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
