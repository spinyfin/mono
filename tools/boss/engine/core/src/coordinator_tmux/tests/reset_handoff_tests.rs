use super::*;
use crate::coordinator_tmux::reset_handoff::{HandoffRequest, HandoffWaitOutcome};

struct TestDelivery;
#[async_trait::async_trait]
impl crate::coordinator_tmux::inbox::HandoffDelivery for TestDelivery {
    async fn deliver(&self, tmux: &Tmux, record: &CoordinatorTmuxRecord, prompt: &str) -> Result<()> {
        tmux.set_option(&record.session_name, "@test_handoff_delivered", prompt)
            .await
    }
}

async fn request_and_wait(
    work_db: &WorkDb,
    tmux: &Tmux,
    lifecycle_lock: &tokio::sync::Mutex<()>,
    written: &Notify,
    expected_token: &str,
    force: bool,
    timeout: Duration,
) -> Result<HandoffWaitOutcome> {
    crate::coordinator_tmux::reset_handoff::request_and_wait(
        HandoffRequest::builder()
            .work_db(work_db)
            .tmux(tmux)
            .lifecycle_lock(lifecycle_lock)
            .written(written)
            .expected_token(expected_token)
            .force(force)
            .timeout(timeout)
            .delivery(&TestDelivery)
            .build(),
    )
    .await
}

use tokio::sync::Notify;

#[tokio::test]
async fn missing_authorization_is_minted_and_reset_can_wait_for_a_fresh_handoff() {
    let (db, tmux, server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    db.clear_coordinator_handoff_authorization().unwrap();
    assert!(db.coordinator_handoff_authorization().unwrap().is_none());
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();
    let request = request_and_wait(&db, &tmux, &lock, &written, "token", false, Duration::from_secs(1));
    tokio::pin!(request);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut request)
            .await
            .is_err(),
        "reset must wait for a fresh write after minting a credential"
    );
    let authorization = db
        .coordinator_handoff_authorization()
        .unwrap()
        .expect("reset must mint a credential for a surviving pre-authorization session");
    assert!(!authorization.is_empty());
    let calls = server.calls();
    let delivered = calls
        .iter()
        .find(|call| call.iter().any(|arg| arg == "@test_handoff_delivered"))
        .expect("delivery must record the prompt");
    assert!(
        delivered.iter().any(|arg| arg.contains(&authorization)),
        "the reset request must carry the minted credential: {delivered:?}"
    );
    db.set_coordinator_handoff(
        "preserved after upgrade",
        "token",
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )
    .unwrap();
    written.notify_waiters();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), request)
            .await
            .unwrap()
            .unwrap(),
        HandoffWaitOutcome::Written,
    );
}

#[tokio::test(start_paused = true)]
async fn fresh_write_during_delivery_is_retained_before_the_wait_is_registered() {
    struct WritesDuringDelivery<'a>(&'a WorkDb, &'a Notify);
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::inbox::HandoffDelivery for WritesDuringDelivery<'_> {
        async fn deliver(&self, _: &Tmux, _: &CoordinatorTmuxRecord, _: &str) -> Result<()> {
            self.0.set_coordinator_handoff(
                "written before delivery confirmation",
                "token",
                boss_engine_utils::epoch_time::now_epoch_secs(),
            )?;
            self.1.notify_waiters();
            Ok(())
        }
    }
    let (db, tmux, _server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();
    assert_eq!(
        crate::coordinator_tmux::reset_handoff::request_and_wait(
            HandoffRequest::builder()
                .work_db(&db)
                .tmux(&tmux)
                .lifecycle_lock(&lock)
                .written(&written)
                .expected_token("token")
                .force(false)
                .timeout(Duration::from_millis(100))
                .delivery(&WritesDuringDelivery(&db, &written))
                .build(),
        )
        .await
        .unwrap(),
        HandoffWaitOutcome::Written,
    );
}

#[tokio::test(start_paused = true)]
async fn the_full_thirty_second_grace_period_starts_only_after_delivery() {
    struct DelayedDelivery(Notify);
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::inbox::HandoffDelivery for DelayedDelivery {
        async fn deliver(&self, _: &Tmux, _: &CoordinatorTmuxRecord, _: &str) -> Result<()> {
            self.0.notified().await;
            Ok(())
        }
    }
    let (db, tmux, server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    let delivery = DelayedDelivery(Notify::new());
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();
    let request = crate::coordinator_tmux::reset_handoff::request_and_wait(
        HandoffRequest::builder()
            .work_db(&db)
            .tmux(&tmux)
            .lifecycle_lock(&lock)
            .written(&written)
            .expected_token("token")
            .force(false)
            .timeout(crate::coordinator_tmux::reset_handoff::HANDOFF_TIMEOUT)
            .delivery(&delivery)
            .build(),
    );
    tokio::pin!(request);
    assert!(
        tokio::time::timeout(Duration::from_secs(31), &mut request)
            .await
            .is_err()
    );
    delivery.0.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(29), &mut request)
            .await
            .is_err()
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), &mut request)
            .await
            .unwrap()
            .unwrap(),
        HandoffWaitOutcome::NoWrite,
    );
    assert!(
        send_keys_calls(&server.calls()).is_empty(),
        "the composer is never an injection channel"
    );
}

async fn reset(
    spawn: &CoordinatorSpawn<'_>,
    written: &Notify,
    force: bool,
    reason: CoordinatorRecreateReason,
) -> Result<CoordinatorTmuxRecord> {
    let outcome = request_and_wait(
        spawn.work_db,
        spawn.tmux,
        &tokio::sync::Mutex::new(()),
        written,
        "token",
        force,
        Duration::from_millis(100),
    )
    .await?;
    recreate_after_confirmation(spawn, "token", reason, force || outcome == HandoffWaitOutcome::NoWrite).await
}

fn record(db: &WorkDb) {
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("token").unwrap();
}

async fn prompt_submitted(server: &FakeTmux) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !server
            .calls()
            .iter()
            .any(|call| call.iter().any(|arg| arg == "@test_handoff_delivered"))
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the reset must submit its prompt");
}

#[tokio::test(start_paused = true)]
async fn fresh_write_wakes_reset_and_replacement_receives_present_brief_for_both_reasons() {
    assert_fresh_write_receives_present_brief(false).await;
}

#[tokio::test(start_paused = true)]
async fn fresh_write_ready_with_deadline_receives_present_brief_for_both_reasons() {
    assert_fresh_write_receives_present_brief(true).await;
}

async fn assert_fresh_write_receives_present_brief(deadline_ready: bool) {
    for reason in [
        CoordinatorRecreateReason::OperatorReset,
        CoordinatorRecreateReason::ModelMismatch,
        CoordinatorRecreateReason::ContextSizeRotation,
    ] {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        record(&db);
        let written = Notify::new();
        let spawn = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
        let reset = reset(&spawn, &written, false, reason);
        tokio::pin!(reset);
        // Synchronous fake delivery reaches the registered write wait in one
        // poll. Keep the writer ordered explicitly, without a polling timer.
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(reset.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(
            server
                .calls()
                .iter()
                .any(|call| call.iter().any(|arg| arg == "@test_handoff_delivered"))
        );
        assert!(
            send_keys_calls(&server.calls()).is_empty(),
            "handoff delivery must not touch the composer"
        );
        assert!(
            !server
                .calls()
                .iter()
                .any(|c| c.get(2).map(String::as_str) == Some("if-shell"))
        );
        db.set_coordinator_handoff(
            "fresh operator facts",
            "token",
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
        written.notify_waiters();
        if deadline_ready {
            // The write is persisted before expiry, but the reset task is not
            // polled until both the notification and deadline are ready.
            tokio::time::advance(Duration::from_millis(100)).await;
        }
        let result = reset.await;
        assert_ne!(result.unwrap().spawn_token, "token");
        let brief = start_brief(dir.path());
        assert!(brief.contains("HANDOFF PRESENT:"), "{brief}");
        assert!(brief.contains("fresh operator facts"), "{brief}");
        assert!(!brief.contains("HANDOFF STALE:"), "{brief}");
    }
}

#[tokio::test]
async fn missing_old_or_wrong_writer_handoff_times_out_and_restarts_with_stale_context() {
    for handoff in [
        None,
        Some(("token", 0)),
        Some(("other", boss_engine_utils::epoch_time::now_epoch_secs())),
    ] {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        record(&db);
        let written = Notify::new();
        let spawn = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
        let (result, ()) = tokio::join!(
            reset(&spawn, &written, false, CoordinatorRecreateReason::OperatorReset),
            async {
                prompt_submitted(&server).await;
                if let Some((token, at)) = handoff {
                    db.set_coordinator_handoff("not fresh", token, at).unwrap();
                    written.notify_waiters();
                }
            }
        );
        assert_ne!(result.unwrap().spawn_token, "token");
        assert!(
            server
                .calls()
                .iter()
                .any(|c| c.get(2).map(String::as_str) == Some("if-shell"))
        );
        if handoff.is_some() {
            assert!(start_brief(dir.path()).contains("HANDOFF STALE:"));
        } else {
            assert!(start_brief(dir.path()).contains("NO HANDOFF AVAILABLE"));
        }
    }
}

#[tokio::test]
async fn force_skips_request_and_labels_even_current_session_handoff_stale() {
    for (reason, expected) in [
        (
            CoordinatorRecreateReason::OperatorReset,
            "reset the coordinator without receiving",
        ),
        (
            CoordinatorRecreateReason::ModelMismatch,
            "to change its model without waiting",
        ),
    ] {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        record(&db);
        db.set_coordinator_handoff(
            "rolling facts",
            "token",
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
        reset(
            &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe),
            &Notify::new(),
            true,
            reason,
        )
        .await
        .unwrap();
        assert!(send_keys_calls(&server.calls()).is_empty());
        let brief = start_brief(dir.path());
        assert!(brief.contains("HANDOFF STALE:"), "{brief}");
        assert!(brief.contains("rolling facts"), "{brief}");
        assert!(brief.contains(expected), "{brief}");
    }
}

#[tokio::test]
async fn dead_and_missing_sessions_skip_request_and_recreate() {
    for sessions in [vec![], vec![COORDINATOR_SESSION_NAME]] {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(sessions, Some("token"), "1"));
        record(&db);
        let replacement = reset(
            &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe),
            &Notify::new(),
            false,
            CoordinatorRecreateReason::OperatorReset,
        )
        .await
        .unwrap();
        assert_ne!(replacement.spawn_token, "token");
        assert!(send_keys_calls(&server.calls()).is_empty());
    }
}

#[tokio::test]
async fn a_previous_write_cannot_satisfy_reset_even_with_the_same_timestamp_and_body() {
    let (db, tmux, server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    // A future timestamp makes this independent of crossing a wall-clock second.
    let old = db.set_coordinator_handoff("same facts", "token", i64::MAX).unwrap();
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();
    let request = request_and_wait(&db, &tmux, &lock, &written, "token", false, Duration::from_secs(1));
    tokio::pin!(request);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut request)
            .await
            .is_err()
    );
    assert!(
        server
            .calls()
            .iter()
            .any(|call| call.iter().any(|arg| arg == "@test_handoff_delivered"))
    );
    let new = db.set_coordinator_handoff("same facts", "token", i64::MAX).unwrap();
    assert_ne!(old.write_id, new.write_id);
    written.notify_waiters();
    assert_eq!(
        tokio::time::timeout(Duration::from_millis(100), request)
            .await
            .unwrap()
            .unwrap(),
        HandoffWaitOutcome::Written,
    );
}

#[tokio::test]
async fn stale_confirmation_and_mismatched_live_token_never_prompt_or_kill() {
    for token in ["token", "other"] {
        let (db, tmux, server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some(token), "0"));
        record(&db);
        let expected = if token == "token" { "stale" } else { "token" };
        assert!(
            request_and_wait(
                &db,
                &tmux,
                &tokio::sync::Mutex::new(()),
                &Notify::new(),
                expected,
                false,
                Duration::from_millis(30),
            )
            .await
            .is_err()
        );
        assert!(send_keys_calls(&server.calls()).is_empty());
        assert!(
            !server
                .calls()
                .iter()
                .any(|c| c.get(2).map(String::as_str) == Some("if-shell"))
        );
    }
}

#[tokio::test]
async fn validate_and_send_wait_for_the_lifecycle_lock_so_a_replacement_never_gets_the_prompt() {
    let (db, tmux, server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();
    // The supervisor's restart path holds the lock while it replaces the session.
    let supervisor = lock.lock().await;
    let request = request_and_wait(&db, &tmux, &lock, &written, "token", false, Duration::from_millis(50));
    tokio::pin!(request);
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut request)
            .await
            .is_err(),
        "the request must block on the lifecycle lock"
    );
    assert!(
        server.calls().is_empty(),
        "no tmux call may happen before the lock is held: {:?}",
        server.calls()
    );
    // The replacement lands under the lock; the stale confirmation must then
    // be refused without prompting it.
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "replacement", "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created("replacement").unwrap();
    drop(supervisor);
    assert!(request.await.is_err());
    assert!(send_keys_calls(&server.calls()).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_ends_without_a_write_replaces_before_the_deadline() {
    struct TurnEndsAfterDelivery;
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::inbox::HandoffDelivery for TurnEndsAfterDelivery {
        async fn deliver(&self, _: &Tmux, _: &CoordinatorTmuxRecord, _: &str) -> Result<()> {
            Ok(())
        }
        async fn turn_ended(&self, _: &Tmux, _: &CoordinatorTmuxRecord) {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
    let (db, tmux, _server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();
    let started = tokio::time::Instant::now();
    let outcome = crate::coordinator_tmux::reset_handoff::request_and_wait(
        HandoffRequest::builder()
            .work_db(&db)
            .tmux(&tmux)
            .lifecycle_lock(&lock)
            .written(&written)
            .expected_token("token")
            .force(false)
            .timeout(crate::coordinator_tmux::reset_handoff::HANDOFF_TIMEOUT)
            .delivery(&TurnEndsAfterDelivery)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        HandoffWaitOutcome::NoWrite,
        "no handoff was written, so the missing-context path applies"
    );
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

#[tokio::test]
async fn delivery_failure_leaves_the_session_and_reports_a_forceable_error() {
    struct Refuses;
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::inbox::HandoffDelivery for Refuses {
        async fn deliver(&self, _: &Tmux, _: &CoordinatorTmuxRecord, _: &str) -> Result<()> {
            bail!("held by inbound policy")
        }
    }
    let (db, tmux, server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();
    let request = |force| {
        crate::coordinator_tmux::reset_handoff::request_and_wait(
            HandoffRequest::builder()
                .work_db(&db)
                .tmux(&tmux)
                .lifecycle_lock(&lock)
                .written(&written)
                .expected_token("token")
                .force(force)
                .timeout(Duration::from_millis(100))
                .delivery(&Refuses)
                .build(),
        )
    };
    let error = request(false).await.unwrap_err().to_string();
    assert!(
        error.starts_with(crate::coordinator_tmux::reset_handoff::DELIVERY_FAILED_PREFIX),
        "{error}"
    );
    assert!(
        !server
            .calls()
            .iter()
            .any(|c| c.get(2).map(String::as_str) == Some("if-shell")),
        "a failed delivery must leave the session running"
    );
    // Forced reset bypasses delivery, so a failed delivery cannot block it.
    assert_eq!(request(true).await.unwrap(), HandoffWaitOutcome::NoWrite);
}

#[test]
fn handoff_request_names_a_verify_id_and_not_an_expiry() {
    let prompt = super::reset_handoff::handoff_request_prompt("abc123", "test-authorization");
    assert!(prompt.starts_with("[Boss reset request id=abc123]"), "{prompt}");
    assert!(prompt.contains("boss handoff verify abc123"), "{prompt}");
    assert!(
        prompt.contains("boss handoff write --authorization test-authorization -"),
        "{prompt}"
    );
    assert!(!prompt.contains("expires="), "{prompt}");
}

#[test]
fn empty_and_forged_ids_are_not_pending() {
    assert!(!super::reset_handoff::is_request_pending_for("", "token"));
    assert!(!super::reset_handoff::is_request_pending_for("forged", "token"));
}

fn request_id_from_prompt(prompt: &str) -> &str {
    prompt
        .strip_prefix("[Boss reset request id=")
        .and_then(|rest| rest.split(']').next())
        .expect("reset request prompt must carry an id")
}

#[tokio::test]
async fn a_failed_delivery_withdraws_the_request_id() {
    struct Fails(std::sync::Mutex<String>);
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::inbox::HandoffDelivery for Fails {
        async fn deliver(&self, _: &Tmux, _: &CoordinatorTmuxRecord, prompt: &str) -> Result<()> {
            *self.0.lock().unwrap() = prompt.to_owned();
            bail!("refused")
        }
    }
    let (db, tmux, _server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    let delivery = Fails(Default::default());
    let result = crate::coordinator_tmux::reset_handoff::request_and_wait(
        HandoffRequest::builder()
            .work_db(&db)
            .tmux(&tmux)
            .lifecycle_lock(&tokio::sync::Mutex::new(()))
            .written(&Notify::new())
            .expected_token("token")
            .force(false)
            .timeout(Duration::from_millis(30))
            .delivery(&delivery)
            .build(),
    )
    .await;
    assert!(result.is_err());
    let prompt = delivery.0.lock().unwrap().clone();
    let id = request_id_from_prompt(&prompt);
    assert!(!super::reset_handoff::is_request_pending_for(id, "token"));
}

#[tokio::test]
async fn a_finished_reset_withdraws_the_request_id() {
    struct Captures(std::sync::Mutex<Option<String>>);
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::inbox::HandoffDelivery for Captures {
        async fn deliver(&self, _: &Tmux, _: &CoordinatorTmuxRecord, prompt: &str) -> Result<()> {
            *self.0.lock().unwrap() = Some(prompt.to_owned());
            Ok(())
        }
    }
    let (db, tmux, _server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    let delivery = Captures(Default::default());
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();
    let id = {
        let request = crate::coordinator_tmux::reset_handoff::request_and_wait(
            HandoffRequest::builder()
                .work_db(&db)
                .tmux(&tmux)
                .lifecycle_lock(&lock)
                .written(&written)
                .expected_token("token")
                .force(false)
                .timeout(Duration::from_secs(5))
                .delivery(&delivery)
                .build(),
        );
        tokio::pin!(request);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut request)
                .await
                .is_err(),
            "reset must still be waiting after delivery"
        );
        let prompt = delivery
            .0
            .lock()
            .unwrap()
            .clone()
            .expect("delivery recorded the prompt");
        let id = request_id_from_prompt(&prompt).to_owned();
        assert!(
            super::reset_handoff::is_request_pending_for(&id, "token"),
            "id is pending while the reset is waiting"
        );
        id
    };
    assert!(!super::reset_handoff::is_request_pending_for(&id, "token"));
}

#[tokio::test]
async fn idle_reap_pending_tracks_the_spawn_token_until_wait_returns() {
    struct Captures(std::sync::Mutex<Option<String>>);
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::inbox::HandoffDelivery for Captures {
        async fn deliver(&self, _: &Tmux, _: &CoordinatorTmuxRecord, prompt: &str) -> Result<()> {
            *self.0.lock().unwrap() = Some(prompt.to_owned());
            Ok(())
        }
    }
    let (db, tmux, _server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    let delivery = Captures(Default::default());
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();
    {
        let request = crate::coordinator_tmux::reset_handoff::request_and_wait(
            HandoffRequest::builder()
                .work_db(&db)
                .tmux(&tmux)
                .lifecycle_lock(&lock)
                .written(&written)
                .expected_token("token")
                .force(false)
                .timeout(Duration::from_secs(5))
                .delivery(&delivery)
                .idle_reap(true)
                .build(),
        );
        tokio::pin!(request);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut request)
                .await
                .is_err(),
            "idle-reap wait must still be waiting after delivery"
        );
        assert!(
            super::reset_handoff::is_idle_reap_pending_for("token"),
            "idle-reap must be pending while the wait is in flight"
        );
        assert!(
            !super::reset_handoff::is_idle_reap_pending_for("other-token"),
            "a different spawn must not look like an idle-reap write"
        );
    }
    assert!(!super::reset_handoff::is_idle_reap_pending_for("token"));
}

#[tokio::test(start_paused = true)]
async fn a_lifecycle_lock_held_too_long_fails_the_reset_loudly_instead_of_stalling() {
    let (db, tmux, server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    let lock = tokio::sync::Mutex::new(());
    // A competing lifecycle operation (supervisor restart, app attach) never lets go.
    let _competing = lock.lock().await;
    let written = Notify::new();
    let error = tokio::time::timeout(
        crate::coordinator_tmux::reset_handoff::LOCK_WAIT_TIMEOUT + Duration::from_secs(1),
        request_and_wait(&db, &tmux, &lock, &written, "token", false, Duration::from_secs(30)),
    )
    .await
    .expect("the wait for the lock is bounded")
    .unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("lifecycle busy"), "{message}");
    assert!(
        !message.contains(crate::coordinator_tmux::reset_handoff::DELIVERY_FAILED_PREFIX),
        "contention must not offer a futile forced reset: {message}"
    );
    assert!(
        server.calls().is_empty(),
        "nothing touched the session: {:?}",
        server.calls()
    );
}

#[tokio::test]
async fn absent_session_and_dead_pane_report_no_session_instead_of_written() {
    for (sessions, pane_dead) in [(vec![], "0"), (vec![COORDINATOR_SESSION_NAME], "1")] {
        let (db, tmux, _server, _dir) = fixture(FakeTmux::new(sessions, Some("token"), pane_dead));
        record(&db);
        let outcome = crate::coordinator_tmux::reset_handoff::request_and_wait(
            HandoffRequest::builder()
                .work_db(&db)
                .tmux(&tmux)
                .lifecycle_lock(&tokio::sync::Mutex::new(()))
                .written(&Notify::new())
                .expected_token("token")
                .force(false)
                .timeout(Duration::from_millis(50))
                .delivery(&TestDelivery)
                .require_fresh(true)
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, HandoffWaitOutcome::NoSession);
    }
}

#[tokio::test(start_paused = true)]
async fn require_fresh_waits_for_handoff_turn_end_and_reports_turn_still_active_on_timeout() {
    struct ControllableTurn(Notify);
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::inbox::HandoffDelivery for ControllableTurn {
        async fn deliver(&self, _: &Tmux, _: &CoordinatorTmuxRecord, _: &str) -> Result<()> {
            Ok(())
        }
        async fn turn_ended(&self, _: &Tmux, _: &CoordinatorTmuxRecord) {
            self.0.notified().await;
        }
    }

    // 1. Write lands, turn stays open past grace -> TurnStillActive.
    let (db, tmux, _server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
    record(&db);
    let delivery = ControllableTurn(Notify::new());
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();
    let request = crate::coordinator_tmux::reset_handoff::request_and_wait(
        HandoffRequest::builder()
            .work_db(&db)
            .tmux(&tmux)
            .lifecycle_lock(&lock)
            .written(&written)
            .expected_token("token")
            .force(false)
            .timeout(Duration::from_secs(5))
            .delivery(&delivery)
            .require_fresh(true)
            .build(),
    );
    tokio::pin!(request);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut request)
            .await
            .is_err()
    );
    db.set_coordinator_handoff("written", "token", boss_engine_utils::epoch_time::now_epoch_secs())
        .unwrap();
    written.notify_waiters();
    assert_eq!(request.await.unwrap(), HandoffWaitOutcome::TurnStillActive);

    // 2. Write lands, then turn ends before grace -> Written.
    let delivery2 = ControllableTurn(Notify::new());
    let request2 = crate::coordinator_tmux::reset_handoff::request_and_wait(
        HandoffRequest::builder()
            .work_db(&db)
            .tmux(&tmux)
            .lifecycle_lock(&lock)
            .written(&written)
            .expected_token("token")
            .force(false)
            .timeout(Duration::from_secs(5))
            .delivery(&delivery2)
            .require_fresh(true)
            .build(),
    );
    tokio::pin!(request2);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut request2)
            .await
            .is_err()
    );
    db.set_coordinator_handoff("written-2", "token", boss_engine_utils::epoch_time::now_epoch_secs())
        .unwrap();
    written.notify_waiters();
    // Still waiting for turn_ended.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut request2)
            .await
            .is_err()
    );
    delivery2.0.notify_one();
    assert_eq!(request2.await.unwrap(), HandoffWaitOutcome::Written);
}

/// A reset request names the write form for the live session's driver: the
/// inline form for Codex unless its kill switch is off, stdin for Claude.
#[tokio::test]
async fn reset_request_names_the_write_form_for_the_session_driver() {
    use crate::coordinator_tmux::handoff_write_recipe::HandoffWriteForm;
    struct Fails(std::sync::Mutex<String>);
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::inbox::HandoffDelivery for Fails {
        async fn deliver(&self, _: &Tmux, _: &CoordinatorTmuxRecord, prompt: &str) -> Result<()> {
            *self.0.lock().unwrap() = prompt.to_owned();
            bail!("refused")
        }
    }
    for (driver, inline_enabled, expected) in [
        (
            crate::work::CoordinatorDriver::Codex,
            true,
            HandoffWriteForm::InlineText,
        ),
        (crate::work::CoordinatorDriver::Codex, false, HandoffWriteForm::Stdin),
        (crate::work::CoordinatorDriver::Claude, true, HandoffWriteForm::Stdin),
    ] {
        let (db, tmux, _server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent_with_driver(
            COORDINATOR_SESSION_NAME,
            "token",
            ("model", None),
            (driver, None),
            // A Codex coordinator runs only on the chat backend.
            CoordinatorBackend::Chat,
            (None, None, None),
        )
        .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();
        let delivery = Fails(Default::default());
        let result = crate::coordinator_tmux::reset_handoff::request_and_wait(
            HandoffRequest::builder()
                .work_db(&db)
                .tmux(&tmux)
                .lifecycle_lock(&tokio::sync::Mutex::new(()))
                .written(&Notify::new())
                .expected_token("token")
                .force(false)
                .timeout(Duration::from_millis(30))
                .delivery(&delivery)
                .codex_inline_handoff_write(inline_enabled)
                .build(),
        )
        .await;
        assert!(result.is_err());
        let prompt = delivery.0.lock().unwrap().clone();
        let authorization = db.coordinator_handoff_authorization().unwrap().unwrap();
        assert!(
            prompt.contains(&format!("`{}`, then stop.", expected.command(&authorization))),
            "{driver:?} inline={inline_enabled}: {prompt}"
        );
        assert_eq!(
            prompt.contains(HandoffWriteForm::InlineText.instructions()),
            expected == HandoffWriteForm::InlineText,
            "{prompt}"
        );
    }
}

#[tokio::test]
async fn late_idle_reap_write_still_routes_to_the_instance_after_the_wait_expires() {
    struct NeverEnds(std::sync::Mutex<String>);
    #[async_trait::async_trait]
    impl crate::coordinator_tmux::inbox::HandoffDelivery for NeverEnds {
        async fn deliver(&self, _: &Tmux, _: &CoordinatorTmuxRecord, prompt: &str) -> Result<()> {
            *self.0.lock().unwrap() = prompt.to_owned();
            Ok(())
        }
    }
    // The registry is process-wide, so this token is not shared with other tests.
    const TOKEN: &str = "late-write-token";
    let (db, tmux, _server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some(TOKEN), "0"));
    db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, TOKEN, "opus", None)
        .unwrap();
    db.record_coordinator_tmux_session_created(TOKEN).unwrap();
    let delivery = NeverEnds(Default::default());
    let outcome = crate::coordinator_tmux::reset_handoff::request_and_wait(
        HandoffRequest::builder()
            .work_db(&db)
            .tmux(&tmux)
            .lifecycle_lock(&tokio::sync::Mutex::new(()))
            .written(&Notify::new())
            .expected_token(TOKEN)
            .force(false)
            .timeout(Duration::from_millis(50))
            .delivery(&delivery)
            .require_fresh(true)
            .idle_reap(true)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(outcome, HandoffWaitOutcome::NoWrite);

    let prompt = delivery.0.lock().unwrap().clone();
    assert!(
        !super::reset_handoff::is_request_pending_for(request_id_from_prompt(&prompt), TOKEN),
        "an expired request must no longer verify"
    );
    assert!(super::reset_handoff::is_idle_reap_pending_for(TOKEN));

    tokio::time::pause();
    tokio::time::advance(super::reset_handoff::LATE_IDLE_REAP_WRITE_WINDOW).await;
    assert!(!super::reset_handoff::is_idle_reap_pending_for(TOKEN));
}
