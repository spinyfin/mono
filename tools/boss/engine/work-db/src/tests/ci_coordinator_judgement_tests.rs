//! Background-coordinator CI judgement storage: idempotent enqueue, the
//! per-kind judgement lookups, parsing of a resolved ambiguous-failure
//! verdict, the one-extra-attempt-per-PR budget, and refundable-attempt
//! lookup by failing head.

use boss_protocol::{
    CiAmbiguousClassificationRequest, CiCoordinatorClassification, CiExhaustedBudgetRequest,
    CiFairTestJudgementRequest, CiJobHistorySummary, CiPrDiffSummary, GatekeeperActionKind, GatekeeperDisposition,
    GatekeeperEvent, GatekeeperEventState, GatekeeperResolution, GatekeeperTriggerKind, Task,
};

use crate::gatekeeper::{GatekeeperIngressOutcome, insert_gatekeeper_event_row};
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_test_chore_manual, create_test_product, open_db};
use crate::{CiJudgementLookup, CiRemediationInsertInput, WorkDb, next_id};

const PR_A: &str = "https://github.com/foo/bar/pull/1";
const PR_B: &str = "https://github.com/foo/bar/pull/2";

fn diff_summary() -> CiPrDiffSummary {
    CiPrDiffSummary::builder()
        .additions(1)
        .changed_files_count(1)
        .deletions(0)
        .status("ok")
        .build()
}

fn job_history() -> CiJobHistorySummary {
    CiJobHistorySummary::builder().status("ok").build()
}

fn ambiguous_payload(head_sha: &str, job_id: &str) -> String {
    serde_json::to_string(
        &CiAmbiguousClassificationRequest::builder()
            .job_id(job_id)
            .check_name("ci/test")
            .deterministic_summary("unclear")
            .deterministic_verdict("unclear")
            .head_sha(head_sha)
            .job_state("failed")
            .pr_diff_summary(diff_summary())
            .pr_url(PR_A)
            .provider_url("")
            .recent_job_history(job_history())
            .build(),
    )
    .unwrap()
}

fn fair_test_payload(head_sha: &str, attempt_id: &str) -> String {
    serde_json::to_string(
        &CiFairTestJudgementRequest::builder()
            .attempt_id(attempt_id)
            .attempt_trigger_head_sha("trigger-head")
            .head_sha(head_sha)
            .pr_diff_summary(diff_summary())
            .pr_url(PR_A)
            .recent_job_history(job_history())
            .build(),
    )
    .unwrap()
}

fn exhausted_payload(head_sha: &str, pr_url: &str) -> String {
    serde_json::to_string(
        &CiExhaustedBudgetRequest::builder()
            .attempts_used(3)
            .effective_budget(3)
            .head_sha(head_sha)
            .pr_diff_summary(diff_summary())
            .pr_url(pr_url)
            .recent_job_history(job_history())
            .build(),
    )
    .unwrap()
}

/// Per-kind fixture: builds the payload for `(head_sha, secondary key)` and
/// looks up the judgement through the matching public finder.
#[derive(Clone, Copy)]
struct KindFixture {
    kind: GatekeeperTriggerKind,
    payload: fn(&str, &str) -> String,
    find: fn(&WorkDb, &str, &str, &str) -> anyhow::Result<Option<CiJudgementLookup>>,
}

const AMBIGUOUS: KindFixture = KindFixture {
    kind: GatekeeperTriggerKind::CiAmbiguousClassification,
    payload: ambiguous_payload,
    find: |db, item, head, job| db.find_ci_ambiguous_judgement(item, head, job),
};

const FAIR_TEST: KindFixture = KindFixture {
    kind: GatekeeperTriggerKind::CiFairTestJudgement,
    payload: fair_test_payload,
    find: |db, item, head, attempt| db.find_ci_fair_test_judgement(item, head, attempt),
};

const EXHAUSTED: KindFixture = KindFixture {
    kind: GatekeeperTriggerKind::CiExhaustedBudget,
    payload: exhausted_payload,
    find: |db, item, head, pr_url| db.find_ci_exhausted_budget_judgement(item, pr_url, head),
};

fn fixtures() -> [(KindFixture, &'static str, &'static str); 3] {
    // (fixture, secondary key, a different secondary key)
    [
        (AMBIGUOUS, "job-1", "job-2"),
        (FAIR_TEST, "att-1", "att-2"),
        (EXHAUSTED, PR_A, PR_B),
    ]
}

impl KindFixture {
    fn enqueue(self, db: &WorkDb, item: &str, head: &str, secondary: &str) -> GatekeeperIngressOutcome {
        db.enqueue_ci_judgement_event(item, self.kind, head, secondary, &(self.payload)(head, secondary))
            .unwrap()
    }

    fn enqueue_queued(self, db: &WorkDb, item: &str, head: &str, secondary: &str) -> String {
        match self.enqueue(db, item, head, secondary) {
            GatekeeperIngressOutcome::Queued { event_id, .. } => event_id,
            other => panic!("{}: expected a queued event, got {other:?}", self.kind),
        }
    }

    fn find(self, db: &WorkDb, item: &str, head: &str, secondary: &str) -> Option<CiJudgementLookup> {
        (self.find)(db, item, head, secondary).unwrap()
    }
}

/// Chore names carry a unique suffix: duplicate-name protection refuses a
/// second chore with the same name created moments apart.
fn new_chore(db: &WorkDb, product_id: &str, name: &str) -> Task {
    create_test_chore_manual(db, product_id.to_owned(), format!("{name} {}", next_id("n")))
}

fn claim(db: &WorkDb, event_id: &str) -> GatekeeperBinding {
    db.mark_gatekeeper_event_evaluating(event_id, Some("session"))
        .unwrap()
        .expect("queued event can be claimed");
    GatekeeperBinding {
        event_id: event_id.to_owned(),
        spawn_token: "session".into(),
    }
}

fn resolve(db: &WorkDb, event_id: &str, summary: &str, resolution: GatekeeperResolution) {
    let binding = claim(db, event_id);
    db.resolve_gatekeeper_event(&binding, summary, resolution).unwrap();
}

fn fall_back(db: &WorkDb, event_id: &str) {
    db.promote_gatekeeper_event_passthrough(event_id, GatekeeperDisposition::PassthroughTimeout)
        .unwrap()
        .expect("active event can be promoted");
}

fn pending_id(lookup: Option<CiJudgementLookup>) -> String {
    match lookup {
        Some(CiJudgementLookup::Pending { event_id }) => event_id,
        other => panic!("expected Pending, got {other:?}"),
    }
}

#[test]
fn enqueue_rejects_every_non_ci_trigger_kind() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = new_chore(&db, &product.id, "reject");
    for kind in GatekeeperTriggerKind::ALL
        .iter()
        .copied()
        .filter(|k| !k.is_ci_judgement())
    {
        let err = db
            .enqueue_ci_judgement_event(&chore.id, kind, "head", "key", "{}")
            .expect_err("non-CI trigger kinds are refused");
        assert!(err.to_string().contains(kind.as_str()), "{kind}: {err}");
    }
    assert!(db.list_gatekeeper_events_for_item(&chore.id).unwrap().is_empty());
}

#[test]
fn enqueue_reports_task_missing_for_unknown_or_deleted_items() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = new_chore(&db, &product.id, "deleted");
    db.delete_work_item(&chore.id).unwrap();
    for (fixture, key, _) in fixtures() {
        assert!(matches!(
            fixture.enqueue(&db, "task_does_not_exist", "h1", key),
            GatekeeperIngressOutcome::TaskMissing
        ));
        assert!(matches!(
            fixture.enqueue(&db, &chore.id, "h1", key),
            GatekeeperIngressOutcome::TaskMissing
        ));
    }
    assert!(db.list_gatekeeper_events_for_item(&chore.id).unwrap().is_empty());
}

/// Same key: `AlreadyActive` while pending, then `Passthrough` carrying the
/// stored disposition once the event is terminal. A different head or
/// secondary key waits behind the active event and then gets a fresh event.
#[test]
fn enqueue_is_idempotent_per_key_and_fresh_for_new_keys() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    for (fixture, key, other_key) in fixtures() {
        let chore = new_chore(&db, &product.id, fixture.kind.as_str());
        let first = fixture.enqueue_queued(&db, &chore.id, "h1", key);

        assert!(matches!(
            fixture.enqueue(&db, &chore.id, "h1", key),
            GatekeeperIngressOutcome::AlreadyActive
        ));
        // Another key on the same item waits for the active event.
        assert!(matches!(
            fixture.enqueue(&db, &chore.id, "h2", key),
            GatekeeperIngressOutcome::AlreadyActive
        ));

        fall_back(&db, &first);
        match fixture.enqueue(&db, &chore.id, "h1", key) {
            GatekeeperIngressOutcome::Passthrough {
                event_id,
                disposition,
                operator_question_id,
            } => {
                assert_eq!(event_id, first);
                assert_eq!(disposition, GatekeeperDisposition::PassthroughTimeout);
                assert_eq!(operator_question_id, None);
            }
            other => panic!("{}: expected Passthrough, got {other:?}", fixture.kind),
        }

        let by_head = fixture.enqueue_queued(&db, &chore.id, "h2", key);
        assert_ne!(by_head, first);
        fall_back(&db, &by_head);
        let by_secondary = fixture.enqueue_queued(&db, &chore.id, "h1", other_key);
        assert_ne!(by_secondary, first);
        assert_ne!(by_secondary, by_head);
        assert_eq!(db.list_gatekeeper_events_for_item(&chore.id).unwrap().len(), 3);
    }
}

#[test]
fn enqueue_after_judged_resolution_passes_through_with_judged_disposition() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = new_chore(&db, &product.id, "judged");
    let event_id = AMBIGUOUS.enqueue_queued(&db, &chore.id, "h1", "job-1");
    resolve(
        &db,
        &event_id,
        "flaky runner",
        GatekeeperResolution::CiClassify {
            classification: CiCoordinatorClassification::Code,
        },
    );
    match AMBIGUOUS.enqueue(&db, &chore.id, "h1", "job-1") {
        GatekeeperIngressOutcome::Passthrough {
            event_id: got,
            disposition,
            ..
        } => {
            assert_eq!(got, event_id);
            assert_eq!(disposition, GatekeeperDisposition::Judged);
        }
        other => panic!("expected Passthrough, got {other:?}"),
    }
}

#[test]
fn enqueue_while_coordinator_unavailable_records_passthrough_unavailable() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.set_bg_coordinator_available(false).unwrap();
    for (fixture, key, _) in fixtures() {
        let chore = new_chore(&db, &product.id, fixture.kind.as_str());
        let event_id = match fixture.enqueue(&db, &chore.id, "h1", key) {
            GatekeeperIngressOutcome::Passthrough {
                event_id, disposition, ..
            } => {
                assert_eq!(disposition, GatekeeperDisposition::PassthroughUnavailable);
                event_id
            }
            other => panic!("{}: expected Passthrough, got {other:?}", fixture.kind),
        };
        let stored = db.get_gatekeeper_event(&event_id).unwrap().unwrap();
        assert_eq!(stored.state, GatekeeperEventState::Passthrough);
        assert_eq!(stored.disposition, Some(GatekeeperDisposition::PassthroughUnavailable));
        assert_eq!(stored.trigger_kind, fixture.kind);
        match fixture.find(&db, &chore.id, "h1", key) {
            Some(CiJudgementLookup::Fallback { event }) => assert_eq!(event.id, event_id),
            other => panic!("{}: expected Fallback, got {other:?}", fixture.kind),
        }
    }
}

#[test]
fn find_returns_none_unless_the_full_key_matches() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    for (fixture, key, other_key) in fixtures() {
        let chore = new_chore(&db, &product.id, fixture.kind.as_str());
        let other_chore = new_chore(&db, &product.id, "other item");
        assert!(fixture.find(&db, &chore.id, "h1", key).is_none());
        let event_id = fixture.enqueue_queued(&db, &chore.id, "h1", key);

        assert_eq!(pending_id(fixture.find(&db, &chore.id, "h1", key)), event_id);
        assert!(fixture.find(&db, &chore.id, "h2", key).is_none(), "wrong head");
        assert!(
            fixture.find(&db, &chore.id, "h1", other_key).is_none(),
            "wrong secondary key"
        );
        assert!(fixture.find(&db, &other_chore.id, "h1", key).is_none(), "wrong item");
    }
}

/// An event of one CI judgement kind is never returned by another kind's
/// finder, even with an identical `(head, secondary)` key.
#[test]
fn find_ignores_events_of_other_ci_trigger_kinds() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let all = fixtures();
    for (stored, _, _) in all {
        for (probe, _, _) in all.iter().copied().filter(|(f, _, _)| f.kind != stored.kind) {
            let chore = new_chore(&db, &product.id, "cross-kind");
            stored.enqueue_queued(&db, &chore.id, "h1", "shared-key");
            assert!(
                probe.find(&db, &chore.id, "h1", "shared-key").is_none(),
                "{} event leaked into the {} finder",
                stored.kind,
                probe.kind
            );
        }
    }
}

#[test]
fn find_reports_resolved_with_the_latest_action_when_judged() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = new_chore(&db, &product.id, "resolved");
    let event_id = FAIR_TEST.enqueue_queued(&db, &chore.id, "h1", "att-1");
    resolve(
        &db,
        &event_id,
        "not a fair test",
        GatekeeperResolution::CiRefund { refund: false },
    );
    match FAIR_TEST.find(&db, &chore.id, "h1", "att-1") {
        Some(CiJudgementLookup::Resolved { event, action }) => {
            assert_eq!(event.id, event_id);
            assert_eq!(event.disposition, Some(GatekeeperDisposition::Judged));
            assert_eq!(action.unwrap().action_kind, GatekeeperActionKind::RefundCiAttempt);
        }
        other => panic!("expected Resolved, got {other:?}"),
    }

    let later = db
        .record_gatekeeper_action(&event_id, GatekeeperActionKind::WriteNotes, &chore.id, "{}")
        .unwrap();
    match FAIR_TEST.find(&db, &chore.id, "h1", "att-1") {
        Some(CiJudgementLookup::Resolved { action, .. }) => assert_eq!(action.unwrap().id, later.id),
        other => panic!("expected Resolved, got {other:?}"),
    }
}

/// Every terminal state other than a judged resolution is a fallback.
#[test]
fn find_reports_fallback_for_non_judged_terminal_events() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let terminal: Vec<GatekeeperDisposition> = GatekeeperDisposition::ALL
        .iter()
        .copied()
        .filter(|d| *d != GatekeeperDisposition::Judged)
        .collect();
    for disposition in terminal {
        let resolved = new_chore(&db, &product.id, "resolved non-judged");
        let event_id = EXHAUSTED.enqueue_queued(&db, &resolved.id, "h1", PR_A);
        db.mark_gatekeeper_event_resolved(&event_id, disposition, Some("summary"), None)
            .unwrap()
            .unwrap();
        match EXHAUSTED.find(&db, &resolved.id, "h1", PR_A) {
            Some(CiJudgementLookup::Fallback { event }) => assert_eq!(event.id, event_id),
            other => panic!("{disposition}: expected Fallback, got {other:?}"),
        }
    }

    let passthrough = new_chore(&db, &product.id, "passthrough");
    let event_id = EXHAUSTED.enqueue_queued(&db, &passthrough.id, "h1", PR_A);
    fall_back(&db, &event_id);
    assert!(matches!(
        EXHAUSTED.find(&db, &passthrough.id, "h1", PR_A),
        Some(CiJudgementLookup::Fallback { event }) if event.id == event_id
    ));
}

#[test]
fn find_prefers_the_newest_matching_event() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = new_chore(&db, &product.id, "newest");
    let original = AMBIGUOUS.enqueue_queued(&db, &chore.id, "h1", "job-1");
    fall_back(&db, &original);
    let base = db.get_gatekeeper_event(&original).unwrap().unwrap();
    let base_secs: i64 = base.created_at.parse().unwrap();

    // At most one event per item may be active, so the newer copy is terminal
    // and the older one is still queued: recency, not activity, decides.
    let copy = |id: &str, created_at: i64, state: GatekeeperEventState| GatekeeperEvent {
        id: id.to_owned(),
        created_at: created_at.to_string(),
        state,
        ..base.clone()
    };
    let conn = db.connect().unwrap();
    insert_gatekeeper_event_row(&conn, &copy("gk_newer", base_secs + 100, base.state)).unwrap();
    let older = GatekeeperEvent {
        disposition: None,
        resolved_at: None,
        ..copy("gk_older", base_secs - 100, GatekeeperEventState::Queued)
    };
    insert_gatekeeper_event_row(&conn, &older).unwrap();
    drop(conn);

    match AMBIGUOUS.find(&db, &chore.id, "h1", "job-1") {
        Some(CiJudgementLookup::Fallback { event }) => assert_eq!(event.id, "gk_newer"),
        other => panic!("expected the newest event's Fallback, got {other:?}"),
    }
}

fn judged_ambiguous_lookup(
    db: &WorkDb,
    product_id: &str,
    decision_summary: Option<&str>,
    detail_json: Option<&str>,
) -> CiJudgementLookup {
    let chore = new_chore(db, product_id, "parse");
    let event_id = AMBIGUOUS.enqueue_queued(db, &chore.id, "h1", "job-1");
    db.mark_gatekeeper_event_resolved(&event_id, GatekeeperDisposition::Judged, decision_summary, None)
        .unwrap()
        .unwrap();
    if let Some(detail) = detail_json {
        db.record_gatekeeper_action(&event_id, GatekeeperActionKind::ClassifyCiFailure, &chore.id, detail)
            .unwrap();
    }
    AMBIGUOUS.find(db, &chore.id, "h1", "job-1").unwrap()
}

#[test]
fn parse_reads_the_classification_written_by_a_real_resolution() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = new_chore(&db, &product.id, "real resolution");
    let event_id = AMBIGUOUS.enqueue_queued(&db, &chore.id, "h1", "job-1");
    resolve(
        &db,
        &event_id,
        "runner lost its network",
        GatekeeperResolution::CiClassify {
            classification: CiCoordinatorClassification::Infrastructure,
        },
    );
    let lookup = AMBIGUOUS.find(&db, &chore.id, "h1", "job-1").unwrap();
    let parsed = WorkDb::parse_resolved_ambiguous_judgement(&lookup).expect("parsed verdict");
    assert_eq!(parsed.event_id, event_id);
    assert_eq!(parsed.classification, CiCoordinatorClassification::Infrastructure);
    assert_eq!(parsed.reason, "runner lost its network");
}

#[test]
fn parse_prefers_nested_resolution_classification_over_top_level() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let lookup = judged_ambiguous_lookup(
        &db,
        &product.id,
        Some("why"),
        Some(r#"{"classification":"infrastructure","resolution":{"classification":"code"}}"#),
    );
    let parsed = WorkDb::parse_resolved_ambiguous_judgement(&lookup).unwrap();
    assert_eq!(parsed.classification, CiCoordinatorClassification::Code);

    let lookup = judged_ambiguous_lookup(&db, &product.id, Some("why"), Some(r#"{"classification":"unclear"}"#));
    let parsed = WorkDb::parse_resolved_ambiguous_judgement(&lookup).unwrap();
    assert_eq!(parsed.classification, CiCoordinatorClassification::Unclear);
}

#[test]
fn parse_returns_none_for_unusable_lookups() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    let no_action = judged_ambiguous_lookup(&db, &product.id, Some("why"), None);
    assert!(matches!(no_action, CiJudgementLookup::Resolved { action: None, .. }));
    assert!(WorkDb::parse_resolved_ambiguous_judgement(&no_action).is_none());

    for detail in [
        "not json",
        r#"{"classification":"cosmic_rays"}"#,
        r#"{"summary":"no class"}"#,
    ] {
        let lookup = judged_ambiguous_lookup(&db, &product.id, Some("why"), Some(detail));
        assert!(
            WorkDb::parse_resolved_ambiguous_judgement(&lookup).is_none(),
            "detail {detail:?} must not parse"
        );
    }

    let chore = new_chore(&db, &product.id, "pending");
    let event_id = AMBIGUOUS.enqueue_queued(&db, &chore.id, "h1", "job-1");
    let pending = AMBIGUOUS.find(&db, &chore.id, "h1", "job-1").unwrap();
    assert!(WorkDb::parse_resolved_ambiguous_judgement(&pending).is_none());
    fall_back(&db, &event_id);
    let fallback = AMBIGUOUS.find(&db, &chore.id, "h1", "job-1").unwrap();
    assert!(matches!(fallback, CiJudgementLookup::Fallback { .. }));
    assert!(WorkDb::parse_resolved_ambiguous_judgement(&fallback).is_none());
}

#[test]
fn parse_reason_prefers_outcome_reason_then_decision_summary_then_detail_summary() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let detail_with_outcome = r#"{"classification":"code","summary":"from detail","outcome":{"situation":"A worker asked for help.","decision":"Classify as code","reason":"from outcome","actions":["Recorded the classification."]}}"#;
    let detail_with_summary = r#"{"classification":"code","summary":"from detail"}"#;

    let lookup = judged_ambiguous_lookup(&db, &product.id, Some("from event"), Some(detail_with_outcome));
    assert_eq!(
        WorkDb::parse_resolved_ambiguous_judgement(&lookup).unwrap().reason,
        "from outcome"
    );

    let lookup = judged_ambiguous_lookup(&db, &product.id, Some("from event"), Some(detail_with_summary));
    assert_eq!(
        WorkDb::parse_resolved_ambiguous_judgement(&lookup).unwrap().reason,
        "from event"
    );

    let lookup = judged_ambiguous_lookup(&db, &product.id, None, Some(detail_with_summary));
    assert_eq!(
        WorkDb::parse_resolved_ambiguous_judgement(&lookup).unwrap().reason,
        "from detail"
    );

    let lookup = judged_ambiguous_lookup(&db, &product.id, None, Some(r#"{"classification":"code"}"#));
    let parsed = WorkDb::parse_resolved_ambiguous_judgement(&lookup).unwrap();
    assert_eq!(parsed.reason, parsed.classification.to_string());
}

fn decide_extra_attempt(db: &WorkDb, item: &str, head: &str, pr_url: &str, grant: bool) {
    let event_id = EXHAUSTED.enqueue_queued(db, item, head, pr_url);
    let focus = grant.then(|| "fix the flaky integration harness".to_owned());
    resolve(
        db,
        &event_id,
        "budget decision",
        GatekeeperResolution::CiGrantExtraAttempt { grant, focus },
    );
}

fn extra_attempt_input(product_id: &str, item: &str, head: &str) -> CiRemediationInsertInput {
    CiRemediationInsertInput {
        product_id: product_id.to_owned(),
        work_item_id: item.to_owned(),
        pr_url: PR_A.into(),
        pr_number: 1,
        head_branch: "feature".into(),
        head_sha_at_trigger: head.into(),
        attempt_kind: "fix".into(),
        consumes_budget: 1,
        failed_checks: "[]".into(),
        failure_kind: "pr_branch_ci".into(),
        before_commit_sha: None,
    }
}

#[test]
fn granted_extra_attempt_is_scoped_to_its_item_and_pr() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = new_chore(&db, &product.id, "budget");
    let other = new_chore(&db, &product.id, "other");

    assert!(!db.has_granted_coordinator_extra_attempt(&chore.id, PR_A).unwrap());

    decide_extra_attempt(&db, &chore.id, "h1", PR_A, false);
    assert!(
        !db.has_granted_coordinator_extra_attempt(&chore.id, PR_A).unwrap(),
        "a declined decision is not a grant"
    );
    assert!(
        db.unconsumed_coordinator_extra_attempt(&chore.id, PR_A)
            .unwrap()
            .is_none()
    );

    decide_extra_attempt(&db, &chore.id, "h2", PR_A, true);
    assert!(db.has_granted_coordinator_extra_attempt(&chore.id, PR_A).unwrap());
    assert!(!db.has_granted_coordinator_extra_attempt(&chore.id, PR_B).unwrap());
    assert!(!db.has_granted_coordinator_extra_attempt(&other.id, PR_A).unwrap());

    let grant = db
        .unconsumed_coordinator_extra_attempt(&chore.id, PR_A)
        .unwrap()
        .expect("granted attempt is unconsumed");
    assert!(grant.granted);
    assert_eq!(grant.head_sha, "h2");
    assert_eq!(grant.focus.as_deref(), Some("fix the flaky integration harness"));
    assert_eq!(grant.consumed_attempt_id, None);
    assert!(
        db.unconsumed_coordinator_extra_attempt(&chore.id, PR_B)
            .unwrap()
            .is_none()
    );
    assert!(db.list_reserved_coordinator_extra_attempts().unwrap().is_empty());
}

/// Consumption reserves a remediation row (still offered for resume while no
/// revision is linked) and stops being offered once its revision is stamped.
#[test]
fn consuming_an_extra_attempt_reserves_then_retires_it() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = new_chore(&db, &product.id, "consume");
    let revision = new_chore(&db, &product.id, "revision");
    decide_extra_attempt(&db, &chore.id, "h2", PR_A, true);
    let grant = db
        .unconsumed_coordinator_extra_attempt(&chore.id, PR_A)
        .unwrap()
        .unwrap();

    assert!(
        db.consume_coordinator_extra_attempt_and_insert_remediation(
            "ccea_unknown",
            extra_attempt_input(&product.id, &chore.id, "h2"),
            None
        )
        .unwrap()
        .is_none()
    );

    let attempt = db
        .consume_coordinator_extra_attempt_and_insert_remediation(
            &grant.id,
            extra_attempt_input(&product.id, &chore.id, "h2"),
            None,
        )
        .unwrap()
        .expect("grant is consumed into a remediation row");
    assert_eq!(attempt.work_item_id, chore.id);
    assert_eq!(attempt.head_sha_at_trigger, "h2");

    // Reserved but not yet linked to a revision: resumable.
    let reserved = db.list_reserved_coordinator_extra_attempts().unwrap();
    assert_eq!(reserved.len(), 1);
    assert_eq!(reserved[0].id, grant.id);
    assert_eq!(reserved[0].consumed_attempt_id.as_deref(), Some(attempt.id.as_str()));
    let resumable = db
        .unconsumed_coordinator_extra_attempt(&chore.id, PR_A)
        .unwrap()
        .unwrap();
    assert_eq!(resumable.consumed_attempt_id.as_deref(), Some(attempt.id.as_str()));
    let again = db
        .consume_coordinator_extra_attempt_and_insert_remediation(
            &grant.id,
            extra_attempt_input(&product.id, &chore.id, "h2"),
            None,
        )
        .unwrap()
        .expect("re-consuming a reserved grant returns its attempt");
    assert_eq!(again.id, attempt.id);

    db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap()
        .unwrap();
    assert!(
        db.unconsumed_coordinator_extra_attempt(&chore.id, PR_A)
            .unwrap()
            .is_none()
    );
    assert!(db.list_reserved_coordinator_extra_attempts().unwrap().is_empty());
    assert!(
        db.consume_coordinator_extra_attempt_and_insert_remediation(
            &grant.id,
            extra_attempt_input(&product.id, &chore.id, "h2"),
            None,
        )
        .unwrap()
        .is_none(),
        "a consumed grant cannot be spent again"
    );
    assert!(db.has_granted_coordinator_extra_attempt(&chore.id, PR_A).unwrap());
}

#[test]
fn refundable_attempt_matches_only_the_head_it_pushed() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = new_chore(&db, &product.id, "refund");
    let other = new_chore(&db, &product.id, "other");
    let attempt = db
        .insert_ci_remediation(extra_attempt_input(&product.id, &chore.id, "h1"))
        .unwrap()
        .unwrap();
    assert!(
        db.find_refundable_ci_attempt_for_head(&chore.id, "h2")
            .unwrap()
            .is_none()
    );

    db.mark_ci_remediation_succeeded(&attempt.id, Some("h2"))
        .unwrap()
        .unwrap();

    let found = db
        .find_refundable_ci_attempt_for_head(&chore.id, "h2")
        .unwrap()
        .expect("the attempt that pushed h2 is refundable on h2");
    assert_eq!(found.id, attempt.id);
    assert!(
        db.find_refundable_ci_attempt_for_head(&chore.id, "h1")
            .unwrap()
            .is_none()
    );
    assert!(
        db.find_refundable_ci_attempt_for_head(&chore.id, "h3")
            .unwrap()
            .is_none()
    );
    assert!(db.find_refundable_ci_attempt_for_head(&chore.id, "").unwrap().is_none());
    assert!(
        db.find_refundable_ci_attempt_for_head(&other.id, "h2")
            .unwrap()
            .is_none()
    );
}
