use boss_protocol::{
    CreateProjectInput, CreationTrigger, Task, TriggerCiBuild, TriggerDoc, TriggerPullRequest, WorkItem,
    WorkProvenancePart, WorkProvenanceSource,
};

use crate::schema_init::table_exists;
use crate::task_insert::{TaskInsert, insert_task_row};
use crate::task_status_audit::WriteAttribution;
use crate::test_support::{create_test_product_named, open_db};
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
        .maybe_trigger(trigger)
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
    let id = insert_chore(&db, &product.id, Some(trigger.clone()));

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
}

#[test]
fn ci_failure_trigger_links_the_pull_request_and_build() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "CI");
    let id = insert_chore(
        &db,
        &product.id,
        Some(CreationTrigger::CiFailure {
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
        }),
    );

    let provenance = read(&db, &id).provenance.unwrap();
    assert_eq!(provenance.summary, "Created to fix CI failure on PR #7 (build 42)");
    assert!(matches!(
        &provenance.sources[..],
        [
            WorkProvenanceSource::PullRequest { url: Some(pr), .. },
            WorkProvenanceSource::CiBuild { url: Some(build), .. },
        ] if pr.ends_with("/pull/7") && build.ends_with("/builds/42")
    ));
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
        Some(&trigger),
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

    let upgraded = WorkDb::open(path).unwrap();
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
