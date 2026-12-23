use super::*;

/// Extension trait that collapses the pervasive
/// `query_<entity>(conn, id)?.with_context(|| format!("unknown {entity}: {id}"))?`
/// idiom into `query_<entity>(conn, id).require("<entity>", id)?`.
///
/// The `query_*` row helpers in this module return `Result<Option<T>>`
/// — `Ok(None)` means "row not found", `Err` means the query itself
/// failed. `require` turns the `None` case into the canonical
/// `unknown {entity}: {id}` error while propagating any underlying
/// query error verbatim, so the produced messages stay identical to
/// the inline form it replaces.
pub trait RequireRow<T> {
    fn require(self, entity: &str, id: &str) -> Result<T>;
}

impl<T> RequireRow<T> for Result<Option<T>> {
    fn require(self, entity: &str, id: &str) -> Result<T> {
        self?.with_context(|| format!("unknown {entity}: {id}"))
    }
}

/// Run a `SELECT EXISTS(SELECT 1 FROM ...)` probe and return whether any
/// row matched. Collapses the `query_row(... |row| row.get::<_, i64>(0))
/// != 0` boilerplate that the `ensure_*_exists` bail-checks and the
/// `unique_*_slug` uniqueness loops in this module would otherwise repeat
/// at every site. `sql` must be a single `SELECT EXISTS(...)` expression
/// yielding one `i64` column.
pub(crate) fn row_exists(conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Result<bool> {
    let mut stmt = conn.prepare_cached(sql)?;
    let exists: i64 = stmt.query_row(params, |row| row.get(0))?;
    Ok(exists != 0)
}

/// `ids` as the single JSON array parameter a statement reads back with
/// `json_each`, so a set of any size binds to one fixed statement text and
/// the statement is driven from the ids rather than from a table walk.
pub(crate) fn id_array<S: AsRef<str>>(ids: &[S]) -> String {
    let ids: Vec<&str> = ids.iter().map(AsRef::as_ref).collect();
    serde_json::to_string(&ids).expect("a list of strings always serializes")
}

/// Resolve the worker branch-name prefix for a new execution from its
/// owning product's `worker_branch_prefix`. Returns `None` (→ engine
/// default `boss/`) when the product carries no override. The stored
/// value is already canonicalised (trailing `/`) at product write
/// time, so it is returned verbatim.
pub(crate) fn resolve_execution_worker_branch_prefix(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    let product_id = product_id_for_work_item(conn, work_item_id)?;
    let prefix: Option<String> = conn
        .query_row(
            "SELECT worker_branch_prefix FROM products WHERE id = ?1",
            [&product_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .filter(|s: &String| !s.is_empty());
    Ok(prefix)
}

/// Resolve the [`BranchNaming`] strategy for a new execution by reading
/// the owning product's `editorial_rules` JSON blob. Falls back to
/// [`BranchNaming::default`] (`BossExecPrefix`) when the product has no
/// rules configured or the JSON does not contain a `branch_naming` key.
/// The resolved value is snapshotted onto the execution row at spawn so
/// it remains stable even if the product rule changes later.
pub(crate) fn resolve_execution_branch_naming(conn: &Connection, work_item_id: &str) -> Result<BranchNaming> {
    let product_id = product_id_for_work_item(conn, work_item_id)?;
    let rules_json: Option<String> = conn
        .query_row(
            "SELECT editorial_rules FROM products WHERE id = ?1",
            [&product_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let naming = rules_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<EditorialRules>(s).ok())
        .map(|r| r.branch_naming)
        .unwrap_or_default();
    Ok(naming)
}

pub fn query_product(conn: &Connection, id: &str) -> Result<Option<Product>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, name, slug, description, repo_remote_url, status, created_at, updated_at, default_model, dispatch_preamble, external_tracker_kind, external_tracker_config, design_repo, docs_repo, worker_branch_prefix, editorial_rules, default_driver, merge_mechanism, design_guidance, last_status_actor, status_basis
         FROM products
         WHERE id = ?1",
    )?;
    stmt.query_row([id], map_product).optional().map_err(Into::into)
}

pub fn query_project(conn: &Connection, id: &str) -> Result<Option<Project>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, product_id, name, slug, description, goal, status, priority, created_at, updated_at, last_status_actor,
                design_doc_repo_remote_url, design_doc_branch, design_doc_path, short_id, status_basis, parked_at, parked_by, parked_reason, parked_via
         FROM projects
         WHERE id = ?1",
    )?;
    stmt.query_row([id], map_project).optional().map_err(Into::into)
}

/// Column list `map_task_with_parent_provenance_and_archived_reason` reads,
/// for a statement whose `FROM` names `tasks` without an alias.
pub(crate) const TASK_COLUMNS: &str = "id, product_id, project_id, kind, name, description, status, ordinal, pr_url, deleted_at, created_at, updated_at, autostart, last_status_actor, priority, created_via, blocked_reason, blocked_attempt_id, repo_remote_url, effort_level, model_override, ci_attempt_budget, ci_attempts_used, short_id, ci_required_state, review_required_state, ci_required_detail, review_required_detail, pr_state_polled_at, merge_queue_state, merge_queue_detail, driver, pr_mergeable_state, reasoning, review_cycle, last_reviewed_sha, parent_task_id, origin_task_short_id, origin_pr_number, completed_at, archived_by, archived_at, archived_reason, dispatch_failed_reason, dispatch_failed_error, dispatch_failed_at, blocked_detail, deferred, tags, human_driven, completion_summary, effort_matched_rule, effort_reasons, external_ref_kind, external_ref_canonical_id, external_ref_raw, external_ref_synced_at, external_ref_unbound_at, source_automation_id, design_reasoning_effort_xhigh, critical_set_by, critical_set_at, parked_at, parked_by, parked_reason, parked_via, parked_until, (SELECT view_json FROM open_operator_questions WHERE work_item_id = tasks.id) AS operator_question, (SELECT view_json FROM card_merge_intents WHERE work_item_id = tasks.id) AS merge_intent";

pub fn query_task(conn: &Connection, id: &str) -> Result<Option<Task>> {
    static SQL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1"));
    let mut stmt = conn.prepare_cached(&SQL)?;
    stmt.query_row([id], map_task_with_parent_provenance_and_archived_reason)
        .optional()
        .map_err(Into::into)
}

/// [`query_task`] for every id in `ids`, read with one statement. Ids with no
/// row are absent from the result; the order is unspecified.
pub(crate) fn query_tasks<S: AsRef<str>>(conn: &Connection, ids: &[S]) -> Result<Vec<Task>> {
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id IN (SELECT value FROM json_each(?1))")
    });
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(&SQL)?;
    let rows = stmt.query_map([id_array(ids)], map_task_with_parent_provenance_and_archived_reason)?;
    collect_rows(rows)
}

pub(crate) fn query_execution(conn: &Connection, id: &str) -> Result<Option<WorkExecution>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                created_at, started_at, finished_at,
                pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count,
                allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state,
                driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition, completion_source
         FROM work_executions
         WHERE id = ?1",
    )?;
    stmt.query_row([id], map_execution).optional().map_err(Into::into)
}

pub(crate) fn query_run(conn: &Connection, id: &str) -> Result<Option<WorkRun>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, execution_id, agent_id, status, error_text, result_summary, transcript_path,
                artifacts_path, created_at, started_at, finished_at, persona
         FROM work_runs
         WHERE id = ?1",
    )?;
    stmt.query_row([id], map_run).optional().map_err(Into::into)
}

pub(crate) fn query_attention_item(conn: &Connection, id: &str) -> Result<Option<WorkAttentionItem>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, execution_id, work_item_id, kind, status, title, body_markdown, created_at, resolved_at, converted_task_id
         FROM work_attention_items
         WHERE id = ?1",
    )?;
    stmt.query_row([id], map_attention_item).optional().map_err(Into::into)
}

/// The rows of `product_id` that `reconcile_tasks` can act on.
///
/// Finished and in-review rows, and `todo` rows held by autostart, never pass
/// `task_accepts_execution`, so they neither mint an execution nor count as a
/// project's first incomplete task. They are most of a mature board, and this
/// runs under the write lock on every structural edit, so the product and
/// status index keeps them, and other products' cards, unread. Every other
/// refusal stays with that function.
pub(crate) fn list_reconcilable_tasks_for_product(conn: &Connection, product_id: &str) -> Result<Vec<Task>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, product_id, project_id, kind, name, description, status, ordinal, pr_url, deleted_at, created_at, updated_at, autostart, last_status_actor, priority, created_via, blocked_reason, blocked_attempt_id, repo_remote_url, effort_level, model_override, ci_attempt_budget, ci_attempts_used, short_id, ci_required_state, review_required_state, ci_required_detail, review_required_detail, pr_state_polled_at, merge_queue_state, merge_queue_detail, driver, pr_mergeable_state, reasoning, review_cycle, last_reviewed_sha, parked_at, parked_by, parked_reason, parked_via, parked_until, (SELECT view_json FROM open_operator_questions WHERE work_item_id = tasks.id) AS operator_question
         FROM tasks INDEXED BY tasks_product_status_idx
         WHERE status IN ({}) AND deleted_at IS NULL AND product_id = ?1
           AND (status <> 'todo' OR autostart <> 0)
         ORDER BY project_id ASC, ordinal ASC, created_at ASC, id ASC",
        crate::exec_status_helpers::statuses_accepting_execution_sql()
    ))?;
    let rows = stmt.query_map([product_id], map_task)?;
    collect_rows(rows)
}

pub(crate) fn ensure_product_exists(conn: &Connection, product_id: &str) -> Result<()> {
    if !row_exists(
        conn,
        "SELECT EXISTS(SELECT 1 FROM products WHERE id = ?1)",
        &[&product_id],
    )? {
        bail!("unknown product: {product_id}");
    }
    Ok(())
}

pub(crate) fn ensure_project_exists(conn: &Connection, project_id: &str) -> Result<()> {
    if !row_exists(
        conn,
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
        &[&project_id],
    )? {
        bail!("unknown project: {project_id}");
    }
    Ok(())
}

pub(crate) fn ensure_project_belongs_to_product(conn: &Connection, project_id: &str, product_id: &str) -> Result<()> {
    if !row_exists(
        conn,
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1 AND product_id = ?2)",
        &[&project_id, &product_id],
    )? {
        bail!("project {project_id} does not belong to product {product_id}");
    }
    Ok(())
}

pub(crate) fn parse_epoch_opt(raw: Option<&str>) -> Option<i64> {
    raw.and_then(|value| value.trim().parse::<i64>().ok())
}

pub(crate) fn read_metadata_epoch(conn: &Connection, key: &str) -> Result<Option<i64>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", params![key], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(parse_epoch_opt(raw.as_deref()))
}
