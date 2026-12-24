//! A session lease is owned from admission (before loading the transcript) to finalization.
use openharness_session::{FileSessionStore, LeaseError, SessionLease, SessionLeaseManager};
use std::{
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::Duration,
};

const LEASE_TTL_MS: u64 = 60_000;

pub struct TurnLease {
    manager: SessionLeaseManager,
    lease: SessionLease,
    stop: Sender<()>,
    heartbeat: Option<JoinHandle<()>>,
}

impl TurnLease {
    pub fn acquire(
        store: &FileSessionStore,
        session_id: &str,
        turn_id: &str,
    ) -> Result<Self, LeaseError> {
        if turn_id.is_empty() || matches!(turn_id, "." | "..") || turn_id.contains(['/', '\\']) {
            return Err(LeaseError::InvalidInput("invalid turn_id".into()));
        }
        let manager = store.lease_manager();
        let lease = manager.acquire(
            session_id,
            &format!("{}:{turn_id}", std::process::id()),
            LEASE_TTL_MS,
        )?;
        let (stop, rx) = mpsc::channel();
        let mut guard = Self {
            manager: manager.clone(),
            lease: lease.clone(),
            stop,
            heartbeat: None,
        };
        // Approval waits and provider backoff can both outlast the initial TTL.
        guard.heartbeat = Some(thread::Builder::new().name("turn-lease".into()).spawn(
            move || {
                while let Err(RecvTimeoutError::Timeout) =
                    rx.recv_timeout(Duration::from_millis(LEASE_TTL_MS / 3))
                {
                    if manager.renew(&lease, LEASE_TTL_MS).is_err() {
                        break;
                    }
                }
            },
        )?);
        guard
            .manager
            .fenced_write(&guard.lease, |_| store.recover_session_wals(session_id))
            .map_err(|e| LeaseError::Io(format!("WAL recovery failed: {e}")))?;
        Ok(guard)
    }

    pub fn lease(&self) -> &SessionLease {
        &self.lease
    }
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(heartbeat) = self.heartbeat.take() {
            let _ = heartbeat.join();
        }
        let _ = self.manager.release(&self.lease);
    }
}
