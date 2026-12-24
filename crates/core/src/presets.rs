//! Shared scenario defaults. Explicit session and turn options are applied last.
use crate::{
    DEFAULT_FOLD_MAX_BYTES, DEFAULT_FOLD_MAX_LINES, DEFAULT_MAX_INPUT_TOKENS,
    DEFAULT_REPEAT_CALL_THRESHOLD, TaskComplexity, TurnConfig,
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
    pub repeat_call_threshold: usize,
}

pub const PRESETS: &[ScenarioPreset] = &[
    ScenarioPreset {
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
];

pub fn scenario_preset(name: &str) -> Result<&'static ScenarioPreset, String> {
    PRESETS.iter().find(|p| p.name == name).ok_or_else(|| {
        format!("unknown preset `{name}` (expected repo-doctor, guarded-fix or log-triage)")
    })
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
        self.preset = Some(preset.name.into());
        self.permission_ruleset =
            parse_ruleset(preset.permission_ruleset).expect("built-in ruleset");
        self.guard.complexity = preset.complexity;
        self.guard.explicit_max_steps = Some(preset.max_steps);
        self.guard.repeat_call_threshold = preset.repeat_call_threshold;
        self.fold.max_bytes = preset.fold_max_bytes;
        self.fold.max_lines = preset.fold_max_lines;
        self.context_token_budget = Some(preset.context_token_budget);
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
            for tool in ["read_artifact", "code_search", "memory_read"] {
                manager.add_rule(permission_rule(tool, PermissionAction::Allow, None));
            }
        }
        manager
    }
}
