//! Deterministic side-effect idempotency receipt ledger (`EffectReceiptStore`).
//!
//! Computes canonical SHA-256 idempotency keys over
//! `(turn_id, step_index, tool_name, canonical_args_json)` and persists
//! receipts in a crash-safe JSONL WAL so crash recovery or turn retries
//! replay previously committed results without re-executing side effects.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    EFFECT_RECEIPT_SCHEMA_VERSION, EffectClaim, EffectReceipt, EffectState, ExecutionPhase,
    FencingToken, JsonlWal, SessionLease, SessionLeaseManager, SessionResult, SyncPolicy,
    WalRecoveryReport,
};

const EFFECT_LEDGER_DIR: &str = "effects";
const EFFECT_LEDGER_FILE: &str = "receipts.jsonl";
const IDEMPOTENCY_KEY_DOMAIN: &[u8] = b"openharness.effect_idempotency_key.v1\0";

/// Serializes any JSON `Value` into a deterministic canonical compact string
/// with object keys sorted lexicographically at every nesting depth.
#[must_use]
pub fn canonicalize_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(value, &mut out);
    out
}

fn write_canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => {
            if let Ok(encoded) = serde_json::to_string(text) {
                out.push_str(&encoded);
            } else {
                out.push_str("\"\"");
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                if let Ok(encoded_key) = serde_json::to_string(key) {
                    out.push_str(&encoded_key);
                } else {
                    out.push_str("\"\"");
                }
                out.push(':');
                write_canonical_json(item, out);
            }
            out.push('}');
        }
    }
}

/// Computes a deterministic idempotency key from `(turn_id, step_index, tool_name, canonical_args_json)`.
#[must_use]
pub fn compute_effect_idempotency_key_from_canonical(
    turn_id: &str,
    step_index: u64,
    tool_name: &str,
    canonical_args_json: &str,
) -> String {
    let tuple = json!([turn_id, step_index, tool_name, canonical_args_json]);
    let mut hasher = Sha256::new();
    hasher.update(IDEMPOTENCY_KEY_DOMAIN);
    hasher.update(tuple.to_string().as_bytes());
    format!("eff_{:x}", hasher.finalize())
}

/// Computes a deterministic idempotency key after canonicalizing `args`.
#[must_use]
pub fn compute_effect_idempotency_key(
    turn_id: &str,
    step_index: u64,
    tool_name: &str,
    args: &Value,
) -> String {
    let canonical = canonicalize_json(args);
    compute_effect_idempotency_key_from_canonical(turn_id, step_index, tool_name, &canonical)
}

/// Describes a tool/side-effect invocation whose receipt should be tracked idempotently.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EffectInvocation {
    pub session_id: String,
    pub turn_id: String,
    pub step_index: u64,
    pub tool_name: String,
    pub args: Value,
}

impl EffectInvocation {
    #[must_use]
    pub fn new(
        session_id: impl Into<String>,
        turn_id: impl Into<String>,
        step_index: u64,
        tool_name: impl Into<String>,
        args: Value,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            turn_id: turn_id.into(),
            step_index,
            tool_name: tool_name.into(),
            args,
        }
    }

    #[must_use]
    pub fn canonical_args_json(&self) -> String {
        canonicalize_json(&self.args)
    }

    #[must_use]
    pub fn canonical_args_sha256(&self) -> String {
        let canonical = self.canonical_args_json();
        format!("{:x}", Sha256::digest(canonical.as_bytes()))
    }

    #[must_use]
    pub fn idempotency_key(&self) -> String {
        compute_effect_idempotency_key(&self.turn_id, self.step_index, &self.tool_name, &self.args)
    }
}

/// Result of running a side effect through `EffectReceiptStore::execute_idempotent*`.
#[derive(Clone, Debug, PartialEq)]
pub enum EffectExecutionOutcome {
    /// Side effect ran for the first time (or after a prior failure) and committed.
    Executed(EffectReceipt),
    /// Existing committed receipt matched `idempotency_key`; side effect was NOT re-run.
    Replayed(EffectReceipt),
    /// A prior attempt claimed the effect but never committed/failed (crash mid-effect).
    /// Side effect was NOT re-run to prevent duplicate external mutations.
    AmbiguousInFlight(EffectReceipt),
}

impl EffectExecutionOutcome {
    #[must_use]
    pub const fn receipt(&self) -> &EffectReceipt {
        match self {
            Self::Executed(receipt)
            | Self::Replayed(receipt)
            | Self::AmbiguousInFlight(receipt) => receipt,
        }
    }

    #[must_use]
    pub const fn was_executed(&self) -> bool {
        matches!(self, Self::Executed(_))
    }

    #[must_use]
    pub const fn was_replayed(&self) -> bool {
        matches!(self, Self::Replayed(_))
    }

    #[must_use]
    pub const fn is_ambiguous(&self) -> bool {
        matches!(self, Self::AmbiguousInFlight(_))
    }
}

/// Durable, WAL-backed side-effect idempotency receipt ledger scoped by session store root.
#[derive(Clone, Debug)]
pub struct EffectReceiptStore {
    root: PathBuf,
    sync_policy: SyncPolicy,
}

impl EffectReceiptStore {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            sync_policy: SyncPolicy::EveryRecord,
        }
    }

    #[must_use]
    pub const fn with_sync_policy(mut self, sync_policy: SyncPolicy) -> Self {
        self.sync_policy = sync_policy;
        self
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub const fn sync_policy(&self) -> SyncPolicy {
        self.sync_policy
    }

    #[must_use]
    pub fn wal_path(&self, session_id: &str) -> PathBuf {
        self.root
            .join(session_id)
            .join(EFFECT_LEDGER_DIR)
            .join(EFFECT_LEDGER_FILE)
    }

    /// Scans and self-heals any torn trailing record in the session's effect receipt WAL.
    pub fn recover_wal(&self, session_id: &str) -> SessionResult<WalRecoveryReport> {
        validate_session_component(session_id)?;
        let wal = self.session_wal(session_id);
        let (_records, report) = wal.recover_typed::<EffectReceipt>()?;
        Ok(report)
    }

    /// Looks up the latest persisted receipt for `idempotency_key` in `session_id`.
    pub fn get(
        &self,
        session_id: &str,
        idempotency_key: &str,
    ) -> SessionResult<Option<EffectReceipt>> {
        validate_session_component(session_id)?;
        let wal = self.session_wal(session_id);
        let _lock = wal.lock()?;
        let mut projected = project_receipts_unlocked(&wal)?;
        Ok(projected.remove(idempotency_key))
    }

    /// Looks up the latest persisted receipt matching `invocation`'s deterministic key.
    pub fn lookup(&self, invocation: &EffectInvocation) -> SessionResult<Option<EffectReceipt>> {
        let key = invocation.idempotency_key();
        self.get(&invocation.session_id, &key)
    }

    /// Lists all projected receipts for `session_id` ordered by `(claimed_at_ms, idempotency_key)`.
    pub fn list(&self, session_id: &str) -> SessionResult<Vec<EffectReceipt>> {
        validate_session_component(session_id)?;
        let wal = self.session_wal(session_id);
        let _lock = wal.lock()?;
        let mut receipts: Vec<EffectReceipt> =
            project_receipts_unlocked(&wal)?.into_values().collect();
        receipts.sort_by(|left, right| {
            left.claimed_at_ms
                .cmp(&right.claimed_at_ms)
                .then_with(|| left.idempotency_key.cmp(&right.idempotency_key))
        });
        Ok(receipts)
    }

    /// Atomically claims a side-effect invocation prior to execution.
    ///
    /// - Returns `EffectClaim::AlreadyCommitted` if already committed.
    /// - Returns `EffectClaim::Uncertain` if previously claimed and never committed/failed.
    /// - Otherwise appends a `Claimed` receipt and returns `EffectClaim::Acquired`.
    pub fn claim(&self, invocation: &EffectInvocation) -> SessionResult<EffectClaim> {
        self.claim_internal(invocation, None)
    }

    /// Lease-fenced variant of `claim`. Rejects stale holders before writing.
    pub fn claim_fenced(
        &self,
        invocation: &EffectInvocation,
        lease_manager: &SessionLeaseManager,
        lease: &SessionLease,
    ) -> SessionResult<EffectClaim> {
        ensure_lease_matches_session(&invocation.session_id, lease)?;
        lease_manager.fenced_write(lease, |guard| {
            self.claim_internal(invocation, Some(guard.fencing_token()))
        })
    }

    /// Commits a previously claimed effect receipt with its result summary and payload.
    pub fn commit(
        &self,
        session_id: &str,
        idempotency_key: &str,
        result_summary: Option<String>,
        result: Option<Value>,
    ) -> SessionResult<EffectReceipt> {
        self.commit_internal(session_id, idempotency_key, result_summary, result, None)
    }

    /// Lease-fenced variant of `commit`.
    pub fn commit_fenced(
        &self,
        session_id: &str,
        idempotency_key: &str,
        result_summary: Option<String>,
        result: Option<Value>,
        lease_manager: &SessionLeaseManager,
        lease: &SessionLease,
    ) -> SessionResult<EffectReceipt> {
        ensure_lease_matches_session(session_id, lease)?;
        lease_manager.fenced_write(lease, |guard| {
            self.commit_internal(
                session_id,
                idempotency_key,
                result_summary,
                result,
                Some(guard.fencing_token()),
            )
        })
    }

    /// Marks a claimed effect as failed so a future retry may reclaim and re-execute it.
    pub fn fail(
        &self,
        session_id: &str,
        idempotency_key: &str,
        error: impl Into<String>,
    ) -> SessionResult<EffectReceipt> {
        self.fail_internal(session_id, idempotency_key, error.into(), None)
    }

    /// Lease-fenced variant of `fail`.
    pub fn fail_fenced(
        &self,
        session_id: &str,
        idempotency_key: &str,
        error: impl Into<String>,
        lease_manager: &SessionLeaseManager,
        lease: &SessionLease,
    ) -> SessionResult<EffectReceipt> {
        ensure_lease_matches_session(session_id, lease)?;
        let message = error.into();
        lease_manager.fenced_write(lease, |guard| {
            self.fail_internal(
                session_id,
                idempotency_key,
                message,
                Some(guard.fencing_token()),
            )
        })
    }

    /// Executes `execute_fn` at most once per deterministic `idempotency_key`.
    ///
    /// If a committed receipt already exists on disk, `execute_fn` is skipped and
    /// `EffectExecutionOutcome::Replayed` is returned immediately.
    pub fn execute_idempotent<F>(
        &self,
        invocation: &EffectInvocation,
        execute_fn: F,
    ) -> SessionResult<EffectExecutionOutcome>
    where
        F: FnOnce() -> SessionResult<(Option<String>, Option<Value>)>,
    {
        match self.claim(invocation)? {
            EffectClaim::AlreadyCommitted(receipt) => Ok(EffectExecutionOutcome::Replayed(receipt)),
            EffectClaim::Uncertain(receipt) => {
                Ok(EffectExecutionOutcome::AmbiguousInFlight(receipt))
            }
            EffectClaim::Acquired(claimed) => match execute_fn() {
                Ok((summary, result)) => {
                    let committed = self.commit(
                        &invocation.session_id,
                        &claimed.idempotency_key,
                        summary,
                        result,
                    )?;
                    Ok(EffectExecutionOutcome::Executed(committed))
                }
                Err(error) => {
                    let _ = self.fail(
                        &invocation.session_id,
                        &claimed.idempotency_key,
                        error.to_string(),
                    );
                    Err(error)
                }
            },
        }
    }

    /// Lease-fenced idempotent side-effect execution.
    ///
    /// Verifies `lease` before claiming (blocking stale workers from running `execute_fn`)
    /// and re-verifies `lease` before committing the receipt.
    pub fn execute_idempotent_fenced<F>(
        &self,
        invocation: &EffectInvocation,
        lease_manager: &SessionLeaseManager,
        lease: &SessionLease,
        execute_fn: F,
    ) -> SessionResult<EffectExecutionOutcome>
    where
        F: FnOnce() -> SessionResult<(Option<String>, Option<Value>)>,
    {
        match self.claim_fenced(invocation, lease_manager, lease)? {
            EffectClaim::AlreadyCommitted(receipt) => Ok(EffectExecutionOutcome::Replayed(receipt)),
            EffectClaim::Uncertain(receipt) => {
                Ok(EffectExecutionOutcome::AmbiguousInFlight(receipt))
            }
            EffectClaim::Acquired(claimed) => match execute_fn() {
                Ok((summary, result)) => {
                    let committed = self.commit_fenced(
                        &invocation.session_id,
                        &claimed.idempotency_key,
                        summary,
                        result,
                        lease_manager,
                        lease,
                    )?;
                    Ok(EffectExecutionOutcome::Executed(committed))
                }
                Err(error) => {
                    let _ = self.fail_fenced(
                        &invocation.session_id,
                        &claimed.idempotency_key,
                        error.to_string(),
                        lease_manager,
                        lease,
                    );
                    Err(error)
                }
            },
        }
    }

    fn claim_internal(
        &self,
        invocation: &EffectInvocation,
        fencing_token: Option<FencingToken>,
    ) -> SessionResult<EffectClaim> {
        validate_session_component(&invocation.session_id)?;
        let wal = self.session_wal(&invocation.session_id);
        let _lock = wal.lock()?;
        let projected = project_receipts_unlocked(&wal)?;
        let idempotency_key = invocation.idempotency_key();

        if let Some(existing) = projected.get(&idempotency_key) {
            match existing.state {
                EffectState::Committed => {
                    return Ok(EffectClaim::AlreadyCommitted(existing.clone()));
                }
                EffectState::Claimed => {
                    return Ok(EffectClaim::Uncertain(existing.clone()));
                }
                EffectState::Failed => {}
            }
        }

        let timestamp_ms = current_time_ms();
        let receipt = EffectReceipt {
            schema_version: EFFECT_RECEIPT_SCHEMA_VERSION.to_string(),
            idempotency_key,
            execution_id: invocation.turn_id.clone(),
            phase: ExecutionPhase::Tool,
            state: EffectState::Claimed,
            claimed_at_ms: timestamp_ms,
            updated_at_ms: timestamp_ms,
            result: None,
            session_id: Some(invocation.session_id.clone()),
            turn_id: Some(invocation.turn_id.clone()),
            step_index: Some(invocation.step_index),
            tool_name: Some(invocation.tool_name.clone()),
            canonical_args_sha256: Some(invocation.canonical_args_sha256()),
            result_summary: None,
            error: None,
            fencing_token,
        };
        wal.append_unlocked(&receipt)?;
        Ok(EffectClaim::Acquired(receipt))
    }

    fn commit_internal(
        &self,
        session_id: &str,
        idempotency_key: &str,
        result_summary: Option<String>,
        result: Option<Value>,
        fencing_token: Option<FencingToken>,
    ) -> SessionResult<EffectReceipt> {
        validate_session_component(session_id)?;
        let wal = self.session_wal(session_id);
        let _lock = wal.lock()?;
        let mut projected = project_receipts_unlocked(&wal)?;
        let mut receipt = projected
            .remove(idempotency_key)
            .ok_or_else(|| format!("effect receipt not found: {idempotency_key}"))?;
        if receipt.state == EffectState::Committed {
            return Ok(receipt);
        }
        receipt.state = EffectState::Committed;
        receipt.updated_at_ms = current_time_ms();
        receipt.result_summary = result_summary;
        receipt.result = result;
        receipt.error = None;
        if let Some(token) = fencing_token {
            receipt.fencing_token = Some(token);
        }
        wal.append_unlocked(&receipt)?;
        Ok(receipt)
    }

    fn fail_internal(
        &self,
        session_id: &str,
        idempotency_key: &str,
        error: String,
        fencing_token: Option<FencingToken>,
    ) -> SessionResult<EffectReceipt> {
        validate_session_component(session_id)?;
        let wal = self.session_wal(session_id);
        let _lock = wal.lock()?;
        let mut projected = project_receipts_unlocked(&wal)?;
        let mut receipt = projected
            .remove(idempotency_key)
            .ok_or_else(|| format!("effect receipt not found: {idempotency_key}"))?;
        if receipt.state == EffectState::Committed {
            return Err(format!(
                "cannot mark already-committed effect receipt as failed: {idempotency_key}"
            )
            .into());
        }
        receipt.state = EffectState::Failed;
        receipt.updated_at_ms = current_time_ms();
        receipt.error = Some(error);
        if let Some(token) = fencing_token {
            receipt.fencing_token = Some(token);
        }
        wal.append_unlocked(&receipt)?;
        Ok(receipt)
    }

    fn session_wal(&self, session_id: &str) -> JsonlWal {
        JsonlWal::with_sync_policy(self.wal_path(session_id), self.sync_policy)
    }
}

fn project_receipts_unlocked(wal: &JsonlWal) -> SessionResult<BTreeMap<String, EffectReceipt>> {
    let (records, _report) = wal.recover_typed_unlocked::<EffectReceipt>()?;
    let mut map = BTreeMap::new();
    for receipt in records {
        map.insert(receipt.idempotency_key.clone(), receipt);
    }
    Ok(map)
}

fn ensure_lease_matches_session(session_id: &str, lease: &SessionLease) -> SessionResult<()> {
    if lease.session_id != session_id {
        return Err(crate::LeaseError::InvalidInput(format!(
            "lease session_id '{}' does not match target session '{}'",
            lease.session_id, session_id
        ))
        .into());
    }
    Ok(())
}

fn validate_session_component(session_id: &str) -> SessionResult<()> {
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || session_id.contains('/')
        || session_id.contains('\\')
    {
        return Err(format!("invalid session_id: {session_id}").into());
    }
    Ok(())
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}
