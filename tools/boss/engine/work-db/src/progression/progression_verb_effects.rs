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
use boss_protocol::{PROGRESSION_RESTART_TITLE_PREFIX, PROGRESSION_UNSTICK_TITLE_PREFIX};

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
pub(super) fn open_progression_revision(conn: &Connection, root: &str) -> Result<Option<String>> {
    let writer = live_chain_writer_sql("t");
    Ok(conn
        .query_row(
            &format!(
                "SELECT id FROM tasks t
             WHERE kind = 'revision' AND parent_task_id = ?1 AND created_via LIKE 'progression:%'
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
        .name(format!(
            "{PROGRESSION_UNSTICK_TITLE_PREFIX}{}",
            truncated(&ctx.item.name)
        ))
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
    let trigger = progression_trigger("revise", &ctx.item.id);
    let revision =
        match assert_parent_revisable_and_insert_as_actor(pending, conn, input, pr_checker, PROGRESSION, trigger) {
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

/// The creation trigger for a row the progression verb `action` mints for
/// `source_work_item_id`.
pub(super) fn progression_trigger(action: &str, source_work_item_id: &str) -> boss_protocol::CreationTrigger {
    boss_protocol::CreationTrigger::Progression {
        action: action.to_owned(),
        source_work_item_id: source_work_item_id.to_owned(),
    }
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
    let trigger = progression_trigger("precursor", &ctx.item.id);
    let chore = via_engine_path(verb, insert_chore_in_tx_as_actor(conn, input, PROGRESSION, trigger))?;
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
    /// The caller verified that conditions changed since the stop (for example
    /// a recovered network failure), so an unchanged retry is intended.
    conditions_changed: bool,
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
        let revision = match attempt.revision_task_id.as_deref() {
            Some(rev_id) => query_task(conn, rev_id)?.filter(|rev| {
                rev.kind == TaskKind::Revision
                    && rev.deleted_at.is_none()
                    && !rev.status.is_terminal()
                    && rev.status != TaskStatus::InReview
            }),
            None => None,
        };
        if let Some(revision) = revision {
            candidate = Some((attempt, revision));
            break;
        }
    }
    let Some((attempt, revision)) = candidate else {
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
        conditions_changed: false,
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
        conditions_changed: true,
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
    let checked_stop = crate::stopped_work_continuation::enabled(conn)?;
    if checked_stop
        && !opts.conditions_changed
        && conn.query_row(
            &format!(
                "SELECT {}",
                crate::stopped_work_continuation::unaddressed_blocked_stop_sql("?1")
            ),
            [&item.id],
            |row| row.get::<_, bool>(0),
        )?
        && opts
            .brief_addendum
            .is_none_or(|(_, text)| text.trim().is_empty() || item.description.contains(text.trim()))
    {
        return Err(ProgressionVerbRefusal::Precondition {
            verb: verb.to_string(),
            message: "The worker declared the attempt incomplete; new instructions addressing its stop reason are required before retrying unchanged work.".into(),
        }.into());
    }
    let execution = if item.status == TaskStatus::InReview {
        if opts.stuck_kind == Some("S6_ci_failure") {
            restart_in_review_ci_remediation_revision(conn, pending, item, opts, pr_checker, verb)?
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
    } else if (item.status == TaskStatus::Blocked || (checked_stop && item.status == TaskStatus::Todo))
        && crate::dispatch_admission::primary_pr_awaits_review(conn, &item.id)?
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
        let revision = via_engine_path(
            verb,
            assert_parent_revisable_and_insert_as_actor(
                pending,
                conn,
                CreateRevisionInput::builder()
                    .parent_task_id(item.id.clone())
                    .name(format!("{PROGRESSION_RESTART_TITLE_PREFIX}{}", truncated(&item.name)))
                    .description(format!(
                        "Continue work on the existing PR for: {}\n\n{}",
                        item.name,
                        query_task(conn, &item.id)?
                            .context("redispatch item disappeared")?
                            .description,
                    ))
                    .created_via(opts.created_via.to_owned())
                    .reasoning(ReasoningMode::Standard)
                    .force_duplicate(true)
                    .build(),
                pr_checker,
                PROGRESSION,
                progression_trigger("redispatch", &item.id),
            ),
        )?;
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
        pending,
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
