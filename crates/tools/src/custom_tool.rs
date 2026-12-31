//! Workspace-local synthesized tools. Only this fixed dispatcher is a model tool.
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use openharness_protocol::{ToolSchema, domain_scope_allows, valid_domain_scope};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    DEFAULT_SUBPROCESS_MAX_CAPTURE_BYTES, SecretRedactor, SubprocessError, SubprocessOutput,
    ToolContext, ToolExecError, ToolExecResult, ToolOutput, Toolkit, WorkspaceBoundary,
    command_boundary, run_command_bounded, run_command_bounded_with_stdin,
};

pub const CUSTOM_TOOL_ID: &str = "custom_tool";
pub const TOOLS_MANIFEST_SCHEMA_VERSION: &str = "openharness.tools_manifest.v1";
pub const DEFAULT_TOOLS_DIR: &str = ".openharness/tools";
pub const MAX_CUSTOM_TOOL_SOURCE_BYTES: usize = 32 * 1024;
pub const MAX_CUSTOM_TOOLS_PER_WORKSPACE: usize = 32;
pub const DEFAULT_CUSTOM_TOOL_TIMEOUT_MS: u64 = 10_000;
pub const MAX_CUSTOM_TOOL_TIMEOUT_MS: u64 = 60_000;
pub(crate) const MANIFEST: &str = "manifest.json";
pub(crate) const MARKER: &str = ".bundle_sha256";
pub(crate) const BOUNDARY: &str = "workspace_boundary_denied";
const INVALID: &str = "invalid_custom_tool_args";
const INTEGRITY: &str = "custom_tool_integrity_mismatch";
const SECRET: &str = "secret_detected_in_custom_tool";

/// Reuse the dispatcher's symlink checks and manifest validation. A missing
/// or invalid manifest must never add a tool to the model's surface.
#[must_use]
pub fn workspace_has_custom_tools(root: &Path) -> bool {
    let tools = root.join(DEFAULT_TOOLS_DIR);
    matches!(check_path(&root.join(".openharness"), true), Ok(true))
        && matches!(check_path(&tools, true), Ok(true))
        && read_tools_manifest(&tools).is_ok_and(|manifest| !manifest.tools.is_empty())
}

fn read_tools_manifest(tools: &Path) -> ToolExecResult<ToolsManifest> {
    let path = tools.join(MANIFEST);
    if !check_path(&path, false).map_err(|_| ToolExecError::policy(BOUNDARY))? {
        return Ok(ToolsManifest::default());
    }
    let data = fs::read(path).map_err(io_error)?;
    let manifest: ToolsManifest =
        serde_json::from_slice(&data).map_err(|_| ToolExecError::policy(INTEGRITY))?;
    manifest.validate().map_err(ToolExecError::policy)?;
    Ok(manifest)
}

#[must_use]
pub fn slim_custom_tool_schema() -> ToolSchema {
    ToolSchema {
        name: CUSTOM_TOOL_ID.into(),
        description: "List or invoke mounted workspace synthesized tools. Actions: list, invoke."
            .into(),
        schema: Some(json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string", "enum": ["list", "invoke"],
                    "description": "Operation on mounted workspace tools."
                },
                "name": {
                    "type": "string",
                    "description": "Tool name to invoke. Required for invoke."
                },
                "args": {
                    "type": "object",
                    "description": "JSON object passed to the tool on invoke."
                },
                "timeout_ms": {
                    "type": "integer", "minimum": 500, "maximum": MAX_CUSTOM_TOOL_TIMEOUT_MS,
                    "description": "Execution timeout in milliseconds (default 10000, max 60000)."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })),
        strict: false,
        output_schema: None,
        parallel_safe: false,
        group: "evolution".into(),
        dangerous: true,
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomToolRuntime {
    Python3,
    Sh,
}

impl CustomToolRuntime {
    pub(crate) fn interpreter(self) -> &'static str {
        match self {
            Self::Python3 => "python3",
            Self::Sh => "sh",
        }
    }

    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Python3 => "py",
            Self::Sh => "sh",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CustomToolRecord {
    pub name: String,
    pub description: String,
    pub runtime: CustomToolRuntime,
    pub domain_scope: String,
    pub args_schema: Value,
    pub self_test_cmd: String,
    pub source_code: String,
    pub source_sha256: String,
    pub created_at_ms: u64,
    pub verified_self_test: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolsManifest {
    pub schema_version: String,
    #[serde(default)]
    pub tools: Vec<CustomToolRecord>,
}

impl Default for ToolsManifest {
    fn default() -> Self {
        Self {
            schema_version: TOOLS_MANIFEST_SCHEMA_VERSION.into(),
            tools: Vec::new(),
        }
    }
}

pub(crate) fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

pub(crate) fn valid_name(name: &str) -> bool {
    static BUILTINS: LazyLock<Toolkit> = LazyLock::new(Toolkit::with_builtins);
    (2..=48).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        && name != crate::TASK_TOOL_ID
        && BUILTINS.registry.get(name).is_none()
}

impl CustomToolRecord {
    fn filename(&self) -> String {
        format!("{}.{}", self.name, self.runtime.extension())
    }

    fn validate(&self) -> Result<(), &'static str> {
        if !valid_name(&self.name)
            || !valid_domain_scope(&self.domain_scope)
            || !(1..=240).contains(&self.description.trim().chars().count())
            || self.source_code.trim().is_empty()
            || self.source_code.len() > MAX_CUSTOM_TOOL_SOURCE_BYTES
            || self.source_code.contains('\0')
            || self.self_test_cmd.trim().is_empty()
            || self.self_test_cmd.len() > 2048
            || self.self_test_cmd.contains('\0')
            || self.args_schema["type"] != "object"
            || self.args_schema.get("required").is_some_and(|v| {
                v.as_array()
                    .is_none_or(|a| a.iter().any(|k| !k.is_string()))
            })
            || self
                .args_schema
                .get("properties")
                .is_some_and(|v| !v.is_object())
        {
            return Err(INVALID);
        }
        if digest(self.source_code.as_bytes()) != self.source_sha256 {
            return Err(INTEGRITY);
        }
        if SecretRedactor::new().redact_value(&json!(self)).1 > 0 {
            return Err(SECRET);
        }
        Ok(())
    }

    fn check_args(&self, args: &Value) -> ToolExecResult<()> {
        let invalid = || ToolExecError::policy(INVALID);
        let map = args.as_object().ok_or_else(invalid)?;
        if let Some(keys) = self.args_schema["required"].as_array() {
            for key in keys {
                if !map.contains_key(key.as_str().ok_or_else(invalid)?) {
                    return Err(invalid());
                }
            }
        }
        for (key, arg) in map {
            let spec = &self.args_schema["properties"][key];
            let valid = match spec["type"].as_str() {
                Some("string") => arg.is_string(),
                Some("integer") => arg.is_i64() || arg.is_u64(),
                Some("number") => arg.is_number(),
                Some("boolean") => arg.is_boolean(),
                Some("array") => arg.is_array(),
                Some("object") => arg.is_object(),
                None => !spec.is_null() || self.args_schema["additionalProperties"] != false,
                _ => false,
            };
            if !valid {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

impl ToolsManifest {
    pub fn validate(&self) -> Result<(), &'static str> {
        let mut names = BTreeSet::new();
        if self.schema_version != TOOLS_MANIFEST_SCHEMA_VERSION
            || self.tools.len() > MAX_CUSTOM_TOOLS_PER_WORKSPACE
        {
            return Err("invalid tools manifest version or size");
        }
        for record in &self.tools {
            if !record.verified_self_test || !names.insert(&record.name) {
                return Err("unverified or duplicate custom tool");
            }
            record.validate()?;
        }
        Ok(())
    }
}

pub(crate) fn check_path(path: &Path, directory: bool) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) if (directory && m.is_dir()) || (!directory && m.is_file()) => Ok(true),
        Ok(_) => Err(io::Error::other(BOUNDARY)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = fs::File::create_new(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    f.write_all(bytes)?;
    f.sync_all()
}

/// Serialize read/modify/write across sessions and CLI processes. The lock must
/// live outside the directory replaced when switching bundles.
pub(crate) struct Workspace {
    pub(crate) root: PathBuf,
    tools: PathBuf,
    pub(crate) hooks: PathBuf,
    _lock: fs::File,
}

impl Workspace {
    pub(crate) fn lock(root: &Path) -> io::Result<Self> {
        let root = root.canonicalize()?;
        #[cfg(unix)]
        let lock = fs::File::open(&root)?;
        #[cfg(not(unix))]
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(".openharness.lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let tools = root.join(DEFAULT_TOOLS_DIR);
        check_path(&root.join(".openharness"), true)?;
        check_path(&tools, true)?;
        let hooks = root.join(crate::DEFAULT_HOOKS_DIR);
        check_path(&hooks, true)?;
        Ok(Self {
            root,
            tools,
            hooks,
            _lock: lock,
        })
    }

    fn read(&self) -> ToolExecResult<ToolsManifest> {
        read_tools_manifest(&self.tools)
    }

    fn prepare(
        &self,
        manifest: Option<&ToolsManifest>,
        marker: Option<&str>,
    ) -> io::Result<Update> {
        if let Some(m) = manifest {
            m.validate().map_err(io::Error::other)?;
        }
        let mut update = Update::new(&self.root)?;
        let dir = update.stage.join("tools");
        fs::create_dir(&dir)?;
        if let Some(m) = manifest {
            for tool in &m.tools {
                write_new(&dir.join(tool.filename()), tool.source_code.as_bytes())?;
            }
            write_new(&dir.join(MANIFEST), &serde_json::to_vec_pretty(m)?)?;
            if let Some(sha) = marker {
                write_new(&dir.join(MARKER), sha.as_bytes())?;
            }
        }
        update.changes.push((self.tools.clone(), Some(dir)));
        Ok(update)
    }
}

/// Prepare all bytes before publication. Keep displaced files until every
/// rename succeeds so a failed install can unwind in reverse order.
pub(crate) struct Update {
    pub(crate) stage: PathBuf,
    pub(crate) changes: Vec<(PathBuf, Option<PathBuf>)>,
}

impl Update {
    pub(crate) fn new(root: &Path) -> io::Result<Self> {
        let base = root.join(".openharness");
        fs::create_dir_all(&base)?;
        let stage = base.join(format!(
            ".install-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir(&stage)?;
        Ok(Self {
            stage,
            changes: Vec::new(),
        })
    }

    pub(crate) fn file(&mut self, target: PathBuf, bytes: Option<&[u8]>) -> io::Result<()> {
        let existed = check_path(&target, false)?;
        let source = if let Some(data) = bytes {
            let path = self.stage.join(format!("new-{}", self.changes.len()));
            write_new(&path, data)?;
            if existed && target.ends_with(".openharness.toml") {
                fs::set_permissions(&path, fs::metadata(&target)?.permissions())?;
            }
            Some(path)
        } else {
            None
        };
        self.changes.push((target, source));
        Ok(())
    }

    // Empty mounts defer their marker until the first successful registration.
    pub(crate) fn ensure_marker(&mut self, dir: &Path, sha: Option<&Value>) -> ToolExecResult<()> {
        let marker = dir.join(MARKER);
        if let Some(Value::String(sha)) = sha
            && !check_path(&marker, false).map_err(io_error)?
        {
            self.file(marker, Some(sha.as_bytes())).map_err(io_error)?;
        }
        Ok(())
    }

    pub(crate) fn commit(mut self) -> io::Result<()> {
        let mut undo = Vec::new();
        let result = (|| {
            for (i, (target, source)) in self.changes.iter().enumerate() {
                if target.try_exists()? {
                    let old = self.stage.join(format!("old-{i}"));
                    if let Some(new) = source
                        && target.is_file()
                    {
                        // Keep the old inode reachable while replacing the live
                        // file in a single rename (including manifest.json).
                        fs::hard_link(target, &old)?;
                        fs::rename(new, target)?;
                        undo.push((old, target.clone()));
                        continue;
                    }
                    fs::rename(target, &old)?;
                    undo.push((old, target.clone()));
                }
                if let Some(new) = source {
                    fs::rename(new, target)?;
                    undo.push((target.clone(), new.clone()));
                }
            }
            Ok(())
        })();
        if result.is_err() {
            for (from, to) in undo.into_iter().rev() {
                if let Err(e) = fs::rename(from, to) {
                    // Preserve backups for manual recovery after a second I/O failure.
                    let path = std::mem::take(&mut self.stage);
                    return Err(io::Error::other(format!(
                        "restore failed: {e}, backups at {}",
                        path.display()
                    )));
                }
            }
        }
        if result.is_ok() {
            fs::remove_dir_all(&self.stage)?;
            self.stage.clear();
        }
        result
    }
}

impl Drop for Update {
    fn drop(&mut self) {
        if !self.stage.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.stage);
        }
    }
}

pub fn sync_workspace_tools(root: &Path, manifest: &ToolsManifest) -> io::Result<()> {
    let ws = Workspace::lock(root)?;
    ws.prepare(Some(manifest), None)?.commit()
}

/// An unchanged mount preserves tools registered since the start of this bundle.
pub fn mount_workspace_tools(root: &Path, manifest: &ToolsManifest, sha: &str) -> io::Result<()> {
    mount_workspace_tools_for_turn(root, manifest, sha, false)
}

/// Explicit tombstones need an auditable empty registry even in a fresh workspace.
pub fn mount_workspace_tools_for_turn(
    root: &Path,
    manifest: &ToolsManifest,
    sha: &str,
    tombstones: bool,
) -> io::Result<()> {
    let ws = Workspace::lock(root)?;
    if !tombstones && manifest.tools.is_empty() && !check_path(&ws.tools, true)? {
        return manifest.validate().map_err(io::Error::other);
    }
    let marker = ws.tools.join(MARKER);
    if check_path(&marker, false)?
        && fs::read_to_string(marker)? == sha
        && check_path(&ws.tools.join(MANIFEST), false)?
    {
        return Ok(());
    }
    ws.prepare(Some(manifest), Some(sha))?.commit()
}

fn script_names(dir: &Path) -> io::Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    if dir.try_exists()? {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if matches!(path.extension().and_then(|s| s.to_str()), Some("py" | "sh"))
                && let Some(name) = path.file_stem().and_then(|s| s.to_str())
            {
                names.insert(name.to_owned());
            }
        }
    }
    Ok(names)
}

/// Restore exactly the verified asset bytes, leaving session state untouched.
pub fn restore_workspace_assets(
    root: &Path,
    tools: Option<&ToolsManifest>,
    hooks: Option<&crate::HooksManifest>,
    sha: &str,
    experiences: Option<&[u8]>,
    manifest: &[u8],
    settings: Option<&[u8]>,
) -> io::Result<(BTreeSet<String>, BTreeSet<String>)> {
    let ws = Workspace::lock(root)?;
    let mut removed = script_names(&ws.tools)?;
    if let Ok(old) = ws.read() {
        removed.extend(old.tools.into_iter().map(|t| t.name));
    }
    for t in tools.into_iter().flat_map(|m| &m.tools) {
        removed.remove(&t.name);
    }
    let mut removed_hooks = script_names(&ws.hooks)?;
    if let Ok(old) = ws.read_hooks() {
        removed_hooks.extend(old.hooks.into_iter().map(|h| h.name));
    }
    for h in hooks.into_iter().flat_map(|m| &m.hooks) {
        removed_hooks.remove(&h.name);
    }
    let mut update = ws.prepare(tools, Some(sha))?;
    ws.prepare_hooks(&mut update, hooks, hooks.map(|_| sha))?;
    update.file(ws.root.join(".openharness/experiences.jsonl"), experiences)?;
    if let Some(data) = settings {
        update.file(ws.root.join(".openharness.toml"), Some(data))?;
    }
    update.file(ws.root.join(".openharness/manifest.json"), Some(manifest))?;
    update.commit()?;
    Ok((removed, removed_hooks))
}

pub(crate) fn io_error(e: io::Error) -> ToolExecError {
    if e.to_string() == BOUNDARY {
        ToolExecError::policy(BOUNDARY)
    } else if e.kind() == io::ErrorKind::NotFound {
        ToolExecError::with_kind("path_not_found", e.to_string())
    } else {
        ToolExecError::plain(e.to_string())
    }
}

pub(crate) fn can_modify(scope: &str, active: Option<&str>) -> bool {
    active.is_none_or(|a| {
        a == "global" || a == scope || scope.strip_prefix(a).is_some_and(|s| s.starts_with('/'))
    })
}

fn event(record: &CustomToolRecord, action: &str, text: String) -> ToolOutput {
    let mut out = ToolOutput::new(&record.name, text);
    out.metadata.extend([
        ("custom_tool_event".into(), json!(action)),
        ("custom_tool_name".into(), json!(record.name)),
        ("custom_tool_scope".into(), json!(record.domain_scope)),
        ("runtime".into(), json!(record.runtime)),
        ("source_sha256".into(), json!(record.source_sha256)),
    ]);
    out
}

fn timeout(input: &Value) -> ToolExecResult<Duration> {
    let ms = match input.get("timeout_ms") {
        Some(v) => v.as_u64().ok_or_else(|| ToolExecError::policy(INVALID))?,
        None => DEFAULT_CUSTOM_TOOL_TIMEOUT_MS,
    };
    Ok(Duration::from_millis(
        ms.clamp(500, MAX_CUSTOM_TOOL_TIMEOUT_MS),
    ))
}

fn command(ctx: &ToolContext, program: &str, record: &CustomToolRecord) -> Command {
    let mut cmd = Command::new(program);
    ctx.subprocess_env_policy.apply_to_command(&mut cmd);
    cmd.current_dir(&ctx.session_root)
        .env_remove("OPENHARNESS_CUSTOM_TOOL_SCRIPT")
        .env_remove("OPENHARNESS_CUSTOM_TOOL_RUNTIME")
        .env_remove("OPENHARNESS_TOOL_ARGS_JSON")
        .env_remove("OPENHARNESS_DOMAIN_SCOPE")
        .env("OPENHARNESS_CUSTOM_TOOL_NAME", &record.name);
    cmd
}

fn output(result: Result<SubprocessOutput, SubprocessError>) -> (i32, String, String, bool) {
    match result {
        Ok(out) => (out.returncode, out.stdout, out.stderr, false),
        Err(SubprocessError::TimedOut { stdout, stderr, .. }) => {
            (-1, stdout, format!("timeout: {stderr}"), true)
        }
        Err(e) => (-1, String::new(), e.to_string(), false),
    }
}

fn checked_script(
    ws: &Workspace,
    boundary: &WorkspaceBoundary,
    record: &CustomToolRecord,
) -> ToolExecResult<PathBuf> {
    let expected = ws.tools.join(record.filename());
    let mismatch = || ToolExecError::policy(INTEGRITY);
    let path = boundary.resolve_file(&expected).map_err(|_| mismatch())?;
    if path != expected
        || !check_path(&path, false).map_err(|_| mismatch())?
        || digest(&fs::read(&path).map_err(|_| mismatch())?) != record.source_sha256
    {
        return Err(mismatch());
    }
    Ok(path)
}

fn invoke(
    ctx: &ToolContext,
    record: &CustomToolRecord,
    script: &Path,
    input: &Value,
) -> ToolExecResult<ToolOutput> {
    let args = input.get("args").cloned().unwrap_or_else(|| json!({}));
    record.check_args(&args)?;
    let args_json = args.to_string();
    let mut cmd = command(ctx, record.runtime.interpreter(), record);
    cmd.arg(script)
        .env("OPENHARNESS_TOOL_ARGS_JSON", &args_json)
        .env(
            "OPENHARNESS_DOMAIN_SCOPE",
            ctx.active_domain_scope.as_deref().unwrap_or("global"),
        );
    let (code, stdout, stderr, timed_out) = output(run_command_bounded_with_stdin(
        &mut cmd,
        Some(args_json.as_bytes()),
        timeout(input)?,
        DEFAULT_SUBPROCESS_MAX_CAPTURE_BYTES,
    ));
    let mut result = event(record, "invoked", format!("{stdout}{stderr}"));
    result.metadata.insert("returncode".into(), json!(code));
    if timed_out {
        result.metadata.insert("timed_out".into(), json!(true));
    }
    if code != 0 {
        result.error = Some(format!(
            "custom tool exited with code {code}: {}",
            result.output
        ));
    }
    Ok(result)
}

fn register(
    ctx: &ToolContext,
    ws: &Workspace,
    boundary: &WorkspaceBoundary,
    mut manifest: ToolsManifest,
    input: &Value,
) -> ToolExecResult<ToolOutput> {
    let invalid = || ToolExecError::policy(INVALID);
    let string = |key: &str| input[key].as_str().ok_or_else(invalid);
    let name = string("name")?;
    if !valid_name(name) {
        return Err(invalid());
    }
    let runtime: CustomToolRuntime =
        serde_json::from_value(input["runtime"].clone()).map_err(|_| invalid())?;
    let active = ctx.active_domain_scope.as_deref();
    let scope = match input.get("domain_scope") {
        Some(v) => v.as_str().ok_or_else(invalid)?,
        None => active.unwrap_or("global"),
    };
    let old = manifest.tools.iter().find(|t| t.name == name);
    if !can_modify(scope, active) || old.is_some_and(|t| !can_modify(&t.domain_scope, active)) {
        return Err(ToolExecError::policy("custom_tool_scope_escalation_denied"));
    }
    if old.is_none() && manifest.tools.len() >= MAX_CUSTOM_TOOLS_PER_WORKSPACE {
        return Err(ToolExecError::policy("custom_tool_limit_exceeded"));
    }
    let old_file = old
        .filter(|t| t.runtime != runtime)
        .map(CustomToolRecord::filename);
    let source_code = match (input.get("source_code"), input.get("script_path")) {
        (Some(Value::String(source)), None) => source.clone(),
        (None, Some(Value::String(path))) if Path::new(path).is_relative() => {
            let file = boundary.resolve_file(path)?;
            let meta = fs::metadata(&file).map_err(io_error)?;
            if !meta.is_file() || meta.len() > MAX_CUSTOM_TOOL_SOURCE_BYTES as u64 {
                return Err(invalid());
            }
            fs::read_to_string(file).map_err(io_error)?
        }
        _ => return Err(invalid()),
    };
    let mut record = CustomToolRecord {
        name: name.into(),
        runtime,
        domain_scope: scope.into(),
        description: string("description")?.trim().into(),
        self_test_cmd: string("self_test_cmd")?.into(),
        args_schema: input["args_schema"].clone(),
        source_sha256: digest(source_code.as_bytes()),
        source_code,
        created_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        verified_self_test: false,
    };
    record.validate().map_err(ToolExecError::policy)?;
    let limit = timeout(input)?;
    if command_boundary::blocked(&record.self_test_cmd, ctx.allow_workspace_delete).is_some() {
        return Err(ToolExecError::policy(BOUNDARY));
    }
    command_boundary::check(&record.self_test_cmd, &ws.root, boundary)?;
    let staging = ws.tools.join(".staging");
    check_path(&staging, true).map_err(io_error)?;
    fs::create_dir_all(&staging).map_err(io_error)?;
    let staged = staging.join(format!(
        "{name}.{}.{}",
        std::process::id(),
        runtime.extension()
    ));
    write_new(&staged, record.source_code.as_bytes()).map_err(io_error)?;
    let mut cmd = command(ctx, "sh", &record);
    cmd.arg("-c")
        .arg(&record.self_test_cmd)
        .env("OPENHARNESS_CUSTOM_TOOL_SCRIPT", &staged)
        .env("OPENHARNESS_CUSTOM_TOOL_RUNTIME", runtime.interpreter());
    let (code, stdout, stderr, timed_out) = output(run_command_bounded(
        &mut cmd,
        limit,
        DEFAULT_SUBPROCESS_MAX_CAPTURE_BYTES,
    ));
    // A test can change its own file or replace a parent with a symlink.
    for dir in [ws.root.join(".openharness"), ws.tools.clone(), staging] {
        if !check_path(&dir, true).map_err(io_error)? {
            return Err(ToolExecError::policy(BOUNDARY));
        }
    }
    let result = (|| {
        if code != 0 {
            let mut error = ToolExecError::rejection("custom_tool_self_test_failed", None);
            if timed_out {
                error.metadata.insert("timed_out".into(), json!(true));
            }
            error.metadata.insert("returncode".into(), json!(code));
            for (key, raw) in [("stdout", stdout), ("stderr", stderr)] {
                let safe: String = SecretRedactor::new()
                    .redact_str(&raw)
                    .chars()
                    .take(1024)
                    .collect();
                error.message.push_str(&format!(" {key}: {safe}"));
                error.metadata.insert(key.into(), json!(safe));
            }
            return Err(error);
        }
        if !check_path(&staged, false).map_err(io_error)?
            || fs::read(&staged).map_err(io_error)? != record.source_code.as_bytes()
        {
            return Err(ToolExecError::policy(INTEGRITY));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::symlink_metadata(&staged).map_err(io_error)?;
            if meta.nlink() != 1 || meta.mode() & 0o7777 != 0o644 {
                return Err(ToolExecError::policy(INTEGRITY));
            }
        }
        let mut update = Update::new(&ws.root).map_err(io_error)?;
        update.ensure_marker(&ws.tools, ctx.agent_options.get("tools_mount_sha256"))?;
        if let Some(previous) = old_file {
            update
                .file(ws.tools.join(previous), None)
                .map_err(io_error)?;
        }
        record.verified_self_test = true;
        manifest.tools.retain(|t| t.name != name);
        manifest.tools.push(record.clone());
        let dest = ws.tools.join(record.filename());
        check_path(&dest, false).map_err(io_error)?;
        update.changes.push((dest, Some(staged.clone())));
        update
            .file(
                ws.tools.join(MANIFEST),
                Some(json!(manifest).to_string().as_bytes()),
            )
            .map_err(io_error)?;
        update.commit().map_err(io_error)?;
        let summary = json!({
            "status":"registered", "name":name, "domain_scope":scope, "runtime":runtime,
            "source_sha256":record.source_sha256, "self_test_returncode":0
        });
        Ok(event(&record, "registered", summary.to_string()))
    })();
    let _ = fs::remove_file(staged);
    result
}

pub(super) fn execute(input: Value, ctx: &ToolContext) -> ToolExecResult<ToolOutput> {
    if !ctx.allow_custom_tool
        || ctx
            .command_policy
            .as_ref()
            .is_some_and(|p| p.is_tool_disabled(CUSTOM_TOOL_ID))
    {
        return Err(ToolExecError::policy("custom_tool_disabled"));
    }
    if !ctx.allow_custom_tool_mutations
        && matches!(input["action"].as_str(), Some("register" | "remove"))
    {
        return Err(ToolExecError::policy("custom_tool_mutation_disabled"));
    }
    if input.as_object().is_none_or(|obj| {
        obj.keys().any(|k| {
            !matches!(
                k.as_str(),
                "action"
                    | "name"
                    | "description"
                    | "runtime"
                    | "source_code"
                    | "script_path"
                    | "args_schema"
                    | "domain_scope"
                    | "self_test_cmd"
                    | "args"
                    | "timeout_ms"
            )
        })
    }) {
        return Err(ToolExecError::policy(INVALID));
    }
    let ws = Workspace::lock(&ctx.session_root).map_err(io_error)?;
    let boundary = WorkspaceBoundary::with_config(&ws.root, ctx.boundary_config.clone());
    let mut manifest = ws.read()?;
    let active = ctx.active_domain_scope.as_deref();
    match input["action"].as_str() {
        Some("register") => register(ctx, &ws, &boundary, manifest, &input),
        Some("list") => {
            let mut tools = Vec::new();
            for t in manifest
                .tools
                .iter()
                .filter(|t| domain_scope_allows(&t.domain_scope, active))
            {
                checked_script(&ws, &boundary, t)?;
                tools.push(json!({
                    "name":t.name,"description":t.description,"runtime":t.runtime,
                    "domain_scope":t.domain_scope,"args_schema":t.args_schema,"source_sha256":t.source_sha256
                }));
            }
            Ok(ToolOutput::new(
                CUSTOM_TOOL_ID,
                json!({"active_domain_scope":active,"tools":tools}).to_string(),
            ))
        }
        Some(action @ ("invoke" | "remove")) => {
            let name = input["name"]
                .as_str()
                .ok_or_else(|| ToolExecError::policy(INVALID))?;
            let index = manifest
                .tools
                .iter()
                .position(|t| t.name == name)
                .ok_or_else(|| ToolExecError::policy("custom_tool_not_found"))?;
            let t = &manifest.tools[index];
            if !domain_scope_allows(&t.domain_scope, active)
                || (action == "remove" && !can_modify(&t.domain_scope, active))
            {
                return Err(ToolExecError::policy("custom_tool_scope_denied"));
            }
            let script = checked_script(&ws, &boundary, t)?;
            if action == "invoke" {
                return invoke(ctx, t, &script, &input);
            }
            let removed = manifest.tools.remove(index);
            let mut update = Update::new(&ws.root).map_err(io_error)?;
            update.file(script, None).map_err(io_error)?;
            update
                .file(
                    ws.tools.join(MANIFEST),
                    Some(json!(manifest).to_string().as_bytes()),
                )
                .map_err(io_error)?;
            update.commit().map_err(io_error)?;
            Ok(event(
                &removed,
                "removed",
                json!({"status":"removed","name":name}).to_string(),
            ))
        }
        _ => Err(ToolExecError::policy(INVALID)),
    }
}
