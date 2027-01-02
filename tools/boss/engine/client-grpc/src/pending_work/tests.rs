use super::*;
use boss_protocol::{Project, ProjectStatus, StatusReasonSummary, TaskKind, WaitBlockerRef};
use prost::Message;

fn task(id: &str) -> Task {
    Task::builder()
        .id(id)
        .product_id("product")
        .name(format!("Work {id}"))
        .description("Descriptions must not be sent".repeat(1000))
        .created_at("1")
        .updated_at("1")
        .kind(TaskKind::Chore)
        .status(TaskStatus::Todo)
        .autostart(false)
        .build()
}

#[test]
fn start_reports_dispatch_progress_and_repeated_requests() {
    assert_eq!(start_outcome(&ExecutionStatus::Ready, true), StartWorkOutcome::Queued);
    assert_eq!(
        start_outcome(&ExecutionStatus::WaitingDependency, false),
        StartWorkOutcome::Queued
    );
    assert_eq!(
        start_outcome(&ExecutionStatus::Running, true),
        StartWorkOutcome::Started
    );
    assert_eq!(
        start_outcome(&ExecutionStatus::Claimed, false),
        StartWorkOutcome::AlreadyStarted
    );
}

fn tree() -> WorkTree {
    let (_dir, db) = boss_work_db::test_support::open_db();
    let product = boss_work_db::test_support::create_test_product(&db);
    db.get_work_tree(&product.id).unwrap()
}

fn project_row(id: &str, created: &str, name: &str) -> Project {
    Project::builder()
        .id(id)
        .product_id("product")
        .name(name)
        .slug(id)
        .description("")
        .goal("")
        .status(ProjectStatus::Planned)
        .created_at(created)
        .updated_at(created)
        .build()
}

#[test]
fn groups_follow_board_order_and_ungrouped_is_last() {
    let mut tree = tree();
    tree.projects = vec![project_row("later", "2", "A"), project_row("first", "1", "Z")];
    let mut a = task("a");
    a.project_id = Some("first".into());
    a.ordinal = Some(2);
    let mut b = task("b");
    b.project_id = Some("first".into());
    b.ordinal = Some(1);
    let mut c = task("c");
    c.project_id = Some("first".into());
    c.status = TaskStatus::Blocked;
    let mut d = task("d");
    d.project_id = Some("later".into());
    tree.chores = vec![task("ungrouped"), a, b, c, d];
    let response = project(&tree, &HashSet::new(), None);
    assert_eq!(
        response.groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
        ["Z", "A", "No project"]
    );
    assert_eq!(
        response.groups[0]
            .items
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>(),
        ["c", "b", "a"]
    );
    assert_eq!(response.groups[0].can_start_count, 2);
    assert_eq!(response.groups[2].project_id, None);
}

#[test]
fn projects_tied_on_creation_sort_by_name() {
    let mut tree = tree();
    tree.projects = vec![project_row("z", "1", "Zebra"), project_row("a", "1", "apple")];
    for id in ["z", "a"] {
        let mut t = task(id);
        t.project_id = Some(id.into());
        tree.tasks.push(t);
    }
    assert_eq!(project(&tree, &HashSet::new(), None).groups[0].name, "apple");
}

#[test]
fn state_and_reason_are_engine_owned_including_parked_waiting_execution() {
    let mut t = task("one");
    assert_eq!(pending_item(&t, None, None).state(), PendingWorkState::CanStart);
    t.human_driven = true;
    assert!(pending_item(&t, None, None).human_only);
    assert_eq!(pending_item(&t, None, None).state(), PendingWorkState::NeedsOwner);
    t.human_driven = false;
    t.status = TaskStatus::Blocked;
    t.blocked_status_summary = Some(Box::new(
        StatusReasonSummary::builder()
            .tone("pending")
            .summary("Waiting for Database migration.")
            .blockers(vec![
                WaitBlockerRef::builder()
                    .work_item_id("dep")
                    .product_id("product")
                    .kind("task")
                    .title("Database migration")
                    .status("active")
                    .build(),
            ])
            .build(),
    ));
    let item = pending_item(&t, None, None);
    assert_eq!(item.state(), PendingWorkState::WaitingOnWork);
    assert!(item.reason.contains("Database migration"));
    t.parked_at = Some("1".into());
    assert_eq!(
        pending_item(&t, None, None).reason,
        "Unpark this item before starting it."
    );
    let runtime = TaskRuntime::builder()
        .work_item_id("one")
        .execution_status(ExecutionStatus::Ready)
        .dispatch_wait_label("All workers are busy.")
        .build();
    let item = pending_item(&t, Some(&runtime), None);
    assert_eq!(item.state(), PendingWorkState::Queued);
    assert_eq!(item.reason, "All workers are busy.");
    t.parked_at = None;
    t.blocked_status_summary = None;
    t.blocked_reason = Some("Owner must provide access.".into());
    assert_eq!(pending_item(&t, None, None).reason, "Owner must provide access.");
    t.status = TaskStatus::Todo;
    assert_eq!(
        pending_item(&t, None, Some("Maintenance")).state(),
        PendingWorkState::NeedsOwner
    );
}

#[test]
fn excludes_started_review_terminal_and_archived_items() {
    let mut tree = tree();
    for (id, status) in [
        ("todo", TaskStatus::Todo),
        ("blocked", TaskStatus::Blocked),
        ("active", TaskStatus::Active),
        ("review", TaskStatus::InReview),
        ("done", TaskStatus::Done),
        ("archived", TaskStatus::Archived),
    ] {
        let mut t = task(id);
        t.status = status;
        tree.tasks.push(t);
    }
    let mut merging = task("merging");
    merging.pr_url = Some("https://example.test/pr".into());
    tree.tasks.push(merging);
    let mut revision = task("revision");
    revision.parent_task_id = Some("parent".into());
    tree.tasks.push(revision);
    let response = project(&tree, &HashSet::from(["blocked".into()]), None);
    assert_eq!(
        response.groups[0]
            .items
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>(),
        ["todo"]
    );
    let runtime = TaskRuntime::builder()
        .work_item_id("active")
        .execution_status(ExecutionStatus::Ready)
        .build();
    tree.task_runtimes.push(runtime);
    assert!(
        project(&tree, &HashSet::new(), None).groups[0]
            .items
            .iter()
            .any(|i| i.id == "active" && i.state() == PendingWorkState::Queued)
    );
}

#[test]
fn largest_product_reply_size() {
    let mut tree = tree();
    for index in 0..68 {
        tree.projects.push(project_row(
            &format!("project-{index:03}"),
            "1",
            &format!("Project {index}: a representative project name"),
        ));
    }
    for index in 0..374 {
        let mut t = task(&format!("task_0123456789abcdef_{index:03}"));
        t.name = format!("Implement a representative pending work item with a descriptive title {index}");
        if index >= 120 {
            t.project_id = Some(format!("project-{:03}", index % 68));
        }
        tree.tasks.push(t);
    }
    let response = project(&tree, &HashSet::new(), None);
    let bytes = response.encode_to_vec();
    eprintln!("374 items, 68 projects, 120 ungrouped: {} protobuf bytes", bytes.len());
    assert!(bytes.len() < 256 * 1024, "reply should remain far below 4 MiB");
    assert_eq!(ListPendingWorkResponse::decode(bytes.as_slice()).unwrap(), response);
}
