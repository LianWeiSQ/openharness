//! Sidecar HTTP/SSE event contracts, canonical fingerprinting, and task contracts.

use std::{collections::BTreeMap, error::Error, fmt};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const SIDECAR_EVENT_SCHEMA_VERSION: &str = "openharness.sidecar_event.v1";
pub const SIDECAR_PROTOCOL_VERSION: u64 = 2;
pub const TASK_CONTRACT_SCHEMA_VERSION: &str = "openharness.task.v1";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Deny,
}

impl ApprovalDecision {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Deny => "deny",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ApprovalRequestRecord {
    pub request_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub pattern: String,
    pub input: Value,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<ApprovalDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_rule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_summary: Option<String>,
}

/// Stable machine-readable reason a turn stopped or yielded for approval.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStopReason {
    #[default]
    Completed,
    StepBudgetExhausted,
    OutputTruncated,
    HookVetoExhausted,
    CloseoutArtifactsMissing,
    AwaitingApproval,
    Cancelled,
    Failed,
    Interrupted,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RecalledExperience {
    #[serde(default)]
    pub domain_scope: String,
    pub exp_id: String,
    pub similarity: f64,
    pub source_trace_ids: Vec<String>,
    pub recalled_at_step: u64,
}

/// Cumulative counters for one turn, also published on the terminal SSE event.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct KernelProtection {
    /// Canonical JSON SHA-256 of the effective, publishable configuration below.
    #[serde(default)]
    pub harness_config_sha256: String,
    /// Absent in StandardTrajectory 2.0. Never contains raw prompts or host settings.
    #[serde(default)]
    pub harness_config_summary: Value,
    pub active_bundle_sha256: Option<String>,
    pub parent_sha256: Option<String>,
    pub domain_scope: Option<String>,
    pub lease_fencing_token: u64,
    pub policy_blocked_commands: u64,
    #[serde(default)]
    pub tool_error_classes: BTreeMap<String, u64>,
    pub effect_receipt_hits: u64,
    pub redacted_secrets_count: u64,
    pub compaction_runs: u64,
    pub compacted_tokens_saved: u64,
    pub failover_used: bool,
    pub recalled_experiences: Vec<RecalledExperience>,
    pub experience_recall_latency_us: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_sha256: Option<String>,
    #[serde(default)]
    pub synthesized_tools_registered: Vec<String>,
    #[serde(default)]
    pub synthesized_tools_invoked: Vec<String>,
    #[serde(default)]
    pub synthesized_tool_scopes_invoked: Vec<String>,
    #[serde(default)]
    pub custom_tool_failures: u64,
    #[serde(default)]
    pub lifecycle_hooks_registered: Vec<String>,
    #[serde(default)]
    pub hooks_triggered: Vec<String>,
    #[serde(default)]
    pub hook_scopes_triggered: Vec<String>,
    #[serde(default)]
    pub hook_pre_tool_blocks: u64,
    #[serde(default)]
    pub hook_post_tool_warnings: u64,
    #[serde(default)]
    pub hook_before_finish_vetoes: u64,
    #[serde(default)]
    pub hook_runtime_errors: u64,
    #[serde(default)]
    pub hook_veto_exhausted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routed_bundle_sha256: Option<String>,
    #[serde(default)]
    pub inheritance_chain_sha256s: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_reason: Option<BundleRouteReason>,
    #[serde(default)]
    pub ood_fallback_to_base: bool,
    #[serde(default)]
    pub quarantined_skipped_sha256s: Vec<String>,
}

impl KernelProtection {
    pub fn with_routing(mut self, route: Option<&BundleRouteTrace>) -> Self {
        if let Some(route) = route {
            self.routed_bundle_sha256 = Some(route.routed_bundle_sha256.clone());
            self.inheritance_chain_sha256s
                .clone_from(&route.inheritance_chain_sha256s);
            self.route_reason = Some(route.route_reason);
            self.ood_fallback_to_base = route.ood_fallback_to_base;
            self.quarantined_skipped_sha256s
                .clone_from(&route.quarantined_skipped_sha256s);
        }
        self
    }

    pub fn lineage(&self) -> Value {
        serde_json::json!({
            "active_bundle_sha256": self.active_bundle_sha256,
            "parent_sha256": self.parent_sha256,
            "domain_scope": self.domain_scope,
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct WatchdogAssessment {
    pub health_score: f64,
    pub degradation_detected: bool,
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_rollback_sha256: Option<String>,
    pub window_turns_evaluated: usize,
    pub evaluated_at_step: u64,
}

pub fn valid_domain_scope(scope: &str) -> bool {
    (1..=64).contains(&scope.len())
        && scope.as_bytes()[0].is_ascii_alphanumeric()
        && scope
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"/_-".contains(&b))
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleRouteReason {
    MatchedSubclass,
    OodFallbackToBase,
    QuarantineFallbackToAncestor,
    QuarantineFallbackToBase,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct BundleRouteTrace {
    pub routed_bundle_sha256: String,
    pub routed_bundle_id: String,
    pub effective_domain_scope: String,
    pub inheritance_chain_sha256s: Vec<String>,
    pub route_reason: BundleRouteReason,
    pub ood_fallback_to_base: bool,
    pub score: f64,
    #[serde(default)]
    pub quarantined_skipped_sha256s: Vec<String>,
}

/// Equality or descent by a complete scope segment. A scoped child cannot widen to global.
pub fn is_scope_refinement(parent_scope: &str, child_scope: &str) -> bool {
    valid_domain_scope(parent_scope)
        && valid_domain_scope(child_scope)
        && (parent_scope == "global"
            || child_scope != "global"
                && (child_scope == parent_scope
                    || child_scope
                        .strip_prefix(parent_scope)
                        .is_some_and(|s| s.starts_with('/'))))
}

/// A scoped session inherits records from complete ancestor segments only.
pub fn domain_scope_allows(record_scope: &str, active_scope: Option<&str>) -> bool {
    let Some(active) = active_scope.filter(|s| *s != "global") else {
        return true;
    };
    record_scope == "global"
        || record_scope == active
        || (!record_scope.is_empty()
            && active
                .strip_prefix(record_scope)
                .is_some_and(|s| s.starts_with('/')))
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SidecarEvent {
    pub event_id: String,
    pub schema_version: String,
    pub protocol_version: u64,
    pub session_id: String,
    pub turn_id: String,
    pub sequence: u64,
    pub method: String,
    pub params: Value,
    pub created_at_ms: u64,
}

impl SidecarEvent {
    #[must_use]
    pub fn new(
        session_id: impl Into<String>,
        turn_id: impl Into<String>,
        sequence: u64,
        method: impl Into<String>,
        params: Value,
        created_at_ms: u64,
    ) -> Self {
        let session_id = session_id.into();
        let turn_id = turn_id.into();
        Self {
            event_id: format!("evt:{session_id}:{turn_id}:{sequence}"),
            schema_version: SIDECAR_EVENT_SCHEMA_VERSION.to_string(),
            protocol_version: SIDECAR_PROTOCOL_VERSION,
            session_id,
            turn_id,
            sequence,
            method: method.into(),
            params,
            created_at_ms,
        }
    }

    #[must_use]
    pub fn to_sse_frame(&self) -> String {
        format_sse_frame(
            self.sequence,
            &self.method,
            &serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string()),
        )
    }

    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.method.as_str(),
            "turn/completed" | "turn/failed" | "turn/cancelled" | "turn/interrupted"
        )
    }
}

#[must_use]
pub fn format_sse_frame(id: u64, event: &str, data_json: &str) -> String {
    format!("id: {id}\nevent: {event}\ndata: {data_json}\n\n")
}

#[must_use]
pub fn sse_ping_frame() -> &'static str {
    ": ping\n\n"
}

#[must_use]
pub fn replay_events_after(events: &[SidecarEvent], last_sequence: u64) -> Vec<SidecarEvent> {
    events
        .iter()
        .filter(|event| event.sequence > last_sequence)
        .cloned()
        .collect()
}

#[must_use]
pub fn canonical_json_fingerprint(value: &Value) -> String {
    let canonical = canonicalize(value);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    format!("{:x}", Sha256::digest(bytes))
}

fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        Value::Object(items) => {
            let mut keys = items.keys().collect::<Vec<_>>();
            keys.sort_unstable();
            let mut result = Map::new();
            for key in keys {
                if let Some(value) = items.get(key) {
                    result.insert(key.clone(), canonicalize(value));
                }
            }
            Value::Object(result)
        }
        _ => value.clone(),
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct TraceContext {
    pub trace_id: String,
    #[serde(default)]
    pub span_id: String,
}

impl TraceContext {
    #[must_use]
    pub fn new_root(_sampled: bool) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        Self {
            trace_id: format!("{id:032x}"),
            span_id: format!("{id:016x}"),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.trace_id.trim().is_empty() {
            return Err("trace_id must not be empty".to_string());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunSurface {
    Cli,
    Http,
    Embedded,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RuntimeBudgets {
    pub profile: Option<String>,
    pub source: Option<String>,
    pub max_steps: Option<u64>,
    pub max_total_tokens: Option<u64>,
    pub max_tool_calls: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentIdentity {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelIdentity {
    pub provider: String,
    pub model: String,
    pub family: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VersionIdentity {
    pub harness_version: String,
    pub agent_version: String,
    pub prompt_version: String,
    pub skill_set_version: String,
    pub tool_set_version: String,
    pub config_fingerprint: String,
}

impl VersionIdentity {
    #[must_use]
    pub fn current_harness(
        agent_version: impl Into<String>,
        prompt_version: impl Into<String>,
        skill_set_version: impl Into<String>,
        tool_set_version: impl Into<String>,
        config: &Value,
    ) -> Self {
        Self {
            harness_version: env!("CARGO_PKG_VERSION").to_string(),
            agent_version: agent_version.into(),
            prompt_version: prompt_version.into(),
            skill_set_version: skill_set_version.into(),
            tool_set_version: tool_set_version.into(),
            config_fingerprint: canonical_json_fingerprint(config),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskContractV1 {
    pub schema_version: String,
    pub task_id: String,
    pub session_id: String,
    pub run_id: String,
    pub parent_run_id: Option<String>,
    pub idempotency_key: Option<String>,
    pub surface: RunSurface,
    pub agent: AgentIdentity,
    pub model: ModelIdentity,
    pub versions: VersionIdentity,
    pub budgets: RuntimeBudgets,
    pub trace: TraceContext,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

impl TaskContractV1 {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        task_id: impl Into<String>,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        surface: RunSurface,
        agent: AgentIdentity,
        model: ModelIdentity,
        versions: VersionIdentity,
        budgets: RuntimeBudgets,
        trace: TraceContext,
        created_at_ms: u64,
    ) -> Self {
        Self {
            schema_version: TASK_CONTRACT_SCHEMA_VERSION.to_string(),
            task_id: task_id.into(),
            session_id: session_id.into(),
            run_id: run_id.into(),
            parent_run_id: None,
            idempotency_key: None,
            surface,
            agent,
            model,
            versions,
            budgets,
            trace,
            created_at_ms,
            metadata: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        if self.schema_version != TASK_CONTRACT_SCHEMA_VERSION {
            return Err(ContractError::UnsupportedSchema(
                self.schema_version.clone(),
            ));
        }
        for (field, value) in [
            ("task_id", self.task_id.as_str()),
            ("session_id", self.session_id.as_str()),
            ("run_id", self.run_id.as_str()),
            ("agent.name", self.agent.name.as_str()),
            ("model.provider", self.model.provider.as_str()),
            ("model.model", self.model.model.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(ContractError::MissingField(field));
            }
        }
        self.trace
            .validate()
            .map_err(ContractError::InvalidTraceContext)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContractError {
    UnsupportedSchema(String),
    MissingField(&'static str),
    InvalidTraceContext(String),
}

impl fmt::Display for ContractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchema(value) => write!(formatter, "unsupported task schema: {value}"),
            Self::MissingField(field) => write!(formatter, "task contract field is empty: {field}"),
            Self::InvalidTraceContext(error) => write!(formatter, "invalid trace context: {error}"),
        }
    }
}

impl Error for ContractError {}

#[test]
fn trajectory_2_0_protection_preserves_existing_fields_without_a_fingerprint() {
    let old = serde_json::json!({
        "policy_blocked_commands": 3,
        "compaction_runs": 2,
        "tools_sha256": "a".repeat(64),
        "tool_error_classes": {"env.timeout": 2},
        "synthesized_tools_invoked": ["example"]
    });
    let protection: KernelProtection = serde_json::from_value(old.clone()).expect("2.0 protection");
    assert!(protection.harness_config_sha256.is_empty());
    assert!(protection.harness_config_summary.is_null());
    let restored = serde_json::json!(protection);
    for (key, value) in old.as_object().expect("fields") {
        assert_eq!(&restored[key], value);
    }
}
