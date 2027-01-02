//! Workspace TOML defaults, verified assets and explicit CLI overrides.
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use openharness_core::{
    BundleManifestV1, ExperienceBank, SnapshotConfig, ToolSurface, VerifiedAssetBundle,
    default_bundle, parse_ruleset,
};
use openharness_core::{
    DEFAULT_EXPERIENCE_STORE, ExperienceConfig, FallbackModel, ScenarioPreset, TelemetryConfig,
    scenario_preset,
};
use openharness_provider::{ProviderRequestConfig, normalize_thinking_option};
use openharness_tools::CommandPolicy;
use openharness_tools::mcp::{McpConfig, load_mcp_config};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::{CliOutput, default_workspace, flag_value, has_help, repeated_flag_values};

const FILE: &str = ".openharness.toml";
const INIT_HELP: &str = "Usage: openharness init [--workspace <dir>] [--strict] [--preset guarded-fix|repo-doctor|sandbox | --sandbox] [--force]\n";

fn requested_preset(args: &[String]) -> Result<Option<String>, String> {
    let preset = flag_value(args, "--preset");
    if args.iter().any(|arg| arg == "--sandbox") {
        if preset.is_some() {
            return Err("--sandbox and --preset are mutually exclusive".into());
        }
        return Ok(Some("sandbox".into()));
    }
    Ok(preset)
}

fn choose_preset(
    requested: Option<String>,
    strict: bool,
) -> Result<&'static ScenarioPreset, String> {
    let preset = scenario_preset(requested.as_deref().unwrap_or("default"))?;
    if strict && preset.permission_ruleset == "full" {
        return Err("strict mode conflicts with sandbox preset".into());
    }
    Ok(preset)
}

pub(super) fn init(args: &[String]) -> CliOutput {
    if has_help(args) {
        return CliOutput::ok(INIT_HELP);
    }
    let workspace = flag_value(args, "--workspace")
        .map(PathBuf::from)
        .unwrap_or_else(default_workspace);
    let strict = args.iter().any(|arg| arg == "--strict");
    let preset = match requested_preset(args).and_then(|p| choose_preset(p, strict)) {
        Ok(preset) => preset,
        Err(e) => return CliOutput::err(2, format!("{e}\n")),
    };
    let name = &preset.name;
    let strict = preset.permission_ruleset != "full";
    let mut template = format!(
        r#"# OpenHarness workspace defaults / 工作区默认设置
# CLI flags override this file. / 命令行参数可覆盖此文件。
# guarded-fix (默认审批修复) | repo-doctor (只读体检) | sandbox (全权限)
# Use external isolation for sandbox. / 全权限模式请使用外部隔离。
preset = "{name}"
strict = {strict}
# tool_surface = "full" # Use full for in-band tool and hook registration.
# default_bash_timeout_ms = 30000
# turn_timeout_ms = 180000

# Uncomment to override the environment model. / 取消注释可覆盖环境变量指定的模型。
# model = "gpt-4o-mini"
# thinking = "auto"
# reasoning_effort = "medium"
# temperature = 0.0
# max_tokens = 16384
# Keep API keys in the environment only. / 密钥请仅通过环境变量提供。
# Fallback models on the same endpoint, in order. / 同一端点的备选模型，按顺序尝试。
# fallback_models = ["backup-model"]
# Input token budget, otherwise inherited from the preset. / 输入令牌预算，默认继承场景。
# context_budget = {}

# Optional Langfuse export / 可选的 Langfuse 轨迹导出
# Uncomment the section and desired settings. / 取消段名和所需设置前的注释。
# Keys only via OPENHARNESS_LANGFUSE_PUBLIC_KEY and OPENHARNESS_LANGFUSE_SECRET_KEY
# or LANGFUSE_PUBLIC_KEY and LANGFUSE_SECRET_KEY. / 密钥仅通过环境变量设置。
# [telemetry]
# enabled = false # Omit for automatic activation with both keys. / 默认双密钥齐全时启用。
# langfuse_host = "http://127.0.0.1:3000"
# flush_interval_ms = 500
# max_queue_size = 1024

# Only a verified snapshot's policy.toml can enable recall. / 仅已验证的快照策略可开启经验召回。
# [experience]
# active_domain_scope = "coding/python"
# min_similarity_threshold = 0.60
# top_k = 1
# max_chars_per_item = 200
# placement = "user_tail_guarded" # or "system_head" / 可切换为系统消息头部
# include_guardrail = true
"#,
        preset.context_token_budget
    );
    let path = workspace.join(FILE);
    let force = args.iter().any(|arg| arg == "--force");
    let result = (|| -> std::io::Result<()> {
        fs::create_dir_all(&workspace)?;
        let namespace = flag_value(args, "--namespace").unwrap_or_else(|| "default".into());
        let mut files = crate::rbac::manifests(&workspace, name, &namespace)?;
        if let Some(policy) = CommandPolicy::for_profile(name) {
            let table = toml::to_string(&PolicyTemplate {
                command_policy: policy,
            })
            .map_err(std::io::Error::other)?;
            template.push_str(&table);
        }
        files.push((path.clone(), template));
        if !force && files.iter().any(|(p, _)| p.symlink_metadata().is_ok()) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        for (path, text) in files {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            write_file(&path, &text, force)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => CliOutput::ok(format!("Created {} ({name})\n", path.display())),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => CliOutput::err(
            1,
            format!("{FILE} already exists. Use --force to replace it.\n"),
        ),
        Err(e) => CliOutput::err(1, format!("cannot create {FILE}: {e}\n")),
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WorkspaceDefaults {
    strict: bool,
    command_policy: Option<CommandPolicy>,
    bundle: Option<BundleSettings>,
    preset: Option<String>,
    tool_surface: Option<ToolSurface>,
    default_bash_timeout_ms: Option<u64>,
    turn_timeout_ms: Option<u64>,
    model: Option<String>,
    thinking: Option<toml::Value>,
    reasoning_effort: Option<String>,
    temperature: Option<f64>,
    #[serde(alias = "max_output_tokens")]
    max_tokens: Option<u64>,
    #[serde(alias = "fallback_model", deserialize_with = "model_list")]
    fallback_models: Vec<String>,
    #[serde(alias = "context_token_budget")]
    context_budget: Option<u64>,
    experience: ExperienceConfig,
    #[serde(alias = "store_path", alias = "store")]
    experience_store: Option<PathBuf>,
    telemetry_enabled: Option<bool>,
    langfuse_host: Option<String>,
    flush_interval_ms: Option<u64>,
    max_queue_size: Option<usize>,
}

impl WorkspaceDefaults {
    fn load(workspace: &Path) -> Result<Self, String> {
        match fs::read_to_string(workspace.join(FILE)) {
            Ok(text) => parse_defaults(&text).map_err(|e| format!("{FILE}: {e}")),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("cannot read {FILE}: {e}")),
        }
    }

    fn telemetry(&self, args: &[String]) -> Result<TelemetryConfig, String> {
        let mut cfg = TelemetryConfig {
            enabled: self.telemetry_enabled,
            langfuse_host: TelemetryConfig::resolve_host(
                flag_value(args, "--langfuse-host"),
                self.langfuse_host.clone(),
            )?,
            ..Default::default()
        };
        if let Some(ms) = self.flush_interval_ms {
            cfg.flush_interval_ms = ms;
        }
        if let Some(size) = self.max_queue_size {
            cfg.max_queue_size = size;
        }
        if cfg.flush_interval_ms == 0 || !(1..=65536).contains(&cfg.max_queue_size) {
            return Err(
                "telemetry requires a positive flush_interval_ms and max_queue_size in 1..=65536"
                    .into(),
            );
        }
        Ok(cfg)
    }
}

pub(super) fn telemetry(workspace: &Path, args: &[String]) -> Result<TelemetryConfig, String> {
    WorkspaceDefaults::load(workspace)?.telemetry(args)
}

pub(super) struct Settings {
    pub cluster: ClusterSettings,
    pub max_steps: Option<u64>,
    pub system_prompt: Option<String>,
    pub provider: ProviderRequestConfig,
    pub fallbacks: Vec<FallbackModel>,
    pub context_budget: Option<u64>,
    pub mcp: McpConfig,
    pub telemetry: TelemetryConfig,
    pub disable_experience: bool,
    pub experience: ExperienceConfig,
    pub experience_store: PathBuf,
}

pub(super) fn parse_thinking(raw: &str) -> Result<Option<serde_json::Value>, String> {
    let value = serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.into()));
    normalize_thinking_option(&value)
}

pub(super) fn check_generation(
    effort: Option<&str>,
    temp: Option<f64>,
    tokens: Option<u64>,
) -> Result<(), String> {
    if effort.is_some_and(|s| !matches!(s, "low" | "medium" | "high")) {
        return Err("invalid --reasoning-effort (expected low, medium or high)".into());
    }
    if temp.is_some_and(|v| !(0.0..=2.0).contains(&v)) {
        return Err("invalid --temperature (expected 0 to 2)".into());
    }
    if tokens == Some(0) {
        return Err("invalid --max-tokens (expected a positive integer)".into());
    }
    Ok(())
}

impl Settings {
    pub fn load(workspace: &Path, args: &[String]) -> Result<Self, String> {
        let defaults = WorkspaceDefaults::load(workspace)?;
        let telemetry = defaults.telemetry(args)?;
        let cluster = ClusterSettings::load(workspace, args, &defaults)?;
        // Workspace settings alone never authorize recall.
        let mut experience = cluster.experience.clone().unwrap_or(ExperienceConfig {
            enabled: false,
            ..defaults.experience
        });
        let experience_store = flag_value(args, "--experience-store")
            .map(PathBuf::from)
            .or(defaults.experience_store)
            .unwrap_or_else(|| DEFAULT_EXPERIENCE_STORE.into());
        if args.iter().any(|v| v == "--no-exp-guardrail") {
            experience.include_guardrail = false;
        }
        if let Some(raw) = flag_value(args, "--exp-threshold") {
            experience.min_similarity_threshold =
                raw.parse().map_err(|_| "invalid --exp-threshold")?;
        }
        if let Some(raw) = flag_value(args, "--exp-top-k") {
            experience.top_k = raw.parse().map_err(|_| "invalid --exp-top-k")?;
        }
        if let Some(raw) = flag_value(args, "--exp-max-chars-per-item")
            .or_else(|| flag_value(args, "--exp-max-chars"))
        {
            experience.max_chars_per_item = raw
                .parse()
                .map_err(|_| "invalid --exp-max-chars-per-item")?;
        }
        if let Some(raw) = flag_value(args, "--exp-placement") {
            experience.placement =
                serde_json::from_value(raw.into()).map_err(|_| "invalid --exp-placement")?;
        }
        experience.validate()?;
        let max_steps = flag_value(args, "--max-steps")
            .map(|s| {
                s.parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("invalid --max-steps (must be positive)")
            })
            .transpose()?;
        let context_budget = flag_value(args, "--context-budget")
            .map(|raw| raw.parse::<u64>().map_err(|_| "invalid --context-budget"))
            .transpose()?
            .or(defaults.context_budget);
        if context_budget == Some(0) {
            return Err("context budget must be positive".into());
        }
        let mut provider = ProviderRequestConfig::from_env();
        if let Some(name) = flag_value(args, "--provider")
            && provider.provider != name
        {
            provider.provider = name;
            provider.base_url = None;
            provider.api_key = None;
        }
        if let Some(model) = flag_value(args, "--model").or(defaults.model) {
            provider.model = model;
        }
        if let Some(base_url) = flag_value(args, "--base-url") {
            provider.base_url = Some(base_url);
        }
        if let Some(wire) = flag_value(args, "--wire-api") {
            provider.wire_api = wire;
        }
        provider.thinking = if let Some(raw) = flag_value(args, "--thinking") {
            parse_thinking(&raw)?
        } else if let Some(value) = defaults.thinking {
            normalize_thinking_option(
                &serde_json::to_value(value).map_err(|_| "invalid thinking value")?,
            )?
        } else {
            None
        };
        provider.reasoning_effort =
            flag_value(args, "--reasoning-effort").or(defaults.reasoning_effort);
        provider.temperature = flag_value(args, "--temperature")
            .map(|raw| raw.parse().map_err(|_| "invalid --temperature"))
            .transpose()?
            .or(defaults.temperature);
        provider.max_output_tokens = flag_value(args, "--max-tokens")
            .or_else(|| flag_value(args, "--max-output-tokens"))
            .map(|raw| raw.parse().map_err(|_| "invalid --max-tokens"))
            .transpose()?
            .or(defaults.max_tokens);
        check_generation(
            provider.reasoning_effort.as_deref(),
            provider.temperature,
            provider.max_output_tokens,
        )?;
        let mut names = repeated_flag_values(args, "--fallback-model");
        if names.is_empty() {
            names = defaults.fallback_models;
        }
        let fallbacks = names
            .into_iter()
            .map(|name| {
                if name.trim().starts_with('{') {
                    serde_json::from_str(&name)
                        .map_err(|e| format!("invalid fallback endpoint: {e}"))
                } else if name.trim().is_empty() {
                    Err("empty fallback model".into())
                } else {
                    Ok(FallbackModel::Name(name))
                }
            })
            .collect::<Result<_, _>>()?;
        let mcp = flag_value(args, "--mcp-config")
            .as_deref()
            .map(load_mcp_config)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            cluster,
            telemetry,
            disable_experience: args.iter().any(|arg| arg == "--no-experience"),
            experience,
            experience_store,
            max_steps,
            system_prompt: flag_value(args, "--system-prompt"),
            provider,
            fallbacks,
            context_budget,
            mcp,
        })
    }
}

fn write_file(path: &Path, text: &str, force: bool) -> std::io::Result<()> {
    // Never follow an existing file symlink, including on --force.
    let target = if force {
        path.with_extension(format!("{}.tmp", std::process::id()))
    } else {
        path.to_path_buf()
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)?;
    let result = file.write_all(text.as_bytes()).and_then(|_| {
        if force {
            fs::rename(&target, path)
        } else {
            Ok(())
        }
    });
    if result.is_err() {
        let _ = fs::remove_file(target);
    }
    result
}

#[derive(Serialize)]
struct PolicyTemplate {
    command_policy: CommandPolicy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleSettings {
    #[serde(alias = "path", alias = "bundle_dir")]
    dir: Option<PathBuf>,
    library: Option<PathBuf>,
}

fn model_list<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Models {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Models::deserialize(deserializer)? {
        Models::One(m) => vec![m],
        Models::Many(ms) => ms,
    })
}

fn parse_defaults(text: &str) -> Result<WorkspaceDefaults, String> {
    // Normalize the two historical sections. Never echo a TOML error's source
    // line, which may contain a credential.
    let mut table: toml::Table = toml::from_str(text).map_err(|_| "invalid TOML")?;
    if let Some(telemetry) = table.remove("telemetry") {
        for (key, value) in telemetry.as_table().ok_or("invalid telemetry section")? {
            let key = match key.as_str() {
                "enabled" => "telemetry_enabled",
                "telemetry_enabled" | "langfuse_host" | "flush_interval_ms" | "max_queue_size" => {
                    key
                }
                _ => return Err("invalid telemetry setting".into()),
            };
            if table.insert(key.into(), value.clone()).is_some() {
                return Err("duplicate telemetry setting".into());
            }
        }
    }
    for key in ["store", "store_path", "experience_store"] {
        if let Some(value) = table
            .get_mut("experience")
            .and_then(toml::Value::as_table_mut)
            .and_then(|t| t.remove(key))
            && table.insert("experience_store".into(), value).is_some()
        {
            return Err("duplicate experience store".into());
        }
    }
    table
        .try_into()
        .map_err(|_| "unknown setting or invalid value type".into())
}

pub(super) struct ClusterSettings {
    pub library: Option<Arc<openharness_core::BundleLibrary>>,
    pub runtime_policy: Option<openharness_core::BundleRuntimePolicy>,
    pub strict: bool,
    pub snapshot: SnapshotConfig,
    pub tool_surface: Option<ToolSurface>,
    pub default_bash_timeout_ms: Option<u64>,
    pub turn_timeout_ms: Option<u64>,
    pub policy: Option<CommandPolicy>,
    pub manifest: Option<BundleManifestV1>,
    pub bank: Option<Arc<ExperienceBank>>,
    pub bundled_tools: Option<openharness_tools::ToolsManifest>,
    pub bundled_hooks: Option<openharness_tools::HooksManifest>,
    experience: Option<ExperienceConfig>,
}
impl ClusterSettings {
    pub fn doctor(workspace: &Path, args: &[String]) -> Result<Self, String> {
        Self::load(workspace, args, &WorkspaceDefaults::load(workspace)?)
    }
    fn load(
        workspace: &Path,
        args: &[String],
        defaults: &WorkspaceDefaults,
    ) -> Result<Self, String> {
        let tool_surface = flag_value(args, "--tool-surface")
            .as_deref()
            .and_then(ToolSurface::parse)
            .or(defaults.tool_surface);
        let timeout = |flag: &str| {
            flag_value(args, flag)
                .map(|s| s.parse::<u64>().map_err(|_| format!("invalid {flag}")))
                .transpose()
        };
        let default_bash_timeout_ms =
            timeout("--default-bash-timeout-ms")?.or(defaults.default_bash_timeout_ms);
        let turn_timeout_ms = timeout("--turn-timeout-ms")?.or(defaults.turn_timeout_ms);
        openharness_tools::validate_timeouts(default_bash_timeout_ms, turn_timeout_ms)?;
        let pin = defaults.bundle.as_ref();
        if pin.is_some_and(|p| p.dir.is_some() == p.library.is_some()) {
            return Err("[bundle] requires exactly one of dir or library".into());
        }
        let dir = flag_value(args, "--bundle")
            .map(PathBuf::from)
            .or_else(|| pin.and_then(|b| b.dir.as_ref()).map(|d| workspace.join(d)));
        let library_dir = flag_value(args, "--bundle-library")
            .map(PathBuf::from)
            .or_else(|| {
                pin.and_then(|b| b.library.as_ref())
                    .map(|d| workspace.join(d))
            });
        if dir.is_some() && library_dir.is_some() {
            return Err("--bundle and --bundle-library are mutually exclusive".into());
        }
        let bundle = dir
            .as_deref()
            .map(VerifiedAssetBundle::load_and_verify)
            .transpose()
            .map_err(|e| {
                format!(
                    "bundle verification failed: {}",
                    openharness_tools::redact_secrets(&e.to_string())
                )
            })?;
        let locked = bundle.as_ref().and_then(|b| b.resolved_preset.clone());
        let strict_flag = args.iter().any(|arg| arg == "--strict");
        let requested = requested_preset(args)?
            .or_else(|| locked.clone())
            .or_else(|| {
                // An explicit strict launch upgrades a previously initialized open workspace.
                defaults.preset.clone().filter(|s| {
                    !strict_flag
                        || !scenario_preset(s).is_ok_and(|p| p.permission_ruleset == "full")
                })
            });
        let base = default_bundle(requested.as_deref().unwrap_or("default"))?;
        if locked.is_some() && base.resolved_preset != locked {
            return Err("preset conflicts with verified bundle".into());
        }
        let mut snapshot = base.snapshot.clone();
        if let Some(b) = &bundle {
            snapshot.overlay(&b.snapshot);
            snapshot.validate_skills().map_err(|e| e.to_string())?;
        }
        let selected = snapshot.preset.as_ref().expect("validated default");
        let permission =
            parse_ruleset(&selected.permission_ruleset).ok_or("invalid permission_ruleset")?;
        let strict = permission != openharness_core::PermissionRuleset::Full;
        if (strict_flag || defaults.strict) && !strict {
            return Err("strict mode conflicts with sandbox preset".into());
        }
        if strict
            && flag_value(args, "--permission")
                .as_deref()
                .and_then(parse_ruleset)
                .is_some_and(|requested| {
                    !openharness_core::permission_allows_override(&permission, &requested)
                })
        {
            return Err(format!(
                "strict mode conflicts with --permission {}",
                flag_value(args, "--permission").unwrap_or_default()
            ));
        }
        let bundle = bundle
            .as_ref()
            .or_else(|| library_dir.is_none().then_some(base));
        if let Some(b) = bundle {
            b.check_tools_policy(strict).map_err(|e| e.to_string())?;
        }
        let configured = bundle
            .and_then(|b| b.command_policy.clone())
            .or_else(|| base.command_policy.clone())
            .or_else(|| defaults.command_policy.clone());
        // Command profiles remain independent of the three scenario presets.
        let profile = configured.as_ref().and_then(|p| p.profile.clone());
        let mut policy = CommandPolicy::for_configuration(profile.as_deref(), configured)?;
        if let (Some(host), Some(selected)) = (&defaults.command_policy, &mut policy)
            && host.enabled
            && strict
        {
            let mut host =
                CommandPolicy::for_configuration(host.profile.as_deref(), Some(host.clone()))?
                    .expect("configured command policy");
            // A profile-only offline pin can further restrict a default-deny
            // host without adding any command. Keep its namespace lock and
            // compare every capability, including disabled tools and limits.
            if selected.profile.as_deref() == Some("airgap-diag")
                && selected.rules.is_empty()
                && host.rules.is_empty()
            {
                host.profile.clone_from(&selected.profile);
                if selected.allowed_namespace_regex.is_none() {
                    selected
                        .allowed_namespace_regex
                        .clone_from(&host.allowed_namespace_regex);
                }
            }
            openharness_core::check_command_policy_override(&host, selected)
                .map_err(|_| "strict mode conflicts with bundle command policy")?;
        }
        let library = library_dir
            .as_deref()
            .map(|path| {
                openharness_core::BundleLibrary::load_and_verify(
                    path,
                    strict || policy.as_ref().is_some_and(|p| p.strict_disable_shell),
                )
                .map(Arc::new)
                .map_err(|e| openharness_tools::redact_secrets(&e.to_string()))
            })
            .transpose()?;
        if let Some(lib) = &library {
            let sessions = flag_value(args, "--session-root")
                .map(PathBuf::from)
                .unwrap_or_else(|| workspace.join(".openharness/sessions"));
            lib.check_paths(workspace, &sessions)?;
        }
        let runtime_policy = bundle.as_ref().and_then(|b| b.runtime_policy.clone());
        if let Some(b) = &bundle {
            b.check_tools_policy(policy.as_ref().is_some_and(|p| p.strict_disable_shell))
                .map_err(|e| e.to_string())?;
        }
        let bundled_hooks = bundle.as_ref().and_then(|b| b.hooks_manifest.clone());
        let bundled_tools = bundle.as_ref().and_then(|b| b.tools_manifest.clone());
        let experience = bundle.as_ref().and_then(|b| b.experience_config.clone());
        let manifest = bundle.map(|b| b.manifest.clone());
        let bank = bundle.map(|b| Arc::new(b.experience_bank.clone().unwrap_or_default()));
        Ok(Self {
            library,
            runtime_policy,
            strict,
            snapshot,
            tool_surface,
            default_bash_timeout_ms,
            turn_timeout_ms,
            policy,
            manifest,
            bank,
            bundled_tools,
            bundled_hooks,
            experience,
        })
    }
    pub fn digest(&self) -> Option<String> {
        self.manifest.as_ref().map(|m| m.bundle_sha256.clone())
    }
    pub fn attach_summary(&self, payload: &mut serde_json::Value) {
        use openharness_tools::CommandTier;
        use serde_json::json;
        payload["tool_surface"] = json!(
            self.tool_surface
                .or_else(|| self.snapshot.preset.as_ref().and_then(|p| p.tool_surface))
                .unwrap_or_else(|| ToolSurface::for_preset(
                    self.snapshot.preset.as_ref().map(|p| p.name.as_str())
                ))
        );
        payload["default_bash_timeout_ms"] = json!(
            self.default_bash_timeout_ms
                .unwrap_or(openharness_tools::DEFAULT_BASH_TIMEOUT_MS)
        );
        payload["turn_timeout_ms"] = json!(self.turn_timeout_ms);
        if let Some(lib) = &self.library {
            let mut summary = lib.summary();
            summary["verified"] = json!(true);
            payload["bundle_library"] = summary;
        }
        if let Some(preset) = &self.snapshot.preset {
            payload["preset"] = json!(preset.name);
            payload["strict"] = json!(self.strict);
            payload["permission_ruleset"] = json!(preset.permission_ruleset);
            payload["context_pack_defaults"]["context_token_budget"] =
                json!(preset.context_token_budget);
            payload["context_pack_defaults"]["compaction_high_watermark_tokens"] =
                json!(preset.compaction_high_watermark_tokens);
            payload["guard_defaults"]["remaining_step_warn_threshold"] = json!(
                preset
                    .remaining_step_warn_threshold
                    .unwrap_or(openharness_core::DEFAULT_REMAINING_STEP_WARN_THRESHOLD)
            );
            payload["context_pack_defaults"]["compaction_low_watermark_tokens"] =
                json!(preset.compaction_low_watermark_tokens);
            payload["max_output_tokens"] = json!(preset.max_output_tokens);
            payload["guard_defaults"]["complexity"] = json!(preset.complexity);
            payload["guard_defaults"]["max_steps"] = json!(preset.max_steps);
            payload["guard_defaults"]["inspection_loop_threshold"] =
                json!(preset.inspection_loop_threshold);
            payload["guard_defaults"]["repeat_call_threshold"] =
                json!(preset.repeat_call_threshold);
            payload["context_pack_defaults"]["fold_max_bytes"] = json!(preset.fold_max_bytes);
            payload["context_pack_defaults"]["fold_max_lines"] = json!(preset.fold_max_lines);
        }
        if (self.strict || self.policy.is_some())
            && let Some(tools) = payload["tools"]["builtins"].as_array_mut()
        {
            tools.retain(|name| {
                name != openharness_tools::CUSTOM_TOOL_ID
                    && name != openharness_tools::LIFECYCLE_HOOK_TOOL_ID
            });
            payload["tools"]["builtin_count"] = json!(tools.len());
        }
        payload["command_policy"] = match &self.policy {
            Some(p) => {
                let ids = |tier| {
                    p.rules
                        .iter()
                        .filter(|r| r.tier == tier)
                        .map(|r| r.id.as_str())
                        .collect::<Vec<_>>()
                };
                let mut disabled = p.disabled_tools.clone();
                if p.strict_disable_shell {
                    disabled.extend([
                        "bash".into(),
                        openharness_tools::CUSTOM_TOOL_ID.into(),
                        openharness_tools::LIFECYCLE_HOOK_TOOL_ID.into(),
                    ]);
                }
                json!({
                    "enabled": p.enabled, "profile": p.profile,
                    "strict_disable_shell": p.strict_disable_shell,
                    "disabled_tools": disabled, "default_action": p.default_action,
                    "allow_read_rules": ids(CommandTier::AllowRead),
                    "ask_remediate_rules": ids(CommandTier::AskRemediate),
                })
            }
            None => json!({"enabled": false}),
        };
        payload["bundle"] = json!(self.manifest.as_ref().map(|m| json!({
            "verified": true, "schema_version": m.schema_version, "files": m.files, "lifecycle_hook_count": self.bundled_hooks.as_ref().map_or(0, |m|m.hooks.len()), "custom_tool_count": self.bundled_tools.as_ref().map_or(0, |m|m.tools.len()), "bundle_id": m.bundle_id, "version": m.version,
            "bundle_sha256": m.bundle_sha256, "parent_sha256": m.parent_sha256, "domain_scope": m.domain_scope,
        })));
        *payload = openharness_tools::SecretRedactor::new()
            .redact_value(payload)
            .0;
    }
}
