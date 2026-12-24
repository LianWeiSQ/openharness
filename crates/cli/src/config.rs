//! A deliberately small TOML subset for the workspace settings emitted by init.
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use openharness_core::{
    DEFAULT_EXPERIENCE_STORE, ExperienceConfig, FallbackModel, TelemetryConfig, scenario_preset,
};
use openharness_provider::ProviderRequestConfig;
use openharness_tools::mcp::{McpConfig, load_mcp_config};
use serde::Deserialize;

use crate::{CliOutput, default_workspace, flag_value, has_help, repeated_flag_values};

const FILE: &str = ".openharness.toml";
const INIT_HELP: &str = "Usage: openharness init [--workspace <dir>] [--preset repo-doctor|guarded-fix|log-triage] [--force]\n";

pub(super) fn init(args: &[String]) -> CliOutput {
    if has_help(args) {
        return CliOutput::ok(INIT_HELP);
    }
    let workspace = flag_value(args, "--workspace")
        .map(PathBuf::from)
        .unwrap_or_else(default_workspace);
    let name = flag_value(args, "--preset").unwrap_or_else(|| "guarded-fix".into());
    let preset = match scenario_preset(&name) {
        Ok(preset) => preset,
        Err(e) => return CliOutput::err(2, format!("{e}\n")),
    };
    let template = format!(
        r#"# OpenHarness workspace defaults / 工作区默认设置
# CLI flags override this file. / 命令行参数可覆盖此文件。
# repo-doctor (只读体检) | guarded-fix (审批修复) | log-triage (日志排障)
preset = "{name}"

# Uncomment to override the environment model. / 取消注释可覆盖环境变量指定的模型。
# model = "gpt-4o-mini"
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

# Local references only when the store exists. / 经验库文件存在时启用本地检索。
# [experience]
# enabled = true
# store_path = "{DEFAULT_EXPERIENCE_STORE}"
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
    let result = fs::create_dir_all(&workspace).and_then(|_| {
        // Even with --force, replace a symlink itself instead of writing through it.
        let target = if force {
            workspace.join(format!("{FILE}.{}.tmp", std::process::id()))
        } else {
            path.clone()
        };
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        let result = file.write_all(template.as_bytes()).and_then(|_| {
            if force {
                fs::rename(&target, &path)
            } else {
                Ok(())
            }
        });
        if result.is_err() {
            let _ = fs::remove_file(target);
        }
        result
    });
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
    preset: Option<String>,
    model: Option<String>,
    fallback_models: Vec<String>,
    #[serde(alias = "context_token_budget")]
    context_budget: Option<u64>,
    experience: ExperienceConfig,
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

// Values are quoted strings, arrays of quoted strings, booleans or numbers.
// Respect '#' inside quotes and reject unsupported TOML rather than guessing defaults.
fn parse_defaults(text: &str) -> Result<WorkspaceDefaults, String> {
    let mut settings = serde_json::Map::new();
    let mut pending = String::new();
    let mut section = "";
    let mut experience = serde_json::Map::new();
    let mut sections = std::collections::BTreeSet::new();
    for (idx, line) in text.lines().enumerate() {
        let invalid = || format!("invalid setting on line {}", idx + 1);
        let mut quote = None;
        let mut escaped = false;
        let mut literal = String::new();
        for ch in line.chars() {
            match quote {
                None if ch == '#' => break,
                None if ch == '\'' => quote = Some(ch),
                Some('\'') if ch == '\'' => {
                    pending.push_str(
                        &serde_json::Value::String(std::mem::take(&mut literal)).to_string(),
                    );
                    quote = None;
                }
                Some('\'') => literal.push(ch),
                _ => {
                    if ch == '"' && !escaped {
                        quote = if quote.is_none() { Some(ch) } else { None };
                    }
                    escaped = ch == '\\' && !escaped;
                    pending.push(ch);
                }
            }
        }
        if quote.is_some() {
            return Err(invalid());
        }
        if pending.trim().is_empty() {
            pending.clear();
            continue;
        }
        if matches!(pending.trim(), "[telemetry]" | "[experience]") {
            section = if pending.trim() == "[telemetry]" {
                "telemetry"
            } else {
                "experience"
            };
            if !sections.insert(section) {
                return Err(invalid());
            }
            pending.clear();
            continue;
        }
        let (key, raw) = pending.split_once('=').ok_or_else(invalid)?;
        let (target, key) = match (section, key.trim()) {
            ("telemetry", "enabled") => (&mut settings, "telemetry_enabled"),
            (
                "telemetry",
                "langfuse_host" | "flush_interval_ms" | "max_queue_size" | "telemetry_enabled",
            )
            | ("", _) => (&mut settings, key.trim()),
            ("experience", "store_path" | "experience_store" | "store") => {
                (&mut settings, "experience_store")
            }
            ("experience", _) => (&mut experience, key.trim()),
            _ => return Err(invalid()),
        };
        let raw = raw.trim();
        let mut value = if let Some(array) = raw.strip_prefix('[') {
            let Some(items) = array.strip_suffix(']') else {
                continue;
            };
            let items = items.trim_end().strip_suffix(',').unwrap_or(items);
            serde_json::from_str(&format!("[{items}]"))
        } else if raw.starts_with(|ch: char| ch.is_ascii_digit()) {
            serde_json::from_str(&raw.replace('_', ""))
        } else if raw.starts_with('"') || matches!(raw, "true" | "false") {
            serde_json::from_str(raw)
        } else {
            return Err(invalid());
        }
        .map_err(|_| invalid())?;
        let key = if key == "fallback_model" {
            value = serde_json::json!([value]);
            "fallback_models"
        } else {
            key
        };
        if target.insert(key.into(), value).is_some() {
            return Err(invalid());
        }
        pending.clear();
    }
    if !pending.trim().is_empty() {
        return Err("unterminated array".into());
    }
    if !experience.is_empty() {
        settings.insert("experience".into(), experience.into());
    }
    serde_json::from_value(settings.into())
        .map_err(|_| "unknown setting or invalid value type".to_owned())
}

pub(super) struct Settings {
    pub preset: Option<String>,
    pub provider: ProviderRequestConfig,
    pub fallbacks: Vec<FallbackModel>,
    pub context_budget: Option<u64>,
    pub mcp: McpConfig,
    pub telemetry: TelemetryConfig,
    pub experience: ExperienceConfig,
    pub experience_store: PathBuf,
}

impl Settings {
    pub fn load(workspace: &Path, args: &[String]) -> Result<Self, String> {
        let defaults = WorkspaceDefaults::load(workspace)?;
        let telemetry = defaults.telemetry(args)?;
        let mut experience = defaults.experience;
        let experience_store = flag_value(args, "--experience-store")
            .map(PathBuf::from)
            .or(defaults.experience_store)
            .unwrap_or_else(|| DEFAULT_EXPERIENCE_STORE.into());
        if args.iter().any(|v| v == "--no-experience") {
            experience.enabled = false;
        }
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
        let preset = flag_value(args, "--preset").or(defaults.preset);
        if let Some(name) = &preset {
            scenario_preset(name)?;
        }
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
            telemetry,
            experience,
            experience_store,
            preset,
            provider,
            fallbacks,
            context_budget,
            mcp,
        })
    }
}
