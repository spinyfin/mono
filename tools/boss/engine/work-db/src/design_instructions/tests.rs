use super::*;
use crate::revise_doc::tests::{mem_db, open_checker, seed_design_owned_artifact};
use boss_protocol::{
    CommentAnchor, OperatorAnswer, OperatorAnswerType, OperatorQuestion, ReviseDocInput, ReviseDocOutcome,
};

fn answer_reference(db: &WorkDb, id: &str) -> InstructionRef {
    db.captured_answer_references(id)
        .unwrap()
        .pop()
        .expect("captured answer")
}

fn question_only(id: &str) -> InstructionRef {
    InstructionRef::QuestionAnswer {
        question_id: id.to_owned(),
        answer_id: None,
    }
}

fn answer_snapshot_count(db: &WorkDb, question_id: &str) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM design_instruction_snapshots
             WHERE json_extract(reference, '$.kind') = 'question_answer'
               AND json_extract(reference, '$.question_id') = ?1",
            [question_id],
            |r| r.get(0),
        )
        .unwrap()
}

fn author() -> InstructionAuthor {
    InstructionAuthor::from_local_peer(Some(17), Some(17), false)
}

fn comment(db: &WorkDb, artifact: &str, author: InstructionAuthor) -> WorkComment {
    db.create_comment_with_instruction_author(
        CreateCommentInput {
            artifact_kind: "pr_doc".into(),
            artifact_id: artifact.into(),
            doc_version: "version".into(),
            anchor: CommentAnchor {
                exact: "handoff".into(),
                prefix: String::new(),
                suffix: String::new(),
            },
            body: "Keep the handoff internal.".into(),
            // Deliberately identical for genuine, agent, and unverified callers.
            author: "user:owner".into(),
            plain_text_projection_version: 1,
        },
        None,
        author,
    )
    .unwrap()
}

fn reference(comment: &WorkComment) -> InstructionRef {
    InstructionRef::DesignComment {
        comment_id: comment.id.clone(),
    }
}

#[tokio::test]
async fn investigation_document_in_the_same_project_is_not_the_design_document() {
    let db = mem_db();
    let (design, _) = seed_design_owned_artifact(&db);
    let investigation = db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(&design.product_id)
                .project_id(design.project_id.as_ref().unwrap())
                .name("Investigate coordinator memory")
                .build(),
        )
        .unwrap();
    db.set_task_doc_pointer(
        &investigation.id,
        Some("git@github.com:o/r.git"),
        Some("main"),
        Some("docs/investigation.md"),
    )
    .unwrap();
    let comment = comment(
        &db,
        "pr_doc:git@github.com:o/r.git:main:docs/investigation.md",
        author(),
    );
    assert_eq!(
        db.resolve_design_instruction(&design.id, &reference(&comment))
            .await
            .unwrap(),
        Err(InstructionRefusal::AnotherDesign)
    );
}

#[tokio::test]
async fn genuine_comment_resolves_but_spoofed_legacy_missing_and_other_design_do_not() {
    let db = mem_db();
    let (design, artifact) = seed_design_owned_artifact(&db);
    let genuine = comment(&db, &artifact, author());
    let resolved = db
        .resolve_design_instruction(&design.id, &reference(&genuine))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.snapshot.text, genuine.body);
    assert_eq!(resolved.snapshot.written_at.to_string(), genuine.created_at);
    assert!(!resolved.source_edited);
    assert_eq!(
        db.resolve_design_instruction("another_design", &reference(&genuine))
            .await
            .unwrap(),
        Err(InstructionRefusal::AnotherDesign)
    );
    db.connect()
        .unwrap()
        .execute("DELETE FROM work_comments WHERE id = ?1", [&genuine.id])
        .unwrap();
    assert_eq!(
        db.resolve_design_instruction(&design.id, &reference(&genuine))
            .await
            .unwrap(),
        Err(InstructionRefusal::Missing)
    );
    let agent = comment(&db, &artifact, InstructionAuthor::Agent);
    assert_eq!(
        db.resolve_design_instruction(&design.id, &reference(&agent))
            .await
            .unwrap(),
        Err(InstructionRefusal::NotWrittenByUser)
    );
    let unknown = comment(&db, &artifact, InstructionAuthor::Unverifiable);
    assert_eq!(
        db.resolve_design_instruction(&design.id, &reference(&unknown))
            .await
            .unwrap(),
        Err(InstructionRefusal::AuthorNotVerifiable)
    );
    db.set_verified_design_instructions_enabled(false).unwrap();
    let legacy = comment(&db, &artifact, author());
    db.set_verified_design_instructions_enabled(true).unwrap();
    assert_eq!(
        db.resolve_design_instruction(&design.id, &reference(&legacy))
            .await
            .unwrap(),
        Err(InstructionRefusal::AuthorNotVerifiable)
    );
    assert_eq!(
        db.resolve_design_instruction(
            &design.id,
            &InstructionRef::DesignComment {
                comment_id: "missing".into()
            }
        )
        .await
        .unwrap(),
        Err(InstructionRefusal::Missing)
    );
}

#[tokio::test]
async fn comment_edit_and_revert_leave_the_snapshot_intact() {
    let db = mem_db();
    let (design, artifact) = seed_design_owned_artifact(&db);
    let original = comment(&db, &artifact, author());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_comments SET body = 'Show the handoff in the app' WHERE id = ?1",
            [&original.id],
        )
        .unwrap();
    let resolved = db
        .resolve_design_instruction(&design.id, &reference(&original))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.snapshot.text, original.body);
    assert!(resolved.source_edited);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_comments SET body = ?2 WHERE id = ?1",
            params![original.id, original.body],
        )
        .unwrap();
    assert!(
        db.resolve_design_instruction(&design.id, &reference(&original))
            .await
            .unwrap()
            .unwrap()
            .source_edited
    );
}

#[tokio::test]
async fn revision_carries_the_original_comment_reference_and_later_list_excludes_agents() {
    let db = mem_db();
    let (design, artifact) = seed_design_owned_artifact(&db);
    db.update_work_item(
        &design.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/o/r/pull/1".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let first = comment(&db, &artifact, author());
    db.set_comment_intent(&first.id, "revision", 0.99).unwrap();
    let result = db
        .revise_doc(
            ReviseDocInput::builder()
                .artifact_kind("pr_doc")
                .artifact_id(&artifact)
                .build(),
            &open_checker(),
        )
        .unwrap();
    let ReviseDocOutcome::Created { task_id, .. } = result else {
        panic!("expected a revision");
    };
    assert!(
        db.instruction_references(&task_id)
            .unwrap()
            .contains(&reference(&first))
    );
    // Status transitions are not text edits.
    assert!(
        !db.resolve_design_instruction(&design.id, &reference(&first))
            .await
            .unwrap()
            .unwrap()
            .source_edited
    );
    comment(&db, &artifact, InstructionAuthor::Agent);
    let second = comment(&db, &artifact, author());
    let later = db
        .later_design_instructions(&design.id, &reference(&first))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        later.iter().map(|r| &r.snapshot.reference).collect::<Vec<_>>(),
        vec![&reference(&second)]
    );
}

#[tokio::test]
async fn description_replacements_preserve_evidence_without_certifying_inherited_text() {
    let db = mem_db();
    let (design, _) = seed_design_owned_artifact(&db);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET description = '' WHERE id = ?1", [&design.id])
        .unwrap();
    db.update_work_item_with_instruction_author(
        &design.id,
        WorkItemPatch {
            description: Some("Keep the handoff internal.".into()),
            ..Default::default()
        },
        "human",
        "rpc:update",
        author(),
    )
    .unwrap();
    let first = db
        .instruction_references(&design.id)
        .unwrap()
        .into_iter()
        .find(|r| {
            evidence::read(&db.connect().unwrap(), r)
                .unwrap()
                .is_some_and(|s| s.snapshot.author == author())
        })
        .unwrap();
    let previous_refs = db.instruction_references(&design.id).unwrap();
    db.update_work_item_with_instruction_author(
        &design.id,
        WorkItemPatch {
            description: Some("Also preserve the coordinator history.".into()),
            ..Default::default()
        },
        "human",
        "rpc:update",
        author(),
    )
    .unwrap();
    let resolved = db
        .resolve_design_instruction(&design.id, &first)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.snapshot.text, "Keep the handoff internal.");
    assert!(resolved.source_edited);
    let later = db.later_design_instructions(&design.id, &first).await.unwrap().unwrap();
    assert!(later.is_empty());
    let unverified = db
        .instruction_references(&design.id)
        .unwrap()
        .into_iter()
        .find(|r| !previous_refs.contains(r))
        .unwrap();
    assert_eq!(
        evidence::read(&db.connect().unwrap(), &unverified)
            .unwrap()
            .unwrap()
            .snapshot
            .text,
        "Also preserve the coordinator history."
    );
    assert_eq!(
        db.resolve_design_instruction(&design.id, &unverified).await.unwrap(),
        Err(InstructionRefusal::AuthorNotVerifiable)
    );
}

#[tokio::test]
async fn question_answer_records_the_choice_and_question_in_the_answer_transaction() {
    let db = mem_db();
    let (design, _) = seed_design_owned_artifact(&db);
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&design.id)
                .kind(ExecutionKind::ProjectDesign)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    let question = OperatorQuestion { text: "Keep the handoff internal?".into(), answer_type: OperatorAnswerType::YesNo, explanation: "Context:\nThe coordinator owns the handoff.\nYes:\nKeep it internal.\nNo:\nShow it to the user.\nRecommendation:\nKeep it internal.".into() };
    crate::pr_flow::insert_question(&db.connect().unwrap(), &execution.id, "proposal", &question).unwrap();
    db.record_worker_awaiting_operator_answer(&execution.id, "Needs a decision", &question)
        .unwrap();
    let question_id = db.list_operator_questions(&design.id).unwrap()[0].question.id.clone();
    let choice = OperatorAnswer::YesNo { value: true };
    db.answer_operator_question_with_flags(
        &question_id,
        choice.clone(),
        &open_checker(),
        "human",
        Some("rpc:answer"),
        crate::AnswerFlags::builder()
            .instruction_author(author())
            .suppress_start(true)
            .candidate_decisions(true)
            .classified_routing(true)
            .owner_approved_ci_rerun(true)
            .post_merge_pr_metadata_followup_completion(true)
            .build(),
    )
    .unwrap();
    let reference = answer_reference(&db, &question_id);
    let resolved = db
        .resolve_design_instruction(&design.id, &reference)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<OperatorAnswer>(&resolved.snapshot.text).unwrap(),
        choice
    );
    assert!(resolved.snapshot.context.contains(&question.text));
    assert!(!resolved.source_edited);
    let from_question = db
        .resolve_design_instruction(&design.id, &question_only(&question_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(from_question.snapshot.reference, reference);
    assert_eq!(from_question.snapshot.text, resolved.snapshot.text);
}

#[tokio::test]
async fn design_attention_answers_keep_exact_free_text_and_detect_replacement() {
    let db = mem_db();
    let (design, _) = seed_design_owned_artifact(&db);
    let (member, _) = db
        .create_attention(
            boss_protocol::CreateAttentionInput::builder()
                .kind("question")
                .group_key("design-instruction-test")
                .association_task_id(&design.id)
                .source_kind("manual")
                .question_type("prompt")
                .prompt_text("Who uses the handoff?")
                .build(),
        )
        .unwrap();
    let text = "No. The handoff is internal.\nNobody will edit shared facts.";
    db.answer_attention_with_instruction_author(&member.id, Some(text.into()), false, false, "human", author())
        .unwrap();
    let reference = answer_reference(&db, &member.id);
    let resolved = db
        .resolve_design_instruction(&design.id, &reference)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.snapshot.text, text);
    assert!(resolved.snapshot.context.contains("Who uses the handoff?"));
    db.answer_attention_with_instruction_author(
        &member.id,
        Some("Expose a screen".into()),
        false,
        false,
        "boss",
        InstructionAuthor::Agent,
    )
    .unwrap();
    let edited = db
        .resolve_design_instruction(&design.id, &reference)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(edited.snapshot.text, text);
    assert!(edited.source_edited);
    for text in ["Keep it private", "Actually, expose it"] {
        db.answer_attention_with_instruction_author(&member.id, Some(text.into()), false, false, "human", author())
            .unwrap();
        let replacement = answer_reference(&db, &member.id);
        assert_ne!(replacement, reference);
        let resolved = db
            .resolve_design_instruction(&design.id, &replacement)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.snapshot.text, text);
        assert!(!resolved.source_edited);
    }
    let later = db
        .later_design_instructions(&design.id, &reference)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        later.iter().map(|r| r.snapshot.text.as_str()).collect::<Vec<_>>(),
        vec!["Keep it private", "Actually, expose it"]
    );
    let latest = db
        .resolve_design_instruction(&design.id, &question_only(&member.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.snapshot.text, "Actually, expose it");
    assert!(!latest.source_edited);
}

#[tokio::test]
async fn creation_records_a_direct_instruction_and_failed_update_records_nothing() {
    let db = mem_db();
    let (design, _) = seed_design_owned_artifact(&db);
    let provenance = crate::work_provenance::CreationProvenance::builder()
        .instruction_author(author())
        .build();
    let task = db
        .create_task_with_creation_provenance(
            CreateTaskInput::builder()
                .product_id(&design.product_id)
                .project_id(design.project_id.as_ref().unwrap())
                .name("Preserve coordinator memory")
                .description("Keep the handoff internal.")
                .build(),
            "human",
            Some("rpc:create"),
            Some(&provenance),
            boss_protocol::CreationTrigger::DirectRequest {
                actor: "human".into(),
                created_via: "app".into(),
            },
        )
        .unwrap();
    let references = db.instruction_references(&task.id).unwrap();
    let first = references.first().unwrap();
    let resolved = db.resolve_design_instruction(&design.id, first).await.unwrap().unwrap();
    assert_eq!(resolved.snapshot.text, "Keep the handoff internal.");
    assert!(
        db.update_work_item_with_instruction_author(
            &task.id,
            WorkItemPatch {
                description: Some("Uncommitted".into()),
                status: Some("not_a_status".into()),
                ..Default::default()
            },
            "human",
            "rpc:update",
            author()
        )
        .is_err()
    );
    assert_eq!(db.instruction_references(&task.id).unwrap(), references);
    assert!(
        !db.resolve_design_instruction(&design.id, first)
            .await
            .unwrap()
            .unwrap()
            .source_edited
    );
}

#[tokio::test]
async fn app_saves_do_not_certify_an_agent_description() {
    let db = mem_db();
    let (design, _) = seed_design_owned_artifact(&db);
    let original = "Agent brief: keep the handoff internal and preserve all history.";
    db.update_work_item_with_instruction_author(
        &design.id,
        WorkItemPatch {
            description: Some(original.into()),
            ..Default::default()
        },
        "boss",
        "rpc:update",
        InstructionAuthor::Agent,
    )
    .unwrap();
    let before = db.instruction_references(&design.id).unwrap();
    db.update_work_item_with_instruction_author(
        &design.id,
        WorkItemPatch {
            description: Some(original.into()),
            name: Some("Renamed design".into()),
            ..Default::default()
        },
        "human",
        "rpc:update",
        author(),
    )
    .unwrap();
    assert_eq!(db.instruction_references(&design.id).unwrap(), before);
    assert_eq!(
        db.get_task_including_deleted(&design.id).unwrap().unwrap().name,
        "Renamed design"
    );
    db.update_work_item_with_instruction_author(
        &design.id,
        WorkItemPatch {
            description: Some(original.replace("all history", "recent history")),
            ..Default::default()
        },
        "human",
        "rpc:update",
        author(),
    )
    .unwrap();
    for reference in db.instruction_references(&design.id).unwrap() {
        assert!(matches!(
            db.resolve_design_instruction(&design.id, &reference).await.unwrap(),
            Err(InstructionRefusal::AuthorNotVerifiable | InstructionRefusal::NotWrittenByUser)
        ));
    }
}

#[tokio::test]
async fn omitted_answer_id_resolves_the_latest_captured_user_answer() {
    let db = mem_db();
    let (design, _) = seed_design_owned_artifact(&db);
    let (member, _) = db
        .create_attention(
            boss_protocol::CreateAttentionInput::builder()
                .kind("question")
                .group_key("id-less-answer-resolve")
                .association_task_id(&design.id)
                .source_kind("manual")
                .question_type("prompt")
                .prompt_text("Who uses the handoff?")
                .build(),
        )
        .unwrap();
    assert_eq!(
        db.resolve_design_instruction(&design.id, &question_only(&member.id))
            .await
            .unwrap(),
        Err(InstructionRefusal::Missing)
    );
    assert_eq!(answer_snapshot_count(&db, &member.id), 0);
    db.answer_attention_with_instruction_author(
        &member.id,
        Some("The coordinator, internally.".into()),
        false,
        false,
        "human",
        author(),
    )
    .unwrap();
    let first = answer_reference(&db, &member.id);
    let captured = answer_snapshot_count(&db, &member.id);
    let resolved = db
        .resolve_design_instruction(&design.id, &question_only(&member.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.snapshot.reference, first);
    assert_eq!(resolved.snapshot.text, "The coordinator, internally.");
    assert!(!resolved.source_edited);
    assert_eq!(answer_snapshot_count(&db, &member.id), captured);
    db.answer_attention_with_instruction_author(
        &member.id,
        Some("Nobody. Keep it private.".into()),
        false,
        false,
        "human",
        author(),
    )
    .unwrap();
    let replacement = answer_reference(&db, &member.id);
    assert_ne!(replacement, first);
    let after_replace = answer_snapshot_count(&db, &member.id);
    let latest = db
        .resolve_design_instruction(&design.id, &question_only(&member.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.snapshot.reference, replacement);
    assert_eq!(latest.snapshot.text, "Nobody. Keep it private.");
    assert!(!latest.source_edited);
    assert_eq!(answer_snapshot_count(&db, &member.id), after_replace);
    let later = db.later_design_instructions(&design.id, &first).await.unwrap().unwrap();
    assert_eq!(
        later.iter().map(|r| r.snapshot.reference.clone()).collect::<Vec<_>>(),
        vec![replacement]
    );
}
