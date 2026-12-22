//! Remediation pushes carry the attempt row as it stands in the database
//! when the push is made, not the snapshot the caller captured before
//! dispatch. Detection can abandon or finish an attempt synchronously, and the
//! app keeps whatever row it last received, so a stale snapshot would leave its
//! card showing an attempt that has already ended.

use crate::remediation_push::{ci_detected, conflict_detected, publish_ci_attempt, publish_ci_failure_cleared};
use crate::test_support::{RecordingPublisher, create_test_chore_manual, create_test_product};
use crate::work::{CiRemediationInsertInput, ConflictResolutionInsertInput, PendingMergeCheck, WorkDb};
use boss_protocol::{CiRemediation, ConflictResolution, EngineAttemptListEntry, FrontendEvent};

const PR: &str = "https://github.com/acme/widget/pull/5120";

struct Fixture {
    db: WorkDb,
    product_id: String,
    work_item_id: String,
}

impl Fixture {
    fn new() -> Self {
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product_id = create_test_product(&db).id;
        let work_item_id = create_test_chore_manual(&db, product_id.clone(), "Remediation push").id;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2, pr_head_sha = 'head-1', status = 'in_review' WHERE id = ?1",
                rusqlite::params![work_item_id, PR],
            )
            .unwrap();
        Self {
            db,
            product_id,
            work_item_id,
        }
    }

    fn candidate(&self) -> PendingMergeCheck {
        PendingMergeCheck {
            work_item_id: self.work_item_id.clone(),
            product_id: self.product_id.clone(),
            pr_url: PR.into(),
        }
    }

    fn conflict_attempt(&self) -> ConflictResolution {
        self.db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: self.product_id.clone(),
                work_item_id: self.work_item_id.clone(),
                pr_url: PR.into(),
                pr_number: 5120,
                head_branch: "feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-1".into()),
                head_sha_before: Some("head-1".into()),
            })
            .unwrap()
            .expect("conflict attempt inserted")
    }

    fn ci_attempt(&self, head: &str, attempt_kind: &str) -> CiRemediation {
        self.db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: self.product_id.clone(),
                work_item_id: self.work_item_id.clone(),
                pr_url: PR.into(),
                pr_number: 5120,
                head_branch: "feature".into(),
                head_sha_at_trigger: head.into(),
                attempt_kind: attempt_kind.into(),
                consumes_budget: i64::from(attempt_kind == "fix"),
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .expect("CI attempt inserted")
    }

    /// Move an attempt to a status no `mark_*` transition writes, the way an
    /// out-of-band engine path (or a future status) would.
    fn set_status(&self, table: &str, id: &str, status: &str, reason: &str) {
        self.db
            .connect()
            .unwrap()
            .execute(
                &format!("UPDATE {table} SET status = ?2, failure_reason = ?3, finished_at = '1' WHERE id = ?1"),
                rusqlite::params![id, status, reason],
            )
            .unwrap();
    }

    fn delete(&self, table: &str, id: &str) {
        self.db
            .connect()
            .unwrap()
            .execute(&format!("DELETE FROM {table} WHERE id = ?1"), rusqlite::params![id])
            .unwrap();
    }
}

/// The identifying fields every attempt lifecycle event carries.
struct Ids {
    product_id: String,
    work_item_id: String,
    attempt_id: String,
    pr_url: String,
}

/// The fields shared by every attempt lifecycle event, with the variant name.
struct Pushed {
    variant: &'static str,
    attempt: EngineAttemptListEntry,
    ids: Ids,
    failure_reason: Option<String>,
    attempt_kind: Option<String>,
}

fn pushed(event: FrontendEvent) -> Pushed {
    macro_rules! terminal {
        ($variant:literal, $a:ident, $p:ident, $w:ident, $id:ident, $u:ident, $reason:expr) => {
            Pushed {
                variant: $variant,
                attempt: $a,
                ids: Ids {
                    product_id: $p,
                    work_item_id: $w,
                    attempt_id: $id,
                    pr_url: $u,
                },
                failure_reason: $reason,
                attempt_kind: None,
            }
        };
    }
    match event {
        FrontendEvent::ConflictResolutionAbandoned {
            attempt: a,
            product_id: p,
            work_item_id: w,
            attempt_id: id,
            pr_url: u,
            failure_reason: r,
        } => terminal!("ConflictResolutionAbandoned", a, p, w, id, u, Some(r)),
        FrontendEvent::ConflictResolutionFailed {
            attempt: a,
            product_id: p,
            work_item_id: w,
            attempt_id: id,
            pr_url: u,
            failure_reason: r,
        } => terminal!("ConflictResolutionFailed", a, p, w, id, u, Some(r)),
        FrontendEvent::ConflictResolutionSucceeded {
            attempt: a,
            product_id: p,
            work_item_id: w,
            attempt_id: id,
            pr_url: u,
        } => terminal!("ConflictResolutionSucceeded", a, p, w, id, u, None),
        FrontendEvent::ConflictResolutionStarted {
            attempt: a,
            product_id: p,
            work_item_id: w,
            attempt_id: id,
            pr_url: u,
        } => terminal!("ConflictResolutionStarted", a, p, w, id, u, None),
        FrontendEvent::CiRemediationAbandoned {
            attempt: a,
            product_id: p,
            work_item_id: w,
            attempt_id: id,
            pr_url: u,
            failure_reason: r,
        } => terminal!("CiRemediationAbandoned", a, p, w, id, u, Some(r)),
        FrontendEvent::CiRemediationFailed {
            attempt: a,
            product_id: p,
            work_item_id: w,
            attempt_id: id,
            pr_url: u,
            failure_reason: r,
        } => terminal!("CiRemediationFailed", a, p, w, id, u, Some(r)),
        FrontendEvent::CiRemediationSucceeded {
            attempt: a,
            product_id: p,
            work_item_id: w,
            attempt_id: id,
            pr_url: u,
        } => terminal!("CiRemediationSucceeded", a, p, w, id, u, None),
        FrontendEvent::CiRemediationStarted {
            attempt,
            product_id,
            work_item_id,
            attempt_id,
            pr_url,
            attempt_kind,
        } => Pushed {
            variant: "CiRemediationStarted",
            attempt,
            ids: Ids {
                product_id,
                work_item_id,
                attempt_id,
                pr_url,
            },
            failure_reason: None,
            attempt_kind: Some(attempt_kind),
        },
        other => panic!("not an attempt lifecycle event: {other:?}"),
    }
}

fn assert_identity(fx: &Fixture, event: &Pushed, attempt_id: &str) {
    assert_eq!(event.ids.attempt_id, attempt_id);
    assert_eq!(event.attempt.id, attempt_id);
    assert_eq!(event.ids.product_id, fx.product_id);
    assert_eq!(event.ids.work_item_id, fx.work_item_id);
    assert_eq!(event.ids.pr_url, PR);
    assert_eq!(event.attempt.pr_url, PR);
}

#[test]
fn conflict_push_follows_the_db_row_not_the_snapshot() {
    // (how the row moved after the snapshot, expected event, expected row status, expected reason)
    type Move = fn(&Fixture, &str);
    let cases: [(Move, &str, &str, Option<&str>); 5] = [
        (
            |fx, id| {
                fx.db
                    .mark_conflict_resolution_abandoned(id, "pr_closed")
                    .unwrap()
                    .unwrap();
            },
            "ConflictResolutionAbandoned",
            "abandoned",
            Some("pr_closed"),
        ),
        (
            |fx, id| fx.set_status("conflict_resolutions", id, "superseded", "newer_head"),
            "ConflictResolutionAbandoned",
            "superseded",
            Some("newer_head"),
        ),
        (
            |fx, id| {
                fx.db
                    .mark_conflict_resolution_failed(id, "worker_gave_up")
                    .unwrap()
                    .unwrap();
            },
            "ConflictResolutionFailed",
            "failed",
            Some("worker_gave_up"),
        ),
        (
            |fx, id| {
                fx.db
                    .mark_conflict_resolution_succeeded(id, Some("head-2"))
                    .unwrap()
                    .unwrap();
            },
            "ConflictResolutionSucceeded",
            "succeeded",
            None,
        ),
        (
            |fx, id| {
                fx.db
                    .mark_conflict_resolution_running(id, "lease-1", "ws-1", "worker-1")
                    .unwrap()
                    .unwrap();
            },
            "ConflictResolutionStarted",
            "running",
            None,
        ),
    ];
    for (move_row, variant, status, reason) in cases {
        let fx = Fixture::new();
        let snapshot = fx.conflict_attempt();
        assert_eq!(snapshot.status, "pending");
        move_row(&fx, &snapshot.id);

        let event = pushed(conflict_detected(&fx.db, &snapshot));

        assert_eq!(event.variant, variant, "row moved to {status}");
        assert_identity(&fx, &event, &snapshot.id);
        assert_eq!(event.attempt.kind, "conflict");
        assert_eq!(event.attempt.status, status);
        assert_eq!(event.attempt.failure_reason.as_deref(), reason);
        if event.failure_reason.is_some() {
            assert_eq!(event.failure_reason.as_deref(), reason);
        }
    }
}

#[test]
fn ci_push_follows_the_db_row_not_the_snapshot() {
    type Move = fn(&Fixture, &str);
    let cases: [(Move, &str, &str, Option<&str>); 5] = [
        (
            |fx, id| {
                fx.db.mark_ci_remediation_abandoned(id, "head_moved").unwrap().unwrap();
            },
            "CiRemediationAbandoned",
            "abandoned",
            Some("head_moved"),
        ),
        (
            |fx, id| fx.set_status("ci_remediations", id, "superseded", "newer_head"),
            "CiRemediationAbandoned",
            "superseded",
            Some("newer_head"),
        ),
        (
            |fx, id| {
                fx.db
                    .mark_ci_remediation_failed(id, "no_push_no_classification")
                    .unwrap()
                    .unwrap();
            },
            "CiRemediationFailed",
            "failed",
            Some("no_push_no_classification"),
        ),
        (
            |fx, id| {
                fx.db
                    .mark_ci_remediation_succeeded(id, Some("head-2"))
                    .unwrap()
                    .unwrap();
            },
            "CiRemediationSucceeded",
            "succeeded",
            None,
        ),
        (
            |fx, id| {
                fx.db
                    .mark_ci_remediation_running(id, "lease-1", "ws-1", "worker-1")
                    .unwrap()
                    .unwrap();
            },
            "CiRemediationStarted",
            "running",
            None,
        ),
    ];
    for (move_row, variant, status, reason) in cases {
        let fx = Fixture::new();
        let snapshot = fx.ci_attempt("head-1", "fix");
        assert_eq!(snapshot.status, "pending");
        move_row(&fx, &snapshot.id);

        let event = pushed(ci_detected(&fx.db, &snapshot));

        assert_eq!(event.variant, variant, "row moved to {status}");
        assert_identity(&fx, &event, &snapshot.id);
        assert_eq!(event.attempt.kind, "ci");
        assert_eq!(event.attempt.status, status);
        assert_eq!(event.attempt.failure_reason.as_deref(), reason);
        if event.failure_reason.is_some() {
            assert_eq!(event.failure_reason.as_deref(), reason);
        }
        // The CI row is projected with the work item's current budget and chip.
        assert!(event.attempt.extra.contains_key("budget"), "{:?}", event.attempt.extra);
        assert!(
            event.attempt.extra.contains_key("card_state"),
            "{:?}",
            event.attempt.extra
        );
    }
}

#[test]
fn ci_started_push_carries_the_attempt_kind() {
    for kind in ["fix", "retrigger"] {
        let fx = Fixture::new();
        let attempt = fx.ci_attempt("head-1", kind);

        let event = pushed(ci_detected(&fx.db, &attempt));

        assert_eq!(event.variant, "CiRemediationStarted");
        assert_eq!(event.attempt_kind.as_deref(), Some(kind));
        assert_eq!(event.attempt.extra.get("attempt_kind").map(String::as_str), Some(kind));
    }
}

#[test]
fn conflict_push_falls_back_to_the_snapshot_when_the_row_is_gone() {
    let fx = Fixture::new();
    let mut snapshot = fx.conflict_attempt();
    fx.delete("conflict_resolutions", &snapshot.id);
    snapshot.status = "failed".into();
    snapshot.failure_reason = Some("snapshot_reason".into());
    snapshot.finished_at = Some("1".into());

    let event = pushed(conflict_detected(&fx.db, &snapshot));

    assert_eq!(event.variant, "ConflictResolutionFailed");
    assert_identity(&fx, &event, &snapshot.id);
    assert_eq!(event.attempt.status, "failed");
    assert_eq!(event.failure_reason.as_deref(), Some("snapshot_reason"));
    assert_eq!(event.attempt.failure_reason.as_deref(), Some("snapshot_reason"));

    // A pending snapshot whose row is gone still announces the attempt.
    let fx = Fixture::new();
    let snapshot = fx.conflict_attempt();
    fx.delete("conflict_resolutions", &snapshot.id);
    let event = pushed(conflict_detected(&fx.db, &snapshot));
    assert_eq!(event.variant, "ConflictResolutionStarted");
    assert_eq!(event.attempt.status, "pending");
}

#[test]
fn ci_push_falls_back_to_the_snapshot_when_the_row_is_gone() {
    let fx = Fixture::new();
    let mut snapshot = fx.ci_attempt("head-1", "fix");
    fx.delete("ci_remediations", &snapshot.id);
    snapshot.status = "abandoned".into();
    snapshot.failure_reason = Some("snapshot_reason".into());
    snapshot.finished_at = Some("1".into());

    let event = pushed(ci_detected(&fx.db, &snapshot));

    assert_eq!(event.variant, "CiRemediationAbandoned");
    assert_identity(&fx, &event, &snapshot.id);
    assert_eq!(event.attempt.status, "abandoned");
    assert_eq!(event.failure_reason.as_deref(), Some("snapshot_reason"));
    assert_eq!(event.attempt.failure_reason.as_deref(), Some("snapshot_reason"));

    let fx = Fixture::new();
    let snapshot = fx.ci_attempt("head-1", "retrigger");
    fx.delete("ci_remediations", &snapshot.id);
    let event = pushed(ci_detected(&fx.db, &snapshot));
    assert_eq!(event.variant, "CiRemediationStarted");
    assert_eq!(event.attempt.status, "pending");
    assert_eq!(event.attempt_kind.as_deref(), Some("retrigger"));
}

#[tokio::test]
async fn publish_ci_attempt_publishes_the_current_row_on_the_attempts_product() {
    let fx = Fixture::new();
    let snapshot = fx.ci_attempt("head-1", "fix");
    fx.db
        .mark_ci_remediation_failed(&snapshot.id, "worker_gave_up")
        .unwrap()
        .unwrap();
    let publisher = RecordingPublisher::default();

    publish_ci_attempt(&fx.db, &publisher, &snapshot).await;

    let mut published = std::mem::take(&mut *publisher.typed_events.lock().await);
    assert_eq!(published.len(), 1);
    let (product_id, event) = published.remove(0);
    assert_eq!(product_id, snapshot.product_id);
    let event = pushed(event);
    assert_eq!(event.variant, "CiRemediationFailed");
    assert_identity(&fx, &event, &snapshot.id);
    assert_eq!(event.attempt.status, "failed");
    assert_eq!(event.failure_reason.as_deref(), Some("worker_gave_up"));
}

#[tokio::test]
async fn ci_failure_cleared_carries_the_prs_newest_attempt_as_it_now_stands() {
    let fx = Fixture::new();
    let older = fx.ci_attempt("head-1", "fix");
    let newer = fx.ci_attempt("head-2", "retrigger");
    // Pin the order: the newest attempt is the one the card follows.
    let conn = fx.db.connect().unwrap();
    for (id, created_at) in [(&older.id, "100"), (&newer.id, "200")] {
        conn.execute(
            "UPDATE ci_remediations SET created_at = ?2 WHERE id = ?1",
            rusqlite::params![id, created_at],
        )
        .unwrap();
    }
    drop(conn);
    // The newest attempt ended after any snapshot of it was taken.
    fx.db
        .mark_ci_remediation_abandoned(&newer.id, "head_moved")
        .unwrap()
        .unwrap();
    let publisher = RecordingPublisher::default();

    publish_ci_failure_cleared(&fx.db, &publisher, &fx.candidate()).await;

    let published = publisher.typed_events.lock().await;
    assert_eq!(published.len(), 1);
    let (product_id, event) = &published[0];
    assert_eq!(product_id, &fx.product_id);
    let FrontendEvent::CiFailureCleared {
        product_id,
        work_item_id,
        pr_url,
        attempt,
    } = event
    else {
        panic!("expected CiFailureCleared, got {event:?}");
    };
    assert_eq!(product_id, &fx.product_id);
    assert_eq!(work_item_id, &fx.work_item_id);
    assert_eq!(pr_url, PR);
    let attempt = attempt.as_ref().expect("newest attempt carried");
    assert_eq!(attempt.id, newer.id);
    assert_eq!(attempt.kind, "ci");
    assert_eq!(attempt.status, "abandoned");
    assert_eq!(attempt.failure_reason.as_deref(), Some("head_moved"));
    assert_eq!(attempt.extra.get("attempt_kind").map(String::as_str), Some("retrigger"));
}

#[tokio::test]
async fn ci_failure_cleared_without_attempts_carries_no_row() {
    let fx = Fixture::new();
    let publisher = RecordingPublisher::default();

    publish_ci_failure_cleared(&fx.db, &publisher, &fx.candidate()).await;

    let published = publisher.typed_events.lock().await;
    assert_eq!(published.len(), 1);
    let (product_id, event) = &published[0];
    assert_eq!(product_id, &fx.product_id);
    assert!(
        matches!(
            event,
            FrontendEvent::CiFailureCleared { pr_url, attempt: None, .. } if pr_url == PR
        ),
        "{event:?}"
    );
}
