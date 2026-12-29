use super::continuation::now_epoch_secs;
use super::*;
use boss_work_db::test_support::TraceLog;
use boss_work_db::{CiContinuationState, WorkerPrCompletionTarget};

#[tokio::test]
async fn a_green_hold_logs_each_refusal_once_and_recovers_when_the_writer_finishes() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let writer = f.execution(ExecutionKind::RevisionImplementation, ExecutionStatus::Running);
    let logs = TraceLog::default();
    let _guard = logs.install();
    for _ in 0..2 {
        f.observe(Some(green("a")), now_epoch_secs()).await;
    }
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));
    assert_eq!(logs.count(&["CI continuation held", "WriterActive", "head=\"a\""]), 1);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&writer],
        )
        .unwrap();
    let report = f.observe(Some(green("a")), now_epoch_secs()).await;
    assert_eq!(report.review_due.len(), 1);
    assert_eq!(f.hold(), Some(CiContinuationState::Satisfied));
}

#[tokio::test]
async fn a_green_card_with_incomplete_checks_explains_why_it_cannot_release() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let logs = TraceLog::default();
    let _guard = logs.install();
    let mut passing = green("a");
    passing.ci_checks.as_mut().unwrap().completeness = CiCompleteness::Incomplete {
        reason: "rollup pagination or head identity did not prove completeness".to_owned(),
    };
    for _ in 0..2 {
        f.observe(Some(passing.clone()), now_epoch_secs()).await;
    }
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));
    assert_eq!(
        logs.count(&["CI continuation held", "checks_incomplete", "head=\"a\""]),
        1
    );
    assert!(logs.has(&["rollup pagination or head identity did not prove completeness"]));
    let report = f.observe(Some(green("a")), now_epoch_secs()).await;
    assert_eq!(report.review_due.len(), 1);
}

#[tokio::test]
async fn new_heads_and_different_refusals_are_reported_without_repeating_old_reasons() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let writer = f.execution(ExecutionKind::RevisionImplementation, ExecutionStatus::Running);
    let logs = TraceLog::default();
    let _guard = logs.install();
    f.observe(Some(green("a")), now_epoch_secs()).await;
    // The same head gets a distinct explanation when the card is blocked.
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'blocked' WHERE id = ?1", [&f.task_id])
        .unwrap();
    f.observe(Some(green("a")), now_epoch_secs()).await;
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&f.task_id])
        .unwrap();
    f.observe(Some(green("a")), now_epoch_secs()).await;
    f.observe(Some(green("b")), now_epoch_secs()).await;
    f.observe(Some(green("b")), now_epoch_secs()).await;
    assert_eq!(logs.count(&["CI continuation held", "WriterActive", "head=\"a\""]), 1);
    assert_eq!(
        logs.count(&["CI continuation held", "CardNotActive(Blocked)", "head=\"a\""]),
        1
    );
    assert_eq!(logs.count(&["CI continuation held", "WriterActive", "head=\"b\""]), 1);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', pr_head_after = 'b' WHERE id = ?1",
            [&writer],
        )
        .unwrap();
    f.observe(Some(green("b")), now_epoch_secs()).await;
    assert_eq!(logs.count(&["CI continuation held", "LaterWriter", "head=\"b\""]), 1);
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));
}

#[tokio::test]
async fn missing_probes_and_missing_required_contexts_are_visible() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let logs = TraceLog::default();
    let _guard = logs.install();
    for _ in 0..2 {
        f.observe(None, now_epoch_secs()).await;
    }
    assert_eq!(logs.count(&["CI continuation held", "probe_absent", "head=\"a\""]), 1);
    *f.github.base.responses.lock().unwrap() = (protected(&["build", "missing-build"]), json!([]));
    for _ in 0..2 {
        f.observe(Some(green("a")), now_epoch_secs()).await;
    }
    assert_eq!(
        logs.count(&["CI continuation held", "required_checks_verdict:Pending", "head=\"a\""]),
        1
    );
    assert!(logs.has(&["missing-build"]));
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));
}

#[tokio::test(start_paused = true)]
async fn cancellation_during_a_target_read_does_not_silently_lose_the_hold() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let logs = TraceLog::default();
    let _guard = logs.install();
    *f.github.broken_read.lock().unwrap() = Some(("target", None));
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_secs(1), f.observe(Some(green("a")), now_epoch_secs()))
                .await
                .is_err()
        );
    }
    assert_eq!(
        logs.count(&[
            "CI continuation held",
            "required_checks_evaluation_cancelled",
            "head=\"a\""
        ]),
        1
    );
    // Repeated cancellations on a newer head not yet stored in `row.head` also log only once.
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_secs(1), f.observe(Some(green("b")), now_epoch_secs()))
                .await
                .is_err()
        );
    }
    assert_eq!(
        logs.count(&[
            "CI continuation held",
            "required_checks_evaluation_cancelled",
            "head=\"b\""
        ]),
        1
    );
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));
    *f.github.broken_read.lock().unwrap() = None;
    assert_eq!(f.observe(Some(green("a")), now_epoch_secs()).await.review_due.len(), 1);
}

#[tokio::test]
async fn targeted_pass_omission_does_not_log_or_suppress_full_pass_probe_absent() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let logs = TraceLog::default();
    let _guard = logs.install();
    let other_url = std::collections::HashSet::from(["https://github.com/test/repo/pull/999".to_owned()]);
    let empty_probes = std::collections::HashMap::new();
    f.publisher()
        .reconcile_ci_continuations_for(&empty_probes, Some(&other_url), now_epoch_secs())
        .await;
    assert_eq!(logs.count(&["CI continuation held", "probe_absent"]), 0);
    f.publisher()
        .reconcile_ci_continuations_for(&empty_probes, None, now_epoch_secs())
        .await;
    assert_eq!(logs.count(&["CI continuation held", "probe_absent", "head=\"a\""]), 1);
    f.publisher()
        .reconcile_ci_continuations_for(&empty_probes, None, now_epoch_secs())
        .await;
    assert_eq!(logs.count(&["CI continuation held", "probe_absent", "head=\"a\""]), 1);
}

#[tokio::test]
async fn draft_publication_logs_missing_and_failed_probes_only_when_expected() {
    let f = fixture();
    let watches = f.db.draft_publication_watches().unwrap();
    let logs = TraceLog::default();
    let _guard = logs.install();
    let empty_probes = std::collections::HashMap::new();
    let other_url = std::collections::HashSet::from(["https://github.com/test/repo/pull/999".to_owned()]);
    // Targeted pass for another PR logs nothing.
    f.publisher()
        .publish_ready_for(&watches, &empty_probes, Some(&other_url), true, now_epoch_secs())
        .await;
    assert_eq!(logs.count(&["draft publication skipped: probe absent"]), 0);
    // Full pass missing this draft logs once.
    f.publisher()
        .publish_ready_for(&watches, &empty_probes, None, true, now_epoch_secs())
        .await;
    assert_eq!(logs.count(&["draft publication skipped: probe absent"]), 1);
    // Failed probe logs the error.
    let failed_probes = std::collections::HashMap::from([(URL.to_owned(), Err("network timeout".to_owned()))]);
    f.publisher()
        .publish_ready_for(&watches, &failed_probes, Some(&other_url), true, now_epoch_secs())
        .await;
    assert_eq!(
        logs.count(&["draft publication skipped: probe failed", "network timeout"]),
        1
    );
}

#[derive(Clone, Default)]
struct LevelLog(std::sync::Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>);

impl LevelLog {
    fn install(&self) -> tracing::subscriber::DefaultGuard {
        static SECOND: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
        SECOND.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
        tracing::subscriber::set_default(self.clone())
    }

    fn count(&self, level: tracing::Level, parts: &[&str]) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(lvl, line)| *lvl == level && parts.iter().all(|p| line.contains(p)))
            .count()
    }
}

impl tracing::Subscriber for LevelLog {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Line(String);
        impl tracing::field::Visit for Line {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                let _ = write!(self.0, "{}={:?} ", field.name(), value);
            }
        }
        let mut line = Line(String::new());
        event.record(&mut line);
        self.0.lock().unwrap().push((*event.metadata().level(), line.0));
    }
}

#[tokio::test]
async fn routine_holds_log_at_info_and_refusals_or_unknown_verdicts_at_warn() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let logs = LevelLog::default();
    let _guard = logs.install();
    // Routine Pending verdict -> INFO.
    f.observe(Some(probe("a", LeafVerdict::InFlight)), now_epoch_secs())
        .await;
    // Routine Failed verdict -> INFO.
    f.observe(
        Some(probe(
            "a",
            LeafVerdict::Fail {
                conclusion: "FAILURE".to_owned(),
            },
        )),
        now_epoch_secs(),
    )
    .await;
    // Transactional refusal (WriterActive) -> WARN.
    let _writer = f.execution(ExecutionKind::RevisionImplementation, ExecutionStatus::Running);
    f.observe(Some(green("a")), now_epoch_secs()).await;
    // Missing probe -> WARN.
    f.observe(None, now_epoch_secs()).await;
    assert_eq!(
        logs.count(tracing::Level::INFO, &["CI continuation held", ":Pending"]),
        1
    );
    assert_eq!(
        logs.count(tracing::Level::WARN, &["CI continuation held", ":Pending"]),
        0
    );
    assert_eq!(
        logs.count(tracing::Level::INFO, &["CI continuation held", ":Failed"]),
        1
    );
    assert_eq!(
        logs.count(tracing::Level::WARN, &["CI continuation held", ":Failed"]),
        0
    );
    assert_eq!(
        logs.count(tracing::Level::WARN, &["CI continuation held", "WriterActive"]),
        1
    );
    assert_eq!(
        logs.count(tracing::Level::WARN, &["CI continuation held", "probe_absent"]),
        1
    );
}
