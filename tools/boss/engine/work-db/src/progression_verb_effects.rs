//! The eight progression verb effects (design 2.4). Each one checks scope and its
//! own preconditions, then the fingerprint rule and the bounds, then routes
//! through the existing engine path the design names for it:
//!
//! | verb | engine path |
//! | --- | --- |
//! | `revise` | `assert_parent_revisable_and_insert_as_actor`, the path `create_revision` runs |
//! | `precursor` | `insert_chore_in_tx_as_actor` plus `add_dependency_edge_in_tx` |
//! | `depend` / `undepend` | `add_dependency_edge_in_tx` / `delete_edge` plus the dependency unblock |
//! | `redispatch` | explicit start, a revision for a blocked PR owner, stalled CI-fix revision restart (or refusal when none exists) for an `in_review` `S6_ci_failure` item, or review restart for other `in_review` items |
//! | `clear-signal` | the merge poller's retire writes (`clear_blocked_*_in_tx`) |
//! | `archive-revision` | `archive_revision_task_as_actor` plus the dependent cascade |
//! | `unblock` | the `blocked -> todo` (or `in_review`, when the item already owns a bound PR or is a completed revision) move |
//!
//! Every write is made as `progression`, so the row's `last_status_actor` and the
//! ledger read as the agent's decision and the dependency cascade treats a
//! progression block the way it treats a human's.

use super::*;
use crate::chain_helpers::{ARCHIVE_MECHANISM_PROGRESSION, ArchiveProvenance, archive_revision_task_as_actor};
use boss_protocol::LAST_STATUS_ACTOR_PROGRESSION as PROGRESSION;

/// `Task::name` is a card title; keep the derived one short.
const DERIVED_NAME_CHARS: usize = 60;

fn truncated(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    match line.char_indices().nth(DERIVED_NAME_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_owned(),
    }
}

/// Stamp the row a verb created as the progression agent's own. The insert
/// helpers record the actor in the status ledger but leave `last_status_actor` at
/// its column default, so the stamp is written here.
pub(super) fn stamp_progression_actor(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE tasks SET last_status_actor = ?2 WHERE id = ?1",
        params![id, PROGRESSION],
    )?;
    Ok(())
}

// ── revise ───────────────────────────────────────────────────────────────────

/// The open progression revision on the PR the chain rooted at `root` owns.
/// Revisions are always parented on their chain root. An `in_review` revision
/// has delivered and no longer blocks a new attempt, unless its implementation
/// has been restarted. The PR may need another fix before it can merge.
///
/// Match the task stamp or the originating execution: a progression restart of
/// a CI-fix or conflict-fix revision keeps `ci-fix:` / `merge-conflict:` on
/// the task and records `progression:%` on the first execution.
pub(super) fn open_progression_revision(conn: &Connection, root: &str) -> Result<Option<String>> {
    let writer = live_chain_writer_sql("t");
    Ok(conn
        .query_row(
            &format!(
                "SELECT id FROM tasks t
             WHERE kind = 'revision' AND parent_task_id = ?1
               AND (t.created_via LIKE 'progression:%'
                    OR COALESCE((SELECT e.created_via FROM work_executions e
                                  WHERE e.work_item_id = t.id
                                  ORDER BY e.created_at ASC, e.id ASC LIMIT 1), '') LIKE 'progression:%')
               AND deleted_at IS NULL AND status NOT IN ('done', 'archived')
               AND (status <> 'in_review' OR {writer})
             ORDER BY created_at, id LIMIT 1"
            ),
            [root],
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn revise(
    conn: &Connection,
    pending: &mut PendingEvents,
    ctx: &VerbContext,
    payload: &ReviseProposalPayload,
    pr_checker: &dyn PrStateChecker,
) -> VerbResult<Applied> {
    let verb = ProposalKind::Revise;
    ctx.scope(conn, &ctx.item.id)?;
    ctx.refuse_repeat(conn, verb, "")?;
    ctx.refuse_over_budget(conn)?;
    let root = chain_root(conn, &ctx.item.id)?;
    if let Some(revision) = open_progression_revision(conn, &root)? {
        return Err(ProgressionVerbRefusal::OpenProgressionRevision { revision }.into());
    }
    let input = CreateRevisionInput::builder()
        .parent_task_id(ctx.item.id.clone())
        .description(payload.brief.clone())
        .name(format!("Unstick: {}", truncated(&ctx.item.name)))
        .created_via(ctx.created_via.clone())
        // Classified by its own shape, like the other engine-minted revisions:
        // an unstick revision is a bounded fix, not investigation work, so it
        // must not inherit `investigation` (and the Fable tier) from the
        // chain root.
        .reasoning(ReasoningMode::Standard)
        // The one-open-revision rule and the budget above are the duplicate guard.
        .force_duplicate(true)
        .build();
    // The create-time gate checks the chain root's PR is open: a closed or
    // merged PR is refused before anything is written, and the chain-tail gate
    // holds the new revision `blocked` while another writer is live on the PR.
    let revision = match assert_parent_revisable_and_insert_as_actor(pending, conn, input, pr_checker, PROGRESSION) {
        Err(error) if error.downcast_ref::<RevisionGateError>().is_some() => {
            return Err(ProgressionVerbRefusal::PrNotOpen {
                detail: error.to_string(),
            }
            .into());
        }
        other => via_engine_path(verb, other)?,
    };
    stamp_progression_actor(conn, &revision.id)?;
    Ok(Applied {
        subject: String::new(),
        result_ref: Some(revision.id),
        signal_retirement: None,
        accounting_item: None,
    })
}

// ── precursor ────────────────────────────────────────────────────────────────

/// The open progression-created precursor the item waits on: a non-revision task
/// stamped `progression:%` that is the item's prerequisite and not yet finished.
fn open_progression_precursor(conn: &Connection, item: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT t.id FROM work_item_dependencies d
             JOIN tasks t ON t.id = d.prerequisite_id
             WHERE d.dependent_id = ?1 AND d.relation = 'blocks'
               AND t.kind <> 'revision' AND t.created_via LIKE 'progression:%'
               AND t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived')
             ORDER BY t.created_at, t.id LIMIT 1",
            [item],
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn precursor(
    conn: &Connection,
    pending: &mut PendingEvents,
    ctx: &VerbContext,
    payload: &PrecursorProposalPayload,
) -> VerbResult<Applied> {
    let verb = ProposalKind::Precursor;
    ctx.scope(conn, &ctx.item.id)?;
    ctx.refuse_live_work(conn, verb)?;
    ctx.refuse_repeat(conn, verb, "")?;
    ctx.refuse_over_budget(conn)?;
    if let Some(precursor) = open_progression_precursor(conn, &ctx.item.id)? {
        return Err(ProgressionVerbRefusal::OpenProgressionPrecursor { precursor }.into());
    }
    // A chore in the item's product, born `todo` with autostart on at the default
    // priority. It is deliberately not placed in the item's project: it is work on
    // another part of the tree, and project sequencing would order it behind the
    // item that now waits on it.
    let input = CreateChoreInput::builder()
        .product_id(ctx.item.product_id.clone())
        .name(payload.name.clone())
        .description(payload.brief.clone())
        .maybe_repo_remote_url(ctx.item.repo_remote_url.clone())
        .created_via(ctx.created_via.clone())
        .force_duplicate(true)
        .build();
    let chore = via_engine_path(verb, insert_chore_in_tx_as_actor(conn, input, PROGRESSION))?;
    stamp_progression_actor(conn, &chore.id)?;
    // The edge makes the item `blocked: dependency` behind the chore; the
    // dependency cascade releases it when the chore is satisfied.
    via_engine_path(
        verb,
        crate::dep_helpers::add_dependency_edge_in_tx_as_actor(
            pending,
            conn,
            &ctx.item.id,
            &chore.id,
            RELATION_BLOCKS,
            &now_string(),
            PROGRESSION,
        ),
    )?;
    stage_task_board_change(pending, conn, &chore.id)?;
    Ok(Applied {
        subject: String::new(),
        result_ref: Some(chore.id),
        signal_retirement: None,
        accounting_item: None,
    })
}

// ── depend / undepend ────────────────────────────────────────────────────────

pub(super) fn depend(
    conn: &Connection,
    pending: &mut PendingEvents,
    ctx: &VerbContext,
    payload: &DependProposalPayload,
) -> VerbResult<Applied> {
    let verb = ProposalKind::Depend;
    let on = via_engine_path(verb, resolve_target(conn, &payload.on))?;
    ctx.scope(conn, &ctx.item.id)?;
    ctx.scope(conn, &on)?;
    if on == ctx.item.id {
        return Err(ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message: "an item cannot depend on itself".into(),
        }
        .into());
    }
    ctx.refuse_live_work(conn, verb)?;
    ctx.refuse_repeat(conn, verb, &on)?;
    via_engine_path(
        verb,
        crate::dep_helpers::add_dependency_edge_in_tx_as_actor(
            pending,
            conn,
            &ctx.item.id,
            &on,
            RELATION_BLOCKS,
            &now_string(),
            PROGRESSION,
        ),
    )?;
    Ok(Applied {
        result_ref: Some(on.clone()),
        subject: on,
        signal_retirement: None,
        accounting_item: None,
    })
}

/// Whether the prerequisite `on` is one `undepend` may drop: finished, missing,
/// or a dead hidden revision whose parent PR is green. Anything else is a
/// prerequisite the item is still legitimately waiting on.
fn undependable(conn: &Connection, on: &str) -> Result<std::result::Result<(), String>> {
    let status = deps::lookup_work_item_status(conn, on)?;
    let Some(status) = status else {
        return Ok(Ok(())); // a missing prerequisite row gates forever
    };
    if matches!(status.as_str(), "done" | "archived") {
        return Ok(Ok(()));
    }
    let Some(task) = query_task(conn, on)? else {
        return Ok(Err(format!(
            "{on} is `{status}`, a live prerequisite the item is still waiting on"
        )));
    };
    if task.deleted_at.is_some() {
        return Ok(Ok(()));
    }
    if task.kind != TaskKind::Revision {
        return Ok(Err(format!(
            "{on} is `{status}` and unfinished; the item is still waiting on it"
        )));
    }
    if let Some((execution, execution_status)) = live_or_pending_execution(conn, on)? {
        return Ok(Err(format!(
            "{on} is a revision with live or pending work ({execution}, `{execution_status}`)"
        )));
    }
    let root = get_chain_root_task(conn, on)?;
    if root.as_ref().and_then(|root| root.ci_required_state.as_deref()) != Some("success") {
        return Ok(Err(format!(
            "{on} is a revision whose parent PR is not green, so it may still be doing needed work"
        )));
    }
    Ok(Ok(()))
}

pub(super) fn undepend(
    conn: &Connection,
    pending: &mut PendingEvents,
    ctx: &VerbContext,
    payload: &UndependProposalPayload,
) -> VerbResult<Applied> {
    let verb = ProposalKind::Undepend;
    let on = via_engine_path(verb, resolve_target(conn, &payload.on))?;
    ctx.scope(conn, &ctx.item.id)?;
    ctx.scope(conn, &on)?;
    let precondition = |message: String| -> VerbError {
        ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message,
        }
        .into()
    };
    if deps::query_edge(conn, &ctx.item.id, &on, RELATION_BLOCKS)?.is_none() {
        return Err(precondition(format!("{} does not depend on {on}", ctx.item.id)));
    }
    ctx.refuse_live_work(conn, verb)?;
    if let Err(message) = undependable(conn, &on)? {
        return Err(precondition(message));
    }
    ctx.refuse_repeat(conn, verb, &on)?;
    deps::delete_edge(conn, &ctx.item.id, &on, RELATION_BLOCKS)?;
    // The engine-owned dependency block lifts once nothing gates the item; a
    // progression or human block of another reason is left alone.
    crate::dep_helpers::maybe_engine_unblock_dependent_as_actor(
        pending,
        conn,
        &ctx.item.id,
        &now_string(),
        PROGRESSION,
    )?;
    stage_task_board_change(pending, conn, &ctx.item.id)?;
    Ok(Applied {
        result_ref: Some(on.clone()),
        subject: on,
        signal_retirement: None,
        accounting_item: None,
    })
}

// ── redispatch ───────────────────────────────────────────────────────────────

/// The redispatch bound (design 2.5): at most one progression `redispatch` per
/// `(item, stuck kind)` until work on the item or its restart revision completes.
/// A changed fingerprint, a failed run, a new terminal execution id, a changed
/// PR head, and a park or un-park all leave the bound standing; only a completed
/// work run *after* the redispatch's execution resets it. Returns the run that
/// spent the bound.
pub(crate) fn redispatch_bound(conn: &Connection, item: &str, stuck_kind: &str) -> Result<Option<String>> {
    let latest: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT execution_id, created_at, result_ref FROM progression_actions
             WHERE work_item_id = ?1 AND verb = 'redispatch' AND stuck_kind = ?2
             ORDER BY rowid DESC LIMIT 1",
            params![item, stuck_kind],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((prior_execution, acted_at, minted)) = latest else {
        return Ok(None);
    };
    // The reset is a completed run created at or after the execution the action
    // minted (its `created_at`, then its id as the tie-break); an action whose
    // execution was pruned falls back to the action's own time. A completed
    // `pr_review` resets only a review redispatch; otherwise a clean review on
    // a PR stuck in `S6_ci_failure` would reset the bound and permit a
    // review-only retry loop.
    let anchor: Option<(String, String, String)> = match &minted {
        Some(id) => conn
            .query_row(
                "SELECT created_at, id, kind FROM work_executions WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?,
        None => None,
    };
    let (since, anchor_id, minted_is_review) = match anchor {
        Some((created_at, id, kind)) => (created_at, id, kind == ExecutionKind::PrReview.as_str()),
        None => (acted_at, String::new(), stuck_kind == "S16_review_churn"),
    };
    let reset: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_executions x
                       WHERE (x.work_item_id = ?1 OR x.id = ?3)
                         AND x.kind <> 'progression'
                         AND (?4 OR x.kind <> 'pr_review')
                         AND x.status = 'completed'
                         AND (CAST(x.created_at AS INTEGER) > CAST(?2 AS INTEGER)
                              OR (CAST(x.created_at AS INTEGER) = CAST(?2 AS INTEGER) AND x.id >= ?3)))",
        params![item, since, anchor_id, minted_is_review],
        |row| row.get(0),
    )?;
    Ok((!reset).then_some(prior_execution))
}

fn append_progression_note(
    conn: &Connection,
    target: &Task,
    execution_id: &str,
    addendum: &str,
    verb: ProposalKind,
) -> VerbResult<()> {
    let description = format!(
        "{}\n\n## Progression note ({execution_id})\n\n{}\n",
        target.description,
        addendum.trim()
    );
    via_engine_path(
        verb,
        crate::description_guard::validate_description_update(&target.description, &description, false),
    )?;
    conn.execute(
        "UPDATE tasks SET description = ?2, updated_at = ?3 WHERE id = ?1",
        params![target.id, description, now_string()],
    )?;
    Ok(())
}

struct RestartOpts<'a> {
    created_via: &'a str,
    stuck_kind: Option<&'a str>,
    brief_addendum: Option<(&'a str, &'a str)>,
}

fn stalled_linked_revision(conn: &Connection, revision_task_id: Option<&str>) -> Result<Option<Task>> {
    let Some(rev_id) = revision_task_id else {
        return Ok(None);
    };
    Ok(query_task(conn, rev_id)?.filter(|rev| {
        rev.kind == TaskKind::Revision
            && rev.deleted_at.is_none()
            && !rev.status.is_terminal()
            && rev.status != TaskStatus::InReview
    }))
}

fn latest_failed_ci_remediation(conn: &Connection, work_item_id: &str) -> Result<Option<CiRemediation>> {
    let id: Option<String> = conn
        .query_row(
            "SELECT id FROM ci_remediations
              WHERE work_item_id = ?1 AND status = 'failed'
              ORDER BY created_at DESC, id DESC
              LIMIT 1",
            [work_item_id],
            |row| row.get(0),
        )
        .optional()?;
    match id {
        Some(id) => crate::mappers::query_ci_remediation(conn, &id),
        None => Ok(None),
    }
}

fn latest_failed_conflict_resolution(conn: &Connection, work_item_id: &str) -> Result<Option<ConflictResolution>> {
    let id: Option<String> = conn
        .query_row(
            "SELECT id FROM conflict_resolutions
              WHERE work_item_id = ?1
                AND status = 'failed'
                AND failure_reason LIKE ?2 || '%'
                AND event_source NOT IN ('speculative_predicted', ?3)
              ORDER BY created_at DESC, id DESC
              LIMIT 1",
            params![
                work_item_id,
                crate::remediation_state::CONFLICT_AGENT_REVISION_FAILED_PREFIX,
                crate::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE,
            ],
            |row| row.get(0),
        )
        .optional()?;
    match id {
        Some(id) => crate::mappers::query_conflict_resolution(conn, &id),
        None => Ok(None),
    }
}

fn restart_in_review_ci_remediation_revision(
    conn: &Connection,
    pending: &mut PendingEvents,
    item: &Task,
    opts: &RestartOpts<'_>,
    pr_checker: &dyn PrStateChecker,
    verb: ProposalKind,
) -> VerbResult<WorkExecution> {
    let attempts = crate::blocking::active_ci_remediations_in_tx(conn, &item.id)?;
    let mut candidate = None;
    for attempt in &attempts {
        if let Some(revision) = stalled_linked_revision(conn, attempt.revision_task_id.as_deref())? {
            candidate = Some((attempt, revision));
            break;
        }
    }
    let failed = if candidate.is_none() {
        latest_failed_ci_remediation(conn, &item.id)?
    } else {
        None
    };
    let Some((attempt, revision)) = (if let Some(found) = candidate {
        Some(found)
    } else if let Some(attempt) = failed.as_ref() {
        stalled_linked_revision(conn, attempt.revision_task_id.as_deref())?.map(|revision| (attempt, revision))
    } else {
        None
    }) else {
        let message = if let Some(newest) = attempts.first() {
            format!(
                "{} has active CI remediation {} with no stalled CI-fix revision to restart; \
                 restarting PR review will not reconcile CI failure",
                item.id, newest.id
            )
        } else {
            format!(
                "{} is in review with failing CI and no stalled CI-fix revision to restart; \
                 restarting PR review will not reconcile CI failure",
                item.id
            )
        };
        return Err(ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message,
        }
        .into());
    };
    refuse_restart_holds(conn, &revision, verb)?;
    if work_item_is_human_driven(conn, &revision.id)? || parking::unpark_first_refusal(conn, &revision.id)?.is_some() {
        return Err(ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message: format!("CI-fix revision {} is human-driven or parked", revision.id),
        }
        .into());
    }
    let pr_url = item
        .pr_url
        .as_deref()
        .filter(|url| !url.is_empty())
        .unwrap_or(attempt.pr_url.as_str());
    if pr_url.is_empty() {
        return Err(ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message: format!("{} has no open PR for CI remediation {}", item.id, attempt.id),
        }
        .into());
    }
    match via_engine_path(verb, pr_checker.check(pr_url))? {
        PrOpenState::Open => {}
        PrOpenState::ClosedUnmerged => {
            return Err(ProgressionVerbRefusal::PrNotOpen {
                detail: format!("PR {pr_url} is closed (not merged)"),
            }
            .into());
        }
        PrOpenState::Merged => {
            return Err(ProgressionVerbRefusal::PrNotOpen {
                detail: format!("PR {pr_url} is already merged"),
            }
            .into());
        }
    }
    if let Some((execution_id, addendum)) = opts.brief_addendum {
        append_progression_note(conn, &revision, execution_id, addendum, verb)?;
    }
    let execution = via_engine_path(
        verb,
        crate::dispatch_helpers::request_execution_in_tx_with_pr_checker(
            pending,
            conn,
            RequestExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .explicit_start(true)
                .build(),
            |_| true,
            PROGRESSION,
            pr_checker,
        ),
    )?;
    stamp_progression_actor(conn, &revision.id)?;
    stage_task_board_change(pending, conn, &revision.id)?;
    Ok(execution)
}

enum RestartRemediationBinding {
    Conflict(String),
    Ci(String),
}

fn prepare_remediation_restart_binding(
    conn: &Connection,
    item: &Task,
    opts: &RestartOpts<'_>,
) -> Result<Option<(String, RestartRemediationBinding)>> {
    let latest_rev_prefix: Option<String> = conn
        .query_row(
            "SELECT created_via FROM tasks
              WHERE parent_task_id = ?1
                AND kind = 'revision'
              ORDER BY created_at DESC, id DESC
              LIMIT 1",
            [&item.id],
            |row| row.get(0),
        )
        .optional()?;
    let is_conflict = item.blocked_reason.as_deref() == Some("merge_conflict")
        || opts.stuck_kind == Some("S5_merge_conflict")
        || (item
            .pr_mergeable_state
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("conflicting"))
            && latest_rev_prefix
                .as_deref()
                .is_some_and(|cv| cv.starts_with(boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX)));
    let is_ci = !is_conflict
        && (matches!(
            item.blocked_reason.as_deref(),
            Some("ci_failure" | "ci_failure_exhausted")
        ) || opts.stuck_kind == Some("S6_ci_failure")
            || (item.ci_required_state.as_deref() == Some("fail")
                && latest_rev_prefix
                    .as_deref()
                    .is_some_and(|cv| cv.starts_with(boss_protocol::CREATED_VIA_CI_FIX_PREFIX))));
    let Some(pr_url) = item.pr_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let pr_head_sha: Option<String> = conn
        .query_row(
            "SELECT NULLIF(TRIM(pr_head_sha), '') FROM tasks WHERE id = ?1",
            [&item.id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let now = now_string();

    if is_conflict {
        let mut stmt = conn.prepare(&format!(
            "SELECT {}
               FROM conflict_resolutions
              WHERE work_item_id = ?1
                AND status IN ('pending', 'running')
                AND event_source NOT IN ('speculative_predicted', ?2)
              ORDER BY created_at DESC, id DESC",
            crate::mappers::CONFLICT_RESOLUTION_COLUMNS
        ))?;
        let active: Vec<ConflictResolution> = stmt
            .query_map(
                params![item.id, crate::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE],
                crate::mappers::map_conflict_resolution,
            )?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        let mut reusable_id = None;
        for row in active {
            match row.revision_task_id.as_deref() {
                None => {
                    reusable_id = Some(row.id);
                    break;
                }
                Some(rev_id) => {
                    crate::remediation_state::finalize_remediation_attempts_for_revision_end_in_tx(
                        conn,
                        rev_id,
                        "superseded_by_progression_restart",
                        false,
                    )?;
                }
            }
        }
        let attempt_id = match reusable_id {
            Some(id) => id,
            None => {
                let latest = crate::conflict_stop::latest_actionable_conflict_resolution_on(conn, &item.id)?;
                let pr_number = latest.as_ref().map(|r| r.pr_number).unwrap_or(0);
                let head_branch = latest
                    .as_ref()
                    .map(|r| r.head_branch.clone())
                    .unwrap_or_else(|| "head".to_owned());
                let base_branch = latest
                    .as_ref()
                    .map(|r| r.base_branch.clone())
                    .unwrap_or_else(|| "main".to_owned());
                let observed_base_sha: Option<String> = match latest.as_ref() {
                    Some(r) => conn.query_row(
                        "SELECT COALESCE(observed_base_sha, base_sha_at_trigger)
                           FROM conflict_resolutions
                          WHERE id = ?1",
                        [&r.id],
                        |row| row.get(0),
                    )?,
                    None => None,
                };
                let head_sha_before = pr_head_sha.or_else(|| latest.and_then(|r| r.head_sha_before));
                let id = next_id("crz");
                conn.execute(
                    "INSERT INTO conflict_resolutions
                        (id, product_id, work_item_id, pr_url, pr_number,
                         head_branch, base_branch, base_sha_at_trigger, observed_base_sha,
                         head_sha_before, status, created_at, event_source)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, 'pending', ?10, 'review_watch')",
                    params![
                        id,
                        item.product_id,
                        item.id,
                        pr_url,
                        pr_number,
                        head_branch,
                        base_branch,
                        observed_base_sha,
                        head_sha_before,
                        now,
                    ],
                )?;
                id
            }
        };
        return Ok(Some((
            format!("{}{attempt_id}", boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX),
            RestartRemediationBinding::Conflict(attempt_id),
        )));
    }

    if is_ci {
        let active = crate::blocking::active_ci_remediations_in_tx(conn, &item.id)?;
        let mut reusable_id = None;
        for row in active {
            match row.revision_task_id.as_deref() {
                None => {
                    reusable_id = Some(row.id);
                    break;
                }
                Some(rev_id) => {
                    crate::remediation_state::finalize_remediation_attempts_for_revision_end_in_tx(
                        conn,
                        rev_id,
                        "superseded_by_progression_restart",
                        false,
                    )?;
                }
            }
        }
        let attempt_id = match reusable_id {
            Some(id) => id,
            None => {
                let latest: Option<(i64, String, String, Option<String>)> = conn
                    .query_row(
                        "SELECT pr_number, head_branch, head_sha_at_trigger, failure_kind
                           FROM ci_remediations
                          WHERE work_item_id = ?1
                          ORDER BY created_at DESC, id DESC
                          LIMIT 1",
                        [&item.id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?;
                let pr_number = latest.as_ref().map(|r| r.0).unwrap_or(0);
                let head_branch = latest.as_ref().map(|r| r.1.clone()).unwrap_or_default();
                let head_sha_at_trigger = pr_head_sha
                    .or_else(|| latest.as_ref().map(|r| r.2.clone()))
                    .unwrap_or_else(|| "progression-restart".to_owned());
                let failure_kind = latest.and_then(|r| r.3).unwrap_or_else(|| "pr_branch_ci".to_owned());
                let failed_checks = item.ci_required_detail.as_deref().unwrap_or("[]");
                let id = next_id("cir");
                let failure_check = format!("progression-restart:{id}");
                conn.execute(
                    "INSERT INTO ci_remediations
                        (id, product_id, work_item_id, pr_url, pr_number,
                         head_branch, head_sha_at_trigger, attempt_kind,
                         consumes_budget, failed_checks, status, created_at,
                         failure_kind, failure_check, failure_detail, human_granted)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'fix', 0, ?8, 'pending', ?9, ?10, ?11,
                             '{\"ok\":false,\"reason\":\"progression_restart\"}', 0)",
                    params![
                        id,
                        item.product_id,
                        item.id,
                        pr_url,
                        pr_number,
                        head_branch,
                        head_sha_at_trigger,
                        failed_checks,
                        now,
                        failure_kind,
                        failure_check,
                    ],
                )?;
                id
            }
        };
        return Ok(Some((
            format!("{}{attempt_id}", boss_protocol::CREATED_VIA_CI_FIX_PREFIX),
            RestartRemediationBinding::Ci(attempt_id),
        )));
    }

    Ok(None)
}

fn restart_in_review_conflict_remediation_revision(
    conn: &Connection,
    pending: &mut PendingEvents,
    item: &Task,
    opts: &RestartOpts<'_>,
    pr_checker: &dyn PrStateChecker,
    verb: ProposalKind,
) -> VerbResult<Option<WorkExecution>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {}
           FROM conflict_resolutions
          WHERE work_item_id = ?1
            AND status IN ('pending', 'running')
            AND event_source NOT IN ('speculative_predicted', ?2)
          ORDER BY created_at DESC, id DESC",
        crate::mappers::CONFLICT_RESOLUTION_COLUMNS
    ))?;
    let attempts: Vec<ConflictResolution> = stmt
        .query_map(
            params![item.id, crate::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE],
            crate::mappers::map_conflict_resolution,
        )?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    let mut candidate = None;
    for attempt in &attempts {
        if let Some(revision) = stalled_linked_revision(conn, attempt.revision_task_id.as_deref())? {
            candidate = Some((attempt, revision));
            break;
        }
    }
    let failed = if candidate.is_none() {
        latest_failed_conflict_resolution(conn, &item.id)?
    } else {
        None
    };
    let Some((attempt, revision)) = (if let Some(found) = candidate {
        Some(found)
    } else if let Some(attempt) = failed.as_ref() {
        stalled_linked_revision(conn, attempt.revision_task_id.as_deref())?.map(|revision| (attempt, revision))
    } else {
        None
    }) else {
        return Ok(None);
    };
    refuse_restart_holds(conn, &revision, verb)?;
    if work_item_is_human_driven(conn, &revision.id)? || parking::unpark_first_refusal(conn, &revision.id)?.is_some() {
        return Err(ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message: format!("conflict-fix revision {} is human-driven or parked", revision.id),
        }
        .into());
    }
    let pr_url = item
        .pr_url
        .as_deref()
        .filter(|url| !url.is_empty())
        .unwrap_or(attempt.pr_url.as_str());
    if pr_url.is_empty() {
        return Err(ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message: format!("{} has no open PR for conflict resolution {}", item.id, attempt.id),
        }
        .into());
    }
    match via_engine_path(verb, pr_checker.check(pr_url))? {
        PrOpenState::Open => {}
        PrOpenState::ClosedUnmerged => {
            return Err(ProgressionVerbRefusal::PrNotOpen {
                detail: format!("PR {pr_url} is closed (not merged)"),
            }
            .into());
        }
        PrOpenState::Merged => {
            return Err(ProgressionVerbRefusal::PrNotOpen {
                detail: format!("PR {pr_url} is already merged"),
            }
            .into());
        }
    }
    if let Some((execution_id, addendum)) = opts.brief_addendum {
        append_progression_note(conn, &revision, execution_id, addendum, verb)?;
    }
    let execution = via_engine_path(
        verb,
        crate::dispatch_helpers::request_execution_in_tx_with_pr_checker(
            pending,
            conn,
            RequestExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .explicit_start(true)
                .build(),
            |_| true,
            PROGRESSION,
            pr_checker,
        ),
    )?;
    stamp_progression_actor(conn, &revision.id)?;
    stage_task_board_change(pending, conn, &revision.id)?;
    Ok(Some(execution))
}

pub(super) fn redispatch(
    conn: &Connection,
    pending: &mut PendingEvents,
    ctx: &VerbContext,
    payload: &RedispatchProposalPayload,
    pr_checker: &dyn PrStateChecker,
) -> VerbResult<Applied> {
    let verb = ProposalKind::Redispatch;
    let item = &ctx.item;
    ctx.scope(conn, &item.id)?;
    refuse_restart_holds(conn, item, verb)?;

    ctx.refuse_repeat(conn, verb, "")?;
    if let Some(prior_execution) = redispatch_bound(conn, &item.id, &ctx.stuck_kind)? {
        return Err(ProgressionVerbRefusal::RedispatchBound {
            item: item.id.clone(),
            stuck_kind: ctx.stuck_kind.clone(),
            prior_execution,
        }
        .into());
    }

    let opts = RestartOpts {
        created_via: &ctx.created_via,
        stuck_kind: Some(&ctx.stuck_kind),
        brief_addendum: payload
            .brief_addendum
            .as_deref()
            .map(|addendum| (ctx.execution_id.as_str(), addendum)),
    };
    let execution = restart_item_inner(conn, pending, item, &opts, pr_checker, verb)?;
    Ok(Applied {
        subject: String::new(),
        result_ref: Some(execution.id),
        signal_retirement: None,
        accounting_item: None,
    })
}

/// Refuse to restart an item that work is already live on, or that the owner
/// is holding: an open question, a dismissed question, and a recorded refusal
/// are the owner's, whoever asks for the restart.
pub(crate) fn refuse_restart_holds(conn: &Connection, item: &Task, verb: ProposalKind) -> VerbResult<()> {
    if let Some((execution, status)) = live_or_pending_execution(conn, &item.id)? {
        return Err(ProgressionVerbRefusal::LiveExecution {
            verb: verb.to_string(),
            item: item.id.clone(),
            execution,
            status,
        }
        .into());
    }
    refuse_owner_holds(conn, item, verb)
}

pub(super) fn refuse_owner_holds(conn: &Connection, item: &Task, verb: ProposalKind) -> VerbResult<()> {
    let question_open: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE work_item_id = ?1 AND status = 'open' AND {worker})",
            worker = crate::review_retry::WORKER_QUESTION_PREDICATE_SQL
        ),
        [&item.id],
        |row| row.get(0),
    )?;
    if item.blocked_reason.as_deref() == Some("question_dismissed") {
        return Err(ProgressionVerbRefusal::QuestionDismissed { item: item.id.clone() }.into());
    }
    if question_open || item.blocked_reason.as_deref() == Some("awaiting_operator_answer") {
        return Err(ProgressionVerbRefusal::AwaitingOperatorAnswer { item: item.id.clone() }.into());
    }
    if item.blocked_reason.as_deref() == Some("worker_failed") {
        match crate::stuck_report::latest_basis(conn, &item.id, "blocked_reason")?.as_deref() {
            Some("operator_no") => {
                return Err(ProgressionVerbRefusal::OperatorRefusal {
                    verb: verb.to_string(),
                    item: item.id.clone(),
                }
                .into());
            }
            Some("unknown_legacy") => {
                return Err(ProgressionVerbRefusal::ProvenanceUnresolved { item: item.id.clone() }.into());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Restart `item` in the shape its state calls for: a stalled CI-fix revision
/// when an `in_review` item is redispatched for `S6_ci_failure`, a review
/// restart for other `in_review` restarts, a revision for a blocked PR owner, or
/// an explicit start otherwise. The new work is stamped `created_via`. Shared
/// by the `redispatch` verb and the engine's retry of a failure it verified as
/// transient (`progression_network`), so both restart an item the same way.
/// The caller has already run [`refuse_restart_holds`].
pub(crate) fn restart_item(
    conn: &Connection,
    pending: &mut PendingEvents,
    item: &Task,
    created_via: &str,
    pr_checker: &dyn PrStateChecker,
    verb: ProposalKind,
) -> VerbResult<WorkExecution> {
    let opts = RestartOpts {
        created_via,
        stuck_kind: None,
        brief_addendum: None,
    };
    restart_item_inner(conn, pending, item, &opts, pr_checker, verb)
}

fn restart_item_inner(
    conn: &Connection,
    pending: &mut PendingEvents,
    item: &Task,
    opts: &RestartOpts<'_>,
    pr_checker: &dyn PrStateChecker,
    verb: ProposalKind,
) -> VerbResult<WorkExecution> {
    let execution = if item.status == TaskStatus::InReview {
        if opts.stuck_kind == Some("S6_ci_failure") {
            restart_in_review_ci_remediation_revision(conn, pending, item, opts, pr_checker, verb)?
        } else if opts.stuck_kind == Some("S5_merge_conflict")
            && let Some(exec) =
                restart_in_review_conflict_remediation_revision(conn, pending, item, opts, pr_checker, verb)?
        {
            exec
        } else {
            if let Some((execution_id, addendum)) = opts.brief_addendum {
                append_progression_note(conn, item, execution_id, addendum, verb)?;
            }
            // A dead AI review on an open PR: restart it through the path the review
            // sweep and `bossctl review start` use, and release the churn-guard
            // attention that parked it, as an explicit start does.
            resolve_attention_kind_in_tx(conn, &item.id, CHURN_GUARD_PARKED_ATTENTION_KIND)?;
            via_engine_path(verb, request_pr_review_in_tx(conn, &item.id, pr_checker))?
        }
    } else if item.status == TaskStatus::Blocked && crate::dispatch_admission::primary_pr_awaits_review(conn, &item.id)?
    {
        if let Some((execution_id, addendum)) = opts.brief_addendum {
            append_progression_note(conn, item, execution_id, addendum, verb)?;
        }
        // Revision dispatch positions the worker on the bound PR and requires
        // updates to it. Keep the root's binding rather than minting a new PR.
        refuse_over_create_budget(conn, &item.id)?;
        if !deps::gating_prereqs_for(conn, &item.id)?.is_empty()
            || work_item_is_human_driven(conn, &item.id)?
            || parking::unpark_first_refusal(conn, &item.id)?.is_some()
        {
            return Err(ProgressionVerbRefusal::Precondition {
                verb: verb.to_string(),
                message: "the PR owner is gated, human-driven, or parked".into(),
            }
            .into());
        }
        let remediation_binding = prepare_remediation_restart_binding(conn, item, opts)?;
        let revision_created_via = remediation_binding
            .as_ref()
            .map(|(cv, _)| cv.clone())
            .unwrap_or_else(|| opts.created_via.to_owned());
        let revision = via_engine_path(
            verb,
            assert_parent_revisable_and_insert_as_actor(
                pending,
                conn,
                CreateRevisionInput::builder()
                    .parent_task_id(item.id.clone())
                    .name(format!("Restart: {}", truncated(&item.name)))
                    .description(format!(
                        "Continue work on the existing PR for: {}\n\n{}",
                        item.name,
                        query_task(conn, &item.id)?
                            .context("redispatch item disappeared")?
                            .description,
                    ))
                    .created_via(revision_created_via)
                    .reasoning(ReasoningMode::Standard)
                    .force_duplicate(true)
                    .build(),
                pr_checker,
                PROGRESSION,
            ),
        )?;
        match remediation_binding {
            Some((_, RestartRemediationBinding::Conflict(attempt_id))) => {
                conn.execute(
                    "UPDATE conflict_resolutions SET revision_task_id = ?2 WHERE id = ?1",
                    params![attempt_id, revision.id],
                )?;
            }
            Some((_, RestartRemediationBinding::Ci(attempt_id))) => {
                conn.execute(
                    "UPDATE ci_remediations SET revision_task_id = ?2 WHERE id = ?1",
                    params![attempt_id, revision.id],
                )?;
            }
            None => {}
        }
        stamp_progression_actor(conn, &revision.id)?;
        stage_task_board_change(pending, conn, &revision.id)?;
        crate::dispatch_helpers::query_latest_execution_for_work_item(conn, &revision.id)?
            .context("redispatch revision has no execution")?
    } else {
        if let Some((execution_id, addendum)) = opts.brief_addendum {
            append_progression_note(conn, item, execution_id, addendum, verb)?;
        }
        // An explicit start: it clears `churn_guard`, resolves a `deliberate_park`
        // attention, and lifts a non-refusal `worker_failed` block, all in this
        // transaction (`request_execution_in_tx_with_live_check`).
        let execution = via_engine_path(
            verb,
            crate::dispatch_helpers::request_execution_in_tx_as_actor(
                pending,
                conn,
                RequestExecutionInput::builder()
                    .work_item_id(item.id.clone())
                    .explicit_start(true)
                    .build(),
                |_| true,
                PROGRESSION,
            ),
        )?;
        stamp_progression_actor(conn, &item.id)?;
        execution
    };
    // The churn guard's window and the brief's redispatch allowance count by this
    // stamp; a reused row keeps its own provenance.
    conn.execute(
        "UPDATE work_executions SET created_via = ?2 WHERE id = ?1 AND (created_via IS NULL OR created_via = ?3)",
        params![
            execution.id,
            opts.created_via,
            boss_protocol::CREATED_VIA_ENGINE_REVISION_RECONCILE
        ],
    )?;
    stage_task_board_change(pending, conn, &item.id)?;
    Ok(execution)
}

// ── clear-signal ─────────────────────────────────────────────────────────────

pub(super) fn clear_signal(
    conn: &Connection,
    pending: &mut PendingEvents,
    ctx: &VerbContext,
    payload: &ClearSignalProposalPayload,
) -> VerbResult<Applied> {
    let verb = ProposalKind::ClearSignal;
    let item = &ctx.item;
    ctx.scope(conn, &item.id)?;
    let precondition = |message: String| -> VerbError {
        ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message,
        }
        .into()
    };
    let reason = payload.reason.as_str();
    ctx.refuse_repeat(conn, verb, reason)?;
    let is_ci = reason.starts_with("ci_failure");
    // The two CI reasons share one retire path and one probe.
    let blocked_on = item.blocked_reason.as_deref().filter(|blocked| {
        item.status == TaskStatus::Blocked && (*blocked == reason || (is_ci && blocked.starts_with("ci_failure")))
    });
    if blocked_on.is_none() {
        return Err(precondition(format!(
            "{} is not `blocked: {reason}` (status `{}`, reason `{}`)",
            item.id,
            item.status,
            item.blocked_reason.as_deref().unwrap_or("none")
        )));
    }
    let Some(pr_url) = item.pr_url.as_deref().filter(|url| !url.is_empty()) else {
        return Err(precondition(format!("{} has no PR to probe", item.id)));
    };
    ctx.refuse_live_work(conn, verb)?;

    // The probe is the engine's last stored observation of the PR (what the merge
    // poller wrote). The retire path below is the poller's own, so the verb can
    // only do what the poller would have done had it seen what is stored.
    let (mergeable, ci): (Option<String>, Option<String>) = conn.query_row(
        "SELECT pr_mergeable_state, ci_required_state FROM tasks WHERE id = ?1",
        [&item.id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let (observed, required, clear) = if is_ci {
        let observed = ci.unwrap_or_else(|| "unknown".into());
        let clear = observed == "success";
        (observed, "success", clear)
    } else {
        let observed = mergeable.unwrap_or_else(|| "unknown".into());
        let clear = observed.eq_ignore_ascii_case("MERGEABLE");
        (observed, "MERGEABLE", clear)
    };
    if !clear {
        return Err(ProgressionVerbRefusal::ProbeDisagrees {
            item: item.id.clone(),
            reason: reason.to_owned(),
            observed,
            required: required.to_owned(),
        }
        .into());
    }

    let retirement = match crate::signal_retirement::clear_resolved_signal_in_tx(
        conn,
        pending,
        &item.id,
        pr_url,
        is_ci,
        PROGRESSION,
    )? {
        crate::ClearResolvedSignal::Applied(retirement) => *retirement,
        crate::ClearResolvedSignal::QueueSideUnresolved { .. } => {
            return Err(precondition(format!(
                "{} has an unresolved queue-side failure; head CI is not evidence it cleared",
                item.id
            )));
        }
        crate::ClearResolvedSignal::Nothing => {
            return Err(precondition(format!(
                "{} changed underneath the clear; nothing was written",
                item.id
            )));
        }
    };
    stage_task_board_change(pending, conn, &item.id)?;
    Ok(Applied {
        subject: reason.to_owned(),
        result_ref: Some(item.id.clone()),
        signal_retirement: Some(retirement),
        accounting_item: None,
    })
}

// ── archive-revision ─────────────────────────────────────────────────────────

pub(super) fn archive_revision(
    conn: &Connection,
    pending: &mut PendingEvents,
    ctx: &VerbContext,
    payload: &ArchiveRevisionProposalPayload,
) -> VerbResult<Applied> {
    let verb = ProposalKind::ArchiveRevision;
    let target = via_engine_path(verb, resolve_target(conn, &payload.revision))?;
    ctx.scope(conn, &target)?;
    let precondition = |message: String| -> VerbError {
        ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message,
        }
        .into()
    };
    if target == ctx.item.id {
        return Err(precondition(
            "never the item itself; ask the owner if the item should go".into(),
        ));
    }
    let root = chain_root(conn, &ctx.item.id)?;
    let revision = match crate::operator_disposition::archivable_chain_revision(conn, &ctx.item.id, &target)? {
        Ok(revision) => revision,
        Err(crate::operator_disposition::RevisionArchiveRefusal::NotAChainRevision) => {
            return Err(ProgressionVerbRefusal::NotAChainRevision { target }.into());
        }
        Err(crate::operator_disposition::RevisionArchiveRefusal::AlreadyFinished(status)) => {
            return Err(precondition(format!("{target} is already `{status}`")));
        }
        Err(crate::operator_disposition::RevisionArchiveRefusal::LiveExecution { execution, status }) => {
            return Err(ProgressionVerbRefusal::LiveExecution {
                verb: verb.to_string(),
                item: target,
                execution,
                status,
            }
            .into());
        }
    };
    let parent_green =
        query_task(conn, &root)?.is_some_and(|root| root.ci_required_state.as_deref() == Some("success"));
    let finished = revision.status == TaskStatus::InReview
        || crate::dispatch_admission::revision_implementation_completed(conn, &revision.id)?;
    if !parent_green && !finished {
        return Err(precondition(format!(
            "the parent PR ({root}) is not green, so {target} may still be doing needed work"
        )));
    }
    ctx.refuse_repeat(conn, verb, &target)?;

    let now = now_string();
    let archived = archive_revision_task_as_actor(
        conn,
        &revision.id,
        &now,
        ArchiveProvenance::new(ARCHIVE_MECHANISM_PROGRESSION, payload.reason.trim()),
        PROGRESSION,
    )?;
    if archived == 0 {
        return Err(precondition(format!(
            "{target} changed underneath the archive; nothing was written"
        )));
    }
    // Later revisions queued behind the dead one are released.
    cascade_dependents_after_prereq_status_change(pending, conn, &revision.id, "archived", &now)?;
    stage_task_board_change(pending, conn, &revision.id)?;
    stage_task_board_change(pending, conn, &ctx.item.id)?;
    Ok(Applied {
        result_ref: Some(revision.id),
        subject: target,
        signal_retirement: None,
        accounting_item: None,
    })
}

// ── unblock ──────────────────────────────────────────────────────────────────

pub(super) fn unblock(conn: &Connection, pending: &mut PendingEvents, ctx: &VerbContext) -> VerbResult<Applied> {
    let verb = ProposalKind::Unblock;
    let item = &ctx.item;
    ctx.scope(conn, &item.id)?;
    let precondition = |message: String| -> VerbError {
        ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message,
        }
        .into()
    };
    if item.status != TaskStatus::Blocked {
        return Err(precondition(format!(
            "{} is `{}`; the verb moves only a `blocked` item to `todo` or `in_review`",
            item.id, item.status
        )));
    }
    match item.blocked_reason.as_deref() {
        // A dependency block is stale once nothing gates the item any more.
        Some("dependency") => {
            if !deps::gating_prereqs_for(conn, &item.id)?.is_empty() {
                return Err(precondition(format!(
                    "{} is still gated by an unfinished prerequisite",
                    item.id
                )));
            }
        }
        // A cleared block (`clear-signal` leaves none) is the verb's case, but a
        // block a human placed with no reason is the owner's decision.
        None => {
            if matches!(item.last_status_actor.as_str(), "human" | "boss") {
                return Err(precondition(format!(
                    "{} was blocked by a person; that is their decision",
                    item.id
                )));
            }
        }
        Some("merge_conflict" | "ci_failure" | "ci_failure_exhausted") => {
            return Err(precondition(format!(
                "{} is still `blocked: {}`; use `clear-signal` once the PR probe is clear",
                item.id,
                item.blocked_reason.as_deref().unwrap_or_default()
            )));
        }
        Some("awaiting_operator_answer" | "question_dismissed" | "deletion_signoff") => {
            return Err(precondition(format!("{} is waiting on the owner", item.id)));
        }
        Some(other) => {
            return Err(precondition(format!(
                "{} is still `blocked: {other}`; use `redispatch` to restart the work",
                item.id
            )));
        }
    }
    ctx.refuse_live_work(conn, verb)?;
    ctx.refuse_repeat(conn, verb, "")?;
    // A primary item that already owns a bound PR, or a revision whose
    // implementation has completed, cannot rest in `todo`: `insert_fresh`
    // skips minting and an explicit start of a primary PR bails with
    // "use a revision". The dependency helper already picks `in_review` vs
    // `todo` and reconciles a waiting execution; a cleared-reason unblock
    // does the same rest-state pick so the item is not stranded.
    if item.blocked_reason.as_deref() == Some("dependency") {
        let lifted = crate::dep_helpers::maybe_engine_unblock_dependent_as_actor(
            pending,
            conn,
            &item.id,
            &now_string(),
            PROGRESSION,
        )?
        .is_unblocked();
        if !lifted {
            return Err(precondition(format!(
                "{} changed underneath the unblock; nothing was written",
                item.id
            )));
        }
    } else {
        let rest = if crate::dispatch_admission::delivered_or_completed(conn, &item.id)? {
            "in_review"
        } else {
            "todo"
        };
        let rows = crate::task_status_audit::execute(
            conn,
            "progression_unblock",
            PROGRESSION,
            "UPDATE tasks
             SET status = ?4, blocked_reason = NULL, blocked_detail = NULL, blocked_attempt_id = NULL,
                 last_status_actor = ?3, updated_at = ?2
             WHERE id = ?1 AND status = 'blocked' AND deleted_at IS NULL",
            params![item.id, now_string(), PROGRESSION, rest],
        )?;
        if rows == 0 {
            return Err(precondition(format!(
                "{} changed underneath the unblock; nothing was written",
                item.id
            )));
        }
        stage_task_board_change(pending, conn, &item.id)?;
    }
    Ok(Applied {
        subject: String::new(),
        result_ref: Some(item.id.clone()),
        signal_retirement: None,
        accounting_item: None,
    })
}

#[cfg(test)]
mod remediation_restart_tests {
    use super::*;
    use crate::test_support::{create_test_chore_manual, create_test_product};
    use boss_protocol::{CreateExecutionInput, ExecutionStatus, ProposalState, WorkItem};
    use serde_json::json;

    fn open_task(db: &WorkDb, id: &str) -> Task {
        match db.get_work_item(id).unwrap() {
            WorkItem::Task(t) | WorkItem::Chore(t) => t,
            other => panic!("{id} is not a task: {other:?}"),
        }
    }

    fn apply_progression_redispatch(
        db: &WorkDb,
        target_id: &str,
        stuck_kind: &str,
        payload: serde_json::Value,
    ) -> String {
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let run = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(target_id)
                    .kind(ExecutionKind::Progression)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.capture_progression_neighbourhood(&run.id).unwrap();
        db.record_progression_episode(&run.id, "fp-restart-remediation", stuck_kind)
            .unwrap();
        let payload_json = boss_engine_proposal_validation::validate_payload(ProposalKind::Redispatch, &payload)
            .unwrap()
            .canonical_json;
        let outcome = db
            .submit_progression_verb(
                SubmitWorkerProposalInput {
                    execution_id: &run.id,
                    work_item_id: target_id,
                    kind: ProposalKind::Redispatch,
                    payload_json: &payload_json,
                    idempotency_key: "restart-remediation-1",
                },
                &checker,
            )
            .unwrap()
            .unwrap();
        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        outcome.proposal.applied_ref.unwrap()
    }

    #[test]
    fn progression_restart_of_conflict_and_ci_remediation_keeps_remediation_status_and_merge_intent() {
        // 1. Conflict remediation restart (`S5_merge_conflict` on `blocked: merge_conflict` parent).
        {
            let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
            let product = create_test_product(&db).id;
            let parent = create_test_chore_manual(&db, &product, "Conflicting PR under merge request").id;
            let pr_url = "https://github.com/spinyfin/mono/pull/4756";
            db.connect()
                .unwrap()
                .execute_batch(&format!(
                    "UPDATE tasks
                        SET status = 'blocked',
                            blocked_reason = 'merge_conflict',
                            pr_url = '{pr_url}',
                            pr_head_sha = 'head-approved',
                            pr_mergeable_state = 'CONFLICTING',
                            ci_required_state = 'success'
                      WHERE id = '{parent}';"
                ))
                .unwrap();
            let intent = db.record_merge_intent(&parent, pr_url, Some("head-approved")).unwrap();

            let prior_attempt = db
                .insert_conflict_resolution(ConflictResolutionInsertInput {
                    product_id: product.clone(),
                    work_item_id: parent.clone(),
                    pr_url: pr_url.to_owned(),
                    pr_number: 4756,
                    head_branch: "feature".into(),
                    base_branch: "main".into(),
                    base_sha_at_trigger: Some("base-1".into()),
                    head_sha_before: Some("head-approved".into()),
                })
                .unwrap()
                .unwrap();
            let dead_rev = create_test_chore_manual(&db, &product, "Resolve merge conflict with main").id;
            db.connect()
                .unwrap()
                .execute_batch(&format!(
                    "UPDATE tasks
                        SET kind = 'revision',
                            parent_task_id = '{parent}',
                            status = 'todo',
                            created_via = 'merge-conflict:{attempt}'
                      WHERE id = '{dead_rev}';
                     UPDATE conflict_resolutions SET revision_task_id = '{dead_rev}' WHERE id = '{attempt}';",
                    attempt = prior_attempt.id
                ))
                .unwrap();
            let dead_exec = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&dead_rev)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            db.start_execution_run(&dead_exec.id, "agent-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
                .unwrap();
            db.record_worker_failure(&dead_exec.id, "jj git fetch timeout").unwrap();
            db.close_moot_revision_task(
                &dead_rev,
                crate::ArchiveProvenance::new("test_archive", "archived after failure"),
            )
            .unwrap();
            assert_eq!(
                db.get_conflict_resolution(&prior_attempt.id).unwrap().unwrap().status,
                "failed"
            );

            let restart_exec_id = apply_progression_redispatch(
                &db,
                &parent,
                "S5_merge_conflict",
                json!({"brief_addendum": "Complete the conflict resolution."}),
            );
            let restart_exec = db.get_execution(&restart_exec_id).unwrap();
            let restart_rev = open_task(&db, &restart_exec.work_item_id);
            assert!(restart_rev.name.starts_with("Restart: "), "{}", restart_rev.name);
            assert!(
                restart_rev
                    .created_via
                    .starts_with(boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX),
                "progression restart of conflict fix must keep merge-conflict: provenance, got {}",
                restart_rev.created_via
            );

            let active_intent = db
                .active_merge_intent(&parent, pr_url)
                .unwrap()
                .expect("standing merge request must survive progression Restart of conflict remediation");
            assert_eq!(active_intent.id, intent.id);
            assert!(db.merge_intent_repair_pending(&active_intent).unwrap());
            assert_eq!(db.progression_create_budget(&parent).unwrap().used, 1);

            db.start_execution_run(&restart_exec_id, "agent-2", "repo-1", "lease-2", "ws-2", "/tmp/ws-2")
                .unwrap();
            db.record_worker_pr_completion(
                &restart_exec_id,
                pr_url,
                Some("head-resolved"),
                Some("resolved conflict"),
                crate::WorkerPrCompletionTarget::InReview,
                None,
            )
            .unwrap();
            let retired = db.clear_resolved_pr_signal(&parent, pr_url, false).unwrap();
            assert!(matches!(retired, ClearResolvedSignal::Applied(_)), "{retired:?}");
            let restart_attempt_id = restart_rev
                .created_via
                .strip_prefix(boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX)
                .unwrap();
            let succeeded = db.get_conflict_resolution(restart_attempt_id).unwrap().unwrap();
            assert_eq!(succeeded.status, "succeeded");
            assert_eq!(succeeded.head_sha_after.as_deref(), Some("head-resolved"));
            assert!(db.merge_intent_repaired_head(&active_intent, "head-resolved").unwrap());
        }

        // 2. CI remediation restart (`S6_ci_failure` on `blocked: ci_failure` parent).
        {
            let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
            let product = create_test_product(&db).id;
            let parent = create_test_chore_manual(&db, &product, "Red CI PR under merge request").id;
            let pr_url = "https://github.com/spinyfin/mono/pull/4758";
            db.connect()
                .unwrap()
                .execute_batch(&format!(
                    "UPDATE tasks
                        SET status = 'blocked',
                            blocked_reason = 'ci_failure',
                            pr_url = '{pr_url}',
                            pr_head_sha = 'head-red',
                            ci_required_state = 'fail'
                      WHERE id = '{parent}';"
                ))
                .unwrap();
            let intent = db.record_merge_intent(&parent, pr_url, Some("head-red")).unwrap();

            let restart_exec_id = apply_progression_redispatch(&db, &parent, "S6_ci_failure", json!({}));
            let restart_exec = db.get_execution(&restart_exec_id).unwrap();
            let restart_rev = open_task(&db, &restart_exec.work_item_id);
            assert!(restart_rev.name.starts_with("Restart: "));
            assert!(
                restart_rev
                    .created_via
                    .starts_with(boss_protocol::CREATED_VIA_CI_FIX_PREFIX),
                "progression restart of CI fix must keep ci-fix: provenance, got {}",
                restart_rev.created_via
            );
            let active_intent = db
                .active_merge_intent(&parent, pr_url)
                .unwrap()
                .expect("standing merge request must survive progression Restart of CI remediation");
            assert_eq!(active_intent.id, intent.id);
            assert_eq!(db.progression_create_budget(&parent).unwrap().used, 1);
        }
    }
}
