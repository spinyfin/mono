//! The deterministic **Materializer** — the *apply* half of auto-populate.
//!
//! [`Materializer::apply`] takes a validated [`PlannerOutput`] proposal and
//! writes the project's implementation task graph in a **single SQLite
//! transaction**: it dedups by `(name, project_id)`, creates the new tasks
//! `autostart = false` (staged), tags each with the originating
//! `planner_runs.id`, and wires the dependency edges. It is the *only* thing
//! in the auto-populate flow that writes task rows.
//!
//! See `tools/boss/docs/designs/auto-populate-project-tasks-on-design-pr-merge.md`,
//! section 3, "The deterministic materializer (apply)".
//!
//! ## Reuses the existing write paths — never a parallel creation path
//!
//! Per the project constraint, the Materializer does **not** invent its own
//! task/edge writes. It composes the same in-transaction helpers the CLI and
//! every other caller use:
//!
//! - [`insert_task_in_tx`] / [`insert_investigation_in_tx`] — the bodies of
//!   `create_task` / `create_investigation`, so created rows inherit the
//!   product/project existence checks, ordinal allocation, and short-id
//!   allocation.
//! - [`add_dependency_edge_in_tx`] — the body of `add_dependency`, so wired
//!   edges inherit the cross-product flag gate, engine auto-block, and
//!   `INSERT OR IGNORE` duplicate-edge dedup. Its shared `insert_edge` call
//!   refuses self-edges and blocks cycles with a typed `DependencyCycleError`.
//!
//! Because all of that runs inside one transaction the Materializer opens and
//! commits itself, **any error rolls the whole thing back — no partial graph
//! is ever created** (design §3 step 5).
//!
//! ## Cycle validation
//!
//! Planner validation checks proposal handles early. Materialization validates
//! cycles at the shared edge insert after handles resolve to row ids, so cycles
//! involving existing rows or deduplicated names return full row diagnostics.
//! The enclosing transaction rolls back all tasks, edges, and status changes.
//!
//! ## Idempotent / re-apply safe
//!
//! Re-applying the same proposal is additive, never destructive: existing
//! tasks (by `(name, project_id)`) are skipped but still resolve their handle
//! to the existing id so edges wire, and duplicate edges are `INSERT OR
//! IGNORE` no-ops. This is what makes replanning against an updated doc safe
//! (design §2 "Reusability" #3).

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};

use boss_protocol::{
    ApplyResult, CreateInvestigationInput, CreateTaskInput, CreationTrigger, PlannerOutput, ProposedTask, TaskKind,
};

use crate::event_publish::{PendingEvents, commit_and_publish};
use crate::work::{
    WorkDb, add_dependency_edge_in_tx, insert_investigation_in_tx, insert_task_in_tx, now_string, query_project,
};
use crate::work_dependencies::{RELATION_BLOCKS, RELATION_MERGE_ORDER, insert_edge, query_edge};

/// `created_via` stamp for tasks materialized from a planner proposal, so the
/// row's provenance is distinguishable from `cli` / `mac_app` / `bossctl`
/// creations (design §3 step 3).
const CREATED_VIA_ENGINE_AUTO: &str = "engine_auto";

/// The deterministic Materializer. A zero-sized entry point so callers write
/// the `Materializer::apply(..)` shape the design names; it holds no state.
pub struct Materializer;

impl Materializer {
    /// Apply a validated [`PlannerOutput`] to `project_id` in one transaction.
    ///
    /// Every task created in this run is tagged with `planner_run_id` (the
    /// `planner_runs.id` that owns the populate) so the undo path can later
    /// delete exactly this batch. Tasks are created `autostart = false`
    /// (staged) — they exist and are graph-wired but the dispatcher will not
    /// promote them until an operator releases them.
    ///
    /// Returns an [`ApplyResult`] describing what was created, what was
    /// deduped, and how many new edges were inserted. On **any** error the
    /// transaction is rolled back and no rows are written (no partial graph).
    ///
    /// # Errors
    ///
    /// - The proposal's graph is invalid: a duplicate task handle, an edge
    ///   referencing an unknown handle. Rejected before any DB write.
    /// - The project does not exist, or a reused write path fails (e.g. the
    ///   edge cycle-gate fires).
    pub fn apply(db: &WorkDb, project_id: &str, planner_run_id: &str, output: &PlannerOutput) -> Result<ApplyResult> {
        // Validate handle uniqueness before opening the transaction; edge
        // endpoints are checked inside the transaction so edges referencing
        // existing project task IDs (e.g. from a stored ProjectPlan) resolve
        // alongside proposed handles, and edge inserts validate cycles.
        check_duplicate_handles(output)?;

        // Read before the transaction: every row this run creates shares it.
        let trigger =
            db.materialization_trigger(project_id, planner_run_id, crate::populator::PLANNER_MODEL_PROJECT_PLAN)?;

        let mut conn = db.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();

        // Resolve the product from the project (also validates it exists).
        let project = query_project(&tx, project_id)?
            .with_context(|| format!("materializer: project not found: {project_id}"))?;
        let product_id = project.product_id;

        // Existing non-deleted task names → id and existing task ids in the
        // project. Name lookup drives `(name, project_id)` dedup (a skipped
        // task still resolves its handle to the existing id); id lookup lets
        // stored project plans wire edges directly against existing project
        // tasks.
        let (mut name_to_id, existing_ids) = existing_project_tasks(&tx, project_id)?;
        check_edge_endpoints(output, &existing_ids)?;

        // handle → task id (whether freshly created or deduped to an existing
        // row). Every handle lands here so every edge endpoint resolves.
        let mut handle_to_id: HashMap<String, String> = HashMap::with_capacity(output.tasks.len());
        let mut created: Vec<String> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();

        for task in &output.tasks {
            let name_key = task.name.trim().to_owned();
            if let Some(existing_id) = name_to_id.get(&name_key) {
                // Dedup: a non-deleted task with this name already exists in
                // the project (operator pre-seed, prior populate, or an
                // earlier task in this same proposal).
                handle_to_id.insert(task.handle.clone(), existing_id.clone());
                skipped.push(task.name.clone());
                continue;
            }

            let new_id = insert_proposed_task(&tx, &product_id, project_id, task, &trigger)?;
            // Tag the new row with the owning planner run, in the same
            // transaction that created it — so the batch is atomically
            // taggable-or-absent.
            tx.execute(
                "UPDATE tasks SET planner_run_id = ?2 WHERE id = ?1",
                params![new_id, planner_run_id],
            )?;

            name_to_id.insert(name_key, new_id.clone());
            handle_to_id.insert(task.handle.clone(), new_id.clone());
            created.push(new_id);
        }

        // Wire edges through `add_dependency_edge_in_tx` for its
        // `INSERT OR IGNORE` dedup. Its `insert_edge` call refuses
        // self-edges and blocks cycles with a typed `DependencyCycleError`.
        //
        // A dependent handle can resolve to a pre-existing task (the dedup
        // above), so — unlike the freshly-created-row paths elsewhere in this
        // module — the engine auto-block inside `add_dependency_edge_in_tx`
        // can genuinely cancel a live execution here. Stage that through
        // `pending` and publish it only once `tx` actually commits.
        let resolve_endpoint = |endpoint: &str| -> Option<&str> {
            handle_to_id
                .get(endpoint)
                .map(String::as_str)
                .or_else(|| existing_ids.get(endpoint).map(String::as_str))
        };

        let mut pending = PendingEvents::new();
        let mut edges_created = 0usize;
        for edge in &output.edges {
            let dependent_id = resolve_endpoint(&edge.dependent)
                .with_context(|| format!("materializer: unresolved edge dependent handle: {}", edge.dependent))?;
            let prerequisite_id = resolve_endpoint(&edge.prerequisite).with_context(|| {
                format!(
                    "materializer: unresolved edge prerequisite handle: {}",
                    edge.prerequisite
                )
            })?;

            // Count only genuinely-new insertions so re-apply reports 0.
            let already = query_edge(&tx, dependent_id, prerequisite_id, RELATION_BLOCKS)?.is_some();
            add_dependency_edge_in_tx(&mut pending, &tx, dependent_id, prerequisite_id, RELATION_BLOCKS, &now)
                .with_context(|| format!("materializer: wiring edge {} -> {}", edge.dependent, edge.prerequisite))?;
            if !already {
                edges_created += 1;
            }
        }

        // Wire soft `merge_order` edges from the proposal's file-overlap hints.
        // These are **non-blocking** (dispatch gating is `blocks`-only, see
        // `dep_helpers::compute_gated_work_item_ids`) and pair two otherwise-
        // parallel siblings so the later PR forward-ports preservingly at merge
        // time (merge-conflict-reduction design, Layer 3 / direction 2). The
        // pairing is undirected; we store a canonical direction
        // (`task_a` = prerequisite/"first", `task_b` = dependent/"later") and
        // dedup a hint whose pairing already exists in either direction.
        let mut merge_order_edges_created = 0usize;
        for hint in &output.merge_order_hints {
            // Hints are **soft**: a malformed one (a handle that doesn't
            // resolve — possible on the public `apply` entry point, which does
            // not run the upstream hint-handle validation) must never abort a
            // valid task graph. Skip it with a warning instead of failing the
            // whole populate the way an unresolved `blocks` edge handle does.
            let (Some(a_id), Some(b_id)) = (resolve_endpoint(&hint.task_a), resolve_endpoint(&hint.task_b)) else {
                tracing::warn!(
                    task_a = %hint.task_a,
                    task_b = %hint.task_b,
                    "materializer: skipping merge_order hint with an unresolved handle",
                );
                continue;
            };
            // A hint whose two handles deduped to the same existing task is a
            // no-op — a task never sequences against itself.
            if a_id == b_id {
                continue;
            }
            // Dedup the undirected pairing: an existing edge either way
            // satisfies it, so re-applying a proposal that lists the same pair
            // (even with the handles swapped) stays a no-op.
            let already = query_edge(&tx, b_id, a_id, RELATION_MERGE_ORDER)?.is_some()
                || query_edge(&tx, a_id, b_id, RELATION_MERGE_ORDER)?.is_some();
            if already {
                continue;
            }
            // Insert soft hints directly to avoid the auto-block behavior in
            // `add_dependency_edge_in_tx`. For `merge_order`, `insert_edge`
            // refuses only self-edges, already skipped above. Cycle detection
            // never traverses `merge_order` edges.
            insert_edge(&tx, b_id, a_id, RELATION_MERGE_ORDER, &now).with_context(|| {
                format!(
                    "materializer: wiring merge_order edge {} <-> {}",
                    hint.task_a, hint.task_b
                )
            })?;
            merge_order_edges_created += 1;
        }

        // Apply after edges so a dependency hold cannot replace the more
        // specific repository mismatch. Include deduplicated tasks on retries.
        let mut repository_held = Vec::new();
        let mut repository_disagreements = Vec::new();
        for task in &output.tasks {
            let task_id = &handle_to_id[&task.handle];
            let outcome = boss_work_db::apply_plan_repository_in_tx(
                &tx,
                &mut pending,
                task_id,
                task.target_repo_remote_url.as_deref(),
                created.contains(task_id),
            )
            .with_context(|| format!("plan entry `{}`", task.name))?;
            match outcome {
                boss_work_db::PlanRepositoryOutcome::Held => repository_held.push(task.name.clone()),
                boss_work_db::PlanRepositoryOutcome::Disagrees => repository_disagreements.push(task.name.clone()),
                boss_work_db::PlanRepositoryOutcome::Unaffected => {}
            }
        }

        commit_and_publish(tx, pending, db.event_bus())?;
        Ok(ApplyResult::builder()
            .created(created)
            .skipped(skipped)
            .edges_created(edges_created)
            .merge_order_edges_created(merge_order_edges_created)
            .repository_held(repository_held)
            .repository_disagreements(repository_disagreements)
            .build())
    }
}

/// Insert one proposed task through the appropriate reused write path and
/// return its new id. `project_task` goes through [`insert_task_in_tx`];
/// `investigation` through [`insert_investigation_in_tx`] (the only two kinds
/// the [`PlannerOutput`] contract permits).
///
/// `autostart = false` stages the task; `force_duplicate = true` is set
/// deliberately — the Materializer has *already* performed the authoritative
/// `(name, project_id)` dedup, so the product-scoped 60-second recent-
/// duplicate heuristic (which would otherwise abort the whole populate on an
/// unrelated same-named task elsewhere in the product) must not derail it.
/// The Planner still appends an `[effort-classification]` audit line to
/// `task.description`; insert lifts it into first-class
/// `effort_matched_rule` / `effort_reasons` columns and strips it from the
/// stored description so workers never see the audit boilerplate.
fn insert_proposed_task(
    conn: &Connection,
    product_id: &str,
    project_id: &str,
    task: &ProposedTask,
    trigger: &CreationTrigger,
) -> Result<String> {
    // Prefer the structured flag. Fall back to a residual prose `[deferred]`
    // marker in name/description so stale model output (from before the
    // boolean existed, or a model that still emits the old convention)
    // cannot re-introduce auto-dispatchable "deferred" rows.
    let deferred = task.deferred || carries_deferred_marker(&task.name) || carries_deferred_marker(&task.description);
    let created = match task.kind {
        TaskKind::Investigation => insert_investigation_in_tx(
            conn,
            CreateInvestigationInput::builder()
                .product_id(product_id)
                .project_id(project_id)
                .name(task.name.clone())
                .description(task.description.clone())
                .effort_level(task.effort)
                .autostart(false)
                .deferred(deferred)
                .force_duplicate(true)
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
            trigger.clone(),
        )?,
        // `project_task` is the default and the only other kind the contract
        // permits; anything else would have been rejected upstream.
        _ => insert_task_in_tx(
            conn,
            CreateTaskInput::builder()
                .product_id(product_id)
                .project_id(project_id)
                .name(task.name.clone())
                .description(task.description.clone())
                .effort_level(task.effort)
                .autostart(false)
                .deferred(deferred)
                .human_driven(task.human_driven)
                .force_duplicate(true)
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
            trigger.clone(),
        )?,
    };
    Ok(created.id)
}

/// Residual prose-marker fallback for pre-boolean planner output. Matches the
/// old prompt convention (`[deferred]` prefix on name / marker line in
/// description). Case-sensitive on the bracketed token — that is what the
/// model was taught to emit.
fn carries_deferred_marker(text: &str) -> bool {
    text.contains("[deferred]")
}

/// Build the `(trimmed name → id)` map and set of existing non-deleted task
/// ids in the project. Keying names on the trimmed value matches the engine's
/// duplicate semantics (`check_recent_duplicate` also trims).
fn existing_project_tasks(conn: &Connection, project_id: &str) -> Result<(HashMap<String, String>, HashSet<String>)> {
    let mut stmt = conn.prepare(
        "SELECT id, name FROM tasks
         WHERE project_id = ?1 AND deleted_at IS NULL",
    )?;
    let rows = stmt.query_map(params![project_id], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, String>(0)?))
    })?;
    let mut names: HashMap<String, String> = HashMap::new();
    let mut ids: HashSet<String> = HashSet::new();
    for row in rows {
        let (name, id) = row?;
        ids.insert(id.clone());
        names.entry(name.trim().to_owned()).or_insert(id);
    }
    Ok((names, ids))
}

/// Reject duplicate handles before opening a transaction.
fn check_duplicate_handles(output: &PlannerOutput) -> Result<()> {
    let mut handles: HashSet<&str> = HashSet::with_capacity(output.tasks.len());
    for task in &output.tasks {
        if !handles.insert(task.handle.as_str()) {
            bail!("materializer: duplicate task handle: {}", task.handle);
        }
    }
    Ok(())
}

/// Reject edges referencing unknown handles (neither a proposed task handle nor
/// an existing non-deleted task id in the project). Cycle checks run against
/// resolved row ids inside the transaction.
fn check_edge_endpoints(output: &PlannerOutput, existing_ids: &HashSet<String>) -> Result<()> {
    let handles: HashSet<&str> = output.tasks.iter().map(|t| t.handle.as_str()).collect();
    for edge in &output.edges {
        if !handles.contains(edge.dependent.as_str()) && !existing_ids.contains(edge.dependent.as_str()) {
            bail!("materializer: edge references unknown handle: {}", edge.dependent);
        }
        if !handles.contains(edge.prerequisite.as_str()) && !existing_ids.contains(edge.prerequisite.as_str()) {
            bail!("materializer: edge references unknown handle: {}", edge.prerequisite);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use boss_protocol::ProposedEdge;
    use boss_protocol::{Confidence, CreateTaskInput, EffortLevel, ProposedMergeOrderHint, ProposedTask, TaskKind};
    use boss_work_db::WorkDbTestCreators;

    use crate::work::{ClaimPlannerRunInput, WorkDb};

    // ---- helpers -----------------------------------------------------------

    fn open() -> WorkDb {
        boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap()
    }

    fn product_and_project(db: &WorkDb) -> (String, String) {
        let product = create_test_product_with_repo(db, "Test", Some("git@github.com:test/test.git"));
        let project = db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(product.id.clone())
                    .name("Alpha")
                    .goal("build it")
                    .build(),
            )
            .unwrap();
        (product.id, project.id)
    }

    fn claim(db: &WorkDb, product_id: &str, project_id: &str) -> String {
        db.claim_planner_run(ClaimPlannerRunInput {
            project_id,
            product_id,
            design_task_id: None,
            caller: "operator",
        })
        .unwrap()
        .unwrap()
        .id
    }

    fn flag_history(db: &WorkDb, id: &str, property: &str) -> Vec<(Option<String>, Option<String>, String, String)> {
        db.list_task_field_audit(id)
            .unwrap()
            .into_iter()
            .filter(|row| row.property == property)
            .map(|row| (row.old_value, row.new_value, row.actor, row.basis))
            .collect()
    }

    fn ptask(handle: &str, name: &str, kind: TaskKind) -> ProposedTask {
        ProposedTask {
            target_repo_remote_url: None,
            handle: handle.to_owned(),
            name: name.to_owned(),
            description: format!(
                "Do {name}.\n\n[effort-classification] level=`small` matched-rule=`rule 5 (self-contained)` reasons=\"x\""
            ),
            kind,
            effort: EffortLevel::Small,
            ordinal: 0,
            deferred: false,
            human_driven: false,
        }
    }

    fn pedge(dependent: &str, prerequisite: &str) -> ProposedEdge {
        ProposedEdge {
            dependent: dependent.to_owned(),
            prerequisite: prerequisite.to_owned(),
        }
    }

    fn output(tasks: Vec<ProposedTask>, edges: Vec<ProposedEdge>) -> PlannerOutput {
        output_with_hints(tasks, edges, vec![])
    }

    fn output_with_hints(
        tasks: Vec<ProposedTask>,
        edges: Vec<ProposedEdge>,
        merge_order_hints: Vec<ProposedMergeOrderHint>,
    ) -> PlannerOutput {
        PlannerOutput {
            tasks,
            edges,
            merge_order_hints,
            confidence: Confidence::High,
            breakdown_found: true,
            notes: String::new(),
            effort_audit: vec![],
        }
    }

    fn phint(task_a: &str, task_b: &str) -> ProposedMergeOrderHint {
        ProposedMergeOrderHint {
            task_a: task_a.to_owned(),
            task_b: task_b.to_owned(),
            reason: "shared component file".to_owned(),
        }
    }

    /// One-column scalar query against the task row for a targeted assertion.
    fn task_scalar<T: rusqlite::types::FromSql>(db: &WorkDb, id: &str, column: &str) -> T {
        let conn = db.connect().unwrap();
        conn.query_row(
            &format!("SELECT {column} FROM tasks WHERE id = ?1"),
            params![id],
            |row| row.get::<_, T>(0),
        )
        .unwrap()
    }

    fn count(db: &WorkDb, sql: &str, p: &[&dyn rusqlite::ToSql]) -> i64 {
        let conn = db.connect().unwrap();
        conn.query_row(sql, p, |row| row.get::<_, i64>(0)).unwrap()
    }

    // ---- apply: happy path -------------------------------------------------

    #[test]
    fn applies_dag_creates_tags_and_stages() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        let out = output(
            vec![
                ptask("schema", "Add schema", TaskKind::ProjectTask),
                ptask("engine", "Engine handler", TaskKind::ProjectTask),
            ],
            vec![pedge("engine", "schema")],
        );

        let res = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert_eq!(res.created.len(), 2, "both tasks created");
        assert!(res.skipped.is_empty());
        assert_eq!(res.edges_created, 1);

        // Every created task is staged (autostart = false) and tagged.
        for id in &res.created {
            assert_eq!(task_scalar::<i64>(&db, id, "autostart"), 0, "staged, not dispatching");
            assert_eq!(task_scalar::<String>(&db, id, "planner_run_id"), run);
            assert_eq!(task_scalar::<String>(&db, id, "kind"), "project_task");
            assert_eq!(
                flag_history(&db, id, "autostart"),
                [(
                    None,
                    Some("0".into()),
                    "engine".into(),
                    "insert_task_in_tx_as_actor".into()
                )]
            );
            assert_eq!(
                flag_history(&db, id, "deferred"),
                [(
                    None,
                    Some("0".into()),
                    "engine".into(),
                    "insert_task_in_tx_as_actor".into()
                )]
            );
        }

        // Effort-classification is lifted into first-class provenance columns
        // and stripped from the stored description (tag stuffing races
        // autostart when applied as a follow-up write).
        let desc = task_scalar::<String>(&db, &res.created[0], "description");
        assert!(
            !desc.contains("[effort-classification]"),
            "audit tag must not remain in description: {desc}"
        );
        let rule = task_scalar::<Option<String>>(&db, &res.created[0], "effort_matched_rule");
        assert_eq!(rule.as_deref(), Some("rule 5 (self-contained)"));
        let reasons = task_scalar::<Option<String>>(&db, &res.created[0], "effort_reasons");
        assert_eq!(reasons.as_deref(), Some("x"));

        // The tag is readable via the accessor.
        let tagged = db.list_task_ids_for_planner_run(&run).unwrap();
        assert_eq!(tagged.len(), 2);

        // Exactly one `blocks` edge was wired.
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM work_item_dependencies WHERE relation = 'blocks'",
                &[]
            ),
            1
        );
        // In-scope proposals leave the deferred column at 0.
        for id in &res.created {
            assert_eq!(task_scalar::<i64>(&db, id, "deferred"), 0);
        }
    }

    // ---- apply: deferred classification ------------------------------------

    /// A proposed task with `deferred: true` must land as `tasks.deferred = 1`
    /// — the structured flag is the mechanism that parks cascade dispatch.
    #[test]
    fn proposed_task_with_deferred_true_materializes_deferred_row() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        let mut deferred_task = ptask("bulk-export", "Add bulk-export endpoint", TaskKind::ProjectTask);
        deferred_task.deferred = true;
        deferred_task.description = "Future / not a v1 blocker — needs the batch API.\n\n\
[effort-classification] level=`small` matched-rule=`rule 5 (self-contained)` reasons=\"x\""
            .to_owned();

        let res = Materializer::apply(&db, &project_id, &run, &output(vec![deferred_task], vec![])).unwrap();
        assert_eq!(res.created.len(), 1);
        assert_eq!(
            task_scalar::<i64>(&db, &res.created[0], "deferred"),
            1,
            "deferred: true on the proposal must file tasks.deferred = 1"
        );
        // Name stays clean — no prose marker required or applied.
        assert_eq!(
            task_scalar::<String>(&db, &res.created[0], "name"),
            "Add bulk-export endpoint"
        );
        assert_eq!(
            flag_history(&db, &res.created[0], "deferred"),
            [(
                None,
                Some("1".into()),
                "engine".into(),
                "insert_task_in_tx_as_actor".into()
            )]
        );
        assert_eq!(
            flag_history(&db, &res.created[0], "autostart"),
            [(
                None,
                Some("0".into()),
                "engine".into(),
                "insert_task_in_tx_as_actor".into()
            )]
        );
    }

    /// Residual prose-marker fallback: a proposal that still carries the old
    /// `[deferred]` token (stale model output) must still park the row even
    /// when the boolean is false/absent.
    #[test]
    fn prose_deferred_marker_still_parks_the_row() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        let mut stale = ptask("legacy", "[deferred] Legacy bulk export", TaskKind::ProjectTask);
        // Boolean false — only the residual marker should trip the fallback.
        stale.deferred = false;

        let res = Materializer::apply(&db, &project_id, &run, &output(vec![stale], vec![])).unwrap();
        assert_eq!(res.created.len(), 1);
        assert_eq!(
            task_scalar::<i64>(&db, &res.created[0], "deferred"),
            1,
            "name/description carrying [deferred] must still set deferred = 1"
        );
    }

    /// End-to-end: a deferred proposed dependent behind an in-scope prereq is
    /// unblocked to `todo` when the prereq lands, but the cascade must not
    /// mint a ready execution for it.
    #[test]
    fn cascade_does_not_mint_execution_for_materialized_deferred_row() {
        use boss_protocol::{TaskStatus, WorkItem, WorkItemPatch};

        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        let mut deferred_dep = ptask("export", "Bulk export", TaskKind::ProjectTask);
        deferred_dep.deferred = true;
        deferred_dep.description = "Deferred until batch API lands.\n\n\
[effort-classification] level=`small` matched-rule=`rule 5 (self-contained)` reasons=\"x\""
            .to_owned();

        let res = Materializer::apply(
            &db,
            &project_id,
            &run,
            &output(
                vec![ptask("schema", "Add schema", TaskKind::ProjectTask), deferred_dep],
                vec![pedge("export", "schema")],
            ),
        )
        .unwrap();
        assert_eq!(res.created.len(), 2);
        assert_eq!(res.edges_created, 1);

        // Resolve which id is which by name.
        let mut schema_id = None;
        let mut export_id = None;
        for id in &res.created {
            let name = task_scalar::<String>(&db, id, "name");
            if name == "Add schema" {
                schema_id = Some(id.clone());
            } else if name == "Bulk export" {
                export_id = Some(id.clone());
            }
        }
        let schema_id = schema_id.expect("schema task created");
        let export_id = export_id.expect("export task created");
        assert_eq!(task_scalar::<i64>(&db, &export_id, "deferred"), 1);

        // Dependent starts blocked on the in-scope prereq.
        let status = match db.get_work_item(&export_id).unwrap() {
            WorkItem::Task(t) | WorkItem::Chore(t) => t.status,
            other => panic!("expected task, got {other:?}"),
        };
        assert_eq!(status, TaskStatus::Blocked);

        // Land the prereq — cascade unblocks the deferred dependent but must
        // not mint an execution for it.
        db.update_work_item(
            &schema_id,
            WorkItemPatch {
                status: Some("done".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let status = match db.get_work_item(&export_id).unwrap() {
            WorkItem::Task(t) | WorkItem::Chore(t) => t.status,
            other => panic!("expected task, got {other:?}"),
        };
        assert_eq!(
            status,
            TaskStatus::Todo,
            "deferred dependent still unblocks when its prereq lands"
        );
        assert!(
            db.list_executions(Some(&export_id)).unwrap().is_empty(),
            "cascade must not mint an execution for a materialized deferred row"
        );
        assert_eq!(
            task_scalar::<i64>(&db, &export_id, "deferred"),
            1,
            "classification survives the cascade"
        );
    }

    // ---- apply: dedup ------------------------------------------------------

    #[test]
    fn dedups_existing_name_and_still_wires_edge_to_it() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        // Operator pre-seeded a task with the same name the proposal uses.
        let existing = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product_id.clone())
                    .project_id(project_id.clone())
                    .name("Add schema")
                    .build(),
            )
            .unwrap();

        let out = output(
            vec![
                ptask("schema", "Add schema", TaskKind::ProjectTask),
                ptask("engine", "Engine handler", TaskKind::ProjectTask),
            ],
            vec![pedge("engine", "schema")],
        );

        let res = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert_eq!(res.created.len(), 1, "only the new task is created");
        assert_eq!(res.skipped, vec!["Add schema".to_owned()], "existing name is skipped");
        assert_eq!(res.edges_created, 1);

        // The edge's prerequisite resolves to the PRE-EXISTING task id, proving
        // the deduped handle still wired the graph.
        let pre: String = {
            let conn = db.connect().unwrap();
            conn.query_row(
                "SELECT prerequisite_id FROM work_item_dependencies WHERE relation = 'blocks'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(pre, existing.id);

        // The pre-existing task is NOT tagged with the run (only newly created rows are).
        let tagged = db.list_task_ids_for_planner_run(&run).unwrap();
        assert_eq!(tagged, res.created);
    }

    #[test]
    fn dedups_duplicate_name_within_one_proposal() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        // Two distinct handles, same name — the second must dedup against the
        // first created in the same transaction.
        let out = output(
            vec![
                ptask("a", "Same name", TaskKind::ProjectTask),
                ptask("b", "Same name", TaskKind::ProjectTask),
            ],
            vec![],
        );

        let res = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert_eq!(res.created.len(), 1);
        assert_eq!(res.skipped, vec!["Same name".to_owned()]);
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM tasks WHERE project_id = ?1 AND name = 'Same name'",
                &[&project_id]
            ),
            1,
            "no duplicate row created",
        );
    }

    // ---- apply: investigation kind ----------------------------------------

    #[test]
    fn creates_investigation_kind() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        let out = output(vec![ptask("audit", "Audit the thing", TaskKind::Investigation)], vec![]);
        let res = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert_eq!(res.created.len(), 1);
        assert_eq!(task_scalar::<String>(&db, &res.created[0], "kind"), "investigation");
        assert_eq!(task_scalar::<i64>(&db, &res.created[0], "autostart"), 0);
    }

    // ---- apply: rejections leave nothing behind ---------------------------

    #[test]
    fn cycle_after_name_resolution_rolls_back_tasks_edges_and_status_changes() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);
        let seed = output(
            vec![
                ptask("a", "Task A", TaskKind::ProjectTask),
                ptask("b", "Task B", TaskKind::ProjectTask),
            ],
            vec![pedge("a", "b")],
        );
        let initial = Materializer::apply(&db, &project_id, &run, &seed).unwrap();
        let before = db.list_task_ids_for_planner_run(&run).unwrap();
        // Acyclic by handles, but existing A -> B closes B -> A. The first
        // edge and new task must roll back along with the rejected edge.
        let batch = output(
            vec![
                ptask("a", "Task A", TaskKind::ProjectTask),
                ptask("b", "Task B", TaskKind::ProjectTask),
                ptask("c", "Task C", TaskKind::ProjectTask),
            ],
            vec![pedge("b", "c"), pedge("b", "a")],
        );
        let err = Materializer::apply(&db, &project_id, &run, &batch).unwrap_err();
        let cycle = err.downcast_ref::<boss_protocol::DependencyCycleError>().unwrap();
        assert_eq!(
            cycle.path.iter().map(|step| step.name.as_str()).collect::<Vec<_>>(),
            ["Task B", "Task A"]
        );
        assert_eq!(db.list_task_ids_for_planner_run(&run).unwrap(), before);
        assert_eq!(count(&db, "SELECT count(*) FROM work_item_dependencies", &[]), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM tasks WHERE name = 'Task C'", &[]), 0);
        let task_b = initial
            .created
            .iter()
            .find(|id| task_scalar::<String>(&db, id, "name") == "Task B")
            .unwrap();
        assert_eq!(task_scalar::<String>(&db, task_b, "status"), "todo");
    }

    #[test]
    fn rejects_cycle_and_writes_nothing() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        let out = output(
            vec![
                ptask("a", "Task A", TaskKind::ProjectTask),
                ptask("b", "Task B", TaskKind::ProjectTask),
            ],
            vec![pedge("a", "b"), pedge("b", "a")],
        );

        let err = Materializer::apply(&db, &project_id, &run, &out).unwrap_err();
        assert!(
            err.downcast_ref::<boss_protocol::DependencyCycleError>().is_some(),
            "got: {err:#}"
        );
        assert!(db.list_task_ids_for_planner_run(&run).unwrap().is_empty());
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM tasks WHERE project_id = ?1 AND name IN ('Task A', 'Task B')",
                &[&project_id]
            ),
            0,
            "no tasks created for a rejected proposal",
        );
    }

    #[test]
    fn rejects_self_loop() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);
        let out = output(vec![ptask("a", "Task A", TaskKind::ProjectTask)], vec![pedge("a", "a")]);
        assert!(Materializer::apply(&db, &project_id, &run, &out).is_err());
        assert!(db.list_task_ids_for_planner_run(&run).unwrap().is_empty());
    }

    #[test]
    fn rejects_unknown_edge_handle() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);
        let out = output(
            vec![ptask("a", "Task A", TaskKind::ProjectTask)],
            vec![pedge("a", "ghost")],
        );
        let err = Materializer::apply(&db, &project_id, &run, &out).unwrap_err();
        assert!(err.to_string().contains("unknown handle"), "got: {err}");
        assert!(db.list_task_ids_for_planner_run(&run).unwrap().is_empty());
    }

    #[test]
    fn rejects_duplicate_handle() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);
        let out = output(
            vec![
                ptask("dup", "Task A", TaskKind::ProjectTask),
                ptask("dup", "Task B", TaskKind::ProjectTask),
            ],
            vec![],
        );
        let err = Materializer::apply(&db, &project_id, &run, &out).unwrap_err();
        assert!(err.to_string().contains("duplicate task handle"), "got: {err}");
        assert!(db.list_task_ids_for_planner_run(&run).unwrap().is_empty());
    }

    // ---- apply: re-apply is additive + edge-dedup -------------------------

    #[test]
    fn re_apply_is_idempotent() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        let out = output(
            vec![
                ptask("schema", "Add schema", TaskKind::ProjectTask),
                ptask("engine", "Engine handler", TaskKind::ProjectTask),
            ],
            vec![pedge("engine", "schema")],
        );

        let first = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert_eq!(first.created.len(), 2);
        assert_eq!(first.edges_created, 1);

        // Re-apply the identical proposal: everything dedups, no new edge.
        let second = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert!(second.created.is_empty(), "nothing new created");
        assert_eq!(second.skipped.len(), 2, "both tasks deduped");
        assert_eq!(second.edges_created, 0, "edge already existed");

        // No duplicate rows or edges accumulated.
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM tasks WHERE project_id = ?1 AND kind = 'project_task'",
                &[&project_id]
            ),
            2,
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM work_item_dependencies WHERE relation = 'blocks'",
                &[]
            ),
            1
        );
    }

    // ---- apply: independent tasks stay unedged (parallelism preserved) ----

    #[test]
    fn fan_out_wires_only_declared_edges() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        // schema is a shared root; engine and cli each depend on it but not on
        // each other.
        let out = output(
            vec![
                ptask("schema", "Schema", TaskKind::ProjectTask),
                ptask("engine", "Engine", TaskKind::ProjectTask),
                ptask("cli", "CLI", TaskKind::ProjectTask),
            ],
            vec![pedge("engine", "schema"), pedge("cli", "schema")],
        );

        let res = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert_eq!(res.created.len(), 3);
        assert_eq!(res.edges_created, 2);
        // No engine<->cli edge invented.
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM work_item_dependencies WHERE relation = 'blocks'",
                &[]
            ),
            2
        );
    }

    // ---- apply: merge_order hints → non-blocking edges --------------------

    #[test]
    fn materializes_merge_order_hint_as_non_blocking_edge() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        // Two parallel tasks (no blocks edge) flagged as file-overlapping.
        let out = output_with_hints(
            vec![
                ptask("compact", "Compact view", TaskKind::ProjectTask),
                ptask("detail", "Detail view", TaskKind::ProjectTask),
            ],
            vec![],
            vec![phint("compact", "detail")],
        );

        let res = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert_eq!(res.created.len(), 2);
        assert_eq!(res.edges_created, 0, "file overlap must NOT create a blocks edge");
        assert_eq!(res.merge_order_edges_created, 1);

        // Exactly one merge_order edge, zero blocks edges.
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM work_item_dependencies WHERE relation = 'merge_order'",
                &[]
            ),
            1
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM work_item_dependencies WHERE relation = 'blocks'",
                &[]
            ),
            0
        );

        // Neither task is gated — a merge_order edge never blocks dispatch.
        for id in &res.created {
            assert_ne!(
                task_scalar::<String>(&db, id, "status"),
                "blocked",
                "a merge_order sibling must never be blocked",
            );
        }
    }

    #[test]
    fn re_apply_dedups_merge_order_edge_in_both_directions() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        let out = output_with_hints(
            vec![
                ptask("a", "Task A", TaskKind::ProjectTask),
                ptask("b", "Task B", TaskKind::ProjectTask),
            ],
            vec![],
            vec![phint("a", "b")],
        );
        let first = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert_eq!(first.merge_order_edges_created, 1);

        // Re-apply the identical proposal: the pairing already exists.
        let second = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert_eq!(second.merge_order_edges_created, 0, "same pairing must dedup");

        // Re-apply with the handles swapped: the undirected pairing still
        // exists, so no reverse-direction edge is created.
        let swapped = output_with_hints(
            vec![
                ptask("a", "Task A", TaskKind::ProjectTask),
                ptask("b", "Task B", TaskKind::ProjectTask),
            ],
            vec![],
            vec![phint("b", "a")],
        );
        let third = Materializer::apply(&db, &project_id, &run, &swapped).unwrap();
        assert_eq!(third.merge_order_edges_created, 0, "reverse pairing must dedup");

        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM work_item_dependencies WHERE relation = 'merge_order'",
                &[]
            ),
            1,
            "exactly one merge_order edge total",
        );
    }

    #[test]
    fn merge_order_hint_with_unknown_handle_is_skipped_not_fatal() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        // A soft hint referencing a handle that isn't among the proposal's
        // tasks must not abort the (otherwise valid) task graph.
        let out = output_with_hints(
            vec![ptask("a", "Task A", TaskKind::ProjectTask)],
            vec![],
            vec![phint("a", "ghost")],
        );
        let res = Materializer::apply(&db, &project_id, &run, &out).expect("soft hint must not fail apply");
        assert_eq!(res.created.len(), 1, "the valid task is still created");
        assert_eq!(res.merge_order_edges_created, 0, "the malformed hint is skipped");
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM work_item_dependencies WHERE relation = 'merge_order'",
                &[]
            ),
            0
        );
    }

    #[test]
    fn merge_order_hint_collapsing_to_one_task_is_skipped() {
        let db = open();
        let (product_id, project_id) = product_and_project(&db);
        let run = claim(&db, &product_id, &project_id);

        // Two handles with the same name dedup to one task id; a merge_order
        // hint between them must not create a self-edge.
        let out = output_with_hints(
            vec![
                ptask("a", "Same name", TaskKind::ProjectTask),
                ptask("b", "Same name", TaskKind::ProjectTask),
            ],
            vec![],
            vec![phint("a", "b")],
        );
        let res = Materializer::apply(&db, &project_id, &run, &out).unwrap();
        assert_eq!(res.created.len(), 1, "both handles deduped to one task");
        assert_eq!(res.merge_order_edges_created, 0, "no self-pairing");
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM work_item_dependencies WHERE relation = 'merge_order'",
                &[]
            ),
            0
        );
    }
}
