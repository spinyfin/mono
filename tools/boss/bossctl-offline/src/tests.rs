use super::*;
use boss_protocol::{CreateChoreInput, CreateProductInput, WorkItemPatch};
use boss_work_db_fixtures::WorkDbFixtures;

#[test]
fn offline_database_access_is_read_only_and_never_creates_missing_state() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state.db");
    assert!(open_state_db(Some(root.path().to_path_buf())).is_err());
    assert!(!path.exists());

    let db = WorkDb::open(path).unwrap();
    let product = db
        .create_product(CreateProductInput::builder().name("existing").build())
        .unwrap();
    let offline = open_state_db(Some(root.path().to_path_buf())).unwrap();
    assert_eq!(offline.get_product(&product.id).unwrap().unwrap().name, "existing");
    assert!(
        offline
            .create_product(CreateProductInput::builder().name("must not write").build())
            .is_err()
    );
}

#[test]
fn offline_reads_wait_out_a_lock_held_longer_than_the_inspection_timeout() {
    let root = tempfile::tempdir().unwrap();
    let db = WorkDb::open(root.path().join("state.db")).unwrap();
    let product = db
        .create_product(CreateProductInput::builder().name("existing").build())
        .unwrap();
    let writer = db.connect().unwrap();
    writer
        .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
        .unwrap();

    let state_root = root.path().to_path_buf();
    let reader = std::thread::spawn(move || {
        let offline = open_state_db(Some(state_root))?;
        offline.get_product(&product.id)
    });
    std::thread::sleep(std::time::Duration::from_secs(1));
    writer
        .execute_batch("PRAGMA locking_mode=NORMAL; SELECT count(*) FROM sqlite_master;")
        .unwrap();

    assert_eq!(reader.join().unwrap().unwrap().unwrap().name, "existing");
}

fn ev(ts: u128, stage: &str, outcome: &str, exec: &str) -> DispatchEvent {
    DispatchEvent {
        ts_epoch_ms: ts,
        stage: stage.into(),
        outcome: outcome.into(),
        execution_id: exec.into(),
        work_item_id: None,
        worker_id: None,
        cube_repo_id: None,
        cube_lease_id: None,
        cube_workspace_id: None,
        cube_command: None,
        cube_cwd: None,
        error_message: None,
        details: serde_json::Value::Null,
    }
}

#[test]
fn filter_and_tail_returns_last_n() {
    let events = vec![
        ev(1, "request_recorded", "ok", "e1"),
        ev(2, "worker_claimed", "ok", "e1"),
        ev(3, "cube_repo_ensured", "ok", "e1"),
        ev(4, "cube_workspace_leased", "ok", "e1"),
        ev(5, "pane_spawned", "ok", "e1"),
    ];
    let slice = filter_and_tail(&events, 2, None, None);
    assert_eq!(slice.len(), 2);
    assert_eq!(slice[0].stage, "cube_workspace_leased");
    assert_eq!(slice[1].stage, "pane_spawned");
}

#[test]
fn filter_and_tail_filters_stage_and_outcome() {
    let events = vec![
        ev(1, "request_recorded", "ok", "e1"),
        ev(2, "pane_spawned", "ok", "e1"),
        ev(3, "pane_spawned", "error", "e2"),
        ev(4, "pane_spawned", "error", "e3"),
    ];
    let slice = filter_and_tail(&events, 10, Some("pane_spawned"), Some("error"));
    assert_eq!(slice.len(), 2);
    assert_eq!(slice[0].execution_id, "e2");
    assert_eq!(slice[1].execution_id, "e3");
}

#[test]
fn build_tail_json_round_trips_events_as_array() {
    let events = vec![
        ev(1, "request_recorded", "ok", "e1"),
        ev(2, "pane_spawned", "error", "e1"),
    ];
    let slice = filter_and_tail(&events, 10, None, None);
    let json = build_tail_json(slice);
    let arr = json.get("events").and_then(|v| v.as_array()).unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["stage"], "request_recorded");
    assert_eq!(arr[1]["outcome"], "error");
}

#[test]
fn build_timeline_json_attaches_stage_duration_ms_to_each_event() {
    let events = vec![
        ev(100, "request_recorded", "ok", "e1"),
        ev(450, "pane_spawned", "ok", "e1"),
    ];
    let durations = vec![350u128, 0u128];
    let json = doctor::build_timeline_json("e1", &events, &durations);
    assert_eq!(json["execution_id"], "e1");
    let arr = json["events"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["stage_duration_ms"], 350);
    assert_eq!(arr[1]["stage_duration_ms"], 0);
    assert_eq!(arr[0]["stage"], "request_recorded");
}

#[test]
fn build_timeline_json_returns_empty_events_when_none() {
    let json = doctor::build_timeline_json("exec-missing", &[], &[]);
    assert_eq!(json["execution_id"], "exec-missing");
    assert!(json["events"].as_array().unwrap().is_empty());
}

#[test]
fn resolve_diagnose_id_rejects_unresolvable_short_id() {
    // Without a db, friendly short ids must hard-error — never pass
    // through as a literal that yields an empty diagnose result.
    let err = resolve_diagnose_id(None, &format!("T{}", 99)).unwrap_err().to_string();
    assert!(
        err.contains("could not resolve") || err.contains("state.db"),
        "expected hard resolve failure, got: {err}"
    );
}

#[test]
fn resolve_diagnose_id_passes_through_execution_ids() {
    let resolved = resolve_diagnose_id(None, "exec_18cb2cafec048218_1e").unwrap();
    assert_eq!(resolved, "exec_18cb2cafec048218_1e");
}

fn ghost_entry(exec: &str, work_item: Option<&str>) -> dispatch_reader::GhostActiveEntry {
    dispatch_reader::GhostActiveEntry::builder()
        .execution_id(exec)
        .maybe_work_item_id(work_item.map(str::to_owned))
        .last_stage("cube_change_created")
        .last_outcome("ok")
        .last_ts_epoch_ms(1_000u128)
        .elapsed_since_last_ms(9_000u128)
        .stalled(true)
        .build()
}

#[test]
fn drop_closed_work_items_keeps_everything_when_db_is_absent() {
    let entries = vec![
        ghost_entry("exec-open", Some("task_missing")),
        ghost_entry("exec-none", None),
    ];
    let kept = drop_closed_work_items(entries.clone(), None);
    assert_eq!(kept, entries);
}

#[test]
fn work_item_filter_status_distinguishes_applied_from_skipped() {
    let ok: Result<(), anyhow::Error> = Ok(());
    assert_eq!(work_item_filter_status(&ok), "applied");
    let err: Result<(), anyhow::Error> = Err(anyhow::anyhow!("opening state.db"));
    assert_eq!(work_item_filter_status(&err), "skipped: state.db unavailable");
}

#[test]
fn work_item_filter_unavailable_notice_names_the_error_and_the_skip() {
    let err = anyhow::anyhow!("opening state.db");
    let notice = work_item_filter_unavailable_notice(&err);
    assert!(
        notice.starts_with("note: state.db unavailable ("),
        "expected the documented one-line prefix, got: {notice}"
    );
    assert!(
        notice.contains("opening state.db"),
        "notice must name the open error: {notice}"
    );
    assert!(
        notice.ends_with("closed work items were not filtered out"),
        "notice must say the filter did not run: {notice}"
    );
}

#[test]
fn ghost_active_json_payload_carries_work_item_filter_as_a_sibling() {
    let skipped = ghost_active_json_payload(
        &[],
        &stream_integrity::IntegrityReport::default(),
        "skipped: state.db unavailable",
    );
    assert!(skipped.get("ghost_active").is_some());
    assert!(skipped.get("stream_integrity").is_some());
    assert_eq!(skipped["work_item_filter"], "skipped: state.db unavailable");

    let applied = ghost_active_json_payload(&[], &stream_integrity::IntegrityReport::default(), "applied");
    assert_eq!(applied["work_item_filter"], "applied");
}

#[test]
fn drop_closed_work_items_drops_terminal_work_items_and_keeps_open_or_unknown() {
    let db = WorkDb::open(":memory:".into()).unwrap();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("ghost-filter")
                .repo_remote_url("git@github.com:test/ghost-filter.git")
                .build(),
        )
        .unwrap();
    let open = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("still open")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let closed = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("already done")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &closed.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let entries = vec![
        ghost_entry("exec-open", Some(&open.id)),
        ghost_entry("exec-done", Some(&closed.id)),
        ghost_entry("exec-none", None),
        ghost_entry("exec-unknown", Some("task_does_not_exist")),
    ];
    let kept = drop_closed_work_items(entries, Some(&db));
    let ids: Vec<_> = kept.iter().map(|e| e.execution_id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["exec-open", "exec-none", "exec-unknown"],
        "closed work items are dropped; missing ids and unbound executions stay: {kept:?}"
    );
}
