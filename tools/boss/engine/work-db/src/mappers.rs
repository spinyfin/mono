use super::*;
use boss_protocol::{OperatorQuestion, OperatorQuestionRecord, OperatorQuestionStatus, OperatorQuestionView};

pub(crate) fn collect_rows<T>(
    rows: rusqlite::MappedRows<'_, impl FnMut(&Row<'_>) -> rusqlite::Result<T>>,
) -> Result<Vec<T>> {
    let mut values = Vec::new();
    for row in rows {
        values.push(row?);
    }
    Ok(values)
}

/// Parse a text column into `T`, surfacing a parse failure as a loud
/// `FromSqlConversionFailure` keyed to the source column index rather
/// than silently dropping the value. Used by the `map_*` row mappers for
/// enum/string columns whose value set is enforced in engine code, not by
/// SQL: an out-of-set value is data corruption that must fail the read.
pub(crate) fn parse_text_column<T>(col: usize, raw: &str) -> rusqlite::Result<T>
where
    T: std::str::FromStr,
    T::Err: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    raw.parse::<T>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            col,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        )
    })
}

/// Deserialize an optional JSON text column into `T`, falling back to
/// `T::default()` when the column is NULL or the JSON fails to parse.
/// Centralizes the `as_deref().and_then(from_str).unwrap_or_default()`
/// chain shared by the `map_*` mappers and a few ad-hoc row readers.
/// Note `serde_json::Value::default()` is `Value::Null`, so this covers
/// the `Value` call sites that previously wrote `unwrap_or(Value::Null)`.
pub(crate) fn deserialize_json_or_default<T: serde::de::DeserializeOwned + Default>(json: Option<&str>) -> T {
    json.and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default()
}

pub fn map_product(row: &Row<'_>) -> rusqlite::Result<Product> {
    let external_tracker_kind: Option<String> = row.get::<_, Option<String>>(10)?.filter(|s| !s.is_empty());
    let external_tracker_config: Option<serde_json::Value> = row
        .get::<_, Option<String>>(11)?
        .and_then(|s| serde_json::from_str(&s).ok());
    Ok(Product {
        id: row.get(0)?,
        name: row.get(1)?,
        slug: row.get(2)?,
        description: row.get(3)?,
        repo_remote_url: row.get(4)?,
        design_repo: row.get::<_, Option<String>>(12)?.filter(|s| !s.is_empty()),
        docs_repo: row.get::<_, Option<String>>(13)?.filter(|s| !s.is_empty()),
        worker_branch_prefix: row.get::<_, Option<String>>(14)?.filter(|s| !s.is_empty()),
        status: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        default_model: row.get::<_, Option<String>>(8)?.filter(|s| !s.is_empty()),
        dispatch_preamble: row.get::<_, Option<String>>(9)?.filter(|s| !s.is_empty()),
        external_tracker_kind,
        external_tracker_config,
        editorial_rules: row
            .get::<_, Option<String>>(15)?
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok()),
        default_driver: row.get::<_, Option<String>>(16)?.filter(|s| !s.is_empty()),
        merge_mechanism: row.get::<_, Option<String>>(17)?.filter(|s| !s.is_empty()),
        design_guidance: row.get::<_, Option<String>>(18)?.filter(|s| !s.is_empty()),
        last_status_actor: row.get::<_, Option<String>>(19)?.filter(|s| !s.is_empty()),
        status_basis: row.get::<_, Option<String>>(20)?.filter(|s| !s.is_empty()),
    })
}

/// The four parking columns (`parked_at`, `parked_by`, `parked_reason`,
/// `parked_via`), as `[at, by, reason, via]`. They are optional trailing
/// columns: a SELECT that carries them lists the four contiguously starting at
/// `parked_at`, wherever that falls, and one that does not reports "not
/// parked". Every SELECT feeding a surface that shows or filters on parking
/// (single-item show, the list verbs, the work tree) includes them.
fn parked_columns(row: &Row<'_>) -> rusqlite::Result<[Option<String>; 4]> {
    let Ok(first) = row.as_ref().column_index("parked_at") else {
        return Ok([None, None, None, None]);
    };
    let get = |offset: usize| {
        Ok::<_, rusqlite::Error>(row.get::<_, Option<String>>(first + offset)?.filter(|s| !s.is_empty()))
    };
    Ok([get(0)?, get(1)?, get(2)?, get(3)?])
}

/// The wake time of a dated park. Optional and read by name, like
/// [`parked_columns`].
fn parked_until_column(row: &Row<'_>) -> rusqlite::Result<Option<String>> {
    match row.as_ref().column_index("parked_until") {
        Ok(index) => row.get(index),
        Err(_) => Ok(None),
    }
}

pub(crate) fn map_project(row: &Row<'_>) -> rusqlite::Result<Project> {
    let status_raw: String = row.get(6)?;
    let [parked_at, parked_by, parked_reason, parked_via] = parked_columns(row)?;
    Ok(Project {
        id: row.get(0)?,
        product_id: row.get(1)?,
        name: row.get(2)?,
        slug: row.get(3)?,
        description: row.get(4)?,
        goal: row.get(5)?,
        status: parse_text_column(6, &status_raw)?,
        priority: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
        last_status_actor: row.get(10)?,
        design_doc_repo_remote_url: row.get(11)?,
        design_doc_branch: row.get(12)?,
        design_doc_path: row.get(13)?,
        short_id: row.get(14)?,
        status_basis: row.get(15)?,
        parked_at,
        parked_by,
        parked_reason,
        parked_via,
    })
}

/// Maps a `work_comments` row. Column order must match the SELECT used by
/// every comment query in `work/comments.rs`:
/// `id, artifact_kind, artifact_id, doc_version, anchor_json, body, author,
///  status, status_actor, last_resolved_with, plain_text_projection_version,
///  created_at, updated_at, dismissed_at, intent, intent_confidence,
///  intent_classified_at, intent_overridden_by, revise_task_id,
///  intent_classification_failed_at, intent_classification_error, reopened_at`.
/// A corrupt `anchor_json` degrades to an empty anchor (the comment still
/// lists; it simply orphans on the next resolve) rather than failing the
/// whole list query.
pub(crate) fn map_comment(row: &Row<'_>) -> rusqlite::Result<WorkComment> {
    let anchor_json: String = row.get(4)?;
    let anchor: CommentAnchor = serde_json::from_str(&anchor_json).unwrap_or_default();
    let guide_context = row
        .get::<_, Option<String>>(22)?
        .map(|json| {
            serde_json::from_str(&json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(22, rusqlite::types::Type::Text, Box::new(error))
            })
        })
        .transpose()?;
    Ok(WorkComment {
        guide_context,
        id: row.get(0)?,
        artifact_kind: row.get(1)?,
        artifact_id: row.get(2)?,
        doc_version: row.get(3)?,
        anchor,
        body: row.get(5)?,
        author: row.get(6)?,
        status: row.get(7)?,
        status_actor: row.get::<_, Option<String>>(8)?.filter(|s| !s.is_empty()),
        last_resolved_with: row.get::<_, Option<String>>(9)?.filter(|s| !s.is_empty()),
        plain_text_projection_version: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        dismissed_at: row.get::<_, Option<String>>(13)?.filter(|s| !s.is_empty()),
        intent: row.get::<_, Option<String>>(14)?.filter(|s| !s.is_empty()),
        intent_confidence: row.get(15)?,
        intent_classified_at: row.get::<_, Option<String>>(16)?.filter(|s| !s.is_empty()),
        intent_overridden_by: row.get::<_, Option<String>>(17)?.filter(|s| !s.is_empty()),
        revise_task_id: row.get::<_, Option<String>>(18)?.filter(|s| !s.is_empty()),
        intent_classification_failed_at: row.get::<_, Option<String>>(19)?.filter(|s| !s.is_empty()),
        intent_classification_error: row.get::<_, Option<String>>(20)?.filter(|s| !s.is_empty()),
        reopened_at: row.get::<_, Option<String>>(21)?.filter(|s| !s.is_empty()),
    })
}

sql_table_mapper! {
    /// Column list for every `answer_agent_runs` SELECT.
    pub(crate) const ANSWER_AGENT_RUN_COLUMNS columns;
    pub(crate) fn map_answer_agent_run -> AnswerAgentRun {
        id, comment_id, artifact_kind, artifact_id, doc_version, thread_turn, status, execution_id: nonempty,
        workspace_lease_id: nonempty, reply_body: nonempty, error_kind: nonempty, created_at, completed_at: nonempty,
        workspace_positioned,
    }
}

/// Maps a `comment_thread_entries` row. Column order must match the SELECT
/// in `work/comment_thread_entries.rs`:
/// `id, comment_id, entry_kind, author, body, revise_task_id,
///  answer_agent_run_id, created_at, proposed_edit`.
pub(crate) fn map_comment_thread_entry(row: &Row<'_>) -> rusqlite::Result<CommentThreadEntry> {
    Ok(CommentThreadEntry {
        id: row.get(0)?,
        comment_id: row.get(1)?,
        entry_kind: row.get(2)?,
        author: row.get(3)?,
        body: row.get(4)?,
        revise_task_id: row.get::<_, Option<String>>(5)?.filter(|s| !s.is_empty()),
        answer_agent_run_id: row.get::<_, Option<String>>(6)?.filter(|s| !s.is_empty()),
        created_at: row.get(7)?,
        proposed_edit: row
            .get::<_, Option<String>>(8)?
            .filter(|raw| !raw.is_empty())
            // A corrupt optional proposal must not hide the answer or the
            // rest of the thread. It cannot be approved without hydration.
            .and_then(|raw| serde_json::from_str::<boss_protocol::AnswerProposedEdit>(&raw).ok())
            .filter(|stored| crate::comment_thread_entries::validate_proposal(&stored.proposal).is_ok()),
    })
}

/// The columns every task SELECT starts with, in the order [`map_task`] reads
/// them by index, for a statement whose `FROM` names `tasks` without an alias.
/// A macro so `concat!` can extend it into a wider `const` list.
macro_rules! task_base_columns {
    () => {
        "id, product_id, project_id, kind, name, description, status, ordinal, pr_url, deleted_at, created_at, updated_at, autostart, last_status_actor, priority, created_via, blocked_reason, blocked_attempt_id, repo_remote_url, effort_level, model_override, ci_attempt_budget, ci_attempts_used, short_id, ci_required_state, review_required_state, ci_required_detail, review_required_detail, pr_state_polled_at, merge_queue_state, merge_queue_detail, driver, pr_mergeable_state, reasoning, review_cycle, last_reviewed_sha"
    };
}
pub(crate) use task_base_columns;

/// [`task_base_columns!`] for a `format!`ed statement.
pub(crate) const TASK_BASE_COLUMNS: &str = task_base_columns!();

/// Maps a task row whose SELECT starts with [`task_base_columns!`] and
/// includes the `operator_question` column; a SELECT that omits that one is an
/// error rather than a silent `None`. Every other column after the base list
/// is optional and read by name (see [`read_trailing_task_column`]), so one
/// mapper serves every task SELECT whatever it appends and in whatever order.
pub(crate) fn map_task(row: &Row<'_>) -> rusqlite::Result<Task> {
    let effort_raw: Option<String> = row.get(19)?;
    let effort_level = match effort_raw.as_deref() {
        None | Some("") => None,
        // The column is constrained in code, not by SQL. A row carrying an
        // out-of-set value is engine-side data corruption: surface it loudly
        // rather than silently dropping the level.
        Some(s) => Some(parse_text_column::<EffortLevel>(19, s)?),
    };
    let reasoning_raw: Option<String> = row.get(33)?;
    let reasoning = match reasoning_raw.as_deref() {
        // NULL / '' is the "never classified" state, not corruption: the
        // dispatcher resolves those rows through its legacy kind-floor /
        // effort-table path. See `boss_engine_effort::resolve_spawn_config`.
        None | Some("") => None,
        // Constrained in code, not by SQL — an out-of-set value is engine-side
        // corruption, so surface it rather than silently downgrading the row
        // to the legacy path (which would quietly change its model).
        Some(s) => Some(parse_text_column::<ReasoningMode>(33, s)?),
    };
    let kind_raw: String = row.get(3)?;
    let kind = parse_text_column::<TaskKind>(3, &kind_raw)?;
    let status_raw: String = row.get(6)?;
    let status = parse_text_column::<TaskStatus>(6, &status_raw)?;
    let blocked_reason: Option<String> = row.get(16)?;
    let board_folded_revision = kind == TaskKind::Revision
        && (matches!(status, TaskStatus::InReview | TaskStatus::Done)
            || (status == TaskStatus::Blocked
                && boss_engine_board_gesture::is_review_phase_blocked_reason(blocked_reason.as_deref())));
    let [parked_at, parked_by, parked_reason, parked_via] = parked_columns(row)?;
    let mut task = Task {
        id: row.get(0)?,
        operator_question: {
            let index = row.as_ref().column_index("operator_question")?;
            row.get::<_, Option<String>>(index)?
                .map(|json| {
                    crate::forwarded_question::parse(&json).map_err(|err| {
                        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(err))
                    })
                })
                .transpose()?
                .map(|mut view| {
                    if !view.provenance.as_ref().is_some_and(|p| p.forwarded_rewrite) {
                        crate::finding_confirmation::present_operator_question_view(&mut view);
                    }
                    view
                })
        },
        product_id: row.get(1)?,
        project_id: row.get(2)?,
        kind,
        name: row.get(4)?,
        description: row.get(5)?,
        status,
        ordinal: row.get(7)?,
        pr_url: row.get(8)?,
        deleted_at: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        autostart: row.get::<_, i64>(12)? != 0,
        // Not in the base SELECT: list projections report false. Dispatch
        // reads the persisted value through query_task's full column list, so
        // any future spawn path must not source a work item from a list query.
        design_reasoning_effort_xhigh: false,
        last_status_actor: row.get(13)?,
        priority: row.get(14)?,
        created_via: row.get(15)?,
        blocked_reason,
        blocked_attempt_id: row.get(17)?,
        // Not part of the base SELECT. This and every other field the
        // literal leaves empty with no "derived" note is filled below by
        // `read_trailing_task_column` when the caller's query appends the
        // column of the same name.
        blocked_detail: None,
        archived_by: None,
        archived_at: None,
        archived_reason: None,
        // Critical-priority provenance: `query_task`'s wide SELECT only.
        critical_set_by: None,
        critical_set_at: None,
        // Parking: optional trailing columns, read by name (see `parked_columns`).
        parked_at,
        parked_by,
        parked_reason,
        parked_via,
        parked_until: parked_until_column(row)?,
        repo_remote_url: row.get(18)?,
        effort_level,
        effort_matched_rule: None,
        effort_reasons: None,
        model_override: row.get::<_, Option<String>>(20)?.filter(|s| !s.is_empty()),
        reasoning,
        ci_attempt_budget: row.get(21)?,
        ci_attempts_used: row.get(22)?,
        short_id: row.get(23)?,
        // The multi-signal projection is built from the
        // `task_blocked_signals` side table by the engine's signal-
        // aggregation path (`merge-conflict-handling-in-review.md` §Q2),
        // which lands in a later phase. Until then the wire field is
        // always empty; consumers fall back to the scalar
        // `blocked_reason` / `blocked_attempt_id` cache above.
        blocked_signals: Vec::new(),
        ci_required_state: row.get::<_, Option<String>>(24)?.filter(|s| !s.is_empty()),
        review_required_state: row.get::<_, Option<String>>(25)?.filter(|s| !s.is_empty()),
        ci_required_detail: row.get::<_, Option<String>>(26)?.filter(|s| !s.is_empty()),
        review_required_detail: row.get::<_, Option<String>>(27)?.filter(|s| !s.is_empty()),
        pr_state_polled_at: row.get::<_, Option<String>>(28)?.filter(|s| !s.is_empty()),
        merge_queue_state: row.get::<_, Option<String>>(29)?.filter(|s| !s.is_empty()),
        merge_queue_detail: row.get::<_, Option<String>>(30)?.filter(|s| !s.is_empty()),
        merge_intent: crate::merge_intent::card_column(row)?,
        driver: row.get::<_, Option<String>>(31)?.filter(|s| !s.is_empty()),
        pr_mergeable_state: row.get::<_, Option<String>>(32)?.filter(|s| !s.is_empty()),
        // Derived from the conflict ledger during board assembly.
        conflict_resolution_deferred: false,
        // Derived from the audit ledger during board assembly.
        auto_stop_notice: None,
        external_ref: None,
        parent_task_id: None,
        completed_at: None,
        // Derived; never stored. Populated after mapping by
        // attach_revision_projections (get_work_tree and get_work_item).
        revision_seq: None,
        revision_parent_pr_url: None,
        // Derived; populated after mapping by attach_in_progress_revision_flag.
        has_in_progress_revision: false,
        merge_revision_work: None,
        in_revision_blocked_only: false,
        in_progress_revision_status: None,
        blocked_status_summary: None,
        has_in_progress_ci_fix_revision: false,
        // Derived; populated after mapping by attach_ci_continuation_state.
        ci_continuation: None,
        // Derived; populated after mapping by attach_has_attachments_flag.
        has_attachments: false,
        source_automation_id: None,
        // review_cycle/last_reviewed_sha are appended right after
        // `reasoning` (index 33) in the base SELECT, i.e. indices 34-35.
        review_cycle: row.get(34)?,
        last_reviewed_sha: row.get::<_, Option<String>>(35)?.filter(|s| !s.is_empty()),
        // Derived; populated after mapping by attach_ai_reviewing_flag.
        board_folded_revision,
        ai_reviewing: false,
        ai_review_stage: None,
        // Derived; populated after mapping by attach_ai_review_state.
        ai_review_state: None,
        ai_review_badge: None,
        ai_review_findings_revision_id: None,
        // Derived; populated after mapping by attach_ready_for_review_flag.
        ready_for_review: false,
        // Derived; populated after mapping by attach_review_section.
        review_section: None,
        // Derived; populated after mapping by attach_pr_updated_at.
        pr_updated_at: None,
        // Derived; the blocked-PR sweep's attach step from the
        // `pr_blocked_diagnoses` side table lands with #3242.
        review_blocked_reason: None,
        review_card_summary: None,
        review_blocked_category: None,
        // Derived; populated after mapping by ci_failure_classifications::attach.
        ci_failure_classifications: Vec::new(),
        ci_state: None,
        merge_blocking_state: None,
        merge_popover_status: None,
        file_count_allowance: None,
        design_plan_signoff: None,
        // Derived; populated after mapping by attach_navigator.
        navigator: None,
        // Resolved per-task doc-link state. Computed by
        // attach_task_doc_link_state from the task's `doc_*` columns on
        // every read path that returns a Task; None here because the
        // standard SELECT omits those columns.
        doc_link_state: None,
        // Derived; populated after mapping by attach_review_guide_state.
        review_guide_lifecycle: None,
        review_guide_readable_version_id: None,
        review_guide_selected_comparison_id: None,
        review_guide_stale_source: None,
        review_guide_error: None,
        review_guide_update_status: None,
        // Derived; populated after mapping by attach_review_guide_state.
        review_guide_eligible: None,
        review_guide_skip_reason: None,
        // Followup provenance.
        origin_task_short_id: None,
        origin_pr_number: None,
        // Dispatch-failure surface.
        dispatch_failed_reason: None,
        dispatch_failed_error: None,
        dispatch_failed_at: None,
        // Deferred (future-scope) classification. Like blocked_detail, this
        // is a trailing column absent from the base SELECT: `false` unless
        // the SELECT appends the `deferred` column (single-item show +
        // get_work_tree). Gating never reads it off the mapped struct —
        // `work_item_is_deferred` does a targeted read — so a `false` here
        // is display-only, never a dispatch decision.
        deferred: false,
        // Human-driven classification. Same trailing-column pattern as
        // deferred; `work_item_is_human_driven` does a targeted read for
        // dispatch/completion gates.
        human_driven: false,
        // Human close-out summary; trailing column on wide SELECTs only.
        completion_summary: None,
        // Free-form kanban tags. Not part of the bare base SELECT; the
        // surfaces that need them append the `tags` column.
        tags: Vec::new(),
        // Derived; populated after mapping by work_provenance::attach.
        provenance: None,
    };
    for index in 0..row.as_ref().column_count() {
        read_trailing_task_column(&mut task, row, index)?;
    }
    Ok(task)
}

/// Reads the column at `index` into the `Task` field of the same name when it
/// is one of the optional columns a task SELECT may append. The base columns,
/// the ones the literal in [`map_task`] already read by name (parking,
/// `operator_question`, `merge_intent`) and the external-ref columns after
/// `external_ref_kind` are left alone.
fn read_trailing_task_column(task: &mut Task, row: &Row<'_>, index: usize) -> rusqlite::Result<()> {
    let text = || Ok::<_, rusqlite::Error>(row.get::<_, Option<String>>(index)?.filter(|s| !s.is_empty()));
    let flag = || Ok::<_, rusqlite::Error>(row.get::<_, i64>(index)? != 0);
    match row.as_ref().column_name(index)? {
        "parent_task_id" => task.parent_task_id = text()?,
        "tags" => task.tags = decode_task_tags(row.get(index)?)?,
        "source_automation_id" => task.source_automation_id = text()?,
        "origin_task_short_id" => task.origin_task_short_id = row.get(index)?,
        "origin_pr_number" => task.origin_pr_number = row.get(index)?,
        "completed_at" => task.completed_at = text()?,
        "archived_by" => task.archived_by = text()?,
        "archived_at" => task.archived_at = text()?,
        "archived_reason" => task.archived_reason = text()?,
        "dispatch_failed_reason" => task.dispatch_failed_reason = text()?,
        "dispatch_failed_error" => task.dispatch_failed_error = text()?,
        "dispatch_failed_at" => task.dispatch_failed_at = text()?,
        "blocked_detail" => task.blocked_detail = text()?,
        "deferred" => task.deferred = flag()?,
        "human_driven" => task.human_driven = flag()?,
        "completion_summary" => task.completion_summary = text()?,
        "effort_matched_rule" => task.effort_matched_rule = text()?,
        "effort_reasons" => task.effort_reasons = text()?,
        "external_ref_kind" => populate_external_ref_from_row(task, row, index)?,
        "design_reasoning_effort_xhigh" => task.design_reasoning_effort_xhigh = flag()?,
        "critical_set_by" => task.critical_set_by = text()?,
        "critical_set_at" => task.critical_set_at = text()?,
        _ => {}
    }
    Ok(())
}

/// Decode the JSON array stored in `tasks.tags`. Empty/NULL/`[]` → empty
/// vec. Corrupt JSON is treated as a row-level conversion error rather
/// than silently dropped, matching other JSON text columns.
pub(crate) fn decode_task_tags(raw: Option<String>) -> rusqlite::Result<Vec<String>> {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    if raw == "[]" {
        return Ok(Vec::new());
    }
    serde_json::from_str(&raw)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into()))
}

/// Encode tags for storage in `tasks.tags`. Always a JSON array (never
/// NULL) so the column's NOT NULL DEFAULT stays honest.
pub(crate) fn encode_task_tags(tags: &[String]) -> String {
    serde_json::to_string(tags).unwrap_or_else(|_| "[]".to_owned())
}

/// Fill `Task.external_ref` from five consecutive SELECT columns starting
/// at `kind_idx` (`kind`, `canonical_id`, `raw`, `synced_at`, `unbound_at`).
fn populate_external_ref_from_row(task: &mut Task, row: &Row<'_>, kind_idx: usize) -> rusqlite::Result<()> {
    let kind: Option<String> = row.get(kind_idx)?;
    let canonical_id: Option<String> = row.get(kind_idx + 1)?;
    if let (Some(kind), Some(canonical_id)) = (kind, canonical_id) {
        let raw_json: Option<String> = row.get(kind_idx + 2)?;
        let raw: serde_json::Value = deserialize_json_or_default(raw_json.as_deref());
        let web_url = derive_external_ref_web_url(&kind, &canonical_id);
        task.external_ref = Some(WorkItemExternalRef {
            kind,
            canonical_id,
            raw,
            web_url,
            synced_at: row.get(kind_idx + 3)?,
            unbound_at: row.get(kind_idx + 4)?,
        });
    }
    Ok(())
}

/// Derives the canonical browser URL from an external-ref kind and
/// canonical_id at read time. For GitHub (`kind="github"`) the
/// canonical_id encodes `"owner/repo#number"`, which maps to
/// `https://github.com/owner/repo/issues/number`. Returns an empty
/// string for unknown trackers so callers can still surface the ref.
pub(crate) fn derive_external_ref_web_url(kind: &str, canonical_id: &str) -> String {
    if kind == "github"
        && let Some((repo, number)) = canonical_id.rsplit_once('#')
    {
        return format!("https://github.com/{repo}/issues/{number}");
    }
    String::new()
}

sql_table_mapper! {
    /// Column list [`map_execution`] reads, for a statement whose `FROM`
    /// names `work_executions` without an alias.
    pub(crate) const EXECUTION_BARE_COLUMNS columns;
    /// Column list [`map_execution`] reads, qualified with the `we` alias.
    pub(crate) const EXECUTION_COLUMNS columns "we.";
    /// Column list [`map_execution`] reads, qualified with the `e` alias.
    pub(crate) const EXECUTION_E_COLUMNS columns "e.";
    pub(crate) fn map_execution -> WorkExecution {
        id, work_item_id, kind: parsed, status: parsed, repo_remote_url, cube_repo_id, cube_lease_id,
        cube_workspace_id, workspace_path, priority, preferred_workspace_id, created_at, started_at, finished_at,
        pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft: flag,
        worker_branch_prefix: nonempty, transient_failure_count, allow_dirty: flag,
        branch_naming: (json_column_or_default), dispatch_wait_reason, dispatch_wait_since,
        driver_runtime_state: (json_column_if_valid), driver: nonempty, model: nonempty,
        effort_level: (parsed_column_if_set), pr_head_after, last_error: nonempty, superseded_by_pr: nonempty,
        host_id: nonempty, dispatch_wait_blocker_id: nonempty, created_via: nonempty, launch_failed: flag,
        force_launched: flag, operator_forced_admission: flag, progression_disposition: nonempty,
        completion_source: nonempty,
    } else {
        experiments: Default::default(),
        owning_task_id: None,
    }
}

/// A JSON text column, or `T::default()` when it is NULL or does not parse.
fn json_column_or_default<T: serde::de::DeserializeOwned + Default>(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    Ok(deserialize_json_or_default(
        row.get::<_, Option<String>>(index)?.as_deref(),
    ))
}

/// A JSON text column, or `None` when it is NULL or does not parse.
fn json_column_if_valid<T: serde::de::DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<T>> {
    Ok(row
        .get::<_, Option<String>>(index)?
        .and_then(|raw| serde_json::from_str(&raw).ok()))
}

/// A text column parsed into `T`; NULL and `''` are `None`, and a value that
/// does not parse fails the read.
fn parsed_column_if_set<T>(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<T>>
where
    T: std::str::FromStr,
    T::Err: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    row.get::<_, Option<String>>(index)?
        .filter(|raw| !raw.is_empty())
        .map(|raw| parse_text_column(index, &raw))
        .transpose()
}

sql_table_mapper! {
    /// `SELECT <every column [`map_run`] reads> FROM work_runs`.
    pub(crate) const SELECT_RUN from "work_runs";
    pub(crate) fn map_run -> WorkRun {
        id, execution_id, agent_id, status, error_text, result_summary, transcript_path, artifacts_path, created_at,
        started_at, finished_at, persona,
    }
}

pub(crate) fn map_attention_item(row: &Row<'_>) -> rusqlite::Result<WorkAttentionItem> {
    Ok(WorkAttentionItem {
        id: row.get(0)?,
        execution_id: row.get(1)?,
        work_item_id: row.get(2)?,
        kind: row.get(3)?,
        status: row.get(4)?,
        title: row.get(5)?,
        body_markdown: row.get(6)?,
        created_at: row.get(7)?,
        resolved_at: row.get(8)?,
        converted_task_id: row.get(9)?,
    })
}

pub(crate) fn map_effort_escalation(row: &Row<'_>) -> rusqlite::Result<boss_protocol::EffortEscalation> {
    let id: String = row.get(0)?;
    let product_id: String = row.get(1)?;
    let work_item_id: String = row.get(2)?;
    let original_level_str: String = row.get(3)?;
    let new_level_str: String = row.get(4)?;
    let markers_json: String = row.get(5)?;
    let rule_id: Option<String> = row.get(6)?;
    let created_at: String = row.get(7)?;
    // Both level columns and the markers JSON were validated at
    // insert time; on read we treat schema-level corruption as a
    // row-level error so an unexpected value doesn't silently
    // poison the audit.
    let original_level = parse_text_column::<boss_protocol::EffortLevel>(3, &original_level_str)?;
    let new_level = parse_text_column::<boss_protocol::EffortLevel>(4, &new_level_str)?;
    let markers: Vec<String> = serde_json::from_str(&markers_json)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, e.into()))?;
    Ok(boss_protocol::EffortEscalation {
        id,
        product_id,
        work_item_id,
        original_level,
        new_level,
        markers,
        rule_id,
        created_at,
    })
}

pub(crate) fn map_conflict_resolution(row: &Row<'_>) -> rusqlite::Result<ConflictResolution> {
    Ok(ConflictResolution {
        id: row.get(0)?,
        product_id: row.get(1)?,
        work_item_id: row.get(2)?,
        pr_url: row.get(3)?,
        pr_number: row.get(4)?,
        head_branch: row.get(5)?,
        base_branch: row.get(6)?,
        base_sha_at_trigger: row.get(7)?,
        head_sha_before: row.get(8)?,
        head_sha_after: row.get(9)?,
        status: row.get(10)?,
        failure_reason: row.get(11)?,
        cube_lease_id: row.get(12)?,
        cube_workspace_id: row.get(13)?,
        worker_id: row.get(14)?,
        conflict_diagnosis: row.get(15)?,
        created_at: row.get(16)?,
        started_at: row.get(17)?,
        finished_at: row.get(18)?,
        revision_task_id: row.get(19)?,
        event_source: row.get(20)?,
        conflict_class: row.get(21)?,
        resolved_by_rung: row.get(22)?,
        mechanical_rung_in_flight: row.get(23)?,
        mismatch_exit_barred: row.get::<_, i64>(24)? != 0,
        deferral_arm: row.get(25)?,
        deferral_end_reason: row.get(26)?,
        ladder_outcomes: parse_ladder_outcomes(row.get(27)?)?,
        ladder_reason: row.get(28)?,
    })
}

fn parse_ladder_outcomes(raw: Option<String>) -> rusqlite::Result<Option<Vec<boss_protocol::LadderDecision>>> {
    match raw {
        None => Ok(None),
        Some(s) if s.trim().is_empty() => Ok(None),
        Some(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|err| rusqlite::Error::FromSqlConversionFailure(27, rusqlite::types::Type::Text, Box::new(err))),
    }
}

/// Canonical `conflict_resolutions` column list, in the order every
/// mapper/query in this module expects. Centralised so the growing
/// telemetry tail (`event_source`, `conflict_class`, `resolved_by_rung`,
/// the deferral columns, the ladder columns) only needs updating in one place.
pub const CONFLICT_RESOLUTION_COLUMNS: &str =
    "id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch,
                base_sha_at_trigger, head_sha_before, head_sha_after, status, failure_reason,
                cube_lease_id, cube_workspace_id, worker_id, conflict_diagnosis,
                created_at, started_at, finished_at, revision_task_id,
                event_source, conflict_class, resolved_by_rung, mechanical_rung_in_flight,
                mismatch_exit_barred, deferral_arm, deferral_end_reason, ladder_outcomes, ladder_reason";

pub(crate) fn query_conflict_resolution(conn: &Connection, id: &str) -> Result<Option<ConflictResolution>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {CONFLICT_RESOLUTION_COLUMNS}
         FROM conflict_resolutions
         WHERE id = ?1",
    ))?;
    let row = stmt.query_row([id], map_conflict_resolution).optional()?;
    Ok(row)
}

/// Pre-insert payload for [`WorkDb::insert_conflict_resolution`].
/// Fields mirror the `conflict_resolutions` schema; everything the
/// engine knows at detection time is required, everything the engine
/// stamps post-spawn (`head_sha_after`, `cube_lease_id`, …) is
/// omitted.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ConflictResolutionInsertInput {
    pub product_id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub pr_number: i64,
    pub head_branch: String,
    pub base_branch: String,
    pub base_sha_at_trigger: Option<String>,
    pub head_sha_before: Option<String>,
}

/// Pre-insert payload for [`WorkDb::record_producer_side_conflict`] —
/// the Layer 0 telemetry surface for the producer-side blind spot
/// (`merge-conflict-reduction-and-fast-resolution-for-parallel-tasks.md`).
/// Supplied by a normal worker's `boss engine conflicts
/// record-producer` call after its own `cube workspace rebase`
/// reported `REBASED_WITH_CONFLICTS` and it resolved the conflict
/// inline. `product_id` / `work_item_id` / any existing `pr_url` are
/// resolved engine-side from `execution_id` — the worker doesn't need
/// to know them.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ProducerConflictInsertInput {
    pub execution_id: String,
    pub head_branch: String,
    pub base_branch: String,
    pub conflicted_files: Vec<String>,
    /// Set when `boss engine conflicts resolve-rebase` resolved the conflict
    /// with the deterministic resolvers: the resolver class for each
    /// conflicted file, by path. Empty when the worker resolved it by hand.
    #[builder(default)]
    pub deterministic_resolvers: std::collections::BTreeMap<String, String>,
    /// Submission identity recorded in the same transaction as the conflict
    /// row so a replay is keyed on the write, not on matching branch names.
    pub application_key: Option<String>,
    pub spoke_host_id: Option<String>,
}

/// Pre-insert payload for [`WorkDb::record_speculative_conflict_prediction`]
/// — the Layer 4 telemetry surface for a *predicted* conflict
/// (`merge-conflict-reduction-and-fast-resolution-for-parallel-tasks.md`).
/// Supplied by the merge poller's speculative-rebase sweep after a
/// throwaway, no-push `cube workspace rebase` against an in-review PR came
/// back conflicted. Unlike [`ConflictResolutionInsertInput`], this never
/// drives the parent task's `blocked` state or the escalation ladder — it
/// is a telemetry-only observation recorded early, before the PR would
/// otherwise reach `conflict_watch`.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct SpeculativeConflictInsertInput {
    pub product_id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub pr_number: i64,
    pub conflicted_files: Vec<String>,
}

/// Pre-insert payload for [`WorkDb::insert_ci_remediation`]. Mirrors
/// the `ci_remediations` schema for the engine-known fields at
/// detection time. `consumes_budget` is `1` for `attempt_kind='fix'`
/// and `0` for `'retrigger'` per design §Q3.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct CiRemediationInsertInput {
    pub product_id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub pr_number: i64,
    pub head_branch: String,
    pub head_sha_at_trigger: String,
    pub attempt_kind: String,
    pub consumes_budget: i64,
    /// JSON-encoded list of failing-check snapshots captured at
    /// trigger time. The engine writes this on detection; the worker
    /// reads it via the spawned prompt.
    pub failed_checks: String,
    /// `'pr_branch_ci'` for normal per-PR CI failures; `'merge_queue_rebounce'`
    /// when the PR was dequeued from GitHub's merge queue with
    /// `reason=FAILED_CHECKS`. See `CiRemediation.failure_kind` for semantics.
    pub failure_kind: String,
    /// For `'merge_queue_rebounce'`: the synthetic merge SHA (`beforeCommit.oid`)
    /// from the `RemovedFromMergeQueueEvent`. `None` for `'pr_branch_ci'`.
    pub before_commit_sha: Option<String>,
}

/// One row of `ci_inflight_observations`. The engine tracks the
/// first-observed-InFlight time per `(work_item_id, head_sha)` and
/// the most-recently-emitted alert bucket so the never-starts soft
/// alert (Phase 12 #39) doesn't churn on every probe.
#[derive(Debug, Clone)]
pub struct CiInFlightObservation {
    pub work_item_id: String,
    pub head_sha: String,
    /// Unix epoch seconds (decimal-string), the canonical timestamp
    /// shape across the boss DB.
    pub first_observed_at: String,
    /// `'none'`, `'warn'`, or `'alert'` — the highest bucket the
    /// engine has emitted for this `(work_item_id, head_sha)` pair.
    pub alert_level_emitted: String,
}

impl CiInFlightObservation {
    /// Parse the decimal-string `first_observed_at` into Unix epoch
    /// seconds. A malformed value (shouldn't happen — the engine
    /// always writes the canonical form) falls back to `0` so an
    /// elapsed-time check that hits a corrupt row still terminates.
    pub fn first_observed_at_secs(&self) -> i64 {
        self.first_observed_at.parse::<i64>().unwrap_or(0)
    }
}

sql_table_mapper! {
    /// `SELECT <every column [`map_ci_remediation`] reads> FROM ci_remediations`.
    pub(crate) const SELECT_CI_REMEDIATION from "ci_remediations";
    pub(crate) fn map_ci_remediation -> CiRemediation {
        id, product_id, work_item_id, pr_url, pr_number, head_branch, head_sha_at_trigger, head_sha_after,
        attempt_kind, consumes_budget, failed_checks, triage_class, log_excerpt, status, failure_reason,
        cube_lease_id, cube_workspace_id, worker_id, created_at, started_at, finished_at, failure_kind,
        before_commit_sha, revision_task_id, queue_base_sha, failure_detail,
    }
}

/// Map one `attention_groups` row into [`AttentionGroup`].
///
/// Column order must match the canonical SELECT used by all attention-group
/// queries:
/// `id(0), product_id(1), short_id(2), kind(3),
///  association_project_id(4), association_task_id(5),
///  source_kind(6), source_task_id(7), source_run_id(8),
///  source_doc_path(9), source_doc_repo_remote_url(10), source_doc_branch(11),
///  grouping_key(12), generation(13), state(14),
///  produced_artifact_kind(15), produced_artifact_ref(16),
///  created_at(17), actioned_at(18), dismissed_at(19), dismissed_reason(20)`.
pub(crate) fn map_attention_group(row: &Row<'_>) -> rusqlite::Result<AttentionGroup> {
    Ok(AttentionGroup {
        id: row.get(0)?,
        product_id: row.get(1)?,
        short_id: row.get(2)?,
        kind: row.get(3)?,
        association_project_id: row.get(4)?,
        association_task_id: row.get(5)?,
        source_kind: row.get(6)?,
        source_task_id: row.get(7)?,
        source_run_id: row.get(8)?,
        source_doc_path: row.get(9)?,
        source_doc_repo_remote_url: row.get(10)?,
        source_doc_branch: row.get(11)?,
        grouping_key: row.get(12)?,
        generation: row.get(13)?,
        state: row.get(14)?,
        produced_artifact_kind: row.get::<_, Option<String>>(15)?.filter(|s| !s.is_empty()),
        produced_artifact_ref: row.get::<_, Option<String>>(16)?.filter(|s| !s.is_empty()),
        created_at: row.get(17)?,
        actioned_at: row.get(18)?,
        dismissed_at: row.get(19)?,
        dismissed_reason: row.get::<_, Option<String>>(20)?.filter(|s| !s.is_empty()),
    })
}

/// Map one `attentions` row into [`Attention`].
///
/// Column order must match the canonical SELECT:
/// `id(0), group_id(1), ordinal(2), source_anchor(3),
///  answer_state(4), created_at(5), answered_at(6),
///  question_type(7), prompt_text(8), choice_options(9), answer(10),
///  proposed_name(11), proposed_description(12), proposed_effort(13),
///  proposed_work_kind(14), rationale(15), confidence_source(16),
///  score(17), linked_work_item_id(18), source_proposal_id(19)`.
pub(crate) fn map_attention(row: &Row<'_>) -> rusqlite::Result<Attention> {
    Ok(Attention {
        id: row.get(0)?,
        group_id: row.get(1)?,
        ordinal: row.get(2)?,
        source_anchor: row.get(3)?,
        answer_state: row.get(4)?,
        created_at: row.get(5)?,
        answered_at: row.get(6)?,
        question_type: row.get(7)?,
        prompt_text: row.get(8)?,
        choice_options: row.get(9)?,
        answer: row.get(10)?,
        proposed_name: row.get(11)?,
        proposed_description: row.get(12)?,
        proposed_effort: row.get::<_, Option<String>>(13)?.filter(|s| !s.is_empty()),
        proposed_work_kind: row.get(14)?,
        rationale: row.get(15)?,
        confidence_source: row.get(16)?,
        score: row.get(17)?,
        linked_work_item_id: row.get(18)?,
        source_proposal_id: row.get(19)?,
        answer_actor: row.get(20)?,
    })
}

pub(crate) fn query_ci_remediation(conn: &Connection, id: &str) -> Result<Option<CiRemediation>> {
    let mut stmt = conn.prepare(&format!("{SELECT_CI_REMEDIATION} WHERE id = ?1"))?;
    let row = stmt.query_row([id], map_ci_remediation).optional()?;
    Ok(row)
}

/// Shared transaction epilogue for the attempt-row mutators in
/// [`super::conflict_res`] and [`super::blocking`]. Every `set_*` /
/// `mark_*` method there runs one guarded `UPDATE` and then finishes
/// identically: if the UPDATE matched no rows it commits and returns
/// `Ok(None)` (the idempotent no-op / already-terminal case); otherwise
/// it re-reads the row via the per-table query fn, commits, and returns
/// it. Factoring the tail here keeps that sequence — and its
/// commit-on-both-paths semantics — in exactly one place across the ~14
/// call sites, differing only in the `query` passed
/// (`query_conflict_resolution` vs `query_ci_remediation`).
pub(crate) fn finish_attempt_update<T>(
    tx: rusqlite::Transaction<'_>,
    rows: usize,
    attempt_id: &str,
    query: impl FnOnce(&Connection, &str) -> Result<Option<T>>,
) -> Result<Option<T>> {
    if rows == 0 {
        tx.commit()?;
        return Ok(None);
    }
    let updated = query(&tx, attempt_id)?;
    tx.commit()?;
    Ok(updated)
}

/// Reconstruct an [`AutomationTrigger`] from the two DB columns
/// (`trigger_kind` discriminator + `trigger_config` JSON body).
///
/// The body does NOT contain the `"kind"` field — the discriminator is
/// stored separately for cheap index filtering. We inject it back before
/// deserialising.
pub(crate) fn automation_trigger_from_db(
    kind: &str,
    config_json: &str,
) -> anyhow::Result<boss_protocol::AutomationTrigger> {
    let mut config: serde_json::Map<String, serde_json::Value> = serde_json::from_str(config_json)
        .with_context(|| format!("failed to parse trigger_config JSON: {config_json}"))?;
    config.insert("kind".to_owned(), serde_json::Value::String(kind.to_owned()));
    let trigger = serde_json::from_value::<boss_protocol::AutomationTrigger>(serde_json::Value::Object(config))
        .with_context(|| format!("failed to deserialise AutomationTrigger with kind={kind}"))?;
    Ok(trigger)
}

/// Split an [`AutomationTrigger`] into `(trigger_kind, trigger_config_json)`
/// for DB storage. The `"kind"` field is removed from the config body so the
/// discriminator can be stored separately without duplication.
pub(crate) fn automation_trigger_to_db(trigger: &boss_protocol::AutomationTrigger) -> anyhow::Result<(String, String)> {
    let tagged = serde_json::to_value(trigger).context("failed to serialise AutomationTrigger")?;
    let mut map = match tagged {
        serde_json::Value::Object(m) => m,
        other => anyhow::bail!("unexpected AutomationTrigger JSON shape: {other}"),
    };
    let kind = map
        .remove("kind")
        .and_then(|v| v.as_str().map(|s| s.to_owned()))
        .context("AutomationTrigger serialised without 'kind' field")?;
    let config = serde_json::to_string(&map).context("failed to re-serialise trigger body")?;
    Ok((kind, config))
}

/// Map a row from the canonical `automations` SELECT column order:
/// 0  id, 1 short_id, 2 product_id, 3 name, 4 repo_remote_url,
/// 5  trigger_kind, 6 trigger_config, 7 standing_instruction,
/// 8  open_task_limit, 9 catch_up_window_secs, 10 enabled,
/// 11 created_via, 12 created_at, 13 updated_at,
/// 14 last_fired_at, 15 last_outcome, 16 next_due_at
pub(crate) fn map_automation(row: &Row<'_>) -> rusqlite::Result<boss_protocol::Automation> {
    let trigger_kind: String = row.get(5)?;
    let trigger_config: String = row.get(6)?;
    let trigger = automation_trigger_from_db(&trigger_kind, &trigger_config).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())),
        )
    })?;
    Ok(boss_protocol::Automation {
        id: row.get(0)?,
        short_id: row.get(1)?,
        product_id: row.get(2)?,
        name: row.get(3)?,
        repo_remote_url: row.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty()),
        trigger,
        standing_instruction: row.get(7)?,
        open_task_limit: row.get(8)?,
        catch_up_window_secs: row.get(9)?,
        enabled: row.get::<_, i64>(10)? != 0,
        created_via: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        last_fired_at: row.get::<_, Option<String>>(14)?.filter(|s| !s.is_empty()),
        last_outcome: row.get::<_, Option<String>>(15)?.filter(|s| !s.is_empty()),
        next_due_at: row.get::<_, Option<String>>(16)?.filter(|s| !s.is_empty()),
    })
}

/// Map a row from the canonical `automation_runs` SELECT column order:
/// 0 id, 1 automation_id, 2 scheduled_for, 3 started_at, 4 finished_at,
/// 5 triage_execution_id, 6 outcome, 7 produced_task_id, 8 detail,
/// 9 first_attempted_at
pub(crate) fn map_automation_run(row: &Row<'_>) -> rusqlite::Result<boss_protocol::AutomationRun> {
    Ok(boss_protocol::AutomationRun {
        id: row.get(0)?,
        automation_id: row.get(1)?,
        scheduled_for: row.get(2)?,
        started_at: row.get(3)?,
        finished_at: row.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty()),
        triage_execution_id: row.get::<_, Option<String>>(5)?.filter(|s| !s.is_empty()),
        outcome: row.get(6)?,
        produced_task_id: row.get::<_, Option<String>>(7)?.filter(|s| !s.is_empty()),
        detail: row.get::<_, Option<String>>(8)?.filter(|s| !s.is_empty()),
        first_attempted_at: row.get::<_, Option<String>>(9)?.filter(|s| !s.is_empty()),
        repeat_count: 1,
    })
}

pub(super) fn map_question(row: &Row<'_>) -> rusqlite::Result<OperatorQuestionRecord> {
    let json: String = row.get("question_json")?;
    let mut question: OperatorQuestion = serde_json::from_str(&json)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err)))?;
    crate::finding_confirmation::present_operator_question(&mut question);
    let answer: Option<String> = row.get("answer_json")?;
    let answer = answer
        .map(|json| serde_json::from_str(&json))
        .transpose()
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(err)))?;
    let status: String = row.get("status")?;
    let dismissal = row
        .get::<_, Option<String>>("dismissal_json")?
        .map(|json| serde_json::from_str::<boss_protocol::OperatorQuestionDismissal>(&json))
        .transpose()
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err)))?;
    let supersede_close = row
        .get::<_, Option<String>>("supersede_close_json")?
        .map(|json| serde_json::from_str::<boss_protocol::SupersedeCloseAuthorization>(&json))
        .transpose()
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err)))?;
    let ci_rerun_on_yes = row
        .get::<_, Option<String>>("ci_rerun_json")?
        .map(|json| serde_json::from_str::<boss_protocol::CiRerunOnYes>(&json))
        .transpose()
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err)))?;
    let mut record = OperatorQuestionRecord::builder()
        .question(
            OperatorQuestionView::builder()
                .id(row.get::<_, String>("id")?)
                .text(question.text)
                .answer_type(question.answer_type)
                .explanation(question.explanation)
                .asked_at(row.get::<_, String>("created_at")?)
                .execution_id(row.get::<_, Option<String>>("execution_id")?.unwrap_or_default())
                .maybe_run_summary(row.get::<_, Option<String>>("run_summary")?)
                .preparing(row.get::<_, i64>("preparing").unwrap_or(0) != 0)
                .build(),
        )
        .work_item_id(row.get::<_, String>("work_item_id")?)
        .status(match status.as_str() {
            _ if dismissal.is_some() => OperatorQuestionStatus::Dismissed,
            "pending_gatekeeper" => OperatorQuestionStatus::PendingGatekeeper,
            "open" => OperatorQuestionStatus::Open,
            "answered" => OperatorQuestionStatus::Answered,
            _ => OperatorQuestionStatus::Withdrawn,
        })
        .maybe_answer(answer)
        .maybe_answered_by(row.get::<_, Option<String>>("answered_by")?)
        .maybe_answered_at(row.get::<_, Option<String>>("answered_at")?)
        .maybe_withdrawn_reason(if dismissal.is_some() {
            None
        } else {
            row.get::<_, Option<String>>("withdrawn_reason")?
        })
        .maybe_dismissal(dismissal)
        .maybe_supersede_close(supersede_close)
        .maybe_gatekeeper_event_id(row.get::<_, Option<String>>("gatekeeper_event_id")?)
        .complete_item_on_yes(row.get::<_, i64>("complete_item_on_yes")? != 0)
        .maybe_ci_rerun_on_yes(ci_rerun_on_yes)
        .build();
    if let Some(json) = row.get::<_, Option<String>>("open_view_json")? {
        let mut projected = crate::forwarded_question::parse(&json)
            .map_err(|err| rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err)))?;
        if projected.provenance.as_ref().is_some_and(|p| p.forwarded_rewrite) {
            projected.preparing = record.question.preparing;
            record.question = projected;
        }
    }
    Ok(record)
}

/// The one select `map_question` reads: every `operator_questions` column
/// plus the declaring run's summary. Append a `WHERE` clause.
pub(super) const OPERATOR_QUESTION_RECORD_SELECT: &str = "SELECT *, \
     (SELECT view_json FROM open_operator_questions \
      WHERE json_extract(view_json, '$.id') = operator_questions.id \
        AND work_item_id = operator_questions.work_item_id) AS open_view_json, \
     (SELECT json_extract(payload_json, '$.summary') \
     FROM worker_proposals WHERE worker_proposals.id = operator_questions.proposal_id) AS run_summary, \
     EXISTS(SELECT 1 FROM finding_decision_explanations d WHERE d.question_id = operator_questions.id AND COALESCE(d.finished, 0) = 0) AS preparing \
     FROM operator_questions";

#[cfg(test)]
mod tests {
    use super::*;

    // A minimal local `FromStr` type used to drive both the Ok and Err
    // paths of `parse_text_column` without depending on any production
    // enum's parse rules. It accepts `"tag:<x>"` and rejects everything
    // else, so a single helper exercises both branches deterministically.
    #[derive(Debug, PartialEq)]
    struct Tag(String);

    #[derive(Debug)]
    struct TagParseError(String);

    impl std::fmt::Display for TagParseError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "not a tag: {}", self.0)
        }
    }

    impl std::error::Error for TagParseError {}

    impl std::str::FromStr for Tag {
        type Err = TagParseError;

        fn from_str(s: &str) -> Result<Self, Self::Err> {
            match s.strip_prefix("tag:") {
                Some(rest) if !rest.is_empty() => Ok(Tag(rest.to_owned())),
                _ => Err(TagParseError(s.to_owned())),
            }
        }
    }

    #[test]
    fn deserialize_json_or_default_returns_default_on_null() {
        // NULL column (None) yields T::default().
        let v: Vec<String> = deserialize_json_or_default(None);
        assert_eq!(v, Vec::<String>::new());
    }

    #[test]
    fn deserialize_json_or_default_returns_default_on_malformed_json() {
        // Undeserializable text falls back to T::default() rather than
        // surfacing a parse error.
        let v: Vec<String> = deserialize_json_or_default(Some("{ not valid json"));
        assert_eq!(v, Vec::<String>::new());

        // Well-formed JSON of the wrong shape (an object where a list is
        // expected) also falls through to the default.
        let v: Vec<String> = deserialize_json_or_default(Some(r#"{"a":1}"#));
        assert_eq!(v, Vec::<String>::new());
    }

    #[test]
    fn deserialize_json_or_default_parses_valid_json() {
        let v: Vec<String> = deserialize_json_or_default(Some(r#"["a","b"]"#));
        assert_eq!(v, vec!["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn deserialize_json_or_default_value_null_on_missing_or_invalid() {
        // The doc comment pins that `serde_json::Value::default()` is
        // `Value::Null`, so a `Value` call site degrades NULL / invalid
        // input to `Value::Null` (the behavior the old
        // `unwrap_or(Value::Null)` sites relied on).
        let null_from_none: serde_json::Value = deserialize_json_or_default(None);
        assert_eq!(null_from_none, serde_json::Value::Null);

        let null_from_invalid: serde_json::Value = deserialize_json_or_default(Some("{ not json"));
        assert_eq!(null_from_invalid, serde_json::Value::Null);

        // Valid JSON still parses through to the real value.
        let parsed: serde_json::Value = deserialize_json_or_default(Some(r#"{"k":42}"#));
        assert_eq!(parsed, serde_json::json!({"k": 42}));
    }

    #[test]
    fn parse_text_column_parses_valid_input() {
        let parsed: Tag = parse_text_column(3, "tag:alpha").unwrap();
        assert_eq!(parsed, Tag("alpha".to_owned()));
    }

    #[test]
    fn parse_text_column_surfaces_from_sql_conversion_failure() {
        let err = parse_text_column::<Tag>(7, "not-a-tag").unwrap_err();
        // The contract is that a parse failure becomes a
        // `FromSqlConversionFailure` keyed to the caller-supplied column
        // index and `Type::Text`. Assert those survive; the boxed source
        // error is an internal detail we don't pin.
        match err {
            rusqlite::Error::FromSqlConversionFailure(col, ty, _) => {
                assert_eq!(col, 7);
                assert_eq!(ty, rusqlite::types::Type::Text);
            }
            other => panic!("expected FromSqlConversionFailure, got {other:?}"),
        }
    }

    /// A chore whose every trailing task column holds a distinct value.
    fn chore_with_trailing_columns_set() -> (tempfile::TempDir, WorkDb, String) {
        use crate::test_support::{create_test_chore_manual, create_test_product, open_db};

        let (dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore_manual(&db, &product.id, "layouts");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET origin_task_short_id = 41, origin_pr_number = 42, completed_at = 'completed-at',
                    archived_by = 'archived-by', archived_at = 'archived-at', archived_reason = 'archived-reason',
                    dispatch_failed_reason = 'failed-reason', dispatch_failed_error = 'failed-error',
                    dispatch_failed_at = 'failed-at', blocked_detail = 'blocked-detail', deferred = 1,
                    tags = '[\"a\",\"b\"]', human_driven = 1, completion_summary = 'summary',
                    effort_matched_rule = 'rule', effort_reasons = 'reasons', external_ref_kind = 'github',
                    external_ref_canonical_id = 'acme/widgets#7', external_ref_raw = '{\"n\":7}',
                    external_ref_synced_at = 'synced-at', external_ref_unbound_at = 'unbound-at',
                    design_reasoning_effort_xhigh = 1, critical_set_by = 'critical-by',
                    critical_set_at = 'critical-at', parked_at = 'parked-at', parked_by = 'parked-by',
                    parked_reason = 'parked-reason', parked_via = 'parked-via', parked_until = 'parked-until'
                 WHERE id = ?1",
                [&chore.id],
            )
            .unwrap();
        (dir, db, chore.id)
    }

    fn read_task(db: &WorkDb, id: &str, columns: &str) -> rusqlite::Result<Task> {
        let conn = db.connect().unwrap();
        conn.query_row(&format!("SELECT {columns} FROM tasks WHERE id = ?1"), [id], map_task)
    }

    /// [`TASK_COLUMNS`] with the order of its trailing columns reversed.
    /// Columns the mapper reads as a run from the first one (`external_ref_*`,
    /// `parked_*`) stay together and in order.
    fn task_columns_with_trailing_order_reversed() -> String {
        let mut columns: Vec<&str> = TASK_COLUMNS.split(", ").collect();
        let mut runs: Vec<Vec<&str>> = Vec::new();
        for column in columns.split_off(TASK_BASE_COLUMNS.split(", ").count()) {
            let run = ["external_ref_", "parked_"]
                .into_iter()
                .find(|run| column.starts_with(run));
            match runs.last_mut() {
                Some(last) if run.is_some_and(|run| last[0].starts_with(run)) => last.push(column),
                _ => runs.push(vec![column]),
            }
        }
        columns.extend(runs.into_iter().rev().flatten());
        columns.join(", ")
    }

    #[test]
    fn task_mapper_reads_trailing_columns_wherever_the_select_puts_them() {
        let (_dir, db, id) = chore_with_trailing_columns_set();

        let task = read_task(&db, &id, TASK_COLUMNS).unwrap();
        assert_eq!(task.tags, ["a", "b"]);
        assert_eq!(task.origin_pr_number, Some(42));
        assert_eq!(task.archived_reason.as_deref(), Some("archived-reason"));
        assert_eq!(task.dispatch_failed_error.as_deref(), Some("failed-error"));
        assert_eq!(task.critical_set_at.as_deref(), Some("critical-at"));
        assert_eq!(task.parked_until.as_deref(), Some("parked-until"));
        assert!(task.deferred && task.human_driven && task.design_reasoning_effort_xhigh);
        let external_ref = task.external_ref.as_ref().expect("external ref is read");
        assert_eq!(external_ref.canonical_id, "acme/widgets#7");
        assert_eq!(external_ref.unbound_at.as_deref(), Some("unbound-at"));

        let reordered = task_columns_with_trailing_order_reversed();
        assert_ne!(reordered, TASK_COLUMNS);
        assert_eq!(
            format!("{:?}", read_task(&db, &id, &reordered).unwrap()),
            format!("{task:?}")
        );

        // The board's list puts the external ref first and omits the archive
        // and critical-priority columns; what it does select reads the same.
        let board = read_task(&db, &id, crate::board_patch::BOARD_TASK_COLUMNS).unwrap();
        assert_eq!(format!("{:?}", board.external_ref), format!("{:?}", task.external_ref));
        assert_eq!(board.tags, task.tags);
        assert_eq!(board.completed_at, task.completed_at);
        assert_eq!(board.blocked_detail, task.blocked_detail);
        assert_eq!(board.effort_reasons, task.effort_reasons);
        assert_eq!(board.parked_via, task.parked_via);
        assert_eq!(board.archived_reason, None);
        assert_eq!(board.critical_set_by, None);
    }

    #[test]
    fn task_mapper_leaves_columns_the_select_omits_empty() {
        let (_dir, db, id) = chore_with_trailing_columns_set();

        let task = read_task(&db, &id, &format!("{TASK_BASE_COLUMNS}, NULL AS operator_question")).unwrap();
        assert_eq!(task.name, "layouts");
        assert!(task.tags.is_empty());
        assert!(task.external_ref.is_none());
        assert_eq!(task.completed_at, None);
        assert_eq!(task.parked_at, None);
        assert!(!task.deferred);

        // `operator_question` is the one trailing column every task read must select.
        let missing = read_task(&db, &id, TASK_BASE_COLUMNS).unwrap_err();
        assert!(matches!(missing, rusqlite::Error::InvalidColumnName(_)), "{missing:?}");
    }

    /// `ci_remediations` appended `revision_task_id` before `queue_base_sha`,
    /// and all four trailing columns are nullable text, so a swapped read
    /// would compile: check each lands in its own field.
    #[test]
    fn ci_remediation_mapper_reads_each_trailing_column_into_its_own_field() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, product.id.clone(), "Fix CI");
        let input = CiRemediationInsertInput::builder()
            .product_id(product.id)
            .work_item_id(chore.id.clone())
            .pr_url("https://github.com/acme/widgets/pull/7")
            .pr_number(7)
            .head_branch("fix")
            .head_sha_at_trigger("head-at-trigger")
            .attempt_kind("fix")
            .consumes_budget(1)
            .failed_checks("[]")
            .failure_kind("merge_queue_rebounce")
            .before_commit_sha("before-commit")
            .build();
        let attempt = db
            .insert_ci_remediation_with_queue_base(input, Some("queue-base"))
            .unwrap()
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE ci_remediations SET revision_task_id = ?2, failure_detail = 'detail' WHERE id = ?1",
            params![attempt.id, chore.id],
        )
        .unwrap();

        let read = query_ci_remediation(&conn, &attempt.id).unwrap().unwrap();
        assert_eq!(read.failure_kind.as_deref(), Some("merge_queue_rebounce"));
        assert_eq!(read.before_commit_sha.as_deref(), Some("before-commit"));
        assert_eq!(read.revision_task_id.as_deref(), Some(chore.id.as_str()));
        assert_eq!(read.queue_base_sha.as_deref(), Some("queue-base"));
        assert_eq!(read.failure_detail.as_deref(), Some("detail"));
    }
}
