//! Immutable verified bundle trees, bounded routing signals and session-local quarantine.
use crate::{
    BundleError, BundleRuntimePolicy, ExperienceBank, ExperienceConfig, PermissionRuleset,
    SnapshotConfig, ToolSurface, VerifiedAssetBundle, default_bundle, parse_ruleset,
};
use openharness_protocol::{
    BundleRouteReason, BundleRouteTrace, canonical_json_fingerprint, domain_scope_allows,
    is_scope_refinement, valid_domain_scope,
};
use openharness_tools::{
    CommandPolicy, CommandTier, HooksManifest, PolicyNarrowingOverride, ToolsManifest,
    WorkspaceBoundary,
};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub const ROUTING_MANIFEST_SCHEMA_VERSION: &str = "openharness.routing_manifest.v1";
pub const MAX_INHERITANCE_DEPTH: usize = 8;
pub const MAX_BUNDLES_PER_LIBRARY: usize = 64;
pub const MAX_WORKSPACE_PROBES_PER_BUNDLE: usize = 16;
pub const MAX_PROBE_READ_BYTES: usize = 16 * 1024;
pub const MAX_ROUTING_KEYWORDS: usize = 32;
pub const MAX_ROUTING_REGEX_PATTERNS: usize = 8;
pub const MAX_ROUTING_REGEX_LEN: usize = 128;
pub const MAX_ROUTING_TOMBSTONES: usize = 32;
pub const DEFAULT_ROUTING_PRIORITY: u32 = 100;
pub const MAX_ROUTING_PRIORITY: u32 = 1000;
pub const DEFAULT_ROUTING_MIN_SCORE: f64 = 1.0;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceProbeKind {
    FileExists,
    DirExists,
    FileContains,
    JsonKeyEquals,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceProbe {
    pub path: String,
    pub kind: WorkspaceProbeKind,
    #[serde(default)]
    pub substring: Option<String>,
    #[serde(default)]
    pub json_key: Option<String>,
    #[serde(default)]
    pub expected: Option<serde_json::Value>,
    #[serde(default = "default_probe_weight")]
    pub weight: f64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PromptSignals {
    pub domain_scope_hints: Vec<String>,
    pub any_keywords: Vec<String>,
    pub all_keywords: Vec<String>,
    pub exclude_keywords: Vec<String>,
    pub regex_patterns: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingManifest {
    pub schema_version: String,
    #[serde(default = "default_true")]
    pub inherit_from_parent: bool,
    #[serde(default = "default_routing_priority")]
    pub priority: u32,
    #[serde(default = "default_routing_min_score")]
    pub min_score: f64,
    #[serde(default)]
    pub disabled_inherited_tools: Vec<String>,
    #[serde(default)]
    pub disabled_inherited_hooks: Vec<String>,
    #[serde(default)]
    pub disabled_inherited_experiences: Vec<String>,
    #[serde(default)]
    pub prompt_signals: PromptSignals,
    #[serde(default)]
    pub workspace_probes: Vec<WorkspaceProbe>,
}

#[derive(Clone, Debug)]
pub struct EffectiveBundle {
    pub leaf: VerifiedAssetBundle,
    pub inheritance_chain_sha256s: Vec<String>,
    pub inheritance_chain_ids: Vec<String>,
    pub depth: usize,
    pub effective_sha256: String,
    pub domain_scope: String,
    pub preset: Option<String>,
    pub snapshot: SnapshotConfig,
    pub command_policy: Option<CommandPolicy>,
    pub runtime_policy: Option<BundleRuntimePolicy>,
    pub experience_config: ExperienceConfig,
    pub experience_bank: ExperienceBank,
    pub tools_manifest: Option<ToolsManifest>,
    pub hooks_manifest: Option<HooksManifest>,
    pub disabled_tool_names: Vec<String>,
    pub disabled_hook_names: Vec<String>,
}

fn default_true() -> bool {
    true
}
fn default_probe_weight() -> f64 {
    1.0
}
fn default_routing_priority() -> u32 {
    DEFAULT_ROUTING_PRIORITY
}
fn default_routing_min_score() -> f64 {
    DEFAULT_ROUTING_MIN_SCORE
}

fn valid_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && !value.contains('\0') && value.chars().count() <= max
}

impl WorkspaceProbe {
    fn valid(&self) -> bool {
        if !valid_text(&self.path, 128)
            || self.path.contains('\\')
            || self.path.split('/').count() > 4
            || self.path.split('/').any(|s| matches!(s, "" | ".." | "."))
            || !(0.1..=10.0).contains(&self.weight)
        {
            return false;
        }
        match self.kind {
            WorkspaceProbeKind::FileContains => {
                self.substring
                    .as_deref()
                    .is_some_and(|s| valid_text(s, 128))
                    && self.json_key.is_none()
                    && self.expected.is_none()
            }
            WorkspaceProbeKind::JsonKeyEquals => {
                self.json_key.as_deref().is_some_and(|s| valid_text(s, 64))
                    && self.substring.is_none()
                    && matches!(
                        self.expected,
                        Some(Value::String(_) | Value::Bool(_) | Value::Number(_))
                    )
            }
            _ => self.substring.is_none() && self.json_key.is_none() && self.expected.is_none(),
        }
    }

    // A denied path is indistinguishable from a miss, including for directory probes.
    fn matches(&self, boundary: &WorkspaceBoundary) -> bool {
        let Ok(path) = boundary.resolve_file(&self.path) else {
            return false;
        };
        let Ok(meta) = path.symlink_metadata() else {
            return false;
        };
        if self.kind == WorkspaceProbeKind::DirExists {
            return meta.is_dir();
        }
        if !meta.is_file() {
            return false;
        }
        if self.kind == WorkspaceProbeKind::FileExists {
            return true;
        }
        if self.kind == WorkspaceProbeKind::JsonKeyEquals
            && meta.len() > MAX_PROBE_READ_BYTES as u64
        {
            return false;
        }
        let Ok(file) = File::open(&path) else {
            return false;
        };
        // A rename between boundary resolution and open must not give a
        // signal about a different file, even if its size is within bounds.
        if !same_file(&file, &meta) || !boundary.resolve_file(&self.path).is_ok_and(|p| p == path) {
            return false;
        }
        let mut text = String::new();
        if file
            .take(MAX_PROBE_READ_BYTES as u64)
            .read_to_string(&mut text)
            .is_err()
        {
            return false;
        }
        match self.kind {
            WorkspaceProbeKind::FileContains => {
                self.substring.as_deref().is_some_and(|s| text.contains(s))
            }
            WorkspaceProbeKind::JsonKeyEquals => {
                serde_json::from_str::<serde_json::Map<String, Value>>(&text).is_ok_and(|obj| {
                    self.json_key.as_ref().and_then(|k| obj.get(k)) == self.expected.as_ref()
                })
            }
            _ => false,
        }
    }
}

impl RoutingManifest {
    pub(crate) fn validate(&self, root: bool) -> Result<Vec<Regex>, BundleError> {
        let invalid = || BundleError::InvalidManifest("invalid routing_manifest.json".into());
        let signals = &self.prompt_signals;
        if self.schema_version != ROUTING_MANIFEST_SCHEMA_VERSION
            || self.priority > MAX_ROUTING_PRIORITY
            || !((0.1..=100.0).contains(&self.min_score) || root && self.min_score == 0.0)
            || signals.domain_scope_hints.len() > 8
            || signals
                .domain_scope_hints
                .iter()
                .any(|s| !valid_domain_scope(s))
            || signals.any_keywords.len() > MAX_ROUTING_KEYWORDS
            || signals.all_keywords.len() > 16
            || signals.exclude_keywords.len() > 16
            || signals
                .any_keywords
                .iter()
                .chain(&signals.all_keywords)
                .chain(&signals.exclude_keywords)
                .any(|s| !valid_text(s, 128))
            || signals.regex_patterns.len() > MAX_ROUTING_REGEX_PATTERNS
            || self.workspace_probes.len() > MAX_WORKSPACE_PROBES_PER_BUNDLE
            || self.workspace_probes.iter().any(|probe| !probe.valid())
        {
            return Err(invalid());
        }
        for names in [
            &self.disabled_inherited_tools,
            &self.disabled_inherited_hooks,
            &self.disabled_inherited_experiences,
        ] {
            if names.len() > MAX_ROUTING_TOMBSTONES
                || names
                    .iter()
                    .any(|s| s.trim().is_empty() || s.contains('\0'))
            {
                return Err(invalid());
            }
        }
        signals
            .regex_patterns
            .iter()
            .map(|p| {
                if !valid_text(p, MAX_ROUTING_REGEX_LEN)
                    || ["(?=", "(?!", "(?<=", "(?<!"].iter().any(|s| p.contains(s))
                    || p.as_bytes()
                        .windows(2)
                        .any(|w| matches!(w, [b'\\', b'1'..=b'9']))
                {
                    return Err(invalid());
                }
                RegexBuilder::new(p)
                    .size_limit(64 * 1024)
                    .build()
                    .map_err(|_| invalid())
            })
            .collect()
    }

    fn score(
        &self,
        patterns: &[Regex],
        prompt_lc: &str,
        hint: Option<&str>,
        boundary: &WorkspaceBoundary,
    ) -> Option<i64> {
        let signals = &self.prompt_signals;
        let contains = |s: &String| prompt_lc.contains(&s.to_lowercase());
        if signals.exclude_keywords.iter().any(contains)
            || !signals.all_keywords.iter().all(contains)
        {
            return None;
        }
        let mut score = if hint.is_some_and(|h| {
            signals
                .domain_scope_hints
                .iter()
                .any(|s| is_scope_refinement(s, h))
        }) {
            3.0
        } else {
            0.0
        };
        if !signals.all_keywords.is_empty() {
            score += 2.0;
        }
        score += signals
            .any_keywords
            .iter()
            .map(|s| s.to_lowercase())
            .filter(|s| prompt_lc.contains(s))
            .collect::<BTreeSet<_>>()
            .len() as f64;
        score += 1.5 * patterns.iter().filter(|p| p.is_match(prompt_lc)).count() as f64;
        let probes = self
            .workspace_probes
            .iter()
            .filter(|probe| probe.matches(boundary))
            .map(|p| p.weight)
            .sum::<f64>();
        Some(((score + probes) * 1000.0).round() as i64)
    }
}

#[derive(Clone, Debug)]
pub struct BundleLibrary {
    root: PathBuf,
    base_sha: String,
    bundles: BTreeMap<String, EffectiveBundle>,
}

impl BundleLibrary {
    pub fn load_and_verify(dir: &Path, strict: bool) -> Result<Self, BundleError> {
        let invalid =
            || BundleError::InvalidLibrary("expected 1..=64 real bundle directories".into());
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(invalid());
        }
        let root = WorkspaceBoundary::new(dir).canonical_root().to_owned();
        let mut verified = BTreeMap::new();
        let mut ids = BTreeSet::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(invalid)?;
            if verified.len() >= MAX_BUNDLES_PER_LIBRARY
                || !entry.file_type()?.is_dir()
                || !(1..=64).contains(&name.len())
                || !name.as_bytes()[0].is_ascii_alphanumeric()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err(invalid());
            }
            let bundle = VerifiedAssetBundle::load_and_verify(&entry.path())?;
            if bundle.contains_secrets {
                return Err(BundleError::InvalidManifest(
                    "secret detected in library member".into(),
                ));
            }
            let m = &bundle.manifest;
            if bundle.root != entry.path()
                || !m.domain_scope.as_deref().is_some_and(valid_domain_scope)
            {
                return Err(BundleError::InvalidLibrary(
                    "expected a bundle directory with a valid scope".into(),
                ));
            }
            if m.bundle_id.trim().is_empty()
                || !ids.insert(m.bundle_id.clone())
                || verified.contains_key(&m.bundle_sha256)
            {
                return Err(BundleError::InvalidLibrary(
                    "duplicate or empty bundle identity".into(),
                ));
            }
            let scope = m.domain_scope.as_deref();
            if bundle
                .tools_manifest
                .iter()
                .flat_map(|m| &m.tools)
                .map(|r| &r.domain_scope)
                .chain(
                    bundle
                        .hooks_manifest
                        .iter()
                        .flat_map(|m| &m.hooks)
                        .map(|r| &r.domain_scope),
                )
                .any(|s| !domain_scope_allows(s, scope))
            {
                return Err(BundleError::InvalidManifest(
                    "asset outside bundle scope".into(),
                ));
            }
            verified.insert(m.bundle_sha256.clone(), bundle);
        }
        let mut bases = verified
            .values()
            .filter(|b| b.manifest.parent_sha256.is_none());
        let base_sha = bases
            .next()
            .filter(|b| {
                b.manifest.domain_scope.as_deref() == Some("global") && bases.next().is_none()
            })
            .ok_or_else(|| {
                BundleError::InvalidLibrary(
                    "expected exactly one global base bundle with parent_sha256=null".into(),
                )
            })?
            .manifest
            .bundle_sha256
            .clone();
        let mut bundles = BTreeMap::new();
        for (sha, leaf) in &verified {
            let mut chain = Vec::new();
            let mut visited = BTreeSet::new();
            let mut node = leaf;
            loop {
                let m = &node.manifest;
                if !visited.insert(&m.bundle_sha256) {
                    return Err(BundleError::InheritanceCycle(m.bundle_sha256.clone()));
                }
                if chain.len() > MAX_INHERITANCE_DEPTH {
                    return Err(BundleError::InheritanceDepthExceeded {
                        max: MAX_INHERITANCE_DEPTH,
                        actual: chain.len(),
                    });
                }
                chain.push(node);
                let Some(parent) = &m.parent_sha256 else {
                    break;
                };
                node = verified
                    .get(parent)
                    .ok_or_else(|| BundleError::MissingParentBundle {
                        bundle_sha256: m.bundle_sha256.clone(),
                        parent_sha256: parent.clone(),
                    })?;
            }
            chain.reverse();
            let effective = EffectiveBundle::merge(&chain)?;
            effective.check_tools_policy(strict)?;
            bundles.insert(sha.clone(), effective);
        }
        Ok(Self {
            root,
            base_sha,
            bundles,
        })
    }

    pub fn summary(&self) -> Value {
        json!({"bundle_count": self.bundles.len(), "base_bundle_sha256": self.base_sha,
            "max_depth": self.bundles.values().map(|b|b.depth).max()})
    }

    pub fn resolve(&self, reference: &str) -> Result<&EffectiveBundle, BundleError> {
        let path = Path::new(reference);
        let canonical = if path.components().count() > 1 && !path.is_symlink() {
            path.canonicalize().ok()
        } else {
            None
        };
        let mut matches = self.bundles.iter().filter(|(sha, b)| {
            *sha == reference
                || b.leaf.manifest.bundle_id == reference
                || b.leaf.root == self.root.join(path)
                || Some(&b.leaf.root) == canonical.as_ref()
        });
        match (matches.next(), matches.next()) {
            (Some((_, b)), None) => Ok(b),
            _ => Err(BundleError::InvalidLibrary(
                "unknown or ambiguous bundle reference".into(),
            )),
        }
    }

    pub fn check_tools_policy(&self, strict: bool) -> Result<(), BundleError> {
        for b in self.bundles.values() {
            b.check_tools_policy(strict)?;
        }
        Ok(())
    }
}

pub fn permission_allows_override(
    current: &PermissionRuleset,
    requested: &PermissionRuleset,
) -> bool {
    rank(requested) >= rank(current)
}

fn rank(rules: &PermissionRuleset) -> u8 {
    match rules {
        PermissionRuleset::Full => 0,
        PermissionRuleset::PlanOnly => 1,
        PermissionRuleset::Readonly => 2,
        PermissionRuleset::None => 3,
    }
}

fn escalation(setting: &str) -> BundleError {
    BundleError::PolicyEscalationForbidden(setting.into())
}

// Reconstruct a permitted narrowing and require exact equality. This also
// rejects dropped deny rules and changes to program, prefix or flag matching.
pub fn check_command_policy_override(
    parent: &CommandPolicy,
    child: &CommandPolicy,
) -> Result<(), BundleError> {
    if parent == child {
        return Ok(());
    }
    let invalid = || escalation("command_policy");
    let allowed_namespaces = if parent.allowed_namespace_regex == child.allowed_namespace_regex {
        None
    } else {
        let literal = child
            .allowed_namespace_regex
            .as_deref()
            .and_then(|s| s.strip_prefix("^("))
            .and_then(|s| s.strip_suffix(")$"))
            .ok_or_else(invalid)?;
        Some(literal.split('|').map(|s| s.replace(r"\-", "-")).collect())
    };
    let patch = PolicyNarrowingOverride {
        disabled_tools: child.disabled_tools.clone(),
        disabled_rules: child
            .rules
            .iter()
            .filter(|r| r.tier == CommandTier::Deny)
            .map(|r| r.id.clone())
            .collect(),
        default_timeout_ms: Some(child.default_timeout_ms),
        max_output_bytes: Some(child.max_output_bytes),
        allowed_namespaces,
    };
    let mut narrowed = parent.merge_tighter(&patch).map_err(|_| invalid())?;
    narrowed.strict_disable_shell |= child.strict_disable_shell;
    if &narrowed != child {
        return Err(invalid());
    }
    Ok(())
}

impl BundleRuntimePolicy {
    fn tighten(&mut self, child: &Self) -> Result<(), BundleError> {
        for (previous, requested) in [
            (&mut self.max_steps, child.max_steps),
            (
                &mut self.max_before_finish_vetoes_per_turn,
                child.max_before_finish_vetoes_per_turn,
            ),
        ] {
            if previous.zip(requested).is_some_and(|(old, new)| new > old) {
                return Err(escalation("runtime budget"));
            }
            *previous = requested.or(*previous);
        }
        Ok(())
    }
}

#[derive(Default)]
struct InheritedAssets<'a> {
    tools: BTreeMap<&'a str, &'a openharness_tools::CustomToolRecord>,
    hooks: BTreeMap<&'a str, &'a openharness_tools::LifecycleHookRecord>,
    experiences: BTreeMap<&'a str, &'a crate::ExperienceRecord>,
    disabled_tools: BTreeSet<&'a str>,
    disabled_hooks: BTreeSet<&'a str>,
}

impl<'a> InheritedAssets<'a> {
    fn apply(&mut self, b: &'a VerifiedAssetBundle) -> Result<(), BundleError> {
        if let Some(route) = &b.routing_manifest {
            if !route.inherit_from_parent {
                *self = Self::default();
            }
            for name in &route.disabled_inherited_tools {
                self.tools.remove(name.as_str());
                self.disabled_tools.insert(name);
            }
            for name in &route.disabled_inherited_hooks {
                self.hooks.remove(name.as_str());
                self.disabled_hooks.insert(name);
            }
            for name in &route.disabled_inherited_experiences {
                self.experiences.remove(name.as_str());
            }
        }
        let conflict = || BundleError::InvalidManifest("asset is both defined and disabled".into());
        for tool in b.tools_manifest.iter().flat_map(|m| &m.tools) {
            if b.routing_manifest
                .as_ref()
                .is_some_and(|r| r.disabled_inherited_tools.contains(&tool.name))
            {
                return Err(conflict());
            }
            self.disabled_tools.remove(tool.name.as_str());
            self.tools.insert(&tool.name, tool);
        }
        for hook in b.hooks_manifest.iter().flat_map(|m| &m.hooks) {
            if b.routing_manifest
                .as_ref()
                .is_some_and(|r| r.disabled_inherited_hooks.contains(&hook.name))
            {
                return Err(conflict());
            }
            self.disabled_hooks.remove(hook.name.as_str());
            self.hooks.insert(&hook.name, hook);
        }
        for record in &b.declared_experiences {
            if b.routing_manifest
                .as_ref()
                .is_some_and(|r| r.disabled_inherited_experiences.contains(&record.exp_id))
            {
                return Err(conflict());
            }
            self.experiences.insert(&record.exp_id, record);
        }
        Ok(())
    }
}

impl EffectiveBundle {
    fn merge(chain: &[&VerifiedAssetBundle]) -> Result<Self, BundleError> {
        let leaf = *chain.last().expect("nonempty verified chain");
        let mut assets = InheritedAssets::default();
        let mut preset = None;
        let mut snapshot = SnapshotConfig::default();
        let mut permission = PermissionRuleset::Full;
        let mut policy: Option<&CommandPolicy> = None;
        let mut runtime_policy = None;
        let mut experience = json!(ExperienceConfig::default());
        let mut scope = "global";
        for node in chain {
            let child = node
                .manifest
                .domain_scope
                .as_deref()
                .expect("verified scope");
            if !is_scope_refinement(scope, child) {
                return Err(BundleError::InvalidInheritanceScope {
                    parent_scope: scope.into(),
                    child_scope: child.into(),
                });
            }
            scope = child;
            let reset = node
                .routing_manifest
                .as_ref()
                .is_some_and(|r| !r.inherit_from_parent);
            if reset {
                snapshot = SnapshotConfig::default();
            }
            if let Some(name) = node.resolved_preset.as_ref().or(preset.as_ref()) {
                if reset || preset.as_ref() != Some(name) {
                    let base = default_bundle(name).map_err(BundleError::InvalidPolicy)?;
                    let mut defaults = base.snapshot.clone();
                    // A new scenario changes the preset and base prompt. Explicit
                    // inherited prose and Skill files still win over its defaults.
                    defaults.skills.extend(snapshot.skills);
                    defaults
                        .tool_descriptions
                        .extend(snapshot.tool_descriptions);
                    snapshot = defaults;
                }
                preset = Some(name.to_owned());
            }
            snapshot.overlay(&node.snapshot);
            if let Some(scenario) = &snapshot.preset {
                let next = parse_ruleset(&scenario.permission_ruleset).expect("validated ruleset");
                if !permission_allows_override(&permission, &next) {
                    return Err(escalation("permission_ruleset"));
                }
                permission = next;
            }
            if let Some(parent) = policy.filter(|p| p.enabled || p.strict_disable_shell) {
                check_command_policy_override(
                    parent,
                    node.command_policy
                        .as_ref()
                        .ok_or_else(|| escalation("missing command_policy"))?,
                )?;
            }
            policy = node.command_policy.as_ref();
            if let Some(child) = &node.runtime_policy {
                runtime_policy
                    .get_or_insert_with(BundleRuntimePolicy::default)
                    .tighten(child)?;
            }
            if let Some(text) = &node.policy_toml {
                let raw: toml::Table = toml::from_str(text)
                    .map_err(|_| BundleError::InvalidPolicy("invalid policy.toml".into()))?;
                if let Some(fields) = raw.get("experience").and_then(|v| v.as_table()) {
                    for (key, value) in fields {
                        experience[key] = json!(value);
                    }
                }
            }
            assets.apply(node)?;
        }
        snapshot.validate_skills()?;
        experience["active_domain_scope"] = json!(scope);
        let experience_config: ExperienceConfig = serde_json::from_value(experience)
            .map_err(|_| BundleError::InvalidPolicy("invalid experience".into()))?;
        experience_config
            .validate()
            .map_err(BundleError::InvalidPolicy)?;
        let tools = ToolsManifest {
            tools: assets.tools.into_values().cloned().collect(),
            ..Default::default()
        };
        let mut hooks = HooksManifest {
            hooks: assets.hooks.into_values().cloned().collect(),
            ..Default::default()
        };
        hooks
            .hooks
            .sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
        tools
            .validate()
            .and_then(|_| hooks.validate())
            .map_err(|e| BundleError::InvalidManifest(e.into()))?;
        let records: Vec<_> = assets.experiences.into_values().cloned().collect();
        let hashes: Vec<_> = chain
            .iter()
            .map(|b| b.manifest.bundle_sha256.clone())
            .collect();
        let effective_sha256 = canonical_json_fingerprint(&json!({
            "inheritance_chain_sha256s": hashes, "domain_scope":scope, "preset":preset,
            "command_policy":policy, "runtime_policy":runtime_policy, "experience_config":experience_config,
            "tools":tools.tools, "hooks":hooks.hooks, "experiences":records
        }));
        snapshot.source_sha256 = Some(effective_sha256.clone());
        Ok(Self {
            leaf: leaf.clone(),
            depth: chain.len() - 1,
            effective_sha256,
            inheritance_chain_sha256s: hashes,
            inheritance_chain_ids: chain.iter().map(|b| b.manifest.bundle_id.clone()).collect(),
            domain_scope: scope.into(),
            preset,
            snapshot,
            command_policy: policy.cloned(),
            runtime_policy,
            experience_config,
            experience_bank: ExperienceBank::from_records(records),
            tools_manifest: Some(tools),
            hooks_manifest: Some(hooks),
            disabled_tool_names: assets
                .disabled_tools
                .into_iter()
                .map(String::from)
                .collect(),
            disabled_hook_names: assets
                .disabled_hooks
                .into_iter()
                .map(String::from)
                .collect(),
        })
    }

    pub fn check_tools_policy(&self, strict: bool) -> Result<(), BundleError> {
        if (strict
            || self
                .command_policy
                .as_ref()
                .is_some_and(|p| p.strict_disable_shell))
            && (self
                .tools_manifest
                .as_ref()
                .is_some_and(|m| !m.tools.is_empty())
                || self
                    .hooks_manifest
                    .as_ref()
                    .is_some_and(|m| !m.hooks.is_empty()))
        {
            return Err(escalation(
                "tools_manifest or hooks_manifest forbidden under strict or shell-disabled policy",
            ));
        }
        Ok(())
    }
    pub fn tool_names(&self) -> Vec<&str> {
        self.tools_manifest
            .iter()
            .flat_map(|m| m.tools.iter().map(|t| t.name.as_str()))
            .collect()
    }
    pub fn hook_names(&self) -> Vec<&str> {
        self.hooks_manifest
            .iter()
            .flat_map(|m| m.hooks.iter().map(|h| h.name.as_str()))
            .collect()
    }
}

#[derive(Debug, Serialize)]
pub struct RouteCandidate {
    pub bundle_sha256: String,
    pub bundle_id: String,
    pub score_millis: i64,
    pub score: f64,
    pub min_score: f64,
    pub depth: usize,
    pub priority: u32,
    pub disqualified: bool,
    pub eligible: bool,
    pub quarantined: bool,
}

#[derive(Debug)]
pub struct BundleRoute<'a> {
    pub effective: &'a EffectiveBundle,
    pub trace: BundleRouteTrace,
    pub candidates: Vec<RouteCandidate>,
}

pub struct BundleRouter<'a> {
    library: &'a BundleLibrary,
}

impl BundleLibrary {
    pub fn route(
        &self,
        workspace: &Path,
        prompt: &str,
        hint: Option<&str>,
        quarantined: &BTreeSet<String>,
    ) -> Result<BundleRoute<'_>, BundleError> {
        BundleRouter::new(self).route(workspace, prompt, hint, quarantined)
    }
}

impl<'a> BundleRouter<'a> {
    pub fn new(library: &'a BundleLibrary) -> Self {
        Self { library }
    }

    pub fn route(
        &self,
        workspace: &Path,
        prompt: &str,
        hint: Option<&str>,
        quarantined: &BTreeSet<String>,
    ) -> Result<BundleRoute<'a>, BundleError> {
        if hint.is_some_and(|h| !valid_domain_scope(h)) {
            return Err(BundleError::InvalidManifest(
                "invalid domain_scope_hint".into(),
            ));
        }
        let boundary = WorkspaceBoundary::new(workspace);
        let prompt_lc = prompt.to_lowercase();
        let lib = self.library;
        let mut candidates = Vec::new();
        for (sha, bundle) in &lib.bundles {
            if bundle.depth == 0 {
                continue;
            }
            let Some(route) = &bundle.leaf.routing_manifest else {
                continue;
            };
            let score = route.score(&bundle.leaf.routing_patterns, &prompt_lc, hint, &boundary);
            let millis = score.unwrap_or_default();
            candidates.push(RouteCandidate {
                bundle_sha256: sha.clone(),
                bundle_id: bundle.leaf.manifest.bundle_id.clone(),
                score_millis: millis,
                score: millis as f64 / 1000.0,
                min_score: route.min_score,
                depth: bundle.depth,
                priority: route.priority,
                disqualified: score.is_none(),
                eligible: score.is_some() && millis >= (route.min_score * 1000.0).round() as i64,
                // The global terminal fallback is never subject to quarantine.
                quarantined: bundle
                    .inheritance_chain_sha256s
                    .iter()
                    .skip(1)
                    .any(|s| quarantined.contains(s)),
            });
        }
        candidates.sort_by_cached_key(|c| {
            (
                Reverse(c.score_millis),
                Reverse(c.depth),
                Reverse(c.priority),
                c.bundle_sha256.clone(),
            )
        });
        let mut skipped = Vec::new();
        let mut ancestors = BTreeSet::new();
        let mut selected = None;
        for c in candidates.iter().filter(|c| c.eligible) {
            let bundle = &lib.bundles[&c.bundle_sha256];
            if c.quarantined {
                skipped.push(c.bundle_sha256.clone());
                ancestors.extend(&bundle.inheritance_chain_sha256s[..c.depth]);
                continue;
            }
            let reason = if ancestors.contains(&c.bundle_sha256) {
                BundleRouteReason::QuarantineFallbackToAncestor
            } else {
                BundleRouteReason::MatchedSubclass
            };
            selected = Some((bundle, reason, c.score));
            break;
        }
        let (effective, route_reason, score) = selected.unwrap_or_else(|| {
            let reason = if skipped.is_empty() {
                BundleRouteReason::OodFallbackToBase
            } else {
                BundleRouteReason::QuarantineFallbackToBase
            };
            (&lib.bundles[&lib.base_sha], reason, 0.0)
        });
        let trace = BundleRouteTrace {
            routed_bundle_sha256: effective.leaf.manifest.bundle_sha256.clone(),
            routed_bundle_id: effective.leaf.manifest.bundle_id.clone(),
            effective_domain_scope: effective.domain_scope.clone(),
            inheritance_chain_sha256s: effective.inheritance_chain_sha256s.clone(),
            route_reason,
            ood_fallback_to_base: route_reason == BundleRouteReason::OodFallbackToBase,
            score,
            quarantined_skipped_sha256s: skipped,
        };
        Ok(BundleRoute {
            effective,
            trace,
            candidates,
        })
    }
}

pub const QUARANTINE_SCHEMA_VERSION: &str = "openharness.router_quarantine.v1";
const LEDGER_FILE: &str = ".bundle_router_quarantine.json";
const LOCK_FILE: &str = ".bundle_router_quarantine.lock";

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct QuarantineEntry {
    pub bundle_sha256: String,
    pub parent_sha256: String,
    pub reasons: Vec<String>,
    pub session_id: String,
    pub turn_id: String,
    pub quarantined_at_ms: u64,
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct QuarantineLedger {
    pub schema_version: String,
    pub entries: Vec<QuarantineEntry>,
}

pub fn valid_bundle_sha256(sha: &str) -> bool {
    sha.len() == 64
        && sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn regular_file(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("unsafe quarantine path")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn same_file(file: &File, expected: &fs::Metadata) -> bool {
    let Ok(opened) = file.metadata() else {
        return false;
    };
    if !opened.is_file() || !expected.is_file() || opened.len() != expected.len() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (opened.dev(), opened.ino()) != (expected.dev(), expected.ino()) {
            return false;
        }
    }
    true
}

impl QuarantineLedger {
    fn lock(root: &Path) -> io::Result<File> {
        if !root.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("unsafe quarantine directory"));
        }
        let path = root.join(LOCK_FILE);
        regular_file(&path)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(&path)?;
        fs2::FileExt::lock_exclusive(&file)?;
        if !same_file(&file, &path.symlink_metadata()?) {
            return Err(io::Error::other("lost quarantine lock"));
        }
        Ok(file)
    }

    fn read(path: &Path) -> io::Result<Self> {
        if !regular_file(path)? {
            return Ok(Self {
                schema_version: QUARANTINE_SCHEMA_VERSION.into(),
                entries: Vec::new(),
            });
        }
        let file = File::open(path)?;
        if !same_file(&file, &path.symlink_metadata()?) {
            return Err(io::Error::other("quarantine ledger changed while opening"));
        }
        let ledger: Self = serde_json::from_reader(file)?;
        if ledger.schema_version != QUARANTINE_SCHEMA_VERSION
            || ledger.entries.iter().any(|e| {
                !valid_bundle_sha256(&e.bundle_sha256) || !valid_bundle_sha256(&e.parent_sha256)
            })
        {
            return Err(io::Error::other("invalid quarantine ledger"));
        }
        Ok(ledger)
    }

    pub fn quarantined(root: &Path) -> io::Result<BTreeSet<String>> {
        let _lock = Self::lock(root)?;
        Self::read_file(&root.join(LEDGER_FILE))
    }

    pub fn read_file(path: &Path) -> io::Result<BTreeSet<String>> {
        Ok(Self::read(path)?
            .entries
            .into_iter()
            .map(|e| e.bundle_sha256)
            .collect())
    }

    fn record(root: &Path, entry: QuarantineEntry) -> io::Result<()> {
        let _lock = Self::lock(root)?;
        let path = root.join(LEDGER_FILE);
        let mut ledger = Self::read(&path)?;
        if ledger
            .entries
            .iter()
            .any(|e| e.bundle_sha256 == entry.bundle_sha256)
        {
            return Ok(());
        }
        let tmp = root.join(format!(
            "{LEDGER_FILE}.{}.{}.tmp",
            std::process::id(),
            entry.quarantined_at_ms
        ));
        ledger.entries.push(entry);
        let mut file = File::create_new(&tmp)?;
        let result = (|| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o644))?;
            }
            serde_json::to_writer(&mut file, &ledger)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}

/// Store the routing decision under the current session lease. The ledger's
/// independent lock serializes read-modify-write across different sessions.
pub(crate) trait QuarantineStore {
    fn record_quarantined_bundle(
        &self,
        lease: &openharness_session::SessionLease,
        entry: QuarantineEntry,
    ) -> Result<(), String>;
}

impl QuarantineStore for openharness_session::FileSessionStore {
    fn record_quarantined_bundle(
        &self,
        lease: &openharness_session::SessionLease,
        entry: QuarantineEntry,
    ) -> Result<(), String> {
        let _fence = self
            .lease_manager()
            .guard_write(lease)
            .map_err(|e| e.to_string())?;
        QuarantineLedger::record(&self.root, entry)
            .map_err(|e| format!("cannot persist bundle quarantine: {e}"))
    }
}

impl BundleLibrary {
    /// Do not let a session or a materialized tools directory double as the library.
    pub fn check_paths(&self, workspace: &Path, session_root: &Path) -> Result<(), String> {
        let ws = WorkspaceBoundary::new(workspace);
        let sessions = WorkspaceBoundary::new(session_root);
        if ws.canonical_root().starts_with(&self.root)
            || sessions.canonical_root().starts_with(&self.root)
            || self.root.starts_with(sessions.canonical_root())
            || self.root == ws.canonical_root().join(".openharness")
            || self
                .root
                .starts_with(ws.canonical_root().join(".openharness/tools"))
            || self
                .root
                .starts_with(ws.canonical_root().join(".openharness/hooks"))
        {
            return Err("bundle library must be read-only and separate from writable state".into());
        }
        Ok(())
    }

    /// Called after host defaults, before constructing the permission manager.
    pub fn prepare_turn(
        &self,
        turn: &mut crate::TurnConfig,
        session_root: &Path,
        hint: Option<&str>,
    ) -> Result<Option<BundleRuntimePolicy>, String> {
        use openharness_tools::{CLUSTER_EXEC_TOOL_ID, CUSTOM_TOOL_ID, LIFECYCLE_HOOK_TOOL_ID};
        self.check_paths(&turn.workspace, session_root)?;
        let quarantined = QuarantineLedger::quarantined(session_root).map_err(|e| e.to_string())?;
        let route = self
            .route(&turn.workspace, &turn.prompt, hint, &quarantined)
            .map_err(|e| e.to_string())?;
        let b = route.effective;
        let host = turn.command_policy.clone();
        b.check_tools_policy(turn.strict || host.as_ref().is_some_and(|p| p.strict_disable_shell))
            .map_err(|e| e.to_string())?;
        // Keep the dispatcher schema stable even on leaves that tombstone every tool.
        turn.route_has_custom_tools = self.bundles.values().any(|bundle| {
            bundle
                .tools_manifest
                .as_ref()
                .is_some_and(|m| !m.tools.is_empty())
        });
        // Intersect schemas across the tree. A mixed library (e.g. sandbox
        // with a repo-doctor child) also needs a common default projection.
        for bundle in self.bundles.values() {
            let policy = bundle.command_policy.as_ref().or(host.as_ref());
            let disabled = &mut turn.route_disabled_schemas;
            let scenario = bundle.snapshot.preset.as_ref();
            let required = scenario.and_then(|p| parse_ruleset(&p.permission_ruleset));
            let surface = if scenario.is_some() {
                scenario
                    .and_then(|p| p.tool_surface)
                    .unwrap_or_else(|| ToolSurface::for_preset(bundle.preset.as_deref()))
            } else {
                turn.preset_tool_surface
                    .unwrap_or_else(|| ToolSurface::for_preset(turn.preset.as_deref()))
            };
            if surface == ToolSurface::Slim {
                turn.tool_surface.get_or_insert(ToolSurface::Slim);
            }
            let scoped = required.is_some_and(|r| r != PermissionRuleset::Full);
            if policy.is_some() || scoped {
                disabled.extend([CUSTOM_TOOL_ID.to_owned(), LIFECYCLE_HOOK_TOOL_ID.to_owned()]);
            }
            if let Some(p) = policy.filter(|p| p.enabled) {
                disabled.extend(p.disabled_tools.iter().cloned());
                if p.strict_disable_shell {
                    disabled.insert("bash".into());
                }
                if p.profile.as_deref() == Some("airgap-diag") {
                    turn.route_offline = true;
                    disabled.extend(["memory_write".into(), "todowrite".into()]);
                }
            } else {
                disabled.insert(CLUSTER_EXEC_TOOL_ID.into());
            }
        }
        if let (Some(parent), Some(child)) =
            (host.as_ref().filter(|p| p.enabled), &b.command_policy)
        {
            check_command_policy_override(parent, child).map_err(|e| e.to_string())?;
        }
        // A route can carry a new generation of the same named preset.
        // Project its content even when host permissions must remain tighter.
        let host_permission = turn.permission_ruleset.clone();
        let host_strict = turn.strict;
        turn.apply_snapshot(&b.snapshot)?;
        if !permission_allows_override(&host_permission, &turn.permission_ruleset) {
            turn.permission_ruleset = host_permission;
        }
        turn.strict |= host_strict;
        turn.command_policy = b.command_policy.clone().or(host);
        turn.bundle_manifest_sha256 = Some(b.leaf.manifest.bundle_sha256.clone());
        turn.parent_sha256
            .clone_from(&b.leaf.manifest.parent_sha256);
        turn.bundled_tools.clone_from(&b.tools_manifest);
        turn.route_has_tool_tombstones = !b.disabled_tool_names.is_empty();
        turn.bundled_hooks.clone_from(&b.hooks_manifest);
        turn.experience.clone_from(&b.experience_config);
        turn.experience_bank = Some(std::sync::Arc::new(b.experience_bank.clone()));
        turn.bundle_routing = Some(route.trace);
        Ok(b.runtime_policy.clone())
    }
}

impl BundleRuntimePolicy {
    pub fn apply(&self, turn: &mut crate::TurnConfig) {
        if let Some(cap) = self.max_steps {
            let budget =
                crate::resolve_step_budget(turn.guard.complexity, turn.guard.explicit_max_steps);
            turn.guard.explicit_max_steps = Some(budget.max_steps.min(cap));
        }
        if let Some(cap) = self.max_before_finish_vetoes_per_turn {
            turn.max_before_finish_vetoes_per_turn = cap;
        }
    }
}
