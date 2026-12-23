use super::*;
use crate::GhPrStateChecker;
use crate::origin_gaps::{BlockerKind, OriginGapIntake, OriginGapIntakeOutcome};
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use boss_protocol::{
    LAST_STATUS_ACTOR_ENGINE, OperatorQuestionStatus, ProposalKind, RunDoneOutcome, RunDoneProposalPayload, TaskStatus,
    WorkerFailureBasis,
};

const BRIEF: &str = "Fix this review finding.\n\n### [medium] A doc-only link remains after the PR gains code\n**Finding id:** `C4`\n\nWithdraw the link when a later revision adds code.\n";

const ASKED: &str = "Add persisted provenance for doc-only pointers so they can be withdrawn?";

/// The question the doc-link run asked before it stopped.
fn doc_link_question() -> OperatorQuestion {
    OperatorQuestion {
        text: ASKED.into(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nA doc-only PR gets a doc link. If a later revision adds code, the link stays. Withdrawing it safely needs a stored record of where the link came from, which means a new column and a migration.\nYes:\nAdd the stored provenance and withdraw the link when code appears.\nNo:\nShip without it; a stale doc link can remain after a revision adds code.\nRecommendation:\nNo, the stale link is rare and low impact, and the schema cost is real.".into(),
    }
}

struct Run {
    _dir: tempfile::TempDir,
    db: WorkDb,
    item: String,
    execution: String,
}

impl Run {
    fn new() -> Self {
        let (dir, db) = open_db();
        let product = create_test_product(&db);
        let item = create_test_chore(&db, product.id, "Withdraw stale doc links").id;
        db.update_work_item(&item, WorkItemPatch::builder().description(BRIEF).build())
            .unwrap();
        let execution = create_ready_chore_execution(&db, item.clone()).id;
        db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
            .unwrap();
        Self {
            _dir: dir,
            db,
            item,
            execution,
        }
    }

    /// Record the blocked owner decision, returning its question's id.
    fn ask(&self) -> String {
        let intake = OriginGapIntake::builder()
            .source_key("doc-link-provenance")
            .origin_task_id(self.item.as_str())
            .execution_id(self.execution.as_str())
            .review_finding_id("C4")
            .blocker_kind(BlockerKind::OwnerDecision)
            .summary("Withdraw doc-only links when code appears")
            .reason("Needs a stored record of where the link came from")
            .unblock_condition("The owner decides")
            .question(doc_link_question())
            .build();
        match self.db.record_origin_gap(&intake).unwrap() {
            OriginGapIntakeOutcome::Recorded(gap) => gap.question_id.expect("the question opens"),
            other => panic!("expected a new gap, got {other:?}"),
        }
    }

    fn stop(&self, temporary_failure: bool) {
        let mut payload = serde_json::to_value(RunDoneProposalPayload {
            outcome: RunDoneOutcome::Blocked,
            summary: "Storing where links came from needs an owner decision".into(),
            question: None,
            queue_ci_evidence: None,
            superseded_by: None,
        })
        .unwrap();
        if temporary_failure {
            payload[boss_protocol::RUN_DONE_TEMPORARY_FAILURE_KEY] = true.into();
        }
        self.db
            .submit_worker_proposal(crate::SubmitWorkerProposalInput {
                execution_id: &self.execution,
                work_item_id: &self.item,
                kind: ProposalKind::RunDone,
                payload_json: &payload.to_string(),
                idempotency_key: &self.execution,
            })
            .unwrap()
            .unwrap();
        self.db
            .record_worker_failure_with_gatekeeper(
                &self.execution,
                "worker declared it could not complete",
                WorkerFailureBasis::DeclaredBlocked,
                false,
            )
            .unwrap()
            .unwrap();
    }

    fn task(&self) -> Task {
        query_task(&self.db.connect().unwrap(), &self.item).unwrap().unwrap()
    }

    /// Ids of every question the owner can still see on the item.
    fn open_cards(&self) -> Vec<String> {
        self.db
            .list_operator_questions(&self.item)
            .unwrap()
            .into_iter()
            .filter(|record| record.status == OperatorQuestionStatus::Open)
            .map(|record| record.question.id)
            .collect()
    }

    /// The one card on the item.
    fn card(&self) -> OperatorQuestionView {
        let card = self.task().operator_question.expect("a card");
        assert_eq!(
            self.open_cards(),
            std::slice::from_ref(&card.id),
            "one decision, one card"
        );
        card
    }

    fn queued(&self) -> usize {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM work_executions
                 WHERE work_item_id = ?1 AND status IN ('ready', 'queued', 'waiting_dependency')",
                [&self.item],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn answer_as(&self, id: &str, answer: OperatorAnswer, actor: &str) -> Result<()> {
        self.db
            .answer_operator_question_from(id, answer, &GhPrStateChecker, actor, None, false)?;
        Ok(())
    }

    fn press(&self, id: &str, button: &str) {
        self.answer_as(id, choice(button), LAST_STATUS_ACTOR_HUMAN).unwrap();
    }

    fn gap(&self) -> OriginGap {
        self.db.origin_gaps_for_origin(&self.item).unwrap().remove(0)
    }
}

fn choice(value: &str) -> OperatorAnswer {
    OperatorAnswer::MultipleChoice { value: value.into() }
}

fn buttons(card: &OperatorQuestionView) -> Vec<&str> {
    match &card.answer_type {
        OperatorAnswerType::MultipleChoice { choices, .. } => choices.iter().map(String::as_str).collect(),
        other => panic!("expected buttons, got {other:?}"),
    }
}

#[test]
fn a_stop_after_a_question_raises_one_card_that_says_what_each_answer_does() {
    let run = Run::new();
    let asked = run.ask();
    run.stop(false);

    let card = run.card();
    assert_ne!(card.id, asked);
    assert_eq!(card.text, ASKED);
    assert_eq!(buttons(&card), [boss_stop_card::FIX_IT, boss_stop_card::LEAVE_IT]);
    let added = card
        .answer_type
        .choice_option(boss_stop_card::FIX_IT)
        .unwrap()
        .addendum
        .clone()
        .expect("the change is prepared with the card");
    assert!(card.explanation.contains(&added), "{}", card.explanation);
    assert_eq!(run.task().description.matches(&added).count(), 0, "nothing applied yet");
}

#[test]
fn fix_it_adds_the_stated_scope_and_queues_the_run() {
    let run = Run::new();
    run.ask();
    run.stop(false);
    let card = run.card();
    let added = card
        .answer_type
        .choice_option(boss_stop_card::FIX_IT)
        .unwrap()
        .addendum
        .clone()
        .unwrap();

    run.press(&card.id, boss_stop_card::FIX_IT);

    let task = run.task();
    assert!(task.description.contains(&added), "{}", task.description);
    assert!(task.operator_question.is_none());
    assert!(run.open_cards().is_empty());
    assert_eq!(run.queued(), 1);
    assert_eq!(run.gap().state, "answered");
}

#[test]
fn leave_it_declines_the_finding_and_archives_the_item() {
    let run = Run::new();
    run.ask();
    run.db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_finding_dispositions
             (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence,
              triggered_confirmation, created_at, updated_at)
             VALUES ('disposition', 'review', ?1, 'C4', 'medium', 'deferred', '', 0, '1', '1')",
            [&run.item],
        )
        .unwrap();
    run.stop(false);

    run.press(&run.card().id, boss_stop_card::LEAVE_IT);

    let task = run.task();
    assert_eq!(task.status, TaskStatus::Archived);
    assert!(
        task.description
            .contains("Review finding `C4` was declined by the owner"),
        "{}",
        task.description
    );
    assert!(run.open_cards().is_empty());
    assert_eq!(run.queued(), 0);
    assert_eq!(run.gap().state, "answered");
    let owner_answer: Option<String> = run
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT owner_answer FROM pr_review_finding_dispositions WHERE id = 'disposition'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        owner_answer.as_deref(),
        Some(crate::finding_confirmation::ANSWER_CONFIRMED)
    );
}

#[test]
fn an_answer_given_before_the_stop_is_carried_out_without_a_second_card() {
    let run = Run::new();
    let asked = run.ask();
    run.db
        .answer_operator_question(&asked, OperatorAnswer::YesNo { value: true })
        .unwrap();

    run.stop(false);

    assert!(run.open_cards().is_empty());
    assert!(run.task().operator_question.is_none());
    assert_eq!(run.queued(), 1);
}

#[test]
fn a_stop_with_no_question_takes_a_typed_answer_into_the_brief() {
    let run = Run::new();
    run.stop(false);
    let card = run.card();
    assert_eq!(card.text, boss_stop_card::OPEN_HEADLINE);
    assert_eq!(buttons(&card), [boss_stop_card::SEND_ANSWER, boss_stop_card::PARK]);
    assert!(card.answer_type.accepts_typed_reply());

    let reply = "Keep the link and only add a note to the PR.";
    run.answer_as(
        &card.id,
        OperatorAnswer::Text { value: reply.into() },
        LAST_STATUS_ACTOR_HUMAN,
    )
    .unwrap();

    assert!(run.task().description.contains(reply), "{}", run.task().description);
    assert!(run.open_cards().is_empty());
    assert_eq!(run.queued(), 1);
}

#[test]
fn a_temporary_failure_offers_a_rerun_that_keeps_the_brief() {
    let run = Run::new();
    run.stop(true);
    let card = run.card();
    assert_eq!(buttons(&card), [boss_stop_card::RERUN, boss_stop_card::PARK]);

    run.press(&card.id, boss_stop_card::RERUN);

    assert_eq!(run.task().description, BRIEF);
    assert_eq!(run.queued(), 1);
}

#[test]
fn the_owner_can_park_from_the_command_line_but_the_engine_cannot() {
    let run = Run::new();
    run.stop(false);
    let card = run.card();

    let error = run
        .answer_as(&card.id, choice(boss_stop_card::PARK), LAST_STATUS_ACTOR_ENGINE)
        .unwrap_err();
    assert!(
        error.to_string().contains("coordinator resolution actions"),
        "{error:#}"
    );

    // `boss task answer` from a coordinator session answers as `boss`.
    run.answer_as(&card.id, choice(boss_stop_card::PARK), LAST_STATUS_ACTOR_BOSS)
        .unwrap();
    assert!(run.db.is_parked(&run.item).unwrap());
    assert_eq!(run.queued(), 0);
}

#[test]
fn an_old_pair_of_cards_is_rebuilt_into_one() {
    let run = Run::new();
    run.db.set_metadata(FLAG_KEY, "false").unwrap();
    run.ask();
    run.stop(false);
    assert_eq!(run.open_cards().len(), 2, "the old behaviour stacks two cards");

    run.db.set_metadata(FLAG_KEY, "true").unwrap();
    run.db.reconcile_declared_incomplete_decisions(false).unwrap();

    let card = run.card();
    assert_eq!(card.text, ASKED);
    assert_eq!(buttons(&card), [boss_stop_card::FIX_IT, boss_stop_card::LEAVE_IT]);
}

#[test]
fn an_old_card_with_no_question_to_pair_stays_answerable() {
    let run = Run::new();
    run.db.set_metadata(FLAG_KEY, "false").unwrap();
    run.stop(false);
    let old = run.card();
    run.db.set_metadata(FLAG_KEY, "true").unwrap();
    run.db.reconcile_declared_incomplete_decisions(false).unwrap();

    let card = run.card();
    assert_eq!(card.id, old.id);
    assert_eq!(buttons(&card), buttons(&old));
    run.press(&card.id, LEGACY_EDIT_CHOICE);
}
