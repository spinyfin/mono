use super::*;
use boss_protocol::{TaskKind, TaskStatus};
use boss_work_db::WorkDbTestCreators;
use rusqlite::{OptionalExtension, params};

pub(super) fn fixture(
    kind: &TaskKind,
    status: &TaskStatus,
    deleted: bool,
) -> (Arc<ServerState>, tempfile::TempDir, String, String) {
    let (state, dir, execution, mut task) = live_chore_execution();
    if *kind == TaskKind::Revision {
        state.work_db.connect().unwrap().execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/example/repo/pull/1' WHERE id = ?1",
            [&task],
        )
        .unwrap();
        let revision = state
            .work_db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&task)
                    .description("Original brief")
                    .autostart(false)
                    .build(),
                &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
            )
            .unwrap();
        if matches!(status, TaskStatus::Done | TaskStatus::Archived) {
            state
                .work_db
                .connect()
                .unwrap()
                .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&task])
                .unwrap();
        }
        task = revision.id;
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET work_item_id = ?2, kind = 'revision_implementation' WHERE id = ?1",
                params![execution, task],
            )
            .unwrap();
    } else if matches!(
        kind,
        TaskKind::Design | TaskKind::DesignPostmortem | TaskKind::ProjectTask | TaskKind::Task
    ) {
        let product: String = state
            .work_db
            .connect()
            .unwrap()
            .query_row("SELECT product_id FROM tasks WHERE id = ?1", [&task], |row| row.get(0))
            .unwrap();
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(product)
                    .name("Question project")
                    .no_design_task(true)
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET project_id = ?2 WHERE id = ?1",
                params![task, project.id],
            )
            .unwrap();
    }
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = ?2, status = ?3,
         pr_url = CASE WHEN ?3 = 'in_review' THEN 'https://github.com/example/repo/pull/1' ELSE NULL END,
         blocked_reason = CASE WHEN ?3 = 'blocked' THEN 'ci_failed' ELSE NULL END,
         blocked_detail = CASE WHEN ?3 = 'blocked' THEN 'Existing blocker' ELSE NULL END,
         deleted_at = CASE WHEN ?4 THEN '123' ELSE NULL END WHERE id = ?1",
            params![task, kind.as_str(), status.as_str(), deleted],
        )
        .unwrap();
    (state, dir, execution, task)
}

/// All protocol kinds/statuses, all answer types and both deletion states:
/// live parents expose a card that can be answered and submitted; deleted
/// parents retain history without creating an actionable attention.
///
/// Every case needs its own server and database, so the matrix is one test
/// per kind rather than one test for all of it: run as a single test, its 480
/// cases executed back to back on one thread and that test alone set the wall
/// time of whichever shard it landed in. Separate tests let libtest run the
/// kinds side by side and let the shard partition spread them out.
/// `matrix_covers_every_kind` keeps the list below exhaustive.
macro_rules! answerable_surface_per_kind {
    ($($name:ident => $kind:ident),+ $(,)?) => {
        mod blocked_question_always_has_an_answerable_surface {
            use super::*;

            const KINDS: &[TaskKind] = &[$(TaskKind::$kind),+];

            #[test]
            fn matrix_covers_every_kind() {
                assert_eq!(KINDS, TaskKind::ALL);
            }

            $(
                #[tokio::test]
                async fn $name() {
                    exercise_kind(&TaskKind::$kind).await;
                }
            )+
        }
    };
}

answerable_surface_per_kind! {
    chore => Chore,
    design => Design,
    followup => Followup,
    investigation => Investigation,
    design_postmortem => DesignPostmortem,
    project_task => ProjectTask,
    revision => Revision,
    task => Task,
}

async fn exercise_kind(kind: &TaskKind) {
    for status in TaskStatus::ALL {
        for (payload, answer) in [
            (operator_question_payload(), "yes"),
            (operator_question_payload(), "no"),
            (multiple_choice::multiple_choice_payload(), "Gradual"),
            (prerequisite_question_payload(), "yes"),
            (prerequisite_question_payload(), "no"),
        ] {
            for deleted in [false, true] {
                exercise(kind, status, payload.clone(), answer, deleted).await;
            }
        }
    }
}

async fn exercise(kind: &TaskKind, status: &TaskStatus, payload: Value, answer: &str, deleted: bool) {
    let (state, _dir, execution, task) = fixture(kind, status, deleted);
    let prerequisite = payload["question"]["answer_type"]["kind"] == "create_prerequisite_task";
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(&execution, ProposalKind::RunDone, payload.clone()),
        )
        .await,
    );
    let questions = state.work_db.list_operator_questions(&task).unwrap();
    assert_eq!(questions.len(), 1, "{kind:?}/{status:?}/{deleted}");
    let open = questions[0].status == boss_protocol::OperatorQuestionStatus::Open;
    assert_eq!(
        open,
        !deleted && matches!(status, TaskStatus::Todo | TaskStatus::Active)
    );
    let attention: Option<String> = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT a.id FROM attentions a JOIN attention_groups g ON g.id = a.group_id
         WHERE g.source_task_id = ?1 AND g.kind = 'question' AND g.state = 'open'",
            [&task],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    if deleted {
        assert!(attention.is_none());
        return;
    }
    if open {
        assert!(attention.is_none());
        let typed_answer = if answer == "Gradual" {
            boss_protocol::OperatorAnswer::MultipleChoice { value: answer.into() }
        } else {
            boss_protocol::OperatorAnswer::YesNo { value: answer == "yes" }
        };
        state.work_db.answer_operator_question(&task, typed_answer).unwrap();
        assert_eq!(
            state.work_db.list_operator_questions(&task).unwrap()[0].status,
            boss_protocol::OperatorQuestionStatus::Answered
        );
        return;
    }
    let id = attention.expect("unparkable question must be actionable");
    let group = state
        .work_db
        .answer_attention(&id, Some(answer.into()), false, false)
        .unwrap();
    let members = state.work_db.list_attentions_for_group(&group.id).unwrap();
    assert_eq!(members.len(), 1);
    let prompt = members[0].prompt_text.as_deref().unwrap();
    let heading: String = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT 'Question from T' || short_id || ' ' || name FROM tasks WHERE id = ?1",
            [&task],
            |row| row.get(0),
        )
        .unwrap();
    assert!(prompt.starts_with(&heading));
    assert!(prompt.contains(payload["question"]["explanation"].as_str().unwrap()));
    if prerequisite {
        assert!(prompt.contains("Fix the retention-cleanup fixture race"));
        assert!(prompt.contains("The shared fixture races retention cleanup. Fix it on main."));
    }
    let result = state
        .work_db
        .action_attention_group(
            &group.id,
            false,
            &Default::default(),
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        )
        .unwrap();
    assert_eq!(result.group.state, "actioned");
    assert_eq!(result.produced_work_item_ids.len(), 1);
    let produced = &result.produced_work_item_ids[0];
    let (description, produced_kind): (String, String) = state
        .work_db
        .connect()
        .unwrap()
        .query_row("SELECT description, kind FROM tasks WHERE id = ?1", [produced], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert!(description.contains(&format!("**Answer:** {answer}")));
    assert_eq!(
        produced_kind,
        if *status == TaskStatus::InReview || (*kind == TaskKind::Revision && *status == TaskStatus::Blocked) {
            "revision"
        } else if group.association_project_id.is_some() {
            "design"
        } else {
            "chore"
        }
    );
    let deps = state
        .work_db
        .list_dependencies(boss_protocol::ListDependenciesInput {
            work_item: produced.clone(),
            direction: None,
        })
        .unwrap();
    if prerequisite && answer == "yes" {
        assert_eq!(deps.prerequisites.len(), 1);
        let (name, brief): (String, String) = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT name, description FROM tasks WHERE id = ?1",
                [&deps.prerequisites[0].prerequisite_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(name, "Fix the retention-cleanup fixture race");
        assert_eq!(brief, "The shared fixture races retention cleanup. Fix it on main.");
        let conn = state.work_db.connect().unwrap();
        let project_of = |id: &str| -> Option<String> {
            conn.query_row("SELECT project_id FROM tasks WHERE id = ?1", [id], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(project_of(produced), project_of(&task));
        let prerequisite_id = &deps.prerequisites[0].prerequisite_id;
        assert_eq!(project_of(prerequisite_id), project_of(&task));
        let kind: String = conn
            .query_row("SELECT kind FROM tasks WHERE id = ?1", [prerequisite_id], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            kind,
            if project_of(&task).is_some() {
                "project_task"
            } else {
                "chore"
            }
        );
    } else {
        assert!(deps.prerequisites.is_empty());
    }
    if *kind == TaskKind::Revision && *status == TaskStatus::Blocked {
        let execution_status: String = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT status FROM work_executions WHERE work_item_id = ?1 ORDER BY created_at DESC LIMIT 1",
                [produced],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            execution_status,
            if prerequisite && answer == "yes" {
                "waiting_dependency"
            } else {
                "ready"
            }
        );
        assert!(state.work_db.gating_prereqs_for(&task).unwrap().contains(produced));
    }
    let actual: String = state
        .work_db
        .connect()
        .unwrap()
        .query_row("SELECT status FROM tasks WHERE id = ?1", [&task], |row| row.get(0))
        .unwrap();
    assert_eq!(actual, status.as_str());
    if *status == TaskStatus::Blocked {
        let detail: String = state
            .work_db
            .connect()
            .unwrap()
            .query_row("SELECT blocked_detail FROM tasks WHERE id = ?1", [&task], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(detail, "Existing blocker");
    }
    assert!(
        state
            .work_db
            .record_worker_failure(&execution, "duplicate completion")
            .unwrap()
            .is_none()
    );
    assert_eq!(state.work_db.list_attentions_for_group(&group.id).unwrap().len(), 1);
}

/// An in-review parent cannot park, so an over-limit split still creates the
/// first PR and records the note, without opening a question or offering a
/// file-count bypass.
#[tokio::test]
async fn over_limit_split_on_in_review_creates_the_prerequisite_without_a_question() {
    for kind in [TaskKind::ProjectTask, TaskKind::Chore] {
        for resume_on_completion in [true, false] {
            over_limit_split_in_review_for_kind(&kind, resume_on_completion).await;
        }
    }
}

async fn over_limit_split_in_review_for_kind(kind: &TaskKind, resume_on_completion: bool) {
    let (state, _dir, execution, task) = fixture(kind, &TaskStatus::InReview, false);
    state
        .work_db
        .set_metadata(
            boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG,
            &resume_on_completion.to_string(),
        )
        .unwrap();
    submitted(
        call_with_peer(
            &state,
            Some(std::process::id() as libc::pid_t),
            submit_request(
                &execution,
                ProposalKind::RunDone,
                super::super::prerequisites::file_count_split_payload(),
            ),
        )
        .await,
    );
    assert!(
        state.work_db.list_operator_questions(&task).unwrap().is_empty(),
        "an over-limit split must not store a question"
    );
    let attention: Option<String> = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT a.id FROM attentions a JOIN attention_groups g ON g.id = a.group_id
         WHERE g.source_task_id = ?1 AND g.kind = 'question' AND g.state = 'open'",
            [&task],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert!(attention.is_none(), "an over-limit split must not open a question card");
    let (status, description): (String, String) = state
        .work_db
        .connect()
        .unwrap()
        .query_row("SELECT status, description FROM tasks WHERE id = ?1", [&task], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(status, "in_review");
    assert!(description.contains("Over-limit change split automatically"));
    assert!(
        !description.contains("Bypass limit"),
        "an over-limit split must not offer a file-count bypass: {description}"
    );
    let created: i64 = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE name = 'Extract the first capability' AND deleted_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(created, 1, "{kind:?}");
    let continuation: Option<(String, String, Option<String>)> = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id, status, blocked_reason FROM tasks
             WHERE kind = 'revision' AND deleted_at IS NULL
               AND parent_task_id = ?1
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [&task],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .unwrap();
    let waiting_item = if resume_on_completion {
        assert!(
            continuation.is_none(),
            "the revision is created when the prerequisite completes"
        );
        task
    } else {
        let (id, status, reason) = continuation.expect("flag OFF retains the split-time waiting revision");
        assert_eq!(status, "blocked");
        assert_eq!(reason.as_deref(), Some("dependency"));
        id
    };
    let edge: i64 = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_item_dependencies
             WHERE dependent_id = ?1 AND relation = 'blocks'
               AND prerequisite_id IN (SELECT id FROM tasks WHERE name = 'Extract the first capability')",
            [&waiting_item],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(edge, 1, "waiting item {waiting_item} {kind:?}");
}
