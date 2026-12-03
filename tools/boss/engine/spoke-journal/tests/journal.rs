use boss_protocol_spoke::v1::{self, command, record};
use boss_spoke_journal::{Admission, Fault, Journal, Limits};
use prost::Message;

mod inherited_lock;

fn open(root: &std::path::Path) -> Journal {
    Journal::open(root, "host", Limits::default()).unwrap()
}
fn stamp(time: i64) -> v1::Stamp {
    v1::Stamp {
        boot_id: "boot".into(),
        wall_unix_ms: time,
        ..Default::default()
    }
}
fn capacity(time: i64) -> v1::Record {
    v1::Record {
        observed: Some(stamp(time)),
        body: Some(record::Body::Capacity(v1::Capacity {
            generation: 1,
            ..Default::default()
        })),
        ..Default::default()
    }
}
fn welcome(journal: &Journal, through: u64) -> v1::Welcome {
    v1::Welcome {
        hub_id: "hub".into(),
        authority_generation: "authority".into(),
        command_journal_id: "commands".into(),
        received_records: Some(v1::Cursor {
            journal_id: journal.identity().unwrap().1,
            through,
        }),
        ..Default::default()
    }
}
fn command(sequence: u64, id: &str) -> Vec<u8> {
    v1::Command {
        sequence,
        command_id: id.into(),
        not_after_unix_ms: 1000,
        body: Some(command::Body::Inventory(v1::Empty {})),
        ..Default::default()
    }
    .encode_to_vec()
}

#[test]
fn lock_identity_migration_and_sequence_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    let mut journal = open(&root);
    assert!(Journal::open(&root, "host", Limits::default()).is_err());
    let id = journal.identity().unwrap();
    assert_eq!(journal.append(capacity(1), Admission::Capacity).unwrap(), 1);
    let raw = journal.next_record(0).unwrap().unwrap().bytes;
    drop(journal);
    let mut journal = open(&root);
    assert_eq!(journal.identity().unwrap(), id);
    assert_eq!(journal.next_record(0).unwrap().unwrap().bytes, raw);
    assert_eq!(journal.append(capacity(2), Admission::Capacity).unwrap(), 2);
    drop(journal);
    assert!(Journal::open(&root, "another-host", Limits::default()).is_err());
    let db = rusqlite::Connection::open(root.join("journal.db")).unwrap();
    db.pragma_update(None, "user_version", 99).unwrap();
    assert!(
        Journal::open(&root, "host", Limits::default())
            .err()
            .expect("new schema refused")
            .to_string()
            .contains("newer")
    );
}

#[test]
fn rollback_replays_committed_prefix_without_allocating_a_gap() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    let mut journal = open(&root);
    journal.append(capacity(1), Admission::Capacity).unwrap();
    drop(journal);
    let db = rusqlite::Connection::open(root.join("journal.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE; UPDATE identity SET next_record=99;")
        .unwrap();
    drop(db); // An interrupted transaction must not consume sequence numbers.
    let mut journal = open(&root);
    assert_eq!(journal.append(capacity(2), Admission::Capacity).unwrap(), 2);
}

#[test]
fn missing_suffix_and_corrupt_record_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    let mut journal = open(&root);
    journal.append(capacity(1), Admission::Capacity).unwrap();
    journal.append(capacity(2), Admission::Capacity).unwrap();
    drop(journal);
    let db = rusqlite::Connection::open(root.join("journal.db")).unwrap();
    db.execute("DELETE FROM records WHERE sequence=2", []).unwrap();
    db.execute("UPDATE records SET digest=zeroblob(32) WHERE sequence=1", [])
        .unwrap();
    drop(db);
    let journal = open(&root);
    assert!(journal.next_record(0).err().unwrap().to_string().contains("digest"));
    assert!(journal.next_record(1).err().unwrap().to_string().contains("replay_gap"));
}

#[test]
fn inbox_deduplicates_raw_unknown_fields_and_commits_result_with_application() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    let mut journal = open(&root);
    journal.welcome(&welcome(&journal, 0)).unwrap();
    let mut raw = command(1, "one");
    raw.extend_from_slice(&[0xa0, 0x06, 0x07]); // Unknown varint field 100.
    assert_eq!(journal.receive_command(&raw).unwrap(), 1);
    assert_eq!(journal.receive_command(&raw).unwrap(), 1);
    assert!(journal.receive_command(&command(1, "one")).is_err());
    assert!(journal.receive_command(&command(3, "three")).is_err());
    assert!(journal.receive_command(&command(2, "one")).is_err());
    drop(journal); // Crash boundary: receipt committed, application not started.
    let mut journal = open(&root);
    assert_eq!(journal.received_commands().unwrap().unwrap().through, 1);
    assert_eq!(journal.applied_commands().unwrap(), 0);
    assert!(journal.reject_pending(&stamp(2000)).unwrap());
    assert!(!journal.reject_pending(&stamp(2000)).unwrap());
    let result = v1::Record::decode(journal.next_record(0).unwrap().unwrap().bytes.as_slice()).unwrap();
    let Some(record::Body::Result(result)) = result.body else {
        panic!("missing result")
    };
    assert_eq!(result.reason, "command expired");
    assert_eq!(result.code, v1::ResultCode::Rejected as i32);
    assert_eq!(journal.applied_commands().unwrap(), 1);
    drop(journal);
    let mut journal = open(&root);
    assert_eq!(journal.receive_command(&raw).unwrap(), 1);
    assert!(!journal.reject_pending(&stamp(2001)).unwrap());
    assert_eq!(journal.record_bounds().unwrap(), (1, 1));
}

#[test]
fn receipt_retention_and_gap_rules_do_not_silently_reset_identity() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = open(&dir.path().join("state"));
    for _ in 0..3 {
        journal.append(capacity(0), Admission::Capacity).unwrap();
    }
    journal.welcome(&welcome(&journal, 2)).unwrap();
    journal.compact(1000).unwrap();
    assert_eq!(journal.record_bounds().unwrap(), (1, 3));
    journal.welcome(&welcome(&journal, 0)).unwrap(); // Retained rollback is replayable.
    journal.compact(8 * 24 * 60 * 60 * 1000).unwrap();
    assert_eq!(
        journal.record_bounds().unwrap(),
        (1, 3),
        "requested replay stays pinned"
    );
    journal
        .receipt(welcome(&journal, 2).received_records.as_ref().unwrap())
        .unwrap();
    journal.compact(8 * 24 * 60 * 60 * 1000).unwrap();
    assert_eq!(journal.record_bounds().unwrap(), (3, 3)); // Unacked record is kept.
    for through in [0, 4] {
        let error = journal.welcome(&welcome(&journal, through)).unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(Fault::ReplayGap(_))));
    }
    let mut changed = welcome(&journal, 2);
    changed.authority_generation = "restored".into();
    assert!(journal.welcome(&changed).is_err());
    changed = welcome(&journal, 2);
    changed.command_journal_id = "reinstalled".into();
    assert!(journal.welcome(&changed).is_err());
    changed = welcome(&journal, 2);
    changed.received_records.as_mut().unwrap().journal_id = "missing".into();
    assert!(journal.welcome(&changed).is_err());
}

#[test]
fn bounded_spool_preserves_reserved_lifecycle_space_without_consuming_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(
        &dir.path().join("state"),
        "host",
        Limits {
            spool_bytes: 4096,
            lifecycle_reserve: 1024,
        },
    )
    .unwrap();
    while journal.append(capacity(1), Admission::Capacity).is_ok() {}
    let before = journal.record_bounds().unwrap();
    assert!(journal.append(capacity(1), Admission::Bulk).is_err());
    assert!(journal.append(capacity(1), Admission::Capture).is_err());
    assert_eq!(journal.record_bounds().unwrap(), before);
    assert_eq!(journal.append(capacity(1), Admission::Lifecycle).unwrap(), before.1 + 1);
    while journal.append(capacity(1), Admission::Lifecycle).is_ok() {}
    assert!(journal.bytes().unwrap() <= 4096);
}

#[test]
fn failed_result_commit_keeps_command_pending_for_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    let mut journal = Journal::open(
        &root,
        "host",
        Limits {
            spool_bytes: 4096,
            lifecycle_reserve: 1024,
        },
    )
    .unwrap();
    journal.welcome(&welcome(&journal, 0)).unwrap();
    journal.receive_command(&command(1, "one")).unwrap();
    while journal.append(capacity(1), Admission::Lifecycle).is_ok() {}
    let bounds = journal.record_bounds().unwrap();
    assert!(matches!(
        journal.reject_pending(&stamp(2000)).unwrap_err().downcast_ref(),
        Some(Fault::Full)
    ));
    assert_eq!(journal.record_bounds().unwrap(), bounds);
    assert_eq!(journal.applied_commands().unwrap(), 0);
    drop(journal);
    let mut journal = open(&root);
    assert!(journal.reject_pending(&stamp(2000)).unwrap());
    assert_eq!(journal.applied_commands().unwrap(), 1);
    assert_eq!(journal.record_bounds().unwrap().1, bounds.1 + 1);
}

#[test]
fn attempting_survives_restart_and_result_commits_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    let mut journal = open(&root);
    journal.welcome(&welcome(&journal, 0)).unwrap();
    journal.receive_command(&command(1, "workspace")).unwrap();
    let (pending, interrupted) = journal.begin_pending().unwrap().unwrap();
    assert!(!interrupted);
    assert_eq!(journal.applied_commands().unwrap(), 0);
    drop(journal);
    let mut journal = open(&root);
    let (recovered, interrupted) = journal.begin_pending().unwrap().unwrap();
    assert!(interrupted);
    assert_eq!(recovered, pending);
    let result = v1::CommandResult {
        command_id: pending.command_id.clone(),
        code: v1::ResultCode::OutcomeUncertain.into(),
        reason: "reconcile interrupted host effect".into(),
        value: None,
    };
    journal
        .complete_command(&pending, result.clone(), &stamp(2000))
        .unwrap();
    assert!(journal.complete_command(&pending, result, &stamp(2000)).is_err());
    drop(journal);
    let mut journal = open(&root);
    assert!(journal.begin_pending().unwrap().is_none());
    assert_eq!(journal.applied_commands().unwrap(), 1);
    assert_eq!(journal.record_bounds().unwrap().1, 1);
    let retained = journal.next_record(0).unwrap().unwrap();
    assert_eq!(journal.bytes().unwrap(), retained.bytes.len() as u64 + 256);
}

#[test]
fn upgrades_received_commands_from_original_schema_without_losing_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    let mut journal = open(&root);
    let identity = journal.identity().unwrap();
    journal.welcome(&welcome(&journal, 0)).unwrap();
    journal.receive_command(&command(1, "before-upgrade")).unwrap();
    drop(journal);
    let db = rusqlite::Connection::open(root.join("journal.db")).unwrap();
    db.execute_batch("DROP TABLE sources; ALTER TABLE commands DROP COLUMN attempting; ALTER TABLE commands DROP COLUMN recovery; ALTER TABLE identity DROP COLUMN result_limit; PRAGMA user_version=1;")
        .unwrap();
    drop(db);
    let mut journal = open(&root);
    assert_eq!(journal.identity().unwrap(), identity);
    let (command, interrupted) = journal.begin_pending().unwrap().unwrap();
    assert_eq!(command.command_id, "before-upgrade");
    assert!(!interrupted);
}

#[test]
fn execution_records_survive_reopen_and_schema_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    let mut journal = open(&root);
    journal
        .save_execution("run-a", "token-a", b"{\"phase\":\"alive\"}")
        .unwrap();
    assert_eq!(
        journal.load_execution("run-a", "token-a").unwrap().as_deref(),
        Some(&b"{\"phase\":\"alive\"}"[..])
    );
    drop(journal);
    let mut journal = open(&root);
    journal
        .save_execution("run-a", "token-a", b"{\"phase\":\"terminal\"}")
        .unwrap();
    assert_eq!(
        journal.list_executions().unwrap(),
        vec![b"{\"phase\":\"terminal\"}".to_vec()]
    );
    drop(journal);
    let db = rusqlite::Connection::open(root.join("journal.db")).unwrap();
    db.execute_batch("DROP TABLE sources; ALTER TABLE commands DROP COLUMN attempting; ALTER TABLE commands DROP COLUMN recovery; ALTER TABLE identity DROP COLUMN result_limit; PRAGMA user_version=1;")
        .unwrap();
    drop(db);
    let journal = open(&root);
    assert_eq!(
        journal.load_execution("run-a", "token-a").unwrap().as_deref(),
        Some(&b"{\"phase\":\"terminal\"}"[..])
    );
}

#[test]
fn negotiation_refuses_limits_below_retained_evidence_without_losing_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = open(&dir.path().join("state"));
    journal.welcome(&welcome(&journal, 0)).unwrap();
    journal.receive_command(&command(1, &"identity".repeat(100))).unwrap();
    let mut lowered = welcome(&journal, 0);
    lowered.max_inflight_bytes = 512;
    assert!(matches!(
        journal.welcome(&lowered).unwrap_err().downcast_ref(),
        Some(Fault::TransportLimit)
    ));
    assert_eq!(journal.received_commands().unwrap().unwrap().through, 1);
    journal.welcome(&welcome(&journal, 0)).unwrap();
    journal.reject_pending(&stamp(2000)).unwrap();
    let bytes = journal.next_record(0).unwrap().unwrap().bytes;
    lowered.max_frame_bytes = 512;
    assert!(matches!(
        journal.welcome(&lowered).unwrap_err().downcast_ref(),
        Some(Fault::TransportLimit)
    ));
    assert_eq!(journal.next_record(0).unwrap().unwrap().bytes, bytes);
}

#[test]
fn bounded_diagnostic_preserves_a_known_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = open(&dir.path().join("state"));
    let mut limits = welcome(&journal, 0);
    limits.max_frame_bytes = 2048;
    limits.max_inflight_bytes = 1024;
    journal.welcome(&limits).unwrap();
    journal.receive_command(&command(1, "rejected")).unwrap();
    let (pending, _) = journal.begin_pending().unwrap().unwrap();
    journal
        .complete_command(
            &pending,
            v1::CommandResult {
                command_id: pending.command_id.clone(),
                code: v1::ResultCode::Rejected.into(),
                reason: "denied".repeat(1000),
                value: None,
            },
            &stamp(2000),
        )
        .unwrap();
    let bytes = journal.next_record(0).unwrap().unwrap().bytes;
    assert!(bytes.len() + 16 <= 1024);
    let record = v1::Record::decode(bytes.as_slice()).unwrap();
    let Some(record::Body::Result(result)) = record.body else {
        panic!("missing result")
    };
    assert_eq!(result.code, v1::ResultCode::Rejected as i32);
}

#[test]
fn pruning_sources_returns_queued_bytes_to_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = open(&dir.path().join("state"));
    let run = v1::Run {
        run_id: "run".into(),
        spawn_token: "token".into(),
        ..Default::default()
    };
    let baseline = journal.bytes().unwrap();
    journal
        .commit_source(
            &run,
            "hook:0123456789abcdef0123456789abcdef:1",
            None,
            &vec![7u8; 4096],
            Vec::new(),
        )
        .unwrap();
    journal
        .commit_source(&run, "transcript", None, &vec![9u8; 8192], Vec::new())
        .unwrap();
    journal
        .commit_source(&run, "drained", None, b"true", Vec::new())
        .unwrap();
    assert!(journal.bytes().unwrap() > baseline);
    assert!(journal.latest_source(&run).unwrap().is_some());
    journal.prune_sources(&run).unwrap();
    assert!(
        journal
            .source(&run, "hook:0123456789abcdef0123456789abcdef:1")
            .unwrap()
            .is_none()
    );
    assert!(journal.source(&run, "transcript").unwrap().is_none());
    assert!(journal.source(&run, "drained").unwrap().is_some());
    assert_eq!(
        journal.bytes().unwrap(),
        baseline + b"true".len() as u64 + "drained".len() as u64 + 128
    );
}

#[test]
fn released_sources_leave_the_same_transaction_that_charges_their_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(
        &dir.path().join("state"),
        "host",
        Limits {
            spool_bytes: 100_000,
            lifecycle_reserve: 10_000,
        },
    )
    .unwrap();
    let run = v1::Run {
        execution_id: "execution".into(),
        run_id: "run".into(),
        spawn_token: "token".into(),
        assignment_generation: 1,
    };
    let baseline = journal.bytes().unwrap();
    journal
        .commit_source(&run, "worker-blob:a:0", None, &vec![1u8; 70_000], Vec::new())
        .unwrap();
    // A second 70 KB copy would not fit beside the first; moving it does.
    let state = vec![2u8; 70_000];
    assert!(
        journal
            .commit_source(&run, "worker-api", None, &state, Vec::new())
            .is_err()
    );
    journal
        .commit_source_releasing(
            &run,
            "worker-api",
            None,
            &state,
            Vec::new(),
            boss_spoke_journal::Staging {
                released: &["worker-blob:a:0".to_owned()],
                ..Default::default()
            },
        )
        .unwrap();
    assert!(journal.source(&run, "worker-blob:a:0").unwrap().is_none());
    journal
        .commit_source(&run, "worker-cache:1", None, b"x", Vec::new())
        .unwrap();
    journal
        .commit_source(&run, "transcript", None, b"y", Vec::new())
        .unwrap();
    // Drain pruning leaves gateway rows alone; releasing them is explicit.
    journal.prune_sources(&run).unwrap();
    assert!(journal.source(&run, "worker-api").unwrap().is_some());
    assert!(journal.source(&run, "transcript").unwrap().is_none());
    journal.release_worker_sources(&run).unwrap();
    assert!(journal.source(&run, "worker-api").unwrap().is_none());
    assert!(journal.source(&run, "worker-cache:1").unwrap().is_none());
    assert_eq!(journal.bytes().unwrap(), baseline);
}

#[test]
fn read_only_probe_can_finish_after_later_command_and_replays_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    let mut journal = open(&root);
    journal.welcome(&welcome(&journal, 0)).unwrap();
    let probe = v1::Command {
        sequence: 1,
        command_id: "probe".into(),
        not_after_unix_ms: 99999,
        body: Some(v1::command::Body::NetworkProbe(v1::NetworkProbe {
            endpoints: vec!["host://localhost".into()],
        })),
        ..Default::default()
    };
    journal.receive_command(&probe.encode_to_vec()).unwrap();
    journal.receive_command(&command(2, "later")).unwrap();
    let (first, _) = journal.begin_pending().unwrap().unwrap();
    let (later, interrupted) = journal
        .begin_pending_except(std::slice::from_ref(&first.command_id))
        .unwrap()
        .unwrap();
    assert!(!interrupted);
    assert_eq!(later.sequence, 2);
    let result = |id: &str| v1::CommandResult {
        command_id: id.into(),
        code: v1::ResultCode::Ok.into(),
        ..Default::default()
    };
    journal.complete_command(&later, result("later"), &stamp(2000)).unwrap();
    assert_eq!(
        journal.applied_commands().unwrap(),
        0,
        "cursor cannot cross pending probe"
    );
    drop(journal);
    let mut journal = open(&root);
    let (recovered, interrupted) = journal.begin_pending().unwrap().unwrap();
    assert!(interrupted);
    assert_eq!(recovered, first);
    journal
        .complete_command(&recovered, result("probe"), &stamp(2001))
        .unwrap();
    assert_eq!(journal.applied_commands().unwrap(), 2);
    assert!(journal.begin_pending().unwrap().is_none());
    assert!(
        journal
            .complete_command(&recovered, result("probe"), &stamp(2002))
            .is_err()
    );
}
