use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Barrier,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use openharness_protocol::{ChatMessage, Role};
use openharness_session::{
    DurableExecutionStore, EffectClaim, EffectExecutionOutcome, EffectInvocation,
    EffectReceiptStore, EffectState, ExecutionPhase, ExecutionStatus, FencingToken,
    FileSessionStore, JsonlWal, LeaseError, NewExecution, RecoveryPolicy, Session,
    SessionEventOptions, SessionLeaseManager, SessionStatus, StartRunOptions, SyncPolicy, WalError,
    WalTornFragmentMetadata, canonicalize_json, compute_effect_idempotency_key,
    compute_effect_idempotency_key_from_canonical, recover_jsonl_wal,
};
use serde_json::{Value, json};

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after UNIX epoch")
        .as_nanos();
    let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()));
    fs::create_dir_all(&path).expect("temp dir creates");
    path
}

#[test]
fn lease_mutual_exclusion_renew_release_and_monotonic_fencing() {
    let root = unique_temp_dir("oh-lease-lifecycle");
    let leases = SessionLeaseManager::new(&root);

    let lease_a = leases
        .acquire_at("sess_alpha", "worker-a", 500, 1_000)
        .expect("initial acquire succeeds");
    assert_eq!(lease_a.fencing_token, FencingToken::new(1));
    assert_eq!(lease_a.acquired_at_ms, 1_000);
    assert_eq!(lease_a.expires_at_ms, 1_500);
    assert!(lease_a.is_live_at(1_499));
    assert!(!lease_a.is_live_at(1_500));

    // Concurrent acquire before TTL expires must fail with LeaseConflict.
    let conflict = leases
        .acquire_at("sess_alpha", "worker-b", 500, 1_200)
        .expect_err("unexpired lease blocks second holder");
    assert_eq!(
        conflict,
        LeaseError::LeaseConflict {
            session_id: "sess_alpha".to_string(),
            holder_id: "worker-a".to_string(),
            fencing_token: FencingToken::new(1),
            expires_at_ms: 1_500,
        }
    );

    // Renewal preserves fencing_token and acquired_at_ms while extending expires_at_ms.
    let renewed_a = leases
        .renew_at(&lease_a, 600, 1_400)
        .expect("holder-a renews live lease");
    assert_eq!(renewed_a.fencing_token, FencingToken::new(1));
    assert_eq!(renewed_a.acquired_at_ms, 1_000);
    assert_eq!(renewed_a.renewed_at_ms, 1_400);
    assert_eq!(renewed_a.expires_at_ms, 2_000);

    // A forged lease with matching token but wrong holder_id cannot renew or release.
    let mut forged = renewed_a.clone();
    forged.holder_id = "worker-b".to_string();
    assert!(matches!(
        leases.renew_at(&forged, 600, 1_450),
        Err(LeaseError::StaleFencingToken { .. })
    ));
    assert!(matches!(
        leases.release_at(&forged, 1_450),
        Err(LeaseError::StaleFencingToken { .. })
    ));

    // Clean release deactivates the lease while retaining the monotonic token high-water mark.
    leases
        .release_at(&renewed_a, 1_460)
        .expect("holder-a releases lease");
    assert_eq!(
        leases.inspect("sess_alpha").expect("inspect succeeds"),
        None
    );
    let persisted = leases
        .inspect_state("sess_alpha")
        .expect("inspect_state succeeds")
        .expect("state retained");
    assert!(!persisted.active);
    assert_eq!(persisted.fencing_token, FencingToken::new(1));

    // Released holder cannot perform fenced writes with its old token.
    let stale_after_release = leases
        .verify_at(&renewed_a, 1_470)
        .expect_err("released lease cannot validate");
    assert!(matches!(
        stale_after_release,
        LeaseError::StaleFencingToken { .. }
    ));

    // Next acquisition advances fencing_token strictly to 2.
    let lease_b = leases
        .acquire_at("sess_alpha", "worker-b", 500, 1_480)
        .expect("worker-b acquires after release");
    assert_eq!(lease_b.fencing_token, FencingToken::new(2));
    assert_eq!(lease_b.holder_id, "worker-b");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn expired_dead_lease_takeover_advances_fencing_token_and_fences_stale_writes() {
    let root = unique_temp_dir("oh-lease-takeover");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace creates");

    let session_store = FileSessionStore::new(&root);
    let durable_store = DurableExecutionStore::new(&root);
    let leases = session_store.lease_manager();

    // Worker 1 acquires a short-lived lease.
    let old_lease = leases
        .acquire_at("sess_fence", "worker-old", 200, 1_000)
        .expect("old worker acquires lease");
    assert_eq!(old_lease.fencing_token, FencingToken::new(1));

    // Once TTL expires at t=1_200, renewal by the old worker fails with LeaseExpired.
    let expired_renew = leases
        .renew_at(&old_lease, 200, 1_200)
        .expect_err("expired lease cannot renew");
    assert_eq!(
        expired_renew,
        LeaseError::LeaseExpired {
            session_id: "sess_fence".to_string(),
            holder_id: "worker-old".to_string(),
            fencing_token: FencingToken::new(1),
            expires_at_ms: 1_200,
            now_ms: 1_200,
        }
    );

    // Worker 2 safely takes over the dead lease with real wall-clock TTL so store fenced helpers pass.
    let new_lease = leases
        .acquire("sess_fence", "worker-new", 60_000)
        .expect("new worker takes over expired lease");
    assert_eq!(new_lease.fencing_token, FencingToken::new(2));
    assert_eq!(new_lease.holder_id, "worker-new");

    // Old worker's fenced closure is never invoked and returns StaleFencingToken.
    let stale_ran = Arc::new(AtomicUsize::new(0));
    let stale_ran_ref = Arc::clone(&stale_ran);
    let err = leases
        .fenced_write(&old_lease, move |_guard| {
            stale_ran_ref.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .expect_err("stale token must be rejected");
    assert_eq!(stale_ran.load(Ordering::SeqCst), 0);
    let lease_err = err
        .downcast_ref::<LeaseError>()
        .expect("error is LeaseError");
    assert_eq!(
        lease_err,
        &LeaseError::StaleFencingToken {
            session_id: "sess_fence".to_string(),
            expected: FencingToken::new(2),
            presented: FencingToken::new(1),
            current_holder: "worker-new".to_string(),
        }
    );

    // Fenced FileSessionStore & DurableExecutionStore writes reject old_lease and accept new_lease.
    let mut session = Session::new("sess_fence", &workspace);
    session.status = SessionStatus::Running;
    session_store
        .start_run(
            &mut session,
            StartRunOptions {
                run_id: "run_1".to_string(),
                trace_id: "trace_1".to_string(),
                agent_name: "agent".to_string(),
                model_id: None,
                provider_id: None,
                permission: "FULL".to_string(),
                max_steps: 4,
                started_at_ms: Some(1_000),
            },
        )
        .expect("run starts");

    let stale_msg = ChatMessage {
        role: Role::User,
        content: "stale writer payload".to_string(),
        name: None,
        tool_call_id: None,
        metadata: Default::default(),
    };
    let append_err = session_store
        .append_message_fenced(&session, &stale_msg, "run_1", 0, &old_lease)
        .expect_err("stale append_message_fenced must fail");
    assert!(matches!(
        append_err.downcast_ref::<LeaseError>(),
        Some(LeaseError::StaleFencingToken { .. })
    ));

    let save_err = session_store
        .save_state_fenced(&session, Some("run_1"), &old_lease)
        .expect_err("stale save_state_fenced must fail");
    assert!(matches!(
        save_err.downcast_ref::<LeaseError>(),
        Some(LeaseError::StaleFencingToken { .. })
    ));

    let event_err = session_store
        .record_event_fenced(
            "sess_fence",
            "run_1",
            "stale.event",
            SessionEventOptions::default(),
            &old_lease,
        )
        .expect_err("stale record_event_fenced must fail");
    assert!(matches!(
        event_err.downcast_ref::<LeaseError>(),
        Some(LeaseError::StaleFencingToken { .. })
    ));

    // DurableExecutionStore fenced writes also block the stale token.
    let create_err = durable_store
        .create_fenced(
            NewExecution::turn("sess_fence", "turn_1", "req-1"),
            &old_lease,
        )
        .expect_err("stale create_fenced must fail");
    assert!(matches!(
        create_err.downcast_ref::<LeaseError>(),
        Some(LeaseError::StaleFencingToken { .. })
    ));

    // New holder succeeds on both FileSessionStore and DurableExecutionStore fenced writes.
    let valid_msg = ChatMessage {
        role: Role::User,
        content: "new owner payload".to_string(),
        name: None,
        tool_call_id: None,
        metadata: Default::default(),
    };
    session.add(valid_msg.clone());
    session_store
        .append_message_fenced(&session, &valid_msg, "run_1", 0, &new_lease)
        .expect("new owner appends message");
    session_store
        .save_state_fenced(&session, Some("run_1"), &new_lease)
        .expect("new owner saves state");

    durable_store
        .create_fenced(
            NewExecution::turn("sess_fence", "turn_1", "req-1"),
            &new_lease,
        )
        .expect("new owner creates execution");
    let running = durable_store
        .transition_fenced(
            "sess_fence",
            "turn_1",
            ExecutionStatus::Running,
            ExecutionPhase::Tool,
            None,
            &new_lease,
        )
        .expect("new owner transitions execution");
    assert_eq!(running.status, ExecutionStatus::Running);

    // Cross-session misuse of new_lease on another session is rejected.
    let cross_err = durable_store
        .create_fenced(
            NewExecution::turn("other_session", "turn_other", "req-other"),
            &new_lease,
        )
        .expect_err("lease for sess_fence must not work on other_session");
    assert!(matches!(
        cross_err.downcast_ref::<LeaseError>(),
        Some(LeaseError::InvalidInput(_))
    ));

    // Verify stale payload never landed in persisted session state.
    let loaded = session_store
        .load_session("sess_fence")
        .expect("session loads");
    assert_eq!(loaded.messages.len(), 1);
    assert_eq!(loaded.messages[0].content, "new owner payload");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn concurrent_threads_enforce_single_lease_winner_and_strict_monotonic_tokens() {
    let root = unique_temp_dir("oh-lease-threads");
    let thread_count = 8usize;
    let barrier = Arc::new(Barrier::new(thread_count));
    let winners = Arc::new(AtomicUsize::new(0));
    let conflicts = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for idx in 0..thread_count {
        let root_clone = root.clone();
        let barrier_clone = Arc::clone(&barrier);
        let winners_clone = Arc::clone(&winners);
        let conflicts_clone = Arc::clone(&conflicts);
        handles.push(thread::spawn(move || {
            let manager = SessionLeaseManager::new(root_clone);
            barrier_clone.wait();
            match manager.acquire_at("sess_race", &format!("thread-{idx}"), 10_000, 5_000) {
                Ok(lease) => {
                    assert_eq!(lease.fencing_token, FencingToken::new(1));
                    winners_clone.fetch_add(1, Ordering::SeqCst);
                }
                Err(LeaseError::LeaseConflict { fencing_token, .. }) => {
                    assert_eq!(fencing_token, FencingToken::new(1));
                    conflicts_clone.fetch_add(1, Ordering::SeqCst);
                }
                Err(other) => panic!("unexpected lease error: {other}"),
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread completes");
    }

    assert_eq!(winners.load(Ordering::SeqCst), 1);
    assert_eq!(conflicts.load(Ordering::SeqCst), thread_count - 1);

    // Sequential handoffs strictly increment fencing_token 2..=6.
    let manager = SessionLeaseManager::new(&root);
    for expected_token in 2..=6u64 {
        let now = 20_000 + expected_token * 1_000;
        let lease = manager
            .acquire_at("sess_race", &format!("handoff-{expected_token}"), 500, now)
            .expect("expired lease takeover succeeds");
        assert_eq!(lease.fencing_token, FencingToken::new(expected_token));
    }

    let _ = fs::remove_dir_all(root);
}

#[test]
fn cross_process_lease_acquisition_allows_exactly_one_owner() {
    const CHILD_ROOT_ENV: &str = "OH_TEST_LEASE_CROSS_PROC_ROOT";
    const CHILD_HOLDER_ENV: &str = "OH_TEST_LEASE_CROSS_PROC_HOLDER";
    const CHILD_OUT_ENV: &str = "OH_TEST_LEASE_CROSS_PROC_OUT";

    if let (Some(root), Some(holder), Some(out_dir)) = (
        std::env::var_os(CHILD_ROOT_ENV),
        std::env::var_os(CHILD_HOLDER_ENV),
        std::env::var_os(CHILD_OUT_ENV),
    ) {
        let manager = SessionLeaseManager::new(PathBuf::from(root));
        let holder = holder.to_string_lossy().to_string();
        let outcome = match manager.acquire_at("sess_xproc", &holder, 60_000, 10_000) {
            Ok(lease) => format!("WON:{}", lease.fencing_token),
            Err(LeaseError::LeaseConflict { fencing_token, .. }) => {
                format!("CONFLICT:{fencing_token}")
            }
            Err(other) => panic!("unexpected cross-process lease error: {other}"),
        };
        fs::write(
            PathBuf::from(out_dir).join(format!("{holder}.txt")),
            outcome,
        )
        .expect("child writes outcome");
        return;
    }

    let root = unique_temp_dir("oh-lease-xproc");
    let out_dir = root.join("outcomes");
    fs::create_dir_all(&out_dir).expect("outcomes dir creates");
    let exe = std::env::current_exe().expect("test executable resolves");

    let mut children = ["proc-1", "proc-2", "proc-3", "proc-4"].map(|holder| {
        Command::new(&exe)
            .args([
                "--exact",
                "cross_process_lease_acquisition_allows_exactly_one_owner",
            ])
            .env(CHILD_ROOT_ENV, &root)
            .env(CHILD_HOLDER_ENV, holder)
            .env(CHILD_OUT_ENV, &out_dir)
            .spawn()
            .expect("child spawns")
    });

    for child in &mut children {
        assert!(child.wait().expect("child waits").success());
    }

    let mut won = 0usize;
    let mut conflicted = 0usize;
    for holder in ["proc-1", "proc-2", "proc-3", "proc-4"] {
        let content =
            fs::read_to_string(out_dir.join(format!("{holder}.txt"))).expect("outcome file reads");
        if content == "WON:1" {
            won += 1;
        } else if content == "CONFLICT:1" {
            conflicted += 1;
        } else {
            panic!("unexpected outcome for {holder}: {content}");
        }
    }
    assert_eq!(won, 1, "exactly one process may acquire the lease");
    assert_eq!(
        conflicted, 3,
        "all competing processes must see LeaseConflict"
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn wal_recovers_torn_trailing_frame_backs_up_metadata_and_truncates_atomically() {
    let root = unique_temp_dir("oh-wal-torn-tail");
    let wal_path = root.join("events.jsonl");
    let wal = JsonlWal::with_sync_policy(&wal_path, SyncPolicy::EveryRecord);

    for seq in 1..=3u64 {
        wal.append(&json!({"seq": seq, "event": format!("step_{seq}")}))
            .expect("record appends");
    }
    let clean_len = fs::metadata(&wal_path).expect("metadata reads").len();

    // Simulate SIGKILL leaving a half-written JSON line without trailing newline.
    let torn_fragment = br#"{"seq":4,"event":"step_4","payload":"interrupted_by_sigki"#;
    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&wal_path)
            .expect("wal opens for raw append");
        file.write_all(torn_fragment).expect("torn fragment writes");
    }

    // Strict read fails loudly before recovery.
    let strict_err = wal
        .read_records::<Value>()
        .expect_err("strict read must detect torn tail");
    assert!(matches!(
        strict_err,
        WalError::TornTail {
            valid_records: 3,
            truncated_bytes,
            ..
        } if truncated_bytes == torn_fragment.len() as u64
    ));

    // Self-healing recovery truncates back to clean_len and writes forensic backup metadata.
    let (records, report) = wal.recover_typed::<Value>().expect("wal recovery succeeds");
    assert_eq!(records.len(), 3);
    assert_eq!(report.valid_records, 3);
    assert!(report.had_torn_tail);
    assert_eq!(report.truncated_bytes, torn_fragment.len() as u64);
    assert_eq!(report.valid_offset_bytes, clean_len);

    let backup_path = report
        .backup_path
        .as_ref()
        .expect("backup metadata path recorded");
    assert!(backup_path.exists());
    let backup: WalTornFragmentMetadata =
        serde_json::from_str(&fs::read_to_string(backup_path).expect("backup reads"))
            .expect("backup parses");
    assert_eq!(backup.valid_records, 3);
    assert_eq!(backup.valid_offset_bytes, clean_len);
    assert_eq!(backup.truncated_bytes, torn_fragment.len() as u64);
    assert!(!backup.had_trailing_newline);
    assert!(
        backup
            .raw_preview_utf8_lossy
            .contains("interrupted_by_sigki")
    );
    assert!(!backup.raw_hex.is_empty());

    // Disk file matches exact valid offset.
    assert_eq!(
        fs::metadata(&wal_path).expect("metadata reads").len(),
        clean_len
    );

    // Second recovery pass is a no-op.
    let second_report = wal.recover().expect("second recovery succeeds");
    assert_eq!(second_report.valid_records, 3);
    assert_eq!(second_report.truncated_bytes, 0);
    assert!(!second_report.had_torn_tail);
    assert!(second_report.backup_path.is_none());

    // Appending a new record after recovery works seamlessly.
    wal.append(&json!({"seq": 4, "event": "step_4_recovered"}))
        .expect("post-recovery append succeeds");
    let final_records = wal
        .read_records::<Value>()
        .expect("strict read succeeds after recovery");
    assert_eq!(final_records.len(), 4);
    assert_eq!(final_records[3]["event"], json!("step_4_recovered"));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn wal_handles_unterminated_valid_json_invalid_utf8_and_corrupted_last_line() {
    let root = unique_temp_dir("oh-wal-tail-variants");

    // 1. Valid-looking JSON lacking a terminating newline (e.g., truncated number or un-committed frame).
    let no_nl_path = root.join("no_newline.jsonl");
    fs::write(&no_nl_path, b"{\"seq\":1}\n{\"seq\":2}").expect("fixture writes");
    let report = recover_jsonl_wal(&no_nl_path).expect("no-newline tail recovers");
    assert_eq!(report.valid_records, 1);
    assert!(report.had_torn_tail);
    assert_eq!(report.truncated_bytes, 9);
    assert_eq!(fs::read(&no_nl_path).expect("file reads"), b"{\"seq\":1}\n");

    // 2. Invalid UTF-8 bytes at the tail (SIGKILL mid multi-byte UTF-8 sequence).
    let bad_utf8_path = root.join("bad_utf8.jsonl");
    let mut raw = b"{\"seq\":1}\n{\"seq\":2}\n".to_vec();
    raw.extend_from_slice(&[0x7b, 0x22, 0xff, 0xfe, 0x80]);
    fs::write(&bad_utf8_path, &raw).expect("fixture writes");
    let report = recover_jsonl_wal(&bad_utf8_path).expect("bad-utf8 tail recovers");
    assert_eq!(report.valid_records, 2);
    assert!(report.had_torn_tail);
    assert_eq!(report.truncated_bytes, 5);
    assert_eq!(
        fs::read(&bad_utf8_path).expect("file reads"),
        b"{\"seq\":1}\n{\"seq\":2}\n"
    );

    // 3. Corrupted final line that happens to end with a newline.
    let bad_last_path = root.join("bad_last_line.jsonl");
    fs::write(&bad_last_path, b"{\"seq\":1}\n{corrupted_last_frame\n").expect("fixture writes");
    let report = recover_jsonl_wal(&bad_last_path).expect("corrupted final frame recovers");
    assert_eq!(report.valid_records, 1);
    assert!(report.had_torn_tail);
    assert_eq!(
        report.truncated_bytes,
        b"{corrupted_last_frame\n".len() as u64
    );
    assert_eq!(
        fs::read(&bad_last_path).expect("file reads"),
        b"{\"seq\":1}\n"
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn wal_rejects_mid_file_corruption_without_modifying_file() {
    let root = unique_temp_dir("oh-wal-mid-corrupt");

    // Case A: corrupted line 2 followed by valid line 3.
    let mid_path = root.join("mid_corrupt.jsonl");
    let original = b"{\"seq\":1}\n{CORRUPTED_MIDDLE_RECORD\n{\"seq\":3}\n";
    fs::write(&mid_path, original).expect("fixture writes");

    let err = recover_jsonl_wal(&mid_path).expect_err("mid-file corruption must error");
    assert!(matches!(
        err,
        WalError::MidFileCorruption {
            line_number: 2,
            byte_offset: 10,
            ..
        }
    ));
    // File must remain untouched (never silently truncated).
    assert_eq!(fs::read(&mid_path).expect("file reads"), original);

    // Case B: corrupted line 1 followed by valid line 2.
    let head_path = root.join("head_corrupt.jsonl");
    let head_original = b"not-json\n{\"seq\":2}\n";
    fs::write(&head_path, head_original).expect("fixture writes");
    let head_err = recover_jsonl_wal(&head_path).expect_err("line-1 corruption must error");
    assert!(matches!(
        head_err,
        WalError::MidFileCorruption {
            line_number: 1,
            byte_offset: 0,
            ..
        }
    ));
    assert_eq!(fs::read(&head_path).expect("file reads"), head_original);

    // Case C: two corrupted lines at end (first corrupted line is followed by another line).
    let double_corrupt_path = root.join("double_corrupt.jsonl");
    let double_original = b"{\"seq\":1}\n{bad_one\n{bad_two\n";
    fs::write(&double_corrupt_path, double_original).expect("fixture writes");
    let double_err =
        recover_jsonl_wal(&double_corrupt_path).expect_err("multi-line corruption must error");
    assert!(matches!(
        double_err,
        WalError::MidFileCorruption { line_number: 2, .. }
    ));
    assert_eq!(
        fs::read(&double_corrupt_path).expect("file reads"),
        double_original
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn wal_recovery_integrates_with_session_store_durable_store_and_sync_policies() {
    let root = unique_temp_dir("oh-wal-store-integration");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace creates");

    let session_store = FileSessionStore::new(&root).with_sync_policy(SyncPolicy::EveryRecord);
    assert_eq!(session_store.sync_policy(), SyncPolicy::EveryRecord);
    let durable_store = DurableExecutionStore::new(&root).with_sync_policy(SyncPolicy::Balanced);
    assert_eq!(durable_store.sync_policy(), SyncPolicy::Balanced);

    let mut session = Session::new("sess_crash", &workspace);
    session.status = SessionStatus::Running;
    session_store
        .start_run(
            &mut session,
            StartRunOptions {
                run_id: "run_crash".to_string(),
                trace_id: "trace_crash".to_string(),
                agent_name: "agent".to_string(),
                model_id: None,
                provider_id: None,
                permission: "FULL".to_string(),
                max_steps: 4,
                started_at_ms: Some(100),
            },
        )
        .expect("run starts");
    let message = ChatMessage {
        role: Role::User,
        content: "survives sigkill".to_string(),
        name: None,
        tool_call_id: None,
        metadata: Default::default(),
    };
    session.add(message.clone());
    session_store
        .append_message(&session, &message, "run_crash", 0)
        .expect("message appends");

    let mut spec = NewExecution::turn("sess_crash", "turn_crash", "req-crash");
    spec.status = ExecutionStatus::Running;
    spec.phase = ExecutionPhase::Provider;
    durable_store.create(spec).expect("turn creates");

    // Inject torn trailing frames into transcript.jsonl, events.jsonl, and lifecycle.jsonl.
    let transcript_path = root.join("sess_crash").join("transcript.jsonl");
    let events_path = root
        .join("sess_crash")
        .join("runs")
        .join("run_crash")
        .join("events.jsonl");
    let lifecycle_path = durable_store.ledger_path("sess_crash");
    for path in [&transcript_path, &events_path, &lifecycle_path] {
        let mut file = OpenOptions::new()
            .append(true)
            .open(path)
            .expect("jsonl opens");
        file.write_all(b"{\"partial_sigkill_frame\":")
            .expect("torn tail writes");
    }

    let reports = session_store
        .recover_session_wals("sess_crash")
        .expect("session WAL recovery succeeds");
    assert!(reports["transcript.jsonl"].had_torn_tail);
    assert!(reports["runs/run_crash/events.jsonl"].had_torn_tail);
    assert!(reports["lifecycle.jsonl"].had_torn_tail);

    // Both stores load and recover cleanly after WAL self-healing.
    let loaded = session_store
        .load_session("sess_crash")
        .expect("session loads cleanly after WAL recovery");
    assert_eq!(loaded.messages.len(), 1);
    assert_eq!(loaded.messages[0].content, "survives sigkill");

    let recovered = durable_store
        .recover_session("sess_crash", &RecoveryPolicy::default(), u64::MAX)
        .expect("durable session recovers after WAL recovery");
    assert_eq!(recovered.len(), 1);

    let _ = fs::remove_dir_all(root);
}

#[test]
fn effect_idempotency_key_canonicalizes_nested_json_deterministically() {
    let args_a = json!({
        "z": 1,
        "a": { "d": true, "b": [3, { "y": "two", "x": "one" }, 1] },
        "m": null
    });
    let args_b = json!({
        "m": null,
        "a": { "b": [3, { "x": "one", "y": "two" }, 1], "d": true },
        "z": 1
    });

    let canon_a = canonicalize_json(&args_a);
    let canon_b = canonicalize_json(&args_b);
    assert_eq!(canon_a, canon_b);
    assert_eq!(
        canon_a,
        r#"{"a":{"b":[3,{"x":"one","y":"two"},1],"d":true},"m":null,"z":1}"#
    );

    let key_a = compute_effect_idempotency_key("turn_1", 2, "write_file", &args_a);
    let key_b = compute_effect_idempotency_key("turn_1", 2, "write_file", &args_b);
    let key_c = compute_effect_idempotency_key_from_canonical("turn_1", 2, "write_file", &canon_a);
    assert_eq!(key_a, key_b);
    assert_eq!(key_a, key_c);
    assert!(key_a.starts_with("eff_"));

    // Any difference in turn_id, step_index, tool_name, or args changes the key.
    assert_ne!(
        key_a,
        compute_effect_idempotency_key("turn_2", 2, "write_file", &args_a)
    );
    assert_ne!(
        key_a,
        compute_effect_idempotency_key("turn_1", 3, "write_file", &args_a)
    );
    assert_ne!(
        key_a,
        compute_effect_idempotency_key("turn_1", 2, "edit_file", &args_a)
    );
    assert_ne!(
        compute_effect_idempotency_key("a:b", 1, "c", &json!({})),
        compute_effect_idempotency_key("a", 1, "b:c", &json!({}))
    );
}

#[test]
fn effect_receipt_store_prevents_duplicate_side_effects_across_restart_and_torn_wal() {
    let root = unique_temp_dir("oh-effect-receipts");
    let target_file = root.join("side_effect_output.log");
    let executions = Arc::new(AtomicUsize::new(0));

    let invocation_first = EffectInvocation::new(
        "sess_effects",
        "turn_42",
        3,
        "write_file",
        json!({"path": "config.toml", "content": "mode=prod", "create": true}),
    );

    // First process executes the side effect and persists a committed receipt.
    let store_first = EffectReceiptStore::new(&root);
    let exec_ref = Arc::clone(&executions);
    let target_ref = target_file.clone();
    let first_outcome = store_first
        .execute_idempotent(&invocation_first, move || {
            exec_ref.fetch_add(1, Ordering::SeqCst);
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&target_ref)?;
            writeln!(file, "written-once")?;
            Ok((
                Some("wrote config.toml (9 bytes)".to_string()),
                Some(json!({"bytes_written": 9, "ok": true})),
            ))
        })
        .expect("first side effect executes");
    assert!(matches!(first_outcome, EffectExecutionOutcome::Executed(_)));
    assert!(first_outcome.was_executed());
    assert_eq!(first_outcome.receipt().state, EffectState::Committed);
    assert_eq!(
        first_outcome.receipt().result_summary.as_deref(),
        Some("wrote config.toml (9 bytes)")
    );
    assert_eq!(executions.load(Ordering::SeqCst), 1);

    // Simulate abrupt crash appending a torn tail to receipts.jsonl and restarting a fresh store instance.
    let wal_path = store_first.wal_path("sess_effects");
    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&wal_path)
            .expect("receipt wal opens");
        file.write_all(b"{\"schema_version\":\"openagent.effect_receipt.v1\",\"partial")
            .expect("torn tail writes");
    }
    drop(store_first);

    // New process with same invocation (different JSON key order) replays the persisted receipt.
    let store_restarted = EffectReceiptStore::new(&root);
    let invocation_retry = EffectInvocation::new(
        "sess_effects",
        "turn_42",
        3,
        "write_file",
        json!({"create": true, "content": "mode=prod", "path": "config.toml"}),
    );
    assert_eq!(
        invocation_first.idempotency_key(),
        invocation_retry.idempotency_key()
    );

    let exec_ref_2 = Arc::clone(&executions);
    let target_ref_2 = target_file.clone();
    let replay_outcome = store_restarted
        .execute_idempotent(&invocation_retry, move || {
            exec_ref_2.fetch_add(1, Ordering::SeqCst);
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&target_ref_2)?;
            writeln!(file, "duplicate-write-must-not-happen")?;
            Ok((None, None))
        })
        .expect("retry replays committed receipt");
    assert!(matches!(
        replay_outcome,
        EffectExecutionOutcome::Replayed(_)
    ));
    assert!(replay_outcome.was_replayed());
    assert_eq!(
        replay_outcome.receipt().result,
        Some(json!({"bytes_written": 9, "ok": true}))
    );
    assert_eq!(
        replay_outcome.receipt().result_summary.as_deref(),
        Some("wrote config.toml (9 bytes)")
    );
    assert_eq!(
        executions.load(Ordering::SeqCst),
        1,
        "side effect must not run twice"
    );
    assert_eq!(
        fs::read_to_string(&target_file).expect("target file reads"),
        "written-once\n"
    );

    // Crash mid-effect (claimed without commit) returns AmbiguousInFlight without re-executing.
    let ambiguous_inv = EffectInvocation::new(
        "sess_effects",
        "turn_42",
        4,
        "shell_exec",
        json!({"cmd": "deploy"}),
    );
    assert!(matches!(
        store_restarted
            .claim(&ambiguous_inv)
            .expect("claim succeeds"),
        EffectClaim::Acquired(_)
    ));
    let ambiguous_ran = Arc::new(AtomicUsize::new(0));
    let ambiguous_ran_ref = Arc::clone(&ambiguous_ran);
    let ambiguous_outcome = store_restarted
        .execute_idempotent(&ambiguous_inv, move || {
            ambiguous_ran_ref.fetch_add(1, Ordering::SeqCst);
            Ok((None, None))
        })
        .expect("ambiguous check succeeds");
    assert!(matches!(
        ambiguous_outcome,
        EffectExecutionOutcome::AmbiguousInFlight(_)
    ));
    assert!(ambiguous_outcome.is_ambiguous());
    assert_eq!(ambiguous_ran.load(Ordering::SeqCst), 0);

    // Failed effect can be retried and then committed.
    let retryable_inv = EffectInvocation::new(
        "sess_effects",
        "turn_42",
        5,
        "http_post",
        json!({"url": "https://example.invalid/hook"}),
    );
    let first_err = store_restarted
        .execute_idempotent(&retryable_inv, || Err("transient timeout".into()))
        .expect_err("first attempt fails");
    assert!(first_err.to_string().contains("transient timeout"));
    let failed_receipt = store_restarted
        .lookup(&retryable_inv)
        .expect("lookup succeeds")
        .expect("failed receipt exists");
    assert_eq!(failed_receipt.state, EffectState::Failed);

    let second_attempt = store_restarted
        .execute_idempotent(&retryable_inv, || {
            Ok((Some("200 OK".to_string()), Some(json!({"status": 200}))))
        })
        .expect("retry after failure succeeds");
    assert!(second_attempt.was_executed());
    assert_eq!(second_attempt.receipt().state, EffectState::Committed);

    let all_receipts = store_restarted.list("sess_effects").expect("list succeeds");
    assert_eq!(all_receipts.len(), 3);

    let _ = fs::remove_dir_all(root);
}

#[test]
fn effect_receipt_store_enforces_fencing_token_against_split_brain_execution() {
    let root = unique_temp_dir("oh-effect-fenced");
    let store = FileSessionStore::new(&root);
    let leases = store.lease_manager();
    let receipts = store.effect_receipt_store();

    let stale_lease = leases
        .acquire_at("sess_split", "worker-stale", 100, 1_000)
        .expect("stale worker acquires initial lease");
    let active_lease = leases
        .acquire("sess_split", "worker-active", 60_000)
        .expect("active worker takes over expired lease");
    assert_eq!(active_lease.fencing_token, FencingToken::new(2));

    let invocation = EffectInvocation::new(
        "sess_split",
        "turn_9",
        1,
        "apply_patch",
        json!({"file": "src/lib.rs"}),
    );

    // Stale worker is blocked before executing any side effect.
    let stale_executed = Arc::new(AtomicUsize::new(0));
    let stale_ref = Arc::clone(&stale_executed);
    let stale_err = receipts
        .execute_idempotent_fenced(&invocation, &leases, &stale_lease, move || {
            stale_ref.fetch_add(1, Ordering::SeqCst);
            Ok((Some("stale write".to_string()), None))
        })
        .expect_err("stale worker must be fenced out");
    assert_eq!(stale_executed.load(Ordering::SeqCst), 0);
    assert!(matches!(
        stale_err.downcast_ref::<LeaseError>(),
        Some(LeaseError::StaleFencingToken { .. })
    ));

    // Active worker executes once, records fencing_token=2, and replays idempotently.
    let active_executed = Arc::new(AtomicUsize::new(0));
    let active_ref = Arc::clone(&active_executed);
    let first = receipts
        .execute_idempotent_fenced(&invocation, &leases, &active_lease, move || {
            active_ref.fetch_add(1, Ordering::SeqCst);
            Ok((
                Some("patched src/lib.rs".to_string()),
                Some(json!({"hunks": 1})),
            ))
        })
        .expect("active worker executes effect");
    assert!(first.was_executed());
    assert_eq!(first.receipt().fencing_token, Some(FencingToken::new(2)));
    assert_eq!(active_executed.load(Ordering::SeqCst), 1);

    let active_ref_2 = Arc::clone(&active_executed);
    let replay = receipts
        .execute_idempotent_fenced(&invocation, &leases, &active_lease, move || {
            active_ref_2.fetch_add(1, Ordering::SeqCst);
            Ok((None, None))
        })
        .expect("active worker replays effect");
    assert!(replay.was_replayed());
    assert_eq!(active_executed.load(Ordering::SeqCst), 1);

    let _ = fs::remove_dir_all(root);
}
