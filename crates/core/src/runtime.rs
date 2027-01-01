//! Unified `AgentRuntime` loop shared by CLI (`openharness run`), HTTP/SSE Sidecar
//! (`openharness serve`), and Rust embedders.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use openharness_protocol::{
    ApprovalDecision, ApprovalRequestRecord, ChatMessage, KernelProtection, PermissionManager,
    PermissionRuleset, Role, SidecarEvent, ToolCall, ToolCallPolicy, ToolChoice, ToolResult,
    ToolSchema, TurnStopReason, Usage, pattern_for, tool_error_class,
};
use openharness_provider::{NormalizedUsage, ProviderExecutionMetadata, ProviderStepResponse};
use openharness_session::{
    FileSessionStore, Session, SessionArtifactRecord, SessionEventOptions, SessionLease,
    SessionStatus, StartRunOptions,
};
use openharness_tools::{SecretRedactor, Toolkit, mcp::McpConfig, policy_error_class};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    ContextPackBuildOptions, ContextPackBuilder, ContextPackInput, TurnLease,
    bundle_router::{QuarantineEntry, QuarantineStore},
    compaction::{
        CompactionContext, CompactionHysteresisState, ContextBudgetConfig, MicroCompactor,
    },
    folding::{ToolOutputFoldConfig, fold_tool_output},
    guard::{
        CloseoutStatus, ExecutionGuard, ExecutionGuardConfig, GuardMetricsSnapshot, GuardWarning,
        ToolCallGuardDecision,
    },
    live_model::accumulate_usage,
    turn_tools::{TurnTools, record_tool_error},
};

pub trait ModelDriver: Send {
    fn step(
        &mut self,
        system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<ProviderStepResponse, String>;

    fn step_with_policy(
        &mut self,
        system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
        policy: &ToolCallPolicy,
    ) -> Result<ProviderStepResponse, String> {
        self.step(
            system_prompt,
            messages,
            if matches!(policy.choice, ToolChoice::None) {
                &[]
            } else {
                tools
            },
        )
    }

    fn configure_generation(&mut self, _generation: &GenerationConfig) {}

    fn execution_metadata(&self) -> Option<&ProviderExecutionMetadata> {
        None
    }
}

pub use crate::live_model::HttpModelDriver;

/// Deterministic scripted driver for tests and offline reproducible examples.
pub struct ScriptedModelDriver {
    steps: VecDeque<Result<ProviderStepResponse, String>>,
    pub seen_messages: Vec<Vec<ChatMessage>>,
    pub seen_tool_names: Vec<Vec<String>>,
}

impl ScriptedModelDriver {
    #[must_use]
    pub fn new(steps: Vec<ProviderStepResponse>) -> Self {
        Self {
            steps: steps.into_iter().map(Ok).collect(),
            seen_messages: Vec::new(),
            seen_tool_names: Vec::new(),
        }
    }

    #[must_use]
    pub fn from_results(steps: Vec<Result<ProviderStepResponse, String>>) -> Self {
        Self {
            steps: steps.into(),
            seen_messages: Vec::new(),
            seen_tool_names: Vec::new(),
        }
    }
}

impl ModelDriver for ScriptedModelDriver {
    fn step(
        &mut self,
        _system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<ProviderStepResponse, String> {
        self.seen_messages.push(messages.to_vec());
        self.seen_tool_names
            .push(tools.iter().map(|t| t.name.clone()).collect());
        self.steps.pop_front().unwrap_or_else(|| {
            Ok(ProviderStepResponse {
                text: "Done.".to_string(),
                tool_calls: Vec::new(),
                finish_reason: "stop".to_string(),
                usage: Usage::default(),
                events: Vec::new(),
            })
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Approved,
    Denied(String),
    Cancelled,
}

/// Hook invoked whenever a tool call hits `PermissionAction::Ask`.
pub trait ApprovalGate: Send {
    fn request_approval(&mut self, request: ApprovalRequestRecord) -> ApprovalOutcome;
}

/// Non-interactive fail-closed gate that denies any tool requiring approval.
pub struct DenyAllApprovalGate;

impl ApprovalGate for DenyAllApprovalGate {
    fn request_approval(&mut self, request: ApprovalRequestRecord) -> ApprovalOutcome {
        ApprovalOutcome::Denied(format!(
            "tool `{}` requires interactive approval (running non-interactively)",
            request.tool_name
        ))
    }
}

/// Permissive gate for trusted automation (`--yes`).
pub struct AllowAllApprovalGate;

impl ApprovalGate for AllowAllApprovalGate {
    fn request_approval(&mut self, _request: ApprovalRequestRecord) -> ApprovalOutcome {
        ApprovalOutcome::Approved
    }
}

/// Closure-backed approval gate (used by HTTP/SSE sidecar to pause & resume turns).
pub struct FnApprovalGate<F>(pub F);

impl<F> ApprovalGate for FnApprovalGate<F>
where
    F: FnMut(ApprovalRequestRecord) -> ApprovalOutcome + Send,
{
    fn request_approval(&mut self, request: ApprovalRequestRecord) -> ApprovalOutcome {
        (self.0)(request)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct GenerationConfig {
    pub thinking: Option<Value>,
    pub reasoning_effort: Option<String>,
    pub temperature: Option<f64>,
    pub max_output_tokens: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct HandoverHygieneConfig {
    pub check_git_hygiene: bool,
    pub allow_test_file_edits: bool,
}

fn default_max_before_finish_vetoes() -> u64 {
    openharness_tools::DEFAULT_MAX_BEFORE_FINISH_VETOES
}

const MAX_CONSECUTIVE_TRUNCATIONS: u8 = 2;

/// A projection of the tools allowed by the host's permissions and command policy.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSurface {
    /// Four workspace primitives plus list/invoke for mounted tools. Hooks run in the loop.
    Slim,
    /// All policy-eligible tools, including registration when permitted.
    Full,
}

impl ToolSurface {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Slim => "slim",
            Self::Full => "full",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "slim" => Some(Self::Slim),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    #[must_use]
    pub fn for_preset(preset: Option<&str>) -> Self {
        match preset.map(crate::presets::canonical_preset_name) {
            Some("sandbox") => Self::Slim,
            _ => Self::Full,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TurnConfig {
    #[serde(default)]
    pub generation: GenerationConfig,
    #[serde(default)]
    pub handover_hygiene: HandoverHygieneConfig,
    #[serde(default)]
    pub command_policy: Option<openharness_tools::CommandPolicy>,
    #[serde(default)]
    pub bundle_manifest_sha256: Option<String>,
    #[serde(default, rename = "routing", skip_serializing_if = "Option::is_none")]
    pub bundle_routing: Option<openharness_protocol::BundleRouteTrace>,
    #[serde(skip)]
    pub(crate) snapshot_sha256: Option<String>,
    /// The common tool surface of all host-approved routes.
    #[serde(skip)]
    pub(crate) route_disabled_schemas: BTreeSet<String>,
    #[serde(skip)]
    pub(crate) route_has_custom_tools: bool,
    #[serde(skip)]
    pub(crate) route_has_tool_tombstones: bool,
    #[serde(skip)]
    pub(crate) route_offline: bool,
    #[serde(default)]
    pub parent_sha256: Option<String>,
    #[serde(default = "default_strict")]
    pub strict: bool,
    pub workspace: PathBuf,
    pub session_id: String,
    pub turn_id: String,
    pub prompt: String,
    #[serde(default)]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub recalled_experience_ids: Vec<String>,
    #[serde(default)]
    pub experience: crate::ExperienceConfig,
    /// Only the embedding host selects a store. Sidecars share an immutable index.
    #[serde(skip, default = "default_experience_store")]
    pub experience_store: PathBuf,
    #[serde(skip)]
    pub experience_bank: Option<Arc<crate::ExperienceBank>>,
    #[serde(skip)]
    pub bundled_tools: Option<openharness_tools::ToolsManifest>,
    #[serde(skip)]
    pub bundled_hooks: Option<openharness_tools::HooksManifest>,
    #[serde(default = "default_max_before_finish_vetoes")]
    pub max_before_finish_vetoes_per_turn: u64,
    #[serde(default)]
    pub watchdog: crate::WatchdogConfig,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub tool_surface: Option<ToolSurface>,
    #[serde(skip)]
    pub(crate) preset_tool_surface: Option<ToolSurface>,
    #[serde(skip)]
    pub(crate) implicit_default_sha256: Option<String>,
    #[serde(skip)]
    pub(crate) tool_descriptions: BTreeMap<String, String>,
    #[serde(skip)]
    pub(crate) skill_files: BTreeMap<String, String>,
    #[serde(skip)]
    pub(crate) skill_catalog: Option<String>,
    #[serde(default)]
    pub default_bash_timeout_ms: Option<u64>,
    #[serde(default)]
    pub turn_timeout_ms: Option<u64>,
    /// Only the embedding host may configure executable MCP servers.
    #[serde(skip)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub provider_name: String,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub guard: ExecutionGuardConfig,
    #[serde(default)]
    pub fold: ToolOutputFoldConfig,
    #[serde(default)]
    pub context_token_budget: Option<u64>,
    #[serde(default)]
    pub compaction: Option<ContextBudgetConfig>,
    #[serde(default = "default_permission_ruleset")]
    pub permission_ruleset: PermissionRuleset,
}

fn default_experience_store() -> PathBuf {
    crate::DEFAULT_EXPERIENCE_STORE.into()
}

fn default_strict() -> bool {
    true
}

fn default_permission_ruleset() -> PermissionRuleset {
    PermissionRuleset::PlanOnly
}

/// Redacted inputs shared by HTTP admission and the runtime, before dynamic recall.
pub struct PreparedTurnInputs {
    pub prompt: String,
    pub protection: KernelProtection,
    system: Option<String>,
}

impl TurnConfig {
    /// Call after applying host, snapshot, session and turn settings, including
    /// any rules appended to the permission manager by the embedding host.
    #[must_use]
    pub fn prepare_inputs(
        &self,
        permissions: &PermissionManager,
        lease_fencing_token: u64,
    ) -> PreparedTurnInputs {
        let prompt = SecretRedactor.redact(&self.prompt);
        let mut system = self.system_prompt.clone();
        if let Some(catalog) = &self.skill_catalog {
            let text = system.get_or_insert_with(String::new);
            text.push_str("\n\n");
            text.push_str(catalog);
        }
        let system = system.as_deref().map(|s| SecretRedactor.redact(s));
        let redacted_secrets_count = (prompt.count + system.as_ref().map_or(0, |s| s.count)) as u64;
        let system = system.map(|s| s.redacted);
        let summary = self.harness_config_summary(permissions, system.as_deref());
        let protection = KernelProtection {
            harness_config_sha256: openharness_protocol::canonical_json_fingerprint(&summary),
            harness_config_summary: summary,
            active_bundle_sha256: self.bundle_manifest_sha256.clone(),
            parent_sha256: self.parent_sha256.clone(),
            domain_scope: self.experience.active_domain_scope.clone(),
            redacted_secrets_count,
            lease_fencing_token,
            ..Default::default()
        }
        .with_routing(self.bundle_routing.as_ref());
        PreparedTurnInputs {
            prompt: prompt.redacted,
            system,
            protection,
        }
    }

    pub(crate) fn effective_compaction_budget(&self) -> ContextBudgetConfig {
        self.compaction.clone().unwrap_or_else(|| {
            ContextBudgetConfig::from_input_limit(
                self.context_token_budget
                    .unwrap_or(crate::DEFAULT_MAX_INPUT_TOKENS),
            )
        })
    }

    pub(crate) fn effective_max_vetoes(&self) -> u64 {
        self.max_before_finish_vetoes_per_turn
            .clamp(1, openharness_tools::MAX_BEFORE_FINISH_VETOES_CAP)
    }

    pub(crate) fn effective_bash_timeout_ms(&self) -> u64 {
        self.default_bash_timeout_ms
            .unwrap_or(openharness_tools::DEFAULT_BASH_TIMEOUT_MS)
    }

    #[must_use]
    pub fn effective_tool_surface(&self) -> ToolSurface {
        self.tool_surface
            .or(self.preset_tool_surface)
            .unwrap_or_else(|| ToolSurface::for_preset(self.preset.as_deref()))
    }

    /// Resolve explicit provider settings over preset defaults for CLI and sidecar callers.
    pub fn sync_generation(&mut self, provider: &mut openharness_provider::ProviderRequestConfig) {
        provider.max_output_tokens = provider
            .max_output_tokens
            .or(self.generation.max_output_tokens);
        self.generation = GenerationConfig {
            max_output_tokens: provider.max_output_tokens,
            thinking: provider.thinking.clone(),
            reasoning_effort: provider.reasoning_effort.clone(),
            temperature: provider.temperature,
        };
    }

    pub fn set_context_budget(&mut self, limit: Option<u64>, high: Option<u64>, low: Option<u64>) {
        self.context_token_budget = limit.or(self.context_token_budget);
        if self.compaction.is_some() || high.is_some() || low.is_some() {
            let cap = self
                .context_token_budget
                .unwrap_or(crate::DEFAULT_MAX_INPUT_TOKENS);
            let budget = self
                .compaction
                .get_or_insert_with(|| ContextBudgetConfig::from_input_limit(cap));
            budget.max_input_tokens = cap;
            // A new cap or trigger invalidates the preset's dependent defaults.
            if limit.is_some() || high.is_some() {
                budget.high_watermark_tokens = high;
                budget.low_watermark_tokens = low;
            } else if low.is_some() {
                budget.low_watermark_tokens = low;
            }
        }
    }

    #[must_use]
    pub fn new(
        workspace: impl Into<PathBuf>,
        session_id: impl Into<String>,
        turn_id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        let mut turn = Self {
            generation: GenerationConfig::default(),
            handover_hygiene: HandoverHygieneConfig::default(),
            workspace: workspace.into(),
            session_id: session_id.into(),
            turn_id: turn_id.into(),
            prompt: prompt.into(),
            trace_id: None,
            recalled_experience_ids: Vec::new(),
            experience: crate::ExperienceConfig::default(),
            experience_store: default_experience_store(),
            experience_bank: None,
            bundled_tools: None,
            bundled_hooks: None,
            max_before_finish_vetoes_per_turn: default_max_before_finish_vetoes(),
            watchdog: Default::default(),
            system_prompt: None,
            preset: None,
            tool_surface: None,
            preset_tool_surface: None,
            implicit_default_sha256: None,
            tool_descriptions: BTreeMap::new(),
            skill_files: BTreeMap::new(),
            skill_catalog: None,
            default_bash_timeout_ms: None,
            turn_timeout_ms: None,
            command_policy: None,
            bundle_manifest_sha256: None,
            bundle_routing: None,
            snapshot_sha256: None,
            route_disabled_schemas: BTreeSet::new(),
            route_has_custom_tools: false,
            route_has_tool_tombstones: false,
            route_offline: false,
            parent_sha256: None,
            strict: true,
            mcp: McpConfig::default(),
            provider_name: "openai".to_string(),
            model_id: "gpt-4o-mini".to_string(),
            guard: ExecutionGuardConfig::default(),
            fold: ToolOutputFoldConfig::default(),
            context_token_budget: Some(crate::DEFAULT_MAX_INPUT_TOKENS),
            compaction: None,
            permission_ruleset: default_permission_ruleset(),
        };
        // CLI and HTTP validate their selected snapshot before constructing a
        // turn. A broken, unrelated default must not panic an embedder.
        if turn.apply_preset("default").is_err() {
            turn.permission_ruleset = PermissionRuleset::None;
        }
        turn
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    #[default]
    Completed,
    Incomplete,
    Failed,
    Cancelled,
}

impl TurnStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Incomplete => "incomplete",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TurnOutcome {
    #[serde(default, rename = "routing", skip_serializing_if = "Option::is_none")]
    pub bundle_routing: Option<openharness_protocol::BundleRouteTrace>,
    pub session_id: String,
    pub turn_id: String,
    pub status: TurnStatus,
    pub stop_reason: TurnStopReason,
    pub answer: String,
    pub steps: u64,
    pub tool_calls: u64,
    pub usage: NormalizedUsage,
    #[serde(default)]
    pub kernel_protection: KernelProtection,
    #[serde(default)]
    pub watchdog: openharness_protocol::WatchdogAssessment,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub context_token_budget: Option<u64>,
    pub closeout_status: CloseoutStatus,
    pub missing_artifacts: Vec<String>,
    pub warnings: Vec<GuardWarning>,
    pub folded_artifacts: Vec<SessionArtifactRecord>,
    pub guard_metrics: GuardMetricsSnapshot,
    #[serde(default)]
    pub compactions: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Runs one durable agent turn through `ContextPack`, `ExecutionGuard`, `Toolkit`, and `FileSessionStore`.
#[allow(clippy::too_many_arguments)]
pub fn run_agent_turn(
    config: &TurnConfig,
    store: &FileSessionStore,
    session: &mut Session,
    permissions: PermissionManager,
    toolkit: &Toolkit,
    driver: &mut dyn ModelDriver,
    approval_gate: &mut dyn ApprovalGate,
    cancel_flag: &Arc<AtomicBool>,
    event_sink: &mut dyn FnMut(SidecarEvent),
) -> Result<TurnOutcome, String> {
    let lease = TurnLease::acquire(store, &config.session_id, &config.turn_id)
        .map_err(|e| e.to_string())?;
    run_leased_turn(
        config,
        store,
        session,
        permissions,
        toolkit,
        driver,
        approval_gate,
        cancel_flag,
        event_sink,
        lease.lease(),
    )
}

/// Execute after acquiring the session lease at admission, before the session was loaded.
#[allow(clippy::too_many_arguments)]
pub fn run_leased_turn(
    config: &TurnConfig,
    store: &FileSessionStore,
    session: &mut Session,
    permissions: PermissionManager,
    toolkit: &Toolkit,
    driver: &mut dyn ModelDriver,
    approval_gate: &mut dyn ApprovalGate,
    cancel_flag: &Arc<AtomicBool>,
    event_sink: &mut dyn FnMut(SidecarEvent),
    lease: &SessionLease,
) -> Result<TurnOutcome, String> {
    run_leased_turn_with_exporter(
        config,
        store,
        session,
        permissions,
        toolkit,
        driver,
        approval_gate,
        cancel_flag,
        event_sink,
        lease,
        &crate::LangfuseExporter::default(),
    )
}

/// Use a host-owned exporter shared across all turns in this process.
#[allow(clippy::too_many_arguments)]
pub fn run_leased_turn_with_exporter(
    config: &TurnConfig,
    store: &FileSessionStore,
    session: &mut Session,
    permissions: PermissionManager,
    toolkit: &Toolkit,
    driver: &mut dyn ModelDriver,
    approval_gate: &mut dyn ApprovalGate,
    cancel_flag: &Arc<AtomicBool>,
    event_sink: &mut dyn FnMut(SidecarEvent),
    lease: &SessionLease,
    exporter: &crate::LangfuseExporter,
) -> Result<TurnOutcome, String> {
    if session.id != config.session_id || lease.session_id != config.session_id {
        return Err("turn/session lease mismatch".into());
    }
    let redactor = SecretRedactor::new();
    if let Some(policy) = &config.command_policy {
        policy.validate()?;
    }
    openharness_tools::validate_timeouts(config.default_bash_timeout_ms, config.turn_timeout_ms)?;
    let started = Instant::now();
    let turn_deadline = config
        .turn_timeout_ms
        .map(|ms| {
            started
                .checked_add(Duration::from_millis(ms))
                .ok_or("turn_timeout_ms exceeds clock range")
        })
        .transpose()?;
    let PreparedTurnInputs {
        prompt,
        system,
        mut protection,
    } = config.prepare_inputs(&permissions, lease.fencing_token_value());
    let mut trace = exporter.start(config, protection.clone());
    let mut seq = 0_u64;
    let mut emit = |method: &str, params: Value| {
        if let Some(trace) = &trace {
            trace.observe(method, &params);
        }
        seq += 1;
        let event = SidecarEvent::new(
            &config.session_id,
            &config.turn_id,
            seq,
            method,
            params,
            now_ms(),
        );
        event_sink(event);
    };

    let mut guard = ExecutionGuard::new(config.guard.clone(), permissions);
    guard.strict = config.strict;
    guard.command_policy.clone_from(&config.command_policy);
    let max_steps = guard.max_steps();

    session.status = SessionStatus::Running;
    store
        .lease_manager()
        .fenced_write(lease, |_| {
            store.start_run(
                session,
                StartRunOptions {
                    run_id: config.turn_id.clone(),
                    trace_id: format!("trace_{}", config.turn_id),
                    agent_name: "openharness".to_string(),
                    model_id: Some(config.model_id.clone()),
                    provider_id: Some(config.provider_name.clone()),
                    permission: config.permission_ruleset.as_str().to_string(),
                    max_steps,
                    started_at_ms: None,
                },
            )
        })
        .map_err(|err| format!("failed to start durable run: {err}"))?;

    // Append user prompt to durable session ledger.
    let user_msg = ChatMessage::new(Role::User, prompt);
    let user_index = session.messages.len() as u64;
    session.add(user_msg.clone());
    store
        .append_message_fenced(session, &user_msg, &config.turn_id, user_index, lease)
        .map_err(|err| format!("failed to persist user message: {err}"))?;

    let mut tools =
        TurnTools::new(config, store, lease, toolkit, turn_deadline).inspect_err(|_| {
            session.status = SessionStatus::Stop;
            let _ = store.save_state_fenced(session, Some(&config.turn_id), lease);
        })?;
    let all_tools = tools.schemas();
    protection.tools_sha256 = Some(openharness_protocol::canonical_json_fingerprint(&json!(
        all_tools
    )));
    emit(
        "turn/started",
        json!({
            "session_id": config.session_id,
            "turn_id": config.turn_id,
            "preset": config.preset,
            "kernel_protection": protection,
            "context_token_budget": config.context_token_budget,
            "complexity": guard.budget().complexity.as_str(),
            "max_steps": max_steps,
            "explicit_max_steps": guard.budget().explicit_override,
        }),
    );

    if let Some(route) = &config.bundle_routing {
        emit("bundle/routed", json!(route));
    }
    let mut telemetry = crate::WatchdogTurnTelemetry {
        turn_id: config.turn_id.clone(),
        active_bundle_sha256: protection.active_bundle_sha256.clone(),
        parent_sha256: protection.parent_sha256.clone(),
        domain_scope: protection.domain_scope.clone(),
        max_steps,
        ..Default::default()
    };
    let mut consecutive_failures = 0;
    let mut consecutive_pre_tool_hook_blocks = 0;
    let max_vetoes = config.effective_max_vetoes();
    let mut total_usage = NormalizedUsage::default();
    let mut total_tool_calls = 0_u64;
    let mut tool_results = Vec::new();
    let mut failure = None;
    let save_status = |session: &mut Session, status| -> Result<(), String> {
        session.status = status;
        store
            .save_state_fenced(session, Some(&config.turn_id), lease)
            .map_err(|e| e.to_string())
    };
    let mut folded_artifacts: Vec<SessionArtifactRecord> = Vec::new();
    let mut steering_messages: Vec<String> = Vec::new();
    let mut turn_steering = Vec::new();
    let mut terminal_stop_reason = None;
    let mut consecutive_truncations = 0;
    let mut hygiene_nudge_sent = false;
    let mut compaction_state = CompactionHysteresisState::default();
    driver.configure_generation(&config.generation);
    let mut final_answer = String::new();
    let mut steps_completed = 0_u64;

    let compactor = MicroCompactor::new(config.effective_compaction_budget());
    let mut recall = crate::experience::TurnRecall::new(config);
    let status = 'turn: loop {
        if steps_completed >= max_steps {
            // A tool step is never a final answer, even if it includes commentary.
            break TurnStatus::Incomplete;
        }
        let step = steps_completed + 1;
        if cancel_flag.load(Ordering::SeqCst) {
            break 'turn TurnStatus::Cancelled;
        }

        steps_completed = step;
        let final_text_only = guard.is_final_text_only_step(step);
        // Keep the provider's tool template stable. Closeout is enforced locally.
        let step_tool_policy = ToolCallPolicy::default();

        // Build deterministic ContextPack projection decoupled from durable session ledger.
        let mut build_messages = session.messages.clone();
        let mut system_prompt = system.clone();
        if recall.project(
            step,
            &mut build_messages[user_index as usize].content,
            &mut system_prompt,
            &mut protection,
        ) {
            emit(
                "experience/recalled",
                json!({
                    "step": step,
                    "recalled_experiences": protection.recalled_experiences,
                    "experience_recall_latency_us": protection.experience_recall_latency_us,
                    "kernel_protection": protection,
                }),
            );
        }
        if !steering_messages.is_empty() {
            let mut msg = ChatMessage::new(Role::User, steering_messages.join("\n"));
            msg.metadata
                .insert("synthetic_steering".into(), json!(true));
            turn_steering.push((build_messages.len(), msg));
            steering_messages.clear();
        }
        // Preserve prior steering positions within this turn only. Removing one
        // between steps would shift the compaction cursor and invalidate the prefix.
        for (index, message) in turn_steering.iter().rev() {
            build_messages.insert(*index, message.clone());
        }
        let pack_options = ContextPackBuildOptions {
            token_budget: None,
            trace_only: false,
            tool_context_preview_bytes: config.fold.max_bytes as u64,
            tool_context_preview_lines: config.fold.max_lines as u64,
            tool_context_line_max_chars: config.fold.max_line_chars as u64,
            model_id: Some(config.model_id.clone()),
            ..ContextPackBuildOptions::default()
        };
        let pack = ContextPackBuilder::new(Some(pack_options)).build(ContextPackInput {
            messages: build_messages,
            tools: all_tools.clone(),
            ..ContextPackInput::default()
        });
        let projected_messages = {
            let closeout_spec =
                (!guard.closeout_spec().is_empty()).then(|| guard.closeout_spec().clone());
            let closeout_check = closeout_spec
                .as_ref()
                .map(|_| guard.inspect_closeout(&config.workspace));
            let compaction_ctx = CompactionContext {
                system_prompt: system_prompt.clone(),
                // Charge the same frozen tool schemas that the driver will receive.
                tools: all_tools.clone(),
                user_constraints: Vec::new(),
                closeout_spec,
                closeout_check,
                succeeded_commands: guard.succeeded_commands().clone(),
                folded_artifacts: folded_artifacts.clone(),
                guard_warnings: guard.warnings().to_vec(),
                workspace: Some(config.workspace.clone()),
            };
            let projection = compactor.compact_with_hysteresis(
                &pack.messages,
                &compaction_ctx,
                recall.user_reference(),
                &mut compaction_state,
            );
            if projection.compacted {
                protection.compaction_runs += 1;
                protection.compacted_tokens_saved =
                    protection.compacted_tokens_saved.saturating_add(
                        projection
                            .original_tokens
                            .saturating_sub(projection.projected_tokens),
                    );
                emit(
                    "context/compacted",
                    json!({
                        "step": step,
                        "kernel_protection": protection,
                        "original_tokens": projection.original_tokens,
                        "projected_tokens": projection.projected_tokens,
                        "effective_input_budget": projection.effective_input_budget,
                        "compacted_units": projection.compacted_unit_count,
                        "tail_units": projection.tail_unit_count,
                        "anchor_count": projection.anchors.len(),
                        "budget_exceeded": projection.budget_exceeded,
                    }),
                );
            }
            projection.messages
        };

        let provider_start = trace.as_ref().map(|_| now_ms());
        let response = driver.step_with_policy(
            system_prompt.as_deref(),
            &projected_messages,
            &all_tools,
            &step_tool_policy,
        );
        if let (Some(trace), Some(start)) = (&trace, provider_start) {
            trace.generation(
                step,
                start,
                &projected_messages,
                &response,
                driver.execution_metadata(),
            );
        }
        let mut step_response = match response {
            Ok(resp) => resp,
            Err(err) => {
                failure = Some(redactor.redact_str(&err));
                break 'turn TurnStatus::Failed;
            }
        };
        let reply = redactor.redact(&step_response.text);
        protection.redacted_secrets_count = protection
            .redacted_secrets_count
            .saturating_add(reply.count as u64);
        let reasoning = step_response
            .reasoning_content()
            .map(|raw| redactor.redact(&raw));
        if let Some(r) = &reasoning {
            protection.redacted_secrets_count = protection
                .redacted_secrets_count
                .saturating_add(r.count as u64);
        }
        // Discard the entire batch before ledger or execution, even if only
        // one parallel call was cut off. Partial changes are unsafe to retry.
        let errors = step_response.tool_call_errors();
        // Argument assembly can fail before a ToolCall exists. Do not persist
        // raw arguments or execute a partial batch to obtain its classification.
        for error in &errors {
            if matches!(
                error.code.as_ref(),
                "tool_call_invalid_json"
                    | "tool_call_arguments_not_object"
                    | "tool_call_invalid_shape"
                    | "tool_call_invalid_parameters"
                    | "tool_call_mixed_arguments"
            ) {
                record_tool_error(&mut protection, tool_error_class::INVALID_ARGS);
                tool_results.push(json!({
                    "step": step, "call_id": error.call_id, "name": error.name,
                    "error_class": tool_error_class::INVALID_ARGS,
                }));
            }
        }
        let truncated = step_response.finish_reason == "length"
            || errors.iter().any(|e| {
                matches!(
                    e.code.as_ref(),
                    "tool_call_truncated" | "tool_call_invalid_json"
                )
            });
        let error_count = errors.len();
        if final_text_only && !step_response.tool_calls.is_empty() {
            let warning = guard.record_ignored_tool_calls(step, step_response.tool_calls.len());
            emit("guard/warning", json!(warning));
        }
        if truncated || final_text_only {
            step_response.tool_calls.clear();
        } else {
            normalize_call_ids(step, &mut step_response.tool_calls);
        }
        let metadata = driver.execution_metadata();
        protection.failover_used |= metadata.is_some_and(|m| m.failover_occurred);
        accumulate_usage(&mut total_usage, metadata, &step_response.usage);
        emit(
            "provider/usage",
            json!({"step": step, "usage": total_usage, "kernel_protection": protection}),
        );
        let text = reply.redacted;
        final_answer.clone_from(&text);
        if !text.is_empty() {
            emit(
                "item/agentMessage/delta",
                json!({
                    "session_id": config.session_id,
                    "turn_id": config.turn_id,
                    "step": step,
                    "delta": text,
                }),
            );
        }

        // Persist assistant message (with tool_calls metadata when present).
        let mut assistant_msg = ChatMessage::new(Role::Assistant, text);
        if let Some(r) = reasoning.filter(|r| !r.redacted.is_empty()) {
            assistant_msg
                .metadata
                .insert("reasoning_content".into(), Value::String(r.redacted));
        }
        if !step_response.tool_calls.is_empty() {
            let calls_json: Vec<Value> = step_response
                .tool_calls
                .iter()
                .map(|c| {
                    json!({
                        "call_id": c.call_id,
                        "name": c.name,
                        "input": redactor.redact_value(&c.input).0,
                    })
                })
                .collect();
            assistant_msg
                .metadata
                .insert("tool_calls".to_string(), Value::Array(calls_json));
        }
        let assistant_index = session.messages.len() as u64;
        session.add(assistant_msg.clone());
        store
            .append_message_fenced(
                session,
                &assistant_msg,
                &config.turn_id,
                assistant_index,
                lease,
            )
            .map_err(|e| e.to_string())?;

        let can_retry = !final_text_only && guard.remaining_tool_steps(step) > 0;
        if truncated {
            consecutive_truncations += 1;
            let warning = guard.record_output_truncated_warning(
                step,
                &step_response.finish_reason,
                consecutive_truncations,
                error_count,
            );
            emit("guard/warning", json!(warning));
            if can_retry && consecutive_truncations <= MAX_CONSECUTIVE_TRUNCATIONS {
                if let Some(prompt) = warning.steering_prompt {
                    steering_messages.push(prompt);
                }
                continue 'turn;
            }
            terminal_stop_reason = Some(TurnStopReason::OutputTruncated);
            break 'turn TurnStatus::Incomplete;
        }
        consecutive_truncations = 0;

        // If the model emitted no tool calls, verify closeout deliverables before finishing (Issue #3).
        if step_response.tool_calls.is_empty() {
            let closeout = guard.check_closeout(&config.workspace);
            if !closeout.is_complete() {
                if can_retry {
                    if let Some(instruction) = closeout.follow_up_instruction() {
                        steering_messages.push(instruction);
                    }
                    continue;
                }
                break 'turn TurnStatus::Incomplete;
            }
            if config.handover_hygiene.check_git_hygiene
                && !hygiene_nudge_sent
                && !config
                    .command_policy
                    .as_ref()
                    .is_some_and(|policy| policy.enabled)
                && let Some((temp, tests)) = crate::hygiene::inspect(config, &redactor)
            {
                hygiene_nudge_sent = true;
                let warning = guard.record_handover_hygiene_warning(step, &temp, &tests);
                emit("guard/warning", json!(warning));
                if can_retry {
                    if let Some(prompt) = warning.steering_prompt {
                        steering_messages.push(prompt);
                    }
                    continue 'turn;
                }
            }
            if final_text_only {
                terminal_stop_reason = Some(TurnStopReason::StepBudgetExhausted);
                if final_answer.trim().is_empty() {
                    break 'turn TurnStatus::Incomplete;
                }
            } else if cancel_flag.load(Ordering::SeqCst) {
                break 'turn TurnStatus::Cancelled;
            } else if let Some(veto) =
                tools.eval_before_finish_hooks(&final_answer, step, &mut protection, &mut emit)
            {
                protection.hook_before_finish_vetoes += 1;
                let count = protection.hook_before_finish_vetoes;
                let params = json!({"step":step,"name":veto.name,"message":veto.message,"vetoes":count,"max_vetoes":max_vetoes,"error_class":veto.error_class});
                if count <= max_vetoes && can_retry {
                    emit("hook/before_finish_vetoed", params);
                    steering_messages.push(veto.message);
                    continue 'turn;
                }
                protection.hook_veto_exhausted = true;
                emit("hook/veto_budget_exhausted", params);
                terminal_stop_reason = Some(TurnStopReason::HookVetoExhausted);
                break 'turn TurnStatus::Incomplete;
            }
            break 'turn TurnStatus::Completed;
        }

        let mut step_executed = Vec::new();
        for call in &step_response.tool_calls {
            if cancel_flag.load(Ordering::SeqCst) {
                break 'turn TurnStatus::Cancelled;
            }

            let decision = guard.before_tool_call(&call.name, &call.input);
            // Converge direct and approved calls before opening an effect receipt.
            let denied = match decision {
                ToolCallGuardDecision::Allow => None,
                ToolCallGuardDecision::PolicyDenied {
                    tool,
                    code,
                    reason,
                    rule_id,
                } => {
                    protection.policy_blocked_commands += 1;
                    let reason = redactor.redact_str(&reason);
                    let class = policy_error_class(&code);
                    let params = json!({
                        "step": step, "call_id": call.call_id, "tool": tool, "name": tool,
                        "code": code, "reason": reason, "error": reason, "error_class": class,
                        "rule_id": rule_id.as_deref().map(|id| redactor.redact_str(id)),
                        "kernel_protection": protection,
                    });
                    emit("policy/command_blocked", params.clone());
                    emit("item/toolCall/failed", params);
                    Some(ToolResult {
                        call_id: call.call_id.clone(),
                        output: String::new(),
                        error: Some(reason),
                        error_class: Some(class.into()),
                        metadata: BTreeMap::from([("error_kind".into(), json!(code))]),
                    })
                }
                ToolCallGuardDecision::Deny { reason, .. } => {
                    let reason = redactor.redact_str(&reason);
                    emit(
                        "item/toolCall/failed",
                        json!({
                            "step": step,
                            "call_id": call.call_id,
                            "name": call.name,
                            "error": reason,
                            "error_class": tool_error_class::POLICY_BLOCK,
                        }),
                    );
                    Some(ToolResult {
                        call_id: call.call_id.clone(),
                        output: String::new(),
                        error: Some(reason),
                        error_class: Some(tool_error_class::POLICY_BLOCK.into()),
                        metadata: BTreeMap::from([("permission_denied".to_string(), json!(true))]),
                    })
                }
                ToolCallGuardDecision::BlockedRepeatLoop { message, .. } => {
                    emit(
                        "guard/warning",
                        json!({
                            "code": "repeat_tool_call_blocked",
                            "tool": call.name,
                            "message": message,
                            "step": step,
                        }),
                    );
                    steering_messages.push(format!("[EXECUTION GUARD] {message}"));
                    Some(ToolResult {
                        call_id: call.call_id.clone(),
                        output: String::new(),
                        error: Some(message),
                        error_class: Some(tool_error_class::POLICY_BLOCK.into()),
                        metadata: BTreeMap::from([(
                            "repeat_loop_blocked".to_string(),
                            json!(true),
                        )]),
                    })
                }
                ToolCallGuardDecision::Ask {
                    tool,
                    pattern,
                    risk,
                } => {
                    let request_id = format!("apr_{}_{}", config.turn_id, call.call_id);
                    let approval_req = ApprovalRequestRecord {
                        request_id: request_id.clone(),
                        session_id: config.session_id.clone(),
                        turn_id: config.turn_id.clone(),
                        tool_call_id: call.call_id.clone(),
                        tool_name: tool.clone(),
                        pattern: redactor.redact_str(&pattern),
                        input: redactor.redact_value(&call.input).0,
                        created_at_ms: now_ms(),
                        decision: None,
                        reason: None,
                        resolved_at_ms: None,
                        risk_tier: risk.as_ref().map(|r| r.risk_tier.clone()),
                        policy_rule_id: risk
                            .as_ref()
                            .map(|r| redactor.redact_str(&r.policy_rule_id)),
                        command_preview: risk
                            .as_ref()
                            .map(|r| redactor.redact_str(&r.command_preview)),
                        risk_summary: risk.as_ref().map(|r| redactor.redact_str(&r.risk_summary)),
                    };
                    save_status(session, SessionStatus::Paused)?;
                    emit("turn/approval_requested", json!(approval_req));

                    let outcome = approval_gate.request_approval(approval_req);
                    match outcome {
                        ApprovalOutcome::Approved => {
                            save_status(session, SessionStatus::Running)?;
                            emit(
                                "turn/approval_resolved",
                                json!({
                                    "request_id": request_id,
                                    "decision": ApprovalDecision::Approve.as_str(),
                                    "tool": tool,
                                }),
                            );
                            match guard.check_repeat_loop(&call.name, &call.input) {
                                ToolCallGuardDecision::Allow => {
                                    if risk.is_some() {
                                        tools.approve_cluster_call(&call.call_id);
                                    }
                                    None
                                }
                                ToolCallGuardDecision::BlockedRepeatLoop { message, .. } => {
                                    emit(
                                        "guard/warning",
                                        json!({"code":"repeat_tool_call_blocked","tool":call.name,"message":message,"step":step}),
                                    );
                                    steering_messages.push(format!("[EXECUTION GUARD] {message}"));
                                    Some(ToolResult {
                                        call_id: call.call_id.clone(),
                                        output: String::new(),
                                        error: Some(message),
                                        error_class: Some(tool_error_class::POLICY_BLOCK.into()),
                                        metadata: BTreeMap::from([(
                                            "repeat_loop_blocked".to_string(),
                                            json!(true),
                                        )]),
                                    })
                                }
                                _ => Some(ToolResult {
                                    call_id: call.call_id.clone(),
                                    output: String::new(),
                                    error: Some("unexpected guard state".to_string()),
                                    error_class: Some(tool_error_class::UNKNOWN.into()),
                                    metadata: BTreeMap::new(),
                                }),
                            }
                        }
                        ApprovalOutcome::Denied(reason) => {
                            let reason = redactor.redact_str(&reason);
                            save_status(session, SessionStatus::Running)?;
                            emit(
                                "turn/approval_resolved",
                                json!({
                                    "request_id": request_id,
                                    "decision": ApprovalDecision::Deny.as_str(),
                                    "tool": tool,
                                    "reason": reason,
                                }),
                            );
                            Some(ToolResult {
                                call_id: call.call_id.clone(),
                                output: String::new(),
                                error: Some(format!("Approval denied: {reason}")),
                                error_class: Some(tool_error_class::POLICY_BLOCK.into()),
                                metadata: BTreeMap::from([(
                                    "approval_denied".to_string(),
                                    json!(true),
                                )]),
                            })
                        }
                        ApprovalOutcome::Cancelled => break 'turn TurnStatus::Cancelled,
                    }
                }
            };

            let mut tool_start = None;
            let prior_receipt_hits = protection.effect_receipt_hits;
            let tool_result = if let Some(denied) = denied {
                denied
            } else if let Some(blocked) =
                tools.eval_pre_tool_hooks(call, step, &mut protection, &mut emit)
            {
                consecutive_pre_tool_hook_blocks += 1;
                telemetry.max_consecutive_hook_pre_tool_blocks = telemetry
                    .max_consecutive_hook_pre_tool_blocks
                    .max(consecutive_pre_tool_hook_blocks);
                blocked
            } else {
                consecutive_pre_tool_hook_blocks = 0;
                tool_start = Some(now_ms());
                tools.execute(call, step, &mut protection, &mut emit)?
            };

            if tool_start.is_some()
                && let Some(error) = &tool_result.error
            {
                recall.tool_error(&call.name, error);
            }
            let timing = tool_start.map(|start| (start, now_ms()));
            total_tool_calls += 1;
            // Keep only the call identity and classification in the trajectory.
            // Outputs, inputs and diagnostic text belong in the redacted ledger.
            let mut summary =
                json!({"step": step, "call_id": tool_result.call_id, "name": call.name});
            if let Some(class) = &tool_result.error_class {
                record_tool_error(&mut protection, class);
                summary["error_class"] = json!(class);
            }
            tool_results.push(summary);
            let succeeded = tool_result.error.is_none();
            if tool_start.is_some() {
                if protection.effect_receipt_hits == prior_receipt_hits {
                    tools.eval_post_tool_hooks(
                        call,
                        &tool_result,
                        step,
                        &mut protection,
                        &mut emit,
                        &mut steering_messages,
                    );
                }
                if call.name == "bash" {
                    telemetry.bash_calls += 1;
                    telemetry.bash_failures += u64::from(!succeeded);
                }
                if call.name == openharness_tools::CUSTOM_TOOL_ID
                    && call.input["action"] == "invoke"
                {
                    telemetry.custom_tool_invoke_calls += 1;
                    telemetry.custom_tool_invoke_failures += u64::from(!succeeded);
                    consecutive_failures = if succeeded {
                        0
                    } else {
                        consecutive_failures + 1
                    };
                    telemetry.max_custom_tool_consecutive_failures = telemetry
                        .max_custom_tool_consecutive_failures
                        .max(consecutive_failures);
                }
            }
            step_executed.push((call.name.clone(), call.input.clone(), succeeded));

            // Fold oversized tool outputs into durable session artifacts before adding to context.
            let raw_content = tool_result
                .error
                .as_ref()
                .map(|err| format!("ERROR: {err}"))
                .unwrap_or_else(|| tool_result.output.clone());
            let fence = store
                .lease_manager()
                .guard_write(lease)
                .map_err(|e| e.to_string())?;
            let folded = fold_tool_output(
                store,
                &config.session_id,
                &config.turn_id,
                &call.call_id,
                &call.name,
                &raw_content,
                &config.fold,
            )?;

            drop(fence);
            if let (Some(trace), Some((start, end))) = (&trace, timing) {
                trace.tool(step, call, &tool_result, &folded, start, end);
            }
            let mut tool_msg = ChatMessage::new(Role::Tool, folded.projected_content.clone());
            if let Some(class) = &tool_result.error_class {
                tool_msg.metadata.insert("error_class".into(), json!(class));
            }
            if tool_result.metadata.contains_key("hook_blocked") {
                tool_msg.metadata.extend(tool_result.metadata.clone());
            }
            tool_msg.name = Some(call.name.clone());
            tool_msg.tool_call_id = Some(call.call_id.clone());
            tool_msg
                .metadata
                .insert("original_bytes".to_string(), json!(folded.original_bytes));
            tool_msg
                .metadata
                .insert("original_lines".to_string(), json!(folded.original_lines));
            tool_msg
                .metadata
                .insert("folded".to_string(), json!(folded.folded));
            if let Some(artifact) = folded.artifact.clone() {
                tool_msg
                    .metadata
                    .insert("artifact_id".to_string(), json!(artifact.artifact_id));
                tool_msg
                    .metadata
                    .insert("artifact_path".to_string(), json!(artifact.path));
                emit(
                    "tool/output_folded",
                    json!({
                        "step": step,
                        "call_id": call.call_id,
                        "tool": call.name,
                        "artifact_id": artifact.artifact_id,
                        "original_bytes": folded.original_bytes,
                        "original_lines": folded.original_lines,
                        "projected_bytes": folded.projected_content.len(),
                    }),
                );
                folded_artifacts.push(artifact);
            }

            let tool_msg_index = session.messages.len() as u64;
            session.add(tool_msg.clone());
            store
                .append_message_fenced(session, &tool_msg, &config.turn_id, tool_msg_index, lease)
                .map_err(|e| e.to_string())?;
            store
                .record_event_fenced(
                    &config.session_id,
                    &config.turn_id,
                    if succeeded {
                        "tool.call.finished"
                    } else {
                        "tool.call.failed"
                    },
                    SessionEventOptions {
                        kind: "tool".to_string(),
                        status: if succeeded { "ok" } else { "error" }.to_string(),
                        attributes: BTreeMap::from([
                            ("call_id".to_string(), json!(call.call_id)),
                            ("tool".to_string(), json!(call.name)),
                            (
                                "pattern".to_string(),
                                json!(redactor.redact_str(&pattern_for(&call.input))),
                            ),
                            ("folded".to_string(), json!(folded.folded)),
                            ("original_bytes".to_string(), json!(folded.original_bytes)),
                        ]),
                        ..SessionEventOptions::default()
                    },
                    lease,
                )
                .map_err(|e| e.to_string())?;
        }

        // Issue #4: Check read-heavy inspection loop streak after step tools finish.
        if let Some(warning) = guard.after_step_tools(step, &step_executed) {
            emit("guard/warning", json!(warning));
            if let Some(prompt) = warning.steering_prompt {
                steering_messages.push(prompt);
            }
        }

        // Issue #2: Emit remaining-step runtime warning before tool budget exhaustion.
        if let Some(warning) = guard.check_remaining_steps(step) {
            emit("guard/warning", json!(warning));
            if let Some(prompt) = warning.steering_prompt {
                steering_messages.push(prompt);
            }
        }
    };

    let closeout = guard.check_closeout(&config.workspace);
    let mut missing = closeout.missing_files.clone();
    missing.extend(closeout.missing_commands.clone());
    if status == TurnStatus::Incomplete && !closeout.is_complete() {
        let warn = guard.record_closeout_incomplete_warning(steps_completed, &closeout);
        emit("guard/warning", json!(warn));
    }
    save_status(session, SessionStatus::Stop)?;
    if steps_completed >= max_steps
        && matches!(status, TurnStatus::Completed | TurnStatus::Incomplete)
        && (guard.is_final_text_only_step(steps_completed) || status == TurnStatus::Incomplete)
    {
        guard.mark_budget_exhausted();
    }
    let stop_reason = terminal_stop_reason.unwrap_or(match status {
        TurnStatus::Completed => TurnStopReason::Completed,
        TurnStatus::Incomplete if !missing.is_empty() => TurnStopReason::CloseoutArtifactsMissing,
        TurnStatus::Incomplete => TurnStopReason::StepBudgetExhausted,
        TurnStatus::Failed => TurnStopReason::Failed,
        TurnStatus::Cancelled => TurnStopReason::Cancelled,
    });
    let mut usage = json!(total_usage);
    usage["duration_s"] = json!(started.elapsed().as_secs_f64());
    usage["turns"] = json!(steps_completed);
    usage["tool_calls"] = json!(total_tool_calls);
    telemetry.hook_pre_tool_blocks = protection.hook_pre_tool_blocks;
    telemetry.hook_runtime_errors = protection.hook_runtime_errors;
    telemetry.hook_before_finish_vetoes = protection.hook_before_finish_vetoes;
    telemetry.before_finish_veto_exhausted = protection.hook_veto_exhausted;
    telemetry.status = status;
    telemetry.stop_reason = stop_reason;
    telemetry.steps = steps_completed;
    telemetry.budget_exhausted =
        guard.metrics().budget_exhausted || stop_reason == TurnStopReason::StepBudgetExhausted;
    telemetry.closeout_missing =
        !missing.is_empty() || stop_reason == TurnStopReason::CloseoutArtifactsMissing;
    telemetry.repeat_blocks = guard.metrics().repeat_blocks;
    telemetry.inspection_loop_warnings = guard
        .warnings()
        .iter()
        .filter(|w| w.code == "inspection_loop_detected")
        .count() as u64;
    let watchdog = if config.watchdog.enabled {
        let mut window = store
            .load_watchdog_state(lease)
            .map_err(|e| format!("cannot load watchdog state: {e}"))?;
        let assessment =
            crate::RollbackWatchdog::new(config.watchdog.clone()).assess(&telemetry, &mut window);
        store
            .save_watchdog_state(lease, &window)
            .map_err(|e| format!("cannot persist watchdog state: {e}"))?;
        assessment
    } else {
        openharness_protocol::WatchdogAssessment {
            health_score: 1.0,
            evaluated_at_step: steps_completed,
            ..Default::default()
        }
    };
    let lineage = protection.lineage();
    let mut trajectory = json!({
        "lineage":lineage, "watchdog":watchdog,
        "schema_version": "2.1", "engine_type": "openharness",
        "session_id": config.session_id, "turn_id": config.turn_id,
        "tool_results": tool_results,
        "usage": usage, "stop_reason": stop_reason, "kernel_protection": protection,
    });
    if let Some(route) = &config.bundle_routing {
        trajectory["routing"] = json!(route);
        if watchdog.degradation_detected
            && let (Some(sha), Some(parent)) =
                (&protection.active_bundle_sha256, &protection.parent_sha256)
        {
            let entry = QuarantineEntry {
                bundle_sha256: sha.clone(),
                parent_sha256: parent.clone(),
                reasons: watchdog.reasons.clone(),
                session_id: config.session_id.clone(),
                turn_id: config.turn_id.clone(),
                quarantined_at_ms: now_ms(),
            };
            store.record_quarantined_bundle(lease, entry)?;
            emit(
                "bundle/quarantined",
                json!({"bundle_sha256":sha,"parent_sha256":parent,"reasons": watchdog.reasons}),
            );
        }
    }
    store
        .append_trajectory_fenced(lease, &redactor.redact_value(&trajectory).0)
        .map_err(|err| format!("cannot persist trajectory: {err}"))?;
    if watchdog.degradation_detected {
        emit("watchdog/degradation_detected", json!(watchdog));
    }
    let method = match status {
        TurnStatus::Completed | TurnStatus::Incomplete => "turn/completed",
        TurnStatus::Cancelled => "turn/cancelled",
        TurnStatus::Failed => "turn/failed",
    };
    emit(
        method,
        json!({
            "session_id": config.session_id,
            "turn_id": config.turn_id,
            "status": status.as_str(),
            "stop_reason": stop_reason,
            "watchdog":watchdog, "lineage":lineage,
            "guard_metrics": guard.metrics(),
            "closeout_status": closeout.status.as_str(),
            "missing_artifacts": missing,
            "answer": final_answer,
            "step": steps_completed,
            "steps": steps_completed,
            "tool_calls": total_tool_calls,
            "usage": total_usage,
            "kernel_protection": protection,
            "error": failure,
        }),
    );

    if let Some(trace) = &mut trace {
        trace.finish(stop_reason, &final_answer, &protection);
    }
    Ok(TurnOutcome {
        bundle_routing: config.bundle_routing.clone(),
        session_id: config.session_id.clone(),
        turn_id: config.turn_id.clone(),
        status,
        stop_reason,
        answer: final_answer,
        steps: steps_completed,
        tool_calls: total_tool_calls,
        usage: total_usage,
        compactions: protection.compaction_runs,
        kernel_protection: protection,
        watchdog,
        preset: config.preset.clone(),
        context_token_budget: config.context_token_budget,
        closeout_status: closeout.status,
        missing_artifacts: missing,
        warnings: guard.warnings().to_vec(),
        folded_artifacts,
        guard_metrics: guard.metrics(),
        error: failure,
    })
}

fn normalize_call_ids(step: u64, calls: &mut [ToolCall]) {
    let mut used = BTreeSet::new();
    for (idx, call) in calls.iter_mut().enumerate() {
        if !call.call_id.trim().is_empty() && used.insert(call.call_id.clone()) {
            continue;
        }
        let mut id = if call.call_id.trim().is_empty() {
            format!("call_s{step}_{idx}")
        } else {
            format!("{}__dup_{idx}", call.call_id)
        };
        while !used.insert(id.clone()) {
            id.push('_');
        }
        call.call_id = id;
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
