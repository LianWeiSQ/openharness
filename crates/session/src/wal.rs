//! Crash-safe JSONL Write-Ahead Log (WAL) with torn-tail detection, backup,
//! atomic truncation, and configurable fsync policy.
//!
//! When a process is terminated abruptly (`SIGKILL` / power loss) while
//! appending a JSONL line, the trailing frame may lack a terminating newline
//! or contain partial/corrupted bytes. This module distinguishes:
//! - **Torn trailing frames**: backed up as structured forensic metadata and
//!   atomically truncated back to the last committed record offset.
//! - **Mid-file corruption**: explicitly reported via `WalError::MidFileCorruption`
//!   without silently discarding subsequent data.

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    SessionResult,
    lease::{SessionLease, SessionLeaseManager, SessionLockGuard, acquire_session_lock},
};

pub const WAL_RECOVERY_BACKUP_SCHEMA_VERSION: &str = "openagent.wal_recovery_backup.v1";

const WAL_RECOVERY_BACKUP_DIR: &str = ".wal-recovery";
const MAX_BACKUP_RAW_HEX_BYTES: usize = 64 * 1024;
const MAX_BACKUP_PREVIEW_BYTES: usize = 1024;

static WAL_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Controls durability vs. throughput when appending records to a JSONL WAL.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncPolicy {
    /// Balanced mode: flushes userspace buffers without calling `sync_data()` on every record.
    #[default]
    Balanced,
    /// Strict durability mode: invokes `sync_data()` after every appended record.
    EveryRecord,
}

/// Structured outcome returned by JSONL WAL scanning and self-healing recovery.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct WalRecoveryReport {
    pub valid_records: u64,
    pub truncated_bytes: u64,
    pub had_torn_tail: bool,
    pub valid_offset_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torn_reason: Option<String>,
}

/// Forensic metadata persisted whenever a torn trailing WAL frame is truncated.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WalTornFragmentMetadata {
    pub schema_version: String,
    pub source_path: String,
    pub recovered_at_ms: u64,
    pub valid_records: u64,
    pub valid_offset_bytes: u64,
    pub truncated_bytes: u64,
    pub torn_sha256: String,
    pub had_trailing_newline: bool,
    pub reason: String,
    pub raw_preview_utf8_lossy: String,
    pub raw_hex: String,
    pub raw_hex_truncated: bool,
}

/// Structured errors returned by JSONL WAL operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WalError {
    /// Corruption detected before the final frame (followed by subsequent line(s)).
    MidFileCorruption {
        path: PathBuf,
        line_number: u64,
        byte_offset: u64,
        byte_len: u64,
        reason: String,
    },
    /// Strict read encountered an unrecovered torn trailing frame.
    TornTail {
        path: PathBuf,
        valid_records: u64,
        valid_offset_bytes: u64,
        truncated_bytes: u64,
        reason: String,
    },
    Io {
        path: PathBuf,
        message: String,
    },
    Serialization {
        path: PathBuf,
        message: String,
    },
}

impl fmt::Display for WalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MidFileCorruption {
                path,
                line_number,
                byte_offset,
                byte_len,
                reason,
            } => write!(
                formatter,
                "mid-file WAL corruption in '{}' at line {} (offset={}, len={}): {}",
                path.display(),
                line_number,
                byte_offset,
                byte_len,
                reason
            ),
            Self::TornTail {
                path,
                valid_records,
                valid_offset_bytes,
                truncated_bytes,
                reason,
            } => write!(
                formatter,
                "unrecovered torn WAL tail in '{}' after {} valid records (valid_offset={}, trailing_bytes={}): {}",
                path.display(),
                valid_records,
                valid_offset_bytes,
                truncated_bytes,
                reason
            ),
            Self::Io { path, message } => {
                write!(
                    formatter,
                    "WAL I/O error for '{}': {}",
                    path.display(),
                    message
                )
            }
            Self::Serialization { path, message } => write!(
                formatter,
                "WAL serialization error for '{}': {}",
                path.display(),
                message
            ),
        }
    }
}

impl std::error::Error for WalError {}

/// Crash-safe JSONL Write-Ahead Log handle.
#[derive(Clone, Debug)]
pub struct JsonlWal {
    path: PathBuf,
    sync_policy: SyncPolicy,
}

impl JsonlWal {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            sync_policy: SyncPolicy::Balanced,
        }
    }

    #[must_use]
    pub fn with_sync_policy(path: impl Into<PathBuf>, sync_policy: SyncPolicy) -> Self {
        Self {
            path: path.into(),
            sync_policy,
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub const fn sync_policy(&self) -> SyncPolicy {
        self.sync_policy
    }

    /// Appends a single JSON record terminated by `\n`, honoring `SyncPolicy`.
    pub fn append<T: Serialize>(&self, record: &T) -> Result<u64, WalError> {
        let _lock = self.lock()?;
        self.append_unlocked(record)
    }

    /// Appends a single JSON record only after verifying the caller's session lease
    /// and fencing token under an exclusive write guard.
    pub fn append_fenced<T: Serialize>(
        &self,
        lease_manager: &SessionLeaseManager,
        lease: &SessionLease,
        record: &T,
    ) -> SessionResult<u64> {
        lease_manager.fenced_write(lease, |_guard| self.append(record).map_err(Into::into))
    }

    /// Scans the WAL for JSON frame integrity, backing up metadata and atomically
    /// truncating any torn trailing frame. Returns `Err(WalError::MidFileCorruption)`
    /// if a non-trailing frame is corrupted.
    pub fn recover(&self) -> Result<WalRecoveryReport, WalError> {
        let (_records, report) = self.recover_typed::<Value>()?;
        Ok(report)
    }

    /// Scans, self-heals any torn trailing frame, and returns all valid deserialized
    /// records alongside the structured `WalRecoveryReport`.
    pub fn recover_typed<T: DeserializeOwned>(
        &self,
    ) -> Result<(Vec<T>, WalRecoveryReport), WalError> {
        let _lock = self.lock()?;
        self.recover_typed_unlocked()
    }

    /// Strictly reads all records without mutating the file. Fails on either
    /// `MidFileCorruption` or an unrecovered `TornTail`.
    pub fn read_records<T: DeserializeOwned>(&self) -> Result<Vec<T>, WalError> {
        let _lock = self.lock()?;
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(WalError::Io {
                    path: self.path.clone(),
                    message: error.to_string(),
                });
            }
        };
        let scan = scan_wal_bytes::<T>(&self.path, &bytes)?;
        if let Some(torn) = scan.torn_tail {
            return Err(WalError::TornTail {
                path: self.path.clone(),
                valid_records: scan.valid_records,
                valid_offset_bytes: scan.valid_offset as u64,
                truncated_bytes: (bytes.len() - scan.valid_offset) as u64,
                reason: torn.reason,
            });
        }
        Ok(scan.records)
    }

    /// Explicitly syncs the underlying WAL file data to disk.
    pub fn sync(&self) -> Result<(), WalError> {
        let _lock = self.lock()?;
        let file = match OpenOptions::new().read(true).open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(WalError::Io {
                    path: self.path.clone(),
                    message: error.to_string(),
                });
            }
        };
        file.sync_data().map_err(|error| WalError::Io {
            path: self.path.clone(),
            message: error.to_string(),
        })
    }

    pub(crate) fn append_unlocked<T: Serialize>(&self, record: &T) -> Result<u64, WalError> {
        append_jsonl_with_policy(&self.path, record, self.sync_policy)
    }

    pub(crate) fn recover_typed_unlocked<T: DeserializeOwned>(
        &self,
    ) -> Result<(Vec<T>, WalRecoveryReport), WalError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Vec::new(), WalRecoveryReport::default()));
            }
            Err(error) => {
                return Err(WalError::Io {
                    path: self.path.clone(),
                    message: error.to_string(),
                });
            }
        };

        let scan = scan_wal_bytes::<T>(&self.path, &bytes)?;
        let Some(torn) = scan.torn_tail else {
            return Ok((
                scan.records,
                WalRecoveryReport {
                    valid_records: scan.valid_records,
                    truncated_bytes: 0,
                    had_torn_tail: false,
                    valid_offset_bytes: scan.valid_offset as u64,
                    backup_path: None,
                    torn_reason: None,
                },
            ));
        };

        let torn_bytes = &bytes[scan.valid_offset..];
        let truncated_bytes = torn_bytes.len() as u64;
        let backup_path = write_torn_fragment_backup(
            &self.path,
            scan.valid_records,
            scan.valid_offset as u64,
            torn_bytes,
            torn.had_trailing_newline,
            &torn.reason,
        )?;
        atomic_truncate_file(&self.path, &bytes[..scan.valid_offset])?;

        Ok((
            scan.records,
            WalRecoveryReport {
                valid_records: scan.valid_records,
                truncated_bytes,
                had_torn_tail: true,
                valid_offset_bytes: scan.valid_offset as u64,
                backup_path: Some(backup_path),
                torn_reason: Some(torn.reason),
            },
        ))
    }

    pub(crate) fn lock(&self) -> Result<SessionLockGuard, WalError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|error| WalError::Io {
                path: self.path.clone(),
                message: error.to_string(),
            })?;
        }
        let lock_path = wal_lock_path(&self.path);
        acquire_session_lock(&lock_path).map_err(|error| WalError::Io {
            path: self.path.clone(),
            message: error.to_string(),
        })
    }
}

/// Scans and self-heals a JSONL WAL file at `path`.
pub fn recover_jsonl_wal(path: impl AsRef<Path>) -> Result<WalRecoveryReport, WalError> {
    JsonlWal::new(path.as_ref()).recover()
}

/// Appends a single JSON record to `path` with the given `SyncPolicy`.
pub fn append_jsonl_with_policy<T: Serialize>(
    path: &Path,
    record: &T,
    sync_policy: SyncPolicy,
) -> Result<u64, WalError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| WalError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let mut payload = serde_json::to_vec(record).map_err(|error| WalError::Serialization {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    payload.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| WalError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    file.write_all(&payload).map_err(|error| WalError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    match sync_policy {
        SyncPolicy::Balanced => {
            file.flush().map_err(|error| WalError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
        }
        SyncPolicy::EveryRecord => {
            file.sync_data().map_err(|error| WalError::Io {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
        }
    }
    Ok(payload.len() as u64)
}

struct TornTailDetection {
    had_trailing_newline: bool,
    reason: String,
}

struct WalScanOutcome<T> {
    records: Vec<T>,
    valid_records: u64,
    valid_offset: usize,
    torn_tail: Option<TornTailDetection>,
}

fn scan_wal_bytes<T: DeserializeOwned>(
    path: &Path,
    bytes: &[u8],
) -> Result<WalScanOutcome<T>, WalError> {
    let mut records = Vec::new();
    let mut cursor = 0usize;
    let mut line_number = 0u64;
    let mut valid_records = 0u64;
    let mut valid_offset = 0usize;

    while cursor < bytes.len() {
        let (line_slice, next_cursor, has_newline) =
            match bytes[cursor..].iter().position(|&byte| byte == b'\n') {
                Some(rel_nl) => (&bytes[cursor..cursor + rel_nl], cursor + rel_nl + 1, true),
                None => (&bytes[cursor..], bytes.len(), false),
            };
        line_number = line_number.saturating_add(1);
        let is_last_segment = next_cursor == bytes.len();
        let trimmed = line_slice.strip_suffix(b"\r").unwrap_or(line_slice);

        if trimmed.iter().all(u8::is_ascii_whitespace) {
            if has_newline {
                valid_offset = next_cursor;
                cursor = next_cursor;
                continue;
            }
            return Ok(WalScanOutcome {
                records,
                valid_records,
                valid_offset,
                torn_tail: Some(TornTailDetection {
                    had_trailing_newline: false,
                    reason: "unterminated trailing whitespace frame".to_string(),
                }),
            });
        }

        let parsed = match std::str::from_utf8(trimmed) {
            Ok(text) => serde_json::from_str::<T>(text).map_err(|error| error.to_string()),
            Err(error) => Err(format!("invalid UTF-8: {error}")),
        };

        match (has_newline, parsed, is_last_segment) {
            (true, Ok(record), _) => {
                records.push(record);
                valid_records = valid_records.saturating_add(1);
                valid_offset = next_cursor;
                cursor = next_cursor;
            }
            (false, Err(reason), _) => {
                return Ok(WalScanOutcome {
                    records,
                    valid_records,
                    valid_offset,
                    torn_tail: Some(TornTailDetection {
                        had_trailing_newline: false,
                        reason: format!("unterminated trailing frame (missing newline): {reason}"),
                    }),
                });
            }
            (false, Ok(_), _) => {
                return Ok(WalScanOutcome {
                    records,
                    valid_records,
                    valid_offset,
                    torn_tail: Some(TornTailDetection {
                        had_trailing_newline: false,
                        reason: "unterminated trailing frame (missing newline)".to_string(),
                    }),
                });
            }
            (true, Err(reason), true) => {
                return Ok(WalScanOutcome {
                    records,
                    valid_records,
                    valid_offset,
                    torn_tail: Some(TornTailDetection {
                        had_trailing_newline: true,
                        reason: format!("corrupted trailing frame: {reason}"),
                    }),
                });
            }
            (true, Err(reason), false) => {
                return Err(WalError::MidFileCorruption {
                    path: path.to_path_buf(),
                    line_number,
                    byte_offset: cursor as u64,
                    byte_len: (next_cursor - cursor) as u64,
                    reason,
                });
            }
        }
    }

    Ok(WalScanOutcome {
        records,
        valid_records,
        valid_offset,
        torn_tail: None,
    })
}

fn write_torn_fragment_backup(
    wal_path: &Path,
    valid_records: u64,
    valid_offset_bytes: u64,
    torn_bytes: &[u8],
    had_trailing_newline: bool,
    reason: &str,
) -> Result<PathBuf, WalError> {
    let parent = wal_path.parent().unwrap_or_else(|| Path::new("."));
    let backup_dir = parent.join(WAL_RECOVERY_BACKUP_DIR);
    fs::create_dir_all(&backup_dir).map_err(|error| WalError::Io {
        path: backup_dir.clone(),
        message: error.to_string(),
    })?;

    let sha256 = format!("{:x}", Sha256::digest(torn_bytes));
    let short_hash = &sha256[..12];
    let recovered_at_ms = current_time_ms();
    let seq = WAL_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = wal_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("wal");
    let backup_path = backup_dir.join(format!(
        "{stem}.{recovered_at_ms}.{seq}.{short_hash}.torn.json"
    ));

    let preview_slice = &torn_bytes[..torn_bytes.len().min(MAX_BACKUP_PREVIEW_BYTES)];
    let raw_preview_utf8_lossy = String::from_utf8_lossy(preview_slice).into_owned();
    let hex_slice = &torn_bytes[..torn_bytes.len().min(MAX_BACKUP_RAW_HEX_BYTES)];
    let raw_hex = encode_hex(hex_slice);
    let raw_hex_truncated = torn_bytes.len() > MAX_BACKUP_RAW_HEX_BYTES;

    let metadata = WalTornFragmentMetadata {
        schema_version: WAL_RECOVERY_BACKUP_SCHEMA_VERSION.to_string(),
        source_path: wal_path.to_string_lossy().to_string(),
        recovered_at_ms,
        valid_records,
        valid_offset_bytes,
        truncated_bytes: torn_bytes.len() as u64,
        torn_sha256: sha256,
        had_trailing_newline,
        reason: reason.to_string(),
        raw_preview_utf8_lossy,
        raw_hex,
        raw_hex_truncated,
    };

    let mut serialized =
        serde_json::to_vec_pretty(&metadata).map_err(|error| WalError::Serialization {
            path: backup_path.clone(),
            message: error.to_string(),
        })?;
    serialized.push(b'\n');

    let temp_path = backup_dir.join(format!(".backup.tmp.{}.{seq}", std::process::id()));
    let mut temp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|error| WalError::Io {
            path: temp_path.clone(),
            message: error.to_string(),
        })?;
    temp_file
        .write_all(&serialized)
        .and_then(|()| temp_file.sync_data())
        .map_err(|error| {
            let _ = fs::remove_file(&temp_path);
            WalError::Io {
                path: temp_path.clone(),
                message: error.to_string(),
            }
        })?;
    drop(temp_file);
    fs::rename(&temp_path, &backup_path).map_err(|error| {
        let _ = fs::remove_file(&temp_path);
        WalError::Io {
            path: backup_path.clone(),
            message: error.to_string(),
        }
    })?;
    sync_parent_dir(&backup_path);
    Ok(backup_path)
}

fn atomic_truncate_file(path: &Path, valid_prefix: &[u8]) -> Result<(), WalError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let seq = WAL_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("wal");
    let temp_path = parent.join(format!(
        ".{file_name}.truncate.{}.{seq}",
        std::process::id()
    ));

    let mut temp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|error| WalError::Io {
            path: temp_path.clone(),
            message: error.to_string(),
        })?;
    temp_file
        .write_all(valid_prefix)
        .and_then(|()| temp_file.sync_data())
        .map_err(|error| {
            let _ = fs::remove_file(&temp_path);
            WalError::Io {
                path: temp_path.clone(),
                message: error.to_string(),
            }
        })?;
    drop(temp_file);

    fs::rename(&temp_path, path).map_err(|error| {
        let _ = fs::remove_file(&temp_path);
        WalError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        }
    })?;
    sync_parent_dir(path);
    Ok(())
}

fn wal_lock_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|item| item.to_str())
        .unwrap_or("wal");
    parent.join(format!(".{name}.wal.lock"))
}

fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}
