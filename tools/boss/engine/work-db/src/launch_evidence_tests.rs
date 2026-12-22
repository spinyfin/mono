use super::*;
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};

#[test]
fn evidence_preserves_each_launch_and_bounds_prompt_reads() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "Launch evidence");
    let execution = create_ready_chore_execution(&db, &task.id);
    assert_eq!(
        db.launch_evidence(&execution.id, None, 10).unwrap(),
        StoredLaunchEvidence::Missing
    );
    // A legacy assignment alone is not launch-input evidence.
    db.record_execution_launch_config(&execution.id, "codex", "model", None)
        .unwrap();
    assert_eq!(
        db.launch_evidence(&execution.id, None, 10).unwrap(),
        StoredLaunchEvidence::Missing
    );
    let (_, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "repo",
            "lease",
            "workspace",
            "/tmp/launch-evidence",
        )
        .unwrap();
    let mut applications = TreatmentApplications::new();
    applications.insert(
        "terse_worker_output".into(),
        TreatmentApplication::applied(Some("instructions")),
    );
    let options = boss_protocol::LaunchOptionsSummary {
        lean_environment: true,
        codex_background_terminal_timeout_ms: Some(900_000),
        skip_prepush_checkleft_gate: false,
    };
    let instruction_payloads = vec![boss_protocol::LaunchInstructionPayload {
        channel: "developer_instructions".to_owned(),
        payload: "Be concise between tool calls.".to_owned(),
    }];
    let experiment_directives = vec![boss_protocol::LaunchExperimentDirective {
        experiment: "terse_worker_output".to_owned(),
        version: Some("v1".to_owned()),
        directive: "Be concise between tool calls.".to_owned(),
        channel: "developer_instructions".to_owned(),
    }];
    let first = db
        .record_launch_evidence(
            &LaunchEvidenceInput::builder()
                .execution_id(&execution.id)
                .driver("codex")
                .model("model")
                .prompt("first prompt\nλ")
                .arms(r#"{"terse_worker_output":"treatment"}"#)
                .applications(&applications)
                .transport("local")
                .instruction_payload("Be concise between tool calls.")
                .instruction_payloads(&instruction_payloads)
                .experiment_directives(&experiment_directives)
                .launch_options(&options)
                .build(),
        )
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&execution.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Ready)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    let (_, second_run) = db
        .start_execution_run(
            &execution.id,
            "worker-2",
            "repo",
            "lease",
            "workspace",
            "/tmp/launch-evidence",
        )
        .unwrap();
    applications.insert(
        "terse_worker_output".into(),
        TreatmentApplication::not_applied("stopped"),
    );
    let second = db
        .record_launch_evidence(
            &LaunchEvidenceInput::builder()
                .execution_id(&execution.id)
                .driver("codex")
                .model("model")
                .prompt("second prompt")
                .arms(r#"{"terse_worker_output":"stopped"}"#)
                .applications(&applications)
                .transport("ssh")
                .build(),
        )
        .unwrap();
    assert!(second > first);
    // Legacy-ledger bootstrap can encounter already materialized tables.
    migrate(&db.connect().unwrap()).unwrap();
    assert_eq!(
        db.launch_prompt(&execution.id, first, 1024).unwrap(),
        LaunchPrompt::Text("first prompt\nλ".into())
    );
    assert_eq!(
        db.launch_prompt(&execution.id, second, 1024).unwrap(),
        LaunchPrompt::Text("second prompt".into())
    );
    assert!(db.launch_prompt(&execution.id, first, 1).is_err());
    assert_eq!(
        db.launch_prompt("another-execution", first, 1024).unwrap(),
        LaunchPrompt::NotFound
    );
    // Retention drops only prompt bodies, only past the age bound, and is idempotent.
    let created: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT CAST(created_at AS INTEGER) FROM worker_launch_evidence WHERE id = ?1",
            [first],
            |r| r.get(0),
        )
        .unwrap();
    let StoredLaunchEvidence::Recorded(unpruned) = db.launch_evidence(&execution.id, None, 10).unwrap() else {
        panic!("missing launch history")
    };
    assert!(unpruned.iter().all(|launch| launch.prompt_pruned_at.is_none()));
    assert_eq!(db.prune_launch_prompts(created, 10).unwrap(), 0);
    assert_eq!(db.prune_launch_prompts(created + 100, 10).unwrap(), 2);
    assert_eq!(db.prune_launch_prompts(created + 100, 10).unwrap(), 0);
    assert_eq!(db.launch_prompt(&execution.id, first, 1).unwrap(), LaunchPrompt::Pruned);
    let StoredLaunchEvidence::Recorded(kept) = db.launch_evidence(&execution.id, None, 10).unwrap() else {
        panic!("pruning must keep launch history")
    };
    assert_eq!(kept.len(), 2);
    assert!(
        kept.iter()
            .all(|launch| launch.prompt_pruned_at.as_deref() == Some((created + 100).to_string().as_str()))
    );
    assert_eq!(kept[1].prompt_bytes, "first prompt\nλ".len() as u64);
    let StoredLaunchEvidence::Recorded(latest) = db.launch_evidence(&execution.id, None, 1).unwrap() else {
        panic!("missing launch")
    };
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].launch_id, second);
    assert_eq!(latest[0].run_id.as_deref(), Some(second_run.id.as_str()));
    let StoredLaunchEvidence::Recorded(older) = db.launch_evidence(&execution.id, Some(second), 1).unwrap() else {
        panic!("missing first launch")
    };
    assert_eq!(older[0].run_id.as_deref(), Some(run.id.as_str()));
    assert_ne!(run.id, second_run.id);
    assert_eq!(
        older[0].applications["terse_worker_output"],
        TreatmentApplication::applied(Some("instructions"))
    );
    assert_eq!(
        older[0].instruction_payload.as_deref(),
        Some("Be concise between tool calls.")
    );
    assert_eq!(
        older[0].instruction_payloads.as_deref(),
        Some(instruction_payloads.as_slice())
    );
    assert_eq!(
        older[0].experiment_directives.as_deref(),
        Some(experiment_directives.as_slice())
    );
    assert_eq!(older[0].launch_options.as_ref(), Some(&options));
    assert_eq!(latest[0].instruction_payload, None);
    assert_eq!(latest[0].instruction_payloads.as_deref(), Some(&[][..]));
    assert_eq!(latest[0].experiment_directives.as_deref(), Some(&[][..]));
    assert_eq!(latest[0].launch_options, None);
    // Pre-migration rows have NULL in instruction_payloads / experiment_directives
    // and read back as None (distinct from Some([]) on new launches).
    db.connect()
        .unwrap()
        .execute(
            "UPDATE worker_launch_evidence SET instruction_payloads = NULL, experiment_directives = NULL WHERE id = ?1",
            [second],
        )
        .unwrap();
    let StoredLaunchEvidence::Recorded(legacy_latest) = db.launch_evidence(&execution.id, None, 1).unwrap() else {
        panic!("missing legacy launch")
    };
    assert_eq!(legacy_latest[0].instruction_payloads, None);
    assert_eq!(legacy_latest[0].experiment_directives, None);
    // Legacy applications JSON without a channel still parses cleanly.
    let legacy: TreatmentApplications =
        serde_json::from_str(r#"{"a":{"outcome":"applied"},"b":{"outcome":"not_applied","reason":"driver"}}"#).unwrap();
    assert_eq!(legacy["a"], TreatmentApplication::applied(None));
    assert_eq!(legacy["b"], TreatmentApplication::not_applied("driver"));
    assert!(db.launch_evidence(&execution.id, None, 101).is_err());
    assert!(db.launch_evidence(&execution.id, None, 0).is_err());
}

#[test]
fn evidence_requires_all_assigned_outcomes() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "Launch evidence");
    let execution = create_ready_chore_execution(&db, &task.id);
    let applications = TreatmentApplications::new();
    assert!(
        db.record_launch_evidence(
            &LaunchEvidenceInput::builder()
                .execution_id(&execution.id)
                .driver("codex")
                .model("model")
                .prompt("prompt")
                .arms(r#"{"terse_worker_output":"control"}"#)
                .applications(&applications)
                .transport("local")
                .build()
        )
        .is_err()
    );
}

#[test]
fn migration_upgrades_existing_database_without_inventing_history() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "Legacy launch");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "codex", "model", None)
        .unwrap();
    db.connect().unwrap().execute_batch("DROP TABLE worker_launch_evidence; DELETE FROM schema_migrations WHERE id = '20261203_0643_execution_launch_evidence';").unwrap();
    // Reopen the same fixture database, invoking the registered upgrade.
    let db_path = db.connect().unwrap().path().unwrap().to_owned();
    drop(db);
    let reopened = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(db_path)).unwrap();
    assert_eq!(
        reopened.launch_evidence(&execution.id, None, 10).unwrap(),
        StoredLaunchEvidence::Missing
    );
}
