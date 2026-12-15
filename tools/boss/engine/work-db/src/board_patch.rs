//! Re-reading a few board cards without assembling the product board
//! (hub-and-spoke design §2.4, "separate runtime and structural
//! invalidations").
//!
//! [`WorkDb::get_work_tree`] loads every card of a product and then attaches
//! derived fields to them in one fixed sequence. A runtime-class
//! invalidation names a card whose runtime changed, so this module runs the
//! same row select and the same attach sequence over just that card and its
//! revision chain. The chain is the whole affected set for the derived
//! fields: a revision's status decides its root's `has_in_progress_revision`
//! and `ready_for_review`, and the root's PR decides the revisions' parent
//! link, so no other card reads them. Both paths share the column list, the
//! lane predicates and [`attach_board_derivations`], so a patched card is
//! the card the tree would have produced.

use std::collections::BTreeSet;
use std::time::Instant;

use super::board_review_cache::BoardReviewCache;
use super::*;
use boss_metrics::population_timing::{PopulationTrace, elapsed_ms, segment};
use boss_protocol::WorkRuntimePatchItem;

/// Columns the board reads for every task and chore row. Shared by the tree
/// queries and the patch query so a card cannot be read two different ways.
pub(super) const BOARD_TASK_COLUMNS: &str = "id, product_id, project_id, kind, name, description, status, ordinal, pr_url, deleted_at, created_at, updated_at, autostart, last_status_actor, priority, created_via, blocked_reason, blocked_attempt_id, repo_remote_url, effort_level, model_override, ci_attempt_budget, ci_attempts_used, short_id, ci_required_state, review_required_state, ci_required_detail, review_required_detail, pr_state_polled_at, merge_queue_state, merge_queue_detail, driver, pr_mergeable_state, reasoning, review_cycle, last_reviewed_sha, external_ref_kind, external_ref_canonical_id, external_ref_raw, external_ref_synced_at, external_ref_unbound_at, parent_task_id, source_automation_id, origin_task_short_id, origin_pr_number, completed_at, dispatch_failed_reason, dispatch_failed_error, dispatch_failed_at, blocked_detail, deferred, tags, human_driven, completion_summary, effort_matched_rule, effort_reasons, parked_at, parked_by, parked_reason, parked_via, (SELECT view_json FROM open_operator_questions WHERE work_item_id = tasks.id) AS operator_question, (SELECT view_json FROM card_merge_intents WHERE work_item_id = tasks.id) AS merge_intent";

/// The board's tasks lane: every project-member kind plus chores and
/// follow-ups carrying a project id.
const BOARD_TASKS_LANE: &str = "(kind IN ('project_task', 'design', 'investigation', 'revision', 'design_postmortem') OR (kind IN ('chore', 'followup') AND project_id IS NOT NULL))";

/// The board's chores lane: project-less chores and follow-ups only.
const BOARD_CHORES_LANE: &str = "(kind IN ('chore', 'followup') AND project_id IS NULL)";

/// Rows the board hides: tombstoned and archived leaf items stay queryable
/// elsewhere but never appear as cards.
const BOARD_LIVE: &str = "deleted_at IS NULL AND status != 'archived'";

/// One lane of a product's board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lane {
    /// Every project-member kind, plus chores and follow-ups carrying a
    /// project id.
    Tasks,
    /// Project-less chores and follow-ups.
    Chores,
}

impl Lane {
    /// Selects the lane's live rows for product `?1`, in no particular order.
    ///
    /// Deliberately without `ORDER BY`. A row carries the card's whole
    /// description, so ordering in SQL makes SQLite sort tens of megabytes
    /// on a large product. Its sorter holds about as much as the
    /// connection's page cache (2 MB by default) and writes the rest to a
    /// temporary file, so every complete board read wrote most of the lane to
    /// disk and read it back. Those writes wait behind whatever else is
    /// writing to the disk; on a host busy with builds a lane that sorts in
    /// milliseconds took seconds. [`read_lane`] orders the rows after they
    /// are read instead, which touches no file.
    pub(super) fn query(self) -> String {
        let lane = match self {
            Lane::Tasks => BOARD_TASKS_LANE,
            Lane::Chores => BOARD_CHORES_LANE,
        };
        format!("SELECT {BOARD_TASK_COLUMNS} FROM tasks WHERE product_id = ?1 AND {lane} AND {BOARD_LIVE}")
    }

    /// The lane's board order.
    fn order(self) -> fn(&Task, &Task) -> std::cmp::Ordering {
        match self {
            Lane::Tasks => boss_board_projection::task_order,
            Lane::Chores => boss_board_projection::chore_order,
        }
    }
}

/// The lane's cards for `product_id`, in board order.
pub(super) fn read_lane(conn: &Connection, product_id: &str, lane: Lane) -> Result<Vec<Task>> {
    let mut stmt = conn.prepare(&lane.query())?;
    let rows = stmt.query_map([product_id], map_task_with_external_ref_parent_source_and_provenance)?;
    let mut cards = collect_rows(rows)?;
    // Ids are unique, so the order is total and stability buys nothing.
    cards.sort_unstable_by(lane.order());
    Ok(cards)
}

/// The subset of `product_id`'s cards whose ids appear in `visible_ids`, split
/// into `(tasks, chores)` in board order. Used by selective Done-section loads
/// so collapsed Done buckets never read or materialize full row payloads.
pub(super) fn read_lanes_for_ids(
    conn: &Connection,
    product_id: &str,
    visible_ids: &std::collections::HashSet<String>,
) -> Result<(Vec<Task>, Vec<Task>)> {
    if visible_ids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let ids_json = serde_json::to_string(&visible_ids.iter().collect::<Vec<_>>())?;
    let sql = format!(
        "SELECT {BOARD_TASK_COLUMNS} FROM tasks INDEXED BY sqlite_autoindex_tasks_1
         WHERE product_id = ?1 AND {BOARD_LIVE}
           AND id IN (SELECT value FROM json_each(?2))"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![product_id, ids_json],
        map_task_with_external_ref_parent_source_and_provenance,
    )?;
    let cards = collect_rows(rows)?;
    let mut tasks = Vec::new();
    let mut chores = Vec::new();
    for card in cards {
        if boss_board_projection::is_chore(&card) {
            chores.push(card);
        } else {
            tasks.push(card);
        }
    }
    tasks.sort_unstable_by(Lane::Tasks.order());
    chores.sort_unstable_by(Lane::Chores.order());
    Ok((tasks, chores))
}

#[derive(Clone, Copy)]
pub(super) enum CardScope {
    WholeProduct,
    Subset,
}

/// Marks every card with an open conflict-deferral ledger row. Shared by the
/// board path and the single-item projection so both ship the same flag.
pub(super) fn attach_conflict_deferral(conn: &Connection, tasks: &mut [Task], chores: &mut [Task], caller: &str) {
    let ids: Vec<_> = tasks.iter().chain(chores.iter()).map(|task| task.id.as_str()).collect();
    match super::conflict_deferral::open_deferrals_among(conn, &ids) {
        Ok(deferred) => {
            let deferred: std::collections::HashSet<_> = deferred.into_iter().collect();
            for task in tasks.iter_mut().chain(chores.iter_mut()) {
                task.conflict_resolution_deferred = deferred.contains(&task.id);
            }
        }
        Err(err) => tracing::warn!(?err, "{caller}: failed to attach conflict deferral; ignoring"),
    }
}

/// Attach every derived per-card field the board carries, in the order the
/// fields depend on each other, and return the tasks lane (the revision
/// projection rebuilds it). `tasks` and `chores` must contain whole revision
/// chains. `scope` selects bulk or per-card queries; `caller` only labels warnings.
// The scope and the optional review cache are independent per-caller choices;
// bundling them into a struct would only rename the two call sites.
#[allow(clippy::too_many_arguments)]
pub(super) fn attach_board_derivations(
    conn: &Connection,
    tasks: Vec<Task>,
    chores: &mut [Task],
    product_id: &str,
    scope: CardScope,
    caller: &str,
    trace: &mut PopulationTrace,
    review_cache: Option<&BoardReviewCache>,
    runtimes: &HashMap<&str, &TaskRuntime>,
) -> Vec<Task> {
    // Compute revision projections (revision_seq, revision_parent_pr_url)
    // for every `kind = 'revision'` task. These are derived fields —
    // not stored columns — so they are calculated fresh here. On subset
    // reads, load compact chain-root and sibling metadata so visible
    // revisions whose root is in a collapsed bucket keep identical
    // projections to the full tree.
    trace.enter_stage(segment::ASSEMBLE);
    let t = Instant::now();
    let revision_context = if matches!(scope, CardScope::Subset) {
        match revision_helpers::load_revision_chain_context(conn, product_id, &tasks, chores) {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(?err, "{caller}: failed to load revision chain context; ignoring");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let mut tasks = revision_helpers::attach_revision_projections_with_context(tasks, chores, &revision_context);
    // Include restarted writers whose revision status still says in_review.
    if let Err(err) = revision_helpers::attach_revision_writer_flags(conn, &mut tasks, chores) {
        tracing::warn!(?err, "{caller}: failed to load revision writers; using task status");
        attach_in_progress_revision_flag(&mut tasks, chores);
    }
    if let Err(err) = super::status_reason::attach(conn, &mut tasks, chores, runtimes, Some(trace)) {
        tracing::warn!(?err, "{caller}: failed to attach status_reason summaries; ignoring");
    }
    attach_conflict_deferral(conn, &mut tasks, chores, caller);
    crate::file_count_allowance::attach(conn, &mut tasks, chores, caller);
    crate::work_provenance::attach(conn, &mut tasks, chores, caller);
    crate::github_dequeue_identity::attach_in_progress_ci_fix_revision_flag(conn, &mut tasks, chores, caller);
    super::auto_stop_notice::attach(conn, &mut tasks, chores, caller);
    super::ci_failure_classifications::attach(conn, &mut tasks, chores, caller);
    trace.record_plain(segment::ASSEMBLE, elapsed_ms(t));

    // Compute ai_reviewing for tasks held in Doing while a pr_review
    // execution is in flight. Surfaces the "Reviewing (AI)" badge on
    // the kanban card. Errors are non-fatal — log and continue with
    // the field defaulting to false. Single batched `IN (...)` query.
    trace.enter_stage(segment::DB_AI_REVIEWING);
    let t = Instant::now();
    if let Err(err) = attach_ai_reviewing_flag(conn, &mut tasks, chores) {
        tracing::warn!(?err, "{caller}: failed to attach ai_reviewing flag; ignoring");
    }
    trace.record_plain(segment::DB_AI_REVIEWING, elapsed_ms(t));

    // Resolve the single AI-review-state badge (reviewing / reviewed
    // with findings / reviewed all clear / review not required / no
    // badge) for every task and chore. Must run after the ai_reviewing
    // attach above (reads it) and after attach_revision_projections
    // above (reads revision_seq). Errors are non-fatal — log and leave
    // the field at its default (no badge). Resolved per PR owner, from
    // the review cache when the caller has one; the segment records the
    // cards resolved and the statements that took.
    trace.enter_stage(segment::DB_AI_REVIEW_STATE);
    let t = Instant::now();
    match attach_ai_review_state_with(conn, &mut tasks, chores, review_cache.map(|cache| (cache, product_id))) {
        Ok((stats, timings)) => record_ai_review_state(trace, elapsed_ms(t), stats, timings),
        Err(err) => {
            tracing::warn!(?err, "{caller}: failed to attach ai_review_state; ignoring");
            trace.record_plain(segment::DB_AI_REVIEW_STATE, elapsed_ms(t));
        }
    }

    // Attach the blocked-PR sweep's stored diagnosis before merge_blocking,
    // merge_popover, and attach_review_section so all three see
    // review_blocked_category and compose the diagnosis with owner-action and
    // merge-blocking state instead of overwriting them afterward.
    if let Err(err) = attach_review_blocked_reason(conn, &mut tasks, chores) {
        tracing::warn!(?err, "{caller}: failed to attach review_blocked_reason; ignoring");
    }

    // Runs after attach_ai_review_state_with so merge_blocking_state can
    // derive next_actor / merge_paused from live AI review and findings state.
    crate::merge_blocking::attach(conn, &mut tasks, chores, caller);
    // Compute ready_for_review for every Review-lane task that is
    // waiting on the operator and nothing else (no block, no
    // in-progress revision, CI green, no merge conflict). Must run
    // after attach_in_progress_revision_flag and merge_blocking::attach.
    attach_ready_for_review_flag(&mut tasks, chores);

    // review_section is classified from the projected status and queue state.
    crate::merge_conflict_merging::project(conn, &mut tasks, chores);
    crate::merge_popover::attach(conn, &mut tasks, chores, runtimes);
    // Resolve which labelled Review-column section each card is grouped
    // under. Reads ready_for_review, has_in_progress_revision and
    // ai_review_state, so it must run after all three attaches above.
    // merge_popover::attach must run first: the card summary reads merge_popover_status.
    attach_review_section(conn, &mut tasks, chores);
    if let Err(err) = attach_pr_updated_at(conn, &mut tasks, chores) {
        tracing::warn!(?err, "{caller}: failed to attach pr_updated_at; ignoring");
    }

    // Resolve has_attachments for every task/chore so the kanban card can
    // gate its screenshot-viewer affordance without a per-card query.
    // Errors are non-fatal — log and leave the field at its default
    // (affordance hidden). Single batched `IN (...)` query.
    trace.enter_stage(segment::DB_HAS_ATTACHMENTS);
    let t = Instant::now();
    let attachments = if matches!(scope, CardScope::WholeProduct) {
        attach_has_attachments_flag(conn, &mut tasks, chores)
    } else {
        revision_helpers::attach_has_attachments_flag_for_ids(conn, &mut tasks, chores)
    };
    if let Err(err) = attachments {
        tracing::warn!(?err, "{caller}: failed to attach has_attachments flag; ignoring");
    }
    trace.record_plain(segment::DB_HAS_ATTACHMENTS, elapsed_ms(t));

    // Resolve review-guide lifecycle/readable-version for every PR-bearing
    // task/chore so the Review-card guide affordance renders without a
    // per-card query. Errors are non-fatal — log and leave the fields at
    // their default (affordance hidden). Board-sized sets join series by
    // product; single-item chains keep a root-id list.
    trace.enter_stage(segment::DB_REVIEW_GUIDE_STATE);
    let t = Instant::now();
    if let Err(err) = attach_review_guide_state(conn, &mut tasks, chores) {
        tracing::warn!(?err, "{caller}: failed to attach review_guide_state; ignoring");
    }
    trace.record_plain(segment::DB_REVIEW_GUIDE_STATE, elapsed_ms(t));

    // Resolve the per-task doc-link state for every work item so a
    // card with `tasks.doc_*` set renders the Review-lane doc-link
    // icon — independent of `kind`. Design cards with a project also
    // overlay the parent project's `design_doc_*` state in the app.
    // Pass `|_| None` for the workspace lookup: cube is not consulted
    // in get_work_tree, and the app prefers the GitHub raw-content URL
    // for in-review docs on the PR head branch anyway. Errors per
    // task are non-fatal — log and leave the field None (affordance
    // hidden).
    //
    // Whole-product reads prefilter pointer-bearing rows; subset reads probe
    // each requested card. `resolved` counts pointer-bearing items (including
    // broken links), not all probed cards. `doc_pointer_queries` counts all
    // statements, including probes without pointers.
    trace.enter_stage(segment::DB_DOC_POINTERS);
    let t = Instant::now();
    let (resolved, doc_pointer_queries) = if matches!(scope, CardScope::WholeProduct) || tasks.len() + chores.len() > 1
    {
        attach_task_doc_link_states_for_groups(conn, &mut [&mut tasks[..], &mut chores[..]], caller, product_id)
    } else {
        let mut queries = 0;
        let mut resolved = 0;
        for task in tasks.iter_mut().chain(chores.iter_mut()) {
            attach_task_doc_link_state(conn, task, caller, &mut queries);
            resolved += usize::from(task.doc_link_state.is_some());
        }
        (resolved, queries)
    };
    trace.record_nplus1(segment::DB_DOC_POINTERS, elapsed_ms(t), resolved, doc_pointer_queries);
    tasks
}

/// The cards a runtime patch re-read.
#[derive(Debug, Default)]
pub struct WorkRuntimePatch {
    /// Each requested card still on the board, plus the other members of its
    /// revision chain, projected as the tree projects them.
    pub items: Vec<WorkRuntimePatchItem>,
    /// Requested ids that are not live cards of the product: deleted,
    /// archived, moved to another product, or not tasks at all. A consumer
    /// holding any of them must treat that as a structural change.
    pub absent: Vec<String>,
    pub(super) validity: HashMap<String, (bool, Option<i64>)>,
}

impl WorkDb {
    /// Re-read `item_ids` (and their revision-chain relatives) of
    /// `product_id` from one database snapshot, without loading the rest of
    /// the product. Cost is proportional to the chains named, not to the
    /// product.
    pub fn get_work_runtime_patch(&self, product_id: &str, item_ids: &[String]) -> Result<WorkRuntimePatch> {
        let mut connection = self.connect()?;
        // Same consistent-snapshot discipline as the tree.
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;

        let mut requested: Vec<&str> = Vec::new();
        let mut closure: BTreeSet<String> = BTreeSet::new();
        for id in item_ids {
            if requested.contains(&id.as_str()) {
                continue;
            }
            requested.push(id);
            // Only task ids have chains; anything else stays in the closure as
            // itself and falls out as absent when no board row matches.
            let root = chain_root(&conn, id)?;
            closure.extend(collect_chain_revision_ids(&conn, &root)?);
            closure.insert(root);
            closure.insert(id.clone());
        }

        read_cards(
            &conn,
            product_id,
            &closure,
            &requested,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
    }
}

pub(super) fn read_cards(
    conn: &Connection,
    product_id: &str,
    closure: &BTreeSet<String>,
    requested: &[&str],
    now: i64,
) -> Result<WorkRuntimePatch> {
    let select = format!(
        "SELECT {BOARD_TASK_COLUMNS} FROM tasks \
             WHERE product_id = ?1 AND id = ?2 AND ({BOARD_TASKS_LANE} OR {BOARD_CHORES_LANE}) AND {BOARD_LIVE}"
    );
    let mut tasks = Vec::new();
    let mut chores = Vec::new();
    {
        let mut stmt = conn.prepare(&select)?;
        for id in closure {
            let row = stmt
                .query_row(
                    params![product_id, id],
                    map_task_with_external_ref_parent_source_and_provenance,
                )
                .optional()?;
            match row {
                Some(task) if boss_board_projection::is_chore(&task) => chores.push(task),
                Some(task) => tasks.push(task),
                None => {}
            }
        }
    }

    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        super::finding_confirmation::refresh_scope_task_question(conn, task)?;
    }
    tasks.sort_by(boss_board_projection::task_order);
    chores.sort_by(boss_board_projection::chore_order);
    let mut queries = 0u64;
    let mut validity = HashMap::new();
    let mut computed = Vec::with_capacity(tasks.len() + chores.len());
    for task in tasks.iter().chain(chores.iter()) {
        let result = dispatch_helpers::compute_task_runtime(
            conn,
            &task.id,
            &mut queries,
            now,
            super::queued_wait::ReviewNaming::Deferred,
        )?;
        validity.insert(task.id.clone(), (result.cacheable, result.expires_at));
        computed.push(result.runtime);
    }
    super::queued_wait::annotate_unscheduled_many(
        conn,
        tasks.iter().chain(chores.iter()).zip(computed.iter_mut()),
        None,
    )?;
    let mut runtimes: HashMap<String, TaskRuntime> = computed
        .into_iter()
        .map(|runtime| (runtime.work_item_id.clone(), runtime))
        .collect();

    let mut trace = PopulationTrace::disabled();
    let runtime_index: HashMap<&str, &TaskRuntime> =
        runtimes.iter().map(|(id, runtime)| (id.as_str(), runtime)).collect();
    // A patch names a few chains; recomputing their owners is cheaper
    // than a cache pass, and keeps the patch a pure function of the
    // snapshot.
    let mut tasks = attach_board_derivations(
        conn,
        tasks,
        &mut chores,
        product_id,
        CardScope::Subset,
        "get_work_runtime_patch",
        &mut trace,
        None,
        &runtime_index,
    );
    // Same final step, over the same whole families, as the complete tree.
    super::navigator_projection::attach_navigator(conn, &mut tasks, &mut chores, &runtime_index)?;

    let present: HashSet<&str> = tasks.iter().chain(chores.iter()).map(|t| t.id.as_str()).collect();
    let absent = requested
        .iter()
        .filter(|id| !present.contains(*id))
        .map(|id| (*id).to_owned())
        .collect();

    let mut items = Vec::with_capacity(tasks.len() + chores.len());
    for (task, chore) in tasks
        .into_iter()
        .map(|task| (task, false))
        .chain(chores.into_iter().map(|task| (task, true)))
    {
        let runtime = runtimes
            .remove(&task.id)
            .expect("a runtime is read for every board row");
        let item = if chore {
            WorkItem::Chore(task)
        } else {
            WorkItem::Task(task)
        };
        items.push(WorkRuntimePatchItem { item, runtime });
    }
    Ok(WorkRuntimePatch {
        items,
        absent,
        validity,
    })
}
