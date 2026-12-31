//! Shared scenario defaults. Explicit session and turn options are applied last.
use crate::{ContextBudgetConfig, TaskComplexity, TurnConfig};
use openharness_protocol::{
    PermissionAction, PermissionManager, PermissionRuleset, permission_rule,
};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioPreset {
    pub name: String,
    pub description: String,
    pub permission_ruleset: String,
    pub complexity: TaskComplexity,
    pub max_steps: u64,
    pub context_token_budget: u64,
    pub fold_max_bytes: usize,
    pub fold_max_lines: usize,
    pub command_policy_profile: Option<String>,
    pub strict_disable_shell: bool,
    pub repeat_call_threshold: usize,
    pub inspection_loop_threshold: usize,
    pub max_output_tokens: Option<u64>,
    pub compaction_low_watermark_tokens: Option<u64>,
    pub default_system_prompt: Option<String>,
    pub check_git_hygiene: bool,
}

const DEFAULT_SYSTEM_PROMPT: &str = "Preserve the user's existing changes. Keep credentials private. Never push to a remote. Remove temporary files you created. Report verification results concisely.";

pub static PRESETS: LazyLock<Vec<ScenarioPreset>> = LazyLock::new(|| {
    fn parse(source: &str, prompt: &str) -> ScenarioPreset {
        let mut p: ScenarioPreset = toml::from_str(source).expect("embedded preset");
        p.default_system_prompt = Some(prompt.to_owned());
        p
    }
    vec![
        parse(
            include_str!("../../../bundles/guarded-fix/preset.toml"),
            DEFAULT_SYSTEM_PROMPT,
        ),
        parse(
            include_str!("../../../bundles/repo-doctor/preset.toml"),
            DEFAULT_SYSTEM_PROMPT,
        ),
        parse(
            include_str!("../../../bundles/sandbox/preset.toml"),
            include_str!("../../../bundles/sandbox/system_prompt.txt"),
        ),
    ]
});

pub fn builtin_presets() -> &'static [ScenarioPreset] {
    PRESETS.as_slice()
}

pub(crate) fn canonical_preset_name(name: &str) -> &str {
    match name {
        "" | "default" => "guarded-fix",
        "open-evolve" | "open_evolve" | "coding-sandbox" | "coding_sandbox" | "swe-bench"
        | "swe_bench" => {
            eprintln!(
                "warning: preset `{name}` is deprecated and will be removed in the next release. Use `sandbox` in an isolated workspace."
            );
            "sandbox"
        }
        _ => name,
    }
}

pub fn scenario_preset(name: &str) -> Result<&'static ScenarioPreset, String> {
    let name = canonical_preset_name(name);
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
            .as_deref()
            .and_then(openharness_tools::CommandPolicy::for_profile);
        // Replace a previous preset's prompt but preserve explicit caller overrides.
        let previous = self
            .preset
            .as_ref()
            .and_then(|name| PRESETS.iter().find(|p| &p.name == name));
        if self.system_prompt.is_none()
            || previous.is_some_and(|p| self.system_prompt == p.default_system_prompt)
        {
            self.system_prompt.clone_from(&preset.default_system_prompt);
        }
        self.preset = Some(preset.name.clone());
        self.strict = preset.permission_ruleset != "full";
        self.permission_ruleset =
            parse_ruleset(&preset.permission_ruleset).expect("built-in ruleset");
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
            if policy.profile.as_deref() == Some("airgap-diag")
                && self.permission_ruleset == PermissionRuleset::Readonly
            {
                manager.add_rule(permission_rule(
                    "cluster_exec",
                    PermissionAction::Allow,
                    None,
                ));
            }
            for tool in policy.disabled_tools.iter().map(String::as_str).chain([
                "bash",
                openharness_tools::CUSTOM_TOOL_ID,
                openharness_tools::LIFECYCLE_HOOK_TOOL_ID,
            ]) {
                if policy.is_tool_disabled(tool) {
                    manager.add_rule(permission_rule(tool, PermissionAction::Deny, None));
                }
            }
        }
        if self.strict {
            for tool in [
                openharness_tools::CUSTOM_TOOL_ID,
                openharness_tools::LIFECYCLE_HOOK_TOOL_ID,
            ] {
                manager.add_rule(permission_rule(tool, PermissionAction::Deny, None));
            }
        }
        manager
    }
}

#[test]
fn tool_surface_follows_worker_presets_unless_explicitly_overridden() {
    use crate::ToolSurface::{Full, Slim};
    let mut turn = TurnConfig::new(".", "session", "turn", "work");
    assert_eq!(turn.effective_tool_surface(), Full);
    for name in [
        "open-evolve",
        "open_evolve",
        "sandbox",
        "coding-sandbox",
        "coding_sandbox",
        "swe-bench",
        "swe_bench",
    ] {
        turn.apply_preset(name).expect("worker");
        assert_eq!(turn.effective_tool_surface(), Slim);
        assert!(
            turn.system_prompt
                .as_deref()
                .expect("prompt")
                .contains("timeout_sec")
        );
    }
    turn.tool_surface = Some(Full);
    assert_eq!(turn.effective_tool_surface(), Full);
    turn.tool_surface = None;
    for name in ["", "default", "guarded-fix", "repo-doctor"] {
        turn.apply_preset(name).expect("preset");
        assert_eq!(turn.effective_tool_surface(), Full);
        assert!(turn.strict);
        assert_eq!(turn.system_prompt.as_deref(), Some(DEFAULT_SYSTEM_PROMPT));
    }
    for name in ["log-triage", "k8s-triage", "gpu-doctor", "airgap-diag"] {
        assert!(scenario_preset(name).is_err());
    }
}

#[test]
fn default_requires_approval_and_only_sandbox_has_tuned_instructions() {
    let mut turn = TurnConfig::new(".", "session", "turn", "work");
    for name in [None, Some("default"), Some("")] {
        if let Some(name) = name {
            turn.apply_preset(name).expect("default");
        }
        assert_eq!(turn.preset.as_deref(), Some("guarded-fix"));
        assert!(turn.strict);
        assert_eq!(turn.permission_ruleset, PermissionRuleset::PlanOnly);
        assert_eq!(turn.guard.explicit_max_steps, Some(24));
        for tool in ["write", "edit", "bash"] {
            assert_eq!(
                turn.permissions().decide_call(tool, &serde_json::json!({})),
                PermissionAction::Ask
            );
        }
        assert_eq!(turn.system_prompt.as_deref(), Some(DEFAULT_SYSTEM_PROMPT));
    }
    turn.apply_preset("sandbox").expect("sandbox");
    assert!(!turn.strict);
    assert_eq!(turn.permission_ruleset, PermissionRuleset::Full);
    assert_eq!(turn.guard.explicit_max_steps, Some(48));
    for tool in ["write", "edit", "bash"] {
        assert_eq!(
            turn.permissions().decide_call(tool, &serde_json::json!({})),
            PermissionAction::Allow
        );
    }
    let prompt = turn.system_prompt.as_deref().expect("sandbox prompt");
    assert!(prompt.contains("closed-form generalizations"));
    assert!(prompt.contains("stop immediately"));
    turn.apply_preset("repo-doctor").expect("readonly");
    for tool in ["write", "edit", "bash"] {
        assert_eq!(
            turn.permissions().decide_call(tool, &serde_json::json!({})),
            PermissionAction::Deny
        );
    }
    turn.system_prompt = Some("custom".into());
    turn.apply_preset("default").expect("default");
    assert_eq!(turn.system_prompt.as_deref(), Some("custom"));
}

#[test]
fn builtin_manifests_verify_all_files() {
    use crate::{BUNDLE_MANIFEST_SCHEMA_VERSION, VerifiedAssetBundle};
    use std::{fs, path::Path};
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bundles");
    let presets = builtin_presets();
    assert_eq!(
        presets.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["guarded-fix", "repo-doctor", "sandbox"]
    );
    assert_eq!(
        fs::read_dir(&root)
            .expect("bundles")
            .flatten()
            .filter(|e| e.path().is_dir())
            .count(),
        presets.len()
    );
    for p in presets {
        let dir = root.join(&p.name);
        let b = VerifiedAssetBundle::load_and_verify(&dir).expect("valid embedded bundle");
        assert_eq!(b.manifest.schema_version, BUNDLE_MANIFEST_SCHEMA_VERSION);
        assert_eq!(b.manifest.preset.as_ref(), Some(&p.name));
        assert_eq!(b.manifest.issuer, "openharness");
        assert!(b.manifest.parent_sha256.is_none());
        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).expect("manifest"))
                .expect("JSON");
        assert_eq!(raw.as_object().expect("object").len(), 12);
        assert_eq!(
            serde_json::to_value(&b.manifest).expect("serialized manifest"),
            raw
        );
        assert_eq!(
            b.command_policy,
            openharness_tools::CommandPolicy::for_profile(&p.name)
        );
        assert_eq!(
            fs::read_dir(dir).expect("bundle").count(),
            b.manifest.files.len() + 1
        );
    }
}
