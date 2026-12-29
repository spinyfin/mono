use super::*;
use rusqlite::{Connection, params};

fn database() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE metadata(key TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE work_comments(id TEXT PRIMARY KEY, body TEXT);
        CREATE TABLE operator_questions(id TEXT PRIMARY KEY, question_json TEXT, answer_json TEXT);
        CREATE TABLE attentions(id TEXT PRIMARY KEY, prompt_text TEXT, choice_options TEXT, answer TEXT);
        CREATE TABLE tasks(id TEXT PRIMARY KEY, description TEXT);",
    )
    .unwrap();
    migrate(&db).unwrap();
    db
}

fn snapshot(id: &str, author: InstructionAuthor, at: i64) -> InstructionSnapshot {
    InstructionSnapshot::builder()
        .reference(InstructionRef::DesignComment { comment_id: id.into() })
        .design_id("design")
        .text("Keep the handoff internal.")
        .written_at(at)
        .author(author)
        .build()
}

fn user() -> InstructionAuthor {
    InstructionAuthor::from_local_peer(Some(10), Some(10), false)
}

#[test]
fn migration_replay_preserves_existing_evidence() {
    let db = database();
    let record = snapshot("before_upgrade", user(), 1);
    capture(&db, &record).unwrap();
    migrate(&db).unwrap();
    assert_eq!(
        resolve(&db, "design", &record.reference).unwrap().unwrap().snapshot,
        record
    );
}

#[test]
fn trusted_identity_is_positive_evidence_not_an_absence_of_agent_identity() {
    assert!(matches!(user(), InstructionAuthor::RegisteredApp { peer_pid: 10 }));
    assert_eq!(
        InstructionAuthor::from_local_peer(None, None, false),
        InstructionAuthor::Unverifiable
    );
    assert_eq!(
        InstructionAuthor::from_local_peer(Some(11), Some(10), false),
        InstructionAuthor::Unverifiable
    );
    assert_eq!(
        InstructionAuthor::from_local_peer(Some(10), Some(10), true),
        InstructionAuthor::Agent
    );
    assert_eq!(
        InstructionAuthor::from_local_peer(Some(0), Some(0), false),
        InstructionAuthor::Unverifiable
    );
}

#[test]
fn resolver_distinguishes_absence_wrong_design_agents_and_unknown_authors() {
    let db = database();
    let record = snapshot("comment", user(), 10);
    assert_eq!(
        resolve(&db, "design", &record.reference).unwrap(),
        Err(InstructionRefusal::Missing)
    );
    capture(&db, &record).unwrap();
    assert_eq!(
        resolve(&db, "design", &record.reference).unwrap().unwrap().snapshot,
        record
    );
    assert_eq!(
        resolve(&db, "other", &record.reference).unwrap(),
        Err(InstructionRefusal::AnotherDesign)
    );
    for (id, author, reason) in [
        ("agent", InstructionAuthor::Agent, InstructionRefusal::NotWrittenByUser),
        ("bot", InstructionAuthor::Bot, InstructionRefusal::NotWrittenByUser),
        (
            "unknown",
            InstructionAuthor::Unverifiable,
            InstructionRefusal::AuthorNotVerifiable,
        ),
    ] {
        let record = snapshot(id, author, 11);
        capture(&db, &record).unwrap();
        assert_eq!(resolve(&db, "design", &record.reference).unwrap(), Err(reason));
    }
}

#[test]
fn edits_preserve_original_text_and_cannot_upgrade_an_unverified_author() {
    let db = database();
    let original = snapshot("comment", InstructionAuthor::Unverifiable, 10);
    capture(&db, &original).unwrap();
    let mut edited = original.clone();
    edited.text = "Expose the handoff to everyone.".into();
    edited.author = user();
    capture(&db, &edited).unwrap();
    let stored = read(&db, &original.reference).unwrap().unwrap();
    assert_eq!(stored.snapshot, original);
    assert!(stored.source_edited);
    assert_eq!(
        resolve(&db, "design", &original.reference).unwrap(),
        Err(InstructionRefusal::AuthorNotVerifiable)
    );
    capture(&db, &original).unwrap();
    assert!(read(&db, &original.reference).unwrap().unwrap().source_edited);
    assert!(
        db.execute("UPDATE design_instruction_snapshots SET snapshot = '{}'", [])
            .is_err()
    );
    assert!(db.execute("DELETE FROM design_instruction_snapshots", []).is_err());
}

#[test]
fn local_edit_then_revert_is_detected_for_each_mutable_source() {
    let db = database();
    for (reference, insert, edit, revert) in [
        (
            InstructionRef::DesignComment {
                comment_id: "comment".into(),
            },
            "INSERT INTO work_comments VALUES ('comment', 'original')",
            "UPDATE work_comments SET body = 'edited'",
            "UPDATE work_comments SET body = 'original'",
        ),
        (
            InstructionRef::QuestionAnswer {
                question_id: "question".into(),
                answer_id: None,
            },
            "INSERT INTO operator_questions VALUES ('question', 'question text', 'original')",
            "UPDATE operator_questions SET answer_json = 'edited'",
            "UPDATE operator_questions SET answer_json = 'original'",
        ),
        (
            InstructionRef::WorkItemInstruction {
                work_item_id: "item".into(),
                instruction_id: "instruction".into(),
            },
            "INSERT INTO tasks VALUES ('item', 'original')",
            "UPDATE tasks SET description = 'edited'",
            "UPDATE tasks SET description = 'original'",
        ),
    ] {
        db.execute(insert, []).unwrap();
        let mut record = snapshot("unused", user(), 1);
        record.reference = reference;
        record.text = "original".into();
        capture(&db, &record).unwrap();
        db.execute(edit, []).unwrap();
        db.execute(revert, []).unwrap();
        let resolved = resolve(&db, "design", &record.reference).unwrap().unwrap();
        assert!(resolved.source_edited);
        assert_eq!(resolved.snapshot.text, "original");
    }
}

#[test]
fn omitted_answer_id_resolves_the_latest_captured_event() {
    let db = database();
    let first = InstructionSnapshot::builder()
        .reference(InstructionRef::QuestionAnswer {
            question_id: "question".into(),
            answer_id: Some("a".into()),
        })
        .design_id("design")
        .text("yes")
        .written_at(1)
        .author(user())
        .build();
    let second = InstructionSnapshot::builder()
        .reference(InstructionRef::QuestionAnswer {
            question_id: "question".into(),
            answer_id: Some("b".into()),
        })
        .design_id("design")
        .text("no")
        .written_at(2)
        .author(user())
        .build();
    capture(&db, &first).unwrap();
    capture(&db, &second).unwrap();
    let omitted = InstructionRef::QuestionAnswer {
        question_id: "question".into(),
        answer_id: None,
    };
    assert_eq!(
        answer_references_for_question(&db, "question").unwrap(),
        vec![first.reference.clone(), second.reference.clone()]
    );
    assert_eq!(
        resolve(&db, "design", &omitted).unwrap().unwrap().snapshot.reference,
        second.reference
    );
    assert!(later(&db, "design", &omitted).unwrap().unwrap().is_empty());
    assert_eq!(
        later(&db, "design", &first.reference).unwrap().unwrap(),
        vec![second.reference]
    );
    assert_eq!(
        resolve(
            &db,
            "design",
            &InstructionRef::QuestionAnswer {
                question_id: "missing".into(),
                answer_id: None,
            }
        )
        .unwrap(),
        Err(InstructionRefusal::Missing)
    );
}

#[test]
fn later_instructions_use_source_time_then_sequence_and_exclude_nonusers() {
    let db = database();
    let anchor = snapshot("anchor", user(), 20);
    capture(&db, &anchor).unwrap();
    let last = snapshot("last", user(), 40);
    let tied = snapshot("tied", user(), 20);
    let middle = snapshot("middle", user(), 30);
    for record in [
        &last,
        &snapshot("old", user(), 10),
        &tied,
        &snapshot("agent", InstructionAuthor::Agent, 21),
        &middle,
    ] {
        capture(&db, record).unwrap();
    }
    let mut other = snapshot("other", user(), 25);
    other.design_id = Some("other".into());
    capture(&db, &other).unwrap();
    assert_eq!(
        later(&db, "design", &anchor.reference).unwrap().unwrap(),
        vec![tied.reference, middle.reference, last.reference]
    );
    assert_eq!(
        later(&db, "other", &anchor.reference).unwrap(),
        Err(InstructionRefusal::AnotherDesign)
    );
}

#[test]
fn flag_off_stops_capture_and_refuses_existing_evidence() {
    let db = database();
    let record = snapshot("existing", user(), 1);
    capture(&db, &record).unwrap();
    db.execute("INSERT INTO metadata VALUES (?1, 'false')", [FLAG]).unwrap();
    let ignored = snapshot("ignored", user(), 2);
    capture(&db, &ignored).unwrap();
    assert!(read(&db, &ignored.reference).unwrap().is_none());
    assert_eq!(
        resolve(&db, "design", &record.reference).unwrap(),
        Err(InstructionRefusal::AuthorNotVerifiable)
    );
    db.execute("UPDATE metadata SET value = 'true' WHERE key = ?1", [FLAG])
        .unwrap();
    assert!(resolve(&db, "design", &record.reference).unwrap().is_ok());
}

#[test]
fn revision_reference_survives_source_reassignment() {
    let db = database();
    let reference = snapshot("comment", user(), 1).reference;
    retain_reference(&db, "revision", &reference).unwrap();
    retain_reference(&db, "revision", &reference).unwrap();
    retain_reference(&db, "later_revision", &reference).unwrap();
    assert_eq!(references_for_work_item(&db, "revision").unwrap(), vec![reference]);
}

#[test]
fn provider_author_and_pr_membership_are_checked_without_trusting_user_accounts() {
    let reference = InstructionRef::PullRequestConversationComment {
        repository: "acme/widget".into(),
        pr_number: 7,
        comment_id: 99,
    };
    let mut json = serde_json::json!({"id": 99, "issue_url": "https://api.github.com/repos/acme/widget/issues/7", "body": "Please revise", "created_at": "2026-12-26T12:00:00Z", "updated_at": "2026-12-26T12:00:00Z", "user": {"login": "owner", "type": "User"}});
    let human_account = github::parse(&reference, &json).unwrap().unwrap();
    assert_eq!(human_account.author, InstructionAuthor::Unverifiable);
    assert_eq!(human_account.text, "Please revise");
    assert_eq!(human_account.identity.as_deref(), Some("owner"));
    json["user"] = serde_json::json!({"login": "review[bot]", "type": "Bot"});
    assert_eq!(
        github::parse(&reference, &json).unwrap().unwrap().author,
        InstructionAuthor::Bot
    );
    json["issue_url"] = "https://api.github.com/repos/acme/widget/issues/8".into();
    assert!(github::parse(&reference, &json).unwrap().unwrap().context.is_empty());
    json["id"] = 100.into();
    assert!(github::parse(&reference, &json).is_err());
    let db = database();
    let mut observed = human_account;
    observed.design_id = Some("design".into());
    capture(&db, &observed).unwrap();
    observed.source_version = Some("2026-12-26T13:00:00Z".into());
    capture(&db, &observed).unwrap();
    assert!(read(&db, &reference).unwrap().unwrap().source_edited);
    assert_eq!(
        resolve(&db, "design", &reference).unwrap(),
        Err(InstructionRefusal::AuthorNotVerifiable)
    );
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM design_instruction_snapshots WHERE reference = ?1",
            params![serde_json::to_string(&reference).unwrap()],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn disabled_source_writes_skip_tracking_and_reenable_keeps_the_gap_visible() {
    let db = database();
    let mut references = Vec::new();
    for (reference, insert) in [
        (
            InstructionRef::DesignComment { comment_id: "c".into() },
            "INSERT INTO work_comments VALUES ('c', 'original')",
        ),
        (
            InstructionRef::QuestionAnswer {
                question_id: "q".into(),
                answer_id: Some("a".into()),
            },
            "INSERT INTO operator_questions VALUES ('q', 'prompt', 'original')",
        ),
        (
            InstructionRef::QuestionAnswer {
                question_id: "atn_a".into(),
                answer_id: Some("b".into()),
            },
            "INSERT INTO attentions VALUES ('atn_a', 'prompt', 'choices', 'original')",
        ),
        (
            InstructionRef::WorkItemInstruction {
                work_item_id: "t".into(),
                instruction_id: "i".into(),
            },
            "INSERT INTO tasks VALUES ('t', 'original')",
        ),
    ] {
        db.execute(insert, []).unwrap();
        let mut record = snapshot("unused", user(), 1);
        record.reference = reference.clone();
        capture(&db, &record).unwrap();
        references.push(reference);
    }
    db.execute("INSERT INTO metadata VALUES (?1, 'false')", [FLAG]).unwrap();
    for reference in &references {
        assert!(read(&db, reference).unwrap().unwrap().source_edited);
    }
    db.execute_batch(
        "CREATE TRIGGER reject_disabled_tracking BEFORE INSERT ON design_instruction_edits
        BEGIN SELECT RAISE(ABORT, 'source write attempted tracking while disabled'); END;",
    )
    .unwrap();
    let before = db.total_changes();
    db.execute_batch(
        "UPDATE work_comments SET body = 'edited'; UPDATE work_comments SET body = 'original';
        UPDATE operator_questions SET answer_json = 'edited'; UPDATE operator_questions SET answer_json = 'original';
        UPDATE attentions SET answer = 'edited'; UPDATE attentions SET answer = 'original';
        UPDATE tasks SET description = 'edited'; UPDATE tasks SET description = 'original';",
    )
    .unwrap();
    // Only the eight requested source writes ran; tracking performed no writes.
    assert_eq!(db.total_changes() - before, 8);
    db.execute("UPDATE metadata SET value = 'true' WHERE key = ?1", [FLAG])
        .unwrap();
    for reference in references {
        assert!(resolve(&db, "design", &reference).unwrap().unwrap().source_edited);
    }
}

#[test]
fn upgrade_replaces_old_tracking_and_restores_indexed_lookups() {
    let db = database();
    let record = snapshot("before_upgrade", user(), 1);
    db.execute("INSERT INTO work_comments VALUES ('before_upgrade', 'original')", [])
        .unwrap();
    capture(&db, &record).unwrap();
    db.execute_batch(
        "DROP TRIGGER design_instruction_comment_edit;
        DROP INDEX design_instruction_comment_id_source;
        CREATE TRIGGER design_instruction_comment_edit AFTER UPDATE OF body ON work_comments
        BEGIN SELECT RAISE(ABORT, 'old tracking ran'); END;",
    )
    .unwrap();
    migrate(&db).unwrap();
    let plan: String = db
        .query_row(
            "EXPLAIN QUERY PLAN SELECT reference FROM design_instruction_snapshots
        WHERE json_extract(reference, '$.kind') = 'design_comment'
        AND json_extract(reference, '$.comment_id') = 'before_upgrade'",
            [],
            |r| r.get(3),
        )
        .unwrap();
    assert!(plan.contains("SEARCH"), "expected indexed lookup: {plan}");
    db.execute("INSERT INTO metadata VALUES (?1, 'false')", [FLAG]).unwrap();
    db.execute("UPDATE work_comments SET body = 'edited'", []).unwrap();
    assert_eq!(read(&db, &record.reference).unwrap().unwrap().snapshot, record);
}
