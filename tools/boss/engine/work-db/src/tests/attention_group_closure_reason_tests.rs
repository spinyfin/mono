//! Attention-group auto-close behaviour driven by member states.
//!
//! Exercises the public `WorkDb` attention API (create, answer, skip,
//! dismiss, withdraw, submit) and asserts the observable group `state` and
//! `dismissed_reason` that result from each mix of member resolutions.
//!
//! The `all_members_merged` reason is not covered here: no public `WorkDb`
//! path sets a member's `answer_state` to `merged` yet
//! (`insert_attention_merge` only appends to the provenance ledger), so the
//! state is unreachable without writing SQL directly.

use super::*;

/// Build a product with one project and one task; return the project and
/// task ids alongside the database.
fn fixture() -> (WorkDb, String, String) {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("attention-closure-reasons")).unwrap();
    let product = create_test_product(&db);
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Attention closure")
                .goal("goal")
                .build(),
        )
        .unwrap();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Design")
                .build(),
        )
        .unwrap();
    (db, project.id, task.id)
}

fn question(project_id: &str, task_id: &str, doc_path: &str, prompt: &str) -> CreateAttentionInput {
    CreateAttentionInput::builder()
        .kind("question")
        .association_project_id(project_id)
        .source_kind("design_doc")
        .source_task_id(task_id)
        .source_doc_path(doc_path)
        .question_type("prompt")
        .prompt_text(prompt)
        .build()
}

/// Two members of the same question group.
fn two_questions(db: &WorkDb, project_id: &str, task_id: &str, doc_path: &str) -> (Attention, Attention) {
    let (a1, g1) = db
        .create_attention(question(project_id, task_id, doc_path, "Q1"))
        .unwrap();
    let (a2, g2) = db
        .create_attention(question(project_id, task_id, doc_path, "Q2"))
        .unwrap();
    assert_eq!(g1.id, g2.id, "both questions must share one group");
    assert_eq!(g2.state, "open");
    (a1, a2)
}

fn ready_for_submission(db: &WorkDb, group_id: &str) -> bool {
    db.resolved_question_group_ids()
        .unwrap()
        .iter()
        .any(|id| id == group_id)
}

#[test]
fn dismissing_every_member_closes_group_with_all_members_dismissed() {
    let (db, project_id, task_id) = fixture();
    let (a1, a2) = two_questions(&db, &project_id, &task_id, "docs/dismissed.md");

    let partial = db.dismiss_attention(&a1.id, None).unwrap();
    assert_eq!(partial.state, "partially_answered");
    assert!(partial.dismissed_reason.is_none());

    // The second dismissal goes through the answer path's dismiss flag so
    // both member-dismiss entry points are covered.
    let closed = db.answer_attention(&a2.id, None, false, true).unwrap();
    assert_eq!(closed.state, "dismissed");
    assert!(closed.dismissed_at.is_some());
    assert_eq!(
        closed.dismissed_reason.as_deref(),
        Some(attentions::lifecycle::REASON_ALL_MEMBERS_DISMISSED)
    );
    assert_eq!(db.get_attention_group(&closed.id).unwrap().state, "dismissed");
    assert!(!ready_for_submission(&db, &closed.id));
}

#[test]
fn all_skipped_group_stays_open_and_actionable() {
    let (db, project_id, task_id) = fixture();
    let (a1, a2) = two_questions(&db, &project_id, &task_id, "docs/skipped.md");

    db.answer_attention(&a1.id, None, true, false).unwrap();
    let all_skipped = db.answer_attention(&a2.id, None, true, false).unwrap();
    assert_eq!(
        all_skipped.state, "partially_answered",
        "a purely skipped group must not auto-close"
    );
    assert!(all_skipped.dismissed_at.is_none());
    assert!(all_skipped.dismissed_reason.is_none());
    assert!(
        !ready_for_submission(&db, &all_skipped.id),
        "a group with no answers has nothing to submit"
    );

    // Still actionable: a skipped member can be answered afterwards, which
    // makes the group ready for submission rather than closing it.
    let answered = db
        .answer_attention(&a1.id, Some("decided after all".to_owned()), false, false)
        .unwrap();
    assert_eq!(answered.state, "partially_answered");
    assert!(answered.dismissed_reason.is_none());
    assert!(ready_for_submission(&db, &answered.id));
}

#[test]
fn answered_member_with_withdrawn_and_dismissed_is_not_auto_dismissed() {
    let (db, project_id, task_id) = fixture();
    set_task_pr_for_closure(&db, &task_id, "https://github.com/spinyfin/mono/pull/44");
    let (answered, withdrawn) = two_questions(&db, &project_id, &task_id, "docs/answered-mix.md");
    let (dismissed, _) = db
        .create_attention(question(&project_id, &task_id, "docs/answered-mix.md", "Q3"))
        .unwrap();

    // Answer first so the closing transitions are the withdraw and dismiss:
    // the last resolution must not auto-dismiss the unconsumed answer.
    db.answer_attention(&answered.id, Some("keep it".to_owned()), false, false)
        .unwrap();
    db.withdraw_attention(&withdrawn.id, None).unwrap();
    let group = db.dismiss_attention(&dismissed.id, None).unwrap();
    assert_eq!(group.state, "partially_answered");
    assert!(group.dismissed_at.is_none());
    assert!(group.dismissed_reason.is_none());
    assert!(ready_for_submission(&db, &group.id));

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .submit_resolved_question_groups(&checker)
        .unwrap()
        .pop()
        .expect("the answered group must be submitted")
        .unwrap();
    assert_eq!(actioned.group.id, group.id);
    assert_eq!(actioned.group.state, "actioned");
    assert!(actioned.group.dismissed_reason.is_none());
}

#[test]
fn skipped_and_dismissed_mix_closes_with_all_members_resolved() {
    let (db, project_id, task_id) = fixture();
    let (skipped, dismissed) = two_questions(&db, &project_id, &task_id, "docs/skip-dismiss.md");

    let partial = db.answer_attention(&skipped.id, None, true, false).unwrap();
    assert_eq!(partial.state, "partially_answered");

    let closed = db.dismiss_attention(&dismissed.id, None).unwrap();
    assert_eq!(closed.state, "dismissed");
    assert!(closed.dismissed_at.is_some());
    assert_eq!(
        closed.dismissed_reason.as_deref(),
        Some(attentions::lifecycle::REASON_ALL_MEMBERS_RESOLVED)
    );
    assert!(!ready_for_submission(&db, &closed.id));
}

/// Stamp the source task as in review with an open PR, so submitting a
/// question group can produce a revision.
fn set_task_pr_for_closure(db: &WorkDb, task_id: &str, pr_url: &str) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
        rusqlite::params![task_id, pr_url],
    )
    .unwrap();
}
