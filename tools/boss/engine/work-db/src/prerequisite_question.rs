//! The Yes path of a `create_prerequisite_task` operator question, and the
//! auto-apply path for an over-limit file-count split.
//!
//! A blocked worker that cannot proceed until some other, unrelated piece of
//! work lands proposes that work as a prerequisite task. On a Yes answer,
//! [`approve_in_tx`] runs inside the answer transaction and:
//!
//! 1. finds an equivalent open task in the product or creates the proposed
//!    one in the same project (or a standalone chore) with normal dispatch,
//! 2. declares a `blocks` edge so the blocked task depends on it, which parks
//!    the task as `blocked` / `dependency` behind the prerequisite — the
//!    existing dependency cascade redispatches it once the prerequisite is
//!    satisfied,
//! 3. appends a dated note to the blocked task's brief recording the
//!    approved prerequisite.
//!
//! Everything shares the caller's transaction, so a failure anywhere (a
//! dependency cycle, a guard rejecting the brief) rolls the whole answer back
//! and the question stays open.

use super::dispatch_admission::primary_pr_awaits_review;
use super::pr_flow::question_restart::RestartAfterAnswer;
use super::*;
use anyhow::Context;
use boss_protocol::{
    CREATED_VIA_ENGINE_AUTO, CreateRevisionInput, ExecutionKind, LAST_STATUS_ACTOR_ENGINE, OperatorQuestion,
    OperatorQuestionView, TaskStatus, TriggerSplitStep,
};
use chrono::{DateTime, Utc};

/// Why the engine is creating this prerequisite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SplitOrigin {
    /// The owner approved the prerequisite through Yes or the Split option.
    OwnerApproved,
    /// An over-limit change named a first PR; the engine split it without asking.
    OverLimitAuto,
}

/// Withdrawal reason recorded when the engine's automatic over-limit split
/// retires a pre-existing worker/coordinator question or active triage event.
pub const OVER_LIMIT_AUTO_SPLIT_WITHDRAWN_REASON: &str = "over_limit_auto_split";

/// Human-readable audit note recorded when automatic over-limit splitting
/// retires a pre-existing question or active background-coordinator triage event.
pub const OVER_LIMIT_AUTO_SPLIT_RETIREMENT_NOTE: &str =
    "Retired automatically when the engine split the over-limit change.";

/// The prerequisite the blocked task now waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinkedPrerequisite {
    pub id: String,
    /// `false` when an equivalent open task already existed and the edge was
    /// added to it instead of creating a duplicate.
    pub created: bool,
}

/// Open-task lookup for the dedup check: same product and, for project work,
/// same project; same name once trimmed and case-folded, not yet satisfied
/// (`done` / `archived`) and not deleted. Never re-parent a name match.
///
/// Oldest first, so a repeat resolves to the same task every time. The blocked
/// task itself is never its own prerequisite, a task a human has blocked is
/// skipped, as are deferred and human-driven tasks (nothing would dispatch
/// them). A candidate that already depends (transitively) on the blocked task
/// is skipped — linking to it would form a cycle the dependency layer rejects.
pub(super) fn find_equivalent_open_task(conn: &Connection, task: &Task, name: &str) -> Result<Option<Task>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM tasks
         WHERE product_id = ?1 AND id != ?2 AND deleted_at IS NULL
           AND (?4 IS NULL OR project_id = ?4)
           AND status NOT IN ('done', 'archived') AND human_driven = 0 AND deferred = 0
           AND (status != 'blocked' OR blocked_reason = 'dependency')
           AND lower(trim(name)) = lower(trim(?3))
         ORDER BY created_at ASC, id ASC",
    )?;
    let candidates = stmt
        .query_map(params![task.product_id, task.id, name, task.project_id], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for candidate in candidates {
        if !deps::would_create_cycle(conn, &task.id, &candidate)? {
            return query_task(conn, &candidate);
        }
    }
    Ok(None)
}

/// The proposed prerequisite and the timestamps of the Yes that approved it.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct Approval<'a> {
    pub question: &'a OperatorQuestionView,
    pub proposed: (&'a str, &'a str),
    /// Human confirmation gate: never dispatch or reuse worker-owned work.
    #[builder(default)]
    pub human_driven: bool,
    pub answered_at: DateTime<Utc>,
    pub now: &'a str,
    #[builder(default = SplitOrigin::OwnerApproved)]
    pub origin: SplitOrigin,
    /// When false, create or link the prerequisite and record the note, but
    /// leave the asking task's status alone (an in-review parent cannot park).
    #[builder(default = true)]
    pub park: bool,
    /// When true (background coordinator admission), linking to an existing
    /// prerequisite is strictly link-only: never enable autostart, reorder
    /// project ordinals, or request execution on the existing task. Newly
    /// created prerequisites in the asker's project are still ordered ahead of
    /// the asker so project reconciliation can dispatch them first.
    #[builder(default)]
    pub link_only_existing: bool,
    /// Canonical IDs of pre-existing questions retired automatically when this
    /// over-limit split ran, recorded in the appended task note.
    #[builder(default)]
    pub retired_question_ids: &'a [String],
    /// Full ordered prerequisite labels when a multi-piece split chain (`k >= 2`)
    /// was created ahead of this task.
    #[builder(default)]
    pub chain_labels: &'a [String],
    /// Optional narrowed scope note appended before the split section when the
    /// coordinator splits an over-limit item into ordered pieces.
    pub remaining_description: Option<&'a str>,
}

/// The creation trigger for a row minted to split, or finish splitting,
/// `origin_work_item_id`.
fn split_trigger(step: TriggerSplitStep, origin_work_item_id: &str) -> boss_protocol::CreationTrigger {
    boss_protocol::CreationTrigger::PrerequisiteSplit {
        step,
        origin_work_item_id: origin_work_item_id.to_owned(),
        proposal_id: None,
    }
}

pub(super) fn approve_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    task: &Task,
    approval: Approval<'_>,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<LinkedPrerequisite> {
    let Approval {
        question,
        proposed: (name, brief),
        human_driven,
        answered_at,
        now,
        origin,
        park,
        link_only_existing,
        retired_question_ids,
        chain_labels,
        remaining_description,
    } = approval;
    if !human_driven && let Some(owner) = prerequisite_link::explicit_owner(conn, task, &question.answer_type)? {
        return approve_existing_in_tx_with_mode(
            pending,
            conn,
            task,
            ExistingApproval {
                question,
                existing_id: &owner.id,
                answered_at,
                now,
            },
            link_only_existing,
            attribution,
        );
    }
    if human_driven {
        boss_protocol::OperatorAnswerType::validate_human_prerequisite(name, brief).map_err(anyhow::Error::msg)?;
    }
    // Only the canonical answer creates a human gate. Linked answers reuse its
    // id, and the answered question is the transaction-level replay guard.
    let existing = if human_driven {
        None
    } else {
        find_equivalent_open_task(conn, task, name)?
    };
    let (prerequisite, created) = match existing {
        Some(existing) => (existing, false),
        None => {
            let split_kind = if human_driven {
                "human_prerequisite"
            } else {
                match origin {
                    SplitOrigin::OverLimitAuto => "file_limit_split",
                    SplitOrigin::OwnerApproved => "prerequisite",
                }
            };
            let creation_provenance = crate::work_provenance::CreationProvenance::builder()
                .source_kind(split_kind)
                .source_work_item_id(&task.id)
                .build();
            let over_limit =
                matches!(origin, SplitOrigin::OverLimitAuto) || question.answer_type.over_limit_split().is_some();
            let trigger = split_trigger(
                if over_limit {
                    TriggerSplitStep::FileLimitSplit
                } else {
                    TriggerSplitStep::Prerequisite
                },
                &task.id,
            );
            let prerequisite = insert_prerequisite_in_tx(
                conn,
                task,
                (name, brief),
                human_driven,
                (&creation_provenance, trigger),
                attribution,
            )?;
            (prerequisite, true)
        }
    };
    park_behind(
        pending,
        conn,
        task,
        ParkBehind::builder()
            .question(question)
            .prerequisite(&prerequisite)
            .created(created)
            .answered_at(answered_at)
            .now(now)
            .origin(origin)
            .park(park)
            .link_only_existing(link_only_existing)
            .retired_question_ids(retired_question_ids)
            .chain_labels(chain_labels)
            .maybe_remaining_description(remaining_description)
            .build(),
        false,
        attribution,
    )
}

/// The Yes path of a `link_prerequisite_task` operator question: add a
/// `blocks` edge to the already-resolved task and park. Never creates a task.
pub(super) struct ExistingApproval<'a> {
    pub question: &'a OperatorQuestionView,
    pub existing_id: &'a str,
    pub answered_at: DateTime<Utc>,
    pub now: &'a str,
}

pub(super) fn approve_existing_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    task: &Task,
    approval: ExistingApproval<'_>,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<LinkedPrerequisite> {
    approve_existing_in_tx_with_mode(pending, conn, task, approval, false, attribution)
}

pub(super) fn approve_existing_in_tx_with_mode(
    pending: &mut PendingEvents,
    conn: &Connection,
    task: &Task,
    approval: ExistingApproval<'_>,
    link_only_existing: bool,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<LinkedPrerequisite> {
    let ExistingApproval {
        question,
        existing_id,
        answered_at,
        now,
    } = approval;
    let Some(prerequisite) = query_task(conn, existing_id)? else {
        bail!("the named task no longer exists");
    };
    if prerequisite.deleted_at.is_some() {
        bail!("the named task no longer exists");
    }
    if matches!(prerequisite.status, TaskStatus::Done | TaskStatus::Archived) {
        bail!("the named task is already finished");
    }
    if let Some(owner) = prerequisite_link::explicit_owner(conn, task, &question.answer_type)? {
        anyhow::ensure!(
            owner.id == existing_id,
            "the pull request owner changed since the question was asked"
        );
    }
    if prerequisite.id == task.id {
        bail!("a task cannot wait on itself");
    }
    if prerequisite_link::in_askers_revision_chain(conn, task, &prerequisite)? {
        bail!(prerequisite_link::SAME_CHAIN_REJECTION);
    }
    if deps::would_create_cycle(conn, &task.id, &prerequisite.id)? {
        bail!("linking that task would create a cycle of waiting tasks");
    }
    park_behind(
        pending,
        conn,
        task,
        ParkBehind::builder()
            .question(question)
            .prerequisite(&prerequisite)
            .created(false)
            .answered_at(answered_at)
            .now(now)
            .link_only_existing(link_only_existing)
            .build(),
        true,
        attribution,
    )
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ParkBehind<'a> {
    question: &'a OperatorQuestionView,
    prerequisite: &'a Task,
    created: bool,
    answered_at: DateTime<Utc>,
    now: &'a str,
    #[builder(default = SplitOrigin::OwnerApproved)]
    origin: SplitOrigin,
    #[builder(default = true)]
    park: bool,
    #[builder(default)]
    link_only_existing: bool,
    #[builder(default)]
    retired_question_ids: &'a [String],
    #[builder(default)]
    chain_labels: &'a [String],
    remaining_description: Option<&'a str>,
}

/// Create a proposed prerequisite of `task`: a task in its project, or a
/// standalone chore when it has none, in the same repo. A human-driven one is
/// a gate that only a person completes, so it never autostarts.
pub(crate) fn insert_prerequisite_in_tx(
    conn: &Connection,
    task: &Task,
    (name, brief): (&str, &str),
    human_driven: bool,
    (creation_provenance, trigger): (
        &crate::work_provenance::CreationProvenance,
        boss_protocol::CreationTrigger,
    ),
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<Task> {
    if let Some(project_id) = &task.project_id {
        insert_task_in_tx_with_creation_provenance(
            conn,
            CreateTaskInput::builder()
                .product_id(&task.product_id)
                .project_id(project_id)
                .name(name)
                .description(brief)
                .human_driven(human_driven)
                .autostart(!human_driven)
                .maybe_repo_remote_url(task.repo_remote_url.clone())
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .force_duplicate(true)
                .build(),
            attribution.actor,
            attribution.provenance,
            Some(creation_provenance),
            trigger,
        )
    } else {
        insert_chore_in_tx_with_creation_provenance(
            conn,
            CreateChoreInput::builder()
                .product_id(task.product_id.clone())
                .name(name)
                .description(brief)
                .human_driven(human_driven)
                .autostart(!human_driven)
                // Same repo as the task it unblocks, when the product
                // leaves the repo to the task.
                .maybe_repo_remote_url(task.repo_remote_url.clone())
                .created_via(CREATED_VIA_ENGINE_AUTO)
                // The caller's equivalence check is the duplicate guard here;
                // the recent-name guard would only reject a re-proposal of
                // a task that has just been completed.
                .force_duplicate(true)
                .build(),
            attribution.actor,
            attribution.provenance,
            Some(creation_provenance),
            trigger,
        )
    }
}

fn park_behind(
    pending: &mut PendingEvents,
    conn: &Connection,
    task: &Task,
    park: ParkBehind<'_>,
    from_link: bool,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<LinkedPrerequisite> {
    let ParkBehind {
        question,
        prerequisite,
        created,
        answered_at,
        now,
        origin,
        park: should_park,
        link_only_existing,
        retired_question_ids,
        chain_labels,
        remaining_description,
    } = park;
    if !(link_only_existing && !created) {
        order_project_prerequisites(conn, task, prerequisite, now)?;
    }

    // A same-name task parked in the backlog (autostart off) would never be
    // dispatched, leaving the dependent waiting with no signal. A task that
    // already owns a PR must not get a new primary execution — that path
    // refuses with "use a revision to change it" and would roll the Yes back.
    // The create path only ever links to a task `find_equivalent_open_task`
    // would accept (todo, or blocked on a dependency, and not human-driven
    // or deferred). The link path reuses this helper without that filter, so
    // a restart here would withdraw the target's own open question or fail
    // the Yes for a human-driven / question-dismissed row. Wait-only then.
    let schedulable = matches!(prerequisite.status, TaskStatus::Todo | TaskStatus::Blocked);
    let eligible = parking::upkeep_eligible(conn, &prerequisite.id)?;
    let owns_pr = prerequisite.pr_url.as_deref().is_some_and(|url| !url.is_empty());
    let create_path_runnable = !prerequisite.human_driven
        && !prerequisite.deferred
        && match prerequisite.status {
            TaskStatus::Todo => true,
            TaskStatus::Blocked => prerequisite.blocked_reason.as_deref() == Some("dependency"),
            _ => false,
        };
    let needs_fresh_run = !prerequisite.human_driven
        && !link_only_existing
        && eligible
        && !created
        && schedulable
        && !owns_pr
        && (!from_link || create_path_runnable);
    let enabled_dispatch = needs_fresh_run && !prerequisite.autostart;
    let actor = attribution.actor;
    let basis = attribution.basis("approve_in_tx");
    // One operation across the autostart enable, the todo reset and the
    // dependency-edge demotion to `blocked`, so the history correlates them.
    let operation = crate::task_status_audit::begin_operation_on(conn)?;
    if enabled_dispatch {
        crate::task_status_audit::execute(
            conn,
            &basis,
            actor,
            "UPDATE tasks SET autostart = 1, updated_at = ?2 WHERE id = ?1",
            params![prerequisite.id, now],
        )?;
    }

    // Approval is an explicit restart, including after a terminal prior run.
    // Queue it here: the periodic reconciler intentionally cannot restart one.
    // A missing repo is a sticky attention on the prerequisite, the same as
    // [`queue_gated_execution`]: it must not refuse the Yes that linked it.
    if needs_fresh_run && query_live_execution_for_work_item(conn, &prerequisite.id)?.is_none() {
        if !deps::gating_prereqs_for(conn, &prerequisite.id)?.is_empty() {
            queue_gated_execution(conn, prerequisite, question)?;
        } else if resolve_repo_for_work_item(conn, &prerequisite.id)?.is_some() {
            request_execution_in_tx_with_live_check(
                pending,
                conn,
                RequestExecutionInput::builder()
                    .work_item_id(&prerequisite.id)
                    .audit_actor(actor)
                    .maybe_audit_basis(attribution.provenance.map(str::to_owned))
                    .build(),
                |_| false,
            )?;
        }
    }

    let timestamp = boss_engine_utils::iso8601::format_epoch_iso8601(answered_at.timestamp());
    let remaining_section = match remaining_description.map(str::trim).filter(|s| !s.is_empty()) {
        Some(rem) => format!("\n\n---\n\n### Remaining scope for final pull request\n\n{rem}"),
        None => String::new(),
    };
    let description = format!(
        "{}{remaining_section}{}",
        task.description,
        prerequisite_note_with_chain(PrerequisiteNote {
            question,
            prerequisite,
            created,
            enabled_dispatch,
            from_link,
            origin,
            parked: should_park,
            retired_question_ids,
            chain_labels,
            timestamp: &timestamp,
            actor: crate::attentions::question_answer_actor(conn, question)?
                .as_deref()
                .unwrap_or(actor),
        })
    );
    super::description_guard::validate_description_update(&task.description, &description, false)?;
    if origin == SplitOrigin::OverLimitAuto || question.answer_type.file_count_bypass().is_some() {
        crate::churn_split_exemption::record_in_tx(conn, &question.execution_id, &prerequisite.id, now)?;
    }
    if should_park {
        // `todo` + autostart first, so the edge below parks the task through the
        // ordinary engine auto-block (`blocked` / `dependency`) and the cascade
        // can later move it back to `todo` and dispatch it.
        crate::task_status_audit::execute(
            conn,
            &basis,
            actor,
            "UPDATE tasks SET description = ?2, status = 'todo', blocked_reason = NULL,
             blocked_detail = NULL, autostart = 1, last_status_actor = ?4, updated_at = ?3 WHERE id = ?1",
            params![task.id, description, now, actor],
        )?;
        add_dependency_edge_in_tx(pending, conn, &task.id, &prerequisite.id, RELATION_BLOCKS, now)?;
        queue_gated_execution(conn, task, question)?;
        stamp_answered_waiting(conn, &task.id)?;
    } else {
        crate::task_status_audit::execute(
            conn,
            &basis,
            actor,
            "UPDATE tasks SET description = ?2, updated_at = ?3 WHERE id = ?1",
            params![task.id, description, now],
        )?;
    }
    operation.end()?;
    tracing::info!(
        work_item_id = %task.id,
        prerequisite_id = %prerequisite.id,
        created,
        park = should_park,
        ?origin,
        "prerequisite linked; dependent waits when the asking task can park",
    );
    Ok(LinkedPrerequisite {
        id: prerequisite.id.clone(),
        created,
    })
}

/// Move the unfinished same-project dependency closure with the prerequisite.
/// Revisions share their chain root's place in the project sequence.
pub(crate) fn order_project_prerequisites(
    conn: &Connection,
    task: &Task,
    prerequisite: &Task,
    now: &str,
) -> Result<()> {
    let Some(project_id) = &task.project_id else {
        return Ok(());
    };
    let anchor = if task.ordinal.is_some() {
        task.clone()
    } else {
        let Some(root) = get_chain_root_task(conn, &task.id)? else {
            return Ok(());
        };
        root
    };
    if anchor.ordinal.is_none() || prerequisite.project_id.as_ref() != Some(project_id) {
        return Ok(());
    }
    let mut visited = std::collections::HashSet::new();
    let mut ordered = Vec::new();
    let mut stack = vec![(prerequisite.id.clone(), false)];
    while let Some((id, expanded)) = stack.pop() {
        if expanded {
            ordered.push(id);
            continue;
        }
        if !visited.insert(id.clone()) {
            continue;
        }
        let Some(member) = query_task(conn, &id)? else {
            continue;
        };
        if member.project_id.as_ref() != Some(project_id)
            || matches!(member.status, TaskStatus::Done | TaskStatus::Archived)
        {
            continue;
        }
        // Revisions have no ordinal, but their prerequisites still need to move.
        if member.ordinal.is_some() {
            stack.push((id.clone(), true));
        }
        for dependency in deps::prerequisites_of(conn, &id, Some(RELATION_BLOCKS))? {
            stack.push((dependency.prerequisite_id, false));
        }
    }
    let mut stmt = conn
        .prepare("SELECT id, ordinal FROM tasks WHERE project_id = ?1 AND ordinal IS NOT NULL ORDER BY ordinal, id")?;
    let members = stmt
        .query_map([project_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let moving: std::collections::HashSet<_> = ordered.iter().cloned().collect();
    let insertion = members
        .iter()
        .position(|(id, _)| id == &anchor.id || moving.contains(id));
    let Some(insertion) = insertion else {
        return Ok(());
    };
    let mut ids: Vec<_> = members
        .iter()
        .filter(|(id, _)| !moving.contains(id))
        .map(|(id, _)| id.clone())
        .collect();
    ids.splice(insertion..insertion, ordered);
    for (id, (previous_id, ordinal)) in ids.iter().zip(&members) {
        if id != previous_id {
            conn.execute(
                "UPDATE tasks SET ordinal = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, ordinal, now],
            )?;
        }
    }
    Ok(())
}

/// Per-answer knobs for [`restart_after_answer_from`].
#[derive(Clone, Copy)]
pub(super) struct RestartOptions<'a> {
    pub now: &'a str,
    /// Record the answer but never request an explicit start for the task.
    pub suppress_start: bool,
    /// True for background coordinator answers: never inherit force-launch
    /// lineage or operator-forced admission on ready or gated continuations.
    pub background_admission: bool,
    /// Owner selected an unbound `ChoiceDisposition::Resume` option on an
    /// action/disposition card, so even a progression-raised question resumes
    /// and re-dispatches the item directly instead of restoring its stuck state.
    pub resume_by_disposition: bool,
    /// Start an ordinary worker even when a progression run asked the question.
    /// Used by owner-executable dispositions whose meaning is "do this, then
    /// dispatch" rather than "restore the stuck state for another progression pass".
    pub force_ordinary_start: bool,
}

impl<'a> RestartOptions<'a> {
    pub(super) fn new(now: &'a str, suppress_start: bool) -> Self {
        Self {
            now,
            suppress_start,
            background_admission: false,
            resume_by_disposition: false,
            force_ordinary_start: false,
        }
    }

    pub(super) fn with_background_admission(mut self, background_admission: bool) -> Self {
        self.background_admission = background_admission;
        self
    }

    pub(super) fn with_resume_by_disposition(mut self, resume_by_disposition: bool) -> Self {
        self.resume_by_disposition = resume_by_disposition;
        self
    }

    pub(super) fn with_ordinary_start(self) -> Self {
        Self {
            force_ordinary_start: true,
            ..self
        }
    }
}

/// Prefix of the `blocked_detail` that marks a parked task whose question is
/// answered and which now waits on its gating prerequisites. The board card
/// reads it to show "Answered · waits for <prerequisite>" when nothing more
/// specific is shown.
pub(crate) const ANSWERED_WAITING_DETAIL_PREFIX: &str = "Answered · waits for ";

/// After an answer parks `task_id` behind its gating prerequisites, record that
/// it is answered and waiting, naming the prerequisites. No-op unless the task
/// is parked `blocked` / `dependency`. The marker is cleared when the dependency
/// block lifts or the task is re-blocked (see [`clear_answered_waiting`]).
pub(crate) fn stamp_answered_waiting(conn: &Connection, task_id: &str) -> Result<()> {
    let names = deps::gating_prereqs_for(conn, task_id)?
        .iter()
        .map(|id| Ok(query_task(conn, id)?.map_or_else(|| id.clone(), |prerequisite| prerequisite.name)))
        .collect::<Result<Vec<_>>>()?;
    if names.is_empty() {
        return Ok(());
    }
    conn.execute(
        "UPDATE tasks SET blocked_detail = ?2 WHERE id = ?1 AND status = 'blocked' AND blocked_reason = 'dependency'",
        params![task_id, format!("{ANSWERED_WAITING_DETAIL_PREFIX}{}", names.join(", "))],
    )?;
    Ok(())
}

/// Copy force-launch lineage onto the latest continuation of `task_id`.
/// When start is not suppressed, persist operator-forced admission so the
/// drain can admit it through an operator pause, and report the task for
/// `launch_answered_work`; returns `None` when no continuation exists to mark.
///
/// This is deliberately lineage-driven, not hold-driven: a run admitted by an
/// operator force launch keeps operator-forced standing through every
/// answered-question resume, the same as `bossctl agents launch`, whether or
/// not a pause is active when the answer arrives. That way the resume cannot
/// be stranded by a pause or focus change between answer and drain. The
/// hard pool cap and the writer/preflight/predecessor-lease holds still apply.
pub(super) fn inherit_force_launch_continuation(
    tx: &rusqlite::Transaction<'_>,
    task_id: &str,
    asking_execution_id: &str,
    suppress_start: bool,
) -> Result<Option<String>> {
    let lineage_execution_id = match (!asking_execution_id.is_empty())
        .then(|| query_execution(tx, asking_execution_id))
        .transpose()?
        .flatten()
    {
        Some(asking) if asking.kind != ExecutionKind::Progression => Some(asking.id),
        _ => tx
            .query_row(
                "SELECT id FROM work_executions
                 WHERE work_item_id = ?1 AND kind <> 'progression'
                   AND status IN ('failed', 'completed', 'abandoned', 'cancelled', 'orphaned')
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                [task_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?,
    };
    let Some(lineage_id) = lineage_execution_id else {
        return Ok(None);
    };
    if !super::dispatch::execution_force_launched_in(tx, &lineage_id)? {
        return Ok(None);
    }
    // Resolve the continuation once so the lineage stamp and the operator-forced
    // mark always land on the same row.
    let Some(execution) = query_latest_execution_for_work_item(tx, task_id)?.filter(|e| !e.status.is_terminal()) else {
        return Ok(None);
    };
    super::dispatch::mark_execution_force_launched_in(tx, &execution.id)?;
    if suppress_start {
        return Ok(None);
    }
    super::conflict_mismatch::mark_execution_operator_forced_admission_in_tx(tx, &execution.id)?;
    Ok(Some(task_id.to_string()))
}

/// After an answer on an ungated, eligible task: leave a schedulable
/// continuation, then (unless `suppress_start`) try an explicit start.
/// Reports whether an explicit start minted the execution and, when the asking
/// run was force-launched, the work item to launch through the pause.
pub(super) fn continue_after_answer(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    task: &Task,
    question: &OperatorQuestionView,
    options: RestartOptions<'_>,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
) -> Result<RestartAfterAnswer> {
    let actor = attribution.actor;
    let suppress_start = options.suppress_start || options.background_admission;
    // Recording the answer must not depend on starting the task, so the
    // explicit start is a best-effort step under a savepoint: a refusal
    // (quarantine, parked row) rolls back only the start. It runs first: for a
    // revision whose spawning attempt has retired, the start reopens that
    // attempt, whereas reconciling first would settle the row blocked and
    // release its same-chain dependents before the reopen.
    let task = query_task(tx, &task.id).require("task", &task.id)?;
    let restart_policy = stop_card_design_restart_policy(tx, &task, question)?;
    let allow_bound_pr_design_restart = restart_policy.allow_bound_pr;
    if !suppress_start {
        let preferred_workspace_id = (!question.execution_id.is_empty())
            .then(|| query_execution(tx, &question.execution_id))
            .transpose()?
            .flatten()
            .filter(|asking| asking.work_item_id == task.id)
            .and_then(|asking| asking.preferred_workspace_id);
        tx.execute_batch("SAVEPOINT answer_explicit_start")?;
        let started = crate::dispatch_helpers::request_execution_in_tx_with_live_check_and_bound_pr_design(
            pending,
            tx,
            RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .maybe_preferred_workspace_id(preferred_workspace_id)
                .entry_point(boss_protocol::DispatchAdmissionEntryPoint::OperatorAnswer)
                .explicit_start(true)
                .audit_actor(actor)
                .maybe_audit_basis(attribution.provenance.map(str::to_owned))
                .build(),
            // Match request_execution's conservative behavior when
            // no live-worker oracle is supplied.
            |_| true,
            allow_bound_pr_design_restart,
        );
        match started {
            Ok(_) => {
                tx.execute_batch("RELEASE answer_explicit_start")?;
                let dispatch_work_item_id =
                    inherit_force_launch_continuation(tx, &task.id, &question.execution_id, false)?;
                return Ok(RestartAfterAnswer {
                    minted: true,
                    dispatch_work_item_id,
                });
            }
            Err(error) => {
                tx.execute_batch("ROLLBACK TO answer_explicit_start; RELEASE answer_explicit_start")?;
                tracing::warn!(
                    work_item_id = %task.id,
                    %error,
                    "answer recorded; explicit start refused, a queued continuation stays for the scheduler",
                );
            }
        }
    }
    // No start happened (suppressed or refused): leave a schedulable
    // continuation, since the asking run has ended and nothing else mints a
    // replacement after a terminal run. A force-launched asker stamps
    // operator-forced admission on that continuation so the drain can admit
    // it through an operator pause; otherwise the scheduler applies the
    // ordinary pause and capacity rules.
    if task.kind == TaskKind::Revision {
        // A revision whose spawning attempt retired unsuccessfully is settled by
        // the reconciler's retired-attempt gate (blocked, cascading to its
        // dependents). A background coordinator answer is a recorded decision
        // that leaves a schedulable continuation, so it re-opens the attempt
        // the way an explicit start does and the reconciler queues the retry.
        // Otherwise (an owner's start-suppressed answer, or an explicit start
        // that was refused) leave it `todo`: settling it here would release
        // dependents the gate should still hold.
        if options.background_admission {
            reopen_retired_spawning_attempt_after_decision(tx, &task)?;
        }
        if retired_spawning_attempt(tx, &task)?.is_none() {
            reconcile_revision_execution(pending, tx, &mut ExecutionReconcileResult::default(), &task)?;
        }
    } else {
        super::prerequisite_question::queue_continuation_for_execution_inner(
            tx,
            &task,
            &question.execution_id,
            ExecutionStatus::Ready,
            allow_bound_pr_design_restart,
            restart_policy.require_queued,
        )?;
    }
    if options.background_admission {
        return Ok(RestartAfterAnswer::none());
    }
    let dispatch_work_item_id =
        inherit_force_launch_continuation(tx, &task.id, &question.execution_id, suppress_start)?;
    Ok(RestartAfterAnswer {
        minted: false,
        dispatch_work_item_id,
    })
}

/// Drop the answered-waiting marker from `task_id`'s `blocked_detail`, leaving
/// any other detail alone. Called whenever the dependency block lifts or is
/// re-applied so a later block never shows a stale prerequisite name.
pub(crate) fn clear_answered_waiting(conn: &Connection, task_id: &str) -> Result<bool> {
    let cleared = conn.execute(
        "UPDATE tasks SET blocked_detail = NULL WHERE id = ?1 AND blocked_detail LIKE ?2",
        params![task_id, format!("{ANSWERED_WAITING_DETAIL_PREFIX}%")],
    )?;
    Ok(cleared > 0)
}

/// Leave a `waiting_dependency` execution behind for the parked task.
///
/// The cascade that fires when the prerequisite is satisfied only promotes an
/// execution that already exists: the asking run ended `failed`, and the
/// ordinary reconcile deliberately never mints a replacement after a terminal
/// run. Without this row the task would unblock to `todo` and then sit there.
/// The row carries the asking run's workspace preference, as a plain Yes does,
/// so the resumed run lands where the branch state is. Revisions are left
/// alone: their own reconciler mints the replacement when the gate clears.
pub(super) fn queue_gated_execution(conn: &Connection, task: &Task, question: &OperatorQuestionView) -> Result<()> {
    if deps::gating_prereqs_for(conn, &task.id)?.is_empty() {
        return Ok(());
    }
    queue_continuation_execution(conn, task, question, ExecutionStatus::WaitingDependency)
}

/// Leave a `ready` execution behind for an answered task that nothing gates.
///
/// Recording an answer must not depend on starting the task: the asking run
/// has already ended, and nothing else mints a replacement after a terminal
/// run. This row is the schedulable continuation, so the scheduler admits it
/// under the ordinary pause and capacity rules whether or not the caller also
/// asked for an explicit start. Revisions are left to their own reconciler.
pub(super) fn queue_ready_execution(conn: &Connection, task: &Task, question: &OperatorQuestionView) -> Result<()> {
    queue_continuation_execution(conn, task, question, ExecutionStatus::Ready)
}

pub(crate) struct StopCardDesignRestart {
    pub(crate) allow_bound_pr: bool,
    pub(crate) require_queued: bool,
}

/// Whether answering this stop card may restart a PR-bound design.
/// Gated on the `design_plan_answer_restart` kill switch so turning it off
/// restores the previous behaviour (no bound-PR writer run and no refusal).
pub(crate) fn stop_card_design_restart_policy(
    conn: &Connection,
    task: &Task,
    question: &OperatorQuestionView,
) -> Result<StopCardDesignRestart> {
    let stop_card_design_restart = crate::declared_incomplete::is_decision(question)
        && task.kind == TaskKind::Design
        && crate::project_plans::design_plan_answer_restart_enabled(conn)?;
    let allow_bound_pr = if stop_card_design_restart && primary_pr_awaits_review(conn, &task.id)? {
        anyhow::ensure!(
            !crate::project_plans::has_live_revision_writer(conn, &task.id)?,
            "Cannot re-run design {} while a live revision is updating its PR.",
            task.id
        );
        true
    } else {
        false
    };
    Ok(StopCardDesignRestart {
        allow_bound_pr,
        require_queued: stop_card_design_restart,
    })
}

fn queue_continuation_execution(
    conn: &Connection,
    task: &Task,
    question: &OperatorQuestionView,
    status: ExecutionStatus,
) -> Result<()> {
    if execution_kind_for_work_item(conn, &task.id)? == ExecutionKind::RevisionImplementation {
        return Ok(());
    }
    let restart_policy = stop_card_design_restart_policy(conn, task, question)?;
    queue_continuation_for_execution_inner(
        conn,
        task,
        &question.execution_id,
        status,
        restart_policy.allow_bound_pr,
        restart_policy.require_queued,
    )
}

pub(crate) fn queue_continuation_for_execution(
    conn: &Connection,
    task: &Task,
    execution_id: &str,
    status: ExecutionStatus,
) -> Result<()> {
    queue_continuation_for_execution_inner(conn, task, execution_id, status, false, false)
}

pub(crate) fn queue_continuation_for_execution_inner(
    conn: &Connection,
    task: &Task,
    execution_id: &str,
    status: ExecutionStatus,
    allow_bound_pr_design_restart: bool,
    require_queued: bool,
) -> Result<()> {
    if !parking::upkeep_eligible(conn, &task.id)? {
        anyhow::ensure!(
            !require_queued,
            "Cannot queue a re-run for {} because it is not eligible for upkeep.",
            task.id
        );
        return Ok(());
    }
    let kind = execution_kind_for_work_item(conn, &task.id)?;
    // A design binds its PR before its plan is reviewed, so a returned plan
    // (or a stop-card re-run with no open revision) still needs a run.
    let primary_pr = primary_pr_awaits_review(conn, &task.id)?;
    let bound_pr_owes = primary_pr && crate::project_plans::bound_pr_owes_a_run(conn, &task.id)?;
    if primary_pr && !bound_pr_owes && !allow_bound_pr_design_restart {
        anyhow::ensure!(
            !require_queued,
            "Cannot queue a re-run for {} because it already has a bound PR.",
            task.id
        );
        return Ok(());
    }
    let Some(repo_remote_url) = resolve_repo_for_work_item(conn, &task.id)? else {
        // No execution can be minted without a repository. File the sticky
        // `repo_unresolved` attention directly (the reconciler would not: the
        // asking run is terminal). Once the repository resolves, the
        // reconciler sees the open attention and mints the continuation.
        let label = repo_unresolved_kind_label(conn, &task.id)?;
        record_repo_unresolved_attention(conn, &task.id, label)?;
        return Ok(());
    };
    if query_latest_execution_for_work_item(conn, &task.id)?.is_some_and(|execution| !execution.status.is_terminal()) {
        return Ok(());
    }
    let preferred = match (!execution_id.is_empty())
        .then(|| query_execution(conn, execution_id))
        .transpose()?
        .flatten()
        .filter(|asking| asking.work_item_id == task.id)
        .and_then(|asking| asking.preferred_workspace_id)
    {
        Some(ws) => Some(ws),
        None => blocked_workspace::blocked_workspace_predecessor(conn, &task.id, "")?
            .and_then(|prior| prior.preferred_workspace_id),
    };
    // Revisions never own a PR: stamp the chain-root URL so a Ready
    // continuation dispatched before reconcile still briefs the parent PR.
    // A design re-running on its own open PR also carries that PR URL so
    // dispatch positions the run on it.
    let pr_url = if kind == ExecutionKind::RevisionImplementation {
        get_chain_root_task(conn, &task.id)?
            .and_then(|root| root.pr_url)
            .filter(|url| !url.is_empty())
    } else if kind == ExecutionKind::ProjectDesign && (bound_pr_owes || allow_bound_pr_design_restart) {
        query_task(conn, &task.id)?
            .and_then(|t| t.pr_url)
            .filter(|url| !url.is_empty())
    } else {
        None
    };
    insert_execution(
        conn,
        CreateExecutionInput::builder()
            .work_item_id(&task.id)
            .kind(kind)
            .status(status)
            .repo_remote_url(repo_remote_url)
            .allow_dirty(preferred.is_some())
            .prefer_is_soft(preferred.is_some())
            .maybe_preferred_workspace_id(preferred)
            .maybe_pr_url(pr_url)
            .build(),
    )?;
    Ok(())
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct PrerequisiteNote<'a> {
    question: &'a OperatorQuestionView,
    prerequisite: &'a Task,
    created: bool,
    enabled_dispatch: bool,
    from_link: bool,
    origin: SplitOrigin,
    parked: bool,
    retired_question_ids: &'a [String],
    chain_labels: &'a [String],
    timestamp: &'a str,
    actor: &'a str,
}

pub(crate) fn human_confirmation_note(question: &str, prerequisite: &Task, timestamp: &str) -> String {
    format!(
        "\n\n---\n\n## Waiting for human confirmation ({timestamp})\n\nHuman confirmation was required for: {question}\n\nThis work waits for **{}**: {}\n\nThe prerequisite gets no worker. Completing it with a summary releases this work through its dependency. When this work resumes after completion, the condition has been confirmed; do not ask for it again.\n",
        prerequisite.name, prerequisite.description
    )
}

fn prerequisite_note_with_chain(input: PrerequisiteNote<'_>) -> String {
    let PrerequisiteNote {
        question,
        prerequisite,
        created,
        enabled_dispatch,
        from_link,
        origin,
        parked,
        retired_question_ids,
        chain_labels,
        timestamp,
        actor,
    } = input;
    if matches!(
        question.answer_type,
        boss_protocol::OperatorAnswerType::YesNoWait { .. }
    ) {
        return human_confirmation_note(&question.text, prerequisite, timestamp);
    }
    // The canonical id, never the friendly short id: a worker that quotes the
    // note in a commit or PR body must not trip the work-item-id leakage check.
    let label = format!("{} (`{}`)", prerequisite.name, prerequisite.id);
    let outcome = if chain_labels.len() >= 2 {
        "The ordered prerequisite tasks were created and the first pull request was scheduled for dispatch."
    } else if created {
        "The prerequisite task was created and scheduled for dispatch."
    } else if from_link && enabled_dispatch {
        "This task now waits for the named existing task, and that task has been scheduled for dispatch once its dependencies are satisfied."
    } else if from_link {
        "This task now waits for the named existing task."
    } else if enabled_dispatch {
        "An equivalent task already existed in the backlog with autostart off, so this task now links to it, and it has been scheduled for dispatch once its dependencies are satisfied."
    } else {
        "An equivalent open task already existed, so this task now links to it instead of creating a duplicate."
    };
    let wait = if parked {
        "This task now depends on it (a `blocks` dependency): it stays parked until the prerequisite is done, and it is then dispatched again. When you resume, assume the prerequisite's change is on `main`; do not redo its work here."
    } else {
        "This task kept its current status. Once the prerequisite completes, remaining work is scheduled as a revision on an open pull request, or as a new task with a new pull request if the original pull request has ended."
    };
    let chain_line = if chain_labels.len() >= 2 {
        format!("- **Ordered prerequisite chain:** {}\n", chain_labels.join(" → "))
    } else {
        String::new()
    };
    let retired_line = if retired_question_ids.is_empty() {
        String::new()
    } else {
        let ids = retired_question_ids
            .iter()
            .map(|id| format!("`{id}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let noun = if retired_question_ids.len() == 1 {
            "question"
        } else {
            "questions"
        };
        format!(
            "- **Retired earlier {noun}:** {ids} — retired automatically because this over-limit change was split into a prerequisite pull request.\n"
        )
    };
    match origin {
        SplitOrigin::OwnerApproved => {
            let author = crate::answer_blocks::AnswerAuthor::from_actor(actor);
            if author.is_human() {
                format!(
                    "\n\n---\n\n## Prerequisite approved by the repo owner ({timestamp})\n\n\
- **Prerequisite task:** {label}\n\
- **Why this task cannot proceed without it:** {}\n\
- **Asked by run:** `{}`\n\n\
The repo owner approved this. {outcome} {wait}\n",
                    question.explanation, question.execution_id
                )
            } else {
                format!(
                    "\n\n---\n\n## Prerequisite approved by {} ({timestamp})\n\n\
- **Prerequisite task:** {label}\n\
- **Answered by:** {} (`{actor}`)\n\
- **Why this task cannot proceed without it:** {}\n\
- **Asked by run:** `{}`\n\n\
{} approved this (not the repo owner). Do not cite repo owner approval in the PR body for this decision. {outcome} {wait}\n",
                    author.display_actor(),
                    author.display_actor(),
                    question.explanation,
                    question.execution_id,
                    author.display_actor_capitalized(),
                )
            }
        }
        SplitOrigin::OverLimitAuto => format!(
            "\n\n---\n\n## Over-limit change split automatically ({timestamp})\n\n\
- **Prerequisite task:** {label}\n\
{chain_line}- **Why this task cannot proceed without it:** {}\n\
- **Declared by run:** `{}`\n\
{retired_line}\n\
The change exceeded the file-count limit, so the first pull request was created as a prerequisite instead of asking whether to keep everything in one pull request. {outcome} {wait}\n",
            question.explanation, question.execution_id
        ),
    }
}

fn question_is_owner_only(
    conn: &Connection,
    proposal_id: Option<&str>,
    complete_item_on_yes: bool,
    question: &OperatorQuestion,
) -> Result<bool> {
    if complete_item_on_yes
        || matches!(
            question.answer_type,
            boss_protocol::OperatorAnswerType::PerItemChoice { .. }
        )
    {
        return Ok(true);
    }
    if let Some(pid) = proposal_id
        && let Some(payload) = conn
            .query_row(
                "SELECT payload_json FROM worker_proposals WHERE id = ?1",
                [pid],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        && !boss_protocol::run_done_answer_actions(&payload)
            .map_err(anyhow::Error::msg)?
            .is_empty()
    {
        return Ok(true);
    }
    Ok(false)
}

fn is_over_limit_split_question(question: &OperatorQuestion) -> bool {
    question.answer_type.over_limit_split().is_some()
        || question.answer_type.file_count_bypass().is_some()
        || boss_protocol::question_asks_over_limit_split(&question.text)
}

fn retire_questions_and_triage_for_auto_split(conn: &Connection, task_id: &str, now: &str) -> Result<Vec<String>> {
    retire_questions_and_triage_for_auto_split_except(conn, task_id, now, None, None)
}

fn retire_questions_and_triage_for_auto_split_except(
    conn: &Connection,
    task_id: &str,
    now: &str,
    exclude_active_event_id: Option<&str>,
    trigger_question_id: Option<&str>,
) -> Result<Vec<String>> {
    if !crate::gatekeeper_resolution::over_limit_split_guard_enabled(conn)? {
        return Ok(Vec::new());
    }
    let candidate_direct_questions = {
        let mut stmt = conn.prepare(
            "SELECT id, gatekeeper_event_id, proposal_id, question_json, complete_item_on_yes
               FROM operator_questions
              WHERE work_item_id = ?1
                AND status IN ('open', 'pending_gatekeeper')
                AND COALESCE(question_kind, 'worker') = 'worker'
              ORDER BY created_at ASC, id ASC",
        )?;
        stmt.query_map([task_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut direct_questions: Vec<(String, Option<String>)> = Vec::new();
    for (id, gk_event_id, proposal_id, q_json, complete_item_on_yes) in candidate_direct_questions {
        let Ok(parsed) = serde_json::from_str::<OperatorQuestion>(&q_json) else {
            continue;
        };
        if question_is_owner_only(conn, proposal_id.as_deref(), complete_item_on_yes, &parsed)? {
            continue;
        }
        if trigger_question_id == Some(id.as_str()) || is_over_limit_split_question(&parsed) {
            direct_questions.push((id, gk_event_id));
        }
    }

    let candidate_links = {
        let mut stmt = conn.prepare(
            "SELECT l.id, l.canonical_question_id, q.proposal_id, q.question_json, q.complete_item_on_yes
               FROM operator_question_links l
               JOIN operator_questions q ON q.id = l.canonical_question_id
              WHERE l.work_item_id = ?1
                AND l.status = 'open'
              ORDER BY l.created_at ASC, l.id ASC",
        )?;
        stmt.query_map([task_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut retired_links: Vec<(String, String)> = Vec::new();
    for (link_id, canonical_id, proposal_id, q_json, complete_item_on_yes) in candidate_links {
        let Ok(parsed) = serde_json::from_str::<OperatorQuestion>(&q_json) else {
            continue;
        };
        if question_is_owner_only(conn, proposal_id.as_deref(), complete_item_on_yes, &parsed)? {
            continue;
        }
        if trigger_question_id == Some(canonical_id.as_str()) || is_over_limit_split_question(&parsed) {
            retired_links.push((link_id, canonical_id));
        }
    }

    for (question_id, _) in &direct_questions {
        conn.execute(
            "UPDATE operator_questions
                SET status = 'withdrawn',
                    withdrawn_reason = ?2
              WHERE id = ?1
                AND status IN ('open', 'pending_gatekeeper')",
            params![question_id, OVER_LIMIT_AUTO_SPLIT_WITHDRAWN_REASON],
        )?;
    }
    for (link_id, _) in &retired_links {
        conn.execute(
            "UPDATE operator_question_links
                SET status = 'withdrawn',
                    withdrawn_reason = ?2,
                    resolved_at = COALESCE(resolved_at, ?3)
              WHERE id = ?1
                AND status = 'open'",
            params![link_id, OVER_LIMIT_AUTO_SPLIT_WITHDRAWN_REASON, now],
        )?;
    }

    let mut retired_ids = Vec::with_capacity(direct_questions.len() + retired_links.len());
    for (id, _) in &direct_questions {
        if !retired_ids.contains(id) {
            retired_ids.push(id.clone());
        }
    }
    for (_, canonical_id) in &retired_links {
        if !retired_ids.contains(canonical_id) {
            retired_ids.push(canonical_id.clone());
        }
    }

    if !retired_ids.is_empty() {
        let attention_groups = {
            let mut stmt = conn.prepare(
                "SELECT g.id, g.grouping_key
                   FROM attention_groups g
                  WHERE (g.source_task_id = ?1 OR g.association_task_id = ?1)
                    AND g.grouping_key LIKE 'worker_question|%'
                    AND g.state NOT IN ('actioned', 'dismissed')",
            )?;
            stmt.query_map([task_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (group_id, grouping_key) in attention_groups {
            if retired_ids.iter().any(|qid| grouping_key.ends_with(&format!("|{qid}"))) {
                crate::attentions::lifecycle::dismiss_group_in_tx(
                    conn,
                    &group_id,
                    OVER_LIMIT_AUTO_SPLIT_WITHDRAWN_REASON,
                    now,
                )?;
            }
        }
    }

    conn.execute(
        "UPDATE work_attention_items
            SET status = 'resolved',
                resolved_at = COALESCE(resolved_at, ?2)
          WHERE status = 'open'
            AND kind IN ('worker_escalation', 'worker_blocked')
            AND execution_id IN (SELECT id FROM work_executions WHERE work_item_id = ?1)",
        params![task_id, now],
    )?;

    conn.execute(
        "UPDATE gatekeeper_events
            SET state = 'resolved',
                disposition = 'question_withdrawn',
                resolved_at = ?2,
                decision_summary = ?3
          WHERE work_item_id = ?1
            AND (?4 IS NULL OR id != ?4)
            AND state IN ('queued', 'evaluating')
            AND trigger_kind IN (
                'effort_escalation',
                'live_blocked',
                'declared_blocked'
            )",
        params![
            task_id,
            now,
            OVER_LIMIT_AUTO_SPLIT_RETIREMENT_NOTE,
            exclude_active_event_id
        ],
    )?;

    for (question_id, gk_event_id) in &direct_questions {
        conn.execute(
            "UPDATE gatekeeper_events
                SET state = 'resolved',
                    disposition = 'question_withdrawn',
                    resolved_at = ?2,
                    decision_summary = ?3
              WHERE work_item_id = ?1
                AND (?4 IS NULL OR id != ?4)
                AND state IN ('queued', 'evaluating')
                AND trigger_kind IN ('operator_question', 'unparkable_question')
                AND (operator_question_id = ?5 OR (?6 IS NOT NULL AND id = ?6))",
            params![
                task_id,
                now,
                OVER_LIMIT_AUTO_SPLIT_RETIREMENT_NOTE,
                exclude_active_event_id,
                question_id,
                gk_event_id.as_deref()
            ],
        )?;
        conn.execute(
            "UPDATE gatekeeper_events
                SET decision_summary = CASE
                    WHEN COALESCE(decision_summary, '') = '' THEN ?3
                    WHEN instr(decision_summary, ?3) > 0 THEN decision_summary
                    ELSE decision_summary || char(10) || ?3
                END
              WHERE (result_question_id = ?1 OR (?2 IS NOT NULL AND id = ?2))
                AND state = 'resolved'",
            params![
                question_id,
                gk_event_id.as_deref(),
                OVER_LIMIT_AUTO_SPLIT_RETIREMENT_NOTE
            ],
        )?;
    }

    Ok(retired_ids)
}

/// Create the first PR of an over-limit split and, when the asking task can
/// park, wait on it. No question is stored and no file-count bypass is offered.
///
/// Terminal rows are left untouched (do not reopen them). Domain-blocked rows
/// get the prerequisite and a note without changing status. In-review parents
/// with an open PR keep their review lifecycle. The completion hook creates a
/// sequenced revision once the prerequisite settles; with that hook disabled,
/// the legacy path creates a waiting continuation here.
pub(super) fn auto_apply_over_limit_split_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    task: &Task,
    execution_id: &str,
    question: &OperatorQuestion,
    now: &str,
) -> Result<Option<LinkedPrerequisite>> {
    if task.deleted_at.is_some() || task.status.is_terminal() {
        return Ok(None);
    }
    let Some((name, brief, _)) = question.answer_type.over_limit_split() else {
        return Ok(None);
    };
    let answered_at = DateTime::from_timestamp(now.parse::<i64>()?, 0)
        .context("auto-split timestamp is outside the supported range")?;
    let view = OperatorQuestionView::builder()
        .id(format!("auto-split-{execution_id}"))
        .text(question.text.clone())
        .answer_type(question.answer_type.clone())
        .explanation(question.explanation.clone())
        .asked_at(now)
        .execution_id(execution_id)
        .build();
    let execution_kind = query_execution(conn, execution_id)?
        .map(|execution| execution.kind)
        .unwrap_or(ExecutionKind::TaskImplementation);
    let park = super::pr_flow::question_parkable(task, execution_kind);
    let retired_question_ids = retire_questions_and_triage_for_auto_split(conn, &task.id, now)?;
    let attribution = crate::task_status_audit::WriteAttribution {
        actor: LAST_STATUS_ACTOR_ENGINE,
        provenance: Some("over_limit_split"),
    };
    let linked = approve_in_tx(
        pending,
        conn,
        task,
        Approval::builder()
            .question(&view)
            .proposed((name, brief))
            .answered_at(answered_at)
            .now(now)
            .origin(SplitOrigin::OverLimitAuto)
            .park(park)
            .retired_question_ids(&retired_question_ids)
            .build(),
        attribution,
    )?;
    if !park
        && !crate::split_prerequisite_resume::enabled(conn)?
        && task.status == TaskStatus::InReview
        && task.pr_url.as_deref().is_some_and(|url| !url.is_empty())
    {
        let root = get_chain_root_task(conn, &task.id)?.unwrap_or_else(|| task.clone());
        let continuation = crate::revision_helpers::insert_revision_in_tx(
            conn,
            CreateRevisionInput::builder()
                .parent_task_id(&root.id)
                .description(format!(
                    "Finish the remainder of the over-limit change after '{name}' lands."
                ))
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
            &root.id,
            &root,
            LAST_STATUS_ACTOR_ENGINE,
            Some("over_limit_split"),
            split_trigger(TriggerSplitStep::Continuation, &task.id),
        )?;
        let continuation_id = continuation.id.clone();
        let prerequisite = query_task(conn, &linked.id)?.context("missing auto-split prerequisite")?;
        park_behind(
            pending,
            conn,
            &continuation,
            ParkBehind::builder()
                .question(&view)
                .prerequisite(&prerequisite)
                .created(false)
                .answered_at(answered_at)
                .now(now)
                .origin(SplitOrigin::OverLimitAuto)
                .build(),
            false,
            attribution,
        )?;
        tracing::info!(
            work_item_id = %task.id,
            prerequisite_id = %linked.id,
            continuation_id,
            "over-limit change split automatically; in-review parent kept, continuation waits"
        );
        return Ok(Some(linked));
    }
    if !park {
        // Keep the domain hold while making the prerequisite gate durable.
        deps::insert_edge(conn, &task.id, &linked.id, RELATION_BLOCKS, now)?;
    }
    tracing::info!(
        work_item_id = %task.id,
        prerequisite_id = %linked.id,
        created = linked.created,
        park,
        "over-limit change split automatically; no file-count bypass was offered"
    );
    Ok(Some(linked))
}

/// Summary of one created or linked prerequisite piece in an enacted split.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct EnactedSplitPieceSummary {
    pub id: String,
    pub short_id: Option<i64>,
    pub product_slug: Option<String>,
    pub name: String,
    pub created: bool,
    pub gated_on_name: Option<String>,
}

/// Result of enacting a 2-way or multi-piece over-limit split from gatekeeper triage.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct EnactedCoordinatorSplit {
    pub pieces: Vec<EnactedSplitPieceSummary>,
    pub original_id: String,
    pub original_short_id: Option<i64>,
    pub original_product_slug: Option<String>,
    pub original_name: String,
    pub retired_question_ids: Vec<String>,
    pub released_execution_ids: Vec<String>,
    pub minted_prerequisite_execution: bool,
}

impl EnactedSplitPieceSummary {
    pub(crate) fn markdown_link(&self) -> String {
        format_work_item_reveal_link(&self.name, &self.id, self.product_slug.as_deref(), self.short_id)
    }
}

impl EnactedCoordinatorSplit {
    pub(crate) fn original_markdown_link(&self) -> String {
        format_work_item_reveal_link(
            &self.original_name,
            &self.original_id,
            self.original_product_slug.as_deref(),
            self.original_short_id,
        )
    }
}

fn format_work_item_reveal_link(name: &str, id: &str, product_slug: Option<&str>, short_id: Option<i64>) -> String {
    match (product_slug.filter(|s| !s.is_empty()), short_id) {
        (Some(slug), Some(short)) => format!("[{name}](boss-work-item://reveal/{slug}/{}{short}) (`{id}`)", 'T'),
        (None, Some(short)) => format!("[{name}](boss-work-item://reveal/{}{short}) (`{id}`)", 'T'),
        _ => format!("{name} (`{id}`)"),
    }
}

fn contains_short_work_item_id(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word.starts_with(['T', 'P']) && word.len() > 1 && word[1..].bytes().all(|b| b.is_ascii_digit()))
}

/// Enact a 2-way or multi-piece over-limit split designed by the background
/// coordinator inside the active gatekeeper transaction.
pub(crate) fn enact_coordinator_over_limit_split_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    event: &boss_protocol::GatekeeperEvent,
    plan: &boss_protocol::GatekeeperSplitPlan,
    now: &str,
) -> Result<EnactedCoordinatorSplit> {
    use crate::gatekeeper_guard::{ACTOR, refuse};
    use boss_protocol::GatekeeperRefusal as Refusal;

    if !crate::gatekeeper_resolution::over_limit_split_guard_enabled(tx)? {
        return Err(refuse(
            Refusal::HumanOnly,
            "Background coordinator over-limit split enactment is disabled (`gatekeeper_over_limit_split_guard` is off).",
        ));
    }
    if plan.file_count_limit == 0 || plan.projected_file_count <= plan.file_count_limit {
        return Err(refuse(
            Refusal::InvalidResolution,
            "Over-limit split requires projected_file_count > file_count_limit (> 0).",
        ));
    }
    if plan.prerequisites.is_empty() || plan.prerequisites.len() > 8 {
        return Err(refuse(
            Refusal::InvalidResolution,
            "Over-limit split requires between 1 and 8 ordered prerequisite pieces.",
        ));
    }
    let initial_task = query_task(tx, &event.work_item_id)?
        .filter(|t| t.deleted_at.is_none())
        .ok_or_else(|| refuse(Refusal::Scope, "The target item is unavailable."))?;
    if initial_task.status.is_terminal() {
        return Err(refuse(
            Refusal::InvalidResolution,
            "Cannot split an already-closed item.",
        ));
    }
    if initial_task
        .description
        .contains("## Over-limit change split automatically")
        && !deps::gating_prereqs_for(tx, &initial_task.id)?.is_empty()
    {
        return Err(refuse(
            Refusal::InvalidResolution,
            "This item was already split into an active prerequisite pull request.",
        ));
    }

    let mut seen_names = std::collections::HashSet::new();
    seen_names.insert(initial_task.name.trim().to_ascii_lowercase());
    for piece in &plan.prerequisites {
        let trimmed_name = piece.name.trim();
        let trimmed_desc = piece.description.trim();
        if trimmed_name.is_empty()
            || trimmed_name.len() > 256
            || trimmed_desc.is_empty()
            || trimmed_desc.len() > 32 * 1024
        {
            return Err(refuse(
                Refusal::InvalidResolution,
                "Each split piece must have a nonempty name (at most 256 bytes) and standalone description (at most 32 KiB).",
            ));
        }
        if piece.effort == Some(boss_protocol::EffortLevel::Max) {
            return Err(refuse(Refusal::HumanOnly, "Maximum effort requires the repo owner."));
        }
        if !seen_names.insert(trimmed_name.to_ascii_lowercase()) {
            return Err(refuse(
                Refusal::InvalidResolution,
                "Each split piece must have a distinct name different from the original item.",
            ));
        }
        if contains_short_work_item_id(trimmed_name) || contains_short_work_item_id(trimmed_desc) {
            return Err(refuse(
                Refusal::InvalidResolution,
                "Use canonical task ids or PR references, never internal short ids in split descriptions.",
            ));
        }
    }
    if let Some(rem) = plan.remaining_description.as_deref()
        && (rem.len() > 32 * 1024 || contains_short_work_item_id(rem))
    {
        return Err(refuse(
            Refusal::InvalidResolution,
            "remaining_description must be at most 32 KiB and must not contain internal short ids.",
        ));
    }

    // Cancel any live or queued unsplit executions on the target item before
    // parking it behind the new prerequisite chain, preserving workspace preference.
    let unfinished_execs = {
        let mut stmt = tx.prepare(
            "SELECT id, status FROM work_executions WHERE work_item_id = ?1 ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([&initial_task.id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, raw_status) = row?;
            let status: ExecutionStatus = raw_status.parse().map_err(anyhow::Error::msg)?;
            if !status.is_terminal() {
                out.push((id, status));
            }
        }
        out
    };
    let retired_question_ids = retire_questions_and_triage_for_auto_split_except(
        tx,
        &initial_task.id,
        now,
        Some(&event.id),
        event.operator_question_id.as_deref(),
    )?;
    let mut released_execution_ids = Vec::new();
    let cancel_provenance = boss_protocol::CancelProvenance::engine(
        boss_protocol::CancelSource::DependencyBlock,
        ACTOR,
        "work item split into ordered prerequisite pull requests",
    );
    for (exec_id, status) in &unfinished_execs {
        if status.is_live() {
            let _ = exec_tail::preserve_execution_workspace_preference(tx, exec_id)?;
        }
        super::executions_runs::cancel_execution_in_tx_with_provenance(
            tx,
            pending,
            exec_id,
            CancelExecutionOpts::default(),
            Some(&cancel_provenance),
            &DecisionAuditContext::default(),
        )?;
        if status.is_live() {
            tx.execute(
                "UPDATE work_runs
                    SET status = 'cancelled',
                        finished_at = COALESCE(finished_at, ?2),
                        result_summary = COALESCE(result_summary, 'cancelled for over-limit prerequisite split')
                  WHERE execution_id = ?1 AND finished_at IS NULL",
                params![exec_id, now],
            )?;
            released_execution_ids.push(exec_id.clone());
        }
    }

    let task = query_task(tx, &initial_task.id)?.context("missing split target task")?;
    let product_slug: Option<String> = tx
        .query_row("SELECT slug FROM products WHERE id = ?1", [&task.product_id], |row| {
            row.get(0)
        })
        .optional()?;
    let answered_at =
        DateTime::from_timestamp(now.parse::<i64>()?, 0).context("split timestamp is outside the supported range")?;
    let execution_id_for_note = if !event.execution_id.is_empty() {
        event.execution_id.as_str()
    } else {
        unfinished_execs
            .last()
            .map(|(id, _)| id.as_str())
            .unwrap_or(event.id.as_str())
    };
    let execution_kind = (!event.execution_id.is_empty())
        .then(|| query_execution(tx, &event.execution_id))
        .transpose()?
        .flatten()
        .map(|e| e.kind)
        .unwrap_or(ExecutionKind::TaskImplementation);
    let park = super::pr_flow::question_parkable(&task, execution_kind);
    let total_pieces = plan.prerequisites.len() + 1;
    let explanation = format!(
        "Projected footprint is {} files against the {}-file limit; split into {} ordered pull requests along capability boundaries.",
        plan.projected_file_count, plan.file_count_limit, total_pieces
    );
    let view = OperatorQuestionView::builder()
        .id(format!("coord-split-{}", event.id))
        .text("Split over-limit change into ordered prerequisite pull requests")
        .answer_type(boss_protocol::OperatorAnswerType::YesNo)
        .explanation(explanation)
        .asked_at(now)
        .execution_id(execution_id_for_note)
        .build();
    let attribution = crate::task_status_audit::WriteAttribution {
        actor: ACTOR,
        provenance: Some(&event.id),
    };

    let mut enacted_pieces: Vec<(Task, bool, Option<String>)> = Vec::with_capacity(plan.prerequisites.len());
    let mut minted_prerequisite_execution = false;

    for (idx, piece) in plan.prerequisites.iter().enumerate() {
        let name = piece.name.trim();
        let prev = enacted_pieces.last().map(|(p, _, _)| p.clone());
        let description = if let Some(ref prev_task) = prev {
            format!(
                "{}\n\n---\n\n## Prerequisite context\n\n\
                 This task is piece {} of {} in an ordered split and depends on {} (`{}`). \
                 When this task runs, assume that prerequisite's changes have already landed on `main`.",
                piece.description.trim(),
                idx + 1,
                total_pieces,
                prev_task.name,
                prev_task.id
            )
        } else {
            piece.description.trim().to_owned()
        };
        let (mut prereq, created) = match find_equivalent_open_task(tx, &task, name)? {
            Some(existing) => {
                let edited_by_operator: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM gatekeeper_event_operator_edits WHERE gatekeeper_event_id = ?1 AND work_item_id = ?2)",
                    params![event.id, existing.id],
                    |row| row.get(0),
                )?;
                if edited_by_operator {
                    return Err(refuse(
                        Refusal::SupersededByOperator,
                        "A human or interactive coordinator edit to the prerequisite target superseded this event.",
                    ));
                }
                (existing, false)
            }
            None => {
                let inserted = if let Some(project_id) = &task.project_id {
                    insert_task_in_tx_as_actor_with_provenance(
                        tx,
                        CreateTaskInput::builder()
                            .product_id(&task.product_id)
                            .project_id(project_id)
                            .name(name)
                            .description(description)
                            .maybe_effort_level(piece.effort)
                            .maybe_repo_remote_url(task.repo_remote_url.clone())
                            .created_via(CREATED_VIA_ENGINE_AUTO)
                            .force_duplicate(true)
                            .build(),
                        attribution.actor,
                        attribution.provenance,
                        split_trigger(TriggerSplitStep::FileLimitSplit, &task.id),
                    )?
                } else {
                    insert_chore_in_tx_as_actor_with_provenance(
                        tx,
                        CreateChoreInput::builder()
                            .product_id(task.product_id.clone())
                            .name(name)
                            .description(description)
                            .maybe_effort_level(piece.effort)
                            .maybe_repo_remote_url(task.repo_remote_url.clone())
                            .created_via(CREATED_VIA_ENGINE_AUTO)
                            .force_duplicate(true)
                            .build(),
                        attribution.actor,
                        attribution.provenance,
                        split_trigger(TriggerSplitStep::FileLimitSplit, &task.id),
                    )?
                };
                (inserted, true)
            }
        };

        if let Some(ref prev_task) = prev
            && (prereq.id == prev_task.id || deps::would_create_cycle(tx, &prereq.id, &prev_task.id)?)
        {
            return Err(refuse(
                Refusal::InvalidResolution,
                "Split prerequisite chain would form a dependency cycle.",
            ));
        }
        if idx + 1 == plan.prerequisites.len()
            && (prereq.id == task.id || deps::would_create_cycle(tx, &task.id, &prereq.id)?)
        {
            return Err(refuse(
                Refusal::InvalidResolution,
                "Linking the final split prerequisite to the asking item would form a dependency cycle.",
            ));
        }

        order_project_prerequisites(tx, &task, &prereq, now)?;

        if let Some(ref prev_task) = prev {
            let basis = attribution.basis("enact_split_chain");
            let op = crate::task_status_audit::begin_operation_on(tx)?;
            if !prereq.autostart {
                crate::task_status_audit::execute(
                    tx,
                    &basis,
                    attribution.actor,
                    "UPDATE tasks SET autostart = 1, updated_at = ?2 WHERE id = ?1",
                    params![prereq.id, now],
                )?;
            }
            let (_, reaped) = add_dependency_edge_in_tx(pending, tx, &prereq.id, &prev_task.id, RELATION_BLOCKS, now)?;
            if let Some(reaped_exec) = reaped
                && !released_execution_ids.contains(&reaped_exec.id)
            {
                released_execution_ids.push(reaped_exec.id);
            }
            prereq = query_task(tx, &prereq.id)?.context("missing chained prerequisite")?;
            let chain_view = OperatorQuestionView::builder()
                .id(format!("coord-split-chain-{}-{idx}", event.id))
                .text("Ordered prerequisite chain")
                .answer_type(boss_protocol::OperatorAnswerType::YesNo)
                .explanation("")
                .asked_at(now)
                .execution_id("")
                .build();
            queue_gated_execution(tx, &prereq, &chain_view)?;
            stamp_answered_waiting(tx, &prereq.id)?;
            op.end()?;
            enacted_pieces.push((prereq, created, Some(prev_task.name.clone())));
        } else {
            let owns_pr = prereq.pr_url.as_deref().is_some_and(|url| !url.is_empty());
            if !owns_pr {
                if !prereq.autostart {
                    let basis = attribution.basis("enact_split_head");
                    crate::task_status_audit::execute(
                        tx,
                        &basis,
                        attribution.actor,
                        "UPDATE tasks SET autostart = 1, updated_at = ?2 WHERE id = ?1",
                        params![prereq.id, now],
                    )?;
                    prereq = query_task(tx, &prereq.id)?.context("missing head prerequisite")?;
                }
                if parking::upkeep_eligible(tx, &prereq.id)?
                    && query_latest_execution_for_work_item(tx, &prereq.id)?.is_none_or(|e| e.status.is_terminal())
                {
                    if !deps::gating_prereqs_for(tx, &prereq.id)?.is_empty() {
                        queue_gated_execution(tx, &prereq, &view)?;
                    } else if resolve_repo_for_work_item(tx, &prereq.id)?.is_some() {
                        request_execution_in_tx_with_live_check(
                            pending,
                            tx,
                            RequestExecutionInput::builder()
                                .work_item_id(&prereq.id)
                                .audit_actor(attribution.actor)
                                .maybe_audit_basis(attribution.provenance.map(str::to_owned))
                                .build(),
                            |_| false,
                        )?;
                        minted_prerequisite_execution = true;
                    }
                }
            }
            prereq = query_task(tx, &prereq.id)?.context("missing head prerequisite")?;
            enacted_pieces.push((prereq, created, None));
        }
    }

    let chain_labels: Vec<String> = enacted_pieces
        .iter()
        .map(|(p, _, _)| format!("{} (`{}`)", p.name, p.id))
        .collect();
    let (last_prereq, last_created, _) = enacted_pieces.last().expect("nonempty prerequisites");
    park_behind(
        pending,
        tx,
        &task,
        ParkBehind::builder()
            .question(&view)
            .prerequisite(last_prereq)
            .created(*last_created)
            .answered_at(answered_at)
            .now(now)
            .origin(SplitOrigin::OverLimitAuto)
            .park(park)
            .retired_question_ids(&retired_question_ids)
            .chain_labels(&chain_labels)
            .maybe_remaining_description(plan.remaining_description.as_deref())
            .build(),
        false,
        attribution,
    )?;

    // The run that raised the over-limit signal may already have ended.
    let cancelled = unfinished_execs.iter().map(|(id, _)| id.as_str());
    for exec_id in cancelled.chain([event.execution_id.as_str()]) {
        crate::churn_split_exemption::record_in_tx(tx, exec_id, &last_prereq.id, now)?;
    }

    if !park
        && !crate::split_prerequisite_resume::enabled(tx)?
        && task.status == TaskStatus::InReview
        && task.pr_url.as_deref().is_some_and(|url| !url.is_empty())
    {
        let root = get_chain_root_task(tx, &task.id)?.unwrap_or_else(|| task.clone());
        let continuation = crate::revision_helpers::insert_revision_in_tx(
            tx,
            CreateRevisionInput::builder()
                .parent_task_id(&root.id)
                .description(format!(
                    "Finish the remainder of the over-limit change after '{}' lands.",
                    last_prereq.name
                ))
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
            &root.id,
            &root,
            attribution.actor,
            attribution.provenance,
            split_trigger(TriggerSplitStep::Continuation, &task.id),
        )?;
        park_behind(
            pending,
            tx,
            &continuation,
            ParkBehind::builder()
                .question(&view)
                .prerequisite(last_prereq)
                .created(false)
                .answered_at(answered_at)
                .now(now)
                .origin(SplitOrigin::OverLimitAuto)
                .chain_labels(&chain_labels)
                .build(),
            false,
            attribution,
        )?;
    } else if !park {
        deps::insert_edge(tx, &task.id, &last_prereq.id, RELATION_BLOCKS, now)?;
    }

    for (p, _, _) in &enacted_pieces {
        stage_task_board_change(pending, tx, &p.id)?;
    }
    stage_task_board_change(pending, tx, &task.id)?;

    let pieces = enacted_pieces
        .into_iter()
        .map(|(p, created, gated_on_name)| EnactedSplitPieceSummary {
            id: p.id,
            short_id: p.short_id,
            product_slug: product_slug.clone(),
            name: p.name,
            created,
            gated_on_name,
        })
        .collect();

    Ok(EnactedCoordinatorSplit {
        pieces,
        original_id: task.id,
        original_short_id: task.short_id,
        original_product_slug: product_slug,
        original_name: task.name,
        retired_question_ids,
        released_execution_ids,
        minted_prerequisite_execution,
    })
}

/// Apply an over-limit split under a SAVEPOINT. On error, roll back to the
/// savepoint and return `Ok(None)` so the caller can still terminalize the
/// execution and fall through to the question path.
pub(super) fn try_auto_apply_over_limit_split(
    pending: &mut PendingEvents,
    tx: &mut rusqlite::Transaction<'_>,
    task: &Task,
    execution_id: &str,
    question: &OperatorQuestion,
    now: &str,
) -> Result<Option<LinkedPrerequisite>> {
    if question.answer_type.over_limit_split().is_none() {
        return Ok(None);
    }
    let mut auto_pending = PendingEvents::new();
    let savepoint = tx.savepoint()?;
    match auto_apply_over_limit_split_in_tx(&mut auto_pending, &savepoint, task, execution_id, question, now) {
        Ok(linked) => {
            savepoint.commit()?;
            pending.append(auto_pending);
            Ok(linked)
        }
        Err(err) => {
            drop(savepoint);
            tracing::error!(
                work_item_id = %task.id,
                execution_id,
                error = %err,
                "over-limit auto-split failed; falling through to the question path"
            );
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_note_avoids_internal_vocabulary_in_every_outcome() {
        let (_tmp, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let prerequisite = crate::test_support::create_test_chore(&db, product.id.clone(), "Fix the shared fixture");
        let question = OperatorQuestionView::builder()
            .id("question-1")
            .text("Create the prerequisite?")
            .answer_type(boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
                name: "Fix the shared fixture".to_owned(),
                brief: "Fix the shared fixture on main.".to_owned(),
                file_count_bypass: None,
                option_labels: None,
                existing_id: None,
                existing_pr: None,
            })
            .explanation("CI cannot go green until the fixture is fixed on main.")
            .asked_at("2026-10-23")
            .execution_id("exec_example")
            .build();
        // created; linked with dispatch enabled; already linked; named-existing link.
        for (created, enabled_dispatch, from_link) in [
            (true, false, false),
            (false, true, false),
            (false, false, false),
            (false, false, true),
            (false, true, true),
        ] {
            let render = |origin, parked, retired_question_ids: &[String]| {
                prerequisite_note_with_chain(PrerequisiteNote {
                    question: &question,
                    prerequisite: &prerequisite,
                    created,
                    enabled_dispatch,
                    from_link,
                    origin,
                    parked,
                    retired_question_ids,
                    chain_labels: &[],
                    timestamp: "2026-10-23T00:00:00Z",
                    actor: boss_protocol::LAST_STATUS_ACTOR_HUMAN,
                })
            };
            let note = render(SplitOrigin::OwnerApproved, true, &[]);
            crate::prose_vocabulary::assert_no_forbidden_prose("prerequisite approval note", &note);
            assert!(note.contains("## Prerequisite approved by the repo owner (2026-10-23T00:00:00Z)"));
            let auto = render(SplitOrigin::OverLimitAuto, true, &[]);
            crate::prose_vocabulary::assert_no_forbidden_prose("over-limit auto-split note", &auto);
            assert!(auto.contains("## Over-limit change split automatically (2026-10-23T00:00:00Z)"));
            assert!(!auto.contains("Bypass limit"));
            assert!(!auto.contains("Retired earlier question"));
            let retired = vec!["oq_retired_alpha".to_owned(), "oq_retired_beta".to_owned()];
            let auto_with_retired = render(SplitOrigin::OverLimitAuto, true, &retired[..1]);
            crate::prose_vocabulary::assert_no_forbidden_prose(
                "over-limit auto-split note with retired question",
                &auto_with_retired,
            );
            assert!(auto_with_retired.contains("- **Retired earlier question:** `oq_retired_alpha`"));
            let auto_with_two_retired = render(SplitOrigin::OverLimitAuto, true, &retired);
            crate::prose_vocabulary::assert_no_forbidden_prose(
                "over-limit auto-split note with retired questions",
                &auto_with_two_retired,
            );
            assert!(
                auto_with_two_retired
                    .contains("- **Retired earlier questions:** `oq_retired_alpha`, `oq_retired_beta`")
            );
            let chain = vec![
                "Add storage columns (`task_alpha`)".to_owned(),
                "Expose protocol fields (`task_beta`)".to_owned(),
            ];
            let auto_chain = prerequisite_note_with_chain(PrerequisiteNote {
                question: &question,
                prerequisite: &prerequisite,
                created,
                enabled_dispatch,
                from_link,
                origin: SplitOrigin::OverLimitAuto,
                parked: true,
                retired_question_ids: &retired[..1],
                chain_labels: &chain,
                timestamp: "2026-10-23T00:00:00Z",
                actor: boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            });
            crate::prose_vocabulary::assert_no_forbidden_prose("over-limit multi-piece chain note", &auto_chain);
            assert!(auto_chain.contains("- **Ordered prerequisite chain:** Add storage columns (`task_alpha`) → Expose protocol fields (`task_beta`)"));
            let unparked = render(SplitOrigin::OverLimitAuto, false, &[]);
            crate::prose_vocabulary::assert_no_forbidden_prose("over-limit auto-split note in review", &unparked);
            assert!(unparked.contains("This task kept its current status"));
            if from_link {
                assert!(note.contains("This task now waits for the named existing task"));
                assert!(!note.contains("instead of creating a duplicate"));
            }
        }
    }

    #[test]
    fn try_auto_apply_rolls_back_a_description_guard_or_timestamp_error() {
        let (_tmp, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let task = crate::test_support::create_test_chore(&db, product.id.clone(), "Too many files");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET description = ?2 WHERE id = ?1",
                rusqlite::params![task.id, "x".repeat(501)],
            )
            .unwrap();
        let other = crate::test_support::create_test_product(&db);
        let foreign = db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&other.id)
                    .name("Other product project")
                    .no_design_task(true)
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let execution = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&task.id)
                    .kind(ExecutionKind::TaskImplementation)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let question = OperatorQuestion {
            text: "Split this 48-file change (limit 30) by landing 'Extract the first capability' first.".into(),
            answer_type: boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
                name: "Extract the first capability".into(),
                brief: "Land the first PR.".into(),
                file_count_bypass: Some(boss_protocol::FileCountBypassSpec::new(48, 30)),
                option_labels: None,
                existing_id: None,
                existing_pr: None,
            },
            explanation: "Context:\n48 files, limit 30.\nRecommendation:\nSplit.".into(),
        };
        let mut conn = db.connect().unwrap();
        let mut tx = conn.transaction().unwrap();
        let task = query_task(&tx, &task.id).unwrap().unwrap();
        let mut pending = PendingEvents::new();
        let parse_err = try_auto_apply_over_limit_split(
            &mut pending,
            &mut tx,
            &task,
            &execution.id,
            &question,
            "not-a-unix-timestamp",
        )
        .unwrap();
        assert!(parse_err.is_none(), "a failed auto-split must not look applied");

        // A foreign-product project fails after the prerequisite insert, so
        // the savepoint has to roll that write back.
        tx.execute(
            "UPDATE tasks SET project_id = ?2 WHERE id = ?1",
            rusqlite::params![task.id, foreign.id],
        )
        .unwrap();
        let task = query_task(&tx, &task.id).unwrap().unwrap();
        let linked =
            try_auto_apply_over_limit_split(&mut pending, &mut tx, &task, &execution.id, &question, "1733011200")
                .unwrap();
        assert!(linked.is_none(), "a failed auto-split must not look applied");
        tx.commit().unwrap();
        drop(conn);
        let created: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM tasks WHERE name = 'Extract the first capability'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(created, 0, "the savepoint must roll back the prerequisite");
        assert_eq!(
            query_task(&db.connect().unwrap(), &task.id)
                .unwrap()
                .unwrap()
                .description
                .len(),
            501
        );
    }
}
