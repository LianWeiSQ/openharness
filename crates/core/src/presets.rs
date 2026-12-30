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

const OPEN_EVOLVE_SYSTEM_PROMPT: &str = "\
Explore the workspace and verify assumptions with local evidence. Prefer focused changes and run relevant local checks. Keep credentials private and never push to a remote.

For one-off calculations or probes, prefer inline stdin/heredocs (such as `python3 - <<'PY'`) instead of creating temporary files; if a scratch file or subdirectory is needed, keep it under a relative path inside the workspace (never `/tmp`) and remove it before finishing. Use `timeout_sec` when a bash command legitimately needs longer than the 30s default. When a local checker already validates concrete target values, persist the verified deliverable directly rather than searching for closed-form generalizations unless requested. Once local verification confirms the deliverable passes all required checks, stop immediately and report concisely—do not run extra follow-up analysis or redundant re-checks. Only run git status --short and git diff --stat when .git exists; otherwise stop as soon as the task verifier passes. Preserve the user's work, restore only changes you introduced, and report verification results concisely.";

const CODING_SANDBOX_SYSTEM_PROMPT: &str = "\
Work inside the isolated coding workspace. Gather context with parallel read-only calls where possible. Make small, focused incremental edits, one function or hunk at a time. Use `timeout_sec` for bash commands that legitimately need longer than the 30s default. Verify the fix with focused tests such as `pytest -k 'pattern'`.

For reproduction or debug scripts, prefer `python3 -c` or a heredoc (`python3 - <<'PY'`) instead of writing to `/tmp`; if you create a scratch file inside a relative workspace subdirectory, remove it before finishing. Once local checks confirm a valid fix or deliverable, persist it immediately and conclude once focused verification passes without extra exploratory searches. Unless asked to add or change tests, restore your own temporary changes to test files. Preserve pre-existing user changes. Before answering, check `git status --short` and `git diff --stat` when `.git` exists; otherwise inspect the target deliverable files directly. Leave only the requested changes and report what you verified.";

pub static PRESETS: LazyLock<Vec<ScenarioPreset>> = LazyLock::new(|| {
    fn parse(source: &str, prompt: Option<&str>) -> ScenarioPreset {
        let mut p: ScenarioPreset = toml::from_str(source).expect("embedded preset");
        p.default_system_prompt = prompt.map(str::to_owned);
        p
    }
    vec![
        parse(
            include_str!("../../../bundles/open-evolve/preset.toml"),
            Some(OPEN_EVOLVE_SYSTEM_PROMPT),
        ),
        parse(
            include_str!("../../../bundles/repo-doctor/preset.toml"),
            None,
        ),
        parse(
            include_str!("../../../bundles/guarded-fix/preset.toml"),
            None,
        ),
        parse(
            include_str!("../../../bundles/log-triage/preset.toml"),
            None,
        ),
        parse(
            include_str!("../../../bundles/k8s-triage/preset.toml"),
            None,
        ),
        parse(
            include_str!("../../../bundles/gpu-doctor/preset.toml"),
            None,
        ),
        parse(
            include_str!("../../../bundles/airgap-diag/preset.toml"),
            None,
        ),
        parse(
            include_str!("../../../bundles/coding-sandbox/preset.toml"),
            Some(CODING_SANDBOX_SYSTEM_PROMPT),
        ),
    ]
});

pub fn builtin_presets() -> &'static [ScenarioPreset] {
    PRESETS.as_slice()
}

pub(crate) fn canonical_preset_name(name: &str) -> &str {
    match name {
        "open_evolve" | "default" => "open-evolve",
        "coding_sandbox" | "swe-bench" | "swe_bench" => "coding-sandbox",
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
        self.preset = Some(preset.name.clone());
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
        if self.system_prompt.is_none() {
            self.system_prompt = preset.default_system_prompt.clone();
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
        "default",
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
    for name in [
        "repo-doctor",
        "guarded-fix",
        "log-triage",
        "k8s-triage",
        "gpu-doctor",
        "airgap-diag",
    ] {
        turn.apply_preset(name).expect("preset");
        assert_eq!(turn.effective_tool_surface(), Full);
    }
}

#[test]
fn builtin_manifests_verify_all_files() {
    use crate::{BUNDLE_MANIFEST_SCHEMA_VERSION, VerifiedAssetBundle};
    use std::{fs, path::Path};
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bundles");
    let presets = builtin_presets();
    assert_eq!(presets.len(), 8);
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
