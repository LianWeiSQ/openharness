//! Workspace verification hooks. Only the fixed management tool is model-visible.
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use openharness_protocol::{
    ToolCall, ToolResult, domain_scope_allows, tool_error_class, valid_domain_scope,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    CustomToolRuntime, SecretRedactor, SubprocessError, SubprocessOutput, ToolContext,
    ToolExecError, ToolExecResult, ToolOutput, WorkspaceBoundary, classify_tool_error,
    command_boundary,
    custom_tool::{
        BOUNDARY, MANIFEST, MARKER, Update, Workspace, can_modify, check_path, digest, io_error,
        valid_name, write_new,
    },
    run_command_bounded, run_command_bounded_with_stdin,
};

pub const LIFECYCLE_HOOK_TOOL_ID: &str = "lifecycle_hook";
pub const HOOKS_MANIFEST_SCHEMA_VERSION: &str = "openharness.hooks_manifest.v1";
pub const HOOK_EVENT_SCHEMA_VERSION: &str = "openharness.hook_event.v1";
pub const DEFAULT_HOOKS_DIR: &str = ".openharness/hooks";
pub const MAX_HOOK_SOURCE_BYTES: usize = 32 * 1024;
pub const MAX_HOOKS_PER_WORKSPACE: usize = 16;
pub const DEFAULT_HOOK_PRIORITY: u32 = 100;
pub const MAX_HOOK_PRIORITY: u32 = 1000;
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 5_000;
pub const MAX_HOOK_TIMEOUT_MS: u64 = 15_000;
pub const MAX_HOOK_CAPTURE_BYTES: usize = 64 * 1024;
pub const MAX_HOOK_MESSAGE_CHARS: usize = 512;
pub const DEFAULT_MAX_BEFORE_FINISH_VETOES: u64 = 2;
pub const MAX_BEFORE_FINISH_VETOES_CAP: u64 = 5;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookPhase {
    PreToolUse,
    PostToolUse,
    BeforeFinish,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookDecisionKind {
    Allow,
    Block,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HookOutput {
    pub decision: HookDecisionKind,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub suggestion: Option<String>,
    #[serde(default)]
    pub append_warning: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleHookRecord {
    pub name: String,
    pub description: String,
    pub phase: HookPhase,
    #[serde(default)]
    pub target_tools: Vec<String>,
    pub priority: u32,
    pub runtime: CustomToolRuntime, // Python3 | Sh
    pub domain_scope: String,
    pub self_test_cmd: String,
    pub source_code: String,
    pub source_sha256: String,
    pub timeout_ms: u64,
    pub created_at_ms: u64,
    pub verified_self_test: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HooksManifest {
    pub schema_version: String, // must equal HOOKS_MANIFEST_SCHEMA_VERSION
    #[serde(default)]
    pub hooks: Vec<LifecycleHookRecord>,
}

const INVALID: &str = "invalid_lifecycle_hook_args";
const INTEGRITY: &str = "lifecycle_hook_integrity_mismatch";
const SECRET: &str = "secret_detected_in_lifecycle_hook";
const PROBE_FAILED: &str = "lifecycle_hook_protocol_probe_failed";

impl Default for HooksManifest {
    fn default() -> Self {
        Self {
            schema_version: HOOKS_MANIFEST_SCHEMA_VERSION.into(),
            hooks: Vec::new(),
        }
    }
}

impl HooksManifest {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != HOOKS_MANIFEST_SCHEMA_VERSION
            || self.hooks.len() > MAX_HOOKS_PER_WORKSPACE
        {
            return Err("invalid hooks manifest version or size");
        }
        let mut names = BTreeSet::new();
        for hook in &self.hooks {
            if !hook.verified_self_test || !names.insert(&hook.name) {
                return Err("unverified or duplicate lifecycle hook");
            }
            hook.validate()?;
        }
        Ok(())
    }
}

fn valid_target(name: &str) -> bool {
    name == "*"
        || (name != LIFECYCLE_HOOK_TOOL_ID
            && (2..=64).contains(&name.len())
            && name.as_bytes()[0].is_ascii_lowercase()
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b)))
}

// The hook protocol deliberately hides process diagnostics. Capture just the
// class here, before replacing the failure with a safe, fixed diagnostic.
fn hook_process(
    result: Result<SubprocessOutput, SubprocessError>,
) -> Result<SubprocessOutput, &'static str> {
    let out = result.map_err(|error| {
        let metadata = [("error_kind".into(), json!(error.error_kind()))].into();
        classify_tool_error(LIFECYCLE_HOOK_TOOL_ID, &error.to_string(), &metadata)
    })?;
    if out.returncode != 0 {
        let metadata = [("returncode".into(), json!(out.returncode))].into();
        return Err(classify_tool_error(
            LIFECYCLE_HOOK_TOOL_ID,
            &format!("{}\n{}", out.stdout, out.stderr),
            &metadata,
        ));
    }
    Ok(out)
}

impl LifecycleHookRecord {
    fn filename(&self) -> String {
        format!("{}.{}", self.name, self.runtime.extension())
    }

    fn validate(&self) -> Result<(), &'static str> {
        let mut targets = BTreeSet::new();
        if !valid_name(&self.name)
            || !valid_domain_scope(&self.domain_scope)
            || self.description.trim().is_empty()
            || self.description.chars().count() > 240
            || self.priority > MAX_HOOK_PRIORITY
            || !(500..=MAX_HOOK_TIMEOUT_MS).contains(&self.timeout_ms)
            || self.target_tools.is_empty() != (self.phase == HookPhase::BeforeFinish)
            || self.target_tools.len() > 16
            || self
                .target_tools
                .iter()
                .any(|t| !valid_target(t) || !targets.insert(t))
            || self.source_code.trim().is_empty()
            || self.source_code.len() > MAX_HOOK_SOURCE_BYTES
            || self.source_code.contains('\0')
            || self.self_test_cmd.trim().is_empty()
            || self.self_test_cmd.len() > 2048
            || self.self_test_cmd.contains('\0')
        {
            return Err(INVALID);
        }
        if digest(self.source_code.as_bytes()) != self.source_sha256 {
            return Err(INTEGRITY);
        }
        if SecretRedactor.redact_value(&json!(self)).1 != 0 {
            return Err(SECRET);
        }
        Ok(())
    }

    fn event(&self, action: &str) -> ToolOutput {
        let mut result = ToolOutput::new(&self.name, json!({
            "status":action,"name":self.name,"phase":self.phase,"domain_scope":self.domain_scope,
            "priority":self.priority,"runtime":self.runtime,"source_sha256":self.source_sha256
        }).to_string());
        result.metadata.extend([
            ("lifecycle_hook_event".into(), json!(action)),
            ("lifecycle_hook_name".into(), json!(self.name)),
            ("lifecycle_hook_phase".into(), json!(self.phase)),
            ("lifecycle_hook_scope".into(), json!(self.domain_scope)),
            ("runtime".into(), json!(self.runtime)),
            ("source_sha256".into(), json!(self.source_sha256)),
        ]);
        result
    }

    fn command(&self, ctx: &ToolContext, interpreter: &str) -> Command {
        let mut cmd = Command::new(interpreter);
        ctx.subprocess_env_policy.apply_to_command(&mut cmd);
        cmd.current_dir(&ctx.session_root)
            .env_remove("OPENHARNESS_TOOL_ARGS_JSON")
            .env_remove("OPENHARNESS_HOOK_SCRIPT")
            .env_remove("OPENHARNESS_HOOK_RUNTIME")
            .env_remove("OPENHARNESS_DOMAIN_SCOPE")
            .env("OPENHARNESS_HOOK_NAME", &self.name)
            .env("OPENHARNESS_HOOK_PHASE", self.phase.as_str());
        cmd
    }

    fn invoke(
        &self,
        ctx: &ToolContext,
        path: &Path,
        event: &[u8],
        probe: bool,
    ) -> Result<HookOutput, &'static str> {
        let mut cmd = self.command(ctx, self.runtime.interpreter());
        cmd.arg(path)
            .env("OPENHARNESS_DOMAIN_SCOPE", active_scope(ctx));
        let out = hook_process(run_command_bounded_with_stdin(
            &mut cmd,
            Some(event),
            Duration::from_millis(self.timeout_ms),
            MAX_HOOK_CAPTURE_BYTES,
        ))?;
        if out.stdout_truncated {
            return Err(tool_error_class::UNKNOWN);
        }
        let mut output: HookOutput =
            serde_json::from_str(&out.stdout).map_err(|_| tool_error_class::UNKNOWN)?;
        if probe
            && (SecretRedactor.redact_value(&json!(output)).1 != 0
                || SecretRedactor.redact(&out.stderr).count != 0
                || out.stderr_truncated)
        {
            return Err(tool_error_class::UNKNOWN);
        }
        for value in [
            &mut output.reason,
            &mut output.suggestion,
            &mut output.append_warning,
        ]
        .into_iter()
        .flatten()
        {
            *value = safe_text(value, MAX_HOOK_MESSAGE_CHARS);
        }
        Ok(output)
    }
}

impl Workspace {
    pub(crate) fn read_hooks(&self) -> ToolExecResult<HooksManifest> {
        let path = self.hooks.join(MANIFEST);
        if !check_path(&path, false).map_err(io_error)? {
            return Ok(HooksManifest::default());
        }
        let mut manifest: HooksManifest =
            serde_json::from_slice(&fs::read(path).map_err(io_error)?)
                .map_err(|_| ToolExecError::policy(INTEGRITY))?;
        manifest.validate().map_err(ToolExecError::policy)?;
        manifest
            .hooks
            .sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
        Ok(manifest)
    }

    pub(crate) fn prepare_hooks(
        &self,
        update: &mut Update,
        manifest: Option<&HooksManifest>,
        marker: Option<&str>,
    ) -> io::Result<()> {
        let dir = update.stage.join("hooks");
        fs::create_dir(&dir)?;
        if let Some(m) = manifest {
            m.validate().map_err(io::Error::other)?;
            for h in &m.hooks {
                write_new(&dir.join(h.filename()), h.source_code.as_bytes())?;
            }
            write_new(&dir.join(MANIFEST), &serde_json::to_vec_pretty(m)?)?;
        }
        if let Some(sha) = marker {
            write_new(&dir.join(MARKER), sha.as_bytes())?;
        }
        update.changes.push((self.hooks.clone(), Some(dir)));
        Ok(())
    }

    fn save_hooks(&self, mut update: Update, manifest: &HooksManifest) -> ToolExecResult<()> {
        let bytes =
            serde_json::to_vec_pretty(manifest).map_err(|_| ToolExecError::policy(INTEGRITY))?;
        update
            .file(self.hooks.join(MANIFEST), Some(&bytes))
            .map_err(io_error)?;
        update.commit().map_err(io_error)
    }
}

pub fn sync_workspace_hooks(root: &Path, manifest: &HooksManifest) -> io::Result<()> {
    let ws = Workspace::lock(root)?;
    let mut update = Update::new(&ws.root)?;
    ws.prepare_hooks(&mut update, Some(manifest), None)?;
    update.commit()
}

pub fn mount_workspace_hooks(root: &Path, manifest: &HooksManifest, sha: &str) -> io::Result<()> {
    let ws = Workspace::lock(root)?;
    if manifest.hooks.is_empty() && !check_path(&ws.hooks, true)? {
        return manifest.validate().map_err(io::Error::other);
    }
    let marker = ws.hooks.join(MARKER);
    if check_path(&marker, false)?
        && fs::read_to_string(marker)? == sha
        && (check_path(&ws.hooks.join(MANIFEST), false)? || manifest.hooks.is_empty())
    {
        return Ok(());
    }
    let mut update = Update::new(&ws.root)?;
    // An empty generation needs only the digest marker. Retain hot registrations
    // under that digest, without paying for manifest reads on hook-free turns.
    let contents = if manifest.hooks.is_empty() {
        manifest.validate().map_err(io::Error::other)?;
        None
    } else {
        Some(manifest)
    };
    ws.prepare_hooks(&mut update, contents, Some(sha))?;
    update.commit()
}

fn real_dirs(ws: &Workspace, staging: bool) -> bool {
    [
        ws.root.join(".openharness"),
        ws.hooks.clone(),
        ws.hooks.join(".staging"),
    ]
    .iter()
    .take(if staging { 3 } else { 2 })
    .all(|dir| matches!(check_path(dir, true), Ok(true)))
}

fn check_script(
    ws: &Workspace,
    path: &Path,
    hook: &LifecycleHookRecord,
    staging: bool,
) -> ToolExecResult<()> {
    let mismatch = || ToolExecError::policy(INTEGRITY);
    if !real_dirs(ws, staging) {
        return Err(mismatch());
    }
    let meta = fs::symlink_metadata(path).map_err(|_| mismatch())?;
    if !meta.is_file() || meta.len() != hook.source_code.len() as u64 {
        return Err(mismatch());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 || meta.mode() & 0o7777 != 0o644 {
            return Err(mismatch());
        }
    }
    if fs::read(path).map_err(|_| mismatch())? != hook.source_code.as_bytes() {
        return Err(mismatch());
    }
    Ok(())
}

fn enabled(ctx: &ToolContext) -> bool {
    ctx.allow_lifecycle_hooks
        && !ctx
            .command_policy
            .as_ref()
            .is_some_and(|p| p.is_tool_disabled(LIFECYCLE_HOOK_TOOL_ID))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    name: String,
    description: String,
    phase: HookPhase,
    #[serde(default)]
    target_tools: Vec<String>,
    priority: Option<u32>,
    runtime: CustomToolRuntime,
    domain_scope: Option<String>,
    self_test_cmd: String,
    source_code: Option<String>,
    script_path: Option<PathBuf>,
    timeout_ms: Option<u64>,
}

fn register(
    ctx: &ToolContext,
    ws: &Workspace,
    mut manifest: HooksManifest,
    args: Registration,
) -> ToolExecResult<ToolOutput> {
    let invalid = || ToolExecError::policy(INVALID);
    if !valid_name(&args.name) {
        return Err(invalid());
    }
    let active = ctx.active_domain_scope.as_deref();
    let scope = args
        .domain_scope
        .unwrap_or_else(|| active_scope(ctx).into());
    let old = manifest.hooks.iter().find(|h| h.name == args.name);
    if !can_modify(&scope, active) || old.is_some_and(|h| !can_modify(&h.domain_scope, active)) {
        return Err(ToolExecError::policy(
            "lifecycle_hook_scope_escalation_denied",
        ));
    }
    if old.is_none() && manifest.hooks.len() >= MAX_HOOKS_PER_WORKSPACE {
        return Err(ToolExecError::policy("lifecycle_hook_limit_exceeded"));
    }
    let previous = old
        .filter(|h| h.runtime != args.runtime)
        .map(LifecycleHookRecord::filename);
    let boundary = WorkspaceBoundary::with_config(&ws.root, ctx.boundary_config.clone());
    let source_code = match (args.source_code, args.script_path) {
        (Some(source), None) => source,
        (None, Some(path)) if path.is_relative() => {
            let file = boundary.resolve_file(path)?;
            let meta = fs::metadata(&file).map_err(io_error)?;
            if !meta.is_file() || meta.len() > MAX_HOOK_SOURCE_BYTES as u64 {
                return Err(invalid());
            }
            fs::read_to_string(file).map_err(|_| invalid())?
        }
        _ => return Err(invalid()),
    };
    let mut hook = LifecycleHookRecord {
        name: args.name,
        description: args.description,
        phase: args.phase,
        target_tools: args.target_tools,
        priority: args.priority.unwrap_or(DEFAULT_HOOK_PRIORITY),
        runtime: args.runtime,
        domain_scope: scope,
        self_test_cmd: args.self_test_cmd,
        source_sha256: digest(source_code.as_bytes()),
        source_code,
        timeout_ms: args.timeout_ms.unwrap_or(DEFAULT_HOOK_TIMEOUT_MS),
        created_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        verified_self_test: false,
    };
    hook.validate().map_err(ToolExecError::policy)?;
    if command_boundary::blocked(&hook.self_test_cmd, ctx.allow_workspace_delete).is_some() {
        return Err(ToolExecError::policy(BOUNDARY));
    }
    command_boundary::check(&hook.self_test_cmd, &ws.root, &boundary)?;
    let staging = ws.hooks.join(".staging");
    check_path(&staging, true).map_err(io_error)?;
    fs::create_dir_all(&staging).map_err(io_error)?;
    let staged = staging.join(format!(
        "{}.{}.{}",
        hook.name,
        std::process::id(),
        hook.runtime.extension()
    ));
    write_new(&staged, hook.source_code.as_bytes()).map_err(io_error)?;
    let result = (|| {
        let mut cmd = hook.command(ctx, "sh");
        cmd.arg("-c")
            .arg(&hook.self_test_cmd)
            .env("OPENHARNESS_HOOK_SCRIPT", &staged)
            .env("OPENHARNESS_HOOK_RUNTIME", hook.runtime.interpreter());
        hook_process(run_command_bounded(
            &mut cmd,
            Duration::from_millis(hook.timeout_ms),
            MAX_HOOK_CAPTURE_BYTES,
        ))
        .map_err(|class| {
            ToolExecError::rejection("lifecycle_hook_self_test_failed", Some(class))
        })?;
        check_script(ws, &staged, &hook, true)?;
        let probe = event(ctx, hook.phase, 0, None, None, "__probe__");
        hook.invoke(ctx, &staged, probe.as_bytes(), true)
            .map_err(|class| ToolExecError::rejection(PROBE_FAILED, Some(class)))?;
        // Both the self-test and the probe can change the script or its parents.
        check_script(ws, &staged, &hook, true)?;
        hook.verified_self_test = true;
        let mut update = Update::new(&ws.root).map_err(io_error)?;
        update.ensure_marker(&ws.hooks, ctx.agent_options.get("hooks_mount_sha256"))?;
        if let Some(name) = previous {
            update.file(ws.hooks.join(name), None).map_err(io_error)?;
        }
        let dest = ws.hooks.join(hook.filename());
        check_path(&dest, false).map_err(io_error)?;
        update.changes.push((dest, Some(staged.clone())));
        manifest.hooks.retain(|h| h.name != hook.name);
        let out = hook.event("registered");
        manifest.hooks.push(hook);
        ws.save_hooks(update, &manifest)?;
        Ok(out)
    })();
    if real_dirs(ws, true) {
        let _ = fs::remove_file(staged);
    }
    result
}

pub(super) fn execute(mut input: Value, ctx: &ToolContext) -> ToolExecResult<ToolOutput> {
    if !enabled(ctx) || !ctx.allow_lifecycle_hook_tool {
        return Err(ToolExecError::policy("lifecycle_hook_disabled"));
    }
    let ws = Workspace::lock(&ctx.session_root).map_err(io_error)?;
    let mut manifest = ws.read_hooks()?;
    let active = ctx.active_domain_scope.as_deref();
    let invalid = || ToolExecError::policy(INVALID);
    let args = input.as_object_mut().ok_or_else(invalid)?;
    if args.values().any(Value::is_null) {
        return Err(invalid());
    }
    match args.remove("action").as_ref().and_then(Value::as_str) {
        Some("register") => register(
            ctx,
            &ws,
            manifest,
            serde_json::from_value(input).map_err(|_| invalid())?,
        ),
        Some("list") if args.is_empty() => {
            let mut hooks = Vec::new();
            for h in manifest
                .hooks
                .iter()
                .filter(|h| domain_scope_allows(&h.domain_scope, active))
            {
                check_script(&ws, &ws.hooks.join(h.filename()), h, false)?;
                hooks.push(json!({
                    "name":h.name,"description":h.description,"phase":h.phase,"target_tools":h.target_tools,
                    "priority":h.priority,"runtime":h.runtime,"domain_scope":h.domain_scope,
                    "timeout_ms":h.timeout_ms,"source_sha256":h.source_sha256
                }));
            }
            Ok(ToolOutput::new(
                LIFECYCLE_HOOK_TOOL_ID,
                json!({"active_domain_scope":active,"hooks":hooks}).to_string(),
            ))
        }
        Some("remove") if args.len() == 1 => {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| valid_name(s))
                .ok_or_else(invalid)?;
            let index = manifest
                .hooks
                .iter()
                .position(|h| h.name == name)
                .ok_or_else(|| ToolExecError::policy("lifecycle_hook_not_found"))?;
            let removed = manifest.hooks.remove(index);
            if !can_modify(&removed.domain_scope, active) {
                return Err(ToolExecError::policy("lifecycle_hook_scope_denied"));
            }
            let mut update = Update::new(&ws.root).map_err(io_error)?;
            update
                .file(ws.hooks.join(removed.filename()), None)
                .map_err(io_error)?;
            ws.save_hooks(update, &manifest)?;
            Ok(removed.event("removed"))
        }
        _ => Err(invalid()),
    }
}

impl HookPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "pre_tool_use",
            Self::PostToolUse => "post_tool_use",
            Self::BeforeFinish => "before_finish",
        }
    }
}

fn active_scope(ctx: &ToolContext) -> &str {
    ctx.active_domain_scope.as_deref().unwrap_or("global")
}

fn safe_text(text: &str, limit: usize) -> String {
    SecretRedactor
        .redact_str(text)
        .chars()
        .take(limit)
        .collect()
}

// A missing call or result supplies the synthetic protocol probe, with the same
// shape and interpreter environment as a real invocation.
fn event(
    ctx: &ToolContext,
    phase: HookPhase,
    step: u64,
    call: Option<&ToolCall>,
    result: Option<&ToolResult>,
    final_text: &str,
) -> String {
    let mut value = json!({
        "schema_version":HOOK_EVENT_SCHEMA_VERSION, "phase":phase, "turn_step":step,
        "domain_scope":active_scope(ctx), "workspace_root":"."
    });
    if phase == HookPhase::BeforeFinish {
        value["final_text"] = json!(safe_text(final_text, 8192));
    } else {
        value["tool_id"] = json!(call.map_or("__probe__", |c| &c.name));
        value["call_id"] = json!(call.map_or("__probe__", |c| &c.call_id));
        value["arguments"] =
            call.map_or_else(|| json!({}), |c| SecretRedactor.redact_value(&c.input).0);
        if phase == HookPhase::PostToolUse {
            value["is_error"] = json!(result.is_some_and(|r| r.error.is_some()));
            let preview = result.map_or("", |r| r.error.as_ref().unwrap_or(&r.output));
            value["output_preview"] = json!(safe_text(preview, 4096));
        }
    }
    value.to_string()
}

/// One attempted invocation. Missing output always fails closed for veto phases.
pub struct HookInvocation {
    pub name: String,
    pub domain_scope: String,
    pub output: Option<HookOutput>,
    pub error_class: Option<&'static str>,
}

fn evaluate(
    ctx: &ToolContext,
    phase: HookPhase,
    step: u64,
    call: Option<&ToolCall>,
    result: Option<&ToolResult>,
    final_text: &str,
) -> Vec<HookInvocation> {
    if !enabled(ctx) || call.is_some_and(|c| c.name == LIFECYCLE_HOOK_TOOL_ID) {
        return Vec::new();
    }
    // No workspace lock, JSON construction or subprocess on the empty path.
    let path = ctx.session_root.join(DEFAULT_HOOKS_DIR).join(MANIFEST);
    if matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return Vec::new();
    }
    let loaded = Workspace::lock(&ctx.session_root)
        .map_err(io_error)
        .and_then(|ws| ws.read_hooks().map(|m| (ws, m)));
    let Ok((ws, manifest)) = loaded else {
        return vec![HookInvocation {
            name: "manifest".into(),
            domain_scope: active_scope(ctx).into(),
            output: None,
            error_class: Some(tool_error_class::UNKNOWN),
        }];
    };
    let mut attempts = Vec::new();
    let mut payload = None;
    for h in manifest.hooks.into_iter().filter(|h| {
        h.phase == phase
            && domain_scope_allows(&h.domain_scope, ctx.active_domain_scope.as_deref())
            && call.is_none_or(|c| h.target_tools.iter().any(|t| t == "*" || *t == c.name))
    }) {
        let path = ws.hooks.join(h.filename());
        let stdin =
            payload.get_or_insert_with(|| event(ctx, phase, step, call, result, final_text));
        let outcome = check_script(&ws, &path, &h, false)
            .map_err(|_| tool_error_class::UNKNOWN)
            .and_then(|_| h.invoke(ctx, &path, stdin.as_bytes(), false));
        let error_class = match &outcome {
            Err(class) => Some(*class),
            Ok(output) if output.decision == HookDecisionKind::Block => {
                Some(tool_error_class::HOOK_VETO)
            }
            Ok(_) => None,
        };
        let stop = phase != HookPhase::PostToolUse
            && !outcome
                .as_ref()
                .is_ok_and(|o| o.decision == HookDecisionKind::Allow);
        attempts.push(HookInvocation {
            name: h.name,
            domain_scope: h.domain_scope,
            output: outcome.ok(),
            error_class,
        });
        if stop {
            break;
        }
    }
    attempts
}

pub fn evaluate_pre_tool_hooks(
    ctx: &ToolContext,
    step: u64,
    call: &ToolCall,
) -> Vec<HookInvocation> {
    evaluate(ctx, HookPhase::PreToolUse, step, Some(call), None, "")
}

pub fn evaluate_post_tool_hooks(
    ctx: &ToolContext,
    step: u64,
    call: &ToolCall,
    result: &ToolResult,
) -> Vec<HookInvocation> {
    evaluate(
        ctx,
        HookPhase::PostToolUse,
        step,
        Some(call),
        Some(result),
        "",
    )
}

pub fn evaluate_before_finish_hooks(
    ctx: &ToolContext,
    step: u64,
    final_text: &str,
) -> Vec<HookInvocation> {
    evaluate(ctx, HookPhase::BeforeFinish, step, None, None, final_text)
}
