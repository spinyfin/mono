use super::*;
use boss_protocol::{AddDependencyInput, CreateChoreInput, CreateProjectInput, WorkItemPatch};

fn make_human_task(db: &WorkDb, product: &str, project_id: Option<&str>, name: &str) -> String {
    if let Some(project_id) = project_id {
        return db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product)
                    .project_id(project_id)
                    .name(name)
                    .description("Follow these steps.")
                    .human_driven(true)
                    .build(),
            )
            .unwrap()
            .id;
    }
    db.create_chore(
        CreateChoreInput::builder()
            .product_id(product)
            .name(name)
            .description("Follow these steps.")
            .human_driven(true)
            .build(),
    )
    .unwrap()
    .id
}

fn make_dep_task(db: &WorkDb, product: &str, name: &str) -> String {
    db.create_chore(
        CreateChoreInput::builder()
            .product_id(product)
            .name(name)
            .description("Prerequisite work.")
            .build(),
    )
    .unwrap()
    .id
}

fn make_project(db: &WorkDb, product: &str, name: &str) -> String {
    db.create_project(CreateProjectInput::builder().product_id(product).name(name).build())
        .unwrap()
        .id
}

#[test]
fn todo_and_active_human_tasks_appear_in_needs_attention_without_editing_status() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-human-statuses")).unwrap();
    let product = make_revision_product(&db, "navigator-human-statuses");

    for status in ["todo", "active"] {
        let id = make_human_task(&db, &product, None, &format!("Human {status}"));
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?1 WHERE id = ?2",
                rusqlite::params![status, &id],
            )
            .unwrap();

        let mut model = None;
        step(&db, &product, &mut model);

        let c = card(&model, &id);
        let r = row(&model, &id);
        assert_eq!(c.status.as_str(), status, "stored status must not change");
        assert!(c.operator_question.is_none(), "must not fabricate a question");
        assert_eq!(c.review_section, Some(ReviewSection::NeedsAttention), "{status}");
        assert_eq!(r.section, NavigatorSection::NeedsAttention, "{status}");
        assert_eq!(r.default_detail, boss_protocol::NavigatorDetail::Activity, "{status}");
        assert_eq!(
            r.reason,
            NavigatorReason::Human {
                action: NavigatorHumanAction::HumanTask
            },
            "{status}"
        );
        assert_eq!(r.reason_label, "Your task");
    }
}

#[test]
fn human_task_waits_for_all_dependencies_then_enters_and_leaves_automatically() {
    for scoped in [true, false] {
        human_task_dependency_refresh(scoped);
    }
}

fn human_task_dependency_refresh(scoped: bool) {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-human-deps")).unwrap();
    db.set_metadata(crate::flags::SCOPED_BOARD_REFRESH.name, &scoped.to_string())
        .unwrap();
    let product = make_revision_product(&db, "navigator-human-deps");

    let dep_a = make_dep_task(&db, &product, "Implement API");
    let dep_b = make_dep_task(&db, &product, "Add config key");
    let human = make_human_task(&db, &product, None, "Verify rollout manually");
    db.add_dependency(AddDependencyInput {
        prerequisite: dep_a.clone(),
        dependent: human.clone(),
        relation: None,
    })
    .unwrap();
    db.add_dependency(AddDependencyInput {
        prerequisite: dep_b.clone(),
        dependent: human.clone(),
        relation: None,
    })
    .unwrap();

    // Waiting on two dependencies: absent from Needs Attention.
    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &human).section, NavigatorSection::Backlog);
    assert_eq!(waiting(&model, &human), NavigatorWait::WaitingDependency);
    assert_eq!(card(&model, &human).review_section, None);

    // Finishing only the first dependency keeps it out of Needs Attention.
    db.update_work_item(&dep_a, WorkItemPatch::builder().status("done").build())
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &human).section, NavigatorSection::Backlog);
    assert_eq!(card(&model, &human).review_section, None);

    // Finishing the last dependency moves it into Needs Attention automatically.
    db.update_work_item(&dep_b, WorkItemPatch::builder().status("done").build())
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &human).section, NavigatorSection::NeedsAttention);
    assert_eq!(card(&model, &human).review_section, Some(ReviewSection::NeedsAttention));
    assert_eq!(row(&model, &human).reason_label, "Your task");

    // Adding a new unfinished dependency removes it from Needs Attention again.
    let dep_c = make_dep_task(&db, &product, "Run migration");
    db.add_dependency(AddDependencyInput {
        prerequisite: dep_c.clone(),
        dependent: human.clone(),
        relation: None,
    })
    .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &human).section, NavigatorSection::Backlog);
    assert_eq!(card(&model, &human).review_section, None);
}

#[test]
fn parking_directly_and_via_project_removes_and_unparking_restores() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-human-park")).unwrap();
    let product = make_revision_product(&db, "navigator-human-park");
    let project = make_project(&db, &product, "Ops");
    let direct = make_human_task(&db, &product, None, "Direct human task");
    let in_project = make_human_task(&db, &product, Some(&project), "Project human task");

    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &direct).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        card(&model, &direct).review_section,
        Some(ReviewSection::NeedsAttention)
    );
    assert_eq!(row(&model, &in_project).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        card(&model, &in_project).review_section,
        Some(ReviewSection::NeedsAttention)
    );

    // Direct park removes from Needs Attention; unpark restores.
    db.update_work_item(&direct, WorkItemPatch::builder().parked(true).build())
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &direct).section, NavigatorSection::Backlog);
    assert_eq!(waiting(&model, &direct), NavigatorWait::Parked);
    assert_eq!(card(&model, &direct).review_section, None);

    db.update_work_item(&direct, WorkItemPatch::builder().parked(false).build())
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &direct).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        card(&model, &direct).review_section,
        Some(ReviewSection::NeedsAttention)
    );

    // Project park (even without cascade stamp on task) removes from Needs Attention.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET parked_at = '1700000000', parked_by = 'human', parked_via = 'direct' WHERE id = ?1",
            [&project],
        )
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &in_project).section, NavigatorSection::Backlog);
    assert_eq!(card(&model, &in_project).review_section, None);

    db.update_work_item(&project, WorkItemPatch::builder().parked(false).build())
        .unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &in_project).section, NavigatorSection::NeedsAttention);
    assert_eq!(
        card(&model, &in_project).review_section,
        Some(ReviewSection::NeedsAttention)
    );
}

#[test]
fn completed_archived_and_deleted_human_tasks_leave_needs_attention() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-human-terminal")).unwrap();
    let product = make_revision_product(&db, "navigator-human-terminal");
    let completed = make_human_task(&db, &product, None, "Complete me");
    let archived = make_human_task(&db, &product, None, "Archive me");
    let deleted = make_human_task(&db, &product, None, "Delete me");

    let mut model = None;
    step(&db, &product, &mut model);
    for id in [&completed, &archived, &deleted] {
        assert_eq!(row(&model, id).section, NavigatorSection::NeedsAttention);
    }

    db.update_work_item(
        &completed,
        WorkItemPatch::builder()
            .status("done")
            .completion_summary("Done by owner")
            .build(),
    )
    .unwrap();
    db.update_work_item(&archived, WorkItemPatch::builder().status("archived").build())
        .unwrap();
    db.delete_work_item(&deleted).unwrap();

    step(&db, &product, &mut model);
    assert_eq!(row(&model, &completed).section, NavigatorSection::Backlog);
    assert_eq!(card(&model, &completed).review_section, None);
    let tree = model.as_ref().unwrap().tree();
    assert!(!tree.tasks.iter().chain(&tree.chores).any(|t| t.id == archived));
    assert!(!tree.tasks.iter().chain(&tree.chores).any(|t| t.id == deleted));
}

#[test]
fn human_task_placement_toggle_restores_and_reapplies_placement_without_task_edit() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("navigator-human-flag")).unwrap();
    let product = make_revision_product(&db, "navigator-human-flag");
    let human = make_human_task(&db, &product, None, "Rotate staging token");

    let mut model = None;
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &human).section, NavigatorSection::NeedsAttention);
    assert_eq!(card(&model, &human).review_section, Some(ReviewSection::NeedsAttention));
    assert!(db.is_actionable_human_task(card(&model, &human)).unwrap());

    // Turning the kill switch off restores the previous column, navigator section,
    // and board-gesture predicate without editing the task.
    db.set_human_task_placement(false).unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &human).section, NavigatorSection::Backlog);
    assert_eq!(card(&model, &human).review_section, None);
    assert!(!db.is_actionable_human_task(card(&model, &human)).unwrap());

    // Turning it back on restores Needs Attention without editing the task.
    db.set_human_task_placement(true).unwrap();
    step(&db, &product, &mut model);
    assert_eq!(row(&model, &human).section, NavigatorSection::NeedsAttention);
    assert_eq!(card(&model, &human).review_section, Some(ReviewSection::NeedsAttention));
    assert!(db.is_actionable_human_task(card(&model, &human)).unwrap());
}
