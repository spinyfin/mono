//! Raise-time validation of the effects wired to a coordinator card's options.

use super::gatekeeper_routing_tests::load_task;
use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use boss_protocol::{
    ChoiceDisposition, GatekeeperResolution, GatekeeperTriggerKind, OperatorAnswer, OperatorAnswerType,
    OperatorChoiceOption, OperatorQuestion,
};

/// A PR whose review fix stalled while a merge-conflict fix queued behind it,
/// with the coordinator triaging the stalled review fix.
struct StalledReviewFix {
    db: WorkDb,
    root: String,
    review_fix: String,
    conflict_fix: String,
    binding: GatekeeperBinding,
}

fn revision(db: &WorkDb, root: &str, created_via: String) -> Task {
    let mut input = revision_input(root);
    input.created_via = Some(created_via);
    db.create_revision(input, &FakePrStateChecker::always(PrOpenState::Open))
        .unwrap()
}

fn execution(db: &WorkDb, task_id: &str) -> WorkExecution {
    db.list_executions(Some(task_id)).unwrap().remove(0)
}

fn sql(db: &WorkDb, statement: &str, id: &str) {
    db.connect().unwrap().execute(statement, [id]).unwrap();
}

fn stalled_review_fix() -> StalledReviewFix {
    let db = WorkDb::open(temp_db_path("card-effects")).unwrap();
    let product = make_revision_product(&db, "card-effects");
    let root = make_in_review_chore(&db, &product, "https://github.com/spinyfin/mono/pull/42");
    let review_fix = revision(&db, &root, format!("{CREATED_VIA_PR_REVIEW_PREFIX}{}", next_id("exec"))).id;
    let review_exec = execution(&db, &review_fix).id;
    sql(
        &db,
        "UPDATE work_executions SET status = 'running' WHERE id = ?1",
        &review_exec,
    );
    sql(&db, "UPDATE tasks SET status = 'active' WHERE id = ?1", &review_fix);
    let conflict_fix = revision(&db, &root, format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}test")).id;
    assert_eq!(execution(&db, &conflict_fix).status, ExecutionStatus::WaitingDependency);

    db.enqueue_gatekeeper_live_signal(&review_exec, GatekeeperTriggerKind::LiveBlocked, "stalled")
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&review_fix).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    sql(
        &db,
        "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
        &review_exec,
    );
    StalledReviewFix {
        db,
        root,
        review_fix,
        conflict_fix,
        binding: GatekeeperBinding {
            event_id: event.id,
            spawn_token: "session".into(),
        },
    }
}

fn card(first: OperatorChoiceOption) -> OperatorQuestion {
    let first_label = first.label.clone();
    OperatorQuestion {
        text: "Retire the stalled review fix on the pull request so the merge-conflict fix can start?".into(),
        explanation: format!(
            "Context:\nThe review fix stopped making progress and the merge-conflict fix is waiting behind it.\n\
             {first_label}:\nThe stalled attempt is retired and the merge-conflict fix starts.\n\
             Leave both stopped:\nNeither fix runs for now.\n\
             Recommendation:\nI recommend {first_label} because the conflict blocks the pull request."
        ),
        answer_type: OperatorAnswerType::multiple_choice(vec![first, OperatorChoiceOption::park("Leave both stopped")]),
    }
}

impl StalledReviewFix {
    fn raise(&self, question: &OperatorQuestion) -> Result<()> {
        self.db.resolve_gatekeeper_event(
            &self.binding,
            "Asking the owner",
            GatekeeperResolution::RaiseCard {
                on_item: self.review_fix.clone(),
                question: Box::new(question.clone()),
                complete_item_on_yes: false,
            },
        )?;
        Ok(())
    }

    fn refusal(&self, first: OperatorChoiceOption) -> String {
        let error = self.raise(&card(first)).unwrap_err().to_string();
        assert!(
            self.db.list_operator_questions(&self.review_fix).unwrap().is_empty(),
            "a refused card is never stored"
        );
        error
    }
}

#[test]
fn retiring_the_asking_revision_raises_and_starts_the_waiting_sibling() {
    let fx = stalled_review_fix();
    fx.raise(&card(OperatorChoiceOption::archive("Retire it and start the fix")))
        .unwrap();
    let open = fx.db.list_operator_questions(&fx.review_fix).unwrap();

    fx.db
        .answer_operator_question(
            &open[0].question.id,
            OperatorAnswer::MultipleChoice {
                value: "Retire it and start the fix".into(),
            },
        )
        .unwrap();

    assert_eq!(load_task(&fx.db, &fx.review_fix).status, TaskStatus::Archived);
    assert_eq!(execution(&fx.db, &fx.conflict_fix).status, ExecutionStatus::Ready);
    assert_eq!(load_task(&fx.db, &fx.root).status, TaskStatus::InReview);
}

#[test]
fn a_card_wiring_an_effect_the_answer_would_refuse_is_rejected_when_raised() {
    let fx = stalled_review_fix();

    let own = fx.refusal(OperatorChoiceOption::archive_revision("Retire it", &fx.review_fix));
    assert!(own.contains("use archive to retire it"), "{own}");
    let elsewhere = fx.refusal(OperatorChoiceOption::archive_revision("Retire it", &fx.root));
    assert!(elsewhere.contains("is not a revision"), "{elsewhere}");
    let reserved = fx.refusal(OperatorChoiceOption::new("Retire it", ChoiceDisposition::ForceMerge));
    assert!(reserved.contains("reserved for engine-built cards"), "{reserved}");

    let live = execution(&fx.db, &fx.conflict_fix).id;
    sql(
        &fx.db,
        "UPDATE work_executions SET status = 'running' WHERE id = ?1",
        &live,
    );
    let busy = fx.refusal(OperatorChoiceOption::archive_revision("Retire it", &fx.conflict_fix));
    assert!(busy.contains("running or queued execution"), "{busy}");

    // The refused event stays open, so a corrected card goes through.
    fx.raise(&card(OperatorChoiceOption::archive("Retire it"))).unwrap();
}

#[test]
fn switching_the_guard_off_restores_unchecked_raising() {
    let fx = stalled_review_fix();
    fx.db.set_gatekeeper_card_effect_guard(false).unwrap();
    fx.raise(&card(OperatorChoiceOption::archive_revision(
        "Retire it",
        &fx.review_fix,
    )))
    .unwrap();
}

#[test]
fn a_worker_card_cannot_archive_its_own_revision() {
    let fx = stalled_review_fix();
    let asking = load_task(&fx.db, &fx.review_fix);
    let question = card(OperatorChoiceOption::archive_revision("Retire it", &fx.review_fix));
    let check = || {
        let conn = fx.db.connect().unwrap();
        crate::operator_disposition::validate_question_targets(&conn, Some(&asking), &question).unwrap()
    };

    assert!(check().unwrap_err().contains("use archive to retire it"));
    fx.db.set_gatekeeper_card_effect_guard(false).unwrap();
    check().unwrap();
}
