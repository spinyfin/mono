//! The board review cache must be indistinguishable from recomputing every
//! owner's review projection: each test mutates a review input, then asserts
//! the cached assembly equals an uncached assembly of the same database and
//! that exactly the touched family was recomputed.
use super::*;
use crate::board_caches::BoardCaches;
use boss_metrics::population_timing::{PopulationTrace, segment};
use std::time::Instant;

struct Board {
    db: WorkDb,
    product_id: String,
    caches: BoardCaches,
}

/// What one cached assembly cost: owners recomputed, and the statements the
/// review segment ran.
#[derive(Debug, PartialEq, Eq)]
struct Pass {
    misses: u64,
    queries: i64,
}

impl Board {
    fn new(label: &str) -> Self {
        let db = crate::test_support::open_with_cached_schema(temp_db_path(label)).unwrap();
        let product_id = make_revision_product(&db, label);
        Self {
            db,
            product_id,
            caches: BoardCaches::default(),
        }
    }

    fn in_review_chore(&self, pr_number: u32) -> String {
        let chore = create_test_chore_manual(&self.db, self.product_id.clone(), format!("Chore {pr_number}"));
        self.sql(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            &[&chore.id, &format!("https://github.com/spinyfin/mono/pull/{pr_number}")],
        );
        chore.id
    }

    fn in_review_project_task(&self, pr_number: u32) -> (String, String) {
        let project = self
            .db
            .create_project(CreateProjectInput {
                product_id: self.product_id.clone(),
                name: format!("Project {pr_number}"),
                description: None,
                goal: None,
                autostart: true,
                no_design_task: false,
                design_reasoning_effort_xhigh: false,
            })
            .unwrap();
        let task = self
            .db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(&self.product_id)
                    .project_id(&project.id)
                    .name(format!("Task {pr_number}"))
                    .autostart(true)
                    .build(),
            )
            .unwrap();
        self.sql(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            &[&task.id, &format!("https://github.com/spinyfin/mono/pull/{pr_number}")],
        );
        (project.id, task.id)
    }

    fn dead_pr_review(&self, work_item_id: &str, created_at_epoch: i64) -> String {
        let exec = self.execution(work_item_id, ExecutionKind::PrReview);
        self.sql(
            "UPDATE work_executions SET status = 'failed', created_at = ?2 WHERE id = ?1",
            &[&exec, &created_at_epoch.to_string()],
        );
        exec
    }

    fn revision(&self, root: &str) -> String {
        insert_revision_row(&self.db, &self.product_id, root)
    }

    fn sql(&self, sql: &str, params: &[&dyn rusqlite::ToSql]) {
        self.db.connect().unwrap().execute(sql, params).unwrap();
    }

    fn observe(&self, root: &str, sha: &str, ci: &str, mergeable: &str) {
        self.sql(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = ?3, pr_mergeable_state = ?4 WHERE id = ?1",
            &[&root, &sha, &ci, &mergeable],
        );
    }

    fn execution(&self, work_item_id: &str, kind: ExecutionKind) -> String {
        self.db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(work_item_id)
                    .kind(kind)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap()
            .id
    }

    fn verdict(&self, owner: &str, sha: &str, outcome: &'static str) -> String {
        let execution = self.execution(owner, ExecutionKind::PrReview);
        self.sql(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            &[&execution],
        );
        WorkDb::insert_review_verdict_in_tx(
            &self.db.connect().unwrap(),
            &execution,
            owner,
            &crate::ReviewVerdictInput {
                head_sha: Some(sha.to_owned()),
                findings_count: if outcome == "completed_clean" { 0 } else { 2 },
                revision_warranted: outcome == "completed_with_findings",
                gate_outcome: outcome,
            },
        )
        .unwrap();
        execution
    }

    fn epoch(&self, work_item_id: &str) -> i64 {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COALESCE((SELECT epoch FROM board_review_epoch WHERE work_item_id = ?1), 0)",
                [work_item_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Assemble through the caches and without them, assert every card is
    /// identical, and return what the cached review pass cost.
    fn assert_equivalent(&self) -> Pass {
        let misses_before = self.caches.reviews.stats().misses;
        let mut trace = PopulationTrace::new(self.product_id.clone(), "review-cache", None, Instant::now());
        let cached = self
            .db
            .get_work_tree_cached(&self.product_id, &mut trace, &self.caches)
            .unwrap();
        let uncached = self.db.get_work_tree(&self.product_id).unwrap();
        let cards = |tree: &boss_protocol::WorkTree| serde_json::to_value((&tree.tasks, &tree.chores)).unwrap();
        assert_eq!(
            cards(&cached),
            cards(&uncached),
            "cached board diverged from the uncached board"
        );
        let (_, _, queries) = trace.segment_counts(segment::DB_AI_REVIEW_STATE).unwrap();
        let (hits, misses, owners) = trace.segment_review_counts(segment::DB_AI_REVIEW_STATE).unwrap();
        assert_eq!(
            hits.unwrap() + misses.unwrap(),
            owners.unwrap(),
            "cache hits and misses must cover every resolved owner"
        );
        Pass {
            misses: self.caches.reviews.stats().misses - misses_before,
            queries: queries.unwrap(),
        }
    }

    fn card(&self, id: &str) -> Task {
        let tree = self.db.get_work_tree(&self.product_id).unwrap();
        tree.tasks
            .into_iter()
            .chain(tree.chores)
            .find(|task| task.id == id)
            .unwrap()
    }
}

const PAYLOAD: &str = r#"{"batch_id":"batch-1","verdict":{"batch_id":"batch-1","pr_url":"https://github.com/spinyfin/mono/pull/1","target_sha":"h2","phase":"pre_merge","summary":"One high-severity defect.","revision_warranted":true,"findings":[{"severity":"high","category":"correctness","confidence":"high","file":"src/lib.rs","title":"Unchecked index","detail":"Out of bounds read.","sources":["claude"]}],"contradictions":[]}}"#;

/// Every input of the owner projection, written one at a time: each write
/// recomputes exactly the family it belongs to, a non-input write recomputes
/// nothing, and the cached board never differs from the uncached one.
#[test]
fn cached_board_matches_uncached_through_every_review_input() {
    let board = Board::new("review-cache-inputs");
    let root = board.in_review_chore(1);
    let revision = board.revision(&root);
    let other = board.in_review_chore(2);
    board.observe(&root, "h1", "success", "mergeable");
    board.observe(&other, "o1", "success", "mergeable");
    board.verdict(&root, "h1", "completed_clean");
    board.verdict(&other, "o1", "completed_clean");

    // Cold: both owners computed; the warm pass reads only the epochs plus
    // the live queued-review probe.
    assert_eq!(board.assert_equivalent().misses, 2);
    assert_eq!(board.assert_equivalent(), Pass { misses: 0, queries: 2 });
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("reviewed_clean_pending")
    );

    // Non-inputs: poll bookkeeping on the root and a run under its revision.
    board.sql(
        "UPDATE tasks SET pr_state_polled_at = '1', updated_at = '2', pr_updated_at = '3' WHERE id = ?1",
        &[&root],
    );
    let execution = board.execution(&revision, ExecutionKind::RevisionImplementation);
    board
        .db
        .create_run(CreateRunInput {
            execution_id: execution.clone(),
            agent_id: "agent".to_owned(),
            status: Some("active".to_owned()),
            error_text: None,
            result_summary: None,
            transcript_path: None,
            artifacts_path: None,
            started_at: Some("100".to_owned()),
            finished_at: None,
        })
        .unwrap();
    // The execution insert itself is an input (its completion can deliver a
    // findings revision), so it was recomputed once; the run was not.
    assert_eq!(board.assert_equivalent(), Pass { misses: 1, queries: 4 });
    assert_eq!(board.assert_equivalent(), Pass { misses: 0, queries: 2 });

    // The observed head moved: the clean verdict no longer matches, and no
    // review is scheduled for the unproduced head.
    board.observe(&root, "h2", "success", "mergeable");
    assert_eq!(board.assert_equivalent().misses, 1);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );

    // A findings verdict on the new head, then linked to its revision.
    let findings = board.verdict(&root, "h2", "completed_with_findings");
    assert_eq!(board.assert_equivalent().misses, 1);
    board
        .db
        .set_review_verdict_revision_task_id(&findings, &revision)
        .unwrap();
    assert_eq!(board.assert_equivalent().misses, 1);
    let card = board.card(&root);
    assert_eq!(card.ai_review_state.as_deref(), Some("reviewed_with_findings"));
    assert_eq!(card.ai_review_findings_revision_id.as_deref(), Some(revision.as_str()));

    // The applied supervisor proposal supplies the findings markdown.
    board.sql(
        "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
         VALUES ('proposal-1', ?1, ?2, 'review_verdict', ?3, 'key-1', 'proposed', '1')",
        &[&findings, &root, &PAYLOAD],
    );
    board.sql(
        "UPDATE pr_review_verdicts SET proposal_id = 'proposal-1' WHERE execution_id = ?1",
        &[&findings],
    );
    assert_eq!(board.assert_equivalent().misses, 1);
    // Not applied yet: the legacy fallback shows the revision's own brief.
    let markdown = board.card(&root).ai_review_badge.unwrap().findings_markdown;
    assert!(!markdown.unwrap_or_default().contains("Unchecked index"));
    board.sql(
        "UPDATE worker_proposals SET state = 'applied' WHERE id = 'proposal-1'",
        &[],
    );
    assert_eq!(board.assert_equivalent().misses, 1);
    let markdown = board.card(&root).ai_review_badge.unwrap().findings_markdown.unwrap();
    assert!(markdown.contains("Unchecked index"));

    // The revision's own columns feed the tooltip and pending-work rules.
    board.sql(
        "UPDATE tasks SET name = 'Fix the index', status = 'active' WHERE id = ?1",
        &[&revision],
    );
    assert_eq!(board.assert_equivalent().misses, 1);
    assert!(
        board
            .card(&root)
            .ai_review_badge
            .unwrap()
            .tooltip_after_review
            .unwrap()
            .contains("Findings revision: Fix the index (Doing).")
    );

    // Delivering the revision without moving the head resolves the findings.
    board.sql(
        "UPDATE work_executions SET status = 'completed', finished_at = '5', pr_head_after = 'h2' WHERE id = ?1",
        &[&execution],
    );
    board.sql("UPDATE tasks SET status = 'in_review' WHERE id = ?1", &[&revision]);
    assert_eq!(board.assert_equivalent().misses, 1);
    let badge = board.card(&root).ai_review_badge.unwrap();
    assert_eq!(badge.label, "Findings addressed");

    // Removing the revision from the board changes the family.
    board.sql("UPDATE tasks SET deleted_at = '9' WHERE id = ?1", &[&revision]);
    assert_eq!(board.assert_equivalent().misses, 1);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("reviewed_with_findings")
    );

    // A brand-new revision joins the family through the insert trigger.
    let newer = board.revision(&root);
    assert_eq!(board.assert_equivalent().misses, 1);
    board.sql("UPDATE tasks SET status = 'blocked' WHERE id = ?1", &[&newer]);
    assert_eq!(board.assert_equivalent().misses, 1);

    // Closing the root keeps only a verdict that matches its last head.
    board.sql("UPDATE tasks SET status = 'done' WHERE id = ?1", &[&root]);
    assert_eq!(board.assert_equivalent().misses, 1);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("reviewed_with_findings")
    );
    let done_badge = board.card(&root).ai_review_badge.expect("done card with findings");
    assert!(done_badge.finding_count.is_some());

    // Throughout, the untouched owner (clean, green, no revisions) never
    // left the cache.
    assert_eq!(
        board.card(&other).ai_review_state.as_deref(),
        Some("reviewed_all_clear")
    );
    assert_eq!(board.assert_equivalent(), Pass { misses: 0, queries: 2 });
}

/// Review liveness is layered per pass, never cached: a queued or running
/// review changes the state without any epoch moving.
#[test]
fn live_review_executions_change_the_state_without_a_recompute() {
    let board = Board::new("review-cache-live");
    let root = board.in_review_chore(3);
    board.observe(&root, "h1", "success", "mergeable");
    board.verdict(&root, "h1", "completed_clean");
    assert_eq!(board.assert_equivalent().misses, 1);
    let review = board.execution(&root, ExecutionKind::PrReview);
    // The insert bumps the owner (an execution is an input), so one miss;
    // the state itself comes from the live probe.
    assert_eq!(board.assert_equivalent().misses, 1);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("review_queued"));
    board.sql(
        "UPDATE work_executions SET status = 'running' WHERE id = ?1",
        &[&review],
    );
    assert_eq!(board.assert_equivalent().misses, 1);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("reviewing"));
    // A run under the reviewer moves nothing the projection reads.
    board
        .db
        .create_run(CreateRunInput {
            execution_id: review.clone(),
            agent_id: "reviewer".to_owned(),
            status: Some("active".to_owned()),
            error_text: None,
            result_summary: None,
            transcript_path: None,
            artifacts_path: None,
            started_at: Some("100".to_owned()),
            finished_at: None,
        })
        .unwrap();
    assert_eq!(board.assert_equivalent(), Pass { misses: 0, queries: 2 });
}

/// A chain whose root is off the board (archived) cannot be keyed in memory;
/// it takes the card-keyed SQL walk and still matches the uncached board.
#[test]
fn chain_leaving_the_board_falls_back_to_the_sql_walk() {
    let board = Board::new("review-cache-fallback");
    let root = board.in_review_chore(4);
    let revision = board.revision(&root);
    board.observe(&root, "h1", "success", "mergeable");
    board.verdict(&root, "h1", "completed_clean");
    board.sql("UPDATE tasks SET status = 'archived' WHERE id = ?1", &[&root]);
    board.sql("UPDATE tasks SET status = 'active' WHERE id = ?1", &[&revision]);
    // No owner on the board: skip the epoch read. The Active revision still
    // carries a resolved review state, so the card-keyed state query, live
    // probe, and badge-history fetch (history plus failed-to-start) all run.
    assert_eq!(board.assert_equivalent(), Pass { misses: 0, queries: 4 });
    let card = board.card(&revision);
    assert_eq!(card.kind, TaskKind::Revision);
    assert_eq!(card.ai_review_state.as_deref(), Some("reviewed_clean_pending"));
}

/// The `board_review_epoch` triggers: every projection input bumps the written
/// item and its parent inside the write, and non-input columns bump nothing.
#[test]
fn review_epoch_triggers_cover_every_projection_input() {
    let board = Board::new("review-epoch-triggers");
    let root = board.in_review_chore(5);
    let root_after_create = board.epoch(&root);
    assert!(root_after_create >= 1, "task insert and in-review update bump the row");

    let revision = board.revision(&root);
    assert_eq!(board.epoch(&revision), 1, "a new revision starts at one");
    assert_eq!(
        board.epoch(&root),
        root_after_create + 1,
        "a new revision bumps its root"
    );

    let before = (board.epoch(&root), board.epoch(&revision));
    board.sql(
        "UPDATE tasks SET updated_at = 'x', pr_state_polled_at = 'y', ordinal = 7 WHERE id = ?1",
        &[&revision],
    );
    assert_eq!(
        (board.epoch(&root), board.epoch(&revision)),
        before,
        "non-input columns are silent"
    );

    for column in [
        "status",
        "pr_head_sha",
        "ci_required_state",
        "pr_mergeable_state",
        "last_reviewed_sha",
        "name",
        "description",
        "deleted_at",
        "pr_url",
    ] {
        let before = (board.epoch(&root), board.epoch(&revision));
        board.sql(
            &format!("UPDATE tasks SET {column} = {column} WHERE id = ?1"),
            &[&revision],
        );
        assert_eq!(
            (board.epoch(&root), board.epoch(&revision)),
            (before.0 + 1, before.1 + 1),
            "{column} is an input"
        );
    }

    let before = (board.epoch(&root), board.epoch(&revision));
    board.verdict(&revision, "h1", "completed_clean");
    // Execution insert, execution status update and verdict insert: three
    // bumps each on the revision and, through its parent, the root.
    assert_eq!(
        (board.epoch(&root), board.epoch(&revision)),
        (before.0 + 3, before.1 + 3)
    );

    let before = (board.epoch(&root), board.epoch(&revision));
    board.sql(
        "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
         SELECT 'proposal-5', id, ?1, 'review_verdict', '{}', 'key-5', 'proposed', '1' FROM work_executions WHERE work_item_id = ?1",
        &[&revision],
    );
    board.sql(
        "UPDATE worker_proposals SET state = 'applied' WHERE id = 'proposal-5'",
        &[],
    );
    board.sql(
        "UPDATE worker_proposals SET decided_by = 'engine' WHERE id = 'proposal-5'",
        &[],
    );
    assert_eq!(
        (board.epoch(&root), board.epoch(&revision)),
        (before.0 + 2, before.1 + 2)
    );

    let before = (board.epoch(&root), board.epoch(&revision));
    board.sql("DELETE FROM worker_proposals WHERE id = 'proposal-5'", &[]);
    board.sql("DELETE FROM pr_review_verdicts WHERE work_item_id = ?1", &[&revision]);
    board.sql("DELETE FROM work_executions WHERE work_item_id = ?1", &[&revision]);
    assert_eq!(
        (board.epoch(&root), board.epoch(&revision)),
        (before.0 + 3, before.1 + 3)
    );

    let before = board.epoch(&root);
    board.sql("DELETE FROM tasks WHERE id = ?1", &[&revision]);
    assert_eq!(board.epoch(&root), before + 1, "losing a member bumps the root");
}

#[test]
fn deleting_revision_cannot_alias_a_cached_family_key() {
    for member_epoch in [1, 4] {
        let board = Board::new(&format!("review-cache-delete-{member_epoch}"));
        let root = board.in_review_chore(20);
        board.observe(&root, "h1", "success", "mergeable");
        board.verdict(&root, "h1", "completed_clean");
        let revision = board.revision(&root);
        for _ in 1..member_epoch {
            board.sql("UPDATE tasks SET name = name WHERE id = ?1", &[&revision]);
        }
        assert_eq!(board.epoch(&revision), member_epoch);
        assert_eq!(board.assert_equivalent().misses, 1);
        assert_eq!(board.assert_equivalent().misses, 0);
        assert_eq!(
            board.card(&root).ai_review_state.as_deref(),
            Some("reviewed_clean_pending")
        );
        board.sql("UPDATE tasks SET deleted_at = '9' WHERE id = ?1", &[&revision]);
        for _ in 1..member_epoch {
            board.sql("UPDATE tasks SET name = name WHERE id = ?1", &[&root]);
        }
        assert_eq!(board.assert_equivalent().misses, 1);
        assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("reviewed_all_clear"));
    }
}

/// A findings verdict still names its revision after that revision is
/// reparented to another owner. Later writes to the revision must miss
/// the original owner's cache, not serve stale tooltip or findings state.
#[test]
fn reparented_findings_revision_writes_invalidate_the_original_owner() {
    let board = Board::new("review-cache-reparented-findings");
    let owner_a = board.in_review_chore(30);
    let owner_b = board.in_review_chore(31);
    board.observe(&owner_a, "h1", "success", "mergeable");
    board.observe(&owner_b, "h2", "success", "mergeable");
    let revision = board.revision(&owner_a);
    board.sql(
        "UPDATE tasks SET status = 'in_review', name = 'Fix findings' WHERE id = ?1",
        &[&revision],
    );
    let findings = board.verdict(&owner_a, "h1", "completed_with_findings");
    board
        .db
        .set_review_verdict_revision_task_id(&findings, &revision)
        .unwrap();

    assert_eq!(board.assert_equivalent().misses, 2);
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&owner_a).ai_review_state.as_deref(),
        Some("reviewed_with_findings")
    );

    board.sql(
        "UPDATE tasks SET parent_task_id = ?2 WHERE id = ?1",
        &[&revision, &owner_b],
    );
    assert_eq!(board.assert_equivalent().misses, 2);
    assert_eq!(board.assert_equivalent().misses, 0);

    board.sql(
        "UPDATE tasks SET description = 'Addressed the index without moving HEAD' WHERE id = ?1",
        &[&revision],
    );
    // The revision now parents under B, so B's epoch moves; A's key still
    // carries the verdict-referenced revision, so A is recomputed too.
    assert_eq!(board.assert_equivalent().misses, 2);
    assert_eq!(
        board
            .card(&owner_a)
            .ai_review_badge
            .unwrap()
            .findings_markdown
            .as_deref(),
        Some("Addressed the index without moving HEAD")
    );

    let execution = board.execution(&revision, ExecutionKind::RevisionImplementation);
    board.sql(
        "UPDATE work_executions SET status = 'completed', finished_at = '5', pr_head_after = 'h1' WHERE id = ?1",
        &[&execution],
    );
    board.sql("UPDATE tasks SET status = 'done' WHERE id = ?1", &[&revision]);
    assert_eq!(board.assert_equivalent().misses, 2);
    assert_eq!(
        board.card(&owner_a).ai_review_state.as_deref(),
        Some("review_not_required")
    );
}

#[test]
fn family_key_read_uses_the_covering_parent_kind_index() {
    let board = Board::new("review-cache-key-plan");
    let root = board.in_review_chore(32);
    let _revision = board.revision(&root);
    let conn = board.db.connect().unwrap();
    let ids = serde_json::to_string(&[root]).unwrap();
    let plan = conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            crate::board_review_cache::FAMILY_KEY_SQL
        ))
        .unwrap()
        .query_map([&ids], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n");
    assert!(
        plan.contains("USING COVERING INDEX idx_tasks_parent_kind_id")
            || plan.contains("USING INDEX idx_tasks_parent_kind_id"),
        "{plan}"
    );
    assert!(!plan.contains("SCAN t"), "key read must not scan tasks rows: {plan}");
}

/// Plan lines for `sql` bound with a JSON array of ids.
fn plan_for(conn: &rusqlite::Connection, sql: &str, ids: &str) -> String {
    conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map([ids], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n")
}

/// SQLite VM steps `sql` takes to run to completion with `ids` bound.
fn vm_steps(conn: &rusqlite::Connection, sql: &str, ids: &str) -> i32 {
    let mut stmt = conn.prepare(sql).unwrap();
    let mut rows = stmt.query([ids]).unwrap();
    while rows.next().unwrap().is_some() {}
    drop(rows);
    stmt.get_status(rusqlite::StatementStatus::VmStep)
}

#[test]
fn family_key_verdict_arm_is_index_only() {
    let board = Board::new("review-cache-verdict-plan");
    let root = board.in_review_chore(33);
    let _revision = board.revision(&root);
    let conn = board.db.connect().unwrap();
    let ids = serde_json::to_string(&[root]).unwrap();
    let plan = plan_for(&conn, crate::board_review_cache::FAMILY_KEY_SQL, &ids);
    assert!(
        plan.contains("USING COVERING INDEX pr_review_verdicts_revision_idx"),
        "verdict arm must be answered from the partial index: {plan}"
    );
}

#[test]
fn warm_key_read_work_does_not_grow_with_verdict_history() {
    let board = Board::new("review-cache-history-steps");
    let owners: Vec<String> = (40..46).map(|n| board.in_review_chore(n)).collect();
    for owner in &owners {
        board.revision(owner);
        board.verdict(owner, "h0", "completed_clean");
    }
    let ids = serde_json::to_string(&owners).unwrap();
    let sql = crate::board_review_cache::FAMILY_KEY_SQL;
    let before = vm_steps(&board.db.connect().unwrap(), sql, &ids);
    // Clean verdicts name no revision; insert them directly under one
    // existing review execution per owner.
    let writer = board.db.connect().unwrap();
    for owner in &owners {
        let execution: String = writer
            .query_row(
                "SELECT execution_id FROM pr_review_verdicts WHERE work_item_id = ?1",
                [owner],
                |row| row.get(0),
            )
            .unwrap();
        for n in 0..200 {
            writer
                .execute(
                    "INSERT INTO pr_review_verdicts(id, execution_id, work_item_id, head_sha,
                         findings_count, revision_warranted, gate_outcome, created_at)
                     VALUES (?1, ?2, ?3, ?4, 0, 0, 'completed_clean', '2026-01-01T00:00:00Z')",
                    rusqlite::params![format!("hist-{owner}-{n}"), execution, owner, format!("h{n}")],
                )
                .unwrap();
        }
    }
    drop(writer);
    let after = vm_steps(&board.db.connect().unwrap(), sql, &ids);
    assert!(
        after <= before + owners.len() as i32,
        "same board, 200 more clean verdicts per owner: key read went from {before} to {after} VM steps"
    );
}

#[test]
fn nested_off_board_revision_inputs_invalidate_both_owners_on_reparent() {
    for column in ["status = 'archived'", "deleted_at = '9'"] {
        let board = Board::new("review-cache-off-board");
        let root = board.in_review_chore(21);
        let other = board.in_review_chore(22);
        board.observe(&root, "h1", "success", "mergeable");
        board.observe(&other, "h1", "success", "mergeable");
        let intermediate = board.revision(&root);
        let nested = board.revision(&intermediate);
        board.sql("UPDATE tasks SET status = 'in_review' WHERE id = ?1", &[&nested]);
        board.sql(&format!("UPDATE tasks SET {column} WHERE id = ?1"), &[&intermediate]);
        assert_eq!(board.assert_equivalent().misses, 2);
        assert_eq!(board.assert_equivalent().misses, 0);
        board.verdict(&nested, "h1", "completed_clean");
        assert_eq!(board.assert_equivalent().misses, 1);
        board.sql(
            "UPDATE tasks SET parent_task_id = ?2 WHERE id = ?1",
            &[&intermediate, &other],
        );
        assert_eq!(board.assert_equivalent().misses, 2);
    }
}

#[test]
fn single_item_trace_counts_review_cards_and_queries() {
    let board = Board::new("review-single-trace");
    let root = board.in_review_chore(23);
    board.observe(&root, "h1", "success", "mergeable");
    board.verdict(&root, "h1", "completed_clean");
    let mut card = board.card(&root);
    let trace = crate::revision_helpers::attach_task_derived_projections_for_test(
        &board.db.connect().unwrap(),
        &mut card,
        "update_task",
    )
    .unwrap();
    let (duration, cards, queries) = trace.segment_counts("single_item.ai_review_state").unwrap();
    assert!(duration >= 0.0);
    assert_eq!(cards, Some(1));
    assert_eq!(queries, Some(3));
    assert!(
        trace.request_id().starts_with("single-item:") && trace.request_id().ends_with(":update_task"),
        "trigger label must be the real caller, got {}",
        trace.request_id()
    );

    let mut card = board.card(&root);
    let trace = crate::revision_helpers::attach_task_derived_projections_for_test(
        &board.db.connect().unwrap(),
        &mut card,
        "get_work_item",
    )
    .unwrap();
    assert!(trace.request_id().ends_with(":get_work_item"), "{}", trace.request_id());
}

#[test]
fn review_attach_emits_cache_counts_and_subsegments() {
    let board = Board::new("review-cache-segments");
    let root = board.in_review_chore(41);
    board.observe(&root, "h1", "success", "mergeable");
    board.verdict(&root, "h1", "completed_clean");
    let mut trace = PopulationTrace::new(board.product_id.clone(), "review-segments", None, Instant::now());
    board
        .db
        .get_work_tree_cached(&board.product_id, &mut trace, &board.caches)
        .unwrap();
    let (hits, misses, owners) = trace.segment_review_counts(segment::DB_AI_REVIEW_STATE).unwrap();
    assert_eq!(hits, Some(0));
    assert_eq!(misses, Some(1));
    assert_eq!(owners, Some(1));
    assert!(trace.segment_counts(segment::DB_AI_REVIEW_STATE_FAMILY_KEYS).is_some());
    assert!(
        trace
            .segment_counts(segment::DB_AI_REVIEW_STATE_CURRENT_HEADS)
            .is_some()
    );
    assert!(
        trace
            .segment_counts(segment::DB_AI_REVIEW_STATE_BADGE_HISTORIES)
            .is_some()
    );
}

/// `review_due` reads inputs the cache epoch does not version (attention
/// items, batches, parking). A warm cache must still see each change, so the
/// cached board never disagrees with the uncached one about whether a review
/// is coming.
#[test]
fn warm_cache_follows_volatile_review_due_inputs() {
    let board = Board::new("review-cache-due");
    let root = board.in_review_chore(7);
    board.observe(&root, "h1", "success", "mergeable");
    // No verdict at the head and nothing scheduled: nothing is coming.
    assert_eq!(board.assert_equivalent().misses, 1);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    // Warm: the owner is served from the cache.
    assert_eq!(board.assert_equivalent().misses, 0);

    // An open admission-deferred attention item makes a review due, with no
    // epoch moving.
    board.sql(
        "INSERT INTO work_attention_items(id, work_item_id, kind, status, title, body_markdown, created_at)
         VALUES ('due-1', ?1, 'pr_review_admission_deferred', 'open', 't', 'b', '1')",
        &[&root],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));

    // Resolving it ends the wait, still without a recompute.
    board.sql(
        "UPDATE work_attention_items SET status = 'resolved' WHERE id = 'due-1'",
        &[],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );

    // A non-terminal review batch makes one due.
    board.sql(
        "INSERT INTO pr_review_batches(id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url, status, target_sha, updated_at, generation, explicit)
         VALUES ('due-batch', ?1, 'b', '{}', '1', 'pre_merge', 7, 'https://github.com/spinyfin/mono/pull/7', 'collecting', 'h1', '1', 1, 0)",
        &[&root],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));
    board.sql(
        "UPDATE pr_review_batches SET status = 'completed' WHERE id = 'due-batch'",
        &[],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
}

/// A warm cache must also track parking (task and project), positioning holds,
/// and churn-window expiry for a recoverable dead review without any
/// epoch-invalidating write.
#[test]
fn warm_cache_follows_parking_hold_and_churn_window_transitions() {
    let board = Board::new("review-cache-due-recovery");
    let (project, root) = board.in_review_project_task(8);
    board.observe(&root, "h1", "success", "mergeable");
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let _dead = board.dead_pr_review(&root, now);

    // Cold -> warm: recoverable dead review keeps the owner waiting.
    assert_eq!(board.assert_equivalent().misses, 1);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));
    assert_eq!(board.assert_equivalent().misses, 0);

    // Task park / unpark.
    board.sql(
        "UPDATE tasks SET parked_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
        &[&root],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    board.sql("UPDATE tasks SET parked_at = NULL WHERE id = ?1", &[&root]);
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));

    // Project park / unpark.
    board.sql(
        "UPDATE projects SET parked_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
        &[&project],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    board.sql("UPDATE projects SET parked_at = NULL WHERE id = ?1", &[&project]);
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));

    // Positioning hold create / resolve.
    board.sql(
        "INSERT INTO work_attention_items(id, work_item_id, kind, status, title, body_markdown, created_at)
         VALUES ('hold-1', ?1, 'workspace_positioning_refused', 'open', 't', 'b', '1')",
        &[&root],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    board.sql(
        "UPDATE work_attention_items SET status = 'resolved' WHERE id = 'hold-1'",
        &[],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));

    // Churn-window expiry: saturate the churn guard, warm the cache, then move
    // the older attempts past the churn window without an epoch-invalidating write.
    let mut churn_ids = Vec::new();
    for _ in 1..ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD {
        churn_ids.push(board.dead_pr_review(&root, now));
    }
    assert_eq!(board.assert_equivalent().misses, 1);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    assert_eq!(board.assert_equivalent().misses, 0);

    let expired = (now - ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS - 60).to_string();
    let epoch_before = board.epoch(&root);
    for id in &churn_ids {
        board.sql(
            "UPDATE work_executions SET created_at = ?2 WHERE id = ?1",
            &[id, &expired],
        );
    }
    assert_eq!(
        board.epoch(&root),
        epoch_before,
        "moving created_at past the churn window must not invalidate board_review_epoch"
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));

    // Clear the dead review so the remaining parking checks exercise deferred
    // admission and generation-1 readmission in isolation.
    board.sql("DELETE FROM work_executions WHERE work_item_id = ?1", &[&root]);
    assert_eq!(board.assert_equivalent().misses, 1);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    assert_eq!(board.assert_equivalent().misses, 0);

    // Deferred admission marker respects both task and project parking on a warm cache.
    board.sql(
        "INSERT INTO work_attention_items(id, work_item_id, kind, status, title, body_markdown, created_at)
         VALUES ('park-deferred-1', ?1, 'pr_review_admission_deferred', 'open', 't', 'b', '1')",
        &[&root],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));
    board.sql(
        "UPDATE tasks SET parked_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
        &[&root],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    board.sql("UPDATE tasks SET parked_at = NULL WHERE id = ?1", &[&root]);
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));
    board.sql(
        "UPDATE projects SET parked_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
        &[&project],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    board.sql("UPDATE projects SET parked_at = NULL WHERE id = ?1", &[&project]);
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));
    board.sql(
        "UPDATE work_attention_items SET status = 'resolved' WHERE id = 'park-deferred-1'",
        &[],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );

    // Generation-1 failed batch readmission also respects task and project parking.
    board.sql(
        "INSERT INTO pr_review_batches(id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url, status, target_sha, updated_at, generation, explicit)
         VALUES ('park-readmit-1', ?1, 'b', '{}', '1', 'pre_merge', 8, 'https://github.com/spinyfin/mono/pull/8', 'failed', 'h1', '1', 1, 0)",
        &[&root],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));
    board.sql(
        "UPDATE tasks SET parked_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
        &[&root],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    board.sql("UPDATE tasks SET parked_at = NULL WHERE id = ?1", &[&root]);
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));
    board.sql(
        "UPDATE projects SET parked_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
        &[&project],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    board.sql("UPDATE projects SET parked_at = NULL WHERE id = ?1", &[&project]);
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));
}

/// A `skipped_noop` verdict at the current head must not mask live review-due
/// signals (such as an open `pr_review_admission_deferred` marker) in either
/// the cached or uncached board.
#[test]
fn skip_verdict_at_head_yields_to_open_deferred_marker_in_cached_and_uncached_board() {
    let board = Board::new("review-cache-skip-deferred");
    let root = board.in_review_chore(9);
    board.observe(&root, "h2", "success", "mergeable");
    board.verdict(&root, "h2", REVIEW_GATE_OUTCOME_SKIPPED_NOOP);

    // With nothing due, the skip verdict projects review_not_required.
    assert_eq!(board.assert_equivalent().misses, 1);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
    assert_eq!(board.assert_equivalent().misses, 0);

    // An open deferred-admission marker at the same head overrides the skip
    // verdict without requiring a cache invalidation.
    board.sql(
        "INSERT INTO work_attention_items(id, work_item_id, kind, status, title, body_markdown, created_at)
         VALUES ('skip-deferred-1', ?1, 'pr_review_admission_deferred', 'open', 't', 'b', '1')",
        &[&root],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(board.card(&root).ai_review_state.as_deref(), Some("not_reviewed"));

    // Resolving the marker returns the head to review_not_required.
    board.sql(
        "UPDATE work_attention_items SET status = 'resolved' WHERE id = 'skip-deferred-1'",
        &[],
    );
    assert_eq!(board.assert_equivalent().misses, 0);
    assert_eq!(
        board.card(&root).ai_review_state.as_deref(),
        Some("review_not_required")
    );
}
