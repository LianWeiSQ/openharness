//! Cross-process session execution leases and monotonic fencing tokens.
//!
//! Leases prevent split-brain concurrent turn mutations on the same session.
//! Acquisition uses exclusive file locks combined with atomic file creation
//! (`create_new`) and atomic replacement (`rename`), while preserving a
//! monotonically increasing `FencingToken` across renewals, releases, and
//! expired-lease takeovers.

use std::{
    collections::HashMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::SessionResult;

pub const SESSION_LEASE_SCHEMA_VERSION: &str = "openagent.session_lease.v1";

const LEASE_STATE_FILE: &str = "lease.json";
const LEASE_LOCK_FILE: &str = ".lease.lock";

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Monotonically increasing fencing token bound to a session lease generation.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(transparent)]
pub struct FencingToken(u64);

impl FencingToken {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl From<u64> for FencingToken {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<FencingToken> for u64 {
    fn from(token: FencingToken) -> Self {
        token.0
    }
}

impl fmt::Display for FencingToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Active session execution lease held by a specific worker/process.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionLease {
    pub schema_version: String,
    pub session_id: String,
    pub holder_id: String,
    pub fencing_token: FencingToken,
    #[serde(alias = "acquired_at")]
    pub acquired_at_ms: u64,
    pub renewed_at_ms: u64,
    pub expires_at_ms: u64,
}

impl SessionLease {
    #[must_use]
    pub const fn is_live_at(&self, now_ms: u64) -> bool {
        self.expires_at_ms > now_ms
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        self.is_live_at(current_time_ms())
    }

    #[must_use]
    pub const fn fencing_token_value(&self) -> u64 {
        self.fencing_token.value()
    }
}

/// Persisted on-disk lease record. Retained after release with `active: false`
/// so the monotonic `fencing_token` sequence never regresses.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionLeaseState {
    pub schema_version: String,
    pub session_id: String,
    pub holder_id: String,
    pub fencing_token: FencingToken,
    pub acquired_at_ms: u64,
    pub renewed_at_ms: u64,
    pub expires_at_ms: u64,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_at_ms: Option<u64>,
}

impl SessionLeaseState {
    fn into_lease(self) -> SessionLease {
        SessionLease {
            schema_version: self.schema_version,
            session_id: self.session_id,
            holder_id: self.holder_id,
            fencing_token: self.fencing_token,
            acquired_at_ms: self.acquired_at_ms,
            renewed_at_ms: self.renewed_at_ms,
            expires_at_ms: self.expires_at_ms,
        }
    }
}

/// Structured errors returned by lease and fencing operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LeaseError {
    LeaseConflict {
        session_id: String,
        holder_id: String,
        fencing_token: FencingToken,
        expires_at_ms: u64,
    },
    StaleFencingToken {
        session_id: String,
        expected: FencingToken,
        presented: FencingToken,
        current_holder: String,
    },
    LeaseExpired {
        session_id: String,
        holder_id: String,
        fencing_token: FencingToken,
        expires_at_ms: u64,
        now_ms: u64,
    },
    LeaseNotFound {
        session_id: String,
    },
    InvalidInput(String),
    Io(String),
}

impl fmt::Display for LeaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LeaseConflict {
                session_id,
                holder_id,
                fencing_token,
                expires_at_ms,
            } => write!(
                formatter,
                "session lease conflict for '{session_id}': currently held by '{holder_id}' (fencing_token={fencing_token}, expires_at_ms={expires_at_ms})"
            ),
            Self::StaleFencingToken {
                session_id,
                expected,
                presented,
                current_holder,
            } => write!(
                formatter,
                "stale fencing token for session '{session_id}': presented={presented}, expected={expected}, current_holder='{current_holder}'"
            ),
            Self::LeaseExpired {
                session_id,
                holder_id,
                fencing_token,
                expires_at_ms,
                now_ms,
            } => write!(
                formatter,
                "session lease expired for '{session_id}': holder='{holder_id}', fencing_token={fencing_token}, expires_at_ms={expires_at_ms}, now_ms={now_ms}"
            ),
            Self::LeaseNotFound { session_id } => {
                write!(
                    formatter,
                    "no active lease found for session '{session_id}'"
                )
            }
            Self::InvalidInput(message) => write!(formatter, "invalid lease input: {message}"),
            Self::Io(message) => write!(formatter, "lease I/O error: {message}"),
        }
    }
}

impl std::error::Error for LeaseError {}

impl From<std::io::Error> for LeaseError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<serde_json::Error> for LeaseError {
    fn from(error: serde_json::Error) -> Self {
        Self::Io(format!("lease serialization error: {error}"))
    }
}

/// Exclusive write guard verified against the latest on-disk fencing token.
///
/// Holding this guard keeps both the intra-process and cross-process session
/// lease lock held so no concurrent takeover can interleave between token
/// validation and disk writes.
pub struct FencedWriteGuard {
    lease: SessionLease,
    _lock: SessionLockGuard,
}

impl FencedWriteGuard {
    #[must_use]
    pub fn lease(&self) -> &SessionLease {
        &self.lease
    }

    #[must_use]
    pub const fn fencing_token(&self) -> FencingToken {
        self.lease.fencing_token
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.lease.session_id
    }

    #[must_use]
    pub fn holder_id(&self) -> &str {
        &self.lease.holder_id
    }
}

/// Cross-process session lease manager rooted at a session store directory.
#[derive(Clone, Debug)]
pub struct SessionLeaseManager {
    root: PathBuf,
}

impl SessionLeaseManager {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn lease_path(&self, session_id: &str) -> PathBuf {
        self.root.join(session_id).join(LEASE_STATE_FILE)
    }

    /// Acquires the session lease using the current system wall clock.
    pub fn acquire(
        &self,
        session_id: &str,
        holder_id: &str,
        ttl_ms: u64,
    ) -> Result<SessionLease, LeaseError> {
        self.acquire_at(session_id, holder_id, ttl_ms, current_time_ms())
    }

    /// Acquires the session lease at an explicit timestamp (useful for deterministic tests).
    ///
    /// - If no lease exists, atomically creates the lease file with `fencing_token = 1`.
    /// - If an active, unexpired lease exists, rejects with `LeaseError::LeaseConflict`.
    /// - If the previous lease was released or has expired (`expires_at_ms <= now_ms`),
    ///   safely takes over ownership and advances `fencing_token` by 1.
    pub fn acquire_at(
        &self,
        session_id: &str,
        holder_id: &str,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<SessionLease, LeaseError> {
        validate_session_id(session_id)?;
        validate_holder_id(holder_id)?;
        validate_ttl(ttl_ms)?;

        let _lock = self.lock_session(session_id)?;
        let path = self.lease_path(session_id);
        let existing = read_lease_state(&path)?;

        let is_new = existing.is_none();
        let next_token = match existing {
            None => FencingToken::new(1),
            Some(state) if state.active && state.expires_at_ms > now_ms => {
                return Err(LeaseError::LeaseConflict {
                    session_id: session_id.to_string(),
                    holder_id: state.holder_id,
                    fencing_token: state.fencing_token,
                    expires_at_ms: state.expires_at_ms,
                });
            }
            Some(state) => state.fencing_token.next(),
        };

        let new_state = SessionLeaseState {
            schema_version: SESSION_LEASE_SCHEMA_VERSION.to_string(),
            session_id: session_id.to_string(),
            holder_id: holder_id.to_string(),
            fencing_token: next_token,
            acquired_at_ms: now_ms,
            renewed_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(ttl_ms),
            active: true,
            released_at_ms: None,
        };

        if is_new {
            create_lease_file_exclusive(&path, &new_state)?;
        } else {
            replace_lease_file_atomic(&path, &new_state)?;
        }

        Ok(new_state.into_lease())
    }

    /// Renews an active lease using the current system wall clock.
    pub fn renew(&self, lease: &SessionLease, ttl_ms: u64) -> Result<SessionLease, LeaseError> {
        self.renew_at(lease, ttl_ms, current_time_ms())
    }

    /// Renews an active lease at an explicit timestamp, validating both `holder_id`
    /// and `fencing_token` and rejecting expired or superseded leases.
    pub fn renew_at(
        &self,
        lease: &SessionLease,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<SessionLease, LeaseError> {
        validate_session_id(&lease.session_id)?;
        validate_holder_id(&lease.holder_id)?;
        validate_ttl(ttl_ms)?;

        let _lock = self.lock_session(&lease.session_id)?;
        let path = self.lease_path(&lease.session_id);
        let mut state = verify_active_lease_state(&path, lease, now_ms)?;
        state.renewed_at_ms = now_ms;
        state.expires_at_ms = now_ms.saturating_add(ttl_ms);
        replace_lease_file_atomic(&path, &state)?;
        Ok(state.into_lease())
    }

    /// Releases an active lease using the current system wall clock.
    pub fn release(&self, lease: &SessionLease) -> Result<(), LeaseError> {
        self.release_at(lease, current_time_ms())
    }

    /// Releases an active lease at an explicit timestamp while preserving the
    /// persisted `fencing_token` high-water mark so future acquisitions strictly
    /// advance the token.
    pub fn release_at(&self, lease: &SessionLease, now_ms: u64) -> Result<(), LeaseError> {
        validate_session_id(&lease.session_id)?;
        validate_holder_id(&lease.holder_id)?;

        let _lock = self.lock_session(&lease.session_id)?;
        let path = self.lease_path(&lease.session_id);
        let Some(mut state) = read_lease_state(&path)? else {
            return Err(LeaseError::LeaseNotFound {
                session_id: lease.session_id.clone(),
            });
        };

        if state.fencing_token != lease.fencing_token || state.holder_id != lease.holder_id {
            return Err(LeaseError::StaleFencingToken {
                session_id: lease.session_id.clone(),
                expected: state.fencing_token,
                presented: lease.fencing_token,
                current_holder: state.holder_id,
            });
        }

        if !state.active {
            return Ok(());
        }

        state.active = false;
        state.released_at_ms = Some(now_ms);
        replace_lease_file_atomic(&path, &state)?;
        Ok(())
    }

    /// Returns the currently active lease for `session_id`, if any.
    pub fn inspect(&self, session_id: &str) -> Result<Option<SessionLease>, LeaseError> {
        Ok(self
            .inspect_state(session_id)?
            .filter(|state| state.active)
            .map(SessionLeaseState::into_lease))
    }

    /// Returns the full persisted lease state (including released high-water mark), if any.
    pub fn inspect_state(&self, session_id: &str) -> Result<Option<SessionLeaseState>, LeaseError> {
        validate_session_id(session_id)?;
        let _lock = self.lock_session(session_id)?;
        read_lease_state(&self.lease_path(session_id))
    }

    /// Run maintenance without racing a new acquisition or incrementing the fencing token.
    /// The callback holds the session lock and must not call other lease operations.
    pub fn with_idle_session<T>(
        &self,
        session_id: &str,
        maintain: impl FnOnce() -> SessionResult<T>,
    ) -> SessionResult<Option<T>> {
        validate_session_id(session_id)?;
        let _lock = self.lock_session(session_id)?;
        if read_lease_state(&self.lease_path(session_id))?
            .is_some_and(|state| state.active && state.expires_at_ms > current_time_ms())
        {
            return Ok(None);
        }
        maintain().map(Some)
    }

    /// Verifies that `lease` is still the active, unexpired owner with the latest fencing token.
    pub fn verify(&self, lease: &SessionLease) -> Result<(), LeaseError> {
        self.verify_at(lease, current_time_ms())
    }

    /// Verifies `lease` at an explicit timestamp.
    pub fn verify_at(&self, lease: &SessionLease, now_ms: u64) -> Result<(), LeaseError> {
        validate_session_id(&lease.session_id)?;
        let _lock = self.lock_session(&lease.session_id)?;
        let _ = verify_active_lease_state(&self.lease_path(&lease.session_id), lease, now_ms)?;
        Ok(())
    }

    /// Acquires an exclusive `FencedWriteGuard` verified against the latest fencing token.
    pub fn guard_write(&self, lease: &SessionLease) -> Result<FencedWriteGuard, LeaseError> {
        self.guard_write_at(lease, current_time_ms())
    }

    /// Acquires an exclusive `FencedWriteGuard` verified at an explicit timestamp.
    pub fn guard_write_at(
        &self,
        lease: &SessionLease,
        now_ms: u64,
    ) -> Result<FencedWriteGuard, LeaseError> {
        validate_session_id(&lease.session_id)?;
        let lock = self.lock_session(&lease.session_id)?;
        let state = verify_active_lease_state(&self.lease_path(&lease.session_id), lease, now_ms)?;
        Ok(FencedWriteGuard {
            lease: state.into_lease(),
            _lock: lock,
        })
    }

    /// Executes `write_fn` while holding an exclusive `FencedWriteGuard` verified against
    /// the latest fencing token. Any stale holder is rejected before `write_fn` runs.
    pub fn fenced_write<T, F>(&self, lease: &SessionLease, write_fn: F) -> SessionResult<T>
    where
        F: FnOnce(&FencedWriteGuard) -> SessionResult<T>,
    {
        self.fenced_write_at(lease, current_time_ms(), write_fn)
    }

    /// Executes `write_fn` under a fenced write guard verified at an explicit timestamp.
    pub fn fenced_write_at<T, F>(
        &self,
        lease: &SessionLease,
        now_ms: u64,
        write_fn: F,
    ) -> SessionResult<T>
    where
        F: FnOnce(&FencedWriteGuard) -> SessionResult<T>,
    {
        let guard = self.guard_write_at(lease, now_ms)?;
        write_fn(&guard)
    }

    fn lock_session(&self, session_id: &str) -> Result<SessionLockGuard, LeaseError> {
        let session_dir = self.root.join(session_id);
        fs::create_dir_all(&session_dir)?;
        let lock_path = session_dir.join(LEASE_LOCK_FILE);
        acquire_session_lock(&lock_path)
    }
}

fn verify_active_lease_state(
    path: &Path,
    lease: &SessionLease,
    now_ms: u64,
) -> Result<SessionLeaseState, LeaseError> {
    let Some(state) = read_lease_state(path)? else {
        return Err(LeaseError::LeaseNotFound {
            session_id: lease.session_id.clone(),
        });
    };

    // Check fencing token & holder identity BEFORE expiration so a superseded
    // holder always receives `StaleFencingToken`.
    if state.fencing_token != lease.fencing_token || state.holder_id != lease.holder_id {
        return Err(LeaseError::StaleFencingToken {
            session_id: lease.session_id.clone(),
            expected: state.fencing_token,
            presented: lease.fencing_token,
            current_holder: state.holder_id,
        });
    }

    if !state.active {
        return Err(LeaseError::StaleFencingToken {
            session_id: lease.session_id.clone(),
            expected: state.fencing_token,
            presented: lease.fencing_token,
            current_holder: String::new(),
        });
    }

    if state.expires_at_ms <= now_ms {
        return Err(LeaseError::LeaseExpired {
            session_id: lease.session_id.clone(),
            holder_id: state.holder_id,
            fencing_token: state.fencing_token,
            expires_at_ms: state.expires_at_ms,
            now_ms,
        });
    }

    Ok(state)
}

fn read_lease_state(path: &Path) -> Result<Option<SessionLeaseState>, LeaseError> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(serde_json::from_str::<SessionLeaseState>(&raw)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Atomically creates `path` for a brand-new lease without ever exposing partial JSON.
fn create_lease_file_exclusive(path: &Path, state: &SessionLeaseState) -> Result<(), LeaseError> {
    let staged = write_staged_lease_file(path, state)?;
    match fs::hard_link(&staged, path) {
        Ok(()) => {
            let _ = fs::remove_file(&staged);
            sync_parent_dir(path);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&staged);
            let existing = read_lease_state(path)?;
            if let Some(current) = existing {
                Err(LeaseError::LeaseConflict {
                    session_id: current.session_id,
                    holder_id: current.holder_id,
                    fencing_token: current.fencing_token,
                    expires_at_ms: current.expires_at_ms,
                })
            } else {
                Err(LeaseError::Io(error.to_string()))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {
            // Fallback for filesystems that do not support hard links: write via `create_new`.
            let _ = fs::remove_file(&staged);
            let payload = serialize_lease_bytes(state)?;
            let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
            file.write_all(&payload)?;
            file.sync_data()?;
            sync_parent_dir(path);
            Ok(())
        }
        Err(error) => {
            let _ = fs::remove_file(&staged);
            Err(error.into())
        }
    }
}

/// Atomically replaces an existing `lease.json` via `create_new` staging + `rename`.
fn replace_lease_file_atomic(path: &Path, state: &SessionLeaseState) -> Result<(), LeaseError> {
    let staged = write_staged_lease_file(path, state)?;
    match fs::rename(&staged, path) {
        Ok(()) => {
            sync_parent_dir(path);
            Ok(())
        }
        Err(error) => {
            let _ = fs::remove_file(&staged);
            Err(error.into())
        }
    }
}

fn write_staged_lease_file(path: &Path, state: &SessionLeaseState) -> Result<PathBuf, LeaseError> {
    let parent = path
        .parent()
        .ok_or_else(|| LeaseError::InvalidInput("lease path missing parent".to_string()))?;
    fs::create_dir_all(parent)?;
    let payload = serialize_lease_bytes(state)?;
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".lease.tmp.{}.{seq}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)?;
    file.write_all(&payload)?;
    file.sync_data()?;
    Ok(temp_path)
}

fn serialize_lease_bytes(state: &SessionLeaseState) -> Result<Vec<u8>, LeaseError> {
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
}

fn validate_session_id(session_id: &str) -> Result<(), LeaseError> {
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || session_id.contains('/')
        || session_id.contains('\\')
    {
        return Err(LeaseError::InvalidInput(format!(
            "invalid session_id: '{session_id}'"
        )));
    }
    Ok(())
}

fn validate_holder_id(holder_id: &str) -> Result<(), LeaseError> {
    if holder_id.trim().is_empty() {
        return Err(LeaseError::InvalidInput(
            "holder_id must not be empty".to_string(),
        ));
    }
    Ok(())
}

fn validate_ttl(ttl_ms: u64) -> Result<(), LeaseError> {
    if ttl_ms == 0 {
        return Err(LeaseError::InvalidInput(
            "ttl_ms must be greater than 0".to_string(),
        ));
    }
    Ok(())
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

type PathLockEntry = Arc<(Mutex<bool>, Condvar)>;
type PathLockTable = Mutex<HashMap<PathBuf, PathLockEntry>>;

/// Owned per-path intra-process + cross-process (`fs2`) exclusive lock guard.
pub(crate) struct SessionLockGuard {
    in_process: PathLockEntry,
    _file: File,
}

impl Drop for SessionLockGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.in_process;
        if let Ok(mut held) = lock.lock() {
            *held = false;
            cvar.notify_one();
        }
    }
}

pub(crate) fn acquire_session_lock(lock_path: &Path) -> Result<SessionLockGuard, LeaseError> {
    let key = lock_path.to_path_buf();
    let entry = {
        let mut table = lock_table()
            .lock()
            .map_err(|_| LeaseError::Io("in-process lease lock table poisoned".to_string()))?;
        Arc::clone(
            table
                .entry(key)
                .or_insert_with(|| Arc::new((Mutex::new(false), Condvar::new()))),
        )
    };

    {
        let (lock, cvar) = &*entry;
        let mut held = lock
            .lock()
            .map_err(|_| LeaseError::Io("in-process session lock poisoned".to_string()))?;
        while *held {
            held = cvar
                .wait(held)
                .map_err(|_| LeaseError::Io("in-process session lock poisoned".to_string()))?;
        }
        *held = true;
    }

    let file_result = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .and_then(|file| {
            FileExt::lock_exclusive(&file)?;
            Ok(file)
        });

    match file_result {
        Ok(file) => Ok(SessionLockGuard {
            in_process: entry,
            _file: file,
        }),
        Err(error) => {
            let (lock, cvar) = &*entry;
            if let Ok(mut held) = lock.lock() {
                *held = false;
                cvar.notify_one();
            }
            Err(error.into())
        }
    }
}

fn lock_table() -> &'static PathLockTable {
    static TABLE: OnceLock<PathLockTable> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}
