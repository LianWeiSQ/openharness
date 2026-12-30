//! Persist only supported session defaults. Resolve turn overrides before
//! applying a preset, so a preset switch never inherits derived values.
use std::collections::BTreeMap;

use openharness_core::{
    ExperienceConfig, FallbackModel, HttpModelDriver, TaskComplexity, ToolSurface, TurnConfig,
    apply_endpoint, parse_ruleset, scenario_preset,
};
use openharness_protocol::{PermissionAction, PermissionManager, permission_rule};
use openharness_provider::normalize_thinking_option;
use openharness_session::Session;
use openharness_tools::{CommandPolicy, PolicyNarrowingOverride};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::SidecarConfig;

#[derive(Deserialize, Serialize)]
struct Rule {
    tool: String,
    action: PermissionAction,
    pattern: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Options {
    domain_scope_hint: Option<String>,
    preset: Option<String>,
    tool_surface: Option<ToolSurface>,
    default_bash_timeout_ms: Option<u64>,
    turn_timeout_ms: Option<u64>,
    command_policy_profile: Option<String>,
    allowed_namespaces: Option<Vec<String>>,
    trace_id: Option<String>,
    recalled_experience_ids: Option<Vec<String>>,
    // Keep a sparse patch in session metadata so turn overrides are per field.
    experience: Option<serde_json::Map<String, Value>>,
    complexity: Option<String>,
    max_steps: Option<u64>,
    required_files: Option<Vec<String>>,
    required_commands: Option<Vec<String>>,
    permission_ruleset: Option<String>,
    permission_rules: Option<Vec<Rule>>,
    remaining_step_warn_threshold: Option<u64>,
    repeat_call_threshold: Option<usize>,
    inspection_loop_threshold: Option<usize>,
    fold_max_bytes: Option<usize>,
    fold_max_lines: Option<usize>,
    context_token_budget: Option<u64>,
    compaction_high_watermark_tokens: Option<u64>,
    compaction_low_watermark_tokens: Option<u64>,
    check_git_hygiene: Option<bool>,
    allow_test_file_edits: Option<bool>,
    system_prompt: Option<String>,
    thinking: Option<Value>,
    reasoning_effort: Option<String>,
    temperature: Option<f64>,
    max_output_tokens: Option<u64>,
    model: Option<String>,
    provider: Option<String>,
    base_url: Option<String>,
    wire_api: Option<String>,
    fallback_models: Option<Vec<FallbackModel>>,
}

impl Options {
    fn parse(body: &Value, inherited: &BTreeMap<String, Value>) -> Result<Self, String> {
        let fields = body.as_object().ok_or("expected a JSON object")?;
        let mut settings = json!(inherited);
        // Reset dependent session defaults before merging and validating the
        // turn's explicit fields, regardless of their order in the request.
        let new_limit =
            fields.contains_key("context_token_budget") || fields.contains_key("context_budget");
        if new_limit {
            settings["compaction_high_watermark_tokens"] = Value::Null;
        }
        if new_limit || fields.contains_key("compaction_high_watermark_tokens") {
            settings["compaction_low_watermark_tokens"] = Value::Null;
        }
        // Accept only trace correlation fields from arbitrary client metadata.
        for key in ["trace_id", "recalled_experience_ids"] {
            if let Some(value) = body.get("metadata").and_then(|m| m.get(key)) {
                settings[key] = value.clone();
            }
        }
        if let Some(experience) = body.get("experience").filter(|v| !v.is_null()) {
            for (key, value) in experience
                .as_object()
                .ok_or("experience must be an object")?
            {
                settings["experience"][key] = value.clone();
            }
        }
        for (k, value) in fields {
            if k == "experience" {
                continue;
            }
            let field = k
                .strip_prefix("experience_")
                .or_else(|| k.strip_prefix("exp_"))
                .unwrap_or(k);
            let field = match field {
                "threshold" => "min_similarity_threshold",
                "max_chars" => "max_chars_per_item",
                "guardrail" => "include_guardrail",
                _ => field,
            };
            if matches!(
                field,
                "enabled"
                    | "min_similarity_threshold"
                    | "top_k"
                    | "placement"
                    | "max_chars_per_item"
                    | "include_guardrail"
                    | "active_domain_scope"
                    | "embedding"
            ) {
                settings["experience"][field] = value.clone();
                continue;
            }
            let key = match k.as_str() {
                "context_budget" => "context_token_budget",
                "max_tokens" => "max_output_tokens",
                "permission" => "permission_ruleset",
                "fallback_endpoints" | "fallback_model" => "fallback_models",
                _ => k,
            };
            settings[key] = if key == "thinking" && value.is_null() {
                json!("auto")
            } else if key == "fallback_models" && value.is_string() {
                json!([value])
            } else {
                value.clone()
            };
        }
        let options: Self = serde_json::from_value(settings).map_err(|e| e.to_string())?;
        openharness_tools::validate_timeouts(
            options.default_bash_timeout_ms,
            options.turn_timeout_ms,
        )?;
        if options
            .domain_scope_hint
            .as_deref()
            .is_some_and(|s| !openharness_protocol::valid_domain_scope(s))
        {
            return Err("invalid domain_scope_hint".into());
        }
        if let Some(patch) = &options.experience {
            serde_json::from_value::<ExperienceConfig>(Value::Object(patch.clone()))
                .map_err(|e| format!("invalid experience settings: {e}"))?
                .validate()?;
        }
        if let Some(preset) = &options.preset {
            scenario_preset(preset)?;
        }
        if let Some(tier) = &options.complexity
            && TaskComplexity::parse(tier).is_none()
        {
            return Err("unknown complexity".into());
        }
        if let Some(name) = &options.permission_ruleset
            && parse_ruleset(name).is_none()
        {
            return Err("unknown permission_ruleset".into());
        }
        if options.context_token_budget == Some(0) || options.max_steps == Some(0) {
            return Err("context_token_budget and max_steps must be positive".into());
        }
        if let Some(v) = &options.thinking {
            normalize_thinking_option(v)?;
        }
        if options
            .temperature
            .is_some_and(|v| !(0.0..=2.0).contains(&v))
        {
            return Err("temperature must be in [0, 2]".into());
        }
        if options.max_output_tokens == Some(0) {
            return Err("max_output_tokens must be positive".into());
        }
        let high = options.compaction_high_watermark_tokens;
        let low = options.compaction_low_watermark_tokens;
        if high == Some(0)
            || low == Some(0)
            || low
                .zip(high.or(options.context_token_budget))
                .is_some_and(|(l, h)| l > h)
        {
            return Err("watermarks must satisfy 0 < low <= high".into());
        }
        Ok(options)
    }
}

pub(super) enum OptionsError {
    Invalid(String),
    PolicyOverride,
}

impl From<String> for OptionsError {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}

impl OptionsError {
    pub(super) fn response(self) -> (u16, Value) {
        match self {
            Self::Invalid(message) => crate::invalid_request(message),
            Self::PolicyOverride => (
                403,
                json!({
                    "code": "policy_override_forbidden",
                    "error": "The request conflicts with the host or session command policy."
                }),
            ),
        }
    }
}

// Validate each layer before merging sparse options. In particular a turn cannot
// erase a session restriction with null or widen it back to the host default.
fn policy_layer(
    mut active: Option<CommandPolicy>,
    patch: &Value,
) -> Result<Option<CommandPolicy>, OptionsError> {
    use OptionsError::PolicyOverride;
    if [
        "bundled_tools",
        "allow_custom_tool",
        "allow_custom_tool_mutations",
        "route_has_custom_tools",
        "tools_manifest",
        "bundled_hooks",
        "allow_lifecycle_hooks",
        "allow_lifecycle_hook_tool",
        "turn_deadline",
        "hooks_manifest",
        "max_before_finish_vetoes_per_turn",
        "bundle",
        "bundle_manifest_sha256",
        "bundle_library",
        "routing_manifest",
        "routed_bundle_sha256",
        "inheritance_chain_sha256s",
        "quarantine_file",
        "quarantined_bundles",
        "routing",
        "bundle_routing",
        "parent_sha256",
        "strict",
    ]
    .iter()
    .any(|key| patch.get(*key).is_some() || patch["metadata"].get(*key).is_some())
    {
        return Err(OptionsError::PolicyOverride);
    }

    let profile = patch.get("command_policy_profile");
    let preset = patch.get("preset");
    if let Some(policy) = &active {
        let current = policy.profile.as_deref().unwrap_or("custom");
        if profile.is_some_and(|p| p.as_str() != Some(current))
            || preset.is_some_and(|p| {
                p.as_str() != Some(current)
                    || scenario_preset(current)
                        .ok()
                        .and_then(|p| p.command_policy_profile.as_ref())
                        .is_none()
            })
        {
            return Err(PolicyOverride);
        }
    } else if let Some(name) = profile {
        let selected = name
            .as_str()
            .and_then(CommandPolicy::for_profile)
            .ok_or_else(|| OptionsError::Invalid("unknown command_policy_profile".into()))?;
        if preset.is_some_and(|p| p != name) {
            return Err(PolicyOverride);
        }
        active = Some(selected);
    } else {
        active = preset
            .and_then(Value::as_str)
            .and_then(CommandPolicy::for_profile);
    }

    // Only the two selectors and literal namespace subsets are client-controlled.
    if active.is_some()
        && [
            "command_policy",
            "command_policy_enabled",
            "strict_disable_shell",
            "disabled_tools",
            "allowed_namespace_regex",
            "denied_resources",
            "denied_programs",
            "default_action",
            "rules",
            "bundle",
        ]
        .iter()
        .any(|key| patch.get(*key).is_some() || patch["metadata"].get(*key).is_some())
    {
        return Err(PolicyOverride);
    }
    if let Some(namespaces) = patch.get("allowed_namespaces") {
        let policy = active.ok_or_else(|| {
            OptionsError::Invalid("allowed_namespaces requires a command policy".into())
        })?;
        let names: Vec<String> =
            serde_json::from_value(namespaces.clone()).map_err(|_| PolicyOverride)?;
        if names.iter().any(|n| {
            n.len() > 63
                || n.starts_with('-')
                || n.ends_with('-')
                || !n
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }) {
            return Err(PolicyOverride);
        }
        active = Some(
            policy
                .merge_tighter(&PolicyNarrowingOverride {
                    allowed_namespaces: Some(names),
                    ..Default::default()
                })
                .map_err(|_| PolicyOverride)?,
        );
    }
    Ok(active)
}

fn check_host(
    config: &SidecarConfig,
    options: &Options,
    command_policy_active: bool,
    inherited: &BTreeMap<String, Value>,
) -> Result<(), OptionsError> {
    // With a policy lock, explicit limits may only narrow at each layer.
    // Preset defaults remain overridable, including Full for verified libraries.
    if config.strict || command_policy_active || config.bundle_library.is_some() {
        let widened = |key: &str, host: Option<u64>, requested: Option<u64>| {
            requested.zip(host).is_some_and(|(ms, limit)| ms > limit)
                || inherited
                    .get(key)
                    .and_then(Value::as_u64)
                    .is_some_and(|limit| requested.is_none_or(|ms| ms > limit))
        };
        if (config.tool_surface == Some(ToolSurface::Slim)
            && options.tool_surface == Some(ToolSurface::Full))
            || (inherited.get("tool_surface").is_some_and(|s| s == "slim")
                && options.tool_surface != Some(ToolSurface::Slim))
            || widened(
                "default_bash_timeout_ms",
                config.default_bash_timeout_ms,
                options.default_bash_timeout_ms,
            )
            || widened(
                "turn_timeout_ms",
                config.turn_timeout_ms,
                options.turn_timeout_ms,
            )
        {
            return Err(OptionsError::PolicyOverride);
        }
    }
    if config.bundle_library.is_some()
        && (options.permission_rules.is_some()
            || options
                .experience
                .as_ref()
                .is_some_and(|v| v.contains_key("active_domain_scope")))
    {
        return Err(OptionsError::PolicyOverride);
    }
    if config.strict {
        // SDKs may echo preset defaults. Only reject changes to the locked policy.
        let expected = config
            .permission_override
            .clone()
            .or_else(|| {
                config
                    .preset
                    .as_deref()
                    .and_then(|s| scenario_preset(s).ok())
                    .and_then(|p| parse_ruleset(&p.permission_ruleset))
            })
            .unwrap_or_else(|| config.permission_ruleset.clone());
        if options
            .preset
            .as_ref()
            .is_some_and(|p| Some(p) != config.preset.as_ref())
            || options
                .command_policy_profile
                .as_ref()
                .is_some_and(|p| Some(p) != config.preset.as_ref())
            || options
                .permission_ruleset
                .as_deref()
                .and_then(parse_ruleset)
                .is_some_and(|r| r != expected)
            || options.permission_rules.is_some()
        {
            return Err(OptionsError::PolicyOverride);
        }
    }
    if let Some(scope) = config
        .experience
        .active_domain_scope
        .as_deref()
        .filter(|s| *s != "global")
        && let Some(value) = options
            .experience
            .as_ref()
            .and_then(|v| v.get("active_domain_scope"))
        && value.as_str() != Some(scope)
    {
        return Err(OptionsError::PolicyOverride);
    }
    Ok(())
}

pub(super) fn session_defaults(
    config: &SidecarConfig,
    body: &Value,
) -> Result<BTreeMap<String, Value>, OptionsError> {
    let policy = policy_layer(config.command_policy.clone(), body)?;
    let inherited = BTreeMap::new();
    let options = Options::parse(body, &inherited)?;
    check_host(config, &options, policy.is_some(), &inherited)?;
    let redactor = openharness_tools::SecretRedactor::new();
    let mut metadata: BTreeMap<String, Value> =
        serde_json::from_value(redactor.redact_value(&json!(options)).0)
            .map_err(|e| e.to_string())?;
    metadata.retain(|_, v| !v.is_null());
    if let Some(title) = body.get("title").and_then(Value::as_str) {
        metadata.insert("title".into(), json!(redactor.redact_str(title)));
    }
    Ok(metadata)
}

pub(super) fn prepare_turn(
    config: &SidecarConfig,
    session: &Session,
    turn_id: &str,
    body: &Value,
) -> Result<(TurnConfig, PermissionManager, HttpModelDriver), OptionsError> {
    let inherited = policy_layer(config.command_policy.clone(), &json!(session.metadata))?;
    let policy = policy_layer(inherited, body)?;
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OptionsError::Invalid("missing required field `prompt`".into()))?;
    let options = Options::parse(body, &session.metadata)?;
    check_host(config, &options, policy.is_some(), &session.metadata)?;
    let mut turn = TurnConfig::new(&session.directory, &session.id, turn_id, prompt);
    turn.tool_surface = options.tool_surface.or(config.tool_surface);
    turn.default_bash_timeout_ms = options
        .default_bash_timeout_ms
        .or(config.default_bash_timeout_ms);
    turn.turn_timeout_ms = options.turn_timeout_ms.or(config.turn_timeout_ms);
    turn.experience.clone_from(&config.experience);
    turn.trace_id = options.trace_id;
    turn.recalled_experience_ids = options.recalled_experience_ids.unwrap_or_default();
    turn.permission_ruleset = config.permission_ruleset.clone();
    let profile = options
        .command_policy_profile
        .as_ref()
        .filter(|name| scenario_preset(name).is_ok_and(|p| p.command_policy_profile.is_some()));
    if let Some(name) = profile
        .or(options.preset.as_ref())
        .or(config.preset.as_ref())
    {
        turn.apply_preset(name)?;
    }
    turn.strict = config.strict;
    turn.bundled_tools.clone_from(&config.bundled_tools);
    turn.bundled_hooks.clone_from(&config.bundled_hooks);
    turn.parent_sha256.clone_from(&config.parent_sha256);
    turn.command_policy = policy;
    turn.bundle_manifest_sha256
        .clone_from(&config.bundle_manifest_sha256);
    if let Some(ruleset) = options
        .permission_ruleset
        .as_deref()
        .and_then(parse_ruleset)
        .or_else(|| config.permission_override.clone())
    {
        turn.permission_ruleset = ruleset;
    }
    let runtime_policy = if let Some(library) = &config.bundle_library {
        library.prepare_turn(
            &mut turn,
            &config.session_root,
            options
                .domain_scope_hint
                .as_deref()
                .or(config.domain_scope_hint.as_deref()),
        )?
    } else {
        config.runtime_policy.clone()
    };
    if let Some(patch) = options.experience {
        let mut experience = json!(turn.experience);
        for (key, value) in patch {
            experience[key] = value;
        }
        turn.experience = serde_json::from_value(experience).map_err(|e| e.to_string())?;
    }
    let mut permissions = turn.permissions();
    for rule in options.permission_rules.unwrap_or_default() {
        permissions.add_rule(permission_rule(
            &rule.tool,
            rule.action,
            rule.pattern.as_deref(),
        ));
    }

    turn.set_budget(
        options
            .complexity
            .as_deref()
            .and_then(TaskComplexity::parse),
        options.max_steps,
    );
    if let Some(runtime) = runtime_policy {
        runtime.apply(&mut turn);
    }
    turn.guard.closeout.required_files = options.required_files.unwrap_or_default();
    turn.guard.closeout.required_commands = options.required_commands.unwrap_or_default();
    if let Some(v) = options.remaining_step_warn_threshold {
        turn.guard.remaining_step_warn_threshold = v;
    }
    if let Some(v) = options.repeat_call_threshold {
        turn.guard.repeat_call_threshold = v;
    }
    if let Some(v) = options.inspection_loop_threshold {
        turn.guard.inspection_loop_threshold = v;
    }
    if let Some(v) = options.fold_max_bytes {
        turn.fold.max_bytes = v;
    }
    if let Some(v) = options.fold_max_lines {
        turn.fold.max_lines = v;
    }
    turn.set_context_budget(
        options.context_token_budget.or(config.context_token_budget),
        options.compaction_high_watermark_tokens,
        options.compaction_low_watermark_tokens,
    );
    if let Some(v) = options.check_git_hygiene {
        turn.handover_hygiene.check_git_hygiene = v;
    }
    turn.handover_hygiene.allow_test_file_edits = options.allow_test_file_edits.unwrap_or_default();
    turn.system_prompt = options.system_prompt.or(turn.system_prompt);
    turn.mcp = config.mcp.clone();

    let mut provider = config.provider.clone();
    apply_endpoint(
        &mut provider,
        options.provider.as_deref(),
        options.base_url.as_deref(),
        options.wire_api.as_deref(),
        body.get("api_key").and_then(Value::as_str),
    );
    if let Some(model) = options.model {
        provider.model = model;
    }
    if let Some(value) = options.thinking {
        provider.thinking = normalize_thinking_option(&value)?;
    }
    provider.reasoning_effort = options.reasoning_effort.or(provider.reasoning_effort);
    provider.temperature = options.temperature.or(provider.temperature);
    provider.max_output_tokens = options.max_output_tokens.or(provider.max_output_tokens);
    turn.sync_generation(&mut provider);
    turn.model_id = provider.model.clone();
    turn.provider_name = provider.provider.clone();
    let driver = HttpModelDriver::new(provider).with_fallbacks(
        options
            .fallback_models
            .unwrap_or_else(|| config.fallback_models.clone()),
    );
    Ok((turn, permissions, driver))
}
