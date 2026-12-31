//! On-demand retention dispatch, driven through its public entry point.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use boss_engine::attachments::{AttachmentStore, IngestedImage};
use boss_engine::driver::agy::AgyRuntimeState;
use boss_engine::driver::codex::CodexRuntimeState;
use boss_engine::driver::grok::GrokRuntimeState;
use boss_engine::retention_pass::{dispatch, run_serialized};
use boss_engine::work::WorkDb;
use boss_engine_storage_values::retention_pass::{RetentionPassPolicy, RetentionPassTarget};
use boss_protocol::{
    AttachmentMediaType, CreateChoreInput, CreateProductInput, DriverRuntimeState, RequestExecutionInput,
};
use boss_work_db::{SubmitAttachmentInput, WorkDbTestCreators};

fn open_fixture() -> (tempfile::TempDir, Arc<WorkDb>, AttachmentStore, String) {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(WorkDb::open(dir.path().join("state.db")).unwrap());
    let store = AttachmentStore::at(dir.path().join("attachments"));
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Retention Dispatch Test")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id)
                .name("Retention chore")
                .autostart(false)
                .build(),
        )
        .unwrap();
    (dir, db, store, chore.id)
}

fn seed_execution(
    db: &WorkDb,
    work_item_id: &str,
    status: &str,
    created_at: i64,
    state: Option<&DriverRuntimeState>,
) -> String {
    let execution = db
        .request_execution(RequestExecutionInput::builder().work_item_id(work_item_id).build())
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = ?2, created_at = ?3, finished_at = ?3, started_at = NULL WHERE id = ?1",
            rusqlite::params![execution.id, status, created_at.to_string()],
        )
        .unwrap();
    if let Some(state) = state {
        db.set_driver_runtime_state(&execution.id, Some(state)).unwrap();
    }
    execution.id
}

#[tokio::test]
async fn dispatch_runs_all_five_targets_and_deletes_only_eligible_data() {
    let (_dir, db, store, chore_id) = open_fixture();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let old = now - 200 * 24 * 60 * 60;
    let fresh = now - 60;

    // Executions: one old abandoned (eligible), one fresh abandoned (kept).
    let old_exec = seed_execution(&db, &chore_id, "abandoned", old, None);
    let fresh_exec = seed_execution(&db, &chore_id, "abandoned", fresh, None);

    let dry = dispatch(
        &db,
        &store,
        RetentionPassTarget::Executions,
        Some(RetentionPassPolicy {
            max_age_secs: 14 * 24 * 60 * 60,
            max_total_bytes: 0,
            keep_per_work_item: 0,
        }),
        true,
    )
    .await
    .unwrap();
    assert_eq!(dry.deleted, 1);
    assert!(db.get_execution(&old_exec).is_ok());

    let live = dispatch(
        &db,
        &store,
        RetentionPassTarget::Executions,
        Some(RetentionPassPolicy {
            max_age_secs: 14 * 24 * 60 * 60,
            max_total_bytes: 0,
            keep_per_work_item: 0,
        }),
        false,
    )
    .await
    .unwrap();
    assert_eq!(live.deleted, 1);
    assert!(db.get_execution(&old_exec).is_err());
    assert!(db.get_execution(&fresh_exec).is_ok());

    // Attachments: one old blob (reclaimed), one fresh blob (kept).
    let old_att_exec = seed_execution(&db, &chore_id, "completed", old, None);
    let fresh_att_exec = seed_execution(&db, &chore_id, "completed", fresh, None);
    let image = |digest: &str| IngestedImage {
        content_digest: digest.to_owned(),
        media_type: AttachmentMediaType::Png,
        pixel_width: 10,
        pixel_height: 10,
        size_bytes: 4,
        source_name: "shot.png".to_owned(),
    };
    let old_att = db
        .submit_work_attachment(SubmitAttachmentInput {
            execution_id: &old_att_exec,
            work_item_id: &chore_id,
            image: &image("old_digest"),
            caption: "",
        })
        .unwrap()
        .unwrap()
        .attachment
        .id;
    let fresh_att = db
        .submit_work_attachment(SubmitAttachmentInput {
            execution_id: &fresh_att_exec,
            work_item_id: &chore_id,
            image: &image("fresh_digest"),
            caption: "",
        })
        .unwrap()
        .unwrap()
        .attachment
        .id;
    store
        .write_blob("old_digest", AttachmentMediaType::Png, b"data")
        .unwrap();
    store
        .write_blob("fresh_digest", AttachmentMediaType::Png, b"data")
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_attachments SET created_at = ?2 WHERE id = ?1",
            rusqlite::params![old_att, old.to_string()],
        )
        .unwrap();
    let att_report = dispatch(
        &db,
        &store,
        RetentionPassTarget::Attachments,
        Some(RetentionPassPolicy {
            max_age_secs: 90 * 24 * 60 * 60,
            max_total_bytes: u64::MAX,
            keep_per_work_item: 0,
        }),
        false,
    )
    .await
    .unwrap();
    assert_eq!(att_report.scanned, 2);
    assert_eq!(att_report.reclaimed_rows, 1);
    assert_eq!(att_report.deleted_blobs, 1);
    assert!(db.get_work_attachment(&old_att).unwrap().unwrap().is_reclaimed());
    assert!(!db.get_work_attachment(&fresh_att).unwrap().unwrap().is_reclaimed());
    assert!(!store.blob_path("old_digest", AttachmentMediaType::Png).exists());
    assert!(store.blob_path("fresh_digest", AttachmentMediaType::Png).exists());

    // Driver homes: seed one recorded row per harness and run dry-run through dispatch.
    let codex_state = CodexRuntimeState {
        codex_home: PathBuf::from("/tmp/nonexistent-codex-home"),
        auth_source_path: PathBuf::from("/tmp/source-auth.json"),
        auth_fingerprint: "fp".into(),
        auth_policy: "SnapshotWithRefreshAdoption".into(),
    }
    .to_driver_runtime_state();
    let grok_state = GrokRuntimeState::builder()
        .grok_home(PathBuf::from("/tmp/nonexistent-grok/grok-home"))
        .process_home(PathBuf::from("/tmp/nonexistent-grok/process-home"))
        .auth_source_path(PathBuf::from("/tmp/source-auth.json"))
        .session_id("11111111-1111-4111-8111-111111111111")
        .workspace_path(PathBuf::from("/tmp/ws"))
        .build()
        .to_driver_runtime_state();
    let agy_state = AgyRuntimeState::builder()
        .process_home(PathBuf::from("/tmp/nonexistent-agy/process-home"))
        .control_dir(PathBuf::from("/tmp/nonexistent-agy/control"))
        .session_settings_path(PathBuf::from("/tmp/nonexistent-agy/control/session-settings.json"))
        .log_file(PathBuf::from("/tmp/nonexistent-agy/control/agy.log"))
        .workspace_path(PathBuf::from("/tmp/ws"))
        .agy_binary(PathBuf::from("/tmp/agy"))
        .build()
        .to_driver_runtime_state();
    seed_execution(&db, &chore_id, "completed", old, Some(&codex_state));
    seed_execution(&db, &chore_id, "completed", old, Some(&grok_state));
    seed_execution(&db, &chore_id, "completed", old, Some(&agy_state));

    let home_policy = Some(RetentionPassPolicy {
        max_age_secs: 14 * 24 * 60 * 60,
        max_total_bytes: 500 * 1024 * 1024,
        keep_per_work_item: 0,
    });
    for target in [
        RetentionPassTarget::CodexHomes,
        RetentionPassTarget::GrokHomes,
        RetentionPassTarget::AgyHomes,
    ] {
        let report = dispatch(&db, &store, target, home_policy, true).await.unwrap();
        assert_eq!(report.scanned, 1, "{target:?}: {report:?}");
        assert_eq!(report.deleted, 1, "{target:?}: {report:?}");
    }
}

#[tokio::test]
async fn dispatch_waits_for_in_progress_serialized_pass() {
    let (_dir, db, store, _chore_id) = open_fixture();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let finished = Arc::new(AtomicBool::new(false));
    let finished_clone = finished.clone();

    let blocker = tokio::spawn(run_serialized(async move {
        let _ = entered_tx.send(());
        let _ = release_rx.await;
    }));
    entered_rx.await.unwrap();

    let operator = tokio::spawn(async move {
        let report = dispatch(&db, &store, RetentionPassTarget::Executions, None, true)
            .await
            .unwrap();
        finished_clone.store(true, Ordering::SeqCst);
        report
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !finished.load(Ordering::SeqCst),
        "operator retention pass must wait for active run_serialized holder"
    );

    let _ = release_tx.send(());
    blocker.await.unwrap();
    let report = operator.await.unwrap();
    assert_eq!(report.deleted, 0);
    assert!(finished.load(Ordering::SeqCst));
}
