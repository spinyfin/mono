use boss_protocol::{
    CreateChoreInput, CreateProjectInput, CreationTrigger, Task, TriggerCiBuild, TriggerDoc, TriggerPullRequest,
    WorkItem, WorkProvenanceCreatorKind, WorkProvenancePart, WorkProvenanceSource,
};

use crate::insert_helpers::RowTrigger;
use crate::schema_init::table_exists;
use crate::task_insert::{TaskInsert, insert_task_row};
use crate::task_status_audit::WriteAttribution;
use crate::test_support::{create_test_product_named, open_db};
use crate::work_provenance::CreationProvenance;
use crate::work_provenance_tests::setup_gatekeeper_event;
use crate::{WorkDb, allocate_short_id, creation_triggers, next_id, now_string};

fn insert_chore(db: &WorkDb, product_id: &str, trigger: Option<CreationTrigger>) -> String {
    let conn = db.connect().unwrap();
    let id = next_id("task");
    let row = TaskInsert::builder()
        .id(&id)
        .product_id(product_id)
        .kind("chore")
        .name("Triggered chore")
        .created_at(now_string())
        .short_id(allocate_short_id(&conn, product_id).unwrap())
        .created_via(boss_protocol::CREATED_VIA_ENGINE_AUTO)
        .trigger(trigger.map_or_else(RowTrigger::fixture, RowTrigger::from))
        .build();
    let attribution = WriteAttribution {
        actor: "engine",
        provenance: None,
    };
    insert_task_row(&conn, &row, attribution, "creation_triggers_tests").unwrap();
    id
}

fn read(db: &WorkDb, id: &str) -> Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected task or chore, got {other:?}"),
    }
}

/// Export the actual assembler payloads for the headless Origin component.
/// Removing only the trigger from this isolated fixture reproduces the old
/// row representation; the existing provenance and created_via stay intact.
fn capture_origin_pair(db: &WorkDb, id: &str, name: &str) -> String {
    let after = read(db, id).provenance.unwrap();
    db.connect()
        .unwrap()
        .execute("DELETE FROM work_item_creation_triggers WHERE work_item_id = ?1", [id])
        .unwrap();
    let before = read(db, id).provenance.unwrap();
    if let Some(trigger) = &after.trigger {
        record(db, id, trigger);
    } else {
        assert_eq!(
            serde_json::to_value(&before).unwrap(),
            serde_json::to_value(&after).unwrap()
        );
    }
    if let Ok(dir) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
        for (phase, provenance) in [("before", &before), ("after", &after)] {
            std::fs::write(
                std::path::Path::new(&dir).join(format!("origin-{name}-{phase}.json")),
                serde_json::to_string_pretty(provenance).unwrap(),
            )
            .unwrap();
        }
    }
    before.summary.clone()
}

#[test]
fn approved_plan_trigger_is_summarised_with_design_doc_links() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Plan");
    let design = insert_chore(&db, &product.id, None);
    let trigger = CreationTrigger::ApprovedDesignPlan {
        design_task_id: design.clone(),
        plan_proposal_id: Some("prop_1".into()),
        approved_by: Some("bg_coordinator".into()),
        approved_at: Some("1765756800".into()),
        design_doc: Some(TriggerDoc {
            repo_remote_url: Some("https://github.com/acme/widget".into()),
            path: "docs/design.md".into(),
            git_ref: Some("main".into()),
        }),
        planner_run_id: None,
    };
    let project = create_project(&db, &product.id, "Approved plan");
    let id = db
        .create_task_for_trigger(
            boss_protocol::CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(project)
                .name("Implement approved plan")
                .created_via("engine_auto")
                .build(),
            trigger.clone(),
        )
        .unwrap()
        .id;

    let task = read(&db, &id);
    let provenance = task.provenance.unwrap();
    assert_eq!(
        provenance.summary,
        "Created from the approved plan in docs/design.md (approved 2025-12-15)"
    );
    assert_eq!(provenance.trigger, Some(trigger));
    assert_eq!(provenance.created_via.as_deref(), Some("engine_auto"));
    assert!(matches!(
        &provenance.sources[0],
        WorkProvenanceSource::DesignDoc { web_url: Some(url), .. }
            if url == "https://github.com/acme/widget/blob/main/docs/design.md"
    ));
    assert!(matches!(&provenance.sources[1], WorkProvenanceSource::WorkItem { id, .. } if *id == design));
    assert!(provenance.parts.contains(&WorkProvenancePart::Timestamp {
        value: "1765756800".into()
    }));
    assert_eq!(
        capture_origin_pair(&db, &id, "plan"),
        "Created automatically by Boss engine"
    );
}

#[test]
fn ci_failure_trigger_links_the_pull_request_and_build() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "CI");
    let parent = insert_chore(&db, &product.id, None);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/acme/widget/pull/7' WHERE id = ?1",
            [&parent],
        )
        .unwrap();
    let id = db
        .create_revision_for_trigger(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(parent)
                .description("Fix failing CI")
                .created_via("ci-fix:cir_1")
                .build(),
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            CreationTrigger::CiFailure {
                pr: TriggerPullRequest {
                    url: Some("https://github.com/acme/widget/pull/7".into()),
                    number: Some(7),
                    repo: None,
                },
                remediation_id: "cir_1".into(),
                head_sha: Some("abc123".into()),
                build: Some(TriggerCiBuild {
                    number: Some(42),
                    url: Some("https://ci.example.com/builds/42".into()),
                }),
            },
        )
        .unwrap()
        .id;

    let provenance = read(&db, &id).provenance.unwrap();
    assert_eq!(provenance.summary, "Created to fix CI failure on PR #7 (build 42)");
    assert!(matches!(
        &provenance.sources[..],
        [
            WorkProvenanceSource::PullRequest { url: Some(pr), .. },
            WorkProvenanceSource::CiBuild { url: Some(build), .. },
        ] if pr.ends_with("/pull/7") && build.ends_with("/builds/42")
    ));
    assert_eq!(capture_origin_pair(&db, &id, "ci"), "Automatic CI fix for PR #7");
}

#[test]
fn row_without_a_trigger_reads_as_before_and_the_kill_switch_hides_triggers() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Plain");
    let plain = insert_chore(&db, &product.id, None);
    let flagged = insert_chore(
        &db,
        &product.id,
        Some(CreationTrigger::FlagCleanup { flag: "x".into() }),
    );

    let provenance = read(&db, &plain).provenance.unwrap();
    assert_eq!(provenance.summary, "Created automatically by Boss engine");
    assert!(provenance.sources.is_empty() && provenance.parts.is_empty());
    assert!(serde_json::to_value(&provenance).unwrap().get("trigger").is_none());
    assert_eq!(
        capture_origin_pair(&db, &plain, "legacy"),
        "Created automatically by Boss engine"
    );

    db.set_work_item_provenance_enabled(false).unwrap();
    assert!(read(&db, &flagged).provenance.is_none());
}

#[test]
fn project_rows_record_their_trigger() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Projects");
    let conn = db.connect().unwrap();
    let trigger = CreationTrigger::IdeaGraduation {
        idea_id: "idea_1".into(),
    };
    let project = crate::create_entities::create_project_in_tx(
        &conn,
        CreateProjectInput::builder()
            .product_id(&product.id)
            .name("Triggered project")
            .build(),
        "",
        "engine",
        None,
        trigger.clone(),
    )
    .unwrap();

    let ids = serde_json::to_string(&[&project.id]).unwrap();
    let stored = creation_triggers::load(&conn, &ids).unwrap();
    assert_eq!(stored.get(&project.id), Some(&trigger));
}

#[test]
fn migration_creates_the_table_on_fresh_and_upgraded_databases() {
    let (_dir, db) = open_db();
    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        assert!(table_exists(&conn, "work_item_creation_triggers").unwrap());
        conn.execute_batch(&format!(
            "DROP TABLE work_item_creation_triggers;
             DELETE FROM schema_migrations WHERE id = '{}';",
            creation_triggers::MIGRATION_ID,
        ))
        .unwrap();
    }
    drop(db);

    let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
    let conn = upgraded.connect().unwrap();
    assert!(table_exists(&conn, "work_item_creation_triggers").unwrap());
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
            [creation_triggers::MIGRATION_ID],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(applied, 1);
}

/// Record `trigger` on an existing row, as its creating transaction would.
fn record(db: &WorkDb, id: &str, trigger: &CreationTrigger) {
    let conn = db.connect().unwrap();
    creation_triggers::record_in_tx(&conn, id, Some(trigger), &now_string()).unwrap();
}

fn create_project(db: &WorkDb, product_id: &str, name: &str) -> String {
    let conn = db.connect().unwrap();
    let input = CreateProjectInput::builder().product_id(product_id).name(name).build();
    crate::create_entities::create_project_in_tx(&conn, input, "", "engine", None, RowTrigger::fixture())
        .unwrap()
        .id
}

fn triggered(db: &WorkDb, product_id: &str, trigger: CreationTrigger) -> boss_protocol::WorkProvenance {
    let id = insert_chore(db, product_id, Some(trigger));
    *read(db, &id).provenance.unwrap()
}

#[test]
fn project_triggers_name_and_link_their_project() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Project sources");
    let project = create_project(&db, &product.id, "Search");

    for (trigger, summary) in [
        (
            CreationTrigger::ProjectDesignSeed {
                project_id: project.clone(),
            },
            "Created as the design task of project Search",
        ),
        (
            CreationTrigger::ProjectPlanRecovery {
                project_id: project.clone(),
            },
            "Created to recover the missing plan of project Search",
        ),
        (
            CreationTrigger::DesignPostmortem {
                project_id: project.clone(),
            },
            "Scheduled as the design postmortem of project Search",
        ),
    ] {
        let provenance = triggered(&db, &product.id, trigger);
        assert_eq!(provenance.summary, summary);
        assert!(matches!(
            &provenance.sources[..],
            [WorkProvenanceSource::Project { id, product_id: Some(owner), unavailable: false, .. }]
                if *id == project && *owner == product.id
        ));
    }
}

#[test]
fn question_group_and_candidate_triggers_identify_themselves_and_link_their_origin() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Groups");
    let project = create_project(&db, &product.id, "Search");
    let origin = insert_chore(&db, &product.id, None);
    db.connect()
        .unwrap()
        .execute_batch(&format!(
            "INSERT INTO attention_groups (id, product_id, short_id, kind, association_project_id,
                 source_kind, grouping_key, created_at)
             VALUES ('atg_1', '{product}', 12, 'question', '{project}', 'design_doc', 'k', '1');
             INSERT INTO candidate_tasks (id, product_id, name, description, rationale, created_at, updated_at)
             VALUES ('cand_1', '{product}', 'Index titles', 'd', 'r', '1', '1');
             INSERT INTO candidate_origins (candidate_id, source_key, work_item_id, chain_root_id,
                 rationale, created_at)
             VALUES ('cand_1', 'key', '{origin}', '{origin}', 'r', '1');",
            product = product.id,
        ))
        .unwrap();

    let group = triggered(
        &db,
        &product.id,
        CreationTrigger::AnsweredQuestionGroup {
            attention_group_id: "atg_1".into(),
        },
    );
    assert_eq!(
        group.summary,
        "Created from answered question group #12 in project Search"
    );
    assert!(matches!(&group.sources[..], [WorkProvenanceSource::Project { id, .. }] if *id == project));

    let candidate = triggered(
        &db,
        &product.id,
        CreationTrigger::CoordinatorCandidate {
            candidate_id: "cand_1".into(),
        },
    );
    assert!(
        candidate
            .summary
            .starts_with("Created from accepted background coordinator candidate “Index titles” from "),
        "{}",
        candidate.summary
    );
    assert!(matches!(&candidate.sources[..], [WorkProvenanceSource::WorkItem { id, .. }] if *id == origin));
}

#[test]
fn comment_feedback_trigger_links_what_was_commented_on() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Comments");
    let root = insert_chore(&db, &product.id, None);
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_guide_source_series (id, root_task_id, canonical_pr_url, created_at, updated_at)
             VALUES ('series_1', ?1, 'https://github.com/acme/widget/pull/7', '1', '1')",
            [&root],
        )
        .unwrap();
    let feedback = |kind: &str, artifact: &str| {
        triggered(
            &db,
            &product.id,
            CreationTrigger::CommentFeedback {
                comment_series_id: None,
                artifact_kind: Some(kind.into()),
                artifact_id: Some(artifact.into()),
            },
        )
    };

    for (kind, artifact) in [("work_item", root.as_str()), ("pr_review_guide", "series_1")] {
        let provenance = feedback(kind, artifact);
        assert!(!provenance.summary.contains(artifact), "{}", provenance.summary);
        assert!(matches!(&provenance.sources[..], [WorkProvenanceSource::WorkItem { id, .. }] if *id == root));
    }

    let doc = feedback("pr_doc", "pr_doc:https://github.com/acme/widget:main:docs/design.md");
    assert_eq!(doc.summary, "Created from review comments on docs/design.md");
    assert!(matches!(
        &doc.sources[..],
        [WorkProvenanceSource::DesignDoc { web_url: Some(url), .. }] if url.ends_with("/blob/main/docs/design.md")
    ));

    let unresolved = triggered(
        &db,
        &product.id,
        CreationTrigger::CommentFeedback {
            comment_series_id: Some("series_gone".into()),
            artifact_kind: None,
            artifact_id: None,
        },
    );
    assert_eq!(
        unresolved.summary,
        "Created from review comments (comment series series_gone)"
    );
}

#[test]
fn direct_request_trigger_keeps_the_worker_run_and_source_item() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Direct");
    let origin = insert_chore(&db, &product.id, None);
    let worker = CreationProvenance::builder()
        .creator_actor("worker")
        .source_kind("worker")
        .source_execution_id("exec_worker_1")
        .source_work_item_id(&origin)
        .build();
    let chore = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Worker chore")
                .created_via(boss_protocol::CREATED_VIA_CLI)
                .build(),
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            None,
            Some(&worker),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    let before = chore.provenance.clone().unwrap();
    let trigger = CreationTrigger::DirectRequest {
        actor: "worker".into(),
        created_via: "cli".into(),
    };
    record(&db, &chore.id, &trigger);

    let after = read(&db, &chore.id).provenance.unwrap();
    assert_eq!(after.trigger, Some(trigger));
    assert_eq!(after.creator_kind, WorkProvenanceCreatorKind::Worker);
    assert_eq!((&after.summary, &after.sources), (&before.summary, &before.sources));
    assert!(after.sources.iter().any(|source| matches!(
        source,
        WorkProvenanceSource::WorkerExecution { execution_id, work_item_id: Some(item) }
            if execution_id == "exec_worker_1" && *item == origin
    )));
    assert!(
        after
            .sources
            .iter()
            .any(|source| matches!(source, WorkProvenanceSource::WorkItem { id, .. } if *id == origin))
    );
}

#[test]
fn gatekeeper_trigger_names_and_links_the_handled_item() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Gatekeeper");
    let handled_id = insert_chore(&db, &product.id, None);
    let handled = read(&db, &handled_id);
    let (event_id, _) = setup_gatekeeper_event(&db, &product.id, &handled);

    let provenance = triggered(
        &db,
        &product.id,
        CreationTrigger::GatekeeperAction {
            gatekeeper_event_id: event_id.clone(),
        },
    );
    assert_eq!(
        provenance.summary,
        format!(
            "Created by background coordinator while handling T{}",
            handled.short_id.unwrap()
        )
    );
    assert_eq!(
        provenance.creator_kind,
        WorkProvenanceCreatorKind::BackgroundCoordinator
    );
    assert!(matches!(
        &provenance.sources[..],
        [WorkProvenanceSource::DigestEvent { event_id: event, handled_work_item_id: Some(item), .. }]
            if *event == event_id && *item == handled_id
    ));
}

#[test]
fn a_database_without_the_trigger_table_still_reads_provenance() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Old schema");
    let id = insert_chore(&db, &product.id, None);
    db.connect()
        .unwrap()
        .execute_batch("DROP TABLE work_item_creation_triggers;")
        .unwrap();

    let read_only = WorkDb::open_read_only(db.path().to_path_buf()).unwrap();
    let provenance = read(&read_only, &id).provenance.unwrap();
    assert_eq!(provenance.summary, "Created automatically by Boss engine");
}

#[test]
fn a_new_project_design_task_names_the_project_that_seeded_it() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Seed");
    let input = CreateProjectInput::builder()
        .product_id(&product.id)
        .name("Search")
        .build();
    let project = db
        .create_project_as_actor_with_provenance(input, "engine", None, RowTrigger::fixture())
        .unwrap();

    let seeded = db.list_tasks(&product.id, Some(&project.id), None, false).unwrap();
    let provenance = read(&db, &seeded[0].id).provenance.unwrap();
    assert_eq!(provenance.summary, "Created as the design task of project Search");
    assert_eq!(
        provenance.trigger,
        Some(CreationTrigger::ProjectDesignSeed { project_id: project.id })
    );
}

#[test]
fn a_recovered_project_plan_task_says_which_plan_it_recovers() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Recovery");
    let project = create_project(&db, &product.id, "Search");
    // An unfinished design task is reused; recovery only creates one after it.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'done' WHERE project_id = ?1 AND kind = 'design'",
            [&project],
        )
        .unwrap();

    let recovery = db.request_project_plan_worker(&project, false).unwrap().unwrap();

    let provenance = read(&db, &recovery.task.id).provenance.unwrap();
    assert_eq!(
        provenance.summary,
        "Created to recover the missing plan of project Search"
    );
    assert_eq!(
        provenance.trigger,
        Some(CreationTrigger::ProjectPlanRecovery { project_id: project })
    );
}

#[test]
fn an_explicit_engine_request_never_serializes_generic_engine_provenance() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Explicit engine request");
    let trigger = CreationTrigger::DirectRequest {
        actor: "engine".into(),
        created_via: "engine_auto".into(),
    };
    let task = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Explicit request")
                .created_via("engine_auto")
                .build(),
            "engine",
            None,
            None,
            trigger.clone(),
        )
        .unwrap();
    let json = serde_json::to_value(read(&db, &task.id)).unwrap();
    assert_eq!(json["created_via"], "engine_auto");
    assert_eq!(json["provenance"]["trigger"], serde_json::to_value(trigger).unwrap());
    assert_eq!(
        json["provenance"]["summary"],
        "Requested directly by engine (via engine_auto)"
    );
}

#[test]
fn github_import_preserves_issue_url_without_a_raw_url() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Imported");
    let chore = db
        .import_chore_with_external_ref(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Issue")
                .build(),
            "github",
            "acme/widget#42",
            &serde_json::json!({"issue_number": 42, "project_item_id": "item"}),
            "Issue",
            "Body",
        )
        .unwrap();
    let provenance = read(&db, &chore.id).provenance.unwrap();
    let url = "https://github.com/acme/widget/issues/42";
    assert!(
        matches!(provenance.trigger, Some(CreationTrigger::ExternalTrackerImport { url: Some(ref actual), .. }) if actual == url)
    );
    assert!(provenance.sources.iter().any(|source| matches!(source,
        WorkProvenanceSource::ExternalTracker { web_url: Some(actual), .. } if actual == url)));
}

#[test]
fn planner_trigger_uses_recorded_input_after_project_pointer_changes() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Planner input");
    let project = create_project(&db, &product.id, "Planning");
    let run = db
        .claim_planner_run(crate::ClaimPlannerRunInput {
            project_id: &project,
            product_id: &product.id,
            design_task_id: None,
            caller: "operator",
        })
        .unwrap()
        .unwrap();
    db.update_planner_run(
        &run.id,
        crate::PlannerRunPatch::builder()
            .doc_ref("https://github.com/acme/original|resolved-sha|docs/a.md")
            .build(),
    )
    .unwrap();
    for path in [Some("docs/b.md"), None] {
        db.connect().unwrap().execute(
            "UPDATE projects SET design_doc_path = ?2, design_doc_branch = 'other', design_doc_repo_remote_url = 'https://github.com/acme/other' WHERE id = ?1",
            rusqlite::params![project, path],
        ).unwrap();
        let trigger = db.materialization_trigger(&project, &run.id, "stored-plan").unwrap();
        assert!(
            matches!(trigger, CreationTrigger::DesignPlanner { design_doc: Some(ref doc), .. }
            if doc.path == "docs/a.md" && doc.git_ref.as_deref() == Some("resolved-sha")
                && doc.repo_remote_url.as_deref() == Some("https://github.com/acme/original"))
        );
    }
}

#[test]
fn routed_and_out_of_diff_review_work_resolves_the_review_that_filed_it() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Review routing");
    let root = insert_chore(&db, &product.id, None);
    let conn = db.connect().unwrap();
    conn.execute_batch(&format!(
        "UPDATE tasks SET pr_url = 'https://github.com/acme/widget/pull/7' WHERE id = '{root}';
         INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, priority, created_at)
             VALUES ('exec_r', '{root}', 'pr_review', 'completed', 'git@github.com:acme/widget.git', 0, '1');
         INSERT INTO worker_proposals
             (id, execution_id, work_item_id, kind, idempotency_key, payload_json, state, created_at)
             VALUES ('prp_r', 'exec_r', '{root}', 'review_verdict', 'key', '{{}}', 'applied', '1');
         INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase,
                 pr_number, pr_url, status, target_sha, updated_at)
             VALUES ('prb_r', '{root}', 'base', '{{}}', '1', 'post_merge', 7,
                 'https://github.com/acme/widget/pull/7', 'completed', 'head', '1');
         INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, findings_count, gate_outcome,
                 created_at, batch_id, proposal_id)
             VALUES ('prv_r', 'exec_r', '{root}', 1, 'completed_with_findings', '1', 'prb_r', 'prp_r');"
    ))
    .unwrap();
    let resolve = |created_via: &str| {
        crate::review_findings_followup::review_findings_trigger(&conn, created_via, &root).unwrap()
    };

    assert!(matches!(
        resolve("pr_review:non_blocking:prv_r:follow_up_after_merge:00000000000000aa"),
        CreationTrigger::ReviewFindings {
            pr,
            review_batch_id: Some(batch),
            proposal_id: Some(proposal),
            review_run_id: Some(run),
            post_merge: true,
        } if pr.number == Some(7) && batch == "prb_r" && proposal == "prp_r" && run == "exec_r"
    ));
    assert!(matches!(
        resolve("pr_review:out-of-diff:prp_r"),
        CreationTrigger::ReviewFindings {
            proposal_id: Some(proposal),
            review_run_id: Some(run),
            post_merge: false,
            ..
        } if proposal == "prp_r" && run == "exec_r"
    ));
}
