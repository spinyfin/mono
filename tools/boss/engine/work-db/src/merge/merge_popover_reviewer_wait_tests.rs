use super::*;
use boss_protocol::{GatekeeperTriggerKind, StatusReasonSummary, TaskKind};

fn card() -> Task {
    Task::builder()
        .id("card")
        .product_id("product")
        .name("Change")
        .description("")
        .created_at("")
        .updated_at("")
        .kind(TaskKind::Chore)
        .status(TaskStatus::InReview)
        .pr_url("https://github.com/example/repo/pull/42")
        .build()
}

fn capture(name: &str, task: &Task, status: &MergePopoverStatus) {
    if let Ok(output) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
        let mut task = task.clone();
        task.merge_popover_status = Some(status.clone());
        std::fs::write(
            std::path::Path::new(&output).join(format!("wait-{name}.json")),
            serde_json::to_vec_pretty(&serde_json::json!({"task": task})).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn blocked_revision_waits_for_its_next_actor() {
    for (name, actor, reason, summary) in [
        (
            "main-ci",
            NEXT_ACTOR_EXTERNAL,
            None,
            "Waiting for main to pass Rust checks",
        ),
        (
            "conflict",
            NEXT_ACTOR_BOSS,
            None,
            "Boss is resolving the merge conflict",
        ),
        (
            "dispatch",
            NEXT_ACTOR_EXTERNAL,
            Some("outside_window"),
            "Waiting for the dispatch window",
        ),
        ("owner", NEXT_ACTOR_HUMAN, None, "A choice is needed"),
    ] {
        let mut task = card();
        task.has_in_progress_revision = true;
        task.in_revision_blocked_only = true;
        task.in_progress_revision_status = Some(Box::new(
            StatusReasonSummary::builder()
                .tone("pending")
                .summary(summary)
                .next_actor(actor)
                .maybe_dispatch_wait_reason(reason)
                .build(),
        ));
        let status = resolve(&task, None);
        capture(name, &task, &status);
        assert_eq!(status.next_actor.as_deref(), Some(actor));
        if actor == NEXT_ACTOR_HUMAN {
            assert!(status.detail.contains("Open the blocked revision"));
            assert_eq!(status.action.as_deref(), Some(MERGE_POPOVER_ACTION_OPEN_REVISION));
        } else {
            assert_eq!(status.detail, summary);
            assert_eq!(status.summary, "Merge: waiting for revision");
            assert!(status.action.is_none());
            assert_eq!(status.tone, "progress");
            assert!(!status.detail.contains("Open"));
            if actor == NEXT_ACTOR_EXTERNAL {
                assert_eq!(
                    status.next_step.as_deref(),
                    Some(if reason.is_some() {
                        "Waiting on the revision's dispatch hold. Nothing is needed from you."
                    } else {
                        "Waiting on an external dependency. Nothing is needed from you."
                    })
                );
            }
        }
    }
}

#[test]
fn queued_ci_judgement_owns_failed_checks() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE gatekeeper_events(work_item_id TEXT, state TEXT, trigger_kind TEXT);")
        .unwrap();
    for trigger in GatekeeperTriggerKind::ALL.iter().copied() {
        conn.execute("DELETE FROM gatekeeper_events", []).unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events VALUES ('card', 'queued', ?1)",
            [trigger.as_str()],
        )
        .unwrap();
        let mut task = card();
        task.ci_required_state = Some("fail".into());
        let mut tasks = vec![task];
        let triggers = attach_background_review(&conn, &mut tasks, &mut []);
        let resolve_event = |task: &Task| {
            resolve_with_reviewer_scope(task, None, None, false, None, true, triggers.get(&task.id).copied())
        };
        let status = resolve_event(&tasks[0]);
        capture(trigger.as_str(), &tasks[0], &status);
        assert!(tasks[0].background_review_state.is_some());
        if trigger.is_ci_judgement() {
            assert_eq!(status.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
            assert!(status.action.is_none());
            assert!(status.detail.contains("deciding how to handle the failed checks"));
        } else {
            assert_eq!(status, resolve(&tasks[0], None));
        }
        // A judgement about previous failures must not hide a now-green head.
        tasks[0].ci_required_state = Some("success".into());
        assert_eq!(resolve_event(&tasks[0]), resolve(&tasks[0], None));
        // The emergency switch retains the original active-event override.
        let legacy =
            resolve_with_reviewer_scope(&tasks[0], None, None, false, None, false, triggers.get("card").copied());
        assert!(legacy.detail.contains("background reviewer is evaluating"));
    }
}
