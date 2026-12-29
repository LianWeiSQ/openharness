//! Subprocess environment isolation, bounded output capture, and timeout cleanup.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fmt,
    io::{Read, Write},
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

pub const DEFAULT_SUBPROCESS_MAX_CAPTURE_BYTES: usize = 2 * 1024 * 1024;
const STREAM_DRAIN_CHUNK_BYTES: usize = 8 * 1024;

const DEFAULT_SENSITIVE_ENV_VARS: &[&str] = &[
    "OPENHARNESS_SERVER_TOKEN",
    "OPENHARNESS_LANGFUSE_PUBLIC_KEY",
    "LANGFUSE_PUBLIC_KEY",
    "OPENHARNESS_API_KEY",
    "OPENAGENT_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "DEEPSEEK_API_KEY",
    "OPENROUTER_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "MISTRAL_API_KEY",
    "COHERE_API_KEY",
    "GROQ_API_KEY",
    "XAI_API_KEY",
    "TOGETHER_API_KEY",
    "PERPLEXITY_API_KEY",
    "FIREWORKS_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITLAB_TOKEN",
    "NPM_TOKEN",
    "PYPI_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "DOCKER_PASSWORD",
    "HF_TOKEN",
    "HUGGING_FACE_HUB_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GCP_SERVICE_ACCOUNT_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "SLACK_TOKEN",
    "SLACK_BOT_TOKEN",
    "STRIPE_API_KEY",
    "STRIPE_SECRET_KEY",
    "DATABASE_URL",
];

const DEFAULT_SENSITIVE_ENV_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_SECRET_KEY",
    "_ACCESS_KEY",
    "_TOKEN",
    "_ACCESS_TOKEN",
    "_PRIVATE_KEY",
    "_SERVER_TOKEN",
    "_BEARER_TOKEN",
    "_PASSWORD",
    "_SECRET",
];

const DEFAULT_SENSITIVE_ENV_PREFIXES: &[&str] = &["OPENHARNESS_SECRET_", "OPENAGENT_SECRET_"];

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct SubprocessEnvPolicy {
    /// Host environment variable names explicitly allowed to pass through to
    /// child processes even if they match the sensitive denylist.
    pub allowlist: BTreeSet<String>,
    /// Additional environment variable names stripped from inherited host env.
    pub extra_denylist: BTreeSet<String>,
    /// Explicit key/value overrides injected after scrubbing inherited env.
    pub overrides: BTreeMap<String, String>,
}

impl SubprocessEnvPolicy {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_allowlist(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.allowlist.extend(names.into_iter().map(Into::into));
        self
    }

    #[must_use]
    pub fn with_extra_denylist(
        mut self,
        names: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.extra_denylist
            .extend(names.into_iter().map(Into::into));
        self
    }

    #[must_use]
    pub fn with_overrides(mut self, overrides: BTreeMap<String, String>) -> Self {
        self.overrides.extend(overrides);
        self
    }

    #[must_use]
    pub fn should_inherit(&self, key: &OsStr) -> bool {
        let Some(name) = key.to_str() else {
            return true;
        };
        let upper = name.to_ascii_uppercase();
        if self
            .allowlist
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&upper))
        {
            return true;
        }
        if self
            .extra_denylist
            .iter()
            .any(|denied| denied.eq_ignore_ascii_case(&upper))
        {
            return false;
        }
        !is_default_sensitive_env_var(&upper)
    }

    pub fn apply_to_command(&self, command: &mut Command) {
        self.apply_to_command_with_env(command, std::env::vars_os());
    }

    pub fn apply_to_command_with_env<I, K, V>(&self, command: &mut Command, base_env: I)
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        command.env_clear();
        for (key, value) in base_env {
            let key = key.into();
            if self.should_inherit(&key) {
                command.env(key, value.into());
            }
        }
        for (key, value) in &self.overrides {
            command.env(key, value);
        }
    }

    #[must_use]
    pub fn scrub_env_map(&self, base_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut sanitized = BTreeMap::new();
        for (key, value) in base_env {
            if self.should_inherit(OsStr::new(key)) {
                sanitized.insert(key.clone(), value.clone());
            }
        }
        for (key, value) in &self.overrides {
            sanitized.insert(key.clone(), value.clone());
        }
        sanitized
    }
}

#[must_use]
pub fn is_default_sensitive_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if DEFAULT_SENSITIVE_ENV_VARS.contains(&upper.as_str()) {
        return true;
    }
    if DEFAULT_SENSITIVE_ENV_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
    {
        return true;
    }
    DEFAULT_SENSITIVE_ENV_SUFFIXES
        .iter()
        .any(|suffix| upper.ends_with(suffix))
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubprocessOutput {
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SubprocessError {
    SpawnFailed(String),
    WaitFailed(String),
    TimedOut {
        pid: u32,
        timeout_ms: u64,
        stdout: String,
        stderr: String,
    },
}

impl SubprocessError {
    #[must_use]
    pub const fn error_kind(&self) -> &'static str {
        match self {
            Self::SpawnFailed(_) => "command_spawn_failed",
            Self::WaitFailed(_) => "command_wait_failed",
            Self::TimedOut { .. } => "command_timeout",
        }
    }
}

impl fmt::Display for SubprocessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed(error) => write!(f, "failed to run command: {error}"),
            Self::WaitFailed(error) => write!(f, "failed while waiting for command: {error}"),
            Self::TimedOut {
                pid, timeout_ms, ..
            } => write!(
                f,
                "Command timed out after {timeout_ms}ms and subprocess (pid {pid}) was terminated"
            ),
        }
    }
}

impl std::error::Error for SubprocessError {}

#[derive(Default)]
struct StreamCapture {
    bytes: Vec<u8>,
    truncated: bool,
}

pub fn run_command_bounded(
    command: &mut Command,
    timeout: Duration,
    max_capture_bytes: usize,
) -> Result<SubprocessOutput, SubprocessError> {
    run_command_bounded_with_stdin(command, None, timeout, max_capture_bytes)
}

pub fn run_command_bounded_with_stdin(
    command: &mut Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    max_capture_bytes: usize,
) -> Result<SubprocessOutput, SubprocessError> {
    let timeout_ms = u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let effective_timeout = Duration::from_millis(timeout_ms);
    let capture_limit = max_capture_bytes.max(1);

    command
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command
        .spawn()
        .map_err(|error| SubprocessError::SpawnFailed(error.to_string()))?;
    let pid = child.id();

    let (stdout_buf, stdout_done) = spawn_bounded_reader(child.stdout.take(), capture_limit);
    let (stderr_buf, stderr_done) = spawn_bounded_reader(child.stderr.take(), capture_limit);

    // A child may ignore stdin or fill stdout before reading. Keep the timeout
    // loop independent of pipe backpressure and close stdin immediately on EOF.
    if let (Some(mut pipe), Some(bytes)) = (child.stdin.take(), stdin_bytes) {
        let bytes = bytes.to_vec();
        thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        });
    }
    let deadline = Instant::now() + effective_timeout;
    let mut poll_interval = Duration::from_millis(5);
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    terminate_child_tree(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_done.recv_timeout(Duration::from_millis(50));
                    let _ = stderr_done.recv_timeout(Duration::from_millis(50));
                    let (stdout, _) = snapshot_capture(&stdout_buf);
                    let (stderr, _) = snapshot_capture(&stderr_buf);
                    return Err(SubprocessError::TimedOut {
                        pid,
                        timeout_ms,
                        stdout,
                        stderr,
                    });
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(poll_interval.min(remaining));
                poll_interval =
                    (poll_interval + Duration::from_millis(5)).min(Duration::from_millis(20));
            }
            Err(error) => {
                terminate_child_tree(pid);
                let _ = child.kill();
                let _ = child.wait();
                break Err(SubprocessError::WaitFailed(error.to_string()));
            }
        }
    }?;

    // Child exited normally: allow reader threads to drain remaining buffered bytes.
    let _ = stdout_done.recv_timeout(Duration::from_secs(2));
    let _ = stderr_done.recv_timeout(Duration::from_secs(2));
    let (stdout, stdout_truncated) = snapshot_capture(&stdout_buf);
    let (stderr, stderr_truncated) = snapshot_capture(&stderr_buf);

    Ok(SubprocessOutput {
        returncode: exit_status.code().unwrap_or(-1),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    stream: Option<R>,
    max_bytes: usize,
) -> (Arc<Mutex<StreamCapture>>, mpsc::Receiver<()>) {
    let capture = Arc::new(Mutex::new(StreamCapture::default()));
    let (done_tx, done_rx) = mpsc::channel();
    if let Some(mut reader) = stream {
        let shared = Arc::clone(&capture);
        thread::spawn(move || {
            let mut chunk = [0u8; STREAM_DRAIN_CHUNK_BYTES];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if let Ok(mut guard) = shared.lock() {
                            if guard.bytes.len() < max_bytes {
                                let remaining = max_bytes - guard.bytes.len();
                                let to_copy = read.min(remaining);
                                guard.bytes.extend_from_slice(&chunk[..to_copy]);
                                if to_copy < read {
                                    guard.truncated = true;
                                }
                            } else {
                                guard.truncated = true;
                            }
                        }
                    }
                }
            }
            let _ = done_tx.send(());
        });
    } else {
        let _ = done_tx.send(());
    }
    (capture, done_rx)
}

fn snapshot_capture(capture: &Arc<Mutex<StreamCapture>>) -> (String, bool) {
    match capture.lock() {
        Ok(guard) => (
            String::from_utf8_lossy(&guard.bytes).into_owned(),
            guard.truncated,
        ),
        Err(poisoned) => {
            let guard = poisoned.into_inner();
            (
                String::from_utf8_lossy(&guard.bytes).into_owned(),
                guard.truncated,
            )
        }
    }
}

#[cfg(unix)]
fn terminate_child_tree(pid: u32) {
    // Best-effort termination of direct children spawned by `sh -c ...` so
    // background commands like `sleep` do not hold stdout/stderr pipes open.
    let _ = Command::new("pkill")
        .args(["-KILL", "-P", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(unix))]
fn terminate_child_tree(_pid: u32) {}
