use super::*;
use crate::revise_doc::tests::{make_comment, mem_db, seed_design_owned_artifact};

fn document_answer(db: &WorkDb) -> (String, String, String) {
    let (design, artifact) = seed_design_owned_artifact(db);
    db.update_work_item(
        &design.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/o/r/pull/1".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let comment = make_comment(db, &artifact, "delta-only");
    db.set_comment_intent(&comment.id, "question", 0.9).unwrap();
    db.transition_comment_to_answering(&comment.id).unwrap();
    let run = db
        .create_answer_agent_run(&comment.id, "pr_doc", &artifact, "v0", 0)
        .unwrap();
    let execution = db.create_answer_agent_execution(&comment.id, REPO).unwrap();
    db.bind_answer_agent_run_execution(&run.id, &execution.id).unwrap();
    let mut edit = proposal();
    edit.instruction
        .push_str(" Also update the rollout and cost sections to agree.");
    let answer = db
        .apply_answer_agent_reply(
            &execution.id,
            "Explain the cost and update both related sections.",
            Some(edit.clone()),
            None,
        )
        .unwrap();
    assert_eq!(answer.status, "answered");
    let entries = db.list_comment_thread_entries(&comment.id).unwrap();
    assert_eq!(entries[0].proposed_edit.as_ref().unwrap().proposal, edit);
    (design.id, comment.id, entries[0].id.clone())
}

#[test]
fn remote_document_reply_keeps_the_proposal_and_replays_as_one_approval() {
    let db = mem_db();
    let (design, artifact) = seed_design_owned_artifact(&db);
    db.update_work_item(
        &design.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/o/r/pull/1".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let comment = make_comment(&db, &artifact, "delta-only");
    db.set_comment_intent(&comment.id, "question", 0.9).unwrap();
    db.transition_comment_to_answering(&comment.id).unwrap();
    let run = db
        .create_answer_agent_run(&comment.id, "pr_doc", &artifact, "v0", 0)
        .unwrap();
    let execution = db.create_answer_agent_execution(&comment.id, REPO).unwrap();
    db.bind_answer_agent_run_execution(&run.id, &execution.id).unwrap();
    let application = SpokeWriteApplication {
        key: "doc-remote-reply",
        host_id: "host-1",
        contract: "answer-reply",
    };
    let edit = proposal();
    for _ in 0..2 {
        db.apply_answer_agent_reply(
            &execution.id,
            "Explain the cost and update both related sections.",
            Some(edit.clone()),
            Some(application),
        )
        .unwrap();
    }
    let entries = db.list_comment_thread_entries(&comment.id).unwrap();
    assert_eq!(entries.len(), 1);
    let stored = entries[0].proposed_edit.as_ref().unwrap();
    assert_eq!(stored.state, ProposedEditState::Proposed);
    assert_eq!(stored.proposal, edit);
    let before = task_count(&db);
    let ReviseDocOutcome::Created { task_id, .. } =
        db.approve_proposed_edit(&entries[0].id, None, &open(), ACTOR).unwrap()
    else {
        panic!("expected revision")
    };
    assert!(
        matches!(db.approve_proposed_edit(&entries[0].id, None, &open(), ACTOR).unwrap(), ReviseDocOutcome::AlreadyInFlight { task_id: id } if id == task_id)
    );
    assert_eq!(task_count(&db), before + 1);
}

#[test]
fn document_approval_preserves_complete_instruction_replacements_and_thread_and_is_idempotent() {
    let db = mem_db();
    let (_, comment, entry) = document_answer(&db);
    let before = task_count(&db);
    let ReviseDocOutcome::Created {
        task_id,
        task_kind,
        addressed_comment_ids,
        ..
    } = db.approve_proposed_edit(&entry, None, &open(), ACTOR).unwrap()
    else {
        panic!("expected revision")
    };
    assert_eq!(task_kind, "revision");
    assert_eq!(addressed_comment_ids, vec![comment.clone()]);
    let WorkItem::Task(task) = db.get_work_item(&task_id).unwrap() else {
        panic!("expected task")
    };
    for text in [
        "Also update the rollout and cost sections",
        "docs/design.md",
        "delta-only",
        "change-proportional",
        "please change delta-only",
        "Explain the cost and update both related sections.",
        &comment,
        &entry,
    ] {
        assert!(
            task.description.contains(text),
            "missing {text} from {}",
            task.description
        );
    }
    assert_eq!(
        task.description
            .matches("Explain the cost and update both related sections.")
            .count(),
        1,
        "the original answer must appear once: {}",
        task.description
    );
    assert!(
        matches!(db.approve_proposed_edit(&entry, None, &open(), ACTOR).unwrap(), ReviseDocOutcome::AlreadyInFlight { task_id: id } if id == task_id)
    );
    assert_eq!(task_count(&db), before + 1);
    let edit = stored(&db, &comment);
    assert_eq!(edit.state, ProposedEditState::Approved);
    assert_eq!(edit.revision_id.as_deref(), Some(task_id.as_str()));
    assert!(edit.revision_status.is_some());
    assert!(edit.revision_product_id.is_some());
}

#[test]
fn edited_document_approval_uses_the_owners_instruction() {
    let db = mem_db();
    let (_, comment, entry) = document_answer(&db);
    let instruction = "Update the cost and rollout sections, with an explicit migration example.";
    let ReviseDocOutcome::Created { task_id, .. } = db
        .approve_proposed_edit(&entry, Some(instruction.into()), &open(), ACTOR)
        .unwrap()
    else {
        panic!("expected revision")
    };
    let WorkItem::Task(task) = db.get_work_item(&task_id).unwrap() else {
        panic!("expected task")
    };
    assert!(task.description.contains(instruction));
    assert!(!task.description.contains("Also update the rollout"));
    assert_eq!(stored(&db, &comment).proposal.instruction, instruction);
}

#[test]
fn document_dismissal_and_followup_remove_unapproved_actions() {
    let db = mem_db();
    let (_, comment, entry) = document_answer(&db);
    db.dismiss_proposed_edit(&entry).unwrap();
    assert_eq!(stored(&db, &comment).state, ProposedEditState::Dismissed);
    assert!(db.approve_proposed_edit(&entry, None, &open(), ACTOR).is_err());
    let db = mem_db();
    let (_, comment, entry) = document_answer(&db);
    db.transition_comment_to_awaiting_followup(&comment).unwrap();
    assert_eq!(stored(&db, &comment).state, ProposedEditState::Superseded);
    assert!(db.approve_proposed_edit(&entry, None, &open(), ACTOR).is_err());
}

#[test]
fn document_approval_after_merge_or_close_creates_one_chore() {
    for (state, already_merged) in [
        (PrOpenState::Merged, false),
        (PrOpenState::ClosedUnmerged, false),
        (PrOpenState::Merged, true),
    ] {
        let db = mem_db();
        let (design, comment, entry) = document_answer(&db);
        if already_merged {
            db.update_work_item(
                &design,
                WorkItemPatch {
                    status: Some("done".into()),
                    ..WorkItemPatch::default()
                },
            )
            .unwrap();
        }
        let checker = FakePrStateChecker::always(state);
        let before = task_count(&db);
        let ReviseDocOutcome::Created {
            task_id,
            task_kind,
            pr_url,
            ..
        } = db.approve_proposed_edit(&entry, None, &checker, ACTOR).unwrap()
        else {
            panic!("expected chore")
        };
        assert_eq!(task_kind, "chore");
        assert!(pr_url.is_none());
        assert!(
            matches!(db.approve_proposed_edit(&entry, None, &checker, ACTOR).unwrap(), ReviseDocOutcome::AlreadyInFlight { task_id: id } if id == task_id)
        );
        assert_eq!(task_count(&db), before + 1);
        assert_eq!(stored(&db, &comment).revision_id, Some(task_id));
    }
}

#[test]
fn failed_document_approval_rolls_back_and_can_be_retried() {
    let db = mem_db();
    let (_, comment, entry) = document_answer(&db);
    let before = task_count(&db);
    db.connect().unwrap().execute_batch("CREATE TRIGGER reject_revision BEFORE INSERT ON tasks WHEN NEW.kind = 'revision' BEGIN SELECT RAISE(ABORT, 'injected insert failure'); END;").unwrap();
    let error = db
        .approve_proposed_edit(&entry, Some("Edited instruction".into()), &open(), ACTOR)
        .unwrap_err();
    assert!(format!("{error:#}").contains("injected insert failure"));
    assert_eq!(task_count(&db), before);
    let failed = db
        .record_document_approval_failed(&entry, "injected insert failure")
        .unwrap()
        .unwrap();
    assert_eq!(failed.revise_error.as_deref(), Some("injected insert failure"));
    assert_eq!(stored(&db, &comment).state, ProposedEditState::Proposed);
    assert_eq!(db.get_comment(&comment).unwrap().unwrap().status, "answered");
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_revision")
        .unwrap();
    assert!(matches!(
        db.approve_proposed_edit(&entry, None, &open(), ACTOR).unwrap(),
        ReviseDocOutcome::Created { .. }
    ));
    assert_eq!(task_count(&db), before + 1);
    assert!(
        db.record_document_approval_failed(&entry, "late error")
            .unwrap()
            .is_none()
    );
    assert!(db.get_comment(&comment).unwrap().unwrap().revise_error.is_none());
}

#[test]
fn concurrent_document_approvals_create_only_one_revision() {
    let db = Arc::new(mem_db());
    let (_, _, entry) = document_answer(&db);
    let before = task_count(&db);
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let db = Arc::clone(&db);
            let barrier = Arc::clone(&barrier);
            let entry = entry.clone();
            std::thread::spawn(move || {
                barrier.wait();
                db.approve_proposed_edit(&entry, None, &open(), ACTOR).unwrap()
            })
        })
        .collect();
    let ids: Vec<_> = handles
        .into_iter()
        .map(|handle| match handle.join().unwrap() {
            ReviseDocOutcome::Created { task_id, .. } | ReviseDocOutcome::AlreadyInFlight { task_id } => task_id,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(ids[0], ids[1]);
    assert_eq!(task_count(&db), before + 1);
}
