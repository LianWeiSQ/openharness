//! Lean single-binary CLI (`openharness`) for the OpenHarness Agent Runtime & Sidecar.

mod bundle_cmd;
mod config;
mod rbac;

use std::{
    env,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::{SystemTime, UNIX_EPOCH},
};

use openharness_core::{
    AllowAllApprovalGate, CloseoutSpec, DEFAULT_FOLD_HEAD_LINES, DEFAULT_FOLD_MAX_BYTES,
    DEFAULT_FOLD_MAX_LINES, DEFAULT_FOLD_TAIL_LINES, DEFAULT_INSPECTION_LOOP_THRESHOLD,
    DEFAULT_REMAINING_STEP_WARN_THRESHOLD, DEFAULT_REPEAT_CALL_THRESHOLD, DenyAllApprovalGate,
    HttpModelDriver, LangfuseExporter, TaskComplexity, TelemetryConfig, TelemetryCounters,
    TurnConfig, TurnLease, TurnStatus, parse_ruleset, run_leased_turn_with_exporter,
};
use openharness_http::{SidecarConfig, SidecarServer};

use openharness_provider::{
    ProviderRequestConfig, known_provider_ids, normalize_provider, provider_default_base_url,
    provider_default_model, provider_requires_api_key, resolve_api_key_from_env,
};
use openharness_session::{FileSessionStore, LeaseError, Session};
use openharness_tools::{Toolkit, mcp::load_mcp_config};
use serde_json::{Value, json};

pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");
pub const BIN_NAME: &str = "openharness";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CliOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutput {
    #[must_use]
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            exit_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    #[must_use]
    pub fn err(exit_code: i32, stderr: impl Into<String>) -> Self {
        Self {
            exit_code,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }
}

#[must_use]
pub fn run_cli(args: &[String]) -> CliOutput {
    let Some(command) = args.first() else {
        return CliOutput::ok(root_help());
    };
    if let Err(message) = validate_flags(command, &args[1..]) {
        return CliOutput::err(2, format!("{message}\n"));
    }
    if matches!(command.as_str(), "-h" | "--help" | "help") {
        return CliOutput::ok(root_help());
    }
    if matches!(args[0].as_str(), "-V" | "--version" | "version") {
        return CliOutput::ok(format!("{BIN_NAME} {VERSION}\n"));
    }

    match command.as_str() {
        "bundle" => bundle_cmd::run(&args[1..]),
        "init" => config::init(&args[1..]),
        "serve" => cmd_serve(&args[1..]),
        "run" => cmd_run(&args[1..]),
        "doctor" => cmd_doctor(&args[1..]),
        "session" => cmd_session(&args[1..]),
        other => CliOutput::err(2, format!("unknown command: `{other}`\n\n{}", root_help())),
    }
}

fn root_help() -> String {
    format!(
        "{BIN_NAME} {VERSION} - Embeddable Rust Agent Runtime & HTTP/SSE Sidecar\n\n\
Usage:\n  \
  {BIN_NAME} init    [options]          Create .openharness.toml in the workspace\n  \
  {BIN_NAME} serve   [options]          Start HTTP/SSE Agent Runtime Sidecar\n  \
  {BIN_NAME} run     \"<prompt>\" [opts]  Execute a single headless agent turn\n  \
  {BIN_NAME} doctor  [--format json]    Zero-secret runtime & configuration check\n  \
  {BIN_NAME} bundle <verify|rollback|resolve|route> [opts]  Verify, resolve, route or restore bundles\n  \
  {BIN_NAME} session <list|show|artifacts> [opts]  Inspect durable session ledger\n\n\
Run `{BIN_NAME} <command> --help` for command-specific flags.\n"
    )
}

fn serve_help() -> String {
    format!(
        "Usage: {BIN_NAME} serve [options]\n\n\
Options:\n  \
  --provider <name>       Provider id\n  \
  --model <id>            Default model identifier\n  \
  --thinking <mode>       enabled | disabled | auto | JSON object\n  \
  --reasoning-effort <n>  low | medium | high\n  \
  --temperature <n>       Sampling temperature (0 to 2)\n  \
  --max-steps <n>         Explicit step budget override\n  \
  --system-prompt <text>  Override the snapshot's base prompt\n  \
  --max-tokens <n>        Output token limit (alias --max-output-tokens)\n  \
  --base-url <url>        Override provider base URL\n  \
  --wire-api <mode>       chat_completions | responses\n  \
  --host <addr>           Bind address (default: 127.0.0.1)\n  \
  --port <port>           Bind port (default: 8787)\n  \
  --workspace <dir>       Workspace root directory (default: current directory)\n  \
  --session-root <dir>    Durable session ledger directory\n  \
  --tool-surface <slim|full>    Override the preset's model tool list\n  \
  --default-bash-timeout-ms <ms>  Default bash timeout (500..=600000, default 30000)\n  \
  --turn-timeout-ms <ms>  Cap bash calls by remaining turn time (minimum 1000)\n  \
  --strict                Enforce approvals (default, conflicts with sandbox)\n  \
  --sandbox               Shorthand for --preset sandbox (external isolation required)\n  \
  --preset <name>         guarded-fix (default) | repo-doctor | sandbox\n  \
  --context-budget <n>    Input token budget\n  \
  --fallback-model <id>   Backup model or JSON endpoint (repeatable)\n  \
  --bundle <dir>          Verify and load a snapshot directory\n  \
  --bundle-library <dir>  Load a verified bundle library (excludes --bundle)\n  \
  --domain-scope-hint <scope>  Optional routing hint\n  \
  --langfuse-host <url>   Override the Langfuse ingestion host\n  \
  --experience-store <path>   Legacy store path (does not enable recall)\n  \
  --no-experience             Disable recall\n  \
  --exp-threshold <0..1>      Minimum similarity (default 0.60)\n  \
  --exp-top-k <n>             Maximum references (default 1)\n  \
  --exp-max-chars-per-item <n>   Strategy character limit (default 200)\n  \
  --exp-placement <mode>      user_tail_guarded | system_head\n  \
  --no-exp-guardrail          Omit the historical reference warning\n  \
  --mcp-config <path>     Trusted MCP server JSON configuration\n  \
  --auth-token <token>    Optional Bearer / X-OpenHarness-Token secret\n  \
  --permission <ruleset>  plan_only | readonly | full (default: plan_only)\n"
    )
}

fn run_help() -> String {
    format!(
        "Usage: {BIN_NAME} run \"<prompt>\" [options]\n\n\
Options:\n  \
  --workspace <dir>       Workspace root directory (default: current directory)\n  \
  --session-root <dir>    Durable session ledger directory\n  \
  --tool-surface <slim|full>    Override the preset's model tool list\n  \
  --default-bash-timeout-ms <ms>  Default bash timeout (500..=600000, default 30000)\n  \
  --turn-timeout-ms <ms>  Cap bash calls by remaining turn time (minimum 1000)\n  \
  --strict                Enforce approvals (default, conflicts with sandbox)\n  \
  --sandbox               Shorthand for --preset sandbox (external isolation required)\n  \
  --preset <name>         guarded-fix (default) | repo-doctor | sandbox\n  \
  --context-budget <n>    Input token budget\n  \
  --fallback-model <id>   Backup model or JSON endpoint (repeatable)\n  \
  --bundle <dir>          Verify and load a snapshot directory\n  \
  --bundle-library <dir>  Load a verified bundle library (excludes --bundle)\n  \
  --domain-scope-hint <scope>  Optional routing hint\n  \
  --langfuse-host <url>   Override the Langfuse ingestion host\n  \
  --experience-store <path>   Legacy store path (does not enable recall)\n  \
  --no-experience             Disable recall\n  \
  --exp-threshold <0..1>      Minimum similarity (default 0.60)\n  \
  --exp-top-k <n>             Maximum references (default 1)\n  \
  --exp-max-chars-per-item <n>   Strategy character limit (default 200)\n  \
  --exp-placement <mode>      user_tail_guarded | system_head\n  \
  --no-exp-guardrail          Omit the historical reference warning\n  \
  --mcp-config <path>     Trusted MCP server JSON configuration\n  \
  --session <id>          Resume or target a specific session ID\n  \
  --provider <name>       Provider id (openai, anthropic, gemini, ...)\n  \
  --model <id>            Model identifier\n  \
  --thinking <mode>       enabled | disabled | auto | JSON object\n  \
  --reasoning-effort <n>  low | medium | high\n  \
  --temperature <n>       Sampling temperature (0 to 2)\n  \
  --max-steps <n>         Explicit step budget override\n  \
  --system-prompt <text>  Override the snapshot's base prompt\n  \
  --max-tokens <n>        Output token limit (alias --max-output-tokens)\n  \
  --base-url <url>        Override provider base URL\n  \
  --wire-api <mode>       chat_completions | responses (default: chat_completions)\n  \
  --complexity <tier>     quick | inspection | engineering | multi_file | benchmark\n  \
  --require-cmd <cmd>     Require a successful command before completion (repeatable)\n  \
  --require-file <path>   Required closeout deliverable file (repeatable)\n  \
  --permission <ruleset>  plan_only | readonly | full (default: plan_only)\n  \
  --yes                   Approve tools matching `ask` rules automatically\n  \
  --format <text|json>    Output format (default: text)\n"
    )
}

fn doctor_help() -> String {
    format!(
        "Usage: {BIN_NAME} doctor [options]\n\n\
Options:\n  \
  --format <text|json>    Output format (default: text)\n  \
  --workspace <dir>       Workspace root directory (default: current directory)\n  \
  --tool-surface <slim|full>    Override the preset's model tool list\n  \
  --default-bash-timeout-ms <ms>  Default bash timeout (500..=600000, default 30000)\n  \
  --turn-timeout-ms <ms>  Cap bash calls by remaining turn time (minimum 1000)\n  \
  --strict                Enforce approvals (default, conflicts with sandbox)\n  \
  --sandbox               Shorthand for --preset sandbox (external isolation required)\n  \
  --preset <name>         Inspect a specific scenario preset\n  \
  --bundle <dir>          Verify and load a snapshot directory\n  \
  --bundle-library <dir>  Load a verified bundle library (excludes --bundle)\n  \
  --domain-scope-hint <scope>  Optional routing hint\n  \
  --langfuse-host <url>   Override the Langfuse ingestion host\n  \
  --mcp-config <path>     Optional MCP JSON config file to validate\n"
    )
}

fn session_help() -> String {
    format!(
        "Usage: {BIN_NAME} session <list|show <id>|artifacts <id>> [options]\n\n\
Options:\n  \
  --session-root <dir>    Durable session ledger directory\n  \
  --workspace <dir>       Workspace root directory (default: current directory)\n  \
  --format <text|json>    Output format (default: text)\n"
    )
}

fn cmd_serve(args: &[String]) -> CliOutput {
    if has_help(args) {
        return CliOutput::ok(serve_help());
    }
    let workspace = flag_value(args, "--workspace")
        .map(PathBuf::from)
        .unwrap_or_else(default_workspace);
    let settings = match config::Settings::load(&workspace, args) {
        Ok(settings) => settings,
        Err(e) => return CliOutput::err(2, format!("{e}\n")),
    };
    let mut cfg = SidecarConfig::new(&workspace);
    cfg.bundle_manifest_sha256 = settings.cluster.digest();
    cfg.bundle_library = settings.cluster.library;
    cfg.domain_scope_hint = flag_value(args, "--domain-scope-hint");
    cfg.runtime_policy = settings.cluster.runtime_policy;
    cfg.strict = settings.cluster.strict;
    cfg.tool_surface = settings.cluster.tool_surface;
    cfg.default_bash_timeout_ms = settings.cluster.default_bash_timeout_ms;
    cfg.turn_timeout_ms = settings.cluster.turn_timeout_ms;
    cfg.parent_sha256 = settings
        .cluster
        .manifest
        .as_ref()
        .and_then(|m| m.parent_sha256.clone());
    cfg.bundle_identity = settings.cluster.manifest.map(|m| (m.bundle_id, m.version));
    cfg.command_policy = settings.cluster.policy;
    cfg.experience_bank = settings.cluster.bank;
    cfg.bundled_tools = settings.cluster.bundled_tools;
    cfg.bundled_hooks = settings.cluster.bundled_hooks;
    cfg.provider = settings.provider;
    cfg.fallback_models = settings.fallbacks;
    cfg.preset = settings
        .cluster
        .snapshot
        .preset
        .as_ref()
        .map(|p| p.name.clone());
    cfg.snapshot = settings.cluster.snapshot;
    cfg.max_steps = settings.max_steps;
    cfg.system_prompt = settings.system_prompt;
    cfg.context_token_budget = settings.context_budget;
    cfg.mcp = settings.mcp;
    cfg.telemetry = settings.telemetry;
    cfg.experience = settings.experience;
    cfg.disable_experience = settings.disable_experience;
    cfg.experience_store = settings.experience_store;
    if let Some(host) = flag_value(args, "--host") {
        cfg.host = host;
    }
    if let Some(port_raw) = flag_value(args, "--port") {
        match port_raw.parse::<u16>() {
            Ok(port) => cfg.port = port,
            Err(err) => return CliOutput::err(2, format!("invalid --port `{port_raw}`: {err}\n")),
        }
    }
    if let Some(session_root) = flag_value(args, "--session-root") {
        cfg.session_root = PathBuf::from(session_root);
    }
    cfg.auth_token = flag_value(args, "--auth-token").or_else(|| {
        env::var("OPENHARNESS_SERVER_TOKEN")
            .ok()
            .filter(|v| !v.is_empty())
    });
    if let Some(perm) = flag_value(args, "--permission") {
        match parse_ruleset(&perm) {
            Some(ruleset) => cfg.permission_override = Some(ruleset),
            None => {
                return CliOutput::err(
                    2,
                    format!(
                        "unsupported --permission `{perm}` (expected plan_only|readonly|full)\n"
                    ),
                );
            }
        }
    }

    match SidecarServer::serve_forever(cfg) {
        Ok(()) => CliOutput::ok(""),
        Err(err) => CliOutput::err(1, format!("sidecar server error: {err}\n")),
    }
}

fn cmd_run(args: &[String]) -> CliOutput {
    if has_help(args) {
        return CliOutput::ok(run_help());
    }
    let prompt = positional_prompt(args);
    if prompt.is_empty() {
        return CliOutput::err(2, format!("missing prompt argument\n\n{}", run_help()));
    }

    let workspace = flag_value(args, "--workspace")
        .map(PathBuf::from)
        .unwrap_or_else(default_workspace);
    let session_root = flag_value(args, "--session-root")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.join(".openharness").join("sessions"));
    let format = flag_value(args, "--format").unwrap_or_else(|| "text".to_string());

    let settings = match config::Settings::load(&workspace, args) {
        Ok(settings) => settings,
        Err(e) => return CliOutput::err(2, format!("{e}\n")),
    };
    let mut provider_cfg = settings.provider;
    let complexity = match flag_value(args, "--complexity") {
        Some(raw) => match TaskComplexity::parse(&raw) {
            Some(tier) => Some(tier),
            None => {
                return CliOutput::err(
                    2,
                    format!(
                        "invalid --complexity `{raw}` (expected quick|inspection|engineering|multi_file|benchmark)\n"
                    ),
                );
            }
        },
        None => None,
    };
    let ruleset = match flag_value(args, "--permission") {
        Some(raw) => match parse_ruleset(&raw) {
            Some(r) => Some(r),
            None => {
                return CliOutput::err(2, format!("invalid --permission `{raw}`\n"));
            }
        },
        None => None,
    };
    let auto_approve = args.iter().any(|a| a == "--yes" || a == "-y");
    let required_files = repeated_flag_values(args, "--require-file");

    if let Err(err) = provider_cfg.preflight() {
        return CliOutput::err(1, format!("provider error: {err}\n"));
    }
    let store = FileSessionStore::new(&session_root);
    let session_id = flag_value(args, "--session").unwrap_or_else(|| format!("sess_{}", now_ms()));
    let turn_id = format!("turn_{}_{}", now_ms(), std::process::id());
    let lease = match TurnLease::acquire(&store, &session_id, &turn_id) {
        Ok(lease) => lease,
        Err(e @ LeaseError::LeaseConflict { .. }) => {
            return CliOutput::err(1, format!("lease_conflict: {e}\n"));
        }
        Err(e) => return CliOutput::err(1, format!("session lease error: {e}\n")),
    };
    let mut session = match store.load_session(&session_id) {
        Ok(session) => session,
        Err(e) if e.to_string().starts_with("Session state not found:") => {
            Session::new(&session_id, &workspace)
        }
        Err(e) => return CliOutput::err(1, format!("cannot resume session: {e}\n")),
    };
    let mut turn_cfg = TurnConfig::new(&workspace, &session.id, &turn_id, &prompt);
    if let Err(e) = turn_cfg.apply_snapshot(&settings.cluster.snapshot) {
        return CliOutput::err(2, format!("{e}\n"));
    }
    turn_cfg.strict = settings.cluster.strict;
    turn_cfg.tool_surface = settings.cluster.tool_surface;
    turn_cfg.default_bash_timeout_ms = settings.cluster.default_bash_timeout_ms;
    turn_cfg.turn_timeout_ms = settings.cluster.turn_timeout_ms;
    turn_cfg.parent_sha256 = settings
        .cluster
        .manifest
        .as_ref()
        .and_then(|m| m.parent_sha256.clone());
    turn_cfg.bundle_manifest_sha256 = settings.cluster.digest();
    turn_cfg.command_policy = settings.cluster.policy;
    turn_cfg.experience_bank = settings.cluster.bank;
    turn_cfg.bundled_tools = settings.cluster.bundled_tools;
    turn_cfg.bundled_hooks = settings.cluster.bundled_hooks;
    turn_cfg.provider_name = provider_cfg.provider.clone();
    turn_cfg.model_id = provider_cfg.model.clone();
    if let Some(ruleset) = ruleset {
        turn_cfg.permission_ruleset = ruleset;
    }
    turn_cfg.experience = settings.experience;
    let runtime_policy = if let Some(library) = settings.cluster.library {
        let hint = flag_value(args, "--domain-scope-hint");
        match library.prepare_turn(&mut turn_cfg, &session_root, hint.as_deref()) {
            Ok(runtime) => runtime,
            Err(e) => return CliOutput::err(2, format!("{e}\n")),
        }
    } else {
        settings.cluster.runtime_policy
    };
    if settings.disable_experience {
        turn_cfg.experience.enabled = false;
    }
    turn_cfg.set_budget(complexity, settings.max_steps);
    turn_cfg.system_prompt = settings.system_prompt.or(turn_cfg.system_prompt);
    if let Some(runtime) = runtime_policy {
        runtime.apply(&mut turn_cfg);
    }
    turn_cfg.guard.closeout = CloseoutSpec {
        required_files,
        required_commands: repeated_flag_values(args, "--require-cmd"),
    };
    turn_cfg.set_context_budget(settings.context_budget, None, None);
    turn_cfg.sync_generation(&mut provider_cfg);
    turn_cfg.mcp = settings.mcp;
    turn_cfg.experience_store = settings.experience_store;
    let toolkit = Toolkit::with_builtins();
    let permissions = turn_cfg.permissions();
    let mut driver = HttpModelDriver::new(provider_cfg).with_fallbacks(settings.fallbacks);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut allow_gate = AllowAllApprovalGate;
    let mut deny_gate = DenyAllApprovalGate;
    let gate: &mut dyn openharness_core::ApprovalGate = if auto_approve {
        &mut allow_gate
    } else {
        &mut deny_gate
    };

    let exporter = LangfuseExporter::new(&settings.telemetry);
    let result = run_leased_turn_with_exporter(
        &turn_cfg,
        &store,
        &mut session,
        permissions,
        &toolkit,
        &mut driver,
        gate,
        &cancel,
        &mut |_| {},
        lease.lease(),
        &exporter,
    );
    drop(lease);
    let counters = exporter.shutdown();
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(err) => return CliOutput::err(1, format!("turn error: {err}\n")),
    };

    let exit_code = match outcome.status {
        TurnStatus::Completed => 0,
        TurnStatus::Incomplete => 3,
        TurnStatus::Cancelled => 130,
        TurnStatus::Failed => 1,
    };

    if format == "json" {
        let mut report = json!(outcome);
        counters.attach(&mut report);
        let out = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string());
        CliOutput {
            exit_code,
            stdout: format!("{out}\n"),
            stderr: String::new(),
        }
    } else {
        let mut stdout = String::new();
        if !outcome.answer.is_empty() {
            stdout.push_str(&outcome.answer);
            if !stdout.ends_with('\n') {
                stdout.push('\n');
            }
        }
        let mut stderr = String::new();
        if let Some(err) = &outcome.error {
            stderr.push_str(&format!("error: {err}\n"));
        }
        for warn in &outcome.warnings {
            stderr.push_str(&format!("warning [{}]: {}\n", warn.code, warn.message));
        }
        CliOutput {
            exit_code,
            stdout,
            stderr,
        }
    }
}

/// Zero-secret environment and configuration self-check (`openharness doctor`).
#[must_use]
pub fn build_doctor_payload(workspace: &Path, mcp_config_path: Option<&Path>) -> Value {
    let mut payload = doctor_payload(
        workspace,
        mcp_config_path,
        &config::telemetry(workspace, &[]).unwrap_or_default(),
    );
    match config::ClusterSettings::doctor(workspace, &[]) {
        Ok(cluster) => cluster.attach_summary(&mut payload),
        Err(_) => payload["ok"] = json!(false),
    }
    payload
}

fn doctor_payload(
    workspace: &Path,
    mcp_config_path: Option<&Path>,
    telemetry: &TelemetryConfig,
) -> Value {
    let provider_cfg = ProviderRequestConfig::from_env();
    let provider_id =
        normalize_provider(Some(&provider_cfg.provider)).unwrap_or_else(|_| "openai".to_string());
    let key_configured = resolve_api_key_from_env(&provider_id).is_some();
    let key_required = provider_requires_api_key(&provider_id).unwrap_or(true);
    let base_url = provider_cfg
        .base_url
        .clone()
        .or_else(|| provider_default_base_url(&provider_id).ok().flatten())
        .unwrap_or_default();
    let default_model = provider_default_model(&provider_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| provider_cfg.model.clone());

    let toolkit = Toolkit::with_builtins();
    let builtin_tools: Vec<String> = toolkit
        .registry
        .tool_schemas("local")
        .into_iter()
        .map(|tool| tool.name)
        .collect();

    let mcp_status = match mcp_config_path {
        Some(path) => match load_mcp_config(&path.to_string_lossy()) {
            Ok(cfg) => json!({
                "configured": true,
                "valid": true,
                "server_count": cfg.servers.len(),
                "enabled_servers": cfg.servers.iter().filter(|s| s.enabled).count(),
            }),
            Err(err) => json!({
                "configured": true,
                "valid": false,
                "error": err,
            }),
        },
        None => json!({
            "configured": false,
            "valid": true,
            "server_count": 0,
            "enabled_servers": 0,
        }),
    };

    let mut report = json!({
        "ok": true,
        "telemetry":telemetry.diagnostic(),
        "binary": BIN_NAME,
        "version": VERSION,
        "workspace": workspace.to_string_lossy(),
        "provider": {
            "active": provider_id,
            "model": provider_cfg.model,
            "default_model": default_model,
            "base_url": base_url,
            "wire_api": provider_cfg.wire_api,
            "api_key_required": key_required,
            "api_key_configured": key_configured,
            "supported_providers": known_provider_ids(),
        },
        "tools": {
            "builtin_count": builtin_tools.len(),
            "builtins": builtin_tools,
        },
        "mcp": mcp_status,
        "guard_defaults": {
            "complexity": TaskComplexity::Engineering.as_str(),
            "step_budgets": {
                "quick": TaskComplexity::Quick.default_max_steps(),
                "inspection": TaskComplexity::Inspection.default_max_steps(),
                "engineering": TaskComplexity::Engineering.default_max_steps(),
                "multi_file": TaskComplexity::MultiFile.default_max_steps(),
                "benchmark": TaskComplexity::Benchmark.default_max_steps(),
            },
            "remaining_step_warn_threshold": DEFAULT_REMAINING_STEP_WARN_THRESHOLD,
            "repeat_call_threshold": DEFAULT_REPEAT_CALL_THRESHOLD,
            "inspection_loop_threshold": DEFAULT_INSPECTION_LOOP_THRESHOLD,
        },
        "context_pack_defaults": {
            "fold_max_bytes": DEFAULT_FOLD_MAX_BYTES,
            "fold_max_lines": DEFAULT_FOLD_MAX_LINES,
            "fold_head_lines": DEFAULT_FOLD_HEAD_LINES,
            "fold_tail_lines": DEFAULT_FOLD_TAIL_LINES,
        },
    });
    TelemetryCounters::default().attach(&mut report);
    report
}

fn cmd_doctor(args: &[String]) -> CliOutput {
    if has_help(args) {
        return CliOutput::ok(doctor_help());
    }
    let workspace = flag_value(args, "--workspace")
        .map(PathBuf::from)
        .unwrap_or_else(default_workspace);
    let mcp_path = flag_value(args, "--mcp-config").map(PathBuf::from);
    let format = flag_value(args, "--format").unwrap_or_else(|| "text".to_string());
    let telemetry = match config::telemetry(&workspace, args) {
        Ok(cfg) => cfg,
        Err(e) => return CliOutput::err(2, format!("{e}\n")),
    };
    let mut payload = doctor_payload(&workspace, mcp_path.as_deref(), &telemetry);
    match config::ClusterSettings::doctor(&workspace, args) {
        Ok(cluster) => cluster.attach_summary(&mut payload),
        Err(e) => {
            let mut output = CliOutput::err(2, format!("{e}\n"));
            if format == "json" && e.starts_with("bundle verification failed:") {
                let report = json!({"ok":false,"bundle":{"verified":false,"files":[]},"error":e});
                output.stdout = format!("{report}\n");
            }
            return output;
        }
    }

    if format == "json" {
        let body = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
        CliOutput::ok(format!("{body}\n"))
    } else {
        let provider = &payload["provider"];
        let tools = &payload["tools"];
        let guard = &payload["guard_defaults"];
        let fold = &payload["context_pack_defaults"];
        let mcp = &payload["mcp"];
        let mut text = format!(
            "{BIN_NAME} {VERSION}\n\
workspace: {}\n\
telemetry: configured={} langfuse_host={}\n\
provider: {} (model={}, wire_api={}, api_key_configured={})\n\
tools: {} built-in ({}), tool_surface={}\n\
mcp: configured={} valid={} servers={}\n\
guard: default_complexity={} engineering_steps={} warn_threshold={} repeat_threshold={} inspection_threshold={}\n\
context_pack: fold_max_bytes={} fold_max_lines={}\n",
            payload["workspace"].as_str().unwrap_or("."),
            payload["telemetry"]["configured"]
                .as_bool()
                .unwrap_or(false),
            payload["telemetry"]["langfuse_host"].as_str().unwrap_or(""),
            provider["active"].as_str().unwrap_or("openai"),
            provider["model"].as_str().unwrap_or(""),
            provider["wire_api"].as_str().unwrap_or(""),
            provider["api_key_configured"].as_bool().unwrap_or(false),
            tools["builtin_count"].as_u64().unwrap_or(0),
            tools["builtins"]
                .as_array()
                .map(|arr| arr
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "))
                .unwrap_or_default(),
            payload["tool_surface"].as_str().unwrap_or_default(),
            mcp["configured"].as_bool().unwrap_or(false),
            mcp["valid"].as_bool().unwrap_or(true),
            mcp["server_count"].as_u64().unwrap_or(0),
            guard["complexity"].as_str().unwrap_or("engineering"),
            guard["step_budgets"]["engineering"].as_u64().unwrap_or(24),
            guard["remaining_step_warn_threshold"].as_u64().unwrap_or(2),
            guard["repeat_call_threshold"].as_u64().unwrap_or(3),
            guard["inspection_loop_threshold"].as_u64().unwrap_or(5),
            fold["fold_max_bytes"].as_u64().unwrap_or(16384),
            fold["fold_max_lines"].as_u64().unwrap_or(200),
        );
        if let Some(files) = payload["bundle"]["files"].as_array() {
            let bundle = &payload["bundle"];
            text.push_str(&format!(
                "bundle: {} verified={} sha256={}\n",
                bundle["schema_version"].as_str().unwrap_or_default(),
                bundle["verified"],
                bundle["bundle_sha256"].as_str().unwrap_or_default()
            ));
            for file in files {
                text.push_str(&format!(
                    "  {} role={} bytes={} sha256={}\n",
                    file["path"].as_str().unwrap_or_default(),
                    file["role"].as_str().unwrap_or_default(),
                    file["bytes"],
                    file["sha256"].as_str().unwrap_or_default()
                ));
            }
        }
        CliOutput::ok(text)
    }
}

fn cmd_session(args: &[String]) -> CliOutput {
    if args.is_empty() || has_help(args) {
        return CliOutput::ok(session_help());
    }
    let workspace = flag_value(args, "--workspace")
        .map(PathBuf::from)
        .unwrap_or_else(default_workspace);
    let session_root = flag_value(args, "--session-root")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.join(".openharness").join("sessions"));
    let format = flag_value(args, "--format").unwrap_or_else(|| "text".to_string());
    let store = FileSessionStore::new(&session_root);

    match args[0].as_str() {
        "list" => {
            let mut items = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&session_root) {
                for entry in entries.flatten() {
                    if !entry.path().is_dir() {
                        continue;
                    }
                    let id = entry.file_name().to_string_lossy().to_string();
                    if id.starts_with('.') {
                        continue;
                    }
                    if let Ok(session) = store.load_session(&id) {
                        items.push(json!({
                            "session_id": session.id,
                            "status": format!("{:?}", session.status).to_ascii_lowercase(),
                            "message_count": session.messages.len(),
                        }));
                    }
                }
            }
            items.sort_by(|a, b| {
                b["updated_at_ms"]
                    .as_u64()
                    .cmp(&a["updated_at_ms"].as_u64())
            });
            if format == "json" {
                let out = serde_json::to_string_pretty(&json!({"sessions": items}))
                    .unwrap_or_else(|_| "{}".to_string());
                CliOutput::ok(format!("{out}\n"))
            } else if items.is_empty() {
                CliOutput::ok("No sessions found.\n")
            } else {
                let mut out = String::new();
                for item in items {
                    out.push_str(&format!(
                        "{}\tstatus={}\tmessages={}\n",
                        item["session_id"].as_str().unwrap_or(""),
                        item["status"].as_str().unwrap_or(""),
                        item["message_count"].as_u64().unwrap_or(0),
                    ));
                }
                CliOutput::ok(out)
            }
        }
        "show" => {
            let Some(session_id) = args.get(1).filter(|s| !s.starts_with('-')) else {
                return CliOutput::err(2, "usage: openharness session show <session_id>\n");
            };
            match store.load_session(session_id) {
                Ok(session) => {
                    let payload = json!({
                        "session_id": session.id,
                        "workspace": session.directory.to_string_lossy(),
                        "messages": session.messages,
                        "metadata": session.metadata,
                    });
                    if format == "json" {
                        let out = serde_json::to_string_pretty(&payload)
                            .unwrap_or_else(|_| "{}".to_string());
                        CliOutput::ok(format!("{out}\n"))
                    } else {
                        let mut out = format!(
                            "session: {} (messages={})\n",
                            session.id,
                            session.messages.len()
                        );
                        for msg in &session.messages {
                            out.push_str(&format!("[{:?}] {}\n", msg.role, msg.content));
                        }
                        CliOutput::ok(out)
                    }
                }
                Err(err) => CliOutput::err(1, format!("session not found ({session_id}): {err}\n")),
            }
        }
        "artifacts" => {
            let Some(session_id) = args.get(1).filter(|s| !s.starts_with('-')) else {
                return CliOutput::err(2, "usage: openharness session artifacts <session_id>\n");
            };
            match store.list_artifacts(session_id) {
                Ok(records) => {
                    if format == "json" {
                        let out = serde_json::to_string_pretty(&json!({"artifacts": records}))
                            .unwrap_or_else(|_| "{}".to_string());
                        CliOutput::ok(format!("{out}\n"))
                    } else if records.is_empty() {
                        CliOutput::ok("No folded artifacts for this session.\n")
                    } else {
                        let mut out = String::new();
                        for rec in records {
                            out.push_str(&format!(
                                "{}\ttool={}\tbytes={}\tlines={}\n",
                                rec.artifact_id, rec.tool_name, rec.bytes, rec.lines
                            ));
                        }
                        CliOutput::ok(out)
                    }
                }
                Err(err) => CliOutput::err(1, format!("failed to list artifacts: {err}\n")),
            }
        }
        other => CliOutput::err(
            2,
            format!(
                "unknown session subcommand: `{other}`\n\n{}",
                session_help()
            ),
        ),
    }
}

// Some(true) means a value is required. An unrecognized flag must never
// fall through to a live provider request or change the positional prompt.
fn flag_spec(command: &str, name: &str) -> Option<bool> {
    match (command, name) {
        (
            "bundle",
            "--bundle"
            | "--to-bundle"
            | "--workspace"
            | "--expected-sha256"
            | "--format"
            | "--library"
            | "--prompt"
            | "--quarantine-file"
            | "--quarantined"
            | "--domain-scope-hint",
        ) => Some(true),
        ("bundle", "--strict") => Some(false),
        ("init" | "run" | "serve" | "doctor", "--strict" | "--sandbox") => Some(false),
        ("run" | "serve", "--no-experience" | "--no-exp-guardrail") => Some(false),
        (_, "-h" | "--help") | ("run", "-y" | "--yes") | ("init", "--force") => Some(false),
        ("init" | "run" | "serve" | "doctor" | "session", "--workspace")
        | ("init" | "run" | "serve" | "doctor", "--preset")
        | (
            "run" | "serve" | "doctor",
            "--tool-surface" | "--default-bash-timeout-ms" | "--turn-timeout-ms",
        )
        | ("run" | "serve" | "doctor", "--bundle" | "--bundle-library" | "--domain-scope-hint")
        | ("init", "--namespace")
        | ("session" | "run" | "serve", "--session-root")
        | ("session" | "doctor" | "run", "--format")
        | ("doctor" | "run" | "serve", "--mcp-config" | "--langfuse-host")
        | (
            "run" | "serve",
            "--provider"
            | "--model"
            | "--thinking"
            | "--reasoning-effort"
            | "--temperature"
            | "--max-tokens"
            | "--max-output-tokens"
            | "--base-url"
            | "--wire-api"
            | "--context-budget"
            | "--system-prompt"
            | "--max-steps"
            | "--fallback-model"
            | "--permission"
            | "--experience-store"
            | "--exp-threshold"
            | "--exp-top-k"
            | "--exp-max-chars-per-item"
            | "--exp-max-chars"
            | "--exp-placement",
        )
        | ("run", "--session" | "--complexity" | "--require-file" | "--require-cmd")
        | ("serve", "--host" | "--port" | "--auth-token") => Some(true),
        _ => None,
    }
}

fn validate_flags(command: &str, args: &[String]) -> Result<(), String> {
    let mut iter = args.iter();
    let mut seen = std::collections::BTreeSet::new();
    let bundle_command = if command == "bundle" && !has_help(args) {
        match iter.next().map(String::as_str) {
            Some(sub @ ("verify" | "rollback" | "resolve" | "route")) => Some(sub),
            _ => {
                return Err(
                    "usage: openharness bundle <verify|rollback|resolve|route> [options]".into(),
                );
            }
        }
    } else {
        None
    };
    while let Some(arg) = iter.next() {
        if !arg.starts_with('-') {
            if bundle_command.is_some() {
                return Err("unexpected bundle argument".into());
            }
            continue;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        if let Some(sub) = bundle_command {
            if !seen.insert(flag) && flag != "--quarantined" {
                return Err(format!("duplicate {flag}"));
            }
            if !matches!(
                (sub, flag),
                (_, "--format")
                    | ("verify", "--bundle" | "--strict")
                    | ("resolve", "--library" | "--bundle" | "--strict")
                    | (
                        "route",
                        "--library"
                            | "--workspace"
                            | "--prompt"
                            | "--domain-scope-hint"
                            | "--quarantine-file"
                            | "--quarantined"
                            | "--strict"
                    )
                    | (
                        "rollback",
                        "--workspace" | "--to-bundle" | "--expected-sha256"
                    )
            ) {
                return Err(format!("invalid flag for bundle {sub}: {flag}"));
            }
        }
        match flag_spec(command, flag) {
            None => return Err(format!("unknown flag for {command}: {flag}")),
            Some(false) if inline.is_some() => return Err(format!("{flag} does not take a value")),
            Some(false) => continue,
            Some(true) => {}
        }
        let value = inline
            .or_else(|| iter.next().map(String::as_str))
            .filter(|v| !v.trim().is_empty() && (inline.is_some() || !v.starts_with('-')))
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match flag {
            "--tool-surface" if openharness_core::ToolSurface::parse(value).is_none() => {
                return Err("invalid --tool-surface (expected slim or full)".into());
            }
            "--default-bash-timeout-ms" | "--turn-timeout-ms" => {
                let ms = value.parse().map_err(|_| format!("invalid {flag}"))?;
                openharness_tools::validate_timeouts(
                    (flag == "--default-bash-timeout-ms").then_some(ms),
                    (flag == "--turn-timeout-ms").then_some(ms),
                )?;
            }
            "--domain-scope-hint" if !openharness_protocol::valid_domain_scope(value) => {
                return Err("invalid --domain-scope-hint".into());
            }
            "--quarantined" if !openharness_core::valid_bundle_sha256(value) => {
                return Err("invalid --quarantined SHA-256".into());
            }
            "--thinking" => {
                config::parse_thinking(value)?;
            }
            "--reasoning-effort" => config::check_generation(Some(value), None, None)?,
            "--temperature" => config::check_generation(
                None,
                Some(value.parse().map_err(|_| "invalid --temperature")?),
                None,
            )?,
            "--max-tokens" | "--max-output-tokens" => config::check_generation(
                None,
                None,
                Some(value.parse().map_err(|_| "invalid --max-tokens")?),
            )?,
            "--format" if !matches!(value, "text" | "json") => {
                return Err("invalid --format (expected text or json)".into());
            }
            "--wire-api" if !matches!(value, "chat_completions" | "responses") => {
                return Err("invalid --wire-api (expected chat_completions or responses)".into());
            }
            _ => {}
        }
    }
    Ok(())
}

fn has_help(args: &[String]) -> bool {
    args.iter().any(|a| a == "-h" || a == "--help")
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            return args.get(i + 1).cloned();
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{flag}=")) {
            return Some(rest.to_string());
        }
        i += 1;
    }
    None
}

fn repeated_flag_values(args: &[String], flag: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag
            && let Some(val) = args.get(i + 1)
        {
            values.push(val.clone());
            i += 2;
            continue;
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{flag}=")) {
            values.push(rest.to_string());
        }
        i += 1;
    }
    values
}

fn positional_prompt(args: &[String]) -> String {
    let mut positionals = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if flag_spec("run", arg) == Some(true) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        positionals.push(arg.as_str());
        i += 1;
    }
    positionals.join(" ")
}

fn default_workspace() -> PathBuf {
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
