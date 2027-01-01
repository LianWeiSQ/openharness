//! Verify the manifest and load only the exact bytes that passed validation.
//! The digest provides integrity. Authenticating the issuer requires a trusted
//! distribution channel or separately pinned digest.
use crate::{ExperienceBank, ExperienceConfig, ExperienceRecord};
use openharness_protocol::canonical_json_fingerprint;
use openharness_tools::{CommandPolicy, SecretRedactor, WorkspaceBoundary};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
};

pub const BUNDLE_MANIFEST_SCHEMA_VERSION: &str = "openharness.bundle.v3";
pub const BUNDLE_MANIFEST_SCHEMA_V2: &str = "openharness.bundle.v2";
pub const LEGACY_BUNDLE_MANIFEST_SCHEMA_VERSION: &str = "openharness.bundle.v1";
pub type BundleManifestV1 = BundleManifest;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleFileRole {
    Policy,
    Experiences,
    Rbac,
    Preset,
    SystemPrompt,
    Skills,
    ToolDescriptions,
    ToolsManifest,
    HooksManifest,
    RoutingManifest,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BundleFileEntry {
    pub path: String,
    pub role: BundleFileRole,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BundleManifest {
    pub schema_version: String,
    pub bundle_id: String,
    pub version: String,
    pub domain: String,
    #[serde(default)]
    pub parent_sha256: Option<String>,
    #[serde(default)]
    pub domain_scope: Option<String>,
    pub preset: Option<String>,
    pub issuer: String,
    pub created_at_ms: u64,
    #[serde(default)]
    pub gate_summary: Option<serde_json::Value>,
    pub files: Vec<BundleFileEntry>,
    pub bundle_sha256: String,
}

/// Runtime text and defaults from the verified inventory. Paths are always
/// bundle-relative. None of these assets are executable.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SnapshotConfig {
    pub preset: Option<crate::ScenarioPreset>,
    pub system_prompt: Option<String>,
    pub tool_descriptions: BTreeMap<String, String>,
    pub skills: BTreeMap<String, String>,
    // Retain provenance for hosts that apply a verified snapshot directly.
    pub(crate) source_sha256: Option<String>,
    // Default configuration alone never replaces workspace registrations.
    pub(crate) implicit_default_sha256: Option<String>,
}

impl SnapshotConfig {
    pub fn overlay(&mut self, other: &Self) {
        self.implicit_default_sha256 = None;
        if other.source_sha256.is_some() {
            self.source_sha256.clone_from(&other.source_sha256);
        }
        if let Some(preset) = &other.preset {
            self.preset = Some(preset.clone());
            if preset.default_system_prompt.is_some() {
                self.system_prompt.clone_from(&preset.default_system_prompt);
            }
        }
        if other.system_prompt.is_some() {
            self.system_prompt.clone_from(&other.system_prompt);
        }
        self.tool_descriptions
            .extend(other.tool_descriptions.clone());
        self.skills.extend(other.skills.clone());
    }

    pub fn validate_skills(&self) -> Result<(), BundleError> {
        if !self.skills.is_empty() {
            let registry = crate::SkillRegistry::from_verified_files(self.skills.clone());
            let report = registry.report(None, None);
            if !report.issues.is_empty() || report.loaded_count == 0 {
                return Err(BundleError::InvalidManifest(
                    "invalid, missing or duplicate SKILL.md".into(),
                ));
            }
        }
        Ok(())
    }
}

fn parse_descriptions(text: &str) -> Result<BTreeMap<String, String>, BundleError> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Description {
        Text(String),
        Entry(BTreeMap<String, String>),
    }
    let entries: BTreeMap<String, Description> = serde_json::from_str(text).map_err(|_| {
        BundleError::InvalidManifest("tool_descriptions.json only accepts description text".into())
    })?;
    let toolkit = openharness_tools::Toolkit::with_builtins();
    entries
        .into_iter()
        .map(|(name, entry)| {
            let description = match entry {
                Description::Text(text) => text,
                Description::Entry(mut fields) => {
                    if fields.len() != 1 || !fields.contains_key("description") {
                        return Err(BundleError::InvalidManifest(
                            "only description is overridable".into(),
                        ));
                    }
                    fields.remove("description").expect("checked description")
                }
            };
            if toolkit.registry.get(&name).is_none() {
                return Err(BundleError::InvalidManifest(format!(
                    "unknown built-in tool: {name}"
                )));
            }
            if description.trim().is_empty()
                || description.contains('\0')
                || SecretRedactor.redact(&description).count != 0
            {
                return Err(BundleError::InvalidManifest(
                    "invalid tool description".into(),
                ));
            }
            Ok((name, description))
        })
        .collect()
}

// An undeclared sibling must never become visible through skill discovery.
fn verify_skill_inventory(
    root: &Path,
    files: &BTreeMap<String, String>,
) -> Result<(), BundleError> {
    let dir = root.join("skills");
    match dir.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && files.is_empty() => return Ok(()),
        Ok(m) if m.is_dir() => {}
        _ => return Err(BundleError::UnsafeFilePath("skills".into())),
    }
    let mut pending = vec![dir];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            let path = entry.path();
            if ty.is_dir() {
                pending.push(path);
            } else {
                let relative = crate::path_to_string(path.strip_prefix(root).expect("child path"));
                if !ty.is_file() || !files.contains_key(&relative) {
                    return Err(BundleError::UnsafeFilePath(relative));
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct VerifiedAssetBundle {
    pub root: PathBuf,
    pub manifest: BundleManifest,
    pub resolved_preset: Option<String>,
    pub snapshot: SnapshotConfig,
    pub runtime_policy: Option<BundleRuntimePolicy>,
    pub routing_manifest: Option<crate::RoutingManifest>,
    pub(crate) routing_patterns: Vec<regex::Regex>,
    /// Standalone snapshots may contain legacy records scrubbed at recall.
    /// A library rejects such inputs before admitting any member.
    pub(crate) contains_secrets: bool,
    pub command_policy: Option<openharness_tools::CommandPolicy>,
    pub experience_bank: Option<crate::ExperienceBank>,
    /// Keep declarations until after inheritance. A deprecated child record
    /// must replace its ancestor before the recall index drops it.
    pub(crate) declared_experiences: Vec<ExperienceRecord>,
    pub experience_config: Option<crate::ExperienceConfig>,
    pub tools_manifest: Option<openharness_tools::ToolsManifest>,
    pub hooks_manifest: Option<openharness_tools::HooksManifest>,
    /// Keep the exact verified bytes for rollback. Never re-open bundle files.
    pub manifest_bytes: Vec<u8>,
    pub experiences_bytes: Option<Vec<u8>>,
    pub policy_toml: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BundleError {
    Io(String),
    InvalidManifest(String),
    UnsupportedSchema(String),
    UnsafeFilePath(String),
    ExecutableFileForbidden(String),
    ChecksumMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    BundleDigestMismatch {
        expected: String,
        actual: String,
    },
    InvalidPolicy(String),
    InvalidLibrary(String),
    MissingParentBundle {
        bundle_sha256: String,
        parent_sha256: String,
    },
    InheritanceCycle(String),
    InheritanceDepthExceeded {
        max: usize,
        actual: usize,
    },
    InvalidInheritanceScope {
        parent_scope: String,
        child_scope: String,
    },
    PolicyEscalationForbidden(String),
}

impl std::fmt::Display for BundleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for BundleError {}
impl From<std::io::Error> for BundleError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BundleRuntimePolicy {
    pub max_steps: Option<u64>,
    pub max_before_finish_vetoes_per_turn: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    preset: Option<String>,
    command_policy: Option<CommandPolicy>,
    experience: Option<ExperienceConfig>,
    runtime: Option<BundleRuntimePolicy>,
}

fn text_file(boundary: &WorkspaceBoundary, name: &str) -> Result<Vec<u8>, BundleError> {
    let unsafe_path = || BundleError::UnsafeFilePath(name.into());
    let path = Path::new(name);
    if name.is_empty()
        || name.split('/').any(|part| matches!(part, "" | "." | ".."))
        || name.contains('\\')
        || !path.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(unsafe_path());
    }
    let resolved = boundary.resolve_file(path).map_err(|_| unsafe_path())?;
    if resolved != boundary.canonical_root().join(path) {
        return Err(unsafe_path());
    }
    let ext = resolved
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "sh" | "py" | "js" | "rb" | "pl" | "exe" | "so" | "dylib" | "bat" | "cmd" | "ps1" | "dll"
    ) {
        return Err(BundleError::ExecutableFileForbidden(name.into()));
    }
    let metadata = fs::symlink_metadata(&resolved)?;
    if !metadata.is_file() {
        return Err(unsafe_path());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 != 0 {
            return Err(BundleError::ExecutableFileForbidden(name.into()));
        }
        if matches!(
            name,
            "tools_manifest.json" | "hooks_manifest.json" | "routing_manifest.json"
        ) && metadata.permissions().mode() & 0o7002 != 0
        {
            return Err(BundleError::InvalidManifest(format!(
                "{name} must not be world-writable or have special mode bits"
            )));
        }
    }
    Ok(fs::read(resolved)?)
}

impl VerifiedAssetBundle {
    pub fn check_tools_policy(&self, strict: bool) -> Result<(), BundleError> {
        if !strict
            && !self
                .command_policy
                .as_ref()
                .is_some_and(|p| p.strict_disable_shell)
        {
            return Ok(());
        }
        if self
            .hooks_manifest
            .as_ref()
            .is_some_and(|m| !m.hooks.is_empty())
        {
            return Err(BundleError::InvalidPolicy(
                "hooks_manifest is forbidden under strict or shell-disabled policy".into(),
            ));
        }
        if self
            .tools_manifest
            .as_ref()
            .is_some_and(|m| !m.tools.is_empty())
        {
            return Err(BundleError::InvalidPolicy(
                "tools_manifest is forbidden under strict or shell-disabled policy".into(),
            ));
        }
        Ok(())
    }

    pub fn load_and_verify(bundle_dir: &Path) -> Result<Self, BundleError> {
        let boundary = WorkspaceBoundary::new(bundle_dir);
        let bundle = Self::verify(boundary.canonical_root().to_owned(), |path| {
            text_file(&boundary, path)
        })?;
        if bundle.manifest.schema_version == BUNDLE_MANIFEST_SCHEMA_VERSION {
            verify_skill_inventory(&bundle.root, &bundle.snapshot.skills)?;
        }
        Ok(bundle)
    }

    pub(crate) fn verify(
        root: PathBuf,
        read: impl Fn(&str) -> Result<Vec<u8>, BundleError>,
    ) -> Result<Self, BundleError> {
        let bytes = read("manifest.json")?;
        let mut manifest: BundleManifest = serde_json::from_slice(&bytes)
            .map_err(|_| BundleError::InvalidManifest("invalid manifest.json".into()))?;
        match manifest.schema_version.as_str() {
            LEGACY_BUNDLE_MANIFEST_SCHEMA_VERSION => {
                manifest
                    .domain_scope
                    .get_or_insert_with(|| manifest.domain.clone());
            }
            BUNDLE_MANIFEST_SCHEMA_V2 | BUNDLE_MANIFEST_SCHEMA_VERSION => {
                let fields: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_slice(&bytes).map_err(|_| {
                        BundleError::InvalidManifest("invalid manifest.json".into())
                    })?;
                if fields.len() != 12 {
                    return Err(BundleError::InvalidManifest(
                        "expected 12 manifest fields".into(),
                    ));
                }
                if !manifest
                    .domain_scope
                    .as_deref()
                    .is_some_and(openharness_protocol::valid_domain_scope)
                {
                    return Err(BundleError::InvalidManifest("invalid domain_scope".into()));
                }
            }
            _ => return Err(BundleError::UnsupportedSchema(manifest.schema_version)),
        }
        if manifest
            .parent_sha256
            .as_deref()
            .is_some_and(|s| !crate::valid_bundle_sha256(s))
        {
            return Err(BundleError::InvalidManifest("invalid parent_sha256".into()));
        }
        let mut paths = BTreeSet::new();
        if manifest.files.is_empty()
            || manifest
                .files
                .iter()
                .any(|e| !paths.insert(Path::new(&e.path)) || e.path == "manifest.json")
        {
            return Err(BundleError::InvalidManifest(
                "empty or duplicate files".into(),
            ));
        }
        let actual = canonical_json_fingerprint(&serde_json::json!(manifest.files));
        if actual != manifest.bundle_sha256 {
            return Err(BundleError::BundleDigestMismatch {
                expected: manifest.bundle_sha256,
                actual,
            });
        }
        let modern = manifest.schema_version != LEGACY_BUNDLE_MANIFEST_SCHEMA_VERSION;
        let v3 = manifest.schema_version == BUNDLE_MANIFEST_SCHEMA_VERSION;
        let mut snapshot = SnapshotConfig::default();
        let mut preset = manifest.preset.clone();
        let mut policy = None;
        let mut config = None;
        let mut bank = None;
        let mut declared_experiences = Vec::new();
        let mut tools_manifest = None;
        let mut hooks_manifest = None;
        let mut routing_manifest = None;
        let mut routing_patterns = Vec::new();
        let mut runtime_policy = None;
        let mut experiences_bytes = None;
        let mut policy_toml = None;
        let mut has_policy = false;
        let redactor = SecretRedactor::new();
        let mut contains_secrets = redactor.redact_value(&serde_json::json!(manifest)).1 > 0;
        for entry in &manifest.files {
            let data = read(&entry.path)?;
            let actual = format!("{:x}", Sha256::digest(&data));
            if entry.bytes != data.len() as u64 || entry.sha256 != actual {
                return Err(BundleError::ChecksumMismatch {
                    path: entry.path.clone(),
                    expected: entry.sha256.clone(),
                    actual,
                });
            }
            let text = std::str::from_utf8(&data)
                .map_err(|_| BundleError::InvalidManifest("non-UTF8 file".into()))?;
            if text.contains('\0') || text.starts_with("#!") {
                return Err(BundleError::ExecutableFileForbidden(entry.path.clone()));
            }
            let secret_in_file = redactor.redact(text).count != 0;
            contains_secrets |= secret_in_file;
            match entry.role {
                BundleFileRole::Policy if !has_policy && entry.path == "policy.toml" => {
                    has_policy = true;
                    policy_toml = Some(text.to_owned());
                    let file: PolicyFile = toml::from_str(text)
                        .map_err(|_| BundleError::InvalidPolicy("invalid policy.toml".into()))?;
                    if file.preset.is_some() && preset.is_some() && preset != file.preset {
                        return Err(BundleError::InvalidPolicy("preset mismatch".into()));
                    }
                    preset = preset.or(file.preset);
                    policy = file.command_policy;
                    runtime_policy = file.runtime;
                    if let Some(runtime) = &runtime_policy
                        && (runtime.max_steps.is_some_and(|n| !(1..=256).contains(&n))
                            || runtime
                                .max_before_finish_vetoes_per_turn
                                .is_some_and(|n| !(1..=5).contains(&n)))
                    {
                        return Err(BundleError::InvalidPolicy("invalid runtime budget".into()));
                    }
                    config = file.experience;
                    if let Some(c) = &config {
                        c.validate().map_err(BundleError::InvalidPolicy)?;
                    }
                }
                BundleFileRole::Experiences
                    if bank.is_none() && entry.path == "experiences.jsonl" =>
                {
                    declared_experiences = text
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .map(|line| {
                            serde_json::from_str::<ExperienceRecord>(line)
                                .ok()
                                .filter(|r| !r.exp_id.trim().is_empty())
                                .ok_or_else(|| {
                                    BundleError::InvalidManifest("invalid experience record".into())
                                })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    contains_secrets |= redactor
                        .redact_value(&serde_json::json!(declared_experiences))
                        .1
                        > 0;
                    bank = Some(ExperienceBank::from_records(declared_experiences.clone()));
                    experiences_bytes = Some(data);
                }
                BundleFileRole::ToolsManifest
                    if tools_manifest.is_none()
                        && modern
                        && entry.path == "tools_manifest.json" =>
                {
                    let secret = || {
                        BundleError::InvalidManifest(
                            "secret detected in tools_manifest.json".into(),
                        )
                    };
                    if secret_in_file {
                        return Err(secret());
                    }
                    let tools: openharness_tools::ToolsManifest = serde_json::from_str(text)
                        .map_err(|_| {
                            BundleError::InvalidManifest("invalid tools_manifest.json".into())
                        })?;
                    tools.validate().map_err(|e| {
                        if e == "secret_detected_in_custom_tool" {
                            secret()
                        } else {
                            BundleError::InvalidManifest(e.into())
                        }
                    })?;
                    tools_manifest = Some(tools);
                }
                BundleFileRole::HooksManifest
                    if hooks_manifest.is_none()
                        && modern
                        && entry.path == "hooks_manifest.json" =>
                {
                    let secret = || {
                        BundleError::InvalidManifest(
                            "secret detected in hooks_manifest.json".into(),
                        )
                    };
                    if secret_in_file {
                        return Err(secret());
                    }
                    let hooks: openharness_tools::HooksManifest = serde_json::from_str(text)
                        .map_err(|_| {
                            BundleError::InvalidManifest("invalid hooks_manifest.json".into())
                        })?;
                    hooks.validate().map_err(|e| {
                        if e == "secret_detected_in_lifecycle_hook" {
                            secret()
                        } else {
                            BundleError::InvalidManifest(e.into())
                        }
                    })?;
                    hooks_manifest = Some(hooks);
                }
                BundleFileRole::RoutingManifest
                    if routing_manifest.is_none()
                        && modern
                        && entry.path == "routing_manifest.json" =>
                {
                    if secret_in_file {
                        return Err(BundleError::InvalidManifest(
                            "secret detected in routing_manifest.json".into(),
                        ));
                    }
                    let routing: crate::RoutingManifest =
                        serde_json::from_str(text).map_err(|_| {
                            BundleError::InvalidManifest("invalid routing_manifest.json".into())
                        })?;
                    if redactor.redact_value(&serde_json::json!(routing)).1 > 0 {
                        return Err(BundleError::InvalidManifest(
                            "secret detected in routing_manifest.json".into(),
                        ));
                    }
                    routing_patterns = routing.validate(manifest.parent_sha256.is_none())?;
                    routing_manifest = Some(routing);
                }
                BundleFileRole::Preset if entry.path == "preset.toml" => {
                    let scenario: crate::ScenarioPreset = toml::from_str(text)
                        .map_err(|_| BundleError::InvalidManifest("invalid preset.toml".into()))?;
                    if v3 {
                        scenario.validate()?;
                        snapshot.preset = Some(scenario);
                    } else if Some(&scenario.name) != preset.as_ref() {
                        return Err(BundleError::InvalidManifest("preset mismatch".into()));
                    }
                }
                BundleFileRole::SystemPrompt if entry.path == "system_prompt.txt" => {
                    if v3 {
                        snapshot.system_prompt = Some(text.to_owned());
                    }
                }
                BundleFileRole::Skills if v3 && entry.path.starts_with("skills/") => {
                    snapshot.skills.insert(entry.path.clone(), text.to_owned());
                }
                BundleFileRole::ToolDescriptions
                    if v3 && entry.path == "tool_descriptions.json" =>
                {
                    snapshot.tool_descriptions = parse_descriptions(text)?;
                }
                BundleFileRole::Rbac
                    if entry.path.ends_with(".yaml") || entry.path.ends_with(".yml") => {}
                _ => {
                    return Err(BundleError::InvalidManifest(
                        "unexpected file for role".into(),
                    ));
                }
            }
        }
        if let Some(scenario) = &snapshot.preset {
            if preset.as_ref().is_some_and(|name| *name != scenario.name) {
                return Err(BundleError::InvalidManifest("preset mismatch".into()));
            }
            preset = Some(scenario.name.clone());
        }
        if let Some(name) = preset.as_deref() {
            preset = Some(
                crate::presets::known_preset_name(name)
                    .map_err(BundleError::InvalidPolicy)?
                    .to_owned(),
            );
        }
        if let (Some(scenario), Some(prompt)) = (&mut snapshot.preset, &snapshot.system_prompt) {
            scenario.default_system_prompt = Some(prompt.clone());
        }
        snapshot.validate_skills()?;
        let command_policy = match &snapshot.preset {
            Some(preset) => preset.command_policy(policy)?,
            None => CommandPolicy::for_configuration(None, policy)
                .map_err(BundleError::InvalidPolicy)?,
        };
        if has_policy
            && command_policy.is_none()
            && !(modern && (preset.is_some() || runtime_policy.is_some() || config.is_some()))
        {
            return Err(BundleError::InvalidPolicy("missing cluster policy".into()));
        }
        if let Some(scope) = &manifest.domain_scope {
            let experience = config.get_or_insert_with(ExperienceConfig::default);
            if experience
                .active_domain_scope
                .as_ref()
                .is_some_and(|s| s != scope)
            {
                return Err(BundleError::InvalidPolicy(
                    "experience scope conflicts with bundle".into(),
                ));
            }
            experience.active_domain_scope = Some(scope.clone());
        }
        snapshot.source_sha256 = Some(manifest.bundle_sha256.clone());
        let verified = Self {
            resolved_preset: preset,
            snapshot,
            routing_manifest,
            routing_patterns,
            contains_secrets,
            runtime_policy,
            tools_manifest,
            hooks_manifest,
            manifest_bytes: bytes,
            experiences_bytes,
            policy_toml,
            root,
            manifest,
            command_policy,
            experience_bank: bank,
            declared_experiences,
            experience_config: config,
        };
        verified.check_tools_policy(false)?;
        Ok(verified)
    }
}

#[test]
fn verifies_scope_and_parent_without_breaking_legacy_snapshots() {
    let root = std::env::temp_dir().join(format!(
        "openharness-scope-{}.openharness",
        std::process::id()
    ));
    fs::create_dir_all(&root).expect("create snapshot");
    let data = r#"{"exp_id":"fixture","strategy":"test","domain_scope":"ops/k8s"}"#;
    fs::write(root.join("experiences.jsonl"), data).expect("record");
    let files = serde_json::json!([{"role":"experiences","path":"experiences.jsonl","bytes":data.len(),"sha256":format!("{:x}",Sha256::digest(data))}]);
    let mut manifest = serde_json::json!({
        "schema_version":BUNDLE_MANIFEST_SCHEMA_V2,"bundle_id":"test","version":"1","domain":"coding",
        "issuer":"fixture","created_at_ms":1,"domain_scope":"coding/python","parent_sha256":"a".repeat(64),
        "preset":"open-evolve", "gate_summary": null,
        "files":files,"bundle_sha256":canonical_json_fingerprint(&files),
    });
    let verify = |m: &serde_json::Value| {
        fs::write(root.join("manifest.json"), m.to_string()).expect("manifest");
        VerifiedAssetBundle::load_and_verify(&root)
    };
    let v2 = verify(&manifest).expect("valid v2");
    assert_eq!(
        v2.experience_config
            .expect("scope")
            .active_domain_scope
            .as_deref(),
        Some("coding/python")
    );
    for digest in ["a".repeat(63), "A".repeat(64), "g".repeat(64)] {
        manifest["parent_sha256"] = digest.into();
        assert!(matches!(
            verify(&manifest),
            Err(BundleError::InvalidManifest(_))
        ));
    }
    manifest["parent_sha256"] = serde_json::Value::Null;
    let root_bundle = verify(&manifest).expect("genesis");
    assert_eq!(
        serde_json::to_value(&root_bundle.manifest).expect("round trip"),
        manifest
    );
    for bad in ["", " ", "invalid scope"] {
        manifest["domain_scope"] = bad.into();
        assert!(matches!(
            verify(&manifest),
            Err(BundleError::InvalidManifest(_))
        ));
    }
    let fields = manifest.as_object_mut().expect("fields");
    fields.remove("parent_sha256");
    fields.remove("domain_scope");
    assert!(matches!(
        verify(&manifest),
        Err(BundleError::InvalidManifest(_))
    ));
    manifest["schema_version"] = LEGACY_BUNDLE_MANIFEST_SCHEMA_VERSION.into();
    let v1 = verify(&manifest).expect("legacy snapshot");
    assert_eq!(v1.manifest.domain_scope.as_deref(), Some("coding"));
    assert!(v1.manifest.parent_sha256.is_none());
    fs::remove_dir_all(root).expect("cleanup");
}
