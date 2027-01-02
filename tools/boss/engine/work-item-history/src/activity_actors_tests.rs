use boss_engine_storage_values::work_item_history::{
    ActivityActorFacts, ActivityCoordinatorCreation, ActivityCoordinatorStart, ActivityFeedSnapshot, ActivityPrRun,
    ActivityReviewRun, ActivityRunRecord, HistoryAuditRow, START_EXECUTION_RUN_BASIS, UNATTRIBUTED_WRITE,
};
use boss_protocol::{
    ActivityActor, ActivityActorRun, ActivityEvent, ActivityFeed, ActivityImportance, ActivityProduct,
    WorkItemHistoryEvent, WorkItemHistoryEventKind as Kind,
};
use serde_json::json;

use super::attach_activity_actors;

const PR: &str = "https://github.com/example/repo/pull/7";
const AT: i64 = 1_790_000_000;

fn row(property: &str, new_value: &str, actor: &str, basis: &str) -> HistoryAuditRow {
    HistoryAuditRow::builder()
        .id(1)
        .work_item_id("item")
        .property(property)
        .new_value(new_value)
        .actor(actor)
        .changed_at(AT.to_string())
        .basis(basis)
        .detail(json!({"batch_id": "batch"}).to_string())
        .build()
}

fn run(persona: &str, created_at: i64) -> ActivityRunRecord {
    run_id(persona, created_at, &format!("run-{persona}"))
}

fn run_id(persona: &str, created_at: i64, run_id: &str) -> ActivityRunRecord {
    ActivityRunRecord {
        persona: persona.to_owned(),
        agent_type: Some("claude".to_owned()),
        created_at,
        started_at: created_at,
        source: ActivityActorRun {
            work_item_id: "item".into(),
            execution_id: format!("exec-{persona}"),
            run_id: run_id.to_owned(),
        },
    }
}

fn actors(kind: Kind, row: HistoryAuditRow, facts: &ActivityActorFacts) -> Vec<ActivityActor> {
    let mut feed = ActivityFeed {
        events: vec![ActivityEvent {
            event: WorkItemHistoryEvent::builder()
                .id("audit:1")
                .work_item_id("item")
                .kind(kind)
                .title("Entry")
                .build(),
            ledger_id: 1,
            importance: ActivityImportance::Normal,
            product: ActivityProduct {
                id: "prod".into(),
                name: "Product".into(),
                slug: "product".into(),
            },
            actors: Vec::new(),
        }],
        next_cursor: None,
    };
    let snapshot = ActivityFeedSnapshot::builder().rows(vec![row]).build();
    attach_activity_actors(&mut feed, &snapshot, facts);
    feed.events.remove(0).actors
}

fn names(actors: &[ActivityActor]) -> Vec<&str> {
    actors.iter().map(|actor| actor.name.as_str()).collect()
}

fn started_facts(runs: &[(&str, i64)]) -> ActivityActorFacts {
    ActivityActorFacts {
        started_runs: runs.iter().map(|(persona, at)| run(persona, *at)).collect(),
        ..Default::default()
    }
}

#[test]
fn a_start_shows_only_the_run_that_write_started() {
    let start = || row("status", "active", "engine", START_EXECUTION_RUN_BASIS);
    let facts = started_facts(&[("Kira", AT - 600), ("Phlox", AT)]);
    assert_eq!(names(&actors(Kind::WorkItemStarted, start(), &facts)), ["Phlox"]);
    // Two candidates: it cannot be told which.
    let facts = started_facts(&[("Kira", AT - 1), ("Phlox", AT)]);
    assert!(actors(Kind::WorkItemStarted, start(), &facts).is_empty());
    // A status write that did not start a run says nothing about one.
    let facts = started_facts(&[("Phlox", AT)]);
    let moved = row("status", "active", "human", "test");
    assert!(actors(Kind::WorkItemStarted, moved, &facts).is_empty());
}

#[test]
fn a_replacement_for_a_deferred_launch_matches_the_original_started_row() {
    let mut replacement = run_id("Phlox", AT + 600, "retry");
    replacement.started_at = AT;
    let facts = ActivityActorFacts {
        started_runs: vec![replacement],
        coordinator_started: vec![ActivityCoordinatorStart {
            run_id: "retry".into(),
            background: false,
        }],
        ..Default::default()
    };
    let shown = actors(
        Kind::WorkItemStarted,
        row("status", "active", "engine", START_EXECUTION_RUN_BASIS),
        &facts,
    );
    assert_eq!(names(&shown), ["Picard", "Phlox"]);
    assert_eq!(shown[0].role, "started it as the coordinator");
    assert_eq!(shown[1].run.as_ref().map(|run| run.run_id.as_str()), Some("retry"));
}

#[test]
fn only_the_replacement_inherits_the_deferred_start_time() {
    let mut replacement = run_id("Phlox", AT + 600, "retry");
    replacement.started_at = AT;
    // A later automatic run of the same execution keeps its own time, so the
    // Started row cannot become ambiguous or credit it to the coordinator.
    let later_automatic = run_id("Kira", AT + 1_200, "later-automatic");
    let facts = ActivityActorFacts {
        started_runs: vec![replacement, later_automatic],
        coordinator_started: vec![ActivityCoordinatorStart {
            run_id: "retry".into(),
            background: false,
        }],
        ..Default::default()
    };
    let shown = actors(
        Kind::WorkItemStarted,
        row("status", "active", "engine", START_EXECUTION_RUN_BASIS),
        &facts,
    );
    assert_eq!(names(&shown), ["Picard", "Phlox"]);
    assert_eq!(shown[1].run.as_ref().map(|run| run.run_id.as_str()), Some("retry"));
}

#[test]
fn a_pull_request_shows_each_agent_who_had_worked_on_it_by_then() {
    let facts = ActivityActorFacts {
        pr_runs: [
            ("Phlox", AT - 30),
            ("Seven", AT - 20),
            ("Phlox", AT - 10),
            ("Kira", AT + 10),
        ]
        .into_iter()
        .map(|(persona, at)| ActivityPrRun {
            pr_url: PR.into(),
            run: run(persona, at),
        })
        .collect(),
        ..Default::default()
    };
    let published = row("pr_draft_published", PR, "engine", "test");
    assert_eq!(names(&actors(Kind::PrPublished, published, &facts)), ["Phlox", "Seven"]);
}

#[test]
fn a_completed_review_lists_reporting_reviewers_then_the_reconciler() {
    let member = |persona: &str, role: &str, reported| ActivityReviewRun {
        batch_id: "batch".into(),
        role: role.into(),
        reported,
        run: run(persona, AT),
    };
    let facts = ActivityActorFacts {
        review_runs: vec![
            member("Seven", "supervisor", true),
            member("Phlox", "claude_reviewer", true),
            member("Kira", "codex_reviewer", false),
        ],
        ..Default::default()
    };
    let done = actors(
        Kind::ReviewCompleted,
        row("review_batch", "completed", "engine", "test"),
        &facts,
    );
    assert_eq!(names(&done), ["Phlox", "Seven"]);
    assert_eq!(done[1].role, "combined the reviews");
    assert!(done[1].reconciler && !done[0].reconciler);
    let started = actors(
        Kind::ReviewStarted,
        row("review_batch", "started", "engine", "test"),
        &facts,
    );
    assert_eq!(names(&started), ["Phlox", "Kira"]);
    let failed = row("review_batch", "failed", "engine", "test");
    assert!(actors(Kind::ReviewCompleted, failed, &facts).is_empty());
}

#[test]
fn the_coordinator_is_shown_only_on_what_it_is_recorded_as_doing() {
    let facts = ActivityActorFacts {
        coordinator_created: vec![ActivityCoordinatorCreation {
            work_item_id: "item".into(),
            background: true,
        }],
        ..Default::default()
    };
    let none = ActivityActorFacts::default();
    let created = || row("status", "todo", "engine", "test");
    assert_eq!(names(&actors(Kind::WorkItemCreated, created(), &facts)), ["Picard"]);
    assert!(actors(Kind::WorkItemCreated, created(), &none).is_empty());

    let archived =
        |actor: &str, basis: &str| actors(Kind::WorkItemArchived, row("status", "archived", actor, basis), &none);
    for (actor, role) in [
        ("boss", "archived it as the coordinator"),
        ("bg_coordinator", "archived it as the background coordinator"),
    ] {
        let shown = archived(actor, "test");
        assert_eq!(names(&shown), ["Picard"]);
        assert_eq!(shown[0].role, role);
    }
    assert!(archived("boss", UNATTRIBUTED_WRITE).is_empty());
    assert!(archived("human", "test").is_empty());
}

#[test]
fn a_started_review_shows_the_attempt_that_was_running_then() {
    let member = |persona: &str, role: &str, reported, at, run| ActivityReviewRun {
        batch_id: "batch".into(),
        role: role.into(),
        reported,
        run: run_id(persona, at, run),
    };
    let facts = ActivityActorFacts {
        review_runs: vec![
            member("Phlox", "claude_reviewer", false, AT + 100, "retry"),
            member("Phlox", "claude_reviewer", true, AT, "first"),
            member("Seven", "supervisor", false, AT, "sup"),
        ],
        ..Default::default()
    };
    let started = actors(
        Kind::ReviewStarted,
        row("review_batch", "started", "engine", "test"),
        &facts,
    );
    assert_eq!(names(&started), ["Phlox"]);
    assert_eq!(started[0].run.as_ref().map(|run| run.run_id.as_str()), Some("first"));
}
