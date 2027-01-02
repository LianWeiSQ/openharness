//! Lean HTTP/SSE Agent Runtime Sidecar for OpenHarness.
//!
//! Exposes a zero-framework-bloat HTTP + SSE API over `std::net::TcpListener`:
//! - `GET /`, `GET /studio`, `GET /v1/presets`, `GET /v1/policy`, `GET /v1/experiences`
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

mod options;
mod studio;

use std::{
    collections::BTreeMap,
    fs,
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
    ApprovalOutcome, CloseoutStatus, DEFAULT_EXPERIENCE_STORE, ExperienceBank, ExperienceConfig,
    FallbackModel, FnApprovalGate, GuardMetricsSnapshot, GuardWarning, HttpModelDriver,
    LangfuseExporter, TelemetryConfig, TelemetryCounters, ToolSurface, TurnConfig, TurnLease,
    TurnStatus, builtin_presets, run_leased_turn_with_exporter,
};
use openharness_protocol::{
    ApprovalDecision, ApprovalRequestRecord, KernelProtection, PermissionManager,
    PermissionRuleset, RecalledExperience, SidecarEvent, TurnStopReason, replay_events_after,
    sse_ping_frame,
};
use openharness_provider::{NormalizedUsage, ProviderRequestConfig};
use openharness_session::{
    DurableExecutionStore, ExecutionLease, ExecutionPhase, ExecutionStatus, FileSessionStore,
    JsonlWal, LeaseError, NewExecution, RecoveryDisposition, RecoveryPolicy, Session,
    SessionArtifactRecord, SessionLease, SessionStatus,
};
use openharness_tools::{
    CommandPolicy, CommandTier, SecretRedactor, Toolkit, WorkspaceBoundary, mcp::McpConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[derive(Clone, Debug)]
pub struct SidecarConfig {
    pub bundle_library: Option<Arc<openharness_core::BundleLibrary>>,
    pub domain_scope_hint: Option<String>,
    pub runtime_policy: Option<openharness_core::BundleRuntimePolicy>,
    pub command_policy: Option<CommandPolicy>,
    /// ID and version only. The sidecar never needs the issuer or file inventory.
    pub bundle_identity: Option<(String, String)>,
    pub strict: bool,
    pub parent_sha256: Option<String>,
    pub bundle_manifest_sha256: Option<String>,
    pub bundled_tools: Option<openharness_tools::ToolsManifest>,
    pub bundled_hooks: Option<openharness_tools::HooksManifest>,
    pub experience_bank: Option<Arc<ExperienceBank>>,
    pub host: String,
    pub port: u16,
    pub workspace: PathBuf,
    pub session_root: PathBuf,
    pub auth_token: Option<String>,
    pub provider: ProviderRequestConfig,
    pub telemetry: TelemetryConfig,
    /// Host veto also applies after a bundle library selects a snapshot.
    pub disable_experience: bool,
    pub experience: ExperienceConfig,
    pub experience_store: PathBuf,
    pub preset: Option<String>,
    pub snapshot: openharness_core::SnapshotConfig,
    pub max_steps: Option<u64>,
    pub system_prompt: Option<String>,
    pub tool_surface: Option<ToolSurface>,
    pub default_bash_timeout_ms: Option<u64>,
    pub turn_timeout_ms: Option<u64>,
    pub context_token_budget: Option<u64>,
    pub fallback_models: Vec<FallbackModel>,
    pub mcp: McpConfig,
    pub permission_ruleset: PermissionRuleset,
    pub permission_override: Option<PermissionRuleset>,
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
            telemetry: TelemetryConfig::default(),
            disable_experience: false,
            experience: ExperienceConfig::default(),
            experience_store: DEFAULT_EXPERIENCE_STORE.into(),
            preset: Some("guarded-fix".into()),
            snapshot: Default::default(),
            max_steps: None,
            system_prompt: None,
            tool_surface: None,
            default_bash_timeout_ms: None,
            turn_timeout_ms: None,
            command_policy: None,
            bundle_identity: None,
            bundle_library: None,
            domain_scope_hint: None,
            runtime_policy: None,
            strict: true,
            parent_sha256: None,
            bundle_manifest_sha256: None,
            bundled_tools: None,
            bundled_hooks: None,
            experience_bank: None,
            context_token_budget: None,
            fallback_models: Vec::new(),
            mcp: McpConfig::default(),
            permission_ruleset: PermissionRuleset::PlanOnly,
            permission_override: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TurnStateSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<openharness_protocol::BundleRouteTrace>,
    pub turn_id: String,
    pub session_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<TurnStopReason>,
    pub prompt: String,
    pub answer: String,
    pub steps: u64,
    pub tool_calls: u64,
    pub usage: NormalizedUsage,
    #[serde(default)]
    pub kernel_protection: KernelProtection,
    #[serde(default)]
    pub watchdog: openharness_protocol::WatchdogAssessment,
    #[serde(default)]
    pub recalled_experiences: Vec<RecalledExperience>,
    #[serde(default)]
    pub experience_recall_latency_us: u64,
    #[serde(default, flatten)]
    pub telemetry: TelemetryCounters,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub context_token_budget: Option<u64>,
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

impl TurnStateSnapshot {
    fn apply_protection(&mut self, protection: KernelProtection) {
        self.recalled_experiences
            .clone_from(&protection.recalled_experiences);
        self.experience_recall_latency_us = protection.experience_recall_latency_us;
        self.kernel_protection = protection;
    }
}

struct TurnRuntimeEntry {
    snapshot: TurnStateSnapshot,
    events: Vec<SidecarEvent>,
    cancel_flag: Arc<AtomicBool>,
    approvals: BTreeMap<String, ApprovalRequestRecord>,
    terminal: bool,
    synchronous: bool,
}

struct SharedState {
    exporter: LangfuseExporter,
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
    fn new(mut config: SidecarConfig) -> Result<Arc<Self>, String> {
        openharness_tools::validate_timeouts(
            config.default_bash_timeout_ms,
            config.turn_timeout_ms,
        )?;
        let base = openharness_core::default_bundle(config.preset.as_deref().unwrap_or("default"))?;
        if config.snapshot.preset.is_none() {
            let mut snapshot = base.snapshot.clone();
            snapshot.overlay(&config.snapshot);
            config.snapshot = snapshot;
        }
        let preset = config.snapshot.preset.as_ref().expect("validated preset");
        let permission = openharness_core::parse_ruleset(&preset.permission_ruleset)
            .ok_or("invalid preset permission_ruleset")?;
        if config.strict
            && (permission == PermissionRuleset::Full
                || config
                    .permission_override
                    .as_ref()
                    .is_some_and(|r| !openharness_core::permission_allows_override(&permission, r)))
        {
            return Err(
                "strict mode conflicts with full permissions or a wider permission override".into(),
            );
        }
        config.preset = Some(preset.name.clone());
        config.permission_ruleset = permission;
        config.experience.enabled &= !config.disable_experience
            && config.bundle_manifest_sha256.is_some()
            && config.experience_bank.is_some();
        config.command_policy = CommandPolicy::for_configuration(
            preset.command_policy_profile.as_deref(),
            config
                .command_policy
                .take()
                .or_else(|| base.command_policy.clone()),
        )?
        .filter(|p| p.enabled);
        config.experience.validate()?;
        if let Some(library) = &config.bundle_library {
            if config.bundle_manifest_sha256.is_some() || config.bundle_identity.is_some() {
                return Err("bundle and bundle_library are mutually exclusive".into());
            }
            library.check_paths(&config.workspace, &config.session_root)?;
            library
                .check_tools_policy(
                    config.strict
                        || config
                            .command_policy
                            .as_ref()
                            .is_some_and(|p| p.strict_disable_shell),
                )
                .map_err(|e| e.to_string())?;
        }
        if config.strict
            || config
                .command_policy
                .as_ref()
                .is_some_and(|p| p.strict_disable_shell)
        {
            if config
                .bundled_hooks
                .as_ref()
                .is_some_and(|m| !m.hooks.is_empty())
            {
                return Err(
                    "hooks_manifest is forbidden under strict or shell-disabled policy".into(),
                );
            }
            if config
                .bundled_tools
                .as_ref()
                .is_some_and(|m| !m.tools.is_empty())
            {
                return Err(
                    "tools_manifest is forbidden under strict or shell-disabled policy".into(),
                );
            }
        }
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
                if !entry.file_type().is_ok_and(|ty| ty.is_dir()) {
                    continue;
                }
                let session_id = entry.file_name().to_string_lossy().to_string();
                if session_id.starts_with('.') {
                    continue;
                }
                // Do not recover (or mark interrupted) a live CLI/sidecar session.
                store
                    .lease_manager()
                    .with_idle_session(&session_id, || {
                        store.recover_session_wals(&session_id)?;
                        let decisions = execution_store.recover_session(
                            &session_id,
                            &RecoveryPolicy::default(),
                            now_ms(),
                        )?;
                        recovered_turns += decisions
                            .iter()
                            .filter(|(_, d)| d.disposition != RecoveryDisposition::Ignore)
                            .count();
                        load_persisted_turns(&entry.path(), &mut initial_turns)?;
                        Ok(())
                    })
                    .map_err(|e| format!("failed to recover session {session_id}: {e}"))?;
            }
        }

        Ok(Arc::new(Self {
            exporter: LangfuseExporter::new(&config.telemetry),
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

    // Worker acknowledgements can arrive after the terminal snapshot was saved.
    fn snapshot(&self, entry: &TurnRuntimeEntry) -> Value {
        let mut snapshot = json!(entry.snapshot);
        self.exporter.counters().attach(&mut snapshot);
        snapshot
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

    fn persist_turn_event(&self, event: &SidecarEvent, lease: &SessionLease) {
        let path = self.turn_events_path(&event.session_id, &event.turn_id);
        let _ = JsonlWal::new(path).append_fenced(&self.store.lease_manager(), lease, event);
    }

    fn persist_turn_snapshot(&self, snapshot: &TurnStateSnapshot) {
        let manager = self.store.lease_manager();
        let Ok(Some(lease)) = manager.inspect(&snapshot.session_id) else {
            return;
        };
        if lease.fencing_token_value() != snapshot.kernel_protection.lease_fencing_token {
            return;
        }
        let Ok(_guard) = manager.guard_write(&lease) else {
            return;
        };
        let path = self.turn_snapshot_path(&snapshot.session_id, &snapshot.turn_id);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(snapshot) {
            let staged = path.with_extension("tmp");
            if fs::write(&staged, bytes).is_ok() {
                let _ = fs::rename(staged, path);
            }
        }
    }
}

fn load_persisted_turns(
    session_dir: &Path,
    out: &mut BTreeMap<String, TurnRuntimeEntry>,
) -> openharness_session::SessionResult<()> {
    let turns_dir = session_dir.join("turns");
    let Ok(entries) = fs::read_dir(&turns_dir) else {
        return Ok(());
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
            "queued" | "running" | "waiting_approval" | "awaiting_approval" | "cancelling"
        ) {
            snapshot.status = "interrupted".to_string();
            snapshot.stop_reason = Some(TurnStopReason::Interrupted);
            snapshot.pending_approvals.clear();
            snapshot.updated_at_ms = now_ms();
            if let Ok(bytes) = serde_json::to_vec_pretty(&snapshot) {
                let _ = fs::write(&path, bytes);
            }
        }
        let events_path = path.with_file_name(name.replace(".snapshot.json", ".events.jsonl"));
        let (events, _) = JsonlWal::new(events_path).recover_typed::<SidecarEvent>()?;
        let turn_id = snapshot.turn_id.clone();
        out.insert(
            turn_id,
            TurnRuntimeEntry {
                snapshot,
                events,
                cancel_flag: Arc::new(AtomicBool::new(false)),
                approvals: BTreeMap::new(),
                terminal: true,
                synchronous: false,
            },
        );
    }
    Ok(())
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
            // A paused approval has no client to wake it once this listener stops.
            for entry in state.turns.lock().expect("turns mutex").values() {
                if !entry.terminal {
                    entry.cancel_flag.store(true, Ordering::SeqCst);
                }
            }
            state.notify.notify_all();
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

    if req.method == "GET" && matches!(req.path.as_str(), "/" | "/studio") {
        studio::serve(&mut stream, &state.config.workspace);
        return;
    }

    // Health endpoints stay open for liveness probes.
    if req.method == "GET" && (req.path == "/healthz" || req.path == "/api/health") {
        let mut payload = json!({
            "ok": true,
            "service": "openharness", "binary": "openharness",
            "version": env!("CARGO_PKG_VERSION"),
            "workspace": state.config.workspace.to_string_lossy(),
            "auth_required": state.config.auth_token.is_some(),
            "recovered_turns": state.recovered_turns,
        });
        state.exporter.counters().attach(&mut payload);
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
        ("GET", "/v1/experiences") => {
            let config = &state.config.experience;
            let bank = state
                .config
                .experience_bank
                .as_ref()
                .filter(|_| config.enabled);
            let summaries: Vec<_> = bank.into_iter().flat_map(|b| b.records())
                .filter(|r| r.in_scope(config.active_domain_scope.as_deref()))
                .map(|record| json!({
                "domain_scope": record.effective_domain_scope(),
                "exp_id": record.exp_id, "version": record.version, "domain": record.domain,
                "source_trace_ids": record.source_trace_ids, "langfuse_url_hint": record.langfuse_url_hint,
                "trigger_keywords": record.trigger_keywords, "scenario_summary": record.scenario_summary,
                "status": record.status,
            })).collect();
            (
                200,
                json!({
                    "store_path": SecretRedactor::new().redact_str(&state.config.experience_store.to_string_lossy()),
                    "active_domain_scope": config.active_domain_scope, "active_count": summaries.len(), "enabled": config.enabled,
                    "min_similarity_threshold": config.min_similarity_threshold,
                    "top_k": config.top_k, "experiences": summaries,
                }),
            )
        }
        ("GET", "/v1/policy") => (200, policy_summary(&state.config)),
        ("GET", "/v1/presets") => (200, json!({"presets": builtin_presets()})),
        ("POST", "/v1/sessions") => handle_create_session(state, &body_json),
        ("GET", "/v1/sessions") => handle_list_sessions(state),
        _ => {
            // /v1/sessions/{session_id}
            if let Some(rest) = req.path.strip_prefix("/v1/sessions/") {
                let segments: Vec<&str> = rest.split('/').collect();
                if !valid_id(segments[0]) {
                    return invalid_request("invalid session_id");
                }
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

// Project public fields explicitly. Rules can contain private patterns and descriptions.
fn policy_summary(config: &SidecarConfig) -> Value {
    let active = config.command_policy.as_ref();
    let mut summary = json!({
        "enabled": active.is_some(), "host_locked": active.is_some() || config.strict || config.bundle_library.is_some(), "strict": config.strict, "preset": config.preset,
        "tool_surface": config.tool_surface.or_else(|| config.snapshot.preset.as_ref().and_then(|p|p.tool_surface)).unwrap_or_else(|| ToolSurface::for_preset(config.preset.as_deref())),
        "default_bash_timeout_ms": config.default_bash_timeout_ms.unwrap_or(openharness_tools::DEFAULT_BASH_TIMEOUT_MS),
        "turn_timeout_ms": config.turn_timeout_ms,
        "bundle_library":config.bundle_library.as_ref().map(|lib|lib.summary()),
        "profile": null, "strict_disable_shell": false, "disabled_tools": [],
        "default_action": null, "allow_read_rules": [], "ask_remediate_rules": [],
        "denied_resources": [], "bundle": null,
    });
    if let Some(policy) = active {
        let ids = |tier| {
            policy
                .rules
                .iter()
                .filter(|r| r.tier == tier)
                .map(|r| &r.id)
                .collect::<Vec<_>>()
        };
        let mut disabled = policy.disabled_tools.clone();
        disabled.insert(openharness_tools::CUSTOM_TOOL_ID.into());
        disabled.insert(openharness_tools::LIFECYCLE_HOOK_TOOL_ID.into());
        if policy.strict_disable_shell {
            disabled.insert("bash".into());
        }
        let mut denied = CommandPolicy::default().denied_resources;
        denied.extend(policy.denied_resources.iter().cloned());
        summary["profile"] = json!(policy.profile.as_deref().unwrap_or("custom"));
        summary["strict_disable_shell"] = json!(policy.strict_disable_shell);
        summary["disabled_tools"] = json!(disabled);
        summary["default_action"] = json!(policy.default_action);
        summary["allow_read_rules"] = json!(ids(CommandTier::AllowRead));
        summary["ask_remediate_rules"] = json!(ids(CommandTier::AskRemediate));
        summary["denied_resources"] = json!(denied);
    }
    if config.strict && active.is_none() {
        summary["disabled_tools"] = json!([
            openharness_tools::CUSTOM_TOOL_ID,
            openharness_tools::LIFECYCLE_HOOK_TOOL_ID
        ]);
    }
    if let (Some((id, version)), Some(digest)) =
        (&config.bundle_identity, &config.bundle_manifest_sha256)
    {
        summary["bundle"] = json!({"bundle_id":id,"version":version,"bundle_sha256":digest});
    }
    SecretRedactor::new().redact_value(&summary).0
}

fn invalid_request(error: impl ToString) -> (u16, Value) {
    (
        400,
        json!({"error":error.to_string(),"code":"invalid_request"}),
    )
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.starts_with('.') && !id.contains(['/', '\\', '\0'])
}

fn handle_create_session(state: &Arc<SharedState>, body: &Value) -> (u16, Value) {
    let session_id = body
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| state.next_id("sess"));
    if !valid_id(&session_id) {
        return invalid_request("invalid session_id");
    }
    let workspace = match WorkspaceBoundary::new(&state.config.workspace)
        .resolve_optional(body.get("workspace").and_then(Value::as_str))
    {
        Ok(path) => path,
        Err(err) => return invalid_request(err),
    };
    let mut session = Session::new(&session_id, &workspace);
    session.metadata = match options::session_defaults(&state.config, body) {
        Ok(metadata) => metadata,
        Err(e) => return e.response(),
    };
    match state
        .store
        .lease_manager()
        .with_idle_session(&session_id, || {
            if state.store.load_session(&session_id).is_ok() {
                return Ok(false);
            }
            state.store.save_state(&session, None)?;
            Ok(true)
        }) {
        Ok(Some(true)) => {}
        Ok(_) => {
            return (
                409,
                json!({"code":"session_exists","error":"session already exists"}),
            );
        }
        Err(e) => return (500, json!({"code":"internal_error","error":e.to_string()})),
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
    let (latest_watchdog, lineage) = {
        let turns = state.turns.lock().expect("turns mutex");
        let last = turns
            .values()
            .filter(|entry| {
                entry.terminal
                    && entry.snapshot.session_id == session_id
                    && entry.snapshot.watchdog.window_turns_evaluated > 0
            })
            .map(|entry| &entry.snapshot)
            .max_by_key(|s| (s.kernel_protection.lease_fencing_token, s.updated_at_ms));
        match last {
            Some(snapshot) => (
                Some(snapshot.watchdog.clone()),
                snapshot.kernel_protection.lineage(),
            ),
            None => (
                None,
                json!({
                    "active_bundle_sha256":state.config.bundle_manifest_sha256,
                    "parent_sha256":state.config.parent_sha256,
                    "domain_scope":session.metadata.get("experience").and_then(|v|v["active_domain_scope"].as_str())
                        .or(state.config.experience.active_domain_scope.as_deref())
                }),
            ),
        }
    };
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
            "latest_watchdog": latest_watchdog, "lineage":lineage,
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

    let approval_wait = match body.get("approval_wait_timeout_ms") {
        None | Some(Value::Null) => Duration::ZERO,
        Some(value) => match value.as_u64() {
            Some(ms) => Duration::from_millis(ms),
            None => {
                return invalid_request("approval_wait_timeout_ms must be a non-negative integer");
            }
        },
    };
    if !valid_id(&turn_id) {
        return invalid_request("invalid turn_id");
    }
    if !state.config.session_root.join(session_id).is_dir() {
        return (
            404,
            json!({"error":"session not found","code":"session_not_found"}),
        );
    }
    let lease = match TurnLease::acquire(&state.store, session_id, &turn_id) {
        Ok(lease) => lease,
        Err(
            ref err @ LeaseError::LeaseConflict {
                ref holder_id,
                fencing_token,
                expires_at_ms,
                ..
            },
        ) => {
            return (
                409,
                json!({
                    "error": err.to_string(), "code": "lease_conflict",
                    "active_lease": { "session_id":session_id, "holder_id":holder_id, "fencing_token":fencing_token, "expires_at_ms":expires_at_ms }
                }),
            );
        }
        Err(e @ LeaseError::InvalidInput(_)) => return invalid_request(e),
        Err(e) => return (500, json!({"code":"internal_error","error":e.to_string()})),
    };
    let Ok(mut session) = state.store.load_session(session_id) else {
        return (
            404,
            json!({"error":"session not found","code":"session_not_found"}),
        );
    };
    let (turn_cfg, permissions, driver) =
        match options::prepare_turn(&state.config, &session, &turn_id, body) {
            Ok(turn) => turn,
            Err(e) => return e.response(),
        };

    let now = now_ms();
    // The queued snapshot and lifecycle record precede the worker. Scrub both
    // at admission, while core independently accounts for the prompt once.
    let safe_prompt = SecretRedactor::new().redact(&turn_cfg.prompt);
    let initial_snapshot = TurnStateSnapshot {
        routing: turn_cfg.bundle_routing.clone(),
        turn_id: turn_id.clone(),
        session_id: session_id.to_string(),
        status: "queued".to_string(),
        stop_reason: None,
        prompt: safe_prompt.redacted,
        telemetry: state.exporter.counters(),
        recalled_experiences: Vec::new(),
        experience_recall_latency_us: 0,
        answer: String::new(),
        steps: 0,
        tool_calls: 0,
        usage: NormalizedUsage::default(),
        watchdog: Default::default(),
        kernel_protection: KernelProtection {
            active_bundle_sha256: turn_cfg.bundle_manifest_sha256.clone(),
            parent_sha256: turn_cfg.parent_sha256.clone(),
            domain_scope: turn_cfg.experience.active_domain_scope.clone(),
            lease_fencing_token: lease.lease().fencing_token_value(),
            redacted_secrets_count: safe_prompt.count as u64,
            ..Default::default()
        }
        .with_routing(turn_cfg.bundle_routing.as_ref()),
        preset: turn_cfg.preset.clone(),
        context_token_budget: turn_cfg.context_token_budget,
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
        if let Some(existing) = turns.get(&turn_id) {
            if existing.terminal
                && existing.snapshot.session_id == session_id
                && existing.snapshot.prompt == initial_snapshot.prompt
            {
                return (200, state.snapshot(existing));
            }
            return (
                409,
                json!({"error":"turn_id in use","code":"turn_conflict"}),
            );
        }
        // Record durable turn execution in DurableExecutionStore.
        if let Err(err) = state.execution_store.create_fenced(
            NewExecution {
                execution_id: turn_id.clone(),
                session_id: session_id.to_string(),
                kind: openharness_session::ExecutionKind::Turn,
                parent_execution_id: None,
                status: ExecutionStatus::Running,
                phase: ExecutionPhase::Provider,
                attempt: 1,
                idempotency_key: format!("turn:{turn_id}"),
                lease: Some(ExecutionLease::new(&state.owner_id, now, 300_000)),
                metadata: BTreeMap::from([("prompt".to_string(), json!(initial_snapshot.prompt))]),
            },
            lease.lease(),
        ) {
            return (
                500,
                json!({"code":"internal_error", "error":err.to_string()}),
            );
        }

        turns.insert(
            turn_id.clone(),
            TurnRuntimeEntry {
                snapshot: initial_snapshot.clone(),
                events: Vec::new(),
                cancel_flag: Arc::clone(&cancel_flag),
                approvals: BTreeMap::new(),
                terminal: false,
                synchronous: !async_mode,
            },
        );
    }
    state.persist_turn_snapshot(&initial_snapshot);

    let state_worker = Arc::clone(state);
    let worker = thread::spawn(move || {
        execute_turn_worker(
            &state_worker,
            &turn_cfg,
            &mut session,
            permissions,
            driver,
            cancel_flag,
            lease,
        );
    });

    if !async_mode {
        // Only approval suspension consumes the caller's wait budget. Returning
        // the snapshot detaches the worker without cancelling its lease or gate.
        let mut turns = state.turns.lock().expect("turns mutex");
        let mut remaining = approval_wait;
        loop {
            let entry = &turns[&turn_id];
            if entry.terminal {
                return (200, state.snapshot(entry));
            }
            if worker.is_finished() {
                return (
                    500,
                    json!({"code":"internal_error","error":"turn worker stopped"}),
                );
            }
            let waiting = !entry.snapshot.pending_approvals.is_empty();
            if waiting && remaining.is_zero() {
                return (200, state.snapshot(entry));
            }
            let started = Instant::now();
            let interval = Duration::from_secs(1);
            let wait = if waiting {
                remaining.min(interval)
            } else {
                interval
            };
            turns = state
                .notify
                .wait_timeout(turns, wait)
                .expect("condvar wait")
                .0;
            if waiting {
                remaining = remaining.saturating_sub(started.elapsed());
            }
        }
    }

    (
        202,
        json!({
            "turn_id": turn_id,
            "session_id": session_id,
            "status": "queued",
            "preset": initial_snapshot.preset,
            "kernel_protection": initial_snapshot.kernel_protection,
            "events_url": format!("/v1/turns/{turn_id}/events"),
        }),
    )
}

fn execute_turn_worker(
    state: &Arc<SharedState>,
    turn_cfg: &TurnConfig,
    session: &mut Session,
    permissions: PermissionManager,
    mut driver: HttpModelDriver,
    cancel_flag: Arc<AtomicBool>,
    lease: TurnLease,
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

    let state_for_gate = Arc::clone(state);
    let turn_id_gate = turn_cfg.turn_id.clone();
    let cancel_gate = Arc::clone(&cancel_flag);
    let mut approval_gate = FnApprovalGate(move |req: ApprovalRequestRecord| {
        let request_id = req.request_id;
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
    let mut terminal_event = None;
    let mut on_event = |event: SidecarEvent| {
        // Publish the terminal event only after final state is visible and the lease released.
        if event.is_terminal() {
            terminal_event = Some(event);
            return;
        }
        state_for_events.persist_turn_event(&event, lease.lease());
        let mut turns = state_for_events.turns.lock().expect("turns mutex");
        if let Some(entry) = turns.get_mut(&turn_id_events) {
            if let Some(value) = event.params.get("kernel_protection")
                && let Ok(protection) = serde_json::from_value(value.clone())
            {
                entry.snapshot.apply_protection(protection);
            }
            if event.method == "policy/command_blocked" {
                state_for_events.persist_turn_snapshot(&entry.snapshot);
            }
            if let Some(value) = event.params.get("usage")
                && let Ok(usage) = serde_json::from_value(value.clone())
            {
                entry.snapshot.usage = usage;
            }
            // Install the request before exposing the SSE event to fast approvers.
            if event.method == "turn/approval_requested"
                && let Ok(request) =
                    serde_json::from_value::<ApprovalRequestRecord>(event.params.clone())
            {
                entry
                    .approvals
                    .insert(request.request_id.clone(), request.clone());
                // Preserve the historical async status used by SDKs and Studio.
                entry.snapshot.status = if entry.synchronous {
                    "awaiting_approval"
                } else {
                    "waiting_approval"
                }
                .into();
                entry.snapshot.stop_reason = Some(TurnStopReason::AwaitingApproval);
                let _ = state_for_events.execution_store.transition_turn_fenced(
                    lease.lease(),
                    &turn_id_events,
                    entry.snapshot.stop_reason,
                );
                entry.snapshot.pending_approvals = vec![request];
                state_for_events.persist_turn_snapshot(&entry.snapshot);
            }
            if event.method == "turn/approval_resolved" {
                let _ = state_for_events.execution_store.transition_turn_fenced(
                    lease.lease(),
                    &turn_id_events,
                    None,
                );
            }
            entry.events.push(event);
            entry.snapshot.updated_at_ms = now_ms();
        }
        state_for_events.notify.notify_all();
    };

    let result = run_leased_turn_with_exporter(
        turn_cfg,
        &state.store,
        session,
        permissions,
        &toolkit,
        &mut driver,
        &mut approval_gate,
        &cancel_flag,
        &mut on_event,
        lease.lease(),
        &state.exporter,
    );

    let mut turns = state.turns.lock().expect("turns mutex");
    let Some(entry) = turns.get_mut(&turn_cfg.turn_id) else {
        return;
    };
    let result = result.and_then(|outcome| {
        state
            .execution_store
            .transition_turn_outcome_fenced(
                lease.lease(),
                &turn_cfg.turn_id,
                match outcome.status {
                    TurnStatus::Completed => ExecutionStatus::Completed,
                    TurnStatus::Incomplete => ExecutionStatus::Incomplete,
                    TurnStatus::Cancelled => ExecutionStatus::Cancelled,
                    TurnStatus::Failed => ExecutionStatus::Failed,
                },
                Some(outcome.stop_reason),
            )
            .map_err(|e| format!("failed to persist terminal state: {e}"))?;
        Ok(outcome)
    });
    match result {
        Ok(outcome) => {
            entry.snapshot.status = outcome.status.as_str().to_string();
            entry.snapshot.stop_reason = Some(outcome.stop_reason);
            entry.snapshot.answer = outcome.answer;
            entry.snapshot.steps = outcome.steps;
            entry.snapshot.tool_calls = outcome.tool_calls;
            entry.snapshot.usage = outcome.usage;
            entry.snapshot.apply_protection(outcome.kernel_protection);
            entry.snapshot.watchdog = outcome.watchdog;
            entry.snapshot.closeout_status = outcome.closeout_status;
            entry.snapshot.missing_artifacts = outcome.missing_artifacts;
            entry.snapshot.warnings = outcome.warnings;
            entry.snapshot.folded_artifacts = outcome.folded_artifacts;
            entry.snapshot.guard_metrics = Some(outcome.guard_metrics);
            entry.snapshot.error = outcome.error;
        }
        Err(err) => {
            let err = SecretRedactor::new().redact_str(&err);
            entry.snapshot.status = "failed".to_string();
            entry.snapshot.error = Some(err.clone());
            entry.snapshot.stop_reason = Some(TurnStopReason::Failed);
            let _ = state.execution_store.transition_turn_fenced(
                lease.lease(),
                &turn_cfg.turn_id,
                entry.snapshot.stop_reason,
            );
            let seq = entry.events.last().map(|e| e.sequence + 1).unwrap_or(1);
            terminal_event = Some(SidecarEvent::new(
                &turn_cfg.session_id,
                &turn_cfg.turn_id,
                seq,
                "turn/failed",
                json!({"error":err,"status":"failed","stop_reason":entry.snapshot.stop_reason,
                    "watchdog": entry.snapshot.watchdog, "lineage":entry.snapshot.kernel_protection.lineage(),
                    "kernel_protection":entry.snapshot.kernel_protection,"usage":entry.snapshot.usage}),
                now_ms(),
            ));
        }
    }
    entry.snapshot.pending_approvals.clear();
    entry.snapshot.updated_at_ms = now_ms();
    entry.snapshot.telemetry = state.exporter.counters();
    entry.terminal = true;
    state.persist_turn_snapshot(&entry.snapshot);
    if let Some(event) = terminal_event {
        state.persist_turn_event(&event, lease.lease());
        entry.events.push(event);
    }
    drop(lease);
    drop(turns);
    state.notify.notify_all();
}

fn handle_get_turn(state: &Arc<SharedState>, turn_id: &str) -> (u16, Value) {
    let turns = state.turns.lock().expect("turns mutex");
    match turns.get(turn_id) {
        Some(entry) => (200, state.snapshot(entry)),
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
        .map(|text| SecretRedactor::new().redact_str(text));

    let mut turns = state.turns.lock().expect("turns mutex");
    let Some(entry) = turns.get_mut(turn_id) else {
        return (
            404,
            json!({"error": format!("turn not found: {turn_id}"), "code": "turn_not_found"}),
        );
    };
    if entry.terminal {
        return (
            409,
            json!({"error":"turn already finished","code":"turn_finished"}),
        );
    }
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
    if matches!(
        entry.snapshot.status.as_str(),
        "waiting_approval" | "awaiting_approval"
    ) {
        entry.snapshot.status = "running".to_string();
        entry.snapshot.stop_reason = None;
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
        403 => "Forbidden",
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
