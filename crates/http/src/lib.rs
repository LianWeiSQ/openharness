//! Lean HTTP/SSE Agent Runtime Sidecar for OpenHarness.
//!
//! Exposes a zero-framework-bloat HTTP + SSE API over `std::net::TcpListener`:
//! - `GET  /healthz` (alias `/api/health`)
//! - `POST /v1/sessions`
//! - `GET  /v1/sessions`
//! - `GET  /v1/sessions/{session_id}`
//! - `GET  /v1/sessions/{session_id}/artifacts/{artifact_id}?offset=0&limit=100`
//! - `POST /v1/sessions/{session_id}/turns`
//! - `GET  /v1/turns/{turn_id}`
//! - `GET  /v1/turns/{turn_id}/events` (SSE with `Last-Event-ID` / `?cursor=` resume)
//! - `POST /v1/turns/{turn_id}/approvals/{request_id}` (`approve` / `deny`)
//! - `POST /v1/turns/{turn_id}/cancel` (idempotent cancellation)

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use openharness_core::{
    ApprovalOutcome, CloseoutSpec, CloseoutStatus, ExecutionGuardConfig, FnApprovalGate,
    GuardMetricsSnapshot, GuardWarning, HttpModelDriver, TaskComplexity, ToolOutputFoldConfig,
    TurnConfig, TurnStatus, run_agent_turn,
};
use openharness_protocol::{
    ApprovalDecision, ApprovalRequestRecord, PermissionAction, PermissionManager,
    PermissionRuleset, SidecarEvent, Usage, permission_rule, replay_events_after, sse_ping_frame,
};
use openharness_provider::ProviderRequestConfig;
use openharness_session::{
    DurableExecutionStore, ExecutionLease, ExecutionPhase, ExecutionStatus, FileSessionStore,
    NewExecution, RecoveryDisposition, RecoveryPolicy, Session, SessionArtifactRecord,
    SessionStatus,
};
use openharness_tools::Toolkit;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[derive(Clone, Debug)]
pub struct SidecarConfig {
    pub host: String,
    pub port: u16,
    pub workspace: PathBuf,
    pub session_root: PathBuf,
    pub auth_token: Option<String>,
    pub provider: ProviderRequestConfig,
    pub permission_ruleset: PermissionRuleset,
}

impl SidecarConfig {
    #[must_use]
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        let workspace = workspace.into();
        let session_root = workspace.join(".openharness").join("sessions");
        Self {
            host: "127.0.0.1".to_string(),
            port: 8787,
            workspace,
            session_root,
            auth_token: None,
            provider: ProviderRequestConfig::from_env(),
            permission_ruleset: PermissionRuleset::PlanOnly,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TurnStateSnapshot {
    pub turn_id: String,
    pub session_id: String,
    pub status: String,
    pub prompt: String,
    pub answer: String,
    pub steps: u64,
    pub tool_calls: u64,
    pub usage: Usage,
    pub closeout_status: CloseoutStatus,
    pub missing_artifacts: Vec<String>,
    pub pending_approvals: Vec<ApprovalRequestRecord>,
    pub warnings: Vec<GuardWarning>,
    pub folded_artifacts: Vec<SessionArtifactRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_metrics: Option<GuardMetricsSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

struct TurnRuntimeEntry {
    snapshot: TurnStateSnapshot,
    events: Vec<SidecarEvent>,
    cancel_flag: Arc<AtomicBool>,
    approvals: BTreeMap<String, ApprovalRequestRecord>,
    terminal: bool,
}

struct SharedState {
    config: SidecarConfig,
    store: FileSessionStore,
    execution_store: DurableExecutionStore,
    turns: Mutex<BTreeMap<String, TurnRuntimeEntry>>,
    notify: Condvar,
    id_counter: AtomicU64,
    recovered_turns: usize,
    owner_id: String,
}

impl SharedState {
    fn new(config: SidecarConfig) -> Result<Arc<Self>, String> {
        fs::create_dir_all(&config.workspace)
            .map_err(|err| format!("failed to ensure workspace dir: {err}"))?;
        fs::create_dir_all(&config.session_root)
            .map_err(|err| format!("failed to ensure session root: {err}"))?;
        let store = FileSessionStore::new(&config.session_root);
        let execution_store = DurableExecutionStore::new(&config.session_root);
        let owner_id = format!("sidecar-{}", std::process::id());

        let mut recovered_turns = 0usize;
        let mut initial_turns = BTreeMap::new();
        if let Ok(entries) = fs::read_dir(&config.session_root) {
            for entry in entries.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                let session_id = entry.file_name().to_string_lossy().to_string();
                if session_id.starts_with('.') {
                    continue;
                }
                let policy = RecoveryPolicy::default();
                if let Ok(decisions) =
                    execution_store.recover_session(&session_id, &policy, now_ms())
                {
                    recovered_turns += decisions
                        .iter()
                        .filter(|(_, d)| d.disposition != RecoveryDisposition::Ignore)
                        .count();
                }
                load_persisted_turns(&entry.path(), &mut initial_turns);
            }
        }

        Ok(Arc::new(Self {
            config,
            store,
            execution_store,
            turns: Mutex::new(initial_turns),
            notify: Condvar::new(),
            id_counter: AtomicU64::new(1),
            recovered_turns,
            owner_id,
        }))
    }

    fn next_id(&self, prefix: &str) -> String {
        let seq = self.id_counter.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}_{}_{seq}", now_ms())
    }

    fn turn_events_path(&self, session_id: &str, turn_id: &str) -> PathBuf {
        self.config
            .session_root
            .join(session_id)
            .join("turns")
            .join(format!("{turn_id}.events.jsonl"))
    }

    fn turn_snapshot_path(&self, session_id: &str, turn_id: &str) -> PathBuf {
        self.config
            .session_root
            .join(session_id)
            .join("turns")
            .join(format!("{turn_id}.snapshot.json"))
    }

    fn persist_turn_event(&self, event: &SidecarEvent) {
        let path = self.turn_events_path(&event.session_id, &event.turn_id);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = serde_json::to_writer(&mut file, event);
            let _ = file.write_all(b"\n");
        }
    }

    fn persist_turn_snapshot(&self, snapshot: &TurnStateSnapshot) {
        let path = self.turn_snapshot_path(&snapshot.session_id, &snapshot.turn_id);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(snapshot) {
            let _ = fs::write(&path, bytes);
        }
    }
}

fn load_persisted_turns(session_dir: &Path, out: &mut BTreeMap<String, TurnRuntimeEntry>) {
    let turns_dir = session_dir.join("turns");
    let Ok(entries) = fs::read_dir(&turns_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !name.ends_with(".snapshot.json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut snapshot) = serde_json::from_str::<TurnStateSnapshot>(&raw) else {
            continue;
        };
        if matches!(
            snapshot.status.as_str(),
            "queued" | "running" | "waiting_approval"
        ) {
            snapshot.status = "interrupted".to_string();
            snapshot.updated_at_ms = now_ms();
            if let Ok(bytes) = serde_json::to_vec_pretty(&snapshot) {
                let _ = fs::write(&path, bytes);
            }
        }
        let events_path = turns_dir.join(format!("{}.events.jsonl", snapshot.turn_id));
        let mut events = Vec::new();
        if let Ok(ev_raw) = fs::read_to_string(&events_path) {
            for line in ev_raw.lines() {
                if let Ok(evt) = serde_json::from_str::<SidecarEvent>(line) {
                    events.push(evt);
                }
            }
        }
        let turn_id = snapshot.turn_id.clone();
        out.insert(
            turn_id,
            TurnRuntimeEntry {
                snapshot,
                events,
                cancel_flag: Arc::new(AtomicBool::new(false)),
                approvals: BTreeMap::new(),
                terminal: true,
            },
        );
    }
}

/// Running handle for an embedded or CLI-launched HTTP/SSE Sidecar server.
pub struct SidecarHandle {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    recovered_turns: usize,
}

impl SidecarHandle {
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    #[must_use]
    pub fn recovered_turns(&self) -> usize {
        self.recovered_turns
    }

    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SidecarHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct SidecarServer;

impl SidecarServer {
    /// Starts the HTTP/SSE Sidecar server in a background thread and returns a controllable handle.
    pub fn spawn(config: SidecarConfig) -> Result<SidecarHandle, String> {
        let bind_addr = format!("{}:{}", config.host, config.port);
        let listener = TcpListener::bind(&bind_addr)
            .map_err(|err| format!("failed to bind {bind_addr}: {err}"))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("failed to inspect local addr: {err}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|err| format!("failed to set nonblocking: {err}"))?;

        let state = SharedState::new(config)?;
        let recovered_turns = state.recovered_turns;
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_loop = Arc::clone(&shutdown);

        let join = thread::spawn(move || {
            while !shutdown_loop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        if shutdown_loop.load(Ordering::SeqCst) {
                            break;
                        }
                        let state = Arc::clone(&state);
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                            handle_connection(stream, state);
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(SidecarHandle {
            addr,
            shutdown,
            join: Some(join),
            recovered_turns,
        })
    }

    /// Runs the HTTP/SSE Sidecar server in the foreground until interrupted.
    pub fn serve_forever(config: SidecarConfig) -> Result<(), String> {
        let bind_addr = format!("{}:{}", config.host, config.port);
        let listener = TcpListener::bind(&bind_addr)
            .map_err(|err| format!("failed to bind {bind_addr}: {err}"))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("failed to inspect local addr: {err}"))?;
        let state = SharedState::new(config)?;

        eprintln!(
            "openharness sidecar listening on http://{addr} (workspace={}, recovered_turns={})",
            state.config.workspace.display(),
            state.recovered_turns
        );

        for stream in listener.incoming().flatten() {
            let state = Arc::clone(&state);
            thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                handle_connection(stream, state);
            });
        }
        Ok(())
    }
}

struct HttpRequest {
    method: String,
    raw_target: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let method = parts[0].to_ascii_uppercase();
    let raw_target = parts[1].to_string();
    let (path, query) = split_path_and_query(&raw_target);

    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(16 * 1024 * 1024);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).ok()?;
    }

    Some(HttpRequest {
        method,
        raw_target,
        path,
        query,
        headers,
        body,
    })
}

fn split_path_and_query(target: &str) -> (String, BTreeMap<String, String>) {
    let mut query = BTreeMap::new();
    let (path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q)),
        None => (target.to_string(), None),
    };
    if let Some(raw_q) = raw_query {
        for pair in raw_q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            query.insert(percent_decode(k), percent_decode(v));
        }
    }
    (path, query)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn handle_connection(mut stream: TcpStream, state: Arc<SharedState>) {
    let Some(req) = read_http_request(&mut stream) else {
        return;
    };

    if req.method == "OPTIONS" {
        write_empty_response(&mut stream, 204, "No Content");
        return;
    }

    // Health endpoints stay open for liveness probes.
    if req.method == "GET" && (req.path == "/healthz" || req.path == "/api/health") {
        let payload = json!({
            "ok": true,
            "service": "openharness",
            "version": env!("CARGO_PKG_VERSION"),
            "workspace": state.config.workspace.to_string_lossy(),
            "auth_required": state.config.auth_token.is_some(),
            "recovered_turns": state.recovered_turns,
        });
        write_json_response(&mut stream, 200, &payload);
        return;
    }

    // Optional Bearer / X-OpenHarness-Token check.
    if let Some(expected) = state.config.auth_token.as_deref()
        && !is_authorized(&req.headers, expected)
    {
        write_json_response(
            &mut stream,
            401,
            &json!({"error": "unauthorized", "code": "unauthorized"}),
        );
        return;
    }

    // SSE Turn Event Stream with Last-Event-ID / ?cursor= resume.
    if req.method == "GET"
        && let Some(turn_id) = parse_turn_events_path(&req.path)
    {
        stream_turn_events(&mut stream, &state, &req, &turn_id);
        return;
    }

    let (status, payload) = dispatch_json_route(&state, &req);
    write_json_response(&mut stream, status, &payload);
}

fn is_authorized(headers: &BTreeMap<String, String>, expected: &str) -> bool {
    if let Some(auth) = headers.get("authorization")
        && let Some(token) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        && token.trim() == expected
    {
        return true;
    }
    headers
        .get("x-openharness-token")
        .is_some_and(|token| token.trim() == expected)
}

fn dispatch_json_route(state: &Arc<SharedState>, req: &HttpRequest) -> (u16, Value) {
    let body_json: Value = if req.body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(err) => {
                return (
                    400,
                    json!({"error": format!("invalid JSON body: {err}"), "code": "invalid_request"}),
                );
            }
        }
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/sessions") => handle_create_session(state, &body_json),
        ("GET", "/v1/sessions") => handle_list_sessions(state),
        _ => {
            // /v1/sessions/{session_id}
            if let Some(rest) = req.path.strip_prefix("/v1/sessions/") {
                let segments: Vec<&str> = rest.split('/').collect();
                match (req.method.as_str(), segments.as_slice()) {
                    ("GET", [session_id]) if !session_id.is_empty() => {
                        return handle_get_session(state, session_id);
                    }
                    ("POST", [session_id, "turns"]) if !session_id.is_empty() => {
                        return handle_submit_turn(state, session_id, &body_json, &req.query);
                    }
                    ("GET", [session_id, "artifacts", artifact_id])
                        if !session_id.is_empty() && !artifact_id.is_empty() =>
                    {
                        return handle_get_artifact(state, session_id, artifact_id, &req.query);
                    }
                    _ => {}
                }
            }

            // /v1/turns/{turn_id}[/approvals/{request_id} | /cancel]
            if let Some(rest) = req.path.strip_prefix("/v1/turns/") {
                let segments: Vec<&str> = rest.split('/').collect();
                match (req.method.as_str(), segments.as_slice()) {
                    ("GET", [turn_id]) if !turn_id.is_empty() => {
                        return handle_get_turn(state, turn_id);
                    }
                    ("POST", [turn_id, "approvals", request_id])
                        if !turn_id.is_empty() && !request_id.is_empty() =>
                    {
                        return handle_resolve_approval(state, turn_id, request_id, &body_json);
                    }
                    ("POST", [turn_id, "cancel"]) if !turn_id.is_empty() => {
                        return handle_cancel_turn(state, turn_id);
                    }
                    _ => {}
                }
            }

            (
                404,
                json!({
                    "error": format!("unknown endpoint: {} {}", req.method, req.raw_target),
                    "code": "endpoint_not_found",
                }),
            )
        }
    }
}

fn parse_turn_events_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/v1/turns/")?;
    let turn_id = rest.strip_suffix("/events")?;
    (!turn_id.is_empty() && !turn_id.contains('/')).then(|| turn_id.to_string())
}

fn handle_create_session(state: &Arc<SharedState>, body: &Value) -> (u16, Value) {
    let session_id = body
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| state.next_id("sess"));
    let workspace = body
        .get("workspace")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.config.workspace.clone());

    let mut session = Session::new(&session_id, &workspace);
    if let Some(title) = body.get("title").and_then(Value::as_str) {
        session.metadata.insert("title".to_string(), json!(title));
    }
    if let Some(ruleset) = body.get("permission_ruleset").and_then(Value::as_str) {
        session
            .metadata
            .insert("permission_ruleset".to_string(), json!(ruleset));
    }
    if let Some(complexity) = body.get("complexity").and_then(Value::as_str) {
        session
            .metadata
            .insert("complexity".to_string(), json!(complexity));
    }
    if let Some(max_steps) = body.get("max_steps").and_then(Value::as_u64) {
        session
            .metadata
            .insert("max_steps".to_string(), json!(max_steps));
    }
    if let Some(required_files) = body.get("required_files") {
        session
            .metadata
            .insert("required_files".to_string(), required_files.clone());
    }

    if let Err(err) = state.store.save_state(&session, None) {
        return (
            500,
            json!({"error": format!("failed to persist session: {err}"), "code": "internal_error"}),
        );
    }

    (
        201,
        json!({
            "session_id": session.id,
            "workspace": session.directory.to_string_lossy(),
            "status": "idle",
            "metadata": session.metadata,
        }),
    )
}

fn handle_list_sessions(state: &Arc<SharedState>) -> (u16, Value) {
    let mut sessions = Vec::new();
    if let Ok(entries) = fs::read_dir(&state.config.session_root) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if let Ok(session) = state.store.load_session(&name) {
                sessions.push(json!({
                    "session_id": session.id,
                    "workspace": session.directory.to_string_lossy(),
                    "status": session_status_str(&session.status),
                    "message_count": session.messages.len(),
                    "metadata": session.metadata,
                }));
            }
        }
    }
    sessions.sort_by(|a, b| {
        b["updated_at_ms"]
            .as_u64()
            .cmp(&a["updated_at_ms"].as_u64())
    });
    (200, json!({ "sessions": sessions }))
}

fn handle_get_session(state: &Arc<SharedState>, session_id: &str) -> (u16, Value) {
    let Ok(session) = state.store.load_session(session_id) else {
        return (
            404,
            json!({"error": format!("session not found: {session_id}"), "code": "session_not_found"}),
        );
    };
    let artifacts = state.store.list_artifacts(session_id).unwrap_or_default();
    let executions = state
        .execution_store
        .project_session(session_id)
        .unwrap_or_default();
    (
        200,
        json!({
            "session_id": session.id,
            "workspace": session.directory.to_string_lossy(),
            "status": session_status_str(&session.status),
            "messages": session.messages,
            "artifacts": artifacts,
            "executions": executions,
            "metadata": session.metadata,
        }),
    )
}

fn handle_get_artifact(
    state: &Arc<SharedState>,
    session_id: &str,
    artifact_id: &str,
    query: &BTreeMap<String, String>,
) -> (u16, Value) {
    let offset = query
        .get("offset")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100);
    match state
        .store
        .read_artifact_slice(session_id, artifact_id, offset, limit)
    {
        Ok(slice) => (200, json!(slice)),
        Err(err) => (
            404,
            json!({"error": format!("artifact not found: {err}"), "code": "artifact_not_found"}),
        ),
    }
}

fn handle_submit_turn(
    state: &Arc<SharedState>,
    session_id: &str,
    body: &Value,
    query: &BTreeMap<String, String>,
) -> (u16, Value) {
    let Some(prompt) = body
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (
            400,
            json!({"error": "missing required field `prompt`", "code": "invalid_request"}),
        );
    };

    let Ok(mut session) = state.store.load_session(session_id) else {
        return (
            404,
            json!({"error": format!("session not found: {session_id}"), "code": "session_not_found"}),
        );
    };

    let turn_id = body
        .get("turn_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| state.next_id("turn"));

    let async_mode = body
        .get("async")
        .and_then(Value::as_bool)
        .or_else(|| query.get("async").map(|v| v == "true" || v == "1"))
        .unwrap_or(true);

    // Build provider config from defaults + per-turn overrides.
    let mut provider_cfg = state.config.provider.clone();
    if let Some(p) = body.get("provider").and_then(Value::as_str) {
        provider_cfg.provider = p.to_string();
    }
    if let Some(m) = body.get("model").and_then(Value::as_str) {
        provider_cfg.model = m.to_string();
    }
    if let Some(u) = body.get("base_url").and_then(Value::as_str) {
        provider_cfg.base_url = Some(u.to_string());
    }
    if let Some(k) = body.get("api_key").and_then(Value::as_str) {
        provider_cfg.api_key = Some(k.to_string());
    }
    if let Some(w) = body.get("wire_api").and_then(Value::as_str) {
        provider_cfg.wire_api = w.to_string();
    }

    // Build permission manager from session/turn ruleset + custom rules.
    let ruleset_name = body
        .get("permission_ruleset")
        .and_then(Value::as_str)
        .or_else(|| {
            session
                .metadata
                .get("permission_ruleset")
                .and_then(Value::as_str)
        });
    let ruleset =
        parse_permission_ruleset(ruleset_name).unwrap_or(state.config.permission_ruleset.clone());
    let mut permissions = PermissionManager::from_ruleset(ruleset.clone());
    if let Some(rules) = body.get("permission_rules").and_then(Value::as_array) {
        for raw_rule in rules {
            if let (Some(tool), Some(action_str)) = (
                raw_rule.get("tool").and_then(Value::as_str),
                raw_rule.get("action").and_then(Value::as_str),
            ) {
                let action = match action_str.to_ascii_lowercase().as_str() {
                    "allow" => PermissionAction::Allow,
                    "deny" => PermissionAction::Deny,
                    _ => PermissionAction::Ask,
                };
                let pattern = raw_rule.get("pattern").and_then(Value::as_str);
                permissions.add_rule(permission_rule(tool, action, pattern));
            }
        }
    }

    // Build ExecutionGuard & ToolOutputFold configs.
    let complexity = body
        .get("complexity")
        .and_then(Value::as_str)
        .or_else(|| session.metadata.get("complexity").and_then(Value::as_str))
        .and_then(TaskComplexity::parse)
        .unwrap_or(TaskComplexity::Engineering);
    let explicit_max_steps = body
        .get("max_steps")
        .and_then(Value::as_u64)
        .or_else(|| session.metadata.get("max_steps").and_then(Value::as_u64));
    let required_files = string_array(body.get("required_files"))
        .or_else(|| string_array(session.metadata.get("required_files")))
        .unwrap_or_default();
    let required_commands = string_array(body.get("required_commands")).unwrap_or_default();

    let mut guard_cfg = ExecutionGuardConfig {
        complexity,
        explicit_max_steps,
        closeout: CloseoutSpec {
            required_files,
            required_commands,
        },
        ..ExecutionGuardConfig::default()
    };
    if let Some(v) = body
        .get("remaining_step_warn_threshold")
        .and_then(Value::as_u64)
    {
        guard_cfg.remaining_step_warn_threshold = v;
    }
    if let Some(v) = body.get("repeat_call_threshold").and_then(Value::as_u64) {
        guard_cfg.repeat_call_threshold = v as usize;
    }
    if let Some(v) = body
        .get("inspection_loop_threshold")
        .and_then(Value::as_u64)
    {
        guard_cfg.inspection_loop_threshold = v as usize;
    }

    let mut fold_cfg = ToolOutputFoldConfig::default();
    if let Some(v) = body.get("fold_max_bytes").and_then(Value::as_u64) {
        fold_cfg.max_bytes = v as usize;
    }
    if let Some(v) = body.get("fold_max_lines").and_then(Value::as_u64) {
        fold_cfg.max_lines = v as usize;
    }

    let mut turn_cfg = TurnConfig::new(&session.directory, session_id, &turn_id, prompt);
    turn_cfg.system_prompt = body
        .get("system_prompt")
        .and_then(Value::as_str)
        .map(str::to_string);
    turn_cfg.provider_name = provider_cfg.provider.clone();
    turn_cfg.model_id = provider_cfg.model.clone();
    turn_cfg.guard = guard_cfg;
    turn_cfg.fold = fold_cfg;
    turn_cfg.context_token_budget = body.get("context_token_budget").and_then(Value::as_u64);
    turn_cfg.permission_ruleset = ruleset;

    let now = now_ms();
    let initial_snapshot = TurnStateSnapshot {
        turn_id: turn_id.clone(),
        session_id: session_id.to_string(),
        status: "queued".to_string(),
        prompt: prompt.to_string(),
        answer: String::new(),
        steps: 0,
        tool_calls: 0,
        usage: Usage::default(),
        closeout_status: CloseoutStatus::NotRequired,
        missing_artifacts: Vec::new(),
        pending_approvals: Vec::new(),
        warnings: Vec::new(),
        folded_artifacts: Vec::new(),
        guard_metrics: None,
        error: None,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let cancel_flag = Arc::new(AtomicBool::new(false));
    {
        let mut turns = state.turns.lock().expect("turns mutex");
        turns.insert(
            turn_id.clone(),
            TurnRuntimeEntry {
                snapshot: initial_snapshot.clone(),
                events: Vec::new(),
                cancel_flag: Arc::clone(&cancel_flag),
                approvals: BTreeMap::new(),
                terminal: false,
            },
        );
    }
    state.persist_turn_snapshot(&initial_snapshot);

    // Record durable turn execution in DurableExecutionStore.
    let _ = state.execution_store.create(NewExecution {
        execution_id: turn_id.clone(),
        session_id: session_id.to_string(),
        kind: openharness_session::ExecutionKind::Turn,
        parent_execution_id: None,
        status: ExecutionStatus::Running,
        phase: ExecutionPhase::Provider,
        attempt: 1,
        idempotency_key: format!("turn:{turn_id}"),
        lease: Some(ExecutionLease::new(&state.owner_id, now, 300_000)),
        metadata: BTreeMap::from([("prompt".to_string(), json!(prompt))]),
    });

    let state_worker = Arc::clone(state);
    let turn_id_worker = turn_id.clone();
    let worker = thread::spawn(move || {
        execute_turn_worker(
            &state_worker,
            &turn_cfg,
            &mut session,
            permissions,
            provider_cfg,
            cancel_flag,
        );
    });

    if !async_mode {
        let _ = worker.join();
        let turns = state.turns.lock().expect("turns mutex");
        if let Some(entry) = turns.get(&turn_id_worker) {
            return (200, json!(entry.snapshot));
        }
    }

    (
        202,
        json!({
            "turn_id": turn_id,
            "session_id": session_id,
            "status": "queued",
            "events_url": format!("/v1/turns/{turn_id}/events"),
        }),
    )
}

fn execute_turn_worker(
    state: &Arc<SharedState>,
    turn_cfg: &TurnConfig,
    session: &mut Session,
    permissions: PermissionManager,
    provider_cfg: ProviderRequestConfig,
    cancel_flag: Arc<AtomicBool>,
) {
    {
        let mut turns = state.turns.lock().expect("turns mutex");
        if let Some(entry) = turns.get_mut(&turn_cfg.turn_id) {
            entry.snapshot.status = "running".to_string();
            entry.snapshot.updated_at_ms = now_ms();
        }
        state.notify.notify_all();
    }

    let toolkit = Toolkit::with_builtins();
    let mut driver = HttpModelDriver::new(provider_cfg);

    let state_for_gate = Arc::clone(state);
    let turn_id_gate = turn_cfg.turn_id.clone();
    let cancel_gate = Arc::clone(&cancel_flag);
    let mut approval_gate = FnApprovalGate(move |req: ApprovalRequestRecord| {
        let request_id = req.request_id.clone();
        {
            let mut turns = state_for_gate.turns.lock().expect("turns mutex");
            if let Some(entry) = turns.get_mut(&turn_id_gate) {
                entry.approvals.insert(request_id.clone(), req.clone());
                entry.snapshot.status = "waiting_approval".to_string();
                entry.snapshot.pending_approvals = entry
                    .approvals
                    .values()
                    .filter(|r| r.decision.is_none())
                    .cloned()
                    .collect();
                entry.snapshot.updated_at_ms = now_ms();
                state_for_gate.persist_turn_snapshot(&entry.snapshot);
            }
            state_for_gate.notify.notify_all();
        }

        let mut turns = state_for_gate.turns.lock().expect("turns mutex");
        loop {
            if cancel_gate.load(Ordering::SeqCst) {
                return ApprovalOutcome::Cancelled;
            }
            if let Some(entry) = turns.get(&turn_id_gate)
                && let Some(record) = entry.approvals.get(&request_id)
                && let Some(decision) = record.decision
            {
                let reason = record
                    .reason
                    .clone()
                    .unwrap_or_else(|| "denied by operator".to_string());
                return match decision {
                    ApprovalDecision::Approve => ApprovalOutcome::Approved,
                    ApprovalDecision::Deny => ApprovalOutcome::Denied(reason),
                };
            }
            let (guard, _) = state_for_gate
                .notify
                .wait_timeout(turns, Duration::from_millis(200))
                .expect("condvar wait");
            turns = guard;
        }
    });

    let state_for_events = Arc::clone(state);
    let turn_id_events = turn_cfg.turn_id.clone();
    let mut on_event = |event: SidecarEvent| {
        state_for_events.persist_turn_event(&event);
        let mut turns = state_for_events.turns.lock().expect("turns mutex");
        if let Some(entry) = turns.get_mut(&turn_id_events) {
            entry.events.push(event);
            entry.snapshot.updated_at_ms = now_ms();
        }
        state_for_events.notify.notify_all();
    };

    let result = run_agent_turn(
        turn_cfg,
        &state.store,
        session,
        permissions,
        &toolkit,
        &mut driver,
        &mut approval_gate,
        &cancel_flag,
        &mut on_event,
    );

    let (exec_status, final_snapshot) = {
        let mut turns = state.turns.lock().expect("turns mutex");
        let entry = turns.get_mut(&turn_cfg.turn_id);
        match (result, entry) {
            (Ok(outcome), Some(entry)) => {
                entry.snapshot.status = outcome.status.as_str().to_string();
                entry.snapshot.answer = outcome.answer;
                entry.snapshot.steps = outcome.steps;
                entry.snapshot.tool_calls = outcome.tool_calls;
                entry.snapshot.usage = outcome.usage;
                entry.snapshot.closeout_status = outcome.closeout_status;
                entry.snapshot.missing_artifacts = outcome.missing_artifacts;
                entry.snapshot.warnings = outcome.warnings;
                entry.snapshot.folded_artifacts = outcome.folded_artifacts;
                entry.snapshot.guard_metrics = Some(outcome.guard_metrics);
                entry.snapshot.error = outcome.error;
                entry.snapshot.pending_approvals.clear();
                entry.snapshot.updated_at_ms = now_ms();
                entry.terminal = true;
                let es = match outcome.status {
                    TurnStatus::Completed | TurnStatus::Incomplete => ExecutionStatus::Completed,
                    TurnStatus::Cancelled => ExecutionStatus::Cancelled,
                    TurnStatus::Failed => ExecutionStatus::Failed,
                };
                (es, Some(entry.snapshot.clone()))
            }
            (Err(err), Some(entry)) => {
                entry.snapshot.status = "failed".to_string();
                entry.snapshot.error = Some(err.clone());
                entry.snapshot.pending_approvals.clear();
                entry.snapshot.updated_at_ms = now_ms();
                entry.terminal = true;
                let seq = entry.events.last().map(|e| e.sequence + 1).unwrap_or(1);
                let fail_evt = SidecarEvent::new(
                    &turn_cfg.session_id,
                    &turn_cfg.turn_id,
                    seq,
                    "turn/failed",
                    json!({"error": err}),
                    now_ms(),
                );
                state.persist_turn_event(&fail_evt);
                entry.events.push(fail_evt);
                (ExecutionStatus::Failed, Some(entry.snapshot.clone()))
            }
            _ => (ExecutionStatus::Failed, None),
        }
    };

    if let Some(snapshot) = final_snapshot {
        state.persist_turn_snapshot(&snapshot);
    }
    let _ = state.execution_store.transition(
        &turn_cfg.session_id,
        &turn_cfg.turn_id,
        exec_status,
        ExecutionPhase::Finalize,
        None,
    );
    state.notify.notify_all();
}

fn handle_get_turn(state: &Arc<SharedState>, turn_id: &str) -> (u16, Value) {
    let turns = state.turns.lock().expect("turns mutex");
    match turns.get(turn_id) {
        Some(entry) => (200, json!(entry.snapshot)),
        None => (
            404,
            json!({"error": format!("turn not found: {turn_id}"), "code": "turn_not_found"}),
        ),
    }
}

fn handle_resolve_approval(
    state: &Arc<SharedState>,
    turn_id: &str,
    request_id: &str,
    body: &Value,
) -> (u16, Value) {
    let decision_str = body
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let decision = match decision_str.as_str() {
        "approve" | "approved" | "allow" => ApprovalDecision::Approve,
        "deny" | "denied" | "reject" => ApprovalDecision::Deny,
        _ => {
            return (
                400,
                json!({"error": "decision must be `approve` or `deny`", "code": "invalid_request"}),
            );
        }
    };
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut turns = state.turns.lock().expect("turns mutex");
    let Some(entry) = turns.get_mut(turn_id) else {
        return (
            404,
            json!({"error": format!("turn not found: {turn_id}"), "code": "turn_not_found"}),
        );
    };
    let Some(record) = entry.approvals.get_mut(request_id) else {
        return (
            404,
            json!({"error": format!("approval request not found: {request_id}"), "code": "approval_not_found"}),
        );
    };
    if record.decision.is_some() {
        return (
            409,
            json!({"error": "approval already resolved", "code": "approval_already_resolved", "approval": record}),
        );
    }
    record.decision = Some(decision);
    record.reason = reason;
    record.resolved_at_ms = Some(now_ms());
    let updated = record.clone();

    entry.snapshot.pending_approvals = entry
        .approvals
        .values()
        .filter(|r| r.decision.is_none())
        .cloned()
        .collect();
    if entry.snapshot.status == "waiting_approval" {
        entry.snapshot.status = "running".to_string();
    }
    entry.snapshot.updated_at_ms = now_ms();
    state.persist_turn_snapshot(&entry.snapshot);
    state.notify.notify_all();
    (200, json!({"ok": true, "approval": updated}))
}

fn handle_cancel_turn(state: &Arc<SharedState>, turn_id: &str) -> (u16, Value) {
    let mut turns = state.turns.lock().expect("turns mutex");
    let Some(entry) = turns.get_mut(turn_id) else {
        return (
            404,
            json!({"error": format!("turn not found: {turn_id}"), "code": "turn_not_found"}),
        );
    };
    let already_terminal = entry.terminal;
    if !already_terminal {
        entry.cancel_flag.store(true, Ordering::SeqCst);
        entry.snapshot.status = "cancelling".to_string();
        entry.snapshot.updated_at_ms = now_ms();
    }
    let status = entry.snapshot.status.clone();
    state.notify.notify_all();
    (
        200,
        json!({
            "ok": true,
            "turn_id": turn_id,
            "status": status,
            "already_terminal": already_terminal,
        }),
    )
}

fn stream_turn_events(
    stream: &mut TcpStream,
    state: &Arc<SharedState>,
    req: &HttpRequest,
    turn_id: &str,
) {
    let exists = {
        let turns = state.turns.lock().expect("turns mutex");
        turns.contains_key(turn_id)
    };
    if !exists {
        write_json_response(
            stream,
            404,
            &json!({"error": format!("turn not found: {turn_id}"), "code": "turn_not_found"}),
        );
        return;
    }

    let mut cursor = req
        .headers
        .get("last-event-id")
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| req.query.get("cursor").and_then(|v| v.parse::<u64>().ok()))
        .or_else(|| {
            req.query
                .get("last_event_id")
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0);

    let follow = req
        .query
        .get("follow")
        .map(|v| v != "false" && v != "0")
        .unwrap_or(true);
    let timeout_ms = req
        .query
        .get("timeout_ms")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30_000)
        .min(300_000);

    let header = "HTTP/1.1 200 OK\r\n\
Content-Type: text/event-stream; charset=utf-8\r\n\
Cache-Control: no-cache\r\n\
Connection: close\r\n\
Access-Control-Allow-Origin: *\r\n\r\n";
    if stream.write_all(header.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_ping = Instant::now();

    loop {
        let (batch, is_terminal) = {
            let turns = state.turns.lock().expect("turns mutex");
            let Some(entry) = turns.get(turn_id) else {
                break;
            };
            let batch = replay_events_after(&entry.events, cursor);
            (batch, entry.terminal)
        };

        for event in batch {
            cursor = event.sequence;
            let frame = event.to_sse_frame();
            if stream.write_all(frame.as_bytes()).is_err() || stream.flush().is_err() {
                return;
            }
            if event.is_terminal() {
                return;
            }
        }

        if is_terminal || !follow || Instant::now() >= deadline {
            return;
        }

        if last_ping.elapsed() >= Duration::from_secs(5) {
            if stream.write_all(sse_ping_frame().as_bytes()).is_err() || stream.flush().is_err() {
                return;
            }
            last_ping = Instant::now();
        }

        let turns = state.turns.lock().expect("turns mutex");
        let _ = state.notify.wait_timeout(turns, Duration::from_millis(100));
    }
}

fn write_json_response(stream: &mut TcpStream, status: u16, payload: &Value) {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Internal Server Error",
    };
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
Content-Type: application/json; charset=utf-8\r\n\
Content-Length: {}\r\n\
Connection: close\r\n\
Access-Control-Allow-Origin: *\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

fn write_empty_response(stream: &mut TcpStream, status: u16, reason: &str) {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
Access-Control-Allow-Origin: *\r\n\
Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
Access-Control-Allow-Headers: Authorization, Content-Type, Last-Event-ID, X-OpenHarness-Token\r\n\
Content-Length: 0\r\n\
Connection: close\r\n\r\n"
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.flush();
}

fn parse_permission_ruleset(raw: Option<&str>) -> Option<PermissionRuleset> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "full" => Some(PermissionRuleset::Full),
        "none" => Some(PermissionRuleset::None),
        "plan_only" | "plan-only" | "ask" => Some(PermissionRuleset::PlanOnly),
        "readonly" | "read_only" => Some(PermissionRuleset::Readonly),
        _ => None,
    }
}

fn string_array(value: Option<&Value>) -> Option<Vec<String>> {
    let items = value?.as_array()?;
    Some(
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
    )
}

fn session_status_str(status: &SessionStatus) -> &'static str {
    match status {
        SessionStatus::Idle => "idle",
        SessionStatus::Running => "running",
        SessionStatus::Paused => "paused",
        SessionStatus::Stop => "stop",
        SessionStatus::Compacting => "compacting",
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
