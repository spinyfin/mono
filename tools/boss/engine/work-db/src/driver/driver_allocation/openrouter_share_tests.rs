//! Which work the OpenRouter traffic share applies to.

use super::*;
use crate::test_support::{create_ready_chore_execution, create_test_chore_manual, create_test_product, open_db};
use boss_protocol::{DRIVER_SLUG_CLAUDE, DRIVER_SLUG_OPENROUTER};

fn openrouter_only() -> DriverTrafficSplit {
    DriverTrafficSplit {
        openrouter: 100,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    }
}

fn set(db: &WorkDb, task: &str, column: &str, value: Option<&str>) {
    db.connect()
        .unwrap()
        .execute(
            &format!("UPDATE tasks SET {column} = ?2 WHERE id = ?1"),
            params![task, value],
        )
        .unwrap();
}

/// A chore that qualifies: standard reasoning and small effort.
fn small_chore(db: &WorkDb, product: &str, name: &str) -> String {
    let task = create_test_chore_manual(db, product, name);
    set(db, &task.id, "reasoning", Some("standard"));
    set(db, &task.id, "effort_level", Some("small"));
    task.id
}

/// A small revision of `parent`.
fn small_revision(db: &WorkDb, product: &str, parent: &str, name: &str) -> String {
    let task = small_chore(db, product, name);
    set(db, &task, "kind", Some("revision"));
    set(db, &task, "parent_task_id", Some(parent));
    task
}

fn allows(db: &WorkDb, task: &str, kind: ExecutionKind, task_kind: TaskKind) -> bool {
    openrouter_eligibility::allows(&db.connect().unwrap(), task, &kind, &task_kind).unwrap()
}

#[test]
fn only_trivial_and_small_effort_with_standard_reasoning_qualify() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = small_chore(&db, &product.id, "candidate");
    let chore = || allows(&db, &task, ExecutionKind::ChoreImplementation, TaskKind::Chore);

    for (effort, qualifies) in [
        (Some("trivial"), true),
        (Some("small"), true),
        (Some("medium"), false),
        (Some("large"), false),
        (Some("max"), false),
        (None, false),
    ] {
        set(&db, &task, "effort_level", effort);
        assert_eq!(chore(), qualifies, "effort={effort:?}");
    }
    set(&db, &task, "effort_level", Some("small"));
    for (reasoning, qualifies) in [(Some("standard"), true), (Some("investigation"), false), (None, false)] {
        set(&db, &task, "reasoning", reasoning);
        assert_eq!(chore(), qualifies, "reasoning={reasoning:?}");
    }
}

#[test]
fn only_launches_that_implement_or_revise_code_qualify() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = small_chore(&db, &product.id, "candidate");

    for (kind, task_kind, qualifies) in [
        (ExecutionKind::ChoreImplementation, TaskKind::Chore, true),
        (ExecutionKind::ChoreImplementation, TaskKind::Followup, true),
        (ExecutionKind::TaskImplementation, TaskKind::Task, true),
        (ExecutionKind::TaskImplementation, TaskKind::ProjectTask, true),
        (ExecutionKind::PrReview, TaskKind::Chore, false),
        (ExecutionKind::CiRemediation, TaskKind::Chore, false),
        (ExecutionKind::ConflictResolution, TaskKind::Chore, false),
        (ExecutionKind::AutomationTriage, TaskKind::Chore, false),
        (ExecutionKind::ProjectDesign, TaskKind::Design, false),
        (ExecutionKind::ProjectDesign, TaskKind::DesignPostmortem, false),
        (
            ExecutionKind::InvestigationImplementation,
            TaskKind::Investigation,
            false,
        ),
        (ExecutionKind::CiRemediation, TaskKind::Revision, false),
        (ExecutionKind::ConflictResolution, TaskKind::Revision, false),
    ] {
        assert_eq!(
            allows(&db, &task, kind.clone(), task_kind.clone()),
            qualifies,
            "{kind} {task_kind}"
        );
    }
}

#[test]
fn a_revision_also_needs_a_small_implementation_task_at_the_root_of_its_chain() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = small_chore(&db, &product.id, "root");
    let first = small_revision(&db, &product.id, &root, "first revision");
    let second = small_revision(&db, &product.id, &first, "revision of a revision");
    let revision = |task: &str| allows(&db, task, ExecutionKind::RevisionImplementation, TaskKind::Revision);

    assert!(revision(&first));
    assert!(revision(&second));

    for effort in [Some("medium"), Some("large"), None] {
        set(&db, &root, "effort_level", effort);
        assert!(!revision(&first), "root effort={effort:?}");
        assert!(!revision(&second), "root effort={effort:?}");
    }
    set(&db, &root, "effort_level", Some("trivial"));
    for kind in ["design", "investigation", "design_postmortem"] {
        set(&db, &root, "kind", Some(kind));
        assert!(!revision(&first), "root kind={kind}");
    }
}

/// CI fixes and conflict resolutions run as ordinary revisions, told apart
/// only by how they were created.
#[test]
fn repair_revisions_never_qualify() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let root = small_chore(&db, &product.id, "root");
    let task = small_revision(&db, &product.id, &root, "repair");
    let revision = || allows(&db, &task, ExecutionKind::RevisionImplementation, TaskKind::Revision);
    assert!(revision());

    for prefix in [
        boss_protocol::CREATED_VIA_CI_FIX_PREFIX,
        boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
        boss_protocol::CREATED_VIA_CONFLICT_RECOVERY_PREFIX,
        boss_protocol::CREATED_VIA_PROGRESSION_REBASE_PREFIX,
    ] {
        set(&db, &task, "created_via", Some(&format!("{prefix}source")));
        assert!(!revision(), "created_via prefix {prefix}");
    }
    set(&db, &task, "created_via", Some("unknown"));
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET ci_fix_intent = 1 WHERE id = ?1", [&task])
        .unwrap();
    assert!(!revision());
}

#[test]
fn the_kill_switch_removes_openrouter_from_automatic_routing_only() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.set_driver_traffic_split(openrouter_only()).unwrap();
    let task = small_chore(&db, &product.id, "candidate");
    let chore = || allows(&db, &task, ExecutionKind::ChoreImplementation, TaskKind::Chore);
    assert!(chore());

    db.set_metadata(boss_feature_flags::OPENROUTER_TRAFFIC_ALLOCATION_FLAG, "false")
        .unwrap();
    assert!(!chore());
    let automatic = create_ready_chore_execution(&db, &task);
    assert_ne!(automatic.driver.as_deref(), Some(DRIVER_SLUG_OPENROUTER));

    let pinned = small_chore(&db, &product.id, "pinned");
    set(&db, &pinned, "driver", Some(DRIVER_SLUG_OPENROUTER));
    let pinned = create_ready_chore_execution(&db, &pinned);
    assert_eq!(pinned.driver.as_deref(), Some(DRIVER_SLUG_OPENROUTER));
    assert_eq!(db.get_driver_traffic_split().unwrap(), openrouter_only());
}

/// With every other share at 0, work OpenRouter does not take must still find
/// a driver: its share must not count as funding the rest.
#[test]
fn work_openrouter_does_not_take_still_falls_back_when_it_holds_every_share() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    db.set_driver_traffic_split(openrouter_only()).unwrap();

    let small = create_ready_chore_execution(&db, small_chore(&db, &product.id, "small"));
    assert_eq!(small.driver.as_deref(), Some(DRIVER_SLUG_OPENROUTER));

    let medium = small_chore(&db, &product.id, "medium");
    set(&db, &medium, "effort_level", Some("medium"));
    let medium = create_ready_chore_execution(&db, medium);
    assert_ne!(medium.driver.as_deref(), Some(DRIVER_SLUG_OPENROUTER));

    for kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(small_chore(&db, &product.id, &format!("repair {kind}")))
                    .kind(kind.clone())
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(decision.reason, REASON_CAPABILITY, "{kind}");
        assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE), "{kind}");
        assert!(
            db.standard_path_independently_enabled_at_zero_share(DRIVER_SLUG_CLAUDE, openrouter_only(), &execution.id)
                .unwrap(),
            "{kind}"
        );
    }
}
