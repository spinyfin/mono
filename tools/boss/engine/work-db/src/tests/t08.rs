//! Attention store tests (design: `tools/boss/docs/designs/attentions.md`).
//! Covers grouping-key reconciliation, the generation bump, the member
//! answer_state machine + partial-answer group state, and dismissal.

use super::*;

/// Build a product with one project and one task; return their ids.
fn fixture() -> (WorkDb, String, String, String) {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("attentions")).unwrap();
    let product = create_test_product(&db);
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Attentions")
                .goal("goal")
                .build(),
        )
        .unwrap();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Engine core")
                .build(),
        )
        .unwrap();
    (db, product.id, project.id, task.id)
}

fn question(project_id: &str, doc_path: &str, prompt: &str) -> CreateAttentionInput {
    CreateAttentionInput::builder()
        .kind("question")
        .association_project_id(project_id)
        .source_kind("design_doc")
        .source_doc_path(doc_path)
        .question_type("prompt")
        .prompt_text(prompt)
        .build()
}

fn followup(task_id: &str, name: &str) -> CreateAttentionInput {
    CreateAttentionInput::builder()
        .kind("followup")
        .association_task_id(task_id)
        .source_kind("task_transcript")
        .source_task_id(task_id)
        .proposed_name(name)
        .proposed_description("do the thing")
        .build()
}

#[test]
fn group_listing_batches_members_in_two_selects_regardless_of_group_count() {
    thread_local! {
        static SELECTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    let (db, product, project, _) = fixture();
    let reader = db.reader().unwrap();
    let mut seeded = 0;
    for count in [1, 12, 64] {
        for index in seeded..count {
            for prompt in ["first", "second"] {
                db.create_attention(question(&project, &format!("docs/{index}.md"), prompt))
                    .unwrap();
            }
        }
        seeded = count;
        reader.connect().unwrap().trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|event| {
                if let rusqlite::trace::TraceEvent::Stmt(_, sql) = event
                    && sql.trim_start().starts_with("SELECT")
                {
                    SELECTS.with(|count| count.set(count.get() + 1));
                }
            }),
        );
        SELECTS.with(|count| count.set(0));
        let (groups, members) = reader
            .list_attention_groups_with_members(&product, None, None, None, None)
            .unwrap();
        assert_eq!(SELECTS.with(std::cell::Cell::get), 2);
        reader
            .connect()
            .unwrap()
            .trace_v2(rusqlite::trace::TraceEventCodes::empty(), None);
        assert_eq!(groups.len(), count);
        assert_eq!(members.len(), count * 2);
        for group in groups {
            let actual: Vec<_> = members.iter().filter(|member| member.group_id == group.id).collect();
            assert_eq!(
                actual.iter().map(|member| member.ordinal).collect::<Vec<_>>(),
                vec![1, 2]
            );
        }
    }
    let (groups, members) = reader
        .list_attention_groups_with_members(&product, None, None, Some("followup"), None)
        .unwrap();
    assert!(groups.is_empty());
    assert!(members.is_empty());
}

#[test]
fn create_question_assigns_group_short_id_and_grouping_key() {
    let (db, product_id, project_id, _task) = fixture();
    let (attention, group) = db
        .create_attention(question(&project_id, "docs/x.md", "one table or two?"))
        .unwrap();

    assert_eq!(group.kind, "question");
    assert_eq!(group.state, "open");
    assert_eq!(group.product_id, product_id);
    assert_eq!(group.generation, 0);
    assert_eq!(group.short_id, Some(1));
    assert_eq!(group.grouping_key, format!("question|{project_id}|doc:docs/x.md"));
    assert_eq!(group.association_project_id.as_deref(), Some(project_id.as_str()));
    assert!(group.association_task_id.is_none());

    assert_eq!(attention.group_id, group.id);
    assert_eq!(attention.ordinal, 1);
    assert_eq!(attention.answer_state, "open");
    assert_eq!(attention.question_type.as_deref(), Some("prompt"));
    assert_eq!(attention.confidence_source, "structured");
}

#[test]
fn same_grouping_key_reconciles_into_one_group() {
    let (db, _product, project_id, _task) = fixture();
    let (_a1, g1) = db.create_attention(question(&project_id, "docs/x.md", "Q1")).unwrap();
    let (a2, g2) = db.create_attention(question(&project_id, "docs/x.md", "Q2")).unwrap();

    assert_eq!(g1.id, g2.id, "same key must reconcile into one group");
    assert_eq!(a2.ordinal, 2);
    let members = db.list_attentions_for_group(&g1.id).unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(members[0].ordinal, 1);
    assert_eq!(members[1].ordinal, 2);
}

#[test]
fn different_doc_paths_make_separate_groups() {
    let (db, _product, project_id, _task) = fixture();
    let (_a, g1) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    let (_b, g2) = db.create_attention(question(&project_id, "docs/y.md", "Q")).unwrap();
    assert_ne!(g1.id, g2.id);
    assert_eq!(g1.short_id, Some(1));
    assert_eq!(g2.short_id, Some(2), "short ids are dense per product");
}

#[test]
fn followup_grouping_key_is_task_scoped() {
    let (db, _product, _project, task_id) = fixture();
    let (_a, g) = db.create_attention(followup(&task_id, "extract helper")).unwrap();
    assert_eq!(g.kind, "followup");
    assert_eq!(g.grouping_key, format!("followup|{task_id}"));
    assert_eq!(g.association_task_id.as_deref(), Some(task_id.as_str()));
    assert!(g.association_project_id.is_none());
}

#[test]
fn answering_one_member_moves_group_to_partially_answered() {
    let (db, _product, project_id, _task) = fixture();
    let (a1, _) = db.create_attention(question(&project_id, "docs/x.md", "Q1")).unwrap();
    let (_a2, _) = db.create_attention(question(&project_id, "docs/x.md", "Q2")).unwrap();

    let group = db
        .answer_attention(&a1.id, Some("because".to_owned()), false, false)
        .unwrap();
    assert_eq!(group.state, "partially_answered");

    let members = db.list_attentions_for_group(&group.id).unwrap();
    let answered = members.iter().find(|m| m.id == a1.id).unwrap();
    assert_eq!(answered.answer_state, "answered");
    assert_eq!(answered.answer.as_deref(), Some("because"));
    assert!(answered.answered_at.is_some());
    let other = members.iter().find(|m| m.id != a1.id).unwrap();
    assert_eq!(other.answer_state, "open");
}

#[test]
fn answering_a_question_without_a_value_is_rejected() {
    let (db, _product, project_id, _task) = fixture();
    let (a, _) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    let err = db.answer_attention(&a.id, None, false, false).unwrap_err();
    assert!(
        err.to_string().contains("requires an answer value"),
        "unexpected error: {err}"
    );
}

#[test]
fn accepting_a_followup_needs_no_answer_value() {
    let (db, _product, _project, task_id) = fixture();
    let (a, _) = db.create_attention(followup(&task_id, "do it")).unwrap();
    let group = db.answer_attention(&a.id, None, false, false).unwrap();
    assert_eq!(group.state, "partially_answered");
    let members = db.list_attentions_for_group(&group.id).unwrap();
    assert_eq!(members[0].answer_state, "answered");
}

#[test]
fn skip_marks_member_skipped_and_clears_answer() {
    let (db, _product, project_id, _task) = fixture();
    let (a, _) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    // Answer, then skip — skipping must clear the captured answer.
    db.answer_attention(&a.id, Some("maybe".to_owned()), false, false)
        .unwrap();
    let group = db.answer_attention(&a.id, None, true, false).unwrap();
    let member = &db.list_attentions_for_group(&group.id).unwrap()[0];
    assert_eq!(member.answer_state, "skipped");
    assert!(member.answer.is_none());
    assert!(member.answered_at.is_none());
}

#[test]
fn dismiss_member_via_dismiss_attention() {
    let (db, _product, project_id, _task) = fixture();
    let (a1, _) = db.create_attention(question(&project_id, "docs/x.md", "Q1")).unwrap();
    let (a2, _) = db.create_attention(question(&project_id, "docs/x.md", "Q2")).unwrap();

    // Dismissing one of two members leaves the group partially_answered.
    let group = db.dismiss_attention(&a1.id, Some("noise".to_owned())).unwrap();
    assert_eq!(group.state, "partially_answered");
    let members = db.list_attentions_for_group(&group.id).unwrap();
    assert_eq!(
        members.iter().find(|m| m.id == a1.id).unwrap().answer_state,
        "dismissed"
    );
    assert_eq!(members.iter().find(|m| m.id == a2.id).unwrap().answer_state, "open");

    // Dismissing the remaining open member closes the group automatically.
    let closed = db.dismiss_attention(&a2.id, Some("noise".to_owned())).unwrap();
    assert_eq!(closed.state, "dismissed");
    assert!(closed.dismissed_at.is_some());
    assert_eq!(closed.dismissed_reason.as_deref(), Some("noise"));
}

#[test]
fn dismiss_group_is_terminal_and_idempotent() {
    let (db, _product, project_id, _task) = fixture();
    let (_a, g) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    let dismissed = db.dismiss_attention(&g.id, None).unwrap();
    assert_eq!(dismissed.state, "dismissed");
    assert!(dismissed.dismissed_at.is_some());
    // Idempotent second dismiss.
    let again = db.dismiss_attention(&g.id, None).unwrap();
    assert_eq!(again.state, "dismissed");
}

#[test]
fn reconcile_bumps_generation_past_a_dismissed_group() {
    let (db, _product, project_id, _task) = fixture();
    let (_a, g0) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    db.dismiss_attention(&g0.id, None).unwrap();

    // Same key again — must NOT reopen the dismissed group; a new generation.
    let (_b, g1) = db
        .create_attention(question(&project_id, "docs/x.md", "Q again"))
        .unwrap();
    assert_ne!(g1.id, g0.id);
    assert_eq!(g1.generation, 1);
    assert_eq!(g1.grouping_key, g0.grouping_key);
    assert_eq!(g1.state, "open");
}

#[test]
fn members_cannot_join_a_terminal_group_by_explicit_id() {
    let (db, _product, project_id, _task) = fixture();
    let (_a, g) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    db.dismiss_attention(&g.id, None).unwrap();

    let mut input = question(&project_id, "docs/x.md", "late");
    input.group_id = Some(g.id.clone());
    let err = db.create_attention(input).unwrap_err();
    assert!(err.to_string().contains("terminal"), "unexpected error: {err}");
}

#[test]
fn answering_a_member_of_a_dismissed_group_is_rejected() {
    let (db, _product, project_id, _task) = fixture();
    let (a, g) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    db.dismiss_attention(&g.id, None).unwrap();
    let err = db
        .answer_attention(&a.id, Some("x".to_owned()), false, false)
        .unwrap_err();
    assert!(err.to_string().contains("terminal"), "unexpected error: {err}");
}

#[test]
fn adding_a_member_after_a_partial_answer_keeps_partially_answered() {
    let (db, _product, project_id, _task) = fixture();
    let (a1, _) = db.create_attention(question(&project_id, "docs/x.md", "Q1")).unwrap();
    db.answer_attention(&a1.id, Some("yes".to_owned()), false, false)
        .unwrap();
    // A fresh open member must not regress the group back to `open`.
    let (_a2, group) = db.create_attention(question(&project_id, "docs/x.md", "Q2")).unwrap();
    assert_eq!(group.state, "partially_answered");
}

#[test]
fn list_applies_kind_and_state_filters() {
    let (db, product_id, project_id, task_id) = fixture();
    let (_q, qg) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    let (_f, _fg) = db.create_attention(followup(&task_id, "do it")).unwrap();

    // Default (no state): both open groups are actionable.
    let all = db.list_attention_groups(&product_id, None, None, None, None).unwrap();
    assert_eq!(all.len(), 2);

    // Kind filter.
    let questions = db
        .list_attention_groups(&product_id, None, None, Some("question"), None)
        .unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].kind, "question");

    // Association filter.
    let by_task = db
        .list_attention_groups(&product_id, None, Some(&task_id), None, None)
        .unwrap();
    assert_eq!(by_task.len(), 1);
    assert_eq!(by_task[0].kind, "followup");

    // Dismiss the question group: default list drops it, explicit state finds it.
    db.dismiss_attention(&qg.id, None).unwrap();
    let default_now = db.list_attention_groups(&product_id, None, None, None, None).unwrap();
    assert_eq!(default_now.len(), 1, "dismissed groups drop from the default list");
    let dismissed = db
        .list_attention_groups(&product_id, None, None, None, Some("dismissed"))
        .unwrap();
    assert_eq!(dismissed.len(), 1);
    assert_eq!(dismissed[0].id, qg.id);
}

#[test]
fn get_attention_group_resolves_short_id() {
    let (db, _product, project_id, _task) = fixture();
    let (_a, g) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    let by_short = db.get_attention_group("A1").unwrap();
    assert_eq!(by_short.id, g.id);
    let by_id = db.get_attention_group(&g.id).unwrap();
    assert_eq!(by_id.id, g.id);
}

#[test]
fn explicit_group_key_override_groups_unrelated_attentions() {
    let (db, _product, project_id, _task) = fixture();
    let mut first = question(&project_id, "docs/a.md", "Q1");
    first.group_key = Some("custom|key".to_owned());
    let (_a, g1) = db.create_attention(first).unwrap();

    // A different doc path would normally make a new group, but the explicit
    // key wins and reconciles into the same group.
    let mut second = question(&project_id, "docs/b.md", "Q2");
    second.group_key = Some("custom|key".to_owned());
    let (_b, g2) = db.create_attention(second).unwrap();
    assert_eq!(g1.id, g2.id);
}

#[test]
fn multiple_choice_question_requires_choice_options() {
    let (db, _product, project_id, _task) = fixture();
    let mut input = question(&project_id, "docs/x.md", "pick one");
    input.question_type = Some("multiple_choice".to_owned());
    let err = db.create_attention(input).unwrap_err();
    assert!(err.to_string().contains("choice_options"), "unexpected error: {err}");
}

#[test]
fn rejecting_mismatched_kind_on_explicit_group() {
    let (db, _product, project_id, task_id) = fixture();
    let (_q, qg) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    // Try to add a followup to a question group.
    let mut input = followup(&task_id, "nope");
    input.group_id = Some(qg.id.clone());
    let err = db.create_attention(input).unwrap_err();
    assert!(
        err.to_string().contains("does not match group"),
        "unexpected error: {err}"
    );
}

// ── ActionAttentionGroup (task 3) ─────────────────────────────────────────

/// A question whose group records `source_task_id` (the originating design
/// task), so the action path can target that task's PR.
fn question_from_task(project_id: &str, source_task_id: &str, doc_path: &str, prompt: &str) -> CreateAttentionInput {
    CreateAttentionInput::builder()
        .kind("question")
        .association_project_id(project_id)
        .source_kind("design_doc")
        .source_task_id(source_task_id)
        .source_doc_path(doc_path)
        .question_type("prompt")
        .prompt_text(prompt)
        .build()
}

/// Stamp a task's PR url + status to simulate "doc in review".
fn set_task_pr(db: &WorkDb, task_id: &str, pr_url: &str, status: &str) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = ?2, pr_url = ?3 WHERE id = ?1",
        rusqlite::params![task_id, status, pr_url],
    )
    .unwrap();
}

fn read_task(db: &WorkDb, id: &str) -> Task {
    let conn = db.connect().unwrap();
    query_task(&conn, id).unwrap().unwrap()
}

#[test]
fn action_question_with_open_pr_creates_revision() {
    let (db, _product, project_id, task_id) = fixture();
    set_task_pr(&db, &task_id, "https://github.com/spinyfin/mono/pull/42", "in_review");
    let (a, _g) = db
        .create_attention(question_from_task(
            &project_id,
            &task_id,
            "docs/x.md",
            "one table or two?",
        ))
        .unwrap();
    let g = db
        .answer_attention(&a.id, Some("two tables".to_owned()), false, false)
        .unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();

    assert_eq!(actioned.group.state, "actioned");
    assert_eq!(actioned.group.produced_artifact_kind.as_deref(), Some("revision"));
    assert!(actioned.group.actioned_at.is_some());
    assert_eq!(actioned.produced_work_item_ids.len(), 1);

    let revision = read_task(&db, &actioned.produced_work_item_ids[0]);
    assert_eq!(revision.kind, TaskKind::Revision);
    assert_eq!(revision.parent_task_id.as_deref(), Some(task_id.as_str()));
    assert_eq!(revision.created_via, "attention");
    assert!(
        revision.description.contains("two tables"),
        "revision should carry the Q&A brief: {}",
        revision.description
    );
    // The produced ref links back to the revision.
    assert!(
        actioned
            .group
            .produced_artifact_ref
            .as_deref()
            .unwrap()
            .contains(&revision.id),
        "ref should reference the revision id"
    );
}

#[test]
fn action_question_with_merged_doc_inherits_current_source_project() {
    let (db, product, project_id, task_id) = fixture();
    set_task_pr(&db, &task_id, "https://github.com/spinyfin/mono/pull/7", "in_review");
    let (a, _g) = db
        .create_attention(question_from_task(
            &project_id,
            &task_id,
            "docs/x.md",
            "gate behind a flag?",
        ))
        .unwrap();
    let g = db
        .answer_attention(&a.id, Some("yes, flag it".to_owned()), false, false)
        .unwrap();

    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product)
                .name("Current source project")
                .no_design_task(true)
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &task_id,
        WorkItemPatch {
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let project_id = project.id;

    // The live PR probe reports Merged, so the revision gate refuses and the
    // action falls back to a fresh design task.
    let checker = FakePrStateChecker::always(PrOpenState::Merged);
    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();

    assert_eq!(actioned.group.state, "actioned");
    assert_eq!(actioned.group.produced_artifact_kind.as_deref(), Some("design_task"));
    assert_eq!(actioned.produced_work_item_ids.len(), 1);

    let design = read_task(&db, &actioned.produced_work_item_ids[0]);
    assert_eq!(design.kind, TaskKind::Design);
    assert_eq!(design.project_id.as_deref(), Some(project_id.as_str()));
    assert_eq!(design.created_via, "attention");
    assert!(
        design.description.contains("yes, flag it") && design.description.contains("docs/x.md"),
        "design task should carry the Q&A brief: {}",
        design.description
    );
}

#[test]
fn action_question_without_source_task_creates_design_task() {
    let (db, _product, project_id, _task) = fixture();
    // The default fixture question carries no source_task_id.
    let (a, _g) = db
        .create_attention(question(&project_id, "docs/y.md", "rename the column?"))
        .unwrap();
    let g = db.answer_attention(&a.id, Some("no".to_owned()), false, false).unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();
    assert_eq!(actioned.group.produced_artifact_kind.as_deref(), Some("design_task"));
    let design = read_task(&db, &actioned.produced_work_item_ids[0]);
    assert_eq!(design.kind, TaskKind::Design);
}

#[test]
fn labelled_yes_no_attention_stores_canonical_answer_and_rejects_typos() {
    let (db, _product, project_id, _task) = fixture();
    let labels = serde_json::to_string(&boss_protocol::AnswerOptionLabels::split_or_bypass()).unwrap();
    let make = |doc: &str| {
        let input = CreateAttentionInput::builder()
            .kind("question")
            .association_project_id(&project_id)
            .source_kind("design_doc")
            .source_doc_path(doc)
            .question_type("yes_no")
            .choice_options(labels.clone())
            .prompt_text("Split or bypass?")
            .build();
        db.create_attention(input).unwrap().0
    };
    let a = make("docs/split.md");
    let err = db
        .answer_attention(&a.id, Some("Bypas limit".to_owned()), false, false)
        .unwrap_err();
    assert!(err.to_string().contains("not one of this question's options"), "{err}");
    let group = db
        .answer_attention(&a.id, Some("Bypass limit".to_owned()), false, false)
        .unwrap();
    let stored = db.list_attentions_for_group(&group.id).unwrap();
    assert_eq!(stored[0].answer.as_deref(), Some("no"));

    let b = make("docs/split2.md");
    let group = db
        .answer_attention(&b.id, Some("Split".to_owned()), false, false)
        .unwrap();
    assert_eq!(
        db.list_attentions_for_group(&group.id).unwrap()[0].answer.as_deref(),
        Some("yes")
    );
}

/// A split-vs-bypass worker question answered with the named "Bypass limit"
/// option is stored as the canonical No, and the answer consumer then reads the
/// stored file-count spec and records the scoped authorization on the successor.
/// Answering "Split" must not.
#[test]
fn named_bypass_answer_reaches_the_file_count_bypass_consumer() {
    let (db, product_id, project_id, _task_id) = fixture();
    let run = |answer: &str, labelled: bool| {
        // A parent with an open PR, so the answer continues that PR as a revision.
        let task = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product_id.clone())
                    .project_id(project_id.clone())
                    .name(format!("Parent for {answer}"))
                    .build(),
            )
            .unwrap();
        let task_id = task.id.clone();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/example/repo/pull/1' WHERE id = ?1",
                [&task_id],
            )
            .unwrap();
        let task = read_task(&db, &task_id);
        let execution = create_ready_chore_execution(&db, task_id.clone());
        let question = boss_protocol::OperatorQuestion {
            text: "Split this 48-file change (limit 30), or bypass the limit?".to_owned(),
            answer_type: boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
                name: "Extract the first capability".to_owned(),
                brief: "Land the first capability as its own PR.".to_owned(),
                file_count_bypass: Some(boss_protocol::FileCountBypassSpec::new(48, 30)),
                option_labels: labelled.then(boss_protocol::AnswerOptionLabels::split_or_bypass),
                existing_id: None,
                existing_pr: None,
            },
            explanation: "Context:\nToo big.\nSplit:\nLand the first PR.\nBypass limit:\nKeep one PR.\nRecommendation:\nBypass limit".to_owned(),
        };
        let conn = db.connect().unwrap();
        let (attention, _group) =
            crate::attentions::worker_questions::create_in_tx(&conn, &task, &execution.id, &question).unwrap();
        // The asking run records its question; the parent is not parked on it.
        conn.execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at)
             VALUES (?1, ?2, ?3, 'prop_example', ?4, 'withdrawn', 'task_not_parkable', '1')",
            rusqlite::params![
                format!("oq_{}", execution.id),
                task_id,
                execution.id,
                serde_json::to_string(&question).unwrap()
            ],
        )
        .unwrap();
        drop(conn);
        let group = db
            .answer_attention(&attention.id, Some(answer.to_owned()), false, false)
            .unwrap();
        let stored = db.list_attentions_for_group(&group.id).unwrap();
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let actioned = db
            .action_attention_group(&group.id, false, &Default::default(), &checker)
            .unwrap();
        (
            stored[0].answer.clone(),
            read_task(&db, &actioned.produced_work_item_ids[0]).description,
        )
    };

    let (stored, description) = run("Bypass limit", true);
    assert_eq!(stored.as_deref(), Some("no"));
    assert!(
        !description.contains("A No answer does not authorize the proposed action."),
        "{description}"
    );
    assert!(description.contains("## Repo owner approval"), "{description}");
    assert!(
        description.contains("up to 48 files (repository limit 30)"),
        "{description}"
    );

    let (stored, description) = run("Split", true);
    assert_eq!(stored.as_deref(), Some("yes"));
    assert!(!description.contains("## Repo owner approval"), "{description}");
    let (stored, description) = run("no", false);
    assert_eq!(stored.as_deref(), Some("no"));
    assert!(!description.contains("## Repo owner approval"), "{description}");
    assert!(!description.contains("BYPASS_CHANGE_FILE_COUNT"), "{description}");
}

#[test]
fn no_split_attention_answers_authorize_only_yes() {
    let (db, product_id, project_id, _task_id) = fixture();
    let run = |answer: &str| {
        // A parent with an open PR, so the answer continues that PR as a revision.
        let task = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product_id.clone())
                    .project_id(project_id.clone())
                    .name(format!("Parent for {answer}"))
                    .build(),
            )
            .unwrap();
        let task_id = task.id.clone();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/example/repo/pull/1' WHERE id = ?1",
                [&task_id],
            )
            .unwrap();
        let task = read_task(&db, &task_id);
        let execution = create_ready_chore_execution(&db, task_id.clone());
        let question = boss_protocol::OperatorQuestion {
            text: "Keep this 48-file change in one PR (limit 30)?".to_owned(),
            answer_type: boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
                name: String::new(),
                brief: String::new(),
                file_count_bypass: Some(boss_protocol::FileCountBypassSpec::new(48, 30)),
                option_labels: None,
                existing_id: None,
                existing_pr: None,
            },
            explanation: "Context:\n48 files, limit 30.\nWhy no split:\nThe generated tree must change together.\nYes:\nKeep one PR.\nNo:\nFind a split.\nRecommendation:\nYes.".to_owned(),
        };
        let conn = db.connect().unwrap();
        let (attention, _group) =
            crate::attentions::worker_questions::create_in_tx(&conn, &task, &execution.id, &question).unwrap();
        assert!(!attention.prompt_text.as_deref().unwrap().contains("Prerequisite:"));
        assert!(!attention.prompt_text.as_deref().unwrap().contains("creates or links"));
        let before: i64 = conn.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0)).unwrap();
        // The asking run records its question; the parent is not parked on it.
        conn.execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at)
             VALUES (?1, ?2, ?3, 'prop_example', ?4, 'withdrawn', 'task_not_parkable', '1')",
            rusqlite::params![
                format!("oq_{}", execution.id),
                task_id,
                execution.id,
                serde_json::to_string(&question).unwrap()
            ],
        )
        .unwrap();
        drop(conn);
        let group = db
            .answer_attention(&attention.id, Some(answer.to_owned()), false, false)
            .unwrap();
        let stored = db.list_attentions_for_group(&group.id).unwrap();
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let actioned = db
            .action_attention_group(&group.id, false, &Default::default(), &checker)
            .unwrap();
        let after: i64 = db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after, before + 1, "only the successor is created");
        assert_eq!(read_task(&db, &task_id).status, TaskStatus::InReview);
        (
            stored[0].answer.clone(),
            read_task(&db, &actioned.produced_work_item_ids[0]).description,
        )
    };

    let (stored, description) = run("yes");
    assert_eq!(stored.as_deref(), Some("yes"));
    assert!(
        description.contains("A No answer does not authorize the proposed action."),
        "{description}"
    );
    assert!(description.contains("## Repo owner approval"), "{description}");
    assert!(description.contains("answered Yes"), "{description}");
    assert!(
        description.contains("up to 48 files (repository limit 30)"),
        "{description}"
    );

    let (stored, description) = run("no");
    assert_eq!(stored.as_deref(), Some("no"));
    assert!(!description.contains("## Repo owner approval"), "{description}");
    assert!(!description.contains("BYPASS_CHANGE_FILE_COUNT"), "{description}");
    assert!(
        description.contains("A No answer does not authorize the proposed action."),
        "{description}"
    );
}

#[test]
fn link_yes_through_the_attention_path_adds_a_blocks_edge_without_creating() {
    let (db, product_id, project_id, _task_id) = fixture();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id.clone())
                .name("Asking parent")
                .build(),
        )
        .unwrap();
    let task_id = task.id.clone();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/acme/widget/pull/1' WHERE id = ?1",
            [&task_id],
        )
        .unwrap();
    let owner = create_test_chore_manual(&db, product_id.clone(), "Land the wiring");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/acme/widget/pull/9' WHERE id = ?1",
            [&owner.id],
        )
        .unwrap();
    let task = read_task(&db, &task_id);
    let execution = create_ready_chore_execution(&db, task_id.clone());
    let question = boss_protocol::OperatorQuestion {
        text: "Wait for 'Land the wiring' (acme/widget#9)? This task will wait for it.".to_owned(),
        answer_type: boss_protocol::OperatorAnswerType::LinkPrerequisiteTask {
            existing_id: None,
            existing_pr: Some("https://github.com/acme/widget/pull/9".to_owned()),
            work_item_id: owner.id.clone(),
            name: "Land the wiring".to_owned(),
            pr_url: Some("https://github.com/acme/widget/pull/9".to_owned()),
        },
        explanation: "The other change is already in review.".to_owned(),
    };
    let conn = db.connect().unwrap();
    let (attention, _group) =
        crate::attentions::worker_questions::create_in_tx(&conn, &task, &execution.id, &question).unwrap();
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at)
         VALUES (?1, ?2, ?3, 'prop_example', ?4, 'withdrawn', 'task_not_parkable', '1')",
        rusqlite::params![
            format!("oq_{}", execution.id),
            task_id,
            execution.id,
            serde_json::to_string(&question).unwrap()
        ],
    )
    .unwrap();
    drop(conn);
    let group = db
        .answer_attention(&attention.id, Some("yes".to_owned()), false, false)
        .unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .action_attention_group(&group.id, false, &Default::default(), &checker)
        .unwrap();
    assert_eq!(actioned.produced_work_item_ids.len(), 1);
    let produced = &actioned.produced_work_item_ids[0];
    assert_ne!(produced, &owner.id);
    let prereqs = db
        .list_dependencies(boss_protocol::ListDependenciesInput {
            work_item: produced.clone(),
            direction: Some(boss_protocol::DependencyDirection::Prereqs),
        })
        .unwrap()
        .prerequisites;
    assert_eq!(prereqs.len(), 1);
    assert_eq!(prereqs[0].prerequisite_id, owner.id);
    assert_eq!(prereqs[0].relation, "blocks");
    let named = db
        .list_tasks(&product_id, None, None, false)
        .unwrap()
        .into_iter()
        .filter(|task| task.name == "Land the wiring")
        .count();
    assert_eq!(named, 1);
}

#[test]
fn action_followup_group_creates_tasks() {
    let (db, _product, project_id, task_id) = fixture();
    let (a1, _g) = db.create_attention(followup(&task_id, "extract helper")).unwrap();
    let (a2, _g) = db.create_attention(followup(&task_id, "add a test")).unwrap();
    // Accept the first, skip the second — only accepted members produce work.
    db.answer_attention(&a1.id, None, false, false).unwrap();
    let g = db.answer_attention(&a2.id, None, true, false).unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();

    assert_eq!(actioned.group.state, "actioned");
    assert_eq!(actioned.group.produced_artifact_kind.as_deref(), Some("tasks"));
    assert_eq!(
        actioned.produced_work_item_ids.len(),
        1,
        "only the accepted followup becomes a task"
    );
    let task = read_task(&db, &actioned.produced_work_item_ids[0]);
    assert_eq!(task.kind, TaskKind::ProjectTask);
    assert_eq!(task.name, "extract helper");
    assert_eq!(task.project_id.as_deref(), Some(project_id.as_str()));
    assert_eq!(task.created_via, "attention");
}

/// The batch-accept gesture must let the human edit name/effort before task
/// creation, record what changed on the staged proposal's `decision_reason`,
/// and stamp that proposal `applied` with `applied_ref` set to the created
/// task — the "filed-with-modifications" disposition. Before this, the
/// group member's `source_proposal_id` proposal stayed `proposed` forever.
#[test]
fn action_followup_group_with_override_edits_name_and_effort_and_writes_back_the_proposal() {
    let (db, _product, project_id, task_id) = fixture();
    let execution = create_ready_chore_execution(&db, task_id.clone());
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &task_id,
            kind: boss_protocol::ProposalKind::FollowupTask,
            payload_json: r#"{"proposed_name":"extract helper","proposed_description":"d","rationale":"r"}"#,
            idempotency_key: "k-override",
        })
        .unwrap()
        .unwrap();
    let member = submitted.staged_followup.as_ref().unwrap().0.clone();
    let g = db.answer_attention(&member.id, None, false, false).unwrap();

    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        member.id.clone(),
        FollowupMemberOverride {
            name: Some("Better name".to_owned()),
            effort: Some("large".to_owned()),
            ..Default::default()
        },
    );

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db.action_attention_group(&g.id, false, &overrides, &checker).unwrap();
    let task = read_task(&db, &actioned.produced_work_item_ids[0]);
    assert_eq!(task.name, "Better name");
    assert_eq!(task.effort_level, Some(EffortLevel::Large));
    assert_eq!(task.project_id.as_deref(), Some(project_id.as_str()));

    let proposals = db.list_worker_proposals_for_work_item(&task_id, None, None).unwrap();
    let updated = proposals
        .into_iter()
        .find(|p| p.id == submitted.proposal.id)
        .expect("the staged proposal must still exist");
    assert_eq!(updated.state, boss_protocol::ProposalState::Applied);
    assert_eq!(updated.decided_by, Some(boss_protocol::ProposalDecider::Human));
    assert_eq!(
        updated.applied_ref.as_deref(),
        Some(actioned.produced_work_item_ids[0].as_str())
    );
    let reason = updated.decision_reason.expect("decision_reason must explain the edit");
    assert!(reason.contains("name ->"), "unexpected decision_reason: {reason}");
    assert!(
        reason.contains("effort -> large"),
        "unexpected decision_reason: {reason}"
    );
}

/// Re-parenting: an override naming a different product (with no explicit
/// project) files the followup as a product-level chore under that product
/// instead of the originating task's own product/project.
#[test]
fn action_followup_group_override_reparents_to_a_different_product() {
    let (db, _product, _project_id, task_id) = fixture();
    let other_product = create_test_product_named(&db, "Other Product");
    let (a, _g) = db.create_attention(followup(&task_id, "belongs elsewhere")).unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        a.id.clone(),
        FollowupMemberOverride {
            product_id: Some(other_product.id.clone()),
            ..Default::default()
        },
    );

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db.action_attention_group(&g.id, false, &overrides, &checker).unwrap();
    let chore = read_task(&db, &actioned.produced_work_item_ids[0]);
    assert_eq!(chore.product_id, other_product.id);
    assert!(
        chore.project_id.is_none(),
        "re-parented with no project is a product-level chore"
    );
}

/// Re-parenting to a product with no explicit project, while the human
/// explicitly asked for a `task`, must refuse rather than silently
/// downgrading to a product-level chore.
#[test]
fn action_followup_group_reparent_to_product_as_task_without_project_bails() {
    let (db, _product, _project_id, task_id) = fixture();
    let other_product = create_test_product_named(&db, "Other Product");
    let (a, _g) = db.create_attention(followup(&task_id, "belongs elsewhere")).unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        a.id.clone(),
        FollowupMemberOverride {
            product_id: Some(other_product.id.clone()),
            work_kind: Some("task".to_owned()),
            ..Default::default()
        },
    );

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let err = db
        .action_attention_group(&g.id, false, &overrides, &checker)
        .unwrap_err();
    assert!(
        err.to_string().contains("requires an explicit project_id"),
        "unexpected error: {err}"
    );
}

/// Echoing the originating task's own product/project back in an override
/// (e.g. a UI pre-filling the form with current values) must not be
/// reported as a re-parent in `decision_reason` — nothing moved.
#[test]
fn action_followup_group_override_echoing_origin_is_not_a_reparent() {
    let (db, product_id, project_id, task_id) = fixture();
    let execution = create_ready_chore_execution(&db, task_id.clone());
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &task_id,
            kind: boss_protocol::ProposalKind::FollowupTask,
            payload_json: r#"{"proposed_name":"noise","proposed_description":"d","rationale":"r"}"#,
            idempotency_key: "k-echo",
        })
        .unwrap()
        .unwrap();
    let member = submitted.staged_followup.as_ref().unwrap().0.clone();
    let g = db.answer_attention(&member.id, None, false, false).unwrap();

    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        member.id.clone(),
        FollowupMemberOverride {
            product_id: Some(product_id.clone()),
            project_id: Some(project_id.clone()),
            ..Default::default()
        },
    );

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    db.action_attention_group(&g.id, false, &overrides, &checker).unwrap();

    let proposals = db.list_worker_proposals_for_work_item(&task_id, None, None).unwrap();
    let updated = proposals
        .into_iter()
        .find(|p| p.id == submitted.proposal.id)
        .expect("the staged proposal must still exist");
    let reason = updated.decision_reason.unwrap_or_default();
    assert!(
        !reason.contains("re-parented"),
        "echoing the origin's own product/project must not be reported as a re-parent: {reason}"
    );
}

/// A followup group member the human skips (never accepted) must still get
/// its staged proposal stamped `rejected` on action, not left `proposed`
/// forever.
#[test]
fn action_followup_group_writes_back_rejected_for_a_skipped_member() {
    let (db, _product, _project_id, task_id) = fixture();
    let execution = create_ready_chore_execution(&db, task_id.clone());
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &task_id,
            kind: boss_protocol::ProposalKind::FollowupTask,
            payload_json: r#"{"proposed_name":"noise","proposed_description":"d","rationale":"r"}"#,
            idempotency_key: "k-skip",
        })
        .unwrap()
        .unwrap();
    let (a2, _) = db.create_attention(followup(&task_id, "keep this one")).unwrap();
    let skipped_member = submitted.staged_followup.as_ref().unwrap().0.clone();

    db.answer_attention(&a2.id, None, false, false).unwrap();
    let g = db.answer_attention(&skipped_member.id, None, true, false).unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    db.action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();

    let proposals = db.list_worker_proposals_for_work_item(&task_id, None, None).unwrap();
    let updated = proposals
        .into_iter()
        .find(|p| p.id == submitted.proposal.id)
        .expect("the staged proposal must still exist");
    assert_eq!(updated.state, boss_protocol::ProposalState::Rejected);
    assert_eq!(updated.decided_by, Some(boss_protocol::ProposalDecider::Human));
    assert_eq!(updated.applied_ref, None);
    assert!(
        updated
            .decision_reason
            .as_deref()
            .unwrap_or_default()
            .contains("skipped"),
        "unexpected decision_reason: {:?}",
        updated.decision_reason
    );
}

/// Rejecting every followup in a group is the most common human outcome and
/// never reaches `action_attention_group` (it bails on an empty accepted
/// set) — it goes through `dismiss_attention` instead, mirroring the app's
/// "all followups rejected" auto-dismiss. That path must still stamp any
/// staged proposal `rejected`, not leave it `proposed` forever.
#[test]
fn dismissing_a_followup_group_with_everything_rejected_writes_back_rejected() {
    let (db, _product, _project_id, task_id) = fixture();
    let execution = create_ready_chore_execution(&db, task_id.clone());
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &task_id,
            kind: boss_protocol::ProposalKind::FollowupTask,
            payload_json: r#"{"proposed_name":"noise","proposed_description":"d","rationale":"r"}"#,
            idempotency_key: "k-dismiss-all",
        })
        .unwrap()
        .unwrap();
    let rejected_member = submitted.staged_followup.as_ref().unwrap().0.clone();

    let g = db.answer_attention(&rejected_member.id, None, true, false).unwrap();
    let dismissed = db.dismiss_attention(&g.id, None).unwrap();
    assert_eq!(dismissed.state, "dismissed");

    let proposals = db.list_worker_proposals_for_work_item(&task_id, None, None).unwrap();
    let updated = proposals
        .into_iter()
        .find(|p| p.id == submitted.proposal.id)
        .expect("the staged proposal must still exist");
    assert_eq!(updated.state, boss_protocol::ProposalState::Rejected);
    assert_eq!(updated.decided_by, Some(boss_protocol::ProposalDecider::Human));
    assert_eq!(updated.applied_ref, None);
    assert!(
        updated
            .decision_reason
            .as_deref()
            .unwrap_or_default()
            .contains("dismissed"),
        "unexpected decision_reason: {:?}",
        updated.decision_reason
    );
}

#[test]
fn action_followup_chore_hint_keeps_origin_project() {
    let (db, product, project, task_id) = fixture();
    let mut input = followup(&task_id, "tidy the logs");
    input.proposed_work_kind = Some("chore".to_owned());
    let (a, _g) = db.create_attention(input).unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();
    let task = read_task(&db, &actioned.produced_work_item_ids[0]);
    assert_eq!(task.kind, TaskKind::ProjectTask);
    assert_eq!(task.project_id.as_deref(), Some(project.as_str()));
    assert!(
        db.list_tasks(&product, Some(&project), None, false)
            .unwrap()
            .iter()
            .any(|t| t.id == task.id)
    );
}

#[test]
fn action_followup_human_no_project_override_matches_the_recorded_decision() {
    let (db, _product, _project, task_id) = fixture();
    let execution = create_ready_chore_execution(&db, task_id.clone());
    let submitted = db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id: &execution.id,
        work_item_id: &task_id,
        kind: boss_protocol::ProposalKind::FollowupTask,
        payload_json: r#"{"proposed_name":"tidy logs","proposed_description":"d","rationale":"r","proposed_work_kind":"task"}"#,
        idempotency_key: "chore-override",
    }).unwrap().unwrap();
    let member = &submitted.staged_followup.as_ref().unwrap().0;
    let group = db.answer_attention(&member.id, None, false, false).unwrap();
    let overrides = std::collections::HashMap::from([(
        member.id.clone(),
        FollowupMemberOverride {
            no_project: true,
            ..Default::default()
        },
    )]);
    let actioned = db
        .action_attention_group(
            &group.id,
            false,
            &overrides,
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let created = read_task(&db, &actioned.produced_work_item_ids[0]);
    assert_eq!(created.kind, TaskKind::Chore);
    assert!(created.project_id.is_none());
    let proposal = db
        .list_worker_proposals_for_work_item(&task_id, None, None)
        .unwrap()
        .into_iter()
        .find(|p| p.id == submitted.proposal.id)
        .unwrap();
    assert!(proposal.decision_reason.unwrap().contains("no_project"));
}

#[test]
fn action_requires_every_member_terminal() {
    let (db, _product, project_id, _task) = fixture();
    let (a1, _g) = db.create_attention(question(&project_id, "docs/x.md", "Q1")).unwrap();
    let (_a2, _g) = db.create_attention(question(&project_id, "docs/x.md", "Q2")).unwrap();
    let g = db
        .answer_attention(&a1.id, Some("yes".to_owned()), false, false)
        .unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let err = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap_err();
    assert!(err.to_string().contains("unanswered"), "unexpected error: {err}");
    // The group is untouched — still actionable later.
    let reloaded = db.get_attention_group(&g.id).unwrap();
    assert_eq!(reloaded.state, "partially_answered");
}

#[test]
fn action_with_skip_unanswered_clears_open_members_then_actions() {
    let (db, _product, project_id, task_id) = fixture();
    set_task_pr(&db, &task_id, "https://github.com/spinyfin/mono/pull/9", "in_review");
    let (a1, _g) = db
        .create_attention(question_from_task(&project_id, &task_id, "docs/x.md", "Q1"))
        .unwrap();
    let (a2, _g) = db
        .create_attention(question_from_task(&project_id, &task_id, "docs/x.md", "Q2"))
        .unwrap();
    db.answer_attention(&a1.id, Some("answered".to_owned()), false, false)
        .unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .action_attention_group(&a2.group_id, true, &Default::default(), &checker)
        .unwrap();
    assert_eq!(actioned.group.state, "actioned");
    assert_eq!(actioned.group.produced_artifact_kind.as_deref(), Some("revision"));

    let members = db.list_attentions_for_group(&actioned.group.id).unwrap();
    let skipped = members.iter().find(|m| m.id == a2.id).unwrap();
    assert_eq!(skipped.answer_state, "skipped");
}

#[test]
fn action_all_skipped_question_group_auto_dismisses() {
    // "Skip all + Submit" on a question group should dismiss the card rather
    // than error, matching the followup auto-dismiss path for all-rejected groups.
    let (db, _product, project_id, _task) = fixture();
    let (a, _g) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    let g = db.answer_attention(&a.id, None, true, false).unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let result = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();
    assert_eq!(result.group.state, "dismissed");
    assert!(result.group.dismissed_at.is_some());
    assert!(result.produced_work_item_ids.is_empty());
}

#[test]
fn action_all_skipped_via_skip_unanswered_question_group_auto_dismisses() {
    // skip_unanswered=true on a question group where nobody answered should
    // also dismiss — this is the exact "Submit answers" button path.
    let (db, _product, project_id, _task) = fixture();
    let (a1, _g) = db.create_attention(question(&project_id, "docs/x.md", "Q1")).unwrap();
    let (_a2, _g) = db.create_attention(question(&project_id, "docs/x.md", "Q2")).unwrap();
    // Skip a1 explicitly; a2 is still open — skip_unanswered covers it.
    let g = db.answer_attention(&a1.id, None, true, false).unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let result = db
        .action_attention_group(&g.id, true, &Default::default(), &checker)
        .unwrap();
    assert_eq!(result.group.state, "dismissed");
    assert!(result.produced_work_item_ids.is_empty());
}

#[test]
fn action_rejects_terminal_group() {
    let (db, _product, project_id, _task) = fixture();
    let (_a, g) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    db.dismiss_attention(&g.id, None).unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let err = db
        .action_attention_group(&g.id, true, &Default::default(), &checker)
        .unwrap_err();
    assert!(err.to_string().contains("dismissed"), "unexpected error: {err}");
}

#[test]
fn repeated_action_returns_committed_group_without_a_second_artifact() {
    let (db, _product, project_id, _task) = fixture();
    let (a, _g) = db.create_attention(question(&project_id, "docs/x.md", "Q")).unwrap();
    let g = db.answer_attention(&a.id, Some("x".to_owned()), false, false).unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let first = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();
    let count = db.list_tasks(&first.group.product_id, None, None, true).unwrap().len();
    let second = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();
    assert_eq!(first.group.produced_artifact_ref, second.group.produced_artifact_ref);
    assert!(second.produced_work_item_ids.is_empty());
    assert_eq!(
        db.list_tasks(&first.group.product_id, None, None, true).unwrap().len(),
        count
    );
}

// ── Per-member vs group resolution (regression: accepting one closes all) ──

#[test]
fn accepting_one_followup_leaves_siblings_open_and_group_clears_only_on_last() {
    let (db, _product, _project, task_id) = fixture();
    let (a1, _) = db.create_attention(followup(&task_id, "task A")).unwrap();
    let (a2, _) = db.create_attention(followup(&task_id, "task B")).unwrap();

    // Accepting the first member must NOT close the group.
    let group = db.answer_attention(&a1.id, None, false, false).unwrap();
    assert_eq!(group.state, "partially_answered");
    let members = db.list_attentions_for_group(&group.id).unwrap();
    let sibling = members.iter().find(|m| m.id == a2.id).unwrap();
    assert_eq!(sibling.answer_state, "open", "sibling must remain open");

    // Action is refused while the sibling is still open.
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let err = db
        .action_attention_group(&group.id, false, &Default::default(), &checker)
        .unwrap_err();
    assert!(err.to_string().contains("unanswered"), "unexpected: {err}");

    // Accept the second member — all members are now terminal.
    let group = db.answer_attention(&a2.id, None, false, false).unwrap();
    assert_eq!(group.state, "partially_answered");

    // Only now can the group be closed; both accepted followups produce tasks.
    let actioned = db
        .action_attention_group(&group.id, false, &Default::default(), &checker)
        .unwrap();
    assert_eq!(actioned.group.state, "actioned");
    assert_eq!(
        actioned.produced_work_item_ids.len(),
        2,
        "both accepted followups produce tasks"
    );
}

// --- reconcile_attentions (Attn 4 creation-pipeline upsert) --------------

#[test]
fn reconcile_empty_batch_is_noop() {
    let (db, _product, _project_id, _task) = fixture();
    assert!(db.reconcile_attentions(vec![]).unwrap().is_none());
}

#[test]
fn reconcile_inserts_then_dedupes_identical_batch() {
    let (db, _product, project_id, _task) = fixture();
    let batch = || {
        vec![
            question(&project_id, "docs/x.md", "one table or two?"),
            question(&project_id, "docs/x.md", "gate behind a flag?"),
        ]
    };

    // First reconcile inserts both members into a fresh group.
    let (group, created) = db.reconcile_attentions(batch()).unwrap().unwrap();
    assert_eq!(created.len(), 2);
    assert_eq!(group.generation, 0);
    assert_eq!(db.list_attentions_for_group(&group.id).unwrap().len(), 2);

    // Re-running the identical manifest adds nothing and stays in-place.
    let (group2, created2) = db.reconcile_attentions(batch()).unwrap().unwrap();
    assert_eq!(group2.id, group.id);
    assert_eq!(group2.generation, 0);
    assert!(created2.is_empty());
    assert_eq!(db.list_attentions_for_group(&group.id).unwrap().len(), 2);
}

#[test]
fn reconcile_appends_only_new_members() {
    let (db, _product, project_id, _task) = fixture();
    let (group, created) = db
        .reconcile_attentions(vec![question(&project_id, "docs/x.md", "Q1")])
        .unwrap()
        .unwrap();
    assert_eq!(created.len(), 1);

    // A superset batch: Q1 dedupes, only Q2 is appended.
    let (group2, created2) = db
        .reconcile_attentions(vec![
            question(&project_id, "docs/x.md", "Q1"),
            question(&project_id, "docs/x.md", "Q2"),
        ])
        .unwrap()
        .unwrap();
    assert_eq!(group2.id, group.id);
    assert_eq!(created2.len(), 1);
    assert_eq!(created2[0].prompt_text.as_deref(), Some("Q2"));
    let members = db.list_attentions_for_group(&group.id).unwrap();
    assert_eq!(members.len(), 2);
    // Ordinals stay monotonic across reconcile calls.
    assert_eq!(members[0].ordinal, 1);
    assert_eq!(members[1].ordinal, 2);
}

#[test]
fn reconcile_dedupes_within_a_single_batch() {
    let (db, _product, project_id, _task) = fixture();
    let (group, created) = db
        .reconcile_attentions(vec![
            question(&project_id, "docs/x.md", "dup"),
            question(&project_id, "docs/x.md", "dup"),
        ])
        .unwrap()
        .unwrap();
    assert_eq!(created.len(), 1);
    assert_eq!(db.list_attentions_for_group(&group.id).unwrap().len(), 1);
}

#[test]
fn reconcile_same_prompt_different_anchor_are_distinct() {
    let (db, _product, project_id, _task) = fixture();
    let mut a = question(&project_id, "docs/x.md", "same?");
    a.source_anchor = Some("schema".to_owned());
    let mut b = question(&project_id, "docs/x.md", "same?");
    b.source_anchor = Some("api".to_owned());
    let (group, created) = db.reconcile_attentions(vec![a, b]).unwrap().unwrap();
    assert_eq!(created.len(), 2);
    assert_eq!(db.list_attentions_for_group(&group.id).unwrap().len(), 2);
}

#[test]
fn reconcile_after_terminal_starts_a_new_generation() {
    let (db, _product, project_id, _task) = fixture();
    let (group, _created) = db
        .reconcile_attentions(vec![question(&project_id, "docs/x.md", "Q1")])
        .unwrap()
        .unwrap();
    assert_eq!(group.generation, 0);

    // Close the group; a re-emission must not reopen it.
    let dismissed = db.dismiss_attention(&group.id, None).unwrap();
    assert_eq!(dismissed.state, "dismissed");

    let (group2, created2) = db
        .reconcile_attentions(vec![question(&project_id, "docs/x.md", "Q1")])
        .unwrap()
        .unwrap();
    assert_ne!(group2.id, group.id);
    assert_eq!(group2.generation, 1);
    assert_eq!(created2.len(), 1);
    assert_eq!(group2.state, "open");
}

#[test]
fn reconcile_followups_dedupe_on_proposed_name() {
    let (db, _product, _project_id, task_id) = fixture();
    let batch = || vec![followup(&task_id, "wire retries"), followup(&task_id, "add metrics")];
    let (group, created) = db.reconcile_attentions(batch()).unwrap().unwrap();
    assert_eq!(group.kind, "followup");
    assert_eq!(created.len(), 2);

    // Same names re-emitted with a different description still dedupe.
    let mut again = followup(&task_id, "wire retries");
    again.proposed_description = Some("reworded".to_owned());
    let (group2, created2) = db.reconcile_attentions(vec![again]).unwrap().unwrap();
    assert_eq!(group2.id, group.id);
    assert!(created2.is_empty());
}

// ── Follow-up source-PR dependency gating ───────────────────────────────────

struct FailingPrStateChecker;

impl PrStateChecker for FailingPrStateChecker {
    fn check(&self, pr_url: &str) -> Result<PrOpenState> {
        anyhow::bail!("simulated gh failure for {pr_url}");
    }
}

fn prereqs_of(db: &WorkDb, work_item_id: &str) -> Vec<WorkItemDependency> {
    db.list_dependencies(boss_protocol::ListDependenciesInput {
        work_item: work_item_id.to_owned(),
        direction: Some(boss_protocol::DependencyDirection::Prereqs),
    })
    .unwrap()
    .prerequisites
}

fn complete_project_design_tasks(db: &WorkDb, project_id: &str) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'done' WHERE project_id = ?1 AND kind = 'design'",
        [project_id],
    )
    .unwrap();
}

/// Follow-up actioned from a project task whose PR is open and unmerged must
/// get a `blocks` dependency on the source task, stay blocked (`waiting_dependency`)
/// instead of dispatching, and unblock to `ready` once the source task reaches
/// `done`.
#[test]
fn action_followup_from_open_pr_adds_blocks_edge_and_holds_dispatch_until_done() {
    let (db, product_id, project_id, source_task_id) = fixture();
    complete_project_design_tasks(&db, &project_id);
    set_task_pr(
        &db,
        &source_task_id,
        "https://github.com/spinyfin/mono/pull/3908",
        "in_review",
    );

    let (a, _g) = db
        .create_attention(followup(&source_task_id, "share one token accumulator"))
        .unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.status, TaskStatus::Blocked);
    assert_eq!(created.blocked_reason.as_deref(), Some("dependency"));
    assert!(created.autostart);

    let prereqs = prereqs_of(&db, followup_id);
    assert_eq!(prereqs.len(), 1);
    assert_eq!(prereqs[0].prerequisite_id, source_task_id);
    assert_eq!(prereqs[0].relation, "blocks");

    // Reconciling product executions must NOT produce a `ready` execution.
    db.reconcile_product_executions(&product_id).unwrap();
    let exec = db
        .latest_execution_for_work_item(followup_id)
        .unwrap()
        .expect("gated followup should have a waiting_dependency execution");
    assert_eq!(
        exec.status,
        ExecutionStatus::WaitingDependency,
        "follow-up on an unmerged source PR must wait on dependency, not dispatch"
    );

    // Once the source task reaches `done` (PR merged), the dependency cascade
    // unblocks the follow-up and promotes its execution to `ready`.
    db.update_work_item(
        &source_task_id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let unblocked = read_task(&db, followup_id);
    assert_eq!(unblocked.status, TaskStatus::Todo);
    assert!(unblocked.blocked_reason.is_none());
    let promoted = db
        .latest_execution_for_work_item(followup_id)
        .unwrap()
        .expect("unblocked followup should have a ready execution");
    assert_eq!(promoted.status, ExecutionStatus::Ready);
}

/// Same-product follow-up materialized as a standalone chore (from an open-PR
/// source item) also gets the `blocks` edge and does not dispatch.
#[test]
fn action_followup_chore_from_open_pr_adds_blocks_edge_and_does_not_dispatch() {
    let (db, product_id, _project_id, source_task_id) = fixture();
    set_task_pr(
        &db,
        &source_task_id,
        "https://github.com/spinyfin/mono/pull/3909",
        "in_review",
    );

    let mut input = followup(&source_task_id, "clean up helper");
    input.proposed_work_kind = Some("chore".to_owned());
    let (a, _g) = db.create_attention(input).unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let overrides = std::collections::HashMap::from([(
        a.id.clone(),
        FollowupMemberOverride {
            no_project: true,
            ..Default::default()
        },
    )]);
    let actioned = db.action_attention_group(&g.id, false, &overrides, &checker).unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.kind, TaskKind::Chore);
    assert_eq!(created.status, TaskStatus::Blocked);
    assert_eq!(created.blocked_reason.as_deref(), Some("dependency"));

    let prereqs = prereqs_of(&db, followup_id);
    assert_eq!(prereqs.len(), 1);
    assert_eq!(prereqs[0].prerequisite_id, source_task_id);
    assert_eq!(prereqs[0].relation, "blocks");

    db.reconcile_product_executions(&product_id).unwrap();
    let exec = db
        .latest_execution_for_work_item(followup_id)
        .unwrap()
        .expect("gated chore should have a waiting_dependency execution");
    assert_eq!(exec.status, ExecutionStatus::WaitingDependency);
}

/// Follow-up raised on a revision task inherits the chain root's PR state and
/// depends on the chain root (which owns `pr_url` and flips to `done` on merge).
#[test]
fn action_followup_from_revision_with_open_root_pr_depends_on_chain_root() {
    let (db, product_id, project_id, root_task_id) = fixture();
    complete_project_design_tasks(&db, &project_id);
    set_task_pr(
        &db,
        &root_task_id,
        "https://github.com/spinyfin/mono/pull/3910",
        "in_review",
    );
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(root_task_id.clone())
                .description("address review")
                .build(),
            &checker,
        )
        .unwrap();

    let (a, _g) = db
        .create_attention(followup(&revision.id, "followup from revision"))
        .unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let prereqs = prereqs_of(&db, followup_id);
    assert_eq!(prereqs.len(), 1);
    assert_eq!(prereqs[0].prerequisite_id, root_task_id);
    assert_eq!(prereqs[0].relation, "blocks");

    db.reconcile_product_executions(&product_id).unwrap();
    let exec = db
        .latest_execution_for_work_item(followup_id)
        .unwrap()
        .expect("revision-origin followup should wait on chain root");
    assert_eq!(exec.status, ExecutionStatus::WaitingDependency);
}

/// Follow-up from an item whose PR is already merged (`status = done`) adds no
/// dependency edge and dispatches normally.
#[test]
fn action_followup_from_done_source_adds_no_edge_and_dispatches_normally() {
    let (db, product_id, project_id, source_task_id) = fixture();
    complete_project_design_tasks(&db, &project_id);
    set_task_pr(
        &db,
        &source_task_id,
        "https://github.com/spinyfin/mono/pull/3911",
        "done",
    );

    let (a, _g) = db
        .create_attention(followup(&source_task_id, "merged source followup"))
        .unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    // Even a failing live checker is skipped when local status is already `done`.
    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &FailingPrStateChecker)
        .unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.status, TaskStatus::Todo);
    assert!(created.autostart);
    assert!(prereqs_of(&db, followup_id).is_empty());

    db.reconcile_product_executions(&product_id).unwrap();
    let exec = db
        .latest_execution_for_work_item(followup_id)
        .unwrap()
        .expect("ungated followup should mint an execution");
    assert_eq!(exec.status, ExecutionStatus::Ready);
}

/// Follow-up from an item whose local status is still `in_review`, but whose
/// PR is confirmed `Merged` by the live checker, adds no edge and dispatches
/// normally.
#[test]
fn action_followup_from_live_merged_pr_adds_no_edge_and_dispatches_normally() {
    let (db, product_id, project_id, source_task_id) = fixture();
    complete_project_design_tasks(&db, &project_id);
    set_task_pr(
        &db,
        &source_task_id,
        "https://github.com/spinyfin/mono/pull/3912",
        "in_review",
    );

    let (a, _g) = db
        .create_attention(followup(&source_task_id, "live merged followup"))
        .unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Merged);
    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.status, TaskStatus::Todo);
    assert!(created.autostart);
    assert!(prereqs_of(&db, followup_id).is_empty());

    db.reconcile_product_executions(&product_id).unwrap();
    let exec = db
        .latest_execution_for_work_item(followup_id)
        .unwrap()
        .expect("merged-PR followup should mint a ready execution");
    assert_eq!(exec.status, ExecutionStatus::Ready);
}

/// Follow-up from an archived source task (even with a recorded `pr_url`) does
/// not attempt to add an invalid archived-prerequisite edge and dispatches
/// normally.
#[test]
fn action_followup_from_archived_source_with_pr_adds_no_edge() {
    let (db, product_id, project_id, source_task_id) = fixture();
    complete_project_design_tasks(&db, &project_id);
    set_task_pr(
        &db,
        &source_task_id,
        "https://github.com/spinyfin/mono/pull/3913",
        "archived",
    );

    let (a, _g) = db
        .create_attention(followup(&source_task_id, "archived source followup"))
        .unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &checker)
        .unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.status, TaskStatus::Todo);
    assert!(prereqs_of(&db, followup_id).is_empty());

    db.reconcile_product_executions(&product_id).unwrap();
    let exec = db
        .latest_execution_for_work_item(followup_id)
        .unwrap()
        .expect("followup from archived source should mint a ready execution");
    assert_eq!(exec.status, ExecutionStatus::Ready);
}

/// When the live PR probe errors while the source task is locally `in_review`
/// with a `pr_url`, the action succeeds and gates the follow-up conservatively.
#[test]
fn action_followup_falls_back_to_gating_when_live_pr_probe_errors() {
    let (db, product_id, project_id, source_task_id) = fixture();
    complete_project_design_tasks(&db, &project_id);
    set_task_pr(
        &db,
        &source_task_id,
        "https://github.com/spinyfin/mono/pull/3914",
        "in_review",
    );

    let (a, _g) = db
        .create_attention(followup(&source_task_id, "offline probe followup"))
        .unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &FailingPrStateChecker)
        .unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.status, TaskStatus::Blocked);
    assert_eq!(created.blocked_reason.as_deref(), Some("dependency"));
    assert_eq!(prereqs_of(&db, followup_id).len(), 1);

    db.reconcile_product_executions(&product_id).unwrap();
    let exec = db.latest_execution_for_work_item(followup_id).unwrap().unwrap();
    assert_eq!(exec.status, ExecutionStatus::WaitingDependency);
}

/// Follow-up acceptance in another product keeps the unfinished source as a
/// `blocks` prerequisite: the follow-up is born blocked and stays waiting
/// until the source is satisfied.
#[test]
fn action_followup_cross_product_from_open_pr_gates_on_the_source() {
    let (db, _product_id, _project_id, source_task_id) = fixture();
    let pr_url = "https://github.com/spinyfin/mono/pull/3915";
    set_task_pr(&db, &source_task_id, pr_url, "in_review");
    let other_product = create_test_product_named(&db, "Other Product");

    let (a, _g) = db
        .create_attention(followup(&source_task_id, "cross-product followup"))
        .unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        a.id.clone(),
        FollowupMemberOverride {
            product_id: Some(other_product.id.clone()),
            ..Default::default()
        },
    );

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db.action_attention_group(&g.id, false, &overrides, &checker).unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.product_id, other_product.id);
    assert_eq!(created.status, TaskStatus::Blocked);
    assert_eq!(created.blocked_reason.as_deref(), Some("dependency"));
    assert!(
        created.description.contains("do the thing"),
        "original description must be preserved: {}",
        created.description
    );
    assert!(
        !created.description.contains("Wait for source PR"),
        "an edge replaces the wait note: {}",
        created.description
    );
    assert_eq!(prereqs_of(&db, followup_id).len(), 1);

    db.reconcile_product_executions(&other_product.id).unwrap();
    let exec = db.latest_execution_for_work_item(followup_id).unwrap().unwrap();
    assert_eq!(exec.status, ExecutionStatus::WaitingDependency);
}

/// Cross-product follow-up re-parented into a project in another product
/// also keeps the unfinished source as a `blocks` prerequisite.
#[test]
fn action_followup_cross_product_project_task_from_open_pr_is_held() {
    let (db, _product_id, _project_id, source_task_id) = fixture();
    let pr_url = "https://github.com/spinyfin/mono/pull/3916";
    set_task_pr(&db, &source_task_id, pr_url, "in_review");
    let other_product = create_test_product_named(&db, "Other Product Project");
    let other_project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(other_product.id.clone())
                .name("Target Project")
                .goal("goal")
                .build(),
        )
        .unwrap();
    complete_project_design_tasks(&db, &other_project.id);

    let (a, _g) = db
        .create_attention(followup(&source_task_id, "cross-product project task"))
        .unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        a.id.clone(),
        FollowupMemberOverride {
            product_id: Some(other_product.id.clone()),
            project_id: Some(other_project.id.clone()),
            ..Default::default()
        },
    );

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db.action_attention_group(&g.id, false, &overrides, &checker).unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.product_id, other_product.id);
    assert_eq!(created.project_id.as_deref(), Some(other_project.id.as_str()));
    assert_eq!(created.kind, TaskKind::ProjectTask);
    assert_eq!(created.status, TaskStatus::Blocked);
    assert_eq!(prereqs_of(&db, followup_id).len(), 1);
    assert!(!created.description.contains("Wait for source PR"));

    db.reconcile_product_executions(&other_product.id).unwrap();
    let exec = db.latest_execution_for_work_item(followup_id).unwrap().unwrap();
    assert_eq!(exec.status, ExecutionStatus::WaitingDependency);
}

/// Cross-product follow-up from an item whose PR is already merged keeps
/// autostart enabled, adds no wait note, and dispatches normally.
#[test]
fn action_followup_cross_product_from_merged_pr_dispatches_normally() {
    let (db, _product_id, _project_id, source_task_id) = fixture();
    let pr_url = "https://github.com/spinyfin/mono/pull/3917";
    set_task_pr(&db, &source_task_id, pr_url, "done");
    let other_product = create_test_product_named(&db, "Other Product Merged");

    let (a, _g) = db
        .create_attention(followup(&source_task_id, "cross-product merged followup"))
        .unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        a.id.clone(),
        FollowupMemberOverride {
            product_id: Some(other_product.id.clone()),
            ..Default::default()
        },
    );

    let checker = FakePrStateChecker::always(PrOpenState::Merged);
    let actioned = db.action_attention_group(&g.id, false, &overrides, &checker).unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.product_id, other_product.id);
    assert!(created.autostart);
    assert!(!created.description.contains("Wait for source PR"));
    assert!(prereqs_of(&db, followup_id).is_empty());

    db.reconcile_product_executions(&other_product.id).unwrap();
    let exec = db
        .latest_execution_for_work_item(followup_id)
        .unwrap()
        .expect("cross-product follow-up from merged PR should dispatch");
    assert_eq!(exec.status, ExecutionStatus::Ready);
}

/// Follow-up from an item that has no PR yet but is not finished still waits
/// for it: the origin's work is in flight, so the follow-up must not race it.
#[test]
fn action_followup_from_unfinished_source_without_pr_waits_on_it() {
    let (db, product_id, _project_id, source_task_id) = fixture();

    let mut input = followup(&source_task_id, "no-pr source followup");
    input.proposed_work_kind = Some("chore".to_owned());
    let (a, _g) = db.create_attention(input).unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    // Source has no PR, so the live checker is never invoked.
    let actioned = db
        .action_attention_group(&g.id, false, &Default::default(), &FailingPrStateChecker)
        .unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.status, TaskStatus::Blocked);
    let prereqs = prereqs_of(&db, followup_id);
    assert_eq!(prereqs.len(), 1);
    assert_eq!(prereqs[0].prerequisite_id, source_task_id);

    db.reconcile_product_executions(&product_id).unwrap();
    let exec = db
        .latest_execution_for_work_item(followup_id)
        .unwrap()
        .expect("gated follow-up keeps a waiting execution");
    assert_eq!(exec.status, ExecutionStatus::WaitingDependency);
}

/// Follow-up from a finished item that never had a PR adds no dependency edge
/// and dispatches normally (explicitly detached as a chore via `no_project`).
#[test]
fn action_followup_from_done_source_without_pr_adds_no_edge_and_dispatches_normally() {
    let (db, product_id, _project_id, source_task_id) = fixture();
    set_task_status(&db, &source_task_id, "done");

    let mut input = followup(&source_task_id, "no-pr source followup");
    input.proposed_work_kind = Some("chore".to_owned());
    let (a, _g) = db.create_attention(input).unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let overrides = std::collections::HashMap::from([(
        a.id.clone(),
        FollowupMemberOverride {
            no_project: true,
            ..Default::default()
        },
    )]);
    let actioned = db
        .action_attention_group(&g.id, false, &overrides, &FailingPrStateChecker)
        .unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];

    let created = read_task(&db, followup_id);
    assert_eq!(created.status, TaskStatus::Todo);
    assert!(created.autostart);
    assert!(prereqs_of(&db, followup_id).is_empty());

    db.reconcile_product_executions(&product_id).unwrap();
    let exec = db
        .latest_execution_for_work_item(followup_id)
        .unwrap()
        .expect("follow-up from a finished source without a PR should dispatch");
    assert_eq!(exec.status, ExecutionStatus::Ready);
}

fn set_task_status(db: &WorkDb, task_id: &str, status: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = ?2 WHERE id = ?1",
            rusqlite::params![task_id, status],
        )
        .unwrap();
}

/// Cross-product follow-up with an empty proposed description still keeps the
/// unfinished source as a `blocks` prerequisite and does not invent a wait note.
#[test]
fn action_followup_cross_product_with_empty_description_still_gates_on_the_source() {
    let (db, _product_id, _project_id, source_task_id) = fixture();
    let pr_url = "https://github.com/spinyfin/mono/pull/3918";
    set_task_pr(&db, &source_task_id, pr_url, "in_review");
    let other_product = create_test_product_named(&db, "Other Product Empty Desc");

    let mut input = followup(&source_task_id, "empty desc cross-product");
    input.proposed_description = None;
    let (a, _g) = db.create_attention(input).unwrap();
    let g = db.answer_attention(&a.id, None, false, false).unwrap();

    let mut overrides = std::collections::HashMap::new();
    overrides.insert(
        a.id.clone(),
        FollowupMemberOverride {
            product_id: Some(other_product.id.clone()),
            ..Default::default()
        },
    );

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db.action_attention_group(&g.id, false, &overrides, &checker).unwrap();
    let followup_id = &actioned.produced_work_item_ids[0];
    let created = read_task(&db, followup_id);
    assert_eq!(created.status, TaskStatus::Blocked);
    assert_eq!(created.blocked_reason.as_deref(), Some("dependency"));
    assert!(!created.description.contains("Wait for source PR"));
    assert_eq!(prereqs_of(&db, followup_id).len(), 1);
}

/// Cross-product follow-up from an archived source whose PR is still unmerged
/// (`Open` or `ClosedUnmerged`) must still be held with `autostart = false` and
/// the wait note, because archiving does not establish that the PR merged.
#[test]
fn action_followup_cross_product_from_archived_source_with_unmerged_pr_is_held() {
    for (idx, pr_state) in [PrOpenState::Open, PrOpenState::ClosedUnmerged].into_iter().enumerate() {
        let (db, _product_id, _project_id, source_task_id) = fixture();
        let pr_url = format!("https://github.com/spinyfin/mono/pull/{}", 3920 + idx);
        set_task_pr(&db, &source_task_id, &pr_url, "archived");
        let other_product = create_test_product_named(&db, &format!("Other Product Archived {idx}"));

        let (a, _g) = db
            .create_attention(followup(&source_task_id, "archived cross-product followup"))
            .unwrap();
        let g = db.answer_attention(&a.id, None, false, false).unwrap();

        let mut overrides = std::collections::HashMap::new();
        overrides.insert(
            a.id.clone(),
            FollowupMemberOverride {
                product_id: Some(other_product.id.clone()),
                ..Default::default()
            },
        );

        let checker = FakePrStateChecker::always(pr_state.clone());
        let actioned = db.action_attention_group(&g.id, false, &overrides, &checker).unwrap();
        let followup_id = &actioned.produced_work_item_ids[0];

        let created = read_task(&db, followup_id);
        assert_eq!(created.product_id, other_product.id);
        assert_eq!(created.status, TaskStatus::Todo);
        assert!(
            !created.autostart,
            "cross-product follow-up from archived source with {pr_state:?} PR must disable autostart"
        );
        assert!(
            created.description.contains("**Wait for source PR:**") && created.description.contains(&pr_url),
            "description must contain wait note and PR URL for {pr_state:?}: {}",
            created.description
        );
        assert!(prereqs_of(&db, followup_id).is_empty());

        db.reconcile_product_executions(&other_product.id).unwrap();
        assert!(
            db.latest_execution_for_work_item(followup_id).unwrap().is_none(),
            "cross-product follow-up from archived source with {pr_state:?} PR must not dispatch"
        );
    }
}

// ── Attention group lifecycle rules (Rules 1–3 + migration) ──────────────────

#[test]
fn withdrawing_all_members_closes_group_with_reason() {
    let (db, _product, project_id, _task) = fixture();
    let (a1, _) = db.create_attention(question(&project_id, "docs/w.md", "Q1")).unwrap();
    let (a2, _) = db.create_attention(question(&project_id, "docs/w.md", "Q2")).unwrap();

    let partial = db.withdraw_attention(&a1.id, None).unwrap();
    assert_eq!(partial.state, "partially_answered");
    let members = db.list_attentions_for_group(&partial.id).unwrap();
    assert_eq!(
        members.iter().find(|m| m.id == a1.id).unwrap().answer_state,
        "withdrawn"
    );

    let closed = db.withdraw_attention(&a2.id, None).unwrap();
    assert_eq!(closed.state, "dismissed");
    assert!(closed.dismissed_at.is_some());
    assert_eq!(
        closed.dismissed_reason.as_deref(),
        Some(attentions::lifecycle::REASON_ALL_MEMBERS_WITHDRAWN)
    );
}

#[test]
fn mixed_dismissed_and_withdrawn_members_closes_group() {
    let (db, _product, project_id, _task) = fixture();
    let (a1, _) = db.create_attention(question(&project_id, "docs/m.md", "Q1")).unwrap();
    let (a2, _) = db.create_attention(question(&project_id, "docs/m.md", "Q2")).unwrap();

    let partial = db.dismiss_attention(&a1.id, None).unwrap();
    assert_eq!(partial.state, "partially_answered");

    let closed = db.withdraw_attention(&a2.id, None).unwrap();
    assert_eq!(closed.state, "dismissed");
    assert_eq!(
        closed.dismissed_reason.as_deref(),
        Some(attentions::lifecycle::REASON_ALL_MEMBERS_RESOLVED)
    );
}

#[test]
fn explicit_restart_withdraws_open_worker_question_group() {
    let (db, _product, _project, task_id) = fixture();
    let execution = create_ready_chore_execution(&db, task_id.clone());
    let task = read_task(&db, &task_id);
    let q = boss_protocol::OperatorQuestion {
        text: "Proceed?".to_owned(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "Context:\nNeeds call.\nYes:\nGo.\nNo:\nStop.\nRecommendation:\nYes.".to_owned(),
    };
    let conn = db.connect().unwrap();
    let (_attn, group) = attentions::worker_questions::create_in_tx(&conn, &task, &execution.id, &q).unwrap();
    // Mark the previous execution failed so a fresh explicit start is admitted.
    conn.execute(
        "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
        [&execution.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', autostart = 0 WHERE id = ?1",
        [&task_id],
    )
    .unwrap();
    drop(conn);

    db.request_execution(
        boss_protocol::RequestExecutionInput::builder()
            .work_item_id(&task_id)
            .explicit_start(true)
            .build(),
    )
    .unwrap();

    let updated = db.get_attention_group(&group.id).unwrap();
    assert_eq!(updated.state, "dismissed");
    assert_eq!(updated.dismissed_reason.as_deref(), Some("restarted_without_answer"));
    let members = db.list_attentions_for_group(&group.id).unwrap();
    assert_eq!(members[0].answer_state, "withdrawn");
}

#[test]
fn design_pr_merge_resolves_design_doc_question_groups() {
    let (db, product_id, project_id, _task) = fixture();
    let other_project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product_id.clone())
                .name("Other project")
                .no_design_task(true)
                .autostart(false)
                .build(),
        )
        .unwrap();
    let design_task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id.clone())
                .name("Write design doc")
                .build(),
        )
        .unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/9100";
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'design', status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![design_task.id, pr_url],
        )
        .unwrap();
    }
    let other_design = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id)
                .project_id(project_id.clone())
                .name("Sibling design")
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'design', status = 'in_review' WHERE id = ?1",
            [&other_design.id],
        )
        .unwrap();
    }
    let mut linked_input = question_from_task(&project_id, &design_task.id, "docs/d.md", "Q1");
    linked_input.group_key = Some("linked-design-path".to_owned());
    let (_a1, linked_group) = db.create_attention(linked_input).unwrap();
    let mut unlinked_input = question(&project_id, "docs/d.md", "Same path Q");
    unlinked_input.group_key = Some("unlinked-same-path".to_owned());
    let (_a2, unlinked_same_path) = db.create_attention(unlinked_input).unwrap();
    let (_a3, unlinked_other_path) = db.create_attention(question(&project_id, "docs/d2.md", "Q2")).unwrap();
    let (_a4, unrelated_group) = db
        .create_attention(question(&other_project.id, "docs/other.md", "Other Q"))
        .unwrap();
    let (_a5, sibling_group) = db
        .create_attention(question_from_task(
            &project_id,
            &other_design.id,
            "docs/sibling.md",
            "Sibling Q",
        ))
        .unwrap();

    assert_ne!(linked_group.id, unlinked_same_path.id);
    assert!(unlinked_same_path.source_task_id.is_none());
    db.mark_chore_pr_merged(&design_task.id, pr_url).unwrap();

    let g1 = db.get_attention_group(&linked_group.id).unwrap();
    assert_eq!(g1.state, "dismissed");
    assert_eq!(
        g1.dismissed_reason.as_deref(),
        Some(attentions::lifecycle::REASON_DESIGN_PR_MERGED)
    );
    let g_same = db.get_attention_group(&unlinked_same_path.id).unwrap();
    assert_eq!(
        g_same.state, "dismissed",
        "unlinked group sharing the merging task's doc path must close"
    );
    assert_eq!(
        g_same.dismissed_reason.as_deref(),
        Some(attentions::lifecycle::REASON_DESIGN_PR_MERGED)
    );
    let g2 = db.get_attention_group(&unlinked_other_path.id).unwrap();
    assert_eq!(
        g2.state, "open",
        "unlinked group on a different doc path must remain open"
    );
    let g3 = db.get_attention_group(&unrelated_group.id).unwrap();
    assert_eq!(g3.state, "open", "unrelated project question must remain open");
    let g_sibling = db.get_attention_group(&sibling_group.id).unwrap();
    assert_eq!(
        g_sibling.state, "open",
        "another design task's questions in the same project must remain open"
    );
}

#[test]
fn archiving_project_dismisses_open_question_groups_with_reason() {
    let (db, product_id, project_id, task_id) = fixture();
    let other_project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product_id.clone())
                .name("Active sibling")
                .no_design_task(true)
                .autostart(false)
                .build(),
        )
        .unwrap();
    let (_a1, proj_group) = db
        .create_attention(question(&project_id, "docs/arch.md", "Project Q"))
        .unwrap();
    let (_a2, task_group) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("question")
                .group_key(format!("worker_question|exec_arch_{task_id}"))
                .association_task_id(&task_id)
                .source_task_id(&task_id)
                .source_kind("task_transcript")
                .question_type("yes_no")
                .prompt_text("Task Q?")
                .build(),
        )
        .unwrap();
    let (_a3, other_group) = db
        .create_attention(question(&other_project.id, "docs/other.md", "Sibling Q"))
        .unwrap();

    db.update_work_item(
        &project_id,
        WorkItemPatch {
            status: Some("archived".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    for group_id in [&proj_group.id, &task_group.id] {
        let g = db.get_attention_group(group_id).unwrap();
        assert_eq!(g.state, "dismissed", "{group_id}");
        assert!(g.dismissed_at.is_some());
        assert_eq!(
            g.dismissed_reason.as_deref(),
            Some(attentions::lifecycle::REASON_PROJECT_ARCHIVED)
        );
    }
    assert_eq!(db.get_attention_group(&other_group.id).unwrap().state, "open");
}

#[test]
fn finishing_or_archiving_source_task_dismisses_questions_but_keeps_followups() {
    let (db, product_id, project_id, done_task_id) = fixture();
    let archived_task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id)
                .project_id(project_id.clone())
                .name("Task to archive")
                .build(),
        )
        .unwrap();
    let (_q1, done_q_group) = db
        .create_attention(question_from_task(&project_id, &done_task_id, "docs/done.md", "Done Q"))
        .unwrap();
    let (_f1, done_f_group) = db
        .create_attention(followup(&done_task_id, "Follow-on work after done"))
        .unwrap();
    let (_q2, arch_q_group) = db
        .create_attention(question_from_task(
            &project_id,
            &archived_task.id,
            "docs/archived.md",
            "Archived Q",
        ))
        .unwrap();

    db.update_work_item(
        &done_task_id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    db.update_work_item(
        &archived_task.id,
        WorkItemPatch {
            status: Some("archived".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    let g_done_q = db.get_attention_group(&done_q_group.id).unwrap();
    assert_eq!(g_done_q.state, "dismissed");
    assert_eq!(
        g_done_q.dismissed_reason.as_deref(),
        Some(attentions::lifecycle::REASON_SOURCE_TASK_DONE)
    );
    let g_done_f = db.get_attention_group(&done_f_group.id).unwrap();
    assert_eq!(
        g_done_f.state, "open",
        "followup groups must remain open after their source task finishes"
    );

    let g_arch_q = db.get_attention_group(&arch_q_group.id).unwrap();
    assert_eq!(g_arch_q.state, "dismissed");
    assert_eq!(
        g_arch_q.dismissed_reason.as_deref(),
        Some(attentions::lifecycle::REASON_SOURCE_TASK_ARCHIVED)
    );
}

#[test]
fn lifecycle_migration_closes_stale_groups_and_preserves_live_ones() {
    let (db, product_id, active_project_id, active_task_id) = fixture();
    let archived_project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(product_id.clone())
                .name("Old archived project")
                .no_design_task(true)
                .autostart(false)
                .build(),
        )
        .unwrap();
    let done_design_task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(active_project_id.clone())
                .name("Merged design")
                .build(),
        )
        .unwrap();
    let done_worker_task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(active_project_id.clone())
                .name("Finished worker task")
                .build(),
        )
        .unwrap();

    // Seed groups BEFORE flipping tasks/projects directly in SQL to simulate
    // a pre-upgrade database that still holds stale open groups.
    let (_eh_a, eh_group) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("question")
                .group_key(format!("engine_health_coordinator_restart|{active_project_id}"))
                .association_project_id(&active_project_id)
                .source_kind("manual")
                .source_doc_path("engine-health/coordinator-restart")
                .question_type("prompt")
                .prompt_text("Coordinator recovery failed")
                .build(),
        )
        .unwrap();
    let (_d_a, design_group) = db
        .create_attention(question_from_task(
            &active_project_id,
            &done_design_task.id,
            "docs/merged.md",
            "Old design Q",
        ))
        .unwrap();
    let (_ap_a, archived_proj_group) = db
        .create_attention(question(&archived_project.id, "docs/old.md", "Archived project Q"))
        .unwrap();
    let postmortem = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(active_project_id.clone())
                .name("Active postmortem")
                .build(),
        )
        .unwrap();
    let (_, postmortem_question) = db
        .create_attention(question(
            &active_project_id,
            "docs/postmortem.md",
            "Unlinked postmortem question",
        ))
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'design_postmortem', status = 'active' WHERE id = ?1",
            [&postmortem.id],
        )
        .unwrap();
    let (_wt_a, done_task_group) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("question")
                .group_key("worker_question|exec_stale_done")
                .association_project_id(&active_project_id)
                .source_task_id(&done_worker_task.id)
                .source_kind("task_transcript")
                .question_type("yes_no")
                .prompt_text("Old worker Q?")
                .build(),
        )
        .unwrap();
    let (all_ans_member, all_answered_group) = db
        .create_attention(question(&active_project_id, "docs/answered.md", "Already answered Q"))
        .unwrap();
    let (withdrawn_member, withdrawn_group) = db
        .create_attention(question(&active_project_id, "docs/withdrawn.md", "Already withdrawn Q"))
        .unwrap();
    let (_live_a, live_group) = db
        .create_attention(question_from_task(
            &active_project_id,
            &active_task_id,
            "docs/live.md",
            "Still open Q",
        ))
        .unwrap();
    let (_f_a, live_followup_group) = db
        .create_attention(followup(&done_worker_task.id, "Still actionable followup"))
        .unwrap();
    let accepted_execution = create_ready_chore_execution(&db, active_task_id.clone());
    let accepted_submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &accepted_execution.id,
            work_item_id: &active_task_id,
            kind: boss_protocol::ProposalKind::FollowupTask,
            payload_json: r#"{"proposed_name":"accepted followup","proposed_description":"d","rationale":"r"}"#,
            idempotency_key: "k-accepted-migration",
        })
        .unwrap()
        .unwrap();
    let accepted_member = accepted_submitted.staged_followup.as_ref().unwrap().0.clone();
    let accepted_followup_group = db.answer_attention(&accepted_member.id, None, false, false).unwrap();

    // Bypass live hooks in SQL to reconstruct pre-migration stale state.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'design', status = 'done' WHERE id = ?1",
            [&done_design_task.id],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&done_worker_task.id])
            .unwrap();
        conn.execute(
            "UPDATE projects SET status = 'archived' WHERE id = ?1",
            [&archived_project.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE attentions SET answer_state = 'answered', answer = 'yes' WHERE id = ?1",
            [&all_ans_member.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE attention_groups SET state = 'partially_answered' WHERE id = ?1",
            [&all_answered_group.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE attentions SET answer_state = 'withdrawn' WHERE id = ?1",
            [&withdrawn_member.id],
        )
        .unwrap();

        let report = attentions::lifecycle::migrate_with_report(&conn).unwrap();
        assert_eq!(report.engine_health_legacy, 1);
        assert_eq!(report.design_pr_merged, 1);
        assert_eq!(report.project_archived, 1);
        assert_eq!(report.source_task_closed, 1);
        assert_eq!(report.members_resolved, 1);
        assert_eq!(report.total_closed(), 5);

        // Idempotent: a second pass closes nothing.
        let second = attentions::lifecycle::migrate_with_report(&conn).unwrap();
        assert_eq!(second.total_closed(), 0);
    }

    assert_eq!(
        db.get_attention_group(&eh_group.id)
            .unwrap()
            .dismissed_reason
            .as_deref(),
        Some(attentions::lifecycle::REASON_ENGINE_HEALTH_LEGACY_FANOUT)
    );
    assert_eq!(
        db.get_attention_group(&design_group.id)
            .unwrap()
            .dismissed_reason
            .as_deref(),
        Some(attentions::lifecycle::REASON_DESIGN_PR_MERGED)
    );
    assert_eq!(
        db.get_attention_group(&archived_proj_group.id)
            .unwrap()
            .dismissed_reason
            .as_deref(),
        Some(attentions::lifecycle::REASON_PROJECT_ARCHIVED)
    );
    assert_eq!(
        db.get_attention_group(&done_task_group.id)
            .unwrap()
            .dismissed_reason
            .as_deref(),
        Some(attentions::lifecycle::REASON_SOURCE_TASK_DONE)
    );
    assert_eq!(
        db.get_attention_group(&withdrawn_group.id)
            .unwrap()
            .dismissed_reason
            .as_deref(),
        Some(attentions::lifecycle::REASON_ALL_MEMBERS_WITHDRAWN)
    );
    let answered = db.get_attention_group(&all_answered_group.id).unwrap();
    assert_eq!(
        answered.state, "partially_answered",
        "answered-but-unsubmitted question groups must stay live for action"
    );
    assert!(answered.dismissed_reason.is_none());
    let accepted = db.get_attention_group(&accepted_followup_group.id).unwrap();
    assert_eq!(
        accepted.state, "partially_answered",
        "accepted followup groups awaiting action must stay live"
    );
    let proposals = db
        .list_worker_proposals_for_work_item(&active_task_id, None, None)
        .unwrap();
    let accepted_proposal = proposals
        .into_iter()
        .find(|p| p.id == accepted_submitted.proposal.id)
        .expect("accepted followup proposal must still exist");
    assert_eq!(accepted_proposal.state, boss_protocol::ProposalState::Proposed);
    assert_eq!(db.get_attention_group(&live_group.id).unwrap().state, "open");
    assert_eq!(db.get_attention_group(&live_followup_group.id).unwrap().state, "open");
    assert_eq!(db.get_attention_group(&postmortem_question.id).unwrap().state, "open");
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let recovered = db.submit_resolved_question_groups(&checker).unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered.into_iter().next().unwrap().unwrap().group.state, "actioned");
    assert_eq!(
        db.get_attention_group(&all_answered_group.id).unwrap().state,
        "actioned"
    );
}

#[test]
fn answering_all_members_is_consumed_by_automatic_submission() {
    let (db, _product, project_id, task_id) = fixture();
    set_task_pr(&db, &task_id, "https://github.com/spinyfin/mono/pull/42", "in_review");
    let (a1, _) = db
        .create_attention(question_from_task(&project_id, &task_id, "docs/a.md", "Q1"))
        .unwrap();
    let (a2, _) = db
        .create_attention(question_from_task(&project_id, &task_id, "docs/a.md", "Q2"))
        .unwrap();

    let after_one = db
        .answer_attention(&a1.id, Some("first".to_owned()), false, false)
        .unwrap();
    assert_eq!(after_one.state, "partially_answered");
    let after_all = db
        .answer_attention(&a2.id, Some("second".to_owned()), false, false)
        .unwrap();
    assert_eq!(after_all.state, "partially_answered");
    assert!(after_all.dismissed_reason.is_none());

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .submit_resolved_question_groups(&checker)
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    assert!(db.submit_resolved_question_groups(&checker).unwrap().is_empty());
    assert_eq!(actioned.group.state, "actioned");
    assert_eq!(actioned.produced_work_item_ids.len(), 1);
}

#[test]
fn mixed_answered_withdrawn_and_dismissed_members_are_submitted() {
    let (db, _product, project_id, task_id) = fixture();
    set_task_pr(&db, &task_id, "https://github.com/spinyfin/mono/pull/43", "in_review");
    let (answered, _) = db
        .create_attention(question_from_task(&project_id, &task_id, "docs/mix.md", "Keep"))
        .unwrap();
    let (withdrawn, _) = db
        .create_attention(question_from_task(&project_id, &task_id, "docs/mix.md", "Drop"))
        .unwrap();

    let (dismissed, _) = db
        .create_attention(question_from_task(&project_id, &task_id, "docs/mix.md", "Reject"))
        .unwrap();
    db.dismiss_attention(&dismissed.id, None).unwrap();
    db.withdraw_attention(&withdrawn.id, None).unwrap();
    let group = db
        .answer_attention(&answered.id, Some("keep it".to_owned()), false, false)
        .unwrap();
    assert_eq!(group.state, "partially_answered");

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let actioned = db
        .submit_resolved_question_groups(&checker)
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    assert_eq!(actioned.group.state, "actioned");
}

#[test]
fn member_closure_records_human_or_policy_on_followup_proposals() {
    for human in [true, false] {
        let (db, _product, _project_id, task_id) = fixture();
        let execution = create_ready_chore_execution(&db, task_id.clone());
        let submitted = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &task_id,
                kind: boss_protocol::ProposalKind::FollowupTask,
                payload_json: r#"{"proposed_name":"auto closed","proposed_description":"d","rationale":"r"}"#,
                idempotency_key: "k-auto-closed",
            })
            .unwrap()
            .unwrap();
        let member = submitted.staged_followup.as_ref().unwrap().0.clone();
        let closed = if human {
            db.dismiss_attention(&member.id, None)
        } else {
            db.withdraw_attention(&member.id, None)
        }
        .unwrap();
        assert_eq!(closed.state, "dismissed");

        let proposals = db.list_worker_proposals_for_work_item(&task_id, None, None).unwrap();
        let updated = proposals
            .into_iter()
            .find(|p| p.id == submitted.proposal.id)
            .expect("proposal must still exist");
        assert_eq!(updated.state, boss_protocol::ProposalState::Rejected);
        assert_eq!(
            updated.decided_by,
            Some(if human {
                boss_protocol::ProposalDecider::Human
            } else {
                boss_protocol::ProposalDecider::Policy
            })
        );
        let expected = if human {
            format!("human dismissed attention group {} without actioning", closed.id)
        } else {
            "auto-closed: all_members_withdrawn".to_owned()
        };
        assert_eq!(updated.decision_reason.as_deref(), Some(expected.as_str()));
    }
}

#[test]
fn parent_close_done_path_dismisses_revision_question_groups() {
    let (db, product_id, project_id, parent_id) = fixture();
    let pr_url = "https://github.com/spinyfin/mono/pull/4118";
    let revision_id = next_id("task");
    let now = now_string();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'done', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![parent_id, pr_url],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (id, product_id, project_id, kind, name, description, status,
                                created_at, updated_at, parent_task_id, autostart, priority, created_via)
             VALUES (?1, ?2, ?3, 'revision', 'PR review findings', '', 'active', ?4, ?4, ?5, 1, 'medium', ?6)",
            rusqlite::params![
                revision_id,
                product_id,
                project_id,
                now,
                parent_id,
                format!("{CREATED_VIA_PR_REVIEW_PREFIX}exec_parent_close")
            ],
        )
        .unwrap();
    }
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision_id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    }
    let (_a, group) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("question")
                .group_key(format!("worker_question|{}", execution.id))
                .association_task_id(&revision_id)
                .source_task_id(&revision_id)
                .source_kind("task_transcript")
                .question_type("yes_no")
                .prompt_text("Still open on the revision?")
                .build(),
        )
        .unwrap();

    {
        let mut conn = db.connect().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let rev = query_task(&tx, &revision_id).unwrap().expect("revision");
        let mut pending = PendingEvents::new();
        resolve_revision_on_parent_close(
            &mut pending,
            &tx,
            &rev,
            &parent_id,
            &now_string(),
            "test",
            "parent_close_sweep",
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let updated_rev = read_task(&db, &revision_id);
    assert_eq!(updated_rev.status, TaskStatus::Done);
    let closed = db.get_attention_group(&group.id).unwrap();
    assert_eq!(closed.state, "dismissed");
    assert_eq!(
        closed.dismissed_reason.as_deref(),
        Some(attentions::lifecycle::REASON_SOURCE_TASK_DONE)
    );
}

#[test]
fn worker_pr_completion_dismisses_design_doc_question_groups() {
    let (db, product_id, project_id, _task) = fixture();
    let design_task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id)
                .project_id(project_id.clone())
                .name("Write design")
                .build(),
        )
        .unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/9101";
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'design', status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![design_task.id, pr_url],
        )
        .unwrap();
    }
    let (_a, group) = db
        .create_attention(question_from_task(
            &project_id,
            &design_task.id,
            "docs/design.md",
            "Design Q",
        ))
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(design_task.id.clone())
                .kind(ExecutionKind::ProjectDesign)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'waiting_human' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    }

    db.record_worker_pr_completion(&execution.id, pr_url, None, None, WorkerPrCompletionTarget::Done, None)
        .unwrap();

    let closed = db.get_attention_group(&group.id).unwrap();
    assert_eq!(closed.state, "dismissed");
    assert_eq!(
        closed.dismissed_reason.as_deref(),
        Some(attentions::lifecycle::REASON_DESIGN_PR_MERGED)
    );
}

#[test]
fn submission_probe_does_not_hold_the_database_write_lock_and_preserves_failed_answers() {
    struct Probe<'a>(&'a WorkDb);
    impl PrStateChecker for Probe<'_> {
        fn check(&self, _: &str) -> anyhow::Result<PrOpenState> {
            let conn = self.0.connect()?;
            conn.busy_timeout(std::time::Duration::ZERO)?;
            conn.execute_batch("BEGIN IMMEDIATE; COMMIT")?;
            anyhow::bail!("probe unavailable")
        }
    }
    let (db, _, project, task) = fixture();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/example/repo/pull/1', status = 'in_review' WHERE id = ?1",
            [&task],
        )
        .unwrap();
    let mut input = question(&project, "docs/probe.md", "Which layout?");
    input.source_task_id = Some(task);
    let (member, group) = db.create_attention(input).unwrap();
    db.answer_attention(&member.id, Some("Columns".into()), false, false)
        .unwrap();
    let error = db
        .action_attention_group(&group.id, false, &Default::default(), &Probe(&db))
        .unwrap_err();
    assert!(error.to_string().contains("probe unavailable"), "{error:#}");
    assert_eq!(db.get_attention_group(&group.id).unwrap().state, "partially_answered");
    assert_eq!(
        db.list_attentions_for_group(&group.id).unwrap()[0].answer.as_deref(),
        Some("Columns")
    );
}

#[test]
fn answer_actor_upgrade_preserves_legacy_answers_and_non_owner_authority() {
    let (_dir, db) = crate::test_support::open_db();
    let product = create_test_product(&db);
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Answers")
                .no_design_task(true)
                .build(),
        )
        .unwrap()
        .id;
    let (member, group) = db
        .create_attention(question(&project, "docs/actor.md", "Which layout?"))
        .unwrap();
    db.answer_attention(&member.id, Some("Columns".into()), false, false)
        .unwrap();
    let path = db.path().to_path_buf();
    db.connect()
        .unwrap()
        .execute_batch(
            "ALTER TABLE attentions DROP COLUMN answer_actor;
         DELETE FROM schema_migrations WHERE id = '20261202_1300_attention_answer_actor';",
        )
        .unwrap();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    assert_eq!(db.attention_submission_actor(&group.id).unwrap(), "human");
    assert_eq!(
        db.list_attentions_for_group(&group.id).unwrap()[0].answer.as_deref(),
        Some("Columns")
    );
    db.answer_attention_as_actor(&member.id, Some("Rows".into()), false, false, "engine")
        .unwrap();
    assert_eq!(db.attention_submission_actor(&group.id).unwrap(), "engine");
}
