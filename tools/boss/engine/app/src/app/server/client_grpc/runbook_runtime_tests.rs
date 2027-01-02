use super::runbooks::AppRunbookRuntime;
use super::*;
use crate::app::tests::{test_server_state, test_server_state_with_overrides};
use boss_client_grpc::runbook_service::RunbookUpdate;
use boss_client_grpc::{
    ClientMarkUnverifiableStepDoneRequest, ClientResetReason, ClientRunCheckRequest, ClientRunbookCheckReason,
    ClientRunbookSnapshot, ClientRunbookStep, ClientRunbookStepState, RunbookCaller, RunbookHub, RunbookRuntime,
    client_runbook_frame,
};
use boss_engine_storage_values::runbook::{
    CheckOutcome, CheckReason, LocalSigningFacts, RunbookCheckResult, StepClaim, StepState,
};
use boss_protocol::{CreateChoreInput, WorkItemPatch};
use boss_work_db::WorkDbTestCreators;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const INLINE_RUNBOOK: &str = r#"---
kind: runbook
title: Setup
---

- [ ] Seat the cable {#cable who=person after=none}

  ```runbook-check
  kind: none
  reason: Cable seating has no observable sensor
  ```

- [ ] Verify signing files {#signing-files who=person after=none}

  ```runbook-check
  kind: apple_signing_files
  team_id: 6ZYE3S7J62
  app_id: 6ZYE3S7J62.dev.spinyfin.bossios
  ```

- [ ] Engine ready {#ready who=person after=none}

  ```runbook-check
  kind: engine_state
  query: ready
  ```
"#;

const SUMMARY_RUNBOOK: &str = r#"---
kind: runbook
title: Mixed
---

- [ ] Human step {#human who=person after=none}

  ```runbook-check
  kind: none
  reason: Manual host verification
  ```

- [ ] Either step {#either who=either after=none}

  ```runbook-check
  kind: none
  reason: Either a person or an agent can run this
  ```

- [ ] Failed step {#fail who=person after=none}

  ```runbook-check
  kind: engine_state
  query: ready
  ```

- [ ] Agent step {#agent who=agent after=fail}

  ```runbook-check
  kind: engine_state
  query: ready
  ```
"#;

fn create_human_runbook(db: &boss_work_db::WorkDb, name: &str, markdown: &str) -> String {
    let product = boss_work_db::test_support::create_product(db);
    db.create_chore(
        CreateChoreInput::builder()
            .product_id(product)
            .name(name)
            .description(markdown)
            .human_driven(true)
            .build(),
    )
    .unwrap()
    .id
}

fn valid_signing_facts(now_ms: i64) -> LocalSigningFacts {
    LocalSigningFacts::builder()
        .cert_subject_cn("Apple Distribution: Spinyfin LLC (6ZYE3S7J62)")
        .cert_team_id("6ZYE3S7J62")
        .cert_sha1_hex("ABCDEF1234567890ABCDEF1234567890ABCDEF12")
        .cert_not_after_ms(now_ms + 86_400_000)
        .profile_name("Boss iOS App Store")
        .profile_uuid("00000000-1111-2222-3333-444444444444")
        .profile_team_id("6ZYE3S7J62")
        .profile_app_id("6ZYE3S7J62.dev.spinyfin.bossios")
        .profile_get_task_allow(false)
        .profile_device_count(0)
        .profile_cert_sha1s(vec!["abcdef1234567890abcdef1234567890abcdef12".into()])
        .profile_expires_at_ms(now_ms + 86_400_000)
        .build()
}

fn pass_result(db: &boss_work_db::WorkDb, task_id: &str, step_id: &str) -> RunbookCheckResult {
    let fingerprint = db
        .get_runbook(task_id)
        .unwrap()
        .unwrap()
        .steps
        .into_iter()
        .find(|step| step.step_id == step_id)
        .unwrap()
        .check_fingerprint_sha256;
    RunbookCheckResult::builder()
        .check_fingerprint_sha256(fingerprint)
        .outcome(CheckOutcome::Pass)
        .reason(CheckReason::Explicit)
        .summary("Observed public state")
        .build()
}

fn fail_result(db: &boss_work_db::WorkDb, task_id: &str, step_id: &str) -> RunbookCheckResult {
    let mut result = pass_result(db, task_id, step_id);
    result.outcome = CheckOutcome::FailMalformed;
    result
}

fn step<'a>(snapshot: &'a ClientRunbookSnapshot, id: &str) -> &'a ClientRunbookStep {
    snapshot
        .steps
        .iter()
        .find(|step| step.step_id == id)
        .unwrap_or_else(|| panic!("missing step {id}"))
}

async fn snapshot(runtime: &AppRunbookRuntime, id: &str) -> ClientRunbookSnapshot {
    runtime.load_runbook_snapshot(id).await.unwrap().snapshot
}

async fn drain_pending_updates(updates: &mut tokio::sync::broadcast::Receiver<RunbookUpdate>) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    while updates.try_recv().is_ok() {}
}

fn snapshot_has_owner_claim(update: &RunbookUpdate) -> bool {
    match update {
        RunbookUpdate::Delta { entry, .. } => entry
            .upserted
            .iter()
            .any(|step| step.step_id == "ready" && step.claim.as_ref().is_some_and(|c| c.actor == "owner")),
        RunbookUpdate::Reset { snapshot, .. } => step(snapshot, "ready")
            .claim
            .as_ref()
            .is_some_and(|c| c.actor == "owner"),
    }
}

#[tokio::test]
async fn first_open_inline_runbook_runs_checks_and_records_signing() {
    let (state, _dir) = test_server_state();
    let id = create_human_runbook(&state.work_db, "inline setup", INLINE_RUNBOOK);
    assert!(state.work_db.get_runbook(&id).unwrap().is_none());
    let runtime = AppRunbookRuntime::new(state.clone());

    let opened = snapshot(&runtime, &id).await;
    assert_eq!(opened.source_kind, "inline_description");
    assert_eq!(opened.steps.len(), 3);
    assert!(state.work_db.get_runbook(&id).unwrap().is_some());

    let check = runtime
        .run_check(
            RunbookCaller::LocalOperator { pid: None },
            ClientRunCheckRequest {
                work_item_id: id.clone(),
                step_id: "ready".into(),
                reason: ClientRunbookCheckReason::Explicit as i32,
            },
        )
        .await
        .unwrap();
    assert_eq!(check.results.len(), 1);
    assert_eq!(check.results[0].step_id, "ready");
    assert_eq!(
        state
            .work_db
            .get_runbook(&id)
            .unwrap()
            .unwrap()
            .steps
            .iter()
            .find(|step| step.step_id == "ready")
            .unwrap()
            .state,
        StepState::Failed
    );

    let now_ms = i64::try_from(boss_engine_utils::epoch_time::now_epoch_ms()).unwrap_or(i64::MAX);
    let signed = runtime
        .record_local_signing_check(
            RunbookCaller::LocalOperator { pid: None },
            &id,
            "signing-files",
            valid_signing_facts(now_ms),
        )
        .await
        .unwrap();
    assert_eq!(signed.step_id, "signing-files");
    assert_eq!(signed.state, ClientRunbookStepState::Checked as i32);
}

#[tokio::test]
async fn first_open_linked_runbook_reconciles_from_document() {
    let source = boss_rpc_work_catalog::design_docs::test_source::FakeSource::new();
    *source.blob.lock().unwrap() = INLINE_RUNBOOK.to_owned();
    let (state, _dir) = test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .design_docs(Arc::new(boss_engine_design_docs::DesignDocsService::with_source(
                source.clone(),
            )))
            .build(),
    );
    let product = boss_work_db::test_support::create_product(&state.work_db);
    let id = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product)
                .name("linked setup")
                .description("plain chore description")
                .human_driven(true)
                .build(),
        )
        .unwrap()
        .id;
    state
        .work_db
        .set_task_doc_pointer(&id, None, Some("boss/exec_x"), Some("docs/a.md"))
        .unwrap();
    assert!(state.work_db.get_runbook(&id).unwrap().is_none());
    let runtime = AppRunbookRuntime::new(state.clone());
    let opened = snapshot(&runtime, &id).await;
    assert_eq!(opened.source_kind, "repo_doc");
    assert_eq!(opened.source_path.as_deref(), Some("docs/a.md"));
    assert_eq!(opened.steps.len(), 3);
}

#[tokio::test]
async fn edited_definition_marks_stale_checks_and_drops_removed_steps() {
    let (state, _dir) = test_server_state();
    let id = create_human_runbook(&state.work_db, "edit setup", INLINE_RUNBOOK);
    let runtime = AppRunbookRuntime::new(state.clone());
    let first = snapshot(&runtime, &id).await;
    let first_sha = first.definition_sha256.clone();
    let run = state.work_db.get_runbook(&id).unwrap().unwrap().id;
    state
        .work_db
        .record_runbook_check(&run, "ready", &pass_result(&state.work_db, &id, "ready"))
        .unwrap();
    assert_eq!(
        state
            .work_db
            .get_runbook(&id)
            .unwrap()
            .unwrap()
            .steps
            .iter()
            .find(|step| step.step_id == "ready")
            .unwrap()
            .state,
        StepState::Checked
    );

    let edited = INLINE_RUNBOOK
        .replace("query: ready", "query: paired_device_connected")
        .replace("- [ ] Seat the cable {#cable who=person after=none}", "")
        .replace(
            "```runbook-check\n  kind: none\n  reason: Cable seating has no observable sensor\n  ```",
            "",
        )
        + "\n- [ ] Extra host {#extra who=person after=none}\n\n  ```runbook-check\n  kind: none\n  reason: Added after the first edit\n  ```\n";
    state
        .work_db
        .update_work_item(
            &id,
            WorkItemPatch {
                description: Some(edited),
                ..Default::default()
            },
        )
        .unwrap();
    let second = snapshot(&runtime, &id).await;
    assert_ne!(second.definition_sha256, first_sha);
    assert!(step(&second, "ready").check_stale);
    assert!(second.steps.iter().all(|s| s.step_id != "cable"));
    assert!(second.steps.iter().any(|s| s.step_id == "extra"));
    assert_eq!(second.steps.len(), 3);
}

#[tokio::test]
async fn workdb_check_and_claim_emit_runbook_change_and_hub_delta() {
    let (state, _dir) = test_server_state();
    let id = create_human_runbook(&state.work_db, "live setup", INLINE_RUNBOOK);
    let runtime = AppRunbookRuntime::new(state.clone());
    let hub = RunbookHub::new(Arc::new(runtime.clone()));
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    hub.spawn_change_listener(shutdown_rx);
    tokio::task::yield_now().await;
    let (frames, mut updates) = hub.subscribe_and_catch_up(&id, None).await.unwrap();
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame.body, Some(client_runbook_frame::Body::Snapshot(_))))
    );
    drain_pending_updates(&mut updates).await;
    let run = state.work_db.get_runbook(&id).unwrap().unwrap().id;
    state
        .work_db
        .record_runbook_claim(
            &run,
            "ready",
            &StepClaim {
                actor: "owner".into(),
                at: "100".into(),
                note: "checking".into(),
            },
        )
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let update = tokio::time::timeout(remaining, updates.recv())
            .await
            .expect("timed out waiting for runbook delta")
            .unwrap();
        if snapshot_has_owner_claim(&update) {
            break;
        }
    }
}

#[tokio::test]
async fn definition_edit_resets_open_hub_stream_without_reconnect() {
    let (state, _dir) = test_server_state();
    let id = create_human_runbook(&state.work_db, "epoch setup", INLINE_RUNBOOK);
    let runtime = AppRunbookRuntime::new(state.clone());
    let hub = RunbookHub::new(Arc::new(runtime.clone()));
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    hub.spawn_change_listener(shutdown_rx);
    tokio::task::yield_now().await;
    let (frames, mut updates) = hub.subscribe_and_catch_up(&id, None).await.unwrap();
    let first_sha = frames
        .iter()
        .find_map(|frame| match &frame.body {
            Some(client_runbook_frame::Body::Snapshot(snapshot)) => Some(snapshot.definition_sha256.clone()),
            _ => None,
        })
        .expect("catch-up snapshot");
    drain_pending_updates(&mut updates).await;
    let edited = INLINE_RUNBOOK.replace("title: Setup", "title: Setup edited");
    state
        .work_db
        .update_work_item(
            &id,
            WorkItemPatch {
                description: Some(edited),
                ..Default::default()
            },
        )
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let update = tokio::time::timeout(remaining, updates.recv())
            .await
            .expect("timed out waiting for epoch reset")
            .unwrap();
        let RunbookUpdate::Reset { snapshot, reason, .. } = update else {
            continue;
        };
        if snapshot.definition_sha256 == first_sha {
            continue;
        }
        assert_eq!(reason, ClientResetReason::EpochChanged);
        break;
    }
}

#[tokio::test]
async fn snapshot_can_complete_when_projection_rule_is_met() {
    let (state, _dir) = test_server_state();
    let id = create_human_runbook(&state.work_db, "complete setup", INLINE_RUNBOOK);
    let runtime = AppRunbookRuntime::new(state.clone());
    let opened = snapshot(&runtime, &id).await;
    assert!(!opened.summary.as_ref().unwrap().can_complete);
    runtime
        .mark_unverifiable_step_done(
            RunbookCaller::LocalOperator { pid: None },
            ClientMarkUnverifiableStepDoneRequest {
                work_item_id: id.clone(),
                step_id: "cable".into(),
                done: true,
            },
        )
        .await
        .unwrap();
    let run = state.work_db.get_runbook(&id).unwrap().unwrap().id;
    state
        .work_db
        .record_runbook_check(
            &run,
            "signing-files",
            &pass_result(&state.work_db, &id, "signing-files"),
        )
        .unwrap();
    state
        .work_db
        .record_runbook_check(&run, "ready", &pass_result(&state.work_db, &id, "ready"))
        .unwrap();
    let ready = snapshot(&runtime, &id).await;
    assert!(ready.summary.as_ref().unwrap().can_complete);
    assert_eq!(
        state.work_db.runbook_projection(&id).unwrap().unwrap().can_complete,
        ready.summary.as_ref().unwrap().can_complete
    );
}

#[tokio::test]
async fn card_and_stream_summaries_agree_for_ready_failed_and_blocked_steps() {
    let (state, _dir) = test_server_state();
    let id = create_human_runbook(&state.work_db, "summary setup", SUMMARY_RUNBOOK);
    let runtime = AppRunbookRuntime::new(state.clone());
    let opened = snapshot(&runtime, &id).await;
    let run = state.work_db.get_runbook(&id).unwrap().unwrap().id;
    state
        .work_db
        .record_runbook_check(&run, "fail", &fail_result(&state.work_db, &id, "fail"))
        .unwrap();
    let stream = snapshot(&runtime, &id).await;
    let card = state.work_db.runbook_projection(&id).unwrap().unwrap();
    let stream_summary = stream.summary.as_ref().unwrap();
    assert_eq!(card.owner_actionable_steps, 3);
    assert_eq!(stream_summary.owner_actionable_steps, 3);
    assert_eq!(card.next_step_label, "fail: Failed step");
    assert_eq!(stream_summary.next_step_label, "fail: Failed step");
    assert_eq!(card.can_complete, stream_summary.can_complete);
    assert_eq!(opened.steps.len(), 4);
    assert_eq!(step(&stream, "agent").state, ClientRunbookStepState::Blocked as i32);
}

const LINKED_SUMMARY_RUNBOOK: &str = r#"---
kind: runbook
title: Linked Mixed
---

- [ ] Human step {#person who=person after=none}

  ```runbook-check
  kind: none
  reason: Manual verification
  ```

- [ ] Agent step {#agent who=agent after=none}

  ```runbook-check
  kind: engine_state
  query: ready
  ```
"#;

#[tokio::test]
async fn linked_repo_doc_card_and_stream_summaries_agree() {
    let source = boss_rpc_work_catalog::design_docs::test_source::FakeSource::new();
    *source.blob.lock().unwrap() = LINKED_SUMMARY_RUNBOOK.to_owned();
    let (state, _dir) = test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .design_docs(Arc::new(boss_engine_design_docs::DesignDocsService::with_source(
                source,
            )))
            .build(),
    );
    let product = boss_work_db::test_support::create_product(&state.work_db);
    let id = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product)
                .name("linked summary")
                .description("plain chore description without runbook blocks")
                .human_driven(true)
                .build(),
        )
        .unwrap()
        .id;
    state
        .work_db
        .set_task_doc_pointer(&id, None, Some("boss/exec_x"), Some("docs/linked.md"))
        .unwrap();

    let runtime = AppRunbookRuntime::new(state.clone());
    let stream = snapshot(&runtime, &id).await;
    let card = state.work_db.runbook_projection(&id).unwrap().unwrap();
    let stream_summary = stream.summary.as_ref().unwrap();

    assert_eq!(card.applicable_total, 2);
    assert_eq!(stream_summary.total_steps, 2);
    assert_eq!(card.owner_actionable_steps, 1);
    assert_eq!(stream_summary.owner_actionable_steps, 1);
    assert_eq!(card.next_step_label, "person: Human step");
    assert_eq!(stream_summary.next_step_label, "person: Human step");
    assert_eq!(card.can_complete, stream_summary.can_complete);
}

#[tokio::test]
async fn idle_watch_stream_does_not_loop_reconcile_or_refetch_linked_doc() {
    let source = boss_rpc_work_catalog::design_docs::test_source::FakeSource::new();
    *source.blob.lock().unwrap() = INLINE_RUNBOOK.to_owned();
    let (state, _dir) = test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .design_docs(Arc::new(boss_engine_design_docs::DesignDocsService::with_source(
                source.clone(),
            )))
            .build(),
    );
    let product = boss_work_db::test_support::create_product(&state.work_db);
    let id = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product)
                .name("idle linked runbook")
                .description("plain chore description")
                .human_driven(true)
                .build(),
        )
        .unwrap()
        .id;
    state
        .work_db
        .set_task_doc_pointer(&id, None, Some("boss/exec_x"), Some("docs/idle.md"))
        .unwrap();

    let runtime = AppRunbookRuntime::new(state.clone());
    let hub = RunbookHub::new(Arc::new(runtime.clone()));
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    hub.spawn_change_listener(shutdown_rx);

    let mut bus_rx = state.work_db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::WorkItemChanged,
    ));
    let (frames, _updates) = hub.subscribe_and_catch_up(&id, None).await.unwrap();
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame.body, Some(client_runbook_frame::Body::Snapshot(_))))
    );

    // Drain any events emitted during the initial open/reconcile.
    while tokio::time::timeout(Duration::from_millis(50), bus_rx.recv())
        .await
        .is_ok()
    {}
    let initial_updated_at = state.work_db.get_runbook(&id).unwrap().unwrap().updated_at;
    let initial_fetches = source.blob_calls.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(initial_fetches, 1, "initial open should fetch linked doc once");

    // Idle wait: an open WatchRunbook stream must not reconcile, emit
    // WorkItemChanged, update runbook_runs.updated_at, or refetch GitHub.
    assert!(
        tokio::time::timeout(Duration::from_millis(250), bus_rx.recv())
            .await
            .is_err(),
        "idle WatchRunbook stream must not emit WorkItemChanged"
    );
    let after_updated_at = state.work_db.get_runbook(&id).unwrap().unwrap().updated_at;
    assert_eq!(
        after_updated_at, initial_updated_at,
        "idle WatchRunbook stream must not rewrite runbook_runs.updated_at"
    );
    assert_eq!(
        source.blob_calls.load(std::sync::atomic::Ordering::SeqCst),
        initial_fetches,
        "idle WatchRunbook stream must not refetch linked doc"
    );
}
