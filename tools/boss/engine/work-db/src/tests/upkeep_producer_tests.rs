//! Parking at every upkeep producer: one registry, one parameterised test.
//!
//! A parked row atrophies — no automated CI fixing, conflict resolution, AI
//! review, re-dispatch or other upkeep runs for it (see [`crate::parking`]).
//! Each producer's SQL candidate listing therefore ANDs in
//! [`crate::parking::upkeep_eligible_task_sql`], so a parked row is never even
//! nominated.
//!
//! [`PRODUCERS`] is the registry of those listings. The test below runs every
//! entry twice against a fresh database: once with the planted row un-parked
//! (the control, proving the fixture really is something the producer
//! nominates) and once with the same row carrying nothing but a park stamp —
//! on the row itself, or on its project — and asserts the producer no longer
//! nominates it. The stamp is written straight into the column, not through
//! the park RPC, so what is under test is the listing's own predicate and not
//! the cancellations a real park performs on pending executions.
//!
//! **Adding a producer.** A new sweep, watcher or rescue path that lists work
//! items to act on must add an entry here, with a fixture that its listing
//! nominates. Forgetting the predicate in that listing then fails this test
//! instead of quietly upkeeping parked work. A listing that is deliberately
//! *not* excluded — because it also records a fact that is not upkeep, such as
//! the merge poller noticing that a PR merged — is registered as
//! [`Stance::KeepsParked`] with the reason, so the exemption is explicit and
//! checked the other way round.
//!
//! Producers that have no SQL listing of their own (the merge poller's per-PR
//! reactions, the review-enqueue on a freshly detected PR, the project
//! postmortem sweep) are covered by the tests next to them; the inventory is
//! in the [`crate::parking`] module documentation.

use std::sync::atomic::{AtomicU32, Ordering};

use super::t16::{pr, seed_ci_remediation, seed_conflict_resolution, set_blocking_state};
use super::*;
use crate::{CiAcceptance, WorkerPrCompletionExtras, WorkerPrCompletionTarget};
use boss_protocol::{CreateProjectInput, ReviewBatchPhase, ReviewClassification, ReviewLanguageBucket, ReviewProfile};

/// What the registry expects of a producer once its row is parked.
#[derive(Debug, Clone, Copy)]
enum Stance {
    /// Never nominates a parked row.
    Excludes,
    /// Deliberately still nominates a parked row: the listing is shared with
    /// observing facts about the world, which is not upkeep. The consumer
    /// gates its reactions instead.
    KeepsParked { why: &'static str },
}

/// One upkeep producer's candidate listing.
struct Producer {
    /// The engine path that owns the listing, as it appears in failures.
    name: &'static str,
    stance: Stance,
    /// Plant a row the listing nominates and return its id.
    seed: fn(&WorkDb, &str) -> String,
    /// Run the listing and return the work item ids it nominates.
    nominated: fn(&WorkDb) -> Vec<String>,
}

const REPO: &str = "https://github.com/spinyfin/mono";

/// A PR number no other fixture row in the database uses, so seeding the same
/// shape more than once never makes two rows share a PR.
fn fresh_pr_number() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1_000);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn fresh_pr() -> String {
    pr(fresh_pr_number())
}

/// A terminal-or-live execution of `kind` planted straight into `status`.
fn execution(db: &WorkDb, id: &str, kind: ExecutionKind, status: ExecutionStatus) -> WorkExecution {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(id.to_owned())
            .kind(kind)
            .status(status)
            .build(),
    )
    .unwrap()
}

/// The creation guard refuses a second row with the same name inside a few
/// seconds, so every planted row gets a name of its own.
fn unique_name(name: &str) -> String {
    format!("{name} {}", fresh_pr_number())
}

fn chore(db: &WorkDb, product: &str, name: &str) -> String {
    create_test_chore_manual(db, product, unique_name(name)).id
}

/// A chore that autostarts, for the shapes that depend on it.
fn autostart_chore(db: &WorkDb, product: &str, name: &str) -> String {
    create_test_chore(db, product, unique_name(name)).id
}

fn set_row(db: &WorkDb, id: &str, assignments: &str) {
    db.connect()
        .unwrap()
        .execute(&format!("UPDATE tasks SET {assignments} WHERE id = ?1"), [id])
        .unwrap();
}

/// A `pr_review` execution for `id`, forced into `status`.
fn pr_review_execution(db: &WorkDb, id: &str, status: &str) {
    let (execution, _) = db.create_pr_review_execution_dedup(id, REPO).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = ?2 WHERE id = ?1",
            rusqlite::params![execution.id, status],
        )
        .unwrap();
}

fn batch_input(cycle_root_id: &str) -> ReviewBatchCreateInput {
    let number = fresh_pr_number();
    ReviewBatchCreateInput::builder()
        .cycle_root_id(cycle_root_id)
        .base_sha("base-sha")
        .classification(
            ReviewClassification::builder()
                .changed_files(vec!["tools/boss/engine/pr-review/src/parsing.rs".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(ReviewProfile::Light)
                .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
                .additions(12)
                .deletions(3)
                .build(),
        )
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(i64::from(number))
        .pr_url(format!("https://github.com/example/repo/pull/{number}"))
        .target_sha(format!("head-sha-{number}"))
        .build()
}

fn ids<T>(rows: Vec<T>, id: impl Fn(&T) -> String) -> Vec<String> {
    rows.iter().map(id).collect()
}

// ── Fixtures: one row each listing nominates ───────────────────────────────

fn seed_dispatch_failed(db: &WorkDb, product: &str) -> String {
    let id = autostart_chore(db, product, "dispatch failed");
    assert!(
        db.bounce_dispatch_failed_to_backlog(&id, "lease_failed", "cube: refusing to move backwards")
            .unwrap()
    );
    let stamp = (boss_engine_utils::epoch_time::now_epoch_secs() - 10_000).to_string();
    set_row(db, &id, &format!("dispatch_failed_at = '{stamp}'"));
    id
}

fn seed_orphan_active(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "orphan active");
    set_row(db, &id, "status = 'active', updated_at = '100'");
    id
}

fn seed_dead_pr_review(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "dead review");
    set_row(db, &id, &format!("status = 'in_review', pr_url = '{}'", fresh_pr()));
    pr_review_execution(db, &id, "failed");
    id
}

fn seed_dead_batch_member(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "dead batch member");
    let dispatch = db.create_pre_merge_review_batch(batch_input(&id), REPO).unwrap();
    let ReviewBatchDispatch::Created { executions, .. } = dispatch else {
        panic!("expected a newly-created review batch, got {dispatch:?}");
    };
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'orphaned' WHERE id = ?1",
            [&executions[0].id],
        )
        .unwrap();
    id
}

fn seed_stalled_reviewer(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "stalled reviewer");
    set_row(db, &id, &format!("status = 'active', pr_url = '{}'", fresh_pr()));
    pr_review_execution(db, &id, "failed");
    id
}

fn seed_awaiting_admission(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "awaiting admission");
    set_row(db, &id, &format!("status = 'active', pr_url = '{}'", fresh_pr()));
    db.create_attention_item(CreateAttentionItemInput {
        work_item_id: Some(id.clone()),
        kind: "pr_review_admission_deferred".to_owned(),
        title: "Review admission deferred".to_owned(),
        body_markdown: String::new(),
        execution_id: None,
        status: None,
        resolved_at: None,
    })
    .unwrap();
    id
}

fn seed_pr_binding(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "mis-bound pr");
    execution(db, &id, ExecutionKind::ChoreImplementation, ExecutionStatus::Completed);
    let number = fresh_pr_number();
    set_row(
        db,
        &id,
        &format!(
            "status = 'in_review', pr_url = '{}', origin_pr_number = {number}",
            pr(number)
        ),
    );
    id
}

fn seed_abandoned_branch(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "abandoned branch");
    let run = execution(db, &id, ExecutionKind::ChoreImplementation, ExecutionStatus::Failed);
    let finished = (boss_engine_utils::epoch_time::now_epoch_secs() - 3_600).to_string();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions
             SET workspace_path = '/tmp/abandoned', finished_at = ?2, pr_url = NULL
             WHERE id = ?1",
            rusqlite::params![run.id, finished],
        )
        .unwrap();
    id
}

fn seed_stranded_ci_attempt(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "stranded ci attempt");
    let url = fresh_pr();
    set_blocking_state(db, &id, "blocked", Some("ci_failure"), Some(&url), "100");
    seed_ci_remediation(db, product, &id, &url, "sha-ci", None);
    id
}

fn seed_stranded_blocked(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "stranded blocked parent");
    let url = fresh_pr();
    set_blocking_state(db, &id, "blocked", None, Some(&url), "100");
    seed_conflict_resolution(db, product, &id, &url, Some("rev_stranded"));
    id
}

fn seed_in_review(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "in review");
    set_blocking_state(db, &id, "in_review", None, Some(&fresh_pr()), "100");
    id
}

fn seed_waiting_on_ci(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "delivered ahead of CI");
    let pr = fresh_pr();
    set_blocking_state(db, &id, "active", None, None, "100");
    let run = execution(db, &id, ExecutionKind::ChoreImplementation, ExecutionStatus::Running);
    db.record_worker_pr_completion_with_extras(
        &run.id,
        &pr,
        WorkerPrCompletionTarget::InReview,
        WorkerPrCompletionExtras::builder()
            .pr_head_after("head")
            .ci_acceptance(CiAcceptance {
                head: "head",
                review_pending: false,
            })
            .build(),
    )
    .unwrap()
    .unwrap();
    id
}

fn seed_blocked_conflict(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "blocked on conflict");
    set_blocking_state(db, &id, "blocked", Some("merge_conflict"), Some(&fresh_pr()), "100");
    id
}

fn seed_blocked_ci(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "blocked on ci");
    set_blocking_state(db, &id, "blocked", Some("ci_failure"), Some(&fresh_pr()), "100");
    id
}

fn seed_blocked_other_with_pr(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "dependency blocked with PR");
    set_blocking_state(db, &id, "blocked", Some("dependency"), Some(&fresh_pr()), "100");
    id
}

fn seed_blocked_positioning_refused_with_pr(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "positioning refused with PR");
    set_blocking_state(
        db,
        &id,
        "blocked",
        Some(WORKSPACE_POSITIONING_REFUSED),
        Some(&fresh_pr()),
        "100",
    );
    id
}

fn seed_blocked_merge_watch_with_pr(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "worker failed with PR");
    set_blocking_state(db, &id, "blocked", Some("worker_failed"), Some(&fresh_pr()), "100");
    id
}

fn seed_pending_merge_disarm(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "pending disarm");
    let pr = fresh_pr();
    set_blocking_state(db, &id, "in_review", None, Some(&pr), "100");
    db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&id)
            .pr_url(&pr)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    db.start_merge_conflict_resolution(&id, &pr, "main").unwrap();
    db.stop_merge_conflict_resolution(&id, "manual_abandon").unwrap();
    id
}

fn seed_dependency_blocked(db: &WorkDb, product: &str) -> String {
    let id = chore(db, product, "blocked on a dependency");
    set_blocking_state(db, &id, "blocked", Some("dependency"), None, "100");
    id
}

fn seed_stuck_todo_execution(db: &WorkDb, product: &str) -> String {
    let id = autostart_chore(db, product, "stuck todo");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'waiting_dependency' WHERE work_item_id = ?1",
            [&id],
        )
        .unwrap();
    id
}

fn seed_waiting_writer(db: &WorkDb, product: &str) -> String {
    let parent = chore(db, product, "revision parent");
    let id = next_id("task");
    let now = now_string();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at, parent_task_id)
             VALUES (?1, ?2, 'revision', 'waiting writer', '', 'in_review', ?3, ?3, ?4)",
            rusqlite::params![id, product, now, parent],
        )
        .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(id.clone())
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::WaitingDependency)
            .build(),
    )
    .unwrap();
    id
}

// ── The registry ───────────────────────────────────────────────────────────

const PRODUCERS: &[Producer] = &[
    Producer {
        name: "merge-flow recovery (list_active_merge_intent_candidates)",
        stance: Stance::Excludes,
        seed: |db, product| {
            let id = seed_in_review(db, product);
            let pr = db.get_pr_status_snapshot(&id).unwrap().unwrap().pr_url.unwrap();
            db.record_merge_intent(&id, &pr, Some("head")).unwrap();
            id
        },
        nominated: |db| {
            ids(db.list_active_merge_intent_candidates().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    Producer {
        name: "stuck-item progression (list_progression_candidates)",
        stance: Stance::Excludes,
        seed: |db, product| {
            let id = chore(db, product, "stuck progression candidate");
            set_row(
                db,
                &id,
                "status = 'blocked', blocked_reason = 'merge_conflict', progression_grace_waived_at = strftime('%s','now')",
            );
            id
        },
        nominated: |db| {
            ids(db.list_progression_candidates(None).unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    // Re-dispatch of work the engine lost track of.
    Producer {
        name: "orphan re-dispatch (list_orphan_active_candidates)",
        stance: Stance::Excludes,
        seed: seed_orphan_active,
        nominated: |db| db.list_orphan_active_candidates(0).unwrap(),
    },
    Producer {
        name: "dispatch-failure recovery (list_dispatch_failed_recovery_candidates)",
        stance: Stance::Excludes,
        seed: seed_dispatch_failed,
        nominated: |db| db.list_dispatch_failed_recovery_candidates(300).unwrap(),
    },
    Producer {
        name: "abandoned-branch sweep (list_abandoned_pushed_branch_candidates)",
        stance: Stance::Excludes,
        seed: seed_abandoned_branch,
        nominated: |db| {
            ids(
                db.list_abandoned_pushed_branch_candidates(60, 1_000_000).unwrap(),
                |c| c.work_item_id.clone(),
            )
        },
    },
    Producer {
        name: "PR-binding repair (list_pr_binding_repair_candidates)",
        stance: Stance::Excludes,
        seed: seed_pr_binding,
        nominated: |db| ids(db.list_pr_binding_repair_candidates().unwrap(), |c| c.task_id.clone()),
    },
    // AI review scheduling and recovery.
    Producer {
        name: "dead-review recovery (list_dead_pr_review_candidates)",
        stance: Stance::Excludes,
        seed: seed_dead_pr_review,
        nominated: |db| ids(db.list_dead_pr_review_candidates().unwrap(), |c| c.work_item_id.clone()),
    },
    Producer {
        name: "dead-review recovery for batches (list_dead_review_batch_member_candidates)",
        stance: Stance::Excludes,
        seed: seed_dead_batch_member,
        nominated: |db| {
            ids(db.list_dead_review_batch_member_candidates().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    Producer {
        name: "reviewer fallback (list_tasks_with_stalled_reviewer)",
        stance: Stance::Excludes,
        seed: seed_stalled_reviewer,
        nominated: |db| ids(db.list_tasks_with_stalled_reviewer(600).unwrap(), |row| row.0.clone()),
    },
    Producer {
        name: "deferred review admission (list_tasks_awaiting_pre_merge_review_admission)",
        stance: Stance::Excludes,
        seed: seed_awaiting_admission,
        nominated: |db| {
            ids(db.list_tasks_awaiting_pre_merge_review_admission().unwrap(), |c| {
                c.task_id.clone()
            })
        },
    },
    // CI and conflict remediation.
    Producer {
        name: "stranded CI-remediation rescue (list_stranded_ci_remediation_attempts)",
        stance: Stance::Excludes,
        seed: seed_stranded_ci_attempt,
        nominated: |db| {
            ids(db.list_stranded_ci_remediation_attempts().unwrap(), |a| {
                a.work_item_id.clone()
            })
        },
    },
    Producer {
        name: "stranded blocked-parent rescue (list_chores_stranded_blocked_remediation)",
        stance: Stance::Excludes,
        seed: seed_stranded_blocked,
        nominated: |db| {
            ids(db.list_chores_stranded_blocked_remediation().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    // The merge poller's passes that only ever act on an open PR.
    Producer {
        name: "speculative conflict prediction and stacked-PR offers (list_chores_pending_upkeep_check)",
        stance: Stance::Excludes,
        seed: seed_in_review,
        nominated: |db| {
            ids(db.list_chores_pending_upkeep_check().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    // Dependency cascade follow-up.
    // Runs before the stuck-execution promotion below: that promotion also
    // wakes waiting writers, so it would consume this fixture first.
    Producer {
        name: "waiting-writer wake-up (promote_waiting_writers)",
        stance: Stance::Excludes,
        seed: seed_waiting_writer,
        nominated: |db| {
            let mut conn = db.connect().unwrap();
            let tx = conn.transaction().unwrap();
            let promoted =
                crate::revision_sequencing::promote_waiting_writers(&mut PendingEvents::new(), &tx, None).unwrap();
            tx.commit().unwrap();
            promoted
        },
    },
    Producer {
        name: "stuck-execution promotion (promote_todo_autostart_stuck_executions)",
        stance: Stance::Excludes,
        seed: seed_stuck_todo_execution,
        nominated: |db| db.promote_todo_autostart_stuck_executions().unwrap(),
    },
    Producer {
        name: "reviewed-head CI refresh (list_reviewed_heads_awaiting_ci)",
        stance: Stance::Excludes,
        seed: |db, product| {
            let id = seed_in_review(db, product);
            set_row(
                db,
                &id,
                "pr_head_sha = 'reviewed-head', last_reviewed_sha = 'reviewed-head', ci_required_state = 'in_progress'",
            );
            id
        },
        nominated: |db| {
            ids(db.list_reviewed_heads_awaiting_ci().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    // Listings shared with recording facts: still nominate a parked row; the
    // consumer withholds the upkeep half (see `boss_engine_merge_poller`).
    Producer {
        name: "merge poller, in-review PRs (list_chores_pending_merge_check)",
        stance: Stance::KeepsParked {
            why: "the poller records that a parked in_review PR merged or closed; its open-PR reactions are gated in sweep_one",
        },
        seed: seed_in_review,
        nominated: |db| {
            ids(db.list_chores_pending_merge_check().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    Producer {
        name: "merge poller, delivered ahead of CI (list_ci_continuation_candidates)",
        stance: Stance::KeepsParked {
            why: "a held PR can still merge or close; open-PR reactions are gated in sweep_one and the hold's reconcile",
        },
        seed: seed_waiting_on_ci,
        nominated: |db| {
            ids(db.list_ci_continuation_candidates().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    Producer {
        name: "merge poller, blocked on conflict (list_chores_blocked_on_merge_conflict)",
        stance: Stance::KeepsParked {
            why: "a blocked PR can still merge or close; terminal facts are recorded, remediation is gated",
        },
        seed: seed_blocked_conflict,
        nominated: |db| {
            ids(db.list_chores_blocked_on_merge_conflict().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    Producer {
        name: "merge poller, blocked on CI (list_chores_blocked_on_ci_failure)",
        stance: Stance::KeepsParked {
            why: "a blocked PR can still merge or close; terminal facts are recorded, remediation is gated",
        },
        seed: seed_blocked_ci,
        nominated: |db| {
            ids(db.list_chores_blocked_on_ci_failure().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    Producer {
        name: "merge poller, blocked on other reasons (list_chores_blocked_other_with_pr)",
        stance: Stance::KeepsParked {
            why: "a dependency-blocked PR can still merge or close; terminal facts are recorded, remediation is gated",
        },
        seed: seed_blocked_other_with_pr,
        nominated: |db| {
            ids(db.list_chores_blocked_other_with_pr().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    Producer {
        name: "merge poller, blocked on positioning refusal (list_chores_blocked_on_positioning_refusal)",
        stance: Stance::KeepsParked {
            why: "a positioning-refused PR can merge or close; watched only for terminal facts, never open-PR upkeep",
        },
        seed: seed_blocked_positioning_refused_with_pr,
        nominated: |db| {
            ids(db.list_chores_blocked_on_positioning_refusal().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    Producer {
        name: "merge poller, blocked merge watch (list_chores_blocked_pending_merge_watch)",
        stance: Stance::KeepsParked {
            why: "an unlisted blocked PR can still merge; watched solely to record a merge",
        },
        seed: seed_blocked_merge_watch_with_pr,
        nominated: |db| {
            ids(db.list_chores_blocked_pending_merge_watch().unwrap(), |c| {
                c.work_item_id.clone()
            })
        },
    },
    Producer {
        name: "merge poller, pending GitHub auto-merge disarms (list_pending_merge_disarms)",
        stance: Stance::KeepsParked {
            why: "turning off GitHub auto-merge is owed even when the card is parked, moved, or waiting on deletion sign-off",
        },
        seed: seed_pending_merge_disarm,
        nominated: |db| ids(db.list_pending_merge_disarms().unwrap(), |c| c.work_item_id.clone()),
    },
    Producer {
        name: "dependency cascade (list_dependency_blocked_candidates)",
        stance: Stance::KeepsParked {
            why: "a parked blocked:dependency row still flips to todo so its lifecycle position stays truthful; the mint point refuses to create an execution",
        },
        seed: seed_dependency_blocked,
        nominated: |db| ids(db.list_dependency_blocked_candidates().unwrap(), |row| row.0.clone()),
    },
];

// ── The test ───────────────────────────────────────────────────────────────

fn stamp_directly(db: &WorkDb, id: &str) {
    set_row(db, id, "parked_at = '1', parked_by = 'human', parked_via = 'direct'");
}

/// Park `project_id` and move `id` into it: the row keeps no stamp of its own,
/// so only the listing's project arm can exclude it.
fn park_through_project(db: &WorkDb, project_id: &str, id: &str) {
    set_row(db, id, &format!("project_id = '{project_id}'"));
    db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET parked_at = '1', parked_by = 'human', parked_via = 'direct' WHERE id = ?1",
            [project_id],
        )
        .unwrap();
}

/// Every producer is exercised against one shared database holding, for each,
/// a control row and two parked rows (stamped directly, and parked through its
/// project). Running a listing once and checking all three rows at once keeps
/// the test cheap and also proves that no producer's parked row leaks into
/// another producer's listing.
#[test]
fn a_parked_row_is_nominated_by_no_upkeep_producer() {
    let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let product = create_test_product_named(&db, "upkeep-registry").id;
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product)
                .name("parked project")
                .no_design_task(true)
                .build(),
        )
        .unwrap()
        .id;

    let planted: Vec<(&Producer, String, String, String)> = PRODUCERS
        .iter()
        .map(|producer| {
            let control = (producer.seed)(&db, &product);
            let direct = (producer.seed)(&db, &product);
            let via_project = (producer.seed)(&db, &product);
            (producer, control, direct, via_project)
        })
        .collect();
    for (_, _, direct, via_project) in &planted {
        stamp_directly(&db, direct);
        park_through_project(&db, &project, via_project);
    }

    let mut failures = Vec::new();
    for (producer, control, direct, via_project) in &planted {
        let nominated = (producer.nominated)(&db);
        if !nominated.contains(control) {
            failures.push(format!(
                "`{}`: the control fixture is not nominated by its own listing, so the exclusion check \
                 would pass vacuously — fix the fixture",
                producer.name
            ));
        }
        for (how, id) in [
            ("stamped directly", direct),
            ("parked through its project", via_project),
        ] {
            let listed = nominated.contains(id);
            match producer.stance {
                Stance::Excludes if listed => failures.push(format!(
                    "`{}` still nominates a row that is {how}: its candidate listing must AND in \
                     `parking::upkeep_eligible_task_sql`",
                    producer.name
                )),
                Stance::KeepsParked { why } if !listed => failures.push(format!(
                    "`{}` is registered as keeping parked rows ({why}) but no longer lists a row that is {how}; \
                     if it now excludes them, register it as `Stance::Excludes`",
                    producer.name
                )),
                _ => {}
            }
        }
    }
    assert!(
        failures.is_empty(),
        "upkeep-producer registry violations:\n{}",
        failures.join("\n")
    );
}

#[test]
fn registered_producer_names_are_unique() {
    let mut names: Vec<_> = PRODUCERS.iter().map(|producer| producer.name).collect();
    names.sort_unstable();
    let total = names.len();
    names.dedup();
    assert_eq!(names.len(), total, "two registry entries share a name");
}

/// Candidate-listing functions that are deliberately not upkeep producers, each
/// with the reason a parked row needs no exclusion there.
const NOT_UPKEEP: &[(&str, &str)] = &[
    (
        "list_candidates",
        "reads stored proposals without creating tasks or scheduling work",
    ),
    (
        "list_dead_post_merge_review_batch_member_candidates",
        "its owning task is `done` (the PR merged), and a done row is never parked",
    ),
    (
        "list_executions_pending_pr_detection",
        "records a PR the worker already opened, so a fact about the world rather than upkeep",
    ),
    (
        "list_recently_terminal_executions_pending_pr_detection",
        "records a PR the worker already pushed, so a fact about the world rather than upkeep",
    ),
    (
        "list_orphaned_review_guide_submissions",
        "re-submits a guide body already produced by a finished attempt; no work item is acted on",
    ),
    (
        "list_orphaned_in_review_revision_chains",
        "names PRs to watch for a merge or a close, which is recorded for a parked row too; nothing is done while the PR is open",
    ),
    (
        "list_superseded_preserved",
        "housekeeping of terminal executions' preserved bookmarks once a successor published; no work item is acted on",
    ),
    (
        "list_closed_chain_preserved",
        "housekeeping of terminal executions' preserved bookmarks once their item has been closed for a fixed age; no work item is acted on",
    ),
    (
        "list_unranked_pending_executions",
        "a read-only board display listing; it mints nothing",
    ),
    (
        "list_work_item_ids_with_pending_merge",
        "a set of ids the merge poller reads to choose how deeply to probe a PR; it nominates and mints nothing",
    ),
    (
        "list_work_item_ids_in_merge_queue",
        "a set of ids the merge poller reads to choose how deeply to probe a PR; it nominates and mints nothing",
    ),
    (
        "promote_all_active_gatekeeper_events_unavailable",
        "fail-open kill-switch drain that restores visibility of hidden pending_gatekeeper questions; mints no execution or upkeep",
    ),
    (
        "promote_active_followup_gatekeeper_events_unavailable",
        "fail-open kill-switch drain when bg_coordinator_followup_triage is disabled at runtime; leaves follow-up groups intact and mints no execution or upkeep",
    ),
    (
        "promote_active_candidate_review_events_unavailable",
        "fail-open kill-switch drain when candidate_tasks is disabled at runtime; leaves stored candidates unreviewed and mints no execution or upkeep",
    ),
    (
        "promote_active_gatekeeper_events_unavailable_matching",
        "per-feature-flag fail-open kill-switch drain for worker-question vs CI-judgement gatekeeper events; mints no execution or upkeep",
    ),
    (
        "promote_gatekeeper_event_passthrough",
        "single-event fail-open transition by event id (not a candidate listing); mints no execution or upkeep",
    ),
    (
        "promote_overdue_gatekeeper_events",
        "fail-open timeout safety net that surfaces overdue pending_gatekeeper questions so none are stranded invisible; mints no execution or upkeep",
    ),
    (
        "promote_overdue_gatekeeper_events_with_basis",
        "the same fail-open timeout safety net with a selectable deadline basis (enqueue or pickup); mints no execution or upkeep",
    ),
    (
        "list_short_id_candidates",
        "read-only short-id lookup for chat/UI reveal disambiguation (must include parked rows so they stay revealable); mints no execution or upkeep",
    ),
    (
        "list_coordinator_followup_candidates",
        "read-only coordinator chat thread lookup for the follow-up classifier; queries coordinator_threads, not parked work items, and mints no execution or upkeep",
    ),
];

const LISTING_KEYWORDS: &[&str] = &[
    "candidate",
    "stalled",
    "stranded",
    "pending",
    "awaiting",
    "promote",
    "stuck",
    "waiting",
    "dead",
    "abandoned",
    "orphan",
    "blocked",
];

fn collect_source_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "tests") {
                continue;
            }
            collect_source_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("_tests.rs"))
        {
            out.push(path);
        }
    }
}

/// Every non-test `pub` function named `list_*` / `promote_*` in the crate.
fn declared_listing_functions() -> Vec<String> {
    let mut files = Vec::new();
    // Read at run time: under Bazel the compile-time value names a sandbox that
    // no longer exists, while the test wrapper points this at the runfiles.
    // There is no compile-time fallback: `env!("CARGO_MANIFEST_DIR")` would bake
    // that sandbox path into the test binary, and both Cargo and the Bazel
    // `rust_test` rule set the variable whenever a test runs.
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set when a test runs");
    collect_source_files(&std::path::Path::new(&manifest_dir).join("src"), &mut files);
    let mut names = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for line in text.lines() {
            let line = line.trim_start();
            let Some(rest) = line.strip_prefix("pub") else { continue };
            let Some(rest) = rest.split_once("fn ").map(|(_, rest)| rest) else {
                continue;
            };
            let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            if name.starts_with("list_") || name.starts_with("promote_") {
                names.push(name);
            }
        }
    }
    names.sort_unstable();
    names.dedup();
    names
}

/// The registry only protects producers someone remembers to register. This
/// closes that gap: a candidate-listing function that is neither registered in
/// [`PRODUCERS`] nor exempted in [`NOT_UPKEEP`] fails here, so adding a listing
/// forces a decision about parked rows.
#[test]
fn every_candidate_listing_is_registered_or_exempted() {
    let declared = declared_listing_functions();
    let registered: Vec<&str> = PRODUCERS
        .iter()
        .filter_map(|producer| {
            let (_, tail) = producer.name.rsplit_once('(')?;
            tail.strip_suffix(')')
        })
        .collect();
    assert_eq!(
        registered.len(),
        PRODUCERS.len(),
        "every registry name must end in `(function_name)`"
    );

    let mut failures = Vec::new();
    for name in &declared {
        let looks_like_listing = LISTING_KEYWORDS.iter().any(|keyword| name.contains(keyword));
        let known = registered.contains(&name.as_str()) || NOT_UPKEEP.iter().any(|(exempt, _)| exempt == name);
        if looks_like_listing && !known {
            failures.push(format!(
                "`{name}` looks like a candidate listing but is not in `PRODUCERS` or `NOT_UPKEEP`: register it \
                 (and AND in `parking::upkeep_eligible_task_sql`) or exempt it with a reason"
            ));
        }
    }
    for name in registered
        .iter()
        .copied()
        .chain(NOT_UPKEEP.iter().map(|(name, _)| *name))
    {
        if !declared.iter().any(|declared| declared == name) {
            failures.push(format!(
                "`{name}` is registered or exempted but no such listing function exists any more"
            ));
        }
    }
    assert!(failures.is_empty(), "upkeep listing coverage:\n{}", failures.join("\n"));
}

// Follow-up batch lifecycle, including timeout/manual handoff and late arrivals.
mod followup_triage_tests {
    use crate::gatekeeper_guard::GatekeeperBinding;
    use crate::pr_state::{FakePrStateChecker, PrOpenState};
    use crate::test_support::{create_test_chore, create_test_product, open_db};
    use crate::tests::gatekeeper_routing_tests::{
        load_task, sample_question, start_chore_execution, submit_run_done_question,
    };
    use crate::{ProposalApplyFlags, SubmitWorkerProposalInput, WorkDb};
    use boss_protocol::{CreateAttentionInput, FollowupMemberOverride, GatekeeperFollowupAction, GatekeeperResolution};
    use boss_protocol::{
        GatekeeperDisposition, GatekeeperEventState, OperatorAnswer, OperatorAnswerType, ProposalKind, ProposalState,
        Task, TaskStatus,
    };
    use rusqlite::params;

    fn member(db: &WorkDb, origin: &Task, name: &str) -> (boss_protocol::Attention, boss_protocol::AttentionGroup) {
        db.create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .association_task_id(&origin.id)
                .source_kind("task_transcript")
                .source_task_id(&origin.id)
                .proposed_name(name)
                .proposed_description("Improve follow-up handling")
                .build(),
        )
        .unwrap()
    }

    fn staged_member(
        db: &WorkDb,
        origin: &Task,
        execution: &str,
        name: &str,
    ) -> (boss_protocol::Attention, boss_protocol::AttentionGroup) {
        let payload = serde_json::json!({"proposed_name": name, "proposed_description": "Improve follow-up handling", "rationale": "Found during implementation"}).to_string();
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: execution,
                work_item_id: &origin.id,
                kind: ProposalKind::FollowupTask,
                payload_json: &payload,
                idempotency_key: name,
            },
            ProposalApplyFlags {
                background_coordinator: true,
                bg_coordinator_followup_triage: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap()
        .staged_followup
        .unwrap()
    }

    fn claim(db: &WorkDb) -> GatekeeperBinding {
        db.enqueue_pending_followup_batches(usize::MAX).unwrap();
        let events = db.gatekeeper_digest(None, 20).unwrap().events;
        let queued: Vec<_> = events
            .iter()
            .filter(|detail| detail.event.state == GatekeeperEventState::Queued)
            .collect();
        assert_eq!(queued.len(), 1);
        let id = queued[0].event.id.clone();
        db.mark_gatekeeper_event_evaluating(&id, Some("followup-regression"))
            .unwrap()
            .unwrap();
        GatekeeperBinding {
            event_id: id,
            spawn_token: "followup-regression".to_owned(),
        }
    }

    fn accept(db: &WorkDb, binding: &GatekeeperBinding, id: &str) -> String {
        db.triage_followup_proposal(
            binding,
            id,
            GatekeeperFollowupAction::Accept {
                shape: crate::tests::small_followup_shape(),
                overrides: Default::default(),
                reason: None,
            },
        )
        .unwrap()
        .created_task_id
        .unwrap()
    }

    #[test]
    fn partial_automatic_accept_then_human_batch_reuses_materialization_with_or_without_proposal_id() {
        for staged in [false, true] {
            let (_dir, db) = open_db();
            let product = create_test_product(&db);
            let origin = create_test_chore(&db, product.id, "Mixed triage origin");
            let exec = start_chore_execution(&db, &origin.id);
            let (automatic, group) = if staged {
                staged_member(&db, &origin, &exec, "Automatic member")
            } else {
                member(&db, &origin, "Automatic member")
            };
            let (human, _) = member(&db, &origin, "Human member");
            let (rejected, _) = staged_member(&db, &origin, &exec, "Rejected member");
            let binding = claim(&db);
            let automatic_id = accept(&db, &binding, &automatic.id);
            db.triage_followup_proposal(
                &binding,
                &rejected.id,
                GatekeeperFollowupAction::Reject {
                    reason: "Already covered by existing work".to_owned(),
                },
            )
            .unwrap();
            db.promote_gatekeeper_event_passthrough(&binding.event_id, GatekeeperDisposition::PassthroughTimeout)
                .unwrap();
            db.answer_attention(&human.id, None, false, false).unwrap();
            let result = db
                .action_attention_group(
                    &group.id,
                    false,
                    &Default::default(),
                    &FakePrStateChecker::always(PrOpenState::Open),
                )
                .unwrap();
            assert_eq!(result.produced_work_item_ids.len(), 2);
            assert!(result.produced_work_item_ids.contains(&automatic_id));
            let artifact: serde_json::Value =
                serde_json::from_str(result.group.produced_artifact_ref.as_ref().unwrap()).unwrap();
            assert_eq!(artifact["tasks"].as_array().unwrap().len(), 2);
            let automatic_task = load_task(&db, &automatic_id);
            assert!(!automatic_task.autostart);
            assert_eq!(automatic_task.origin_task_short_id, origin.short_id);
            let human_id = result
                .produced_work_item_ids
                .iter()
                .find(|id| **id != automatic_id)
                .unwrap();
            let human_task = load_task(&db, human_id);
            assert!(human_task.autostart);
            assert_eq!(human_task.origin_task_short_id, None);
            assert_eq!(human_task.origin_pr_number, None);
            let count: i64 = db
                .connect()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM tasks WHERE name = 'Automatic member'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(count, 1);
            let proposals = db
                .list_worker_proposals(None, Some(&origin.id), Some(ProposalKind::FollowupTask), None, None)
                .unwrap();
            let rejected_row = proposals
                .iter()
                .find(|p| Some(&p.id) == rejected.source_proposal_id.as_ref())
                .unwrap();
            assert_eq!(
                rejected_row.decided_by,
                Some(boss_protocol::ProposalDecider::Coordinator)
            );
            assert_eq!(
                rejected_row.decision_reason.as_deref(),
                Some("Already covered by existing work")
            );
            if staged {
                let row = proposals
                    .iter()
                    .find(|p| Some(&p.id) == automatic.source_proposal_id.as_ref())
                    .unwrap();
                assert_eq!(row.applied_ref.as_deref(), Some(automatic_id.as_str()));
                assert_eq!(row.decided_by, Some(boss_protocol::ProposalDecider::Coordinator));
            }
        }
    }

    #[test]
    fn late_member_gets_a_new_batch_after_current_snapshot_resolves() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let origin = create_test_chore(&db, product.id, "Late proposal origin");
        let exec = start_chore_execution(&db, &origin.id);
        let (first, _) = staged_member(&db, &origin, &exec, "First member");
        let binding = claim(&db);
        let (late, _) = staged_member(&db, &origin, &exec, "Late member");
        accept(&db, &binding, &first.id);
        db.resolve_gatekeeper_event(
            &binding,
            "Triaged the snapshot",
            GatekeeperResolution::Answer { answer: None },
        )
        .unwrap();
        let next = claim(&db);
        assert_ne!(next.event_id, binding.event_id);
        let event = db.get_gatekeeper_event(&next.event_id).unwrap().unwrap();
        let payload: serde_json::Value = serde_json::from_str(&event.original_payload_json).unwrap();
        assert_eq!(payload["proposals"].as_array().unwrap().len(), 1);
        assert_eq!(payload["proposals"][0]["attention_id"], late.id);
        accept(&db, &next, &late.id);
        db.resolve_gatekeeper_event(
            &next,
            "Triaged late proposal",
            GatekeeperResolution::Answer { answer: None },
        )
        .unwrap();
    }

    #[test]
    fn human_edit_supersedes_triage_and_ordinary_background_mutation() {
        for actor in ["human", "boss"] {
            let (_dir, db) = open_db();
            let product = create_test_product(&db);
            let origin = create_test_chore(&db, product.id, "Concurrent edit origin");
            let (proposal, _) = member(&db, &origin, "Pending member");
            let binding = claim(&db);
            db.update_work_item_as_actor(
                &origin.id,
                boss_protocol::WorkItemPatch {
                    description: Some("New human brief".to_owned()),
                    ..Default::default()
                },
                actor,
            )
            .unwrap();
            let err = db
                .triage_followup_proposal(
                    &binding,
                    &proposal.id,
                    GatekeeperFollowupAction::Reject {
                        reason: "Old reasoning".to_owned(),
                    },
                )
                .unwrap_err();
            assert!(err.to_string().contains("superseded"), "{err}");
            let err = db
                .apply_gatekeeper_mutation(
                    &binding,
                    boss_protocol::FrontendRequest::UpdateWorkItem {
                        id: origin.id.clone(),
                        patch: Box::new(boss_protocol::WorkItemPatch {
                            description: Some("Stale coordinator brief".to_owned()),
                            ..Default::default()
                        }),
                    },
                    |_| false,
                )
                .err()
                .unwrap();
            assert!(err.to_string().contains("superseded"), "{err}");
            assert_eq!(load_task(&db, &origin.id).description, "New human brief");
        }
    }

    #[test]
    fn forwarded_card_waits_for_origin_and_later_questions_keep_normal_semantics() {
        for answer in [true, false] {
            let (_dir, db) = open_db();
            let product = create_test_product(&db);
            let origin = create_test_chore(&db, product.id, "Forward origin");
            let origin_exec = start_chore_execution(&db, &origin.id);
            let (proposal, _) = staged_member(&db, &origin, &origin_exec, "Forwarded member");
            let binding = claim(&db);
            let card_id = db
                .triage_followup_proposal(
                    &binding,
                    &proposal.id,
                    GatekeeperFollowupAction::Forward {
                        shape: crate::tests::small_followup_shape(),
                        question: Box::new(sample_question("Approve this follow-up?")),
                        overrides: Default::default(),
                    },
                )
                .unwrap()
                .created_task_id
                .unwrap();
            let dependency: bool = db.connect().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM work_item_dependencies WHERE dependent_id = ?1 AND prerequisite_id = ?2)",
            params![card_id, origin.id], |r| r.get(0)).unwrap();
            assert!(dependency);
            db.resolve_gatekeeper_event(
                &binding,
                "Forwarded decision",
                GatekeeperResolution::Answer { answer: None },
            )
            .unwrap();
            db.answer_operator_question(&card_id, OperatorAnswer::YesNo { value: true })
                .unwrap();
            assert!(!load_task(&db, &card_id).autostart);
            crate::task_status_audit::execute(
                &db.connect().unwrap(),
                "merge",
                "engine",
                "UPDATE tasks SET status = 'done' WHERE id = ?1",
                [&origin.id],
            )
            .unwrap();
            let exec = start_chore_execution(&db, &card_id);
            let question = sample_question("Use the revised implementation approach?");
            submit_run_done_question(&db, &exec, &card_id, &question, false, "ordinary-question");
            db.record_worker_awaiting_operator_answer(&exec, "blocked", &question)
                .unwrap()
                .unwrap();
            db.answer_operator_question(&card_id, OperatorAnswer::YesNo { value: answer })
                .unwrap();
            let task = load_task(&db, &card_id);
            assert_ne!(task.status, TaskStatus::Archived);
            if answer {
                assert!(task.autostart, "ordinary Yes must resume the worker");
            }
            let row = db
                .list_worker_proposals(None, Some(&card_id), Some(ProposalKind::RunDone), None, None)
                .unwrap();
            assert_eq!(row[0].state, ProposalState::Applied);
            assert_ne!(
                row[0].decision_reason.as_deref(),
                Some("human declined forwarded follow-up proposal")
            );
        }
    }

    #[test]
    fn multiple_choice_forward_is_refused_without_creating_a_placeholder() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let origin = create_test_chore(&db, product.id, "Choice origin");
        let (proposal, _) = member(&db, &origin, "Choice member");
        let binding = claim(&db);
        let mut question = sample_question("Which implementation?");
        question.answer_type = OperatorAnswerType::MultipleChoice {
            choices: vec!["First".to_owned(), "Second".to_owned()],
            options: vec![
                boss_protocol::OperatorChoiceOption::resume("First"),
                boss_protocol::OperatorChoiceOption::new("Second", boss_protocol::ChoiceDisposition::Archive),
            ],
            scope_deferral: None,
        };
        question.explanation = "Context:\nChoose an approach.\nFirst:\nUse the first approach.\nSecond:\nArchive the proposal.\nRecommendation:\nUse the first approach.".to_owned();
        let err = db
            .triage_followup_proposal(
                &binding,
                &proposal.id,
                GatekeeperFollowupAction::Forward {
                    shape: crate::tests::small_followup_shape(),
                    question: Box::new(question),
                    overrides: Default::default(),
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("yes/no"), "{err}");
        assert!(
            db.gatekeeper_event_detail(&binding.event_id)
                .unwrap()
                .actions
                .is_empty()
        );
    }

    #[test]
    fn cross_product_background_creation_does_not_copy_product_local_origin_id() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let other = create_test_product(&db);
        let origin = create_test_chore(&db, product.id, "Reparent origin");
        let (proposal, _) = member(&db, &origin, "Reparent member");
        let second = member(&db, &origin, "Another reparent member").0;
        let conn = db.connect().unwrap();
        let source = crate::attentions::resolve_unfinished_source_in_tx(
            &conn,
            &origin,
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
        for (index, mode) in [
            crate::attentions::FollowupAcceptMode::BackgroundCoordinator { reason: None },
            crate::attentions::FollowupAcceptMode::BackgroundCoordinatorForwardCard,
        ]
        .into_iter()
        .enumerate()
        {
            let proposal = if index == 0 { proposal.clone() } else { second.clone() };
            let (task, _) = crate::attentions::create_followup_task_for_member_in_tx(
                &conn,
                crate::attentions::FollowupCreationContext {
                    origin: &origin,
                    unfinished_source: source.as_ref(),
                    actor: "bg_coordinator",
                    provenance: None,
                },
                &proposal,
                &FollowupMemberOverride::builder().product_id(&other.id).build(),
                mode,
            )
            .unwrap();
            assert_eq!(task.origin_task_short_id, None);
            assert!(!task.autostart);
            assert!(
                !task.description.contains("Wait for source PR"),
                "an unfinished source is a blocks edge, not a wait note"
            );
        }
    }

    #[test]
    fn materialization_upgrade_recovers_existing_accept_and_forward_actions() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let origin = create_test_chore(&db, product.id, "Upgrade origin");
        let (accepted, _) = member(&db, &origin, "Existing accept");
        let (forwarded, _) = member(&db, &origin, "Existing forward");
        let binding = claim(&db);
        let accepted_id = accept(&db, &binding, &accepted.id);
        let card_id = db
            .triage_followup_proposal(
                &binding,
                &forwarded.id,
                GatekeeperFollowupAction::Forward {
                    shape: crate::tests::small_followup_shape(),
                    question: Box::new(sample_question("Approve the follow-up?")),
                    overrides: Default::default(),
                },
            )
            .unwrap()
            .created_task_id
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch("DROP TABLE followup_materializations").unwrap();
            crate::schema_gatekeeper::migrate_followup_materializations(&conn).unwrap();
            crate::schema_gatekeeper::migrate_followup_materializations(&conn).unwrap();
            let rows: Vec<(String, Option<String>)> = conn
                .prepare("SELECT task_id, question_id FROM followup_materializations ORDER BY task_id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().any(|(id, q)| id == &accepted_id && q.is_none()));
            assert!(rows.iter().any(|(id, q)| id == &card_id && q.is_some()));
            let violations: i64 = conn
                .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(violations, 0);
        }
        db.answer_operator_question(&card_id, OperatorAnswer::YesNo { value: false })
            .unwrap();
        assert_eq!(load_task(&db, &card_id).status, TaskStatus::Archived);
    }
}
