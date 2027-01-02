//! `ExecutionGuard`: runtime budgets, remaining-step warnings, loop detection, permissions,
//! and closeout artifact verification (closes Issues #1, #2, #3, #4).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use openharness_protocol::{
    PermissionAction, PermissionManager, PermissionRuleset, canonical_json_fingerprint, pattern_for,
};
use openharness_tools::{CLUSTER_EXEC_TOOL_ID, CommandPolicy, CommandPolicyDecision};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const DEFAULT_REMAINING_STEP_WARN_THRESHOLD: u64 = 2;
pub const DEFAULT_REPEAT_CALL_THRESHOLD: usize = 3;
pub const DEFAULT_INSPECTION_LOOP_THRESHOLD: usize = 5;

/// Task complexity tiers driving adaptive default step budgets (Issue #1).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskComplexity {
    /// Text-only or one quick command (3–4 steps).
    Quick,
    /// Small inspection or one bounded shell action (6–8 steps).
    Inspection,
    /// Ordinary engineering fix with tests and short report (20–24 steps).
    #[default]
    Engineering,
    /// Multi-file feature or cross-module debugging (30–40 steps).
    MultiFile,
    /// Long benchmark / Terminal-Bench tasks (80+ steps).
    Benchmark,
}

impl TaskComplexity {
    #[must_use]
    pub const fn default_max_steps(self) -> u64 {
        match self {
            Self::Quick => 4,
            Self::Inspection => 8,
            Self::Engineering => 24,
            Self::MultiFile => 36,
            Self::Benchmark => 80,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Inspection => "inspection",
            Self::Engineering => "engineering",
            Self::MultiFile => "multi_file",
            Self::Benchmark => "benchmark",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "quick" | "text" | "simple" => Some(Self::Quick),
            "inspection" | "explore" | "readonly" => Some(Self::Inspection),
            "engineering" | "default" | "fix" | "standard" => Some(Self::Engineering),
            "multi_file" | "multifile" | "feature" | "complex" => Some(Self::MultiFile),
            "benchmark" | "long" | "terminal_bench" => Some(Self::Benchmark),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StepBudget {
    pub complexity: TaskComplexity,
    pub max_steps: u64,
    pub explicit_override: bool,
}

/// Selects adaptive step budget defaults while strictly preserving explicit overrides (Issue #1).
#[must_use]
pub fn resolve_step_budget(
    complexity: TaskComplexity,
    explicit_max_steps: Option<u64>,
) -> StepBudget {
    match explicit_max_steps.filter(|steps| *steps > 0) {
        Some(steps) => StepBudget {
            complexity,
            max_steps: steps,
            explicit_override: true,
        },
        None => StepBudget {
            complexity,
            max_steps: complexity.default_max_steps(),
            explicit_override: false,
        },
    }
}

/// Required closeout deliverables checked before accepting a turn as complete (Issue #3).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CloseoutSpec {
    #[serde(default)]
    pub required_files: Vec<String>,
    #[serde(default)]
    pub required_commands: Vec<String>,
}

impl CloseoutSpec {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.required_files.is_empty() && self.required_commands.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseoutStatus {
    #[default]
    NotRequired,
    Complete,
    Incomplete,
}

impl CloseoutStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotRequired => "not_required",
            Self::Complete => "complete",
            Self::Incomplete => "incomplete",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CloseoutCheckResult {
    pub status: CloseoutStatus,
    pub missing_files: Vec<String>,
    pub missing_commands: Vec<String>,
}

impl CloseoutCheckResult {
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !matches!(self.status, CloseoutStatus::Incomplete)
    }

    #[must_use]
    pub fn follow_up_instruction(&self) -> Option<String> {
        if self.is_complete() {
            return None;
        }
        let mut parts = Vec::new();
        if !self.missing_files.is_empty() {
            parts.push(format!(
                "missing or empty required files: {}",
                self.missing_files.join(", ")
            ));
        }
        if !self.missing_commands.is_empty() {
            parts.push(format!(
                "required verification commands not yet passed: {}",
                self.missing_commands.join(", ")
            ));
        }
        Some(format!(
            "[CLOSEOUT CHECK] Before producing your final answer, finish the required deliverables: {}.",
            parts.join("; ")
        ))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolActionKind {
    Inspection,
    Mutation,
    Verification,
    Other,
}

/// Classifies a tool invocation into inspection, mutation, or verification for Issue #4 tracking.
#[must_use]
pub fn classify_tool_action(tool_name: &str, input: &Value) -> ToolActionKind {
    match tool_name {
        "read" | "read_artifact" | "grep" | "glob" | "ls" | "code_search" | "todoread"
        | "memory_read" | "web_fetch" | "log_window" => ToolActionKind::Inspection,
        CLUSTER_EXEC_TOOL_ID
            if matches!(
                input["args"].get(0).and_then(Value::as_str),
                Some("rollout" | "cordon")
            ) =>
        {
            ToolActionKind::Mutation
        }
        CLUSTER_EXEC_TOOL_ID => ToolActionKind::Inspection,
        "write" | "edit" | "memory_write" => ToolActionKind::Mutation,
        "bash" => classify_bash_command(
            input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        _ => ToolActionKind::Other,
    }
}

fn classify_bash_command(command: &str) -> ToolActionKind {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return ToolActionKind::Inspection;
    }
    let lowered = trimmed.to_ascii_lowercase();
    for verify_marker in [
        "cargo test",
        "cargo check",
        "cargo clippy",
        "pytest",
        "python -m unittest",
        "python3 -m unittest",
        "npm test",
        "pnpm test",
        "yarn test",
        "go test",
        "vitest",
        "jest",
        "make test",
    ] {
        if lowered.contains(verify_marker) {
            return ToolActionKind::Verification;
        }
    }

    // Shell redirection or mutation operators immediately indicate mutation.
    if lowered.contains('>')
        || lowered.contains("tee ")
        || lowered.contains("rm ")
        || lowered.contains("mv ")
        || lowered.contains("cp ")
        || lowered.contains("mkdir ")
        || lowered.contains("touch ")
        || lowered.contains("sed -i")
        || lowered.contains("git commit")
        || lowered.contains("git add")
        || lowered.contains("git checkout")
        || lowered.contains("git restore")
    {
        return ToolActionKind::Mutation;
    }

    let first_token = lowered.split_whitespace().next().unwrap_or_default();
    if matches!(
        first_token,
        "cat"
            | "head"
            | "tail"
            | "ls"
            | "find"
            | "rg"
            | "grep"
            | "wc"
            | "pwd"
            | "which"
            | "stat"
            | "file"
            | "tree"
            | "env"
            | "printenv"
            | "echo"
    ) {
        return ToolActionKind::Inspection;
    }
    if first_token == "git" {
        let sub = lowered.split_whitespace().nth(1).unwrap_or_default();
        if matches!(
            sub,
            "status" | "diff" | "log" | "show" | "branch" | "rev-parse"
        ) {
            return ToolActionKind::Inspection;
        }
    }
    ToolActionKind::Mutation
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct GuardWarning {
    pub code: String,
    pub severity: String,
    pub message: String,
    pub steering_prompt: Option<String>,
    pub metrics: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ApprovalRiskMetadata {
    pub risk_tier: String,
    pub policy_rule_id: String,
    pub command_preview: String,
    pub risk_summary: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallGuardDecision {
    Allow,
    Ask {
        tool: String,
        pattern: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        risk: Option<ApprovalRiskMetadata>,
    },
    PolicyDenied {
        tool: String,
        code: String,
        reason: String,
        rule_id: Option<String>,
    },
    Deny {
        tool: String,
        reason: String,
    },
    BlockedRepeatLoop {
        tool: String,
        streak: usize,
        threshold: usize,
        message: String,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutionGuardConfig {
    pub complexity: TaskComplexity,
    #[serde(default)]
    pub explicit_max_steps: Option<u64>,
    pub remaining_step_warn_threshold: u64,
    pub repeat_call_threshold: usize,
    pub inspection_loop_threshold: usize,
    #[serde(default)]
    pub closeout: CloseoutSpec,
}

impl ExecutionGuardConfig {
    pub(crate) fn effective_repeat_call_threshold(&self) -> usize {
        self.repeat_call_threshold.max(2)
    }

    pub(crate) fn effective_inspection_loop_threshold(&self) -> usize {
        self.inspection_loop_threshold.max(2)
    }
}

impl Default for ExecutionGuardConfig {
    fn default() -> Self {
        Self {
            complexity: TaskComplexity::Engineering,
            explicit_max_steps: None,
            remaining_step_warn_threshold: DEFAULT_REMAINING_STEP_WARN_THRESHOLD,
            repeat_call_threshold: DEFAULT_REPEAT_CALL_THRESHOLD,
            inspection_loop_threshold: DEFAULT_INSPECTION_LOOP_THRESHOLD,
            closeout: CloseoutSpec::default(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct GuardMetricsSnapshot {
    #[serde(default)]
    pub budget_exhausted: bool,
    pub complexity: TaskComplexity,
    pub max_steps: u64,
    pub explicit_max_steps: bool,
    pub tool_call_count: u64,
    pub patch_seen: bool,
    pub inspection_streak: usize,
    pub max_inspection_streak: usize,
    pub repeat_blocks: u64,
    pub warning_count: usize,
    pub closeout_status: CloseoutStatus,
}

#[derive(Clone, Debug)]
pub struct ExecutionGuard {
    pub(crate) strict: bool,
    pub command_policy: Option<CommandPolicy>,
    config: ExecutionGuardConfig,
    budget: StepBudget,
    budget_exhausted: bool,
    permissions: PermissionManager,
    tool_call_count: u64,
    patch_seen: bool,
    inspection_streak: usize,
    max_inspection_streak: usize,
    last_call_fingerprint: Option<String>,
    repeat_streak: usize,
    repeat_blocks: u64,
    succeeded_commands: BTreeSet<String>,
    warnings: Vec<GuardWarning>,
    closeout_status: CloseoutStatus,
}

impl ExecutionGuard {
    #[must_use]
    pub fn new(config: ExecutionGuardConfig, permissions: PermissionManager) -> Self {
        let budget = resolve_step_budget(config.complexity, config.explicit_max_steps);
        let closeout_status = if config.closeout.is_empty() {
            CloseoutStatus::NotRequired
        } else {
            CloseoutStatus::Incomplete
        };
        Self {
            config,
            budget,
            budget_exhausted: false,
            permissions,
            command_policy: None,
            strict: false,
            tool_call_count: 0,
            patch_seen: false,
            inspection_streak: 0,
            max_inspection_streak: 0,
            last_call_fingerprint: None,
            repeat_streak: 0,
            repeat_blocks: 0,
            succeeded_commands: BTreeSet::new(),
            warnings: Vec::new(),
            closeout_status,
        }
    }

    #[must_use]
    pub fn with_ruleset(config: ExecutionGuardConfig, ruleset: PermissionRuleset) -> Self {
        Self::new(config, PermissionManager::from_ruleset(ruleset))
    }

    #[must_use]
    pub fn budget(&self) -> &StepBudget {
        &self.budget
    }

    #[must_use]
    pub fn max_steps(&self) -> u64 {
        self.budget.max_steps
    }

    #[must_use]
    pub fn is_final_text_only_step(&self, step_index: u64) -> bool {
        self.budget.max_steps > 1 && step_index >= self.budget.max_steps
    }

    #[must_use]
    pub fn remaining_tool_steps(&self, step_index: u64) -> u64 {
        if self.budget.max_steps <= 1 {
            return 0;
        }
        let tool_budget = self.budget.max_steps.saturating_sub(1);
        tool_budget.saturating_sub(step_index)
    }

    #[must_use]
    pub fn warnings(&self) -> &[GuardWarning] {
        &self.warnings
    }

    #[must_use]
    pub fn metrics(&self) -> GuardMetricsSnapshot {
        GuardMetricsSnapshot {
            budget_exhausted: self.budget_exhausted,
            complexity: self.budget.complexity,
            max_steps: self.budget.max_steps,
            explicit_max_steps: self.budget.explicit_override,
            tool_call_count: self.tool_call_count,
            patch_seen: self.patch_seen,
            inspection_streak: self.inspection_streak,
            max_inspection_streak: self.max_inspection_streak,
            repeat_blocks: self.repeat_blocks,
            warning_count: self.warnings.len(),
            closeout_status: self.closeout_status,
        }
    }

    /// Evaluates permissions (`allow`/`ask`/`deny`) and consecutive repeated-call doom loop guard.
    pub fn before_tool_call(&mut self, tool_name: &str, input: &Value) -> ToolCallGuardDecision {
        let policy = self.command_policy.as_ref();
        if (self.strict
            && matches!(
                tool_name,
                openharness_tools::CUSTOM_TOOL_ID | openharness_tools::LIFECYCLE_HOOK_TOOL_ID
            ))
            || policy.is_some_and(|p| p.is_tool_disabled(tool_name))
        {
            return ToolCallGuardDecision::PolicyDenied {
                tool: tool_name.into(),
                code: "tool_disabled_by_command_policy".into(),
                reason: format!("Tool {tool_name} is disabled by command policy"),
                rule_id: None,
            };
        }
        if tool_name == CLUSTER_EXEC_TOOL_ID {
            let Some(policy) = policy else {
                return ToolCallGuardDecision::PolicyDenied {
                    tool: tool_name.into(),
                    code: "command_policy_disabled".into(),
                    reason: "No active command policy".into(),
                    rule_id: None,
                };
            };
            let decision = policy.evaluate_input(input, "");
            if let CommandPolicyDecision::Deny {
                code,
                reason,
                rule_id,
            } = decision
            {
                return ToolCallGuardDecision::PolicyDenied {
                    tool: tool_name.into(),
                    code: code.into(),
                    reason,
                    rule_id,
                };
            }
            if self.permissions.decide_call(tool_name, input) == PermissionAction::Deny {
                return ToolCallGuardDecision::Deny {
                    tool: tool_name.into(),
                    reason: "Cluster execution denied by permissions".into(),
                };
            }
            if let CommandPolicyDecision::AskRemediate {
                normalized,
                risk_summary,
            } = decision
            {
                return ToolCallGuardDecision::Ask {
                    tool: tool_name.into(),
                    pattern: normalized.display_command.clone(),
                    risk: Some(ApprovalRiskMetadata {
                        risk_tier: "remediate".into(),
                        policy_rule_id: normalized.rule_id,
                        command_preview: normalized.display_command,
                        risk_summary,
                    }),
                };
            }
            return self.check_repeat_loop(tool_name, input);
        }
        let pattern = pattern_for(input);
        match self.permissions.decide_call(tool_name, input) {
            PermissionAction::Deny => {
                return ToolCallGuardDecision::Deny {
                    tool: tool_name.to_string(),
                    reason: format!("Permission denied for tool `{tool_name}` ({pattern})"),
                };
            }
            PermissionAction::Ask => {
                return ToolCallGuardDecision::Ask {
                    tool: tool_name.to_string(),
                    pattern,
                    risk: None,
                };
            }
            PermissionAction::Allow => {}
        }
        self.check_repeat_loop(tool_name, input)
    }

    /// Checks repeated identical tool call streak (callable after approval succeeds too).
    pub fn check_repeat_loop(&mut self, tool_name: &str, input: &Value) -> ToolCallGuardDecision {
        let fingerprint = format!("{tool_name}:{}", canonical_json_fingerprint(input));
        if self.last_call_fingerprint.as_deref() == Some(fingerprint.as_str()) {
            self.repeat_streak += 1;
        } else {
            self.last_call_fingerprint = Some(fingerprint);
            self.repeat_streak = 1;
        }

        let threshold = self.config.effective_repeat_call_threshold();
        if self.repeat_streak >= threshold {
            self.repeat_blocks += 1;
            let message = format!(
                "Blocked repeated identical tool call `{tool_name}` (consecutive_calls={}, threshold={threshold}). Change arguments, choose a different action, or conclude.",
                self.repeat_streak
            );
            self.warnings.push(GuardWarning {
                code: "repeat_tool_call_blocked".to_string(),
                severity: "warning".to_string(),
                message: message.clone(),
                steering_prompt: Some(message.clone()),
                metrics: BTreeMap::from([
                    ("tool".to_string(), json!(tool_name)),
                    ("streak".to_string(), json!(self.repeat_streak)),
                    ("threshold".to_string(), json!(threshold)),
                ]),
            });
            return ToolCallGuardDecision::BlockedRepeatLoop {
                tool: tool_name.to_string(),
                streak: self.repeat_streak,
                threshold,
                message,
            };
        }

        self.tool_call_count += 1;
        ToolCallGuardDecision::Allow
    }

    /// Records the executed tools for one step and emits `inspection_loop_detected` (Issue #4)
    /// when consecutive read-only confirmation steps exceed the configured threshold.
    pub fn after_step_tools(
        &mut self,
        step_index: u64,
        executed: &[(String, Value, bool)],
    ) -> Option<GuardWarning> {
        if executed.is_empty() {
            return None;
        }
        let mut saw_mutation = false;
        let mut saw_verification_after_patch = false;
        let mut all_inspection = true;

        for (tool_name, input, succeeded) in executed {
            let kind = if tool_name == CLUSTER_EXEC_TOOL_ID
                && let Some(policy) = &self.command_policy
            {
                match policy.evaluate_input(input, "") {
                    CommandPolicyDecision::AllowRead { .. } => ToolActionKind::Inspection,
                    CommandPolicyDecision::AskRemediate { .. } => ToolActionKind::Mutation,
                    CommandPolicyDecision::Deny { .. } => ToolActionKind::Other,
                }
            } else {
                classify_tool_action(tool_name, input)
            };
            if *succeeded && matches!(tool_name.as_str(), "write" | "edit") {
                self.succeeded_commands.clear();
            }
            if tool_name == "bash"
                && let Some(cmd) = input.get("command").and_then(Value::as_str)
            {
                if *succeeded {
                    self.succeeded_commands.insert(cmd.trim().to_string());
                } else {
                    self.succeeded_commands.retain(|prior| {
                        !satisfies_required_command(prior, cmd)
                            && !satisfies_required_command(cmd, prior)
                    });
                }
            }
            match kind {
                ToolActionKind::Mutation if *succeeded => {
                    saw_mutation = true;
                    all_inspection = false;
                }
                ToolActionKind::Verification if *succeeded => {
                    if self.patch_seen {
                        saw_verification_after_patch = true;
                    }
                    all_inspection = false;
                }
                ToolActionKind::Inspection => {}
                _ => {
                    all_inspection = false;
                }
            }
        }

        if saw_mutation {
            self.patch_seen = true;
            self.inspection_streak = 0;
            return None;
        }
        if saw_verification_after_patch {
            self.inspection_streak = 0;
            return None;
        }
        if all_inspection {
            self.inspection_streak += 1;
            self.max_inspection_streak = self.max_inspection_streak.max(self.inspection_streak);
            let threshold = self.config.effective_inspection_loop_threshold();
            if self.inspection_streak >= threshold {
                let message = format!(
                    "Detected read-heavy inspection loop ({} consecutive read-only steps without edit or verification, threshold={threshold}).",
                    self.inspection_streak
                );
                let steering = format!(
                    "[EXECUTION GUARD] You have spent {} consecutive steps on read-only inspection without applying a change or running verification. Proceed to edit, verify, or state a concrete blocker.",
                    self.inspection_streak
                );
                let warning = GuardWarning {
                    code: "inspection_loop_detected".to_string(),
                    severity: "warning".to_string(),
                    message,
                    steering_prompt: Some(steering),
                    metrics: BTreeMap::from([
                        ("step_index".to_string(), json!(step_index)),
                        (
                            "inspection_streak".to_string(),
                            json!(self.inspection_streak),
                        ),
                        (
                            "max_inspection_streak".to_string(),
                            json!(self.max_inspection_streak),
                        ),
                        ("threshold".to_string(), json!(threshold)),
                        ("patch_seen".to_string(), json!(self.patch_seen)),
                    ]),
                };
                self.warnings.push(warning.clone());
                return Some(warning);
            }
        }
        None
    }

    /// Emits `remaining_tool_steps_low` before tool budget exhaustion (Issue #2).
    pub fn check_remaining_steps(&mut self, step_index: u64) -> Option<GuardWarning> {
        if self.config.remaining_step_warn_threshold == 0 || self.budget.max_steps <= 1 {
            return None;
        }
        let remaining_steps = self.budget.max_steps.saturating_sub(step_index);
        let remaining_tool_steps = self.remaining_tool_steps(step_index);
        if remaining_tool_steps > self.config.remaining_step_warn_threshold {
            return None;
        }
        let message = format!(
            "Low remaining tool budget at step {step_index}/{}: {remaining_tool_steps} tool-enabled step(s) left before text-only finalization.",
            self.budget.max_steps
        );
        let steering = if remaining_tool_steps == 0 {
            "[STEP BUDGET WARNING] No tool-enabled steps remain. Synthesize and return your final answer now.".to_string()
        } else {
            format!(
                "[STEP BUDGET WARNING] Only {remaining_tool_steps} tool-enabled step(s) remain before text-only finalization. Finish any required edits/reports now and converge to your final answer."
            )
        };
        let warning = GuardWarning {
            code: "remaining_tool_steps_low".to_string(),
            severity: "warning".to_string(),
            message,
            steering_prompt: Some(steering),
            metrics: BTreeMap::from([
                ("step_index".to_string(), json!(step_index)),
                ("max_steps".to_string(), json!(self.budget.max_steps)),
                ("remaining_steps".to_string(), json!(remaining_steps)),
                (
                    "remaining_tool_steps".to_string(),
                    json!(remaining_tool_steps),
                ),
                (
                    "threshold".to_string(),
                    json!(self.config.remaining_step_warn_threshold),
                ),
                ("tool_call_count".to_string(), json!(self.tool_call_count)),
                ("patch_seen".to_string(), json!(self.patch_seen)),
            ]),
        };
        self.warnings.push(warning.clone());
        Some(warning)
    }

    #[must_use]
    pub fn closeout_spec(&self) -> &CloseoutSpec {
        &self.config.closeout
    }

    #[must_use]
    pub fn succeeded_commands(&self) -> &BTreeSet<String> {
        &self.succeeded_commands
    }

    /// Evaluates required closeout deliverables without mutating guard state.
    #[must_use]
    pub fn inspect_closeout(&self, workspace: &Path) -> CloseoutCheckResult {
        if self.config.closeout.is_empty() {
            return CloseoutCheckResult {
                status: CloseoutStatus::NotRequired,
                missing_files: Vec::new(),
                missing_commands: Vec::new(),
            };
        }

        let boundary = openharness_tools::WorkspaceBoundary::new(workspace);
        let mut missing_files = Vec::new();
        for rel in &self.config.closeout.required_files {
            let ok = boundary
                .resolve_file(rel)
                .ok()
                .and_then(|path| std::fs::metadata(path).ok())
                .is_some_and(|meta| meta.is_file() && meta.len() > 0);
            if !ok {
                missing_files.push(rel.clone());
            }
        }

        let mut missing_commands = Vec::new();
        for required_cmd in &self.config.closeout.required_commands {
            if !self
                .succeeded_commands
                .iter()
                .any(|ran| satisfies_required_command(ran, required_cmd))
            {
                missing_commands.push(required_cmd.clone());
            }
        }

        let status = if missing_files.is_empty() && missing_commands.is_empty() {
            CloseoutStatus::Complete
        } else {
            CloseoutStatus::Incomplete
        };
        CloseoutCheckResult {
            status,
            missing_files,
            missing_commands,
        }
    }

    /// Verifies required closeout files and verification commands before accepting final answer (Issue #3).
    pub fn check_closeout(&mut self, workspace: &Path) -> CloseoutCheckResult {
        let result = self.inspect_closeout(workspace);
        self.closeout_status = result.status;
        result
    }

    pub fn mark_budget_exhausted(&mut self) {
        self.budget_exhausted = true;
    }

    fn record_warning(
        &mut self,
        code: &str,
        message: &str,
        steering: Option<&str>,
        metrics: BTreeMap<String, Value>,
    ) -> GuardWarning {
        let warning = GuardWarning {
            code: code.into(),
            severity: "warning".into(),
            message: message.into(),
            steering_prompt: steering.map(str::to_owned),
            metrics,
        };
        self.warnings.push(warning.clone());
        warning
    }

    pub fn record_output_truncated_warning(
        &mut self,
        step: u64,
        reason: &str,
        consecutive: u8,
        errors: usize,
    ) -> GuardWarning {
        self.record_warning(
            "output_truncated",
            "Provider output or tool arguments were incomplete. No tools ran.",
            Some(concat!(
                "[OUTPUT TRUNCATED] Your previous output hit the max_tokens limit ",
                "(finish_reason=length) or contained incomplete tool arguments. ",
                "Do not emit a huge single edit or long code block. Split your change into smaller ",
                "incremental edits (one function or hunk at a time), keep reasoning concise, and verify."
            )),
            BTreeMap::from([
                ("step_index".into(), json!(step)),
                ("finish_reason".into(), json!(reason)),
                ("consecutive_truncations".into(), json!(consecutive)),
                ("tool_call_errors".into(), json!(errors)),
            ]),
        )
    }

    pub fn record_ignored_tool_calls(&mut self, step: u64, count: usize) -> GuardWarning {
        self.record_warning(
            "ignored_tool_calls",
            "Ignored tool calls on the text-only final step.",
            None,
            BTreeMap::from([
                ("step_index".into(), json!(step)),
                ("ignored_tool_calls".into(), json!(count)),
            ]),
        )
    }

    pub fn record_handover_hygiene_warning(
        &mut self,
        step: u64,
        temp: &[String],
        tests: &[String],
    ) -> GuardWarning {
        self.record_warning(
            "handover_hygiene_warning",
            "Check temporary files and unrelated test changes before handover.",
            Some(concat!(
                "[HANDOVER HYGIENE CHECK] Review git status --short and git diff --stat. ",
                "Clean up your temporary files and restore only your own unrequested test changes. ",
                "Use git restore -- <path> or git checkout -- <path> only if the entire diff is yours. ",
                "Preserve pre-existing user changes, then summarize."
            )),
            BTreeMap::from([
                ("step_index".into(), json!(step)),
                ("untracked_temp_files".into(), json!(temp)),
                ("modified_test_files".into(), json!(tests)),
            ]),
        )
    }

    pub fn record_closeout_incomplete_warning(
        &mut self,
        step_index: u64,
        check: &CloseoutCheckResult,
    ) -> GuardWarning {
        let message = format!(
            "Turn reached finalization with missing required closeout deliverables (files={:?}, commands={:?}).",
            check.missing_files, check.missing_commands
        );
        let warning = GuardWarning {
            code: "closeout_artifacts_missing".to_string(),
            severity: "warning".to_string(),
            message,
            steering_prompt: check.follow_up_instruction(),
            metrics: BTreeMap::from([
                ("step_index".to_string(), json!(step_index)),
                ("missing_files".to_string(), json!(check.missing_files)),
                (
                    "missing_commands".to_string(),
                    json!(check.missing_commands),
                ),
                ("closeout_status".to_string(), json!(check.status.as_str())),
            ]),
        };
        self.warnings.push(warning.clone());
        warning
    }
}

// unittest permits trailing verbosity without changing which tests run.
// Do not generalize -v to other commands, where it may mean "version".
pub(crate) fn satisfies_required_command(ran: &str, required: &str) -> bool {
    let (ran, required) = (ran.trim(), required.trim());
    ran == required
        || (required.starts_with("python3 -m unittest ")
            && ran.strip_prefix(required).is_some_and(|suffix| {
                suffix.starts_with(char::is_whitespace)
                    && matches!(suffix.trim(), "-v" | "--verbose")
            }))
}

#[cfg(test)]
#[test]
fn unittest_closeout_only_accepts_additional_verbosity() {
    let required = "python3 -m unittest test_pricing.py";
    assert!(satisfies_required_command(
        &format!("{required} -v"),
        required
    ));
    assert!(!satisfies_required_command(
        &format!("{required} -v || true"),
        required
    ));
    assert!(!satisfies_required_command("check -v", "check"));
}
