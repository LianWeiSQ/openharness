//! Shared scenario defaults. Explicit session and turn options are applied last.
use crate::{
    ContextBudgetConfig, DEFAULT_FOLD_MAX_BYTES, DEFAULT_FOLD_MAX_LINES,
    DEFAULT_INSPECTION_LOOP_THRESHOLD, DEFAULT_MAX_INPUT_TOKENS, DEFAULT_REPEAT_CALL_THRESHOLD,
    TaskComplexity, TurnConfig,
};
use openharness_protocol::{
    PermissionAction, PermissionManager, PermissionRuleset, permission_rule,
};
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct ScenarioPreset {
    pub name: &'static str,
    pub description: &'static str,
    pub permission_ruleset: &'static str,
    pub complexity: TaskComplexity,
    pub max_steps: u64,
    pub context_token_budget: u64,
    pub fold_max_bytes: usize,
    pub fold_max_lines: usize,
    pub command_policy_profile: Option<&'static str>,
    pub strict_disable_shell: bool,
    pub repeat_call_threshold: usize,
    pub inspection_loop_threshold: usize,
    pub max_output_tokens: Option<u64>,
    pub compaction_low_watermark_tokens: Option<u64>,
    pub default_system_prompt: Option<&'static str>,
    pub check_git_hygiene: bool,
}

const CODING_SANDBOX_SYSTEM_PROMPT: &str = include_str!("../../tools/prompts/coding_sandbox.txt");

pub const PRESETS: &[ScenarioPreset] = &[
    ScenarioPreset {
        inspection_loop_threshold: DEFAULT_INSPECTION_LOOP_THRESHOLD,
        max_output_tokens: None,
        compaction_low_watermark_tokens: None,
        default_system_prompt: None,
        check_git_hygiene: false,
        command_policy_profile: None,
        strict_disable_shell: false,
        name: "repo-doctor",
        description: "Inspect repository structure and risks with read-only tools.",
        permission_ruleset: "readonly",
        complexity: TaskComplexity::Inspection,
        max_steps: 12,
        context_token_budget: 16_384,
        fold_max_bytes: DEFAULT_FOLD_MAX_BYTES,
        fold_max_lines: DEFAULT_FOLD_MAX_LINES,
        repeat_call_threshold: DEFAULT_REPEAT_CALL_THRESHOLD,
    },
    ScenarioPreset {
        inspection_loop_threshold: DEFAULT_INSPECTION_LOOP_THRESHOLD,
        max_output_tokens: None,
        compaction_low_watermark_tokens: None,
        default_system_prompt: None,
        check_git_hygiene: false,
        command_policy_profile: None,
        strict_disable_shell: false,
        name: "guarded-fix",
        description: "Ask before edits or commands and check required deliverables.",
        permission_ruleset: "plan_only",
        complexity: TaskComplexity::Engineering,
        max_steps: 24,
        context_token_budget: DEFAULT_MAX_INPUT_TOKENS,
        fold_max_bytes: DEFAULT_FOLD_MAX_BYTES,
        fold_max_lines: DEFAULT_FOLD_MAX_LINES,
        repeat_call_threshold: DEFAULT_REPEAT_CALL_THRESHOLD,
    },
    ScenarioPreset {
        inspection_loop_threshold: DEFAULT_INSPECTION_LOOP_THRESHOLD,
        max_output_tokens: None,
        compaction_low_watermark_tokens: None,
        default_system_prompt: None,
        check_git_hygiene: false,
        command_policy_profile: None,
        strict_disable_shell: false,
        name: "log-triage",
        description: "Investigate large logs with early folding and a short context window.",
        permission_ruleset: "readonly",
        complexity: TaskComplexity::Inspection,
        max_steps: 12,
        context_token_budget: 8192,
        fold_max_bytes: 8 * 1024,
        fold_max_lines: 120,
        repeat_call_threshold: 2,
    },
    ScenarioPreset {
        inspection_loop_threshold: DEFAULT_INSPECTION_LOOP_THRESHOLD,
        max_output_tokens: None,
        compaction_low_watermark_tokens: None,
        default_system_prompt: None,
        check_git_hygiene: false,
        name: "k8s-triage",
        description: "Investigate Kubernetes workloads and request approval for targeted repairs.",
        permission_ruleset: "plan_only",
        complexity: TaskComplexity::Engineering,
        max_steps: 16,
        context_token_budget: 16384,
        fold_max_bytes: 8192,
        fold_max_lines: 120,
        repeat_call_threshold: 2,
        command_policy_profile: Some("k8s-triage"),
        strict_disable_shell: true,
    },
    ScenarioPreset {
        inspection_loop_threshold: DEFAULT_INSPECTION_LOOP_THRESHOLD,
        max_output_tokens: None,
        compaction_low_watermark_tokens: None,
        default_system_prompt: None,
        check_git_hygiene: false,
        name: "gpu-doctor",
        description: "Diagnose GPU and node faults and request approval for isolation.",
        permission_ruleset: "plan_only",
        complexity: TaskComplexity::Engineering,
        max_steps: 16,
        context_token_budget: 16384,
        fold_max_bytes: 8192,
        fold_max_lines: 120,
        repeat_call_threshold: 2,
        command_policy_profile: Some("gpu-doctor"),
        strict_disable_shell: true,
    },
    ScenarioPreset {
        inspection_loop_threshold: DEFAULT_INSPECTION_LOOP_THRESHOLD,
        max_output_tokens: None,
        compaction_low_watermark_tokens: None,
        default_system_prompt: None,
        check_git_hygiene: false,
        name: "airgap-diag",
        description: "Inspect local logs and disk capacity offline.",
        permission_ruleset: "readonly",
        complexity: TaskComplexity::Inspection,
        max_steps: 14,
        context_token_budget: 12000,
        fold_max_bytes: 8192,
        fold_max_lines: 120,
        repeat_call_threshold: 2,
        command_policy_profile: Some("airgap-diag"),
        strict_disable_shell: true,
    },
    ScenarioPreset {
        name: "coding-sandbox",
        description: "Long-horizon coding in an externally isolated sandbox with full workspace tools.",
        permission_ruleset: "full",
        complexity: TaskComplexity::MultiFile,
        max_steps: 48,
        context_token_budget: 128_000,
        fold_max_bytes: DEFAULT_FOLD_MAX_BYTES,
        fold_max_lines: DEFAULT_FOLD_MAX_LINES,
        repeat_call_threshold: DEFAULT_REPEAT_CALL_THRESHOLD,
        inspection_loop_threshold: 8,
        max_output_tokens: Some(16_384),
        compaction_low_watermark_tokens: Some(80_000),
        command_policy_profile: None,
        strict_disable_shell: false,
        default_system_prompt: Some(CODING_SANDBOX_SYSTEM_PROMPT),
        check_git_hygiene: true,
    },
];

pub fn scenario_preset(name: &str) -> Result<&'static ScenarioPreset, String> {
    let name = match name {
        "coding_sandbox" | "swe-bench" | "swe_bench" => "coding-sandbox",
        _ => name,
    };
    PRESETS
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("unknown preset `{name}` (see built-in scenario presets)"))
}

pub fn parse_ruleset(raw: &str) -> Option<PermissionRuleset> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "full" => Some(PermissionRuleset::Full),
        "none" => Some(PermissionRuleset::None),
        "plan_only" | "plan-only" | "ask" => Some(PermissionRuleset::PlanOnly),
        "readonly" | "read_only" => Some(PermissionRuleset::Readonly),
        _ => None,
    }
}

impl TurnConfig {
    pub fn apply_preset(&mut self, name: &str) -> Result<(), String> {
        let preset = scenario_preset(name)?;
        self.command_policy = preset
            .command_policy_profile
            .and_then(openharness_tools::CommandPolicy::for_profile);
        self.preset = Some(preset.name.into());
        self.permission_ruleset =
            parse_ruleset(preset.permission_ruleset).expect("built-in ruleset");
        self.guard.complexity = preset.complexity;
        self.guard.explicit_max_steps = Some(preset.max_steps);
        self.guard.repeat_call_threshold = preset.repeat_call_threshold;
        self.fold.max_bytes = preset.fold_max_bytes;
        self.fold.max_lines = preset.fold_max_lines;
        self.context_token_budget = Some(preset.context_token_budget);
        self.guard.inspection_loop_threshold = preset.inspection_loop_threshold;
        self.generation.max_output_tokens = preset.max_output_tokens;
        self.compaction = preset.compaction_low_watermark_tokens.map(|low| {
            ContextBudgetConfig::from_input_limit(preset.context_token_budget)
                .with_watermarks(preset.context_token_budget, low)
        });
        if self.system_prompt.is_none() {
            self.system_prompt = preset.default_system_prompt.map(str::to_owned);
        }
        self.handover_hygiene.check_git_hygiene = preset.check_git_hygiene;
        Ok(())
    }

    pub fn set_budget(&mut self, complexity: Option<TaskComplexity>, max_steps: Option<u64>) {
        if let Some(tier) = complexity {
            if tier != self.guard.complexity {
                self.guard.explicit_max_steps = None;
            }
            self.guard.complexity = tier;
        }
        if max_steps.is_some() {
            self.guard.explicit_max_steps = max_steps;
        }
    }

    pub fn permissions(&self) -> PermissionManager {
        let mut manager = PermissionManager::from_ruleset(self.permission_ruleset.clone());
        if self.preset.is_some()
            && matches!(
                self.permission_ruleset,
                PermissionRuleset::PlanOnly | PermissionRuleset::Readonly
            )
        {
            for tool in ["read_artifact", "code_search", "memory_read", "log_window"] {
                manager.add_rule(permission_rule(tool, PermissionAction::Allow, None));
            }
        }
        if let Some(policy) = self.command_policy.as_ref().filter(|p| p.enabled) {
            if self.preset.as_deref() == Some("airgap-diag")
                && self.permission_ruleset == PermissionRuleset::Readonly
            {
                manager.add_rule(permission_rule(
                    "cluster_exec",
                    PermissionAction::Allow,
                    None,
                ));
            }
            for tool in policy
                .disabled_tools
                .iter()
                .map(String::as_str)
                .chain(["bash"])
            {
                if policy.is_tool_disabled(tool) {
                    manager.add_rule(permission_rule(tool, PermissionAction::Deny, None));
                }
            }
        }
        manager
    }
}
