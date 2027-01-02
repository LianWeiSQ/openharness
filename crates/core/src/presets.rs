//! Shared scenario defaults. Explicit session and turn options are applied last.
use crate::{
    BundleError, SnapshotConfig, TaskComplexity, ToolSurface, TurnConfig, VerifiedAssetBundle,
};
use openharness_protocol::{
    PermissionAction, PermissionManager, PermissionRuleset, permission_rule,
};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::LazyLock};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ScenarioPreset {
    pub name: String,
    pub description: String,
    pub permission_ruleset: String,
    pub tool_surface: Option<ToolSurface>,
    pub complexity: TaskComplexity,
    pub max_steps: u64,
    pub context_token_budget: u64,
    pub fold_max_bytes: usize,
    pub fold_max_lines: usize,
    pub command_policy_profile: Option<String>,
    pub strict_disable_shell: bool,
    pub remaining_step_warn_threshold: Option<u64>,
    pub repeat_call_threshold: usize,
    pub inspection_loop_threshold: usize,
    pub max_output_tokens: Option<u64>,
    pub compaction_high_watermark_tokens: Option<u64>,
    pub compaction_low_watermark_tokens: Option<u64>,
    pub default_system_prompt: Option<String>,
    pub check_git_hygiene: bool,
}

impl ScenarioPreset {
    pub(crate) fn command_policy(
        &self,
        mut configured: Option<openharness_tools::CommandPolicy>,
    ) -> Result<Option<openharness_tools::CommandPolicy>, BundleError> {
        use openharness_tools::CommandPolicy;
        if self.strict_disable_shell {
            if configured
                .as_ref()
                .is_some_and(|p| !p.enabled || !p.strict_disable_shell)
            {
                return Err(BundleError::InvalidPolicy("preset disables shell".into()));
            }
            if self.command_policy_profile.is_none() {
                configured.get_or_insert_with(CommandPolicy::default);
            }
        }
        CommandPolicy::for_configuration(self.command_policy_profile.as_deref(), configured)
            .map_err(BundleError::InvalidPolicy)
    }

    pub(crate) fn validate(&self) -> Result<(), BundleError> {
        let invalid =
            |field: &str| BundleError::InvalidPolicy(format!("invalid preset.toml {field}"));
        let permission =
            parse_ruleset(&self.permission_ruleset).ok_or_else(|| invalid("permission_ruleset"))?;
        // A preset name must never silently acquire more authority than advertised.
        if (self.name != "sandbox" && permission == PermissionRuleset::Full)
            || (self.name == "repo-doctor" && permission == PermissionRuleset::PlanOnly)
            || !BUILTINS.iter().any(|(name, _)| *name == self.name)
        {
            return Err(invalid("name or permission_ruleset"));
        }
        let high = self
            .compaction_high_watermark_tokens
            .unwrap_or(self.context_token_budget);
        if self.max_steps == 0
            || self.fold_max_bytes == 0
            || self.fold_max_lines == 0
            || self.max_output_tokens == Some(0)
            || high == 0
            || high > self.context_token_budget
            || self
                .compaction_low_watermark_tokens
                .is_some_and(|low| low == 0 || low > high)
        {
            return Err(invalid("budget or watermarks"));
        }
        if self
            .command_policy_profile
            .as_deref()
            .is_some_and(|name| openharness_tools::CommandPolicy::for_profile(name).is_none())
        {
            return Err(invalid("command_policy_profile"));
        }
        Ok(())
    }
}

type EmbeddedFiles = &'static [(&'static str, &'static str)];

macro_rules! snapshot {
    ($name:literal) => {
        (
            $name,
            &[
                (
                    "manifest.json",
                    include_str!(concat!("../../../bundles/", $name, "/manifest.json")),
                ),
                (
                    "preset.toml",
                    include_str!(concat!("../../../bundles/", $name, "/preset.toml")),
                ),
                (
                    "policy.toml",
                    include_str!(concat!("../../../bundles/", $name, "/policy.toml")),
                ),
                (
                    "system_prompt.txt",
                    include_str!(concat!("../../../bundles/", $name, "/system_prompt.txt")),
                ),
            ],
        )
    };
}

const BUILTINS: [(&str, EmbeddedFiles); 3] = [
    snapshot!("guarded-fix"),
    snapshot!("repo-doctor"),
    snapshot!("sandbox"),
];

fn embedded_bundle(files: EmbeddedFiles) -> Result<VerifiedAssetBundle, BundleError> {
    VerifiedAssetBundle::verify(Default::default(), |path| {
        files
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, data)| data.as_bytes().to_vec())
            .ok_or_else(|| BundleError::UnsafeFilePath(path.into()))
    })
}

fn load_default(name: &str, files: EmbeddedFiles) -> Result<VerifiedAssetBundle, String> {
    let dir = Path::new("bundles").join(name);
    let mut bundle = match dir.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => embedded_bundle(files),
        Ok(m) if m.is_dir() && !Path::new("bundles").is_symlink() => {
            VerifiedAssetBundle::load_and_verify(&dir)
        }
        _ => return Err(format!("invalid default bundle directory for {name}")),
    }
    .map_err(|e| format!("default bundle verification failed: {e}"))?;
    if bundle.snapshot.preset.as_ref().map(|p| p.name.as_str()) != Some(name)
        || bundle.snapshot.system_prompt.is_none()
        || bundle.policy_toml.is_none()
    {
        return Err(format!("incomplete default bundle for {name}"));
    }
    bundle.snapshot.implicit_default_sha256 = Some(bundle.manifest.bundle_sha256.clone());
    Ok(bundle)
}

// Keep a process-local, immutable generation, just like a pinned --bundle.
static DEFAULTS: LazyLock<[Result<VerifiedAssetBundle, String>; 3]> =
    LazyLock::new(|| BUILTINS.map(|(name, files)| load_default(name, files)));

pub(crate) fn known_preset_name(name: &str) -> Result<&'static str, String> {
    let name = canonical_preset_name(name);
    BUILTINS
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(key, _)| *key)
        .ok_or_else(|| format!("unknown preset `{name}` (see built-in scenario presets)"))
}

pub fn default_bundle(name: &str) -> Result<&'static VerifiedAssetBundle, String> {
    let name = known_preset_name(name)?;
    let index = BUILTINS
        .iter()
        .position(|(key, _)| *key == name)
        .expect("known preset");
    DEFAULTS[index].as_ref().map_err(Clone::clone)
}

pub static PRESETS: LazyLock<Vec<ScenarioPreset>> = LazyLock::new(|| {
    DEFAULTS
        .iter()
        .filter_map(|b| b.as_ref().ok()?.snapshot.preset.clone())
        .collect()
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
    Ok(default_bundle(name)?
        .snapshot
        .preset
        .as_ref()
        .expect("validated default"))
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
        let bundle = default_bundle(name)?;
        let explicit_prompt = self.system_prompt.clone().filter(|prompt| {
            self.preset
                .as_deref()
                .and_then(|name| scenario_preset(name).ok())
                .is_none_or(|previous| previous.default_system_prompt.as_ref() != Some(prompt))
        });
        self.apply_snapshot(&bundle.snapshot)?;
        self.command_policy.clone_from(&bundle.command_policy);
        if explicit_prompt.is_some() {
            self.system_prompt = explicit_prompt;
        }
        Ok(())
    }

    pub fn apply_snapshot(&mut self, snapshot: &SnapshotConfig) -> Result<(), String> {
        if let Some(preset) = &snapshot.preset {
            self.apply_scenario(preset)?;
        }
        if snapshot.system_prompt.is_some() {
            self.system_prompt.clone_from(&snapshot.system_prompt);
        }
        self.implicit_default_sha256
            .clone_from(&snapshot.implicit_default_sha256);
        self.snapshot_sha256.clone_from(&snapshot.source_sha256);
        self.tool_descriptions
            .clone_from(&snapshot.tool_descriptions);
        self.skill_files.clone_from(&snapshot.skills);
        let mut skills = crate::SkillRegistry::from_verified_files(snapshot.skills.clone()).all();
        for skill in &mut skills {
            if !crate::skill_info_model_invocable(skill) {
                self.skill_files.remove(&skill.location);
            }
            skill.location.insert_str(0, "bundle://");
        }
        self.skill_catalog = crate::render_skill_catalog(
            &skills,
            "Use read with the exact bundle:// location as file_path to load a skill that matches the task.",
        );
        Ok(())
    }

    fn apply_scenario(&mut self, preset: &ScenarioPreset) -> Result<(), String> {
        self.preset = Some(preset.name.clone());
        self.system_prompt.clone_from(&preset.default_system_prompt);
        self.permission_ruleset =
            parse_ruleset(&preset.permission_ruleset).ok_or("invalid permission_ruleset")?;
        self.strict = self.permission_ruleset != PermissionRuleset::Full;
        self.command_policy = preset.command_policy(None).map_err(|e| e.to_string())?;
        self.preset_tool_surface = preset.tool_surface;
        self.guard.remaining_step_warn_threshold = preset
            .remaining_step_warn_threshold
            .unwrap_or(crate::DEFAULT_REMAINING_STEP_WARN_THRESHOLD);
        self.guard.complexity = preset.complexity;
        self.guard.explicit_max_steps = Some(preset.max_steps);
        self.guard.repeat_call_threshold = preset.repeat_call_threshold;
        self.fold.max_bytes = preset.fold_max_bytes;
        self.fold.max_lines = preset.fold_max_lines;
        self.context_token_budget = Some(preset.context_token_budget);
        self.guard.inspection_loop_threshold = preset.inspection_loop_threshold;
        self.generation.max_output_tokens = preset.max_output_tokens;
        self.compaction = None;
        self.set_context_budget(
            None,
            preset.compaction_high_watermark_tokens,
            preset.compaction_low_watermark_tokens,
        );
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

#[cfg(test)]
const DEFAULT_SYSTEM_PROMPT: &str = include_str!("../../../bundles/guarded-fix/system_prompt.txt");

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
        let b = VerifiedAssetBundle::load_and_verify(&dir).expect("valid disk bundle");
        let (_, files) = BUILTINS
            .iter()
            .find(|(name, _)| *name == p.name)
            .expect("known default");
        let embedded = embedded_bundle(files).expect("verified embedded bundle");
        for (name, bytes) in *files {
            assert_eq!(
                fs::read(dir.join(name)).expect("disk file"),
                bytes.as_bytes(),
                "{} / {name}",
                p.name
            );
        }
        assert_eq!(embedded.snapshot, b.snapshot);
        assert_eq!(embedded.snapshot.preset.as_ref(), Some(p));
        assert_eq!(b.snapshot.system_prompt, p.default_system_prompt);
        assert_eq!(embedded.manifest, b.manifest);
        assert_eq!(embedded.command_policy, b.command_policy);
        assert_eq!(embedded.experience_config, b.experience_config);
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
