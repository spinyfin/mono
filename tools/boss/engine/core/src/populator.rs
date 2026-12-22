//! The **Populator** — the auto-populate orchestration triggered when a
//! project's `kind = 'design'` PR merges.
//!
//! See `tools/boss/docs/designs/auto-populate-project-tasks-on-design-pr-merge.md`
//! (project P783) §1 "Trigger & idempotency" and the architecture overview.
//! This module is task 7 of that design: the orchestrator that wires the
//! sibling components — the idempotency ledger ([`crate::work::planner_runs`]),
//! the live doc fetch ([`boss_design_doc_fetcher`]), the Planner
//! ([`crate::planner`]), the validation layer ([`boss_engine_planner_validation`]),
//! and the Materializer ([`crate::materializer`]) — into one fail-safe pass:
//!
//! ```text
//!   claim → pre-seeded check → fetch → plan → validate → apply → audit → surface
//! ```
//!
//! ## The Populator is *a* caller of the Planner, not the Planner
//!
//! It performs no inference itself; it owns steps 1, 2, 4, 5, 6, 7 of the
//! design (idempotency, fetch, validate, apply, audit, surface) and delegates
//! step 3 (infer) to the Planner. The two side-effecting network steps (doc
//! fetch + LLM plan) are injected behind [`PopulatorSteps`] so the whole
//! orchestration is unit-testable with an in-memory DB and no network.
//!
//! ## The cardinal rule: one state-mutating step
//!
//! The only step that writes task rows is the single Materializer
//! transaction. Every failure mode before that commit leaves the project
//! exactly as it was (design task `done`, pointer set, zero tasks created)
//! and records a terminal `planner_runs` outcome plus an attention item so
//! the operator — who cannot watch the run — learns what happened.
//!
//! ## Idempotency
//!
//! The first action is to *claim* the project by inserting a `planner_runs`
//! row (`outcome = 'running'`) whose UNIQUE-per-project partial index makes
//! concurrent triggers, poller restarts, and manual retries all safe: exactly
//! one populate per project. A claim conflict → clean skip.
//!
//! ## Production wiring
//!
//! The merge poller's `mark_merged` calls [`enqueue_from_merge`], which spawns
//! the pass on a background task (the poller must not block on a multi-second
//! LLM call). The api-key/network capability is *installed once at engine
//! startup* via [`install`]; contexts that never install it (the merge-poller
//! unit tests, non-server callers) no-op the spawn, so no test reaches the
//! network. This mirrors the process-wide `OnceLock` client pattern already
//! used by [`crate::planner`] and [`crate::live_status`].

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;

use boss_protocol::{
    CreateAttentionInput, DocRef, FrontendEvent, PLANNER_OUTCOME_DOC_MISSING, PLANNER_OUTCOME_FETCH_FAILED,
    PLANNER_OUTCOME_NO_BREAKDOWN, PLANNER_OUTCOME_PLANNER_FAILED, PLANNER_OUTCOME_REJECTED_CYCLE,
    PLANNER_OUTCOME_REJECTED_INVALID_BREAKDOWN, PLANNER_OUTCOME_REJECTED_TOO_MANY, PLANNER_OUTCOME_SKIPPED_PRE_SEEDED,
    PLANNER_OUTCOME_STAGED, PlannerInput, PlannerOutput, PlannerRun, ProductContext, ProjectContext, TaskBrief,
    TaskKind, WorkItem,
};

use crate::materializer::Materializer;
use crate::planner::{PLANNER_MODEL, Planner, PlannerOutcome};
use crate::utility_model::{UtilityAttribution, UtilityModel, UtilityTask};
use crate::work::{ClaimPlannerRunInput, PlannerRunPatch, WorkDb};
use boss_design_doc_fetcher::{DocFetchOutcome, fetch_design_doc};
use boss_engine_planner_validation::{ValidationResult, validate};
use boss_execution_contracts::ExecutionPublisher;

mod pre_seed;
mod stored_plan;

pub use boss_engine_planner_validation::DEFAULT_MAX_TASKS;
pub use stored_plan::PLANNER_MODEL_PROJECT_PLAN;

/// `caller` value stamped on `planner_runs` rows this module claims.
/// Distinguishes trigger-initiated populates from operator / replan callers
/// in the audit ledger.
pub const CALLER_MERGE_TRIGGER: &str = "merge_trigger";

/// `caller` value stamped on `planner_runs` rows claimed by the operator
/// command (`boss project plan <project>` / `--dry-run` preview / replan).
pub const CALLER_OPERATOR: &str = "operator";

/// Stable `group_key` prefix for the `followup`-kind attention group the
/// Populator raises against the design task. Explicit (rather than the
/// default `followup|{task_id}` derivation) so a populate outcome never
/// collapses into — or reopens — a group formed by the design worker's own
/// follow-up proposals or structured-output artifact on the same task; the
/// two are unrelated sources.
pub const ATTENTION_GROUP_KEY_PREFIX: &str = "followup|populate";

/// Fallback ref when the project's `design_doc_branch` pointer is unset. The
/// design doc has merged, so it lives on the default branch.
const DEFAULT_DOC_REF: &str = "main";

// ---------------------------------------------------------------------------
// Trigger context
// ---------------------------------------------------------------------------

/// Everything the merge trigger knows when a design PR merges — captured at
/// the `mark_merged` call site and carried into the (possibly background)
/// pass. The design doc pointer itself is *not* carried here; it is read
/// fresh from the project inside [`Populator::run`] (the merge trigger has
/// already written it via `design_detector::on_design_pr_merged`), so the
/// Populator always fetches from the authoritative merged pointer.
#[derive(Debug, Clone)]
pub struct PopulateContext {
    pub project_id: String,
    pub product_id: String,
    /// The `kind = 'design'` task whose PR merged. Recorded on the
    /// `planner_runs` row and used as the attention item's target.
    pub design_task_id: String,
    /// For logging / provenance only.
    pub pr_url: String,
}

// ---------------------------------------------------------------------------
// Injected side effects (fetch + plan)
// ---------------------------------------------------------------------------

/// The two network-touching steps of a populate, injected so the
/// orchestration is testable without GitHub or Anthropic. Production uses
/// [`LivePopulatorSteps`]; tests use a fake returning canned outcomes.
#[async_trait]
pub trait PopulatorSteps: Send + Sync {
    /// Fetch the design doc live from GitHub at the merged ref.
    async fn fetch_doc(&self, repo_remote_url: &str, doc_path: &str, git_ref: &str) -> DocFetchOutcome;

    /// Run the Planner (LLM inference) over the assembled input.
    async fn plan(&self, input: &PlannerInput) -> PlannerOutcome;

    /// [`Self::plan`], with the call's spend charged to `owner_task_id`. Steps
    /// that record no spend keep the default.
    async fn plan_for_task(&self, _owner_task_id: &str, input: &PlannerInput) -> PlannerOutcome {
        self.plan(input).await
    }

    /// The model [`Self::plan`] will run on. Recorded on the `planner_runs`
    /// audit row *before* the (slow) call, so it has to be askable separately
    /// from making the call. Defaults to the pinned model, which is what every
    /// test fake wants.
    fn plan_model(&self) -> String {
        PLANNER_MODEL.to_owned()
    }

    /// Whether `background_coordinator` is enabled for this populate pass.
    /// Defaults to `false`, matching the flag's default state.
    fn background_coordinator_enabled(&self) -> bool {
        false
    }

    /// Whether `stored_plan_merge_validation` is enabled for this populate
    /// pass. Defaults to `true`, matching the flag's default state.
    fn stored_plan_merge_validation_enabled(&self) -> bool {
        true
    }

    /// Whether `planner_mechanical_refactor_file_count_bypass` is enabled.
    /// Defaults to `true`, matching the flag's default state.
    fn mechanical_refactor_file_count_bypass_enabled(&self) -> bool {
        true
    }
}

/// Production [`PopulatorSteps`]: real `gh api` fetch + real utility-model call.
pub struct LivePopulatorSteps {
    /// The engine's utility-model provider, captured from config at engine
    /// startup. A provider that resolves no credential degrades the plan step
    /// to [`PlannerOutcome::NoApiKey`] with no network call, exactly as
    /// `live_status` degrades.
    pub utility: Arc<dyn UtilityModel>,
    /// Live value of the `background_coordinator` feature flag.
    pub background_coordinator_enabled: bool,
    /// Live value of the `stored_plan_merge_validation` feature flag.
    pub stored_plan_merge_validation_enabled: bool,
    /// Live value of the `planner_mechanical_refactor_file_count_bypass` flag.
    pub mechanical_refactor_file_count_bypass_enabled: bool,
}

#[async_trait]
impl PopulatorSteps for LivePopulatorSteps {
    async fn fetch_doc(&self, repo_remote_url: &str, doc_path: &str, git_ref: &str) -> DocFetchOutcome {
        fetch_design_doc(repo_remote_url, doc_path, git_ref).await
    }

    async fn plan(&self, input: &PlannerInput) -> PlannerOutcome {
        Planner::plan(self.utility.as_ref(), &UtilityAttribution::unattributed(), input).await
    }

    async fn plan_for_task(&self, owner_task_id: &str, input: &PlannerInput) -> PlannerOutcome {
        let attribution = UtilityAttribution::for_task(owner_task_id);
        Planner::plan(self.utility.as_ref(), &attribution, input).await
    }

    /// Report the model the provider actually resolved, so the audit row is
    /// truthful when an operator has overridden `BOSS_UTILITY_MODEL_PLANNER`.
    /// Falls back to the pinned default when no credential resolves — the run
    /// is about to fail anyway, and recording the default is more useful than
    /// recording nothing.
    fn plan_model(&self) -> String {
        self.utility
            .resolve(UtilityTask::Planner)
            .map(|call| call.model)
            .unwrap_or_else(|_| PLANNER_MODEL.to_owned())
    }

    fn background_coordinator_enabled(&self) -> bool {
        self.background_coordinator_enabled
    }

    fn stored_plan_merge_validation_enabled(&self) -> bool {
        self.stored_plan_merge_validation_enabled
    }

    fn mechanical_refactor_file_count_bypass_enabled(&self) -> bool {
        self.mechanical_refactor_file_count_bypass_enabled
    }
}

// ---------------------------------------------------------------------------
// Outcome
// ---------------------------------------------------------------------------

/// The terminal result of one [`Populator::run`] pass. Mirrors the
/// `planner_runs.outcome` recorded for the run, so tests can assert the pass
/// took the expected branch. `run_id` is `None` only when no row was claimed
/// (a claim conflict or a claim error).
#[derive(Debug, PartialEq, Eq)]
pub enum PopulateOutcome {
    /// A prior live `planner_runs` row already exists — another trigger,
    /// poller restart, or manual retry owns (or already completed) this
    /// project. Clean skip, nothing written.
    SkippedAlreadyPopulated,
    /// The project already has implementation tasks (operator pre-seeded).
    /// Refuse-not-merge; attention item raised.
    SkippedPreSeeded { existing: usize, tasks: Vec<String> },
    /// The design doc had no task-breakdown section. Clean no-op.
    NoBreakdown,
    /// A breakdown section was present but yielded no tasks. No-op.
    EmptyBreakdown,
    /// Proposal exceeded the cap; rejected whole (never truncated).
    RejectedTooMany { count: usize, max: usize },
    /// Proposal's graph was cyclic, or referenced an unknown/duplicate
    /// handle. Rejected whole.
    RejectedBadGraph { reason: String },
    /// The design doc's author-declared breakdown failed footprint
    /// validation, or the planner output did not match those entries.
    RejectedInvalidBreakdown { reason: String },
    /// The stored project plan was submitted for a different design PR than
    /// the one currently bound to the design task.
    RejectedStalePlan,
    /// The design doc pointer is unset or the file 404'd at the merged ref.
    DocMissing,
    /// The doc fetch exhausted its retries (transient GitHub / transport).
    FetchFailed,
    /// GitHub traffic is paused. The claimed `planner_runs` row was
    /// released without a terminal outcome. Automatic merge-triggered
    /// populates surface a follow-up attention naming the manual
    /// `boss project plan <project>` command to run after traffic resumes.
    Deferred,
    /// The Planner failed (no API key, API error, transport, or schema-
    /// invalid output) after its own bounded retry.
    PlannerFailed { detail: String },
    /// Tasks were created (staged, `autostart = false`) and graph-wired.
    Staged {
        created: usize,
        edges: usize,
        /// Proposed tasks skipped because a non-deleted task with the same
        /// name already existed in the project (dedup, not an error).
        skipped: usize,
        low_confidence: bool,
    },
    /// An internal DB error prevented the pass from claiming or completing.
    Errored,
}

impl PopulateOutcome {
    /// Short tag for logs.
    pub fn tag(&self) -> &'static str {
        match self {
            PopulateOutcome::SkippedAlreadyPopulated => "skipped_already_populated",
            PopulateOutcome::SkippedPreSeeded { .. } => "skipped_pre_seeded",
            PopulateOutcome::NoBreakdown => "no_breakdown",
            PopulateOutcome::EmptyBreakdown => "empty_breakdown",
            PopulateOutcome::RejectedTooMany { .. } => "rejected_too_many",
            PopulateOutcome::RejectedBadGraph { .. } => "rejected_cycle",
            PopulateOutcome::RejectedInvalidBreakdown { .. } => "rejected_invalid_breakdown",
            PopulateOutcome::RejectedStalePlan => "rejected_stale_plan",
            PopulateOutcome::DocMissing => "doc_missing",
            PopulateOutcome::FetchFailed => "fetch_failed",
            PopulateOutcome::Deferred => "deferred",
            PopulateOutcome::PlannerFailed { .. } => "planner_failed",
            PopulateOutcome::Staged { .. } => "staged",
            PopulateOutcome::Errored => "errored",
        }
    }
}

/// Result of [`Populator::attempt_plan`] — the gather → fetch → plan →
/// validate steps shared by a claimed run ([`Populator::run_claimed`]) and a
/// read-only preview ([`Populator::preview`]). `Terminal` bundles everything
/// [`Populator::finish`] needs (the caller decides whether to actually
/// persist the patch and raise the attention item, or discard it for a
/// preview); `Valid` is a proposal ready for [`Populator::apply_and_stage`]
/// (or, for a preview, just for display).
enum PlanAttempt {
    Terminal {
        outcome: PopulateOutcome,
        patch: PlannerRunPatch,
        title: &'static str,
        body: String,
    },
    /// GitHub traffic is paused. Release the claim without a terminal
    /// outcome; the automatic caller surfaces the manual recovery command.
    Deferred { message: String },
    Valid {
        output: PlannerOutput,
        low_confidence: bool,
    },
}

/// Result of [`Populator::preview`] (`boss project plan --dry-run`). Mirrors
/// [`PopulateOutcome`]'s branches but nothing was written — this is a report
/// of what a real run would do.
#[derive(Debug)]
pub enum PreviewOutcome {
    /// A live planner run already exists for this project (`running`,
    /// `staged`, or `applied`); a real run would skip. `outcome` is the live
    /// row's current outcome tag.
    AlreadyPopulated { outcome: String },
    /// The project already has implementation tasks; a real run without
    /// `--force` would refuse.
    PreSeeded { existing: usize, tasks: Vec<String> },
    /// One of the fetch/plan/validate failure or no-op outcomes a real run
    /// could hit, reported without writing anything. `message` is the
    /// human-readable explanation a real run would also raise as an
    /// attention item.
    Terminal { outcome: PopulateOutcome, message: String },
    /// A valid proposal — what a real run would materialize.
    Valid {
        output: PlannerOutput,
        low_confidence: bool,
    },
}

// ---------------------------------------------------------------------------
// The orchestrator
// ---------------------------------------------------------------------------

/// Parameters for [`Populator::attempt_plan`].
#[derive(bon::Builder)]
struct AttemptPlanParams<'a> {
    project_id: &'a str,
    product_id: &'a str,
    design_task_id: Option<&'a str>,
    project_tasks: &'a [(String, String, String)],
    run_id: Option<&'a str>,
    max_tasks: usize,
    force: bool,
}

/// The Populator. A zero-sized entry point; the pass holds no state.
pub struct Populator;

impl Populator {
    /// Run one populate pass for the project named in `ctx`.
    ///
    /// This is the fully-testable core: `steps` injects the two network
    /// operations, `db` is any [`WorkDb`] (an in-memory one in tests), and
    /// `max_tasks` is the guardrail cap. Returns the [`PopulateOutcome`] that
    /// mirrors the recorded `planner_runs.outcome`.
    ///
    /// Ordering matches design §"Architecture overview":
    ///
    /// 1. **Claim** the project (`planner_runs` insert). Conflict → skip.
    /// 2. **Pre-seeded check** — existing implementation tasks require an
    ///    approved stored plan or an explicit operator `--force`.
    /// 3. **Gather context** — project, product, existing task names, and the
    ///    merged design-doc pointer.
    /// 4. **Fetch** the doc live at the merged ref.
    /// 5. **Plan** (the one LLM step).
    /// 6. **Validate** the structured proposal.
    /// 7. **Apply** via the Materializer (the single write transaction).
    /// 8. **Audit + surface** — update the `planner_runs` row and raise an
    ///    attention item.
    pub async fn run(
        db: &WorkDb,
        steps: &dyn PopulatorSteps,
        ctx: &PopulateContext,
        max_tasks: usize,
        publisher: &dyn ExecutionPublisher,
    ) -> PopulateOutcome {
        Self::run_with_force(db, steps, ctx, max_tasks, CALLER_MERGE_TRIGGER, false, publisher).await
    }

    /// Generalization of [`Self::run`] used by every caller (design §2
    /// "Reusability"): the merge trigger (`run`, always `caller =
    /// "merge_trigger"`, `force = false`) and the operator command
    /// (`run_operator`, `caller = "operator"`, `force` from `--force`).
    ///
    /// `caller` is stamped on the claimed `planner_runs` row. `force`
    /// bypasses the pre-seeded refusal — the Materializer's `(name,
    /// project_id)` dedup makes a forced re-populate additive, never
    /// destructive, so bypassing the refusal is safe.
    pub async fn run_with_force(
        db: &WorkDb,
        steps: &dyn PopulatorSteps,
        ctx: &PopulateContext,
        max_tasks: usize,
        caller: &str,
        force: bool,
        publisher: &dyn ExecutionPublisher,
    ) -> PopulateOutcome {
        // 1. Idempotency claim. The UNIQUE-per-project partial index makes
        //    this the circuit breaker: at most one live row per project.
        let run = match db.claim_planner_run(ClaimPlannerRunInput {
            project_id: &ctx.project_id,
            product_id: &ctx.product_id,
            design_task_id: Some(&ctx.design_task_id),
            caller,
        }) {
            Ok(Some(run)) => run,
            Ok(None) => {
                tracing::info!(
                    project_id = %ctx.project_id,
                    pr_url = %ctx.pr_url,
                    "populator: skipped — project already has a live planner run (already populated or in flight)",
                );
                return PopulateOutcome::SkippedAlreadyPopulated;
            }
            Err(err) => {
                tracing::warn!(project_id = %ctx.project_id, ?err, "populator: failed to claim planner run");
                return PopulateOutcome::Errored;
            }
        };
        let run_id = run.id.clone();

        // From here every early return either records a terminal outcome on the
        // claimed row or, when GitHub traffic is paused, deletes the claim.
        // Both release the idempotency gate for a later re-plan.
        match Self::run_claimed(db, steps, ctx, &run, max_tasks, force, publisher).await {
            Ok(outcome) => outcome,
            Err(err) => {
                // Internal DB error after the claim. Record it so the row is
                // not stranded `running`.
                tracing::warn!(project_id = %ctx.project_id, run_id = %run_id, ?err, "populator: internal error");
                let _ = db.update_planner_run(
                    &run_id,
                    PlannerRunPatch::builder()
                        .outcome(PLANNER_OUTCOME_PLANNER_FAILED)
                        .result_summary(format!("internal error: {err}"))
                        .build(),
                );
                Self::publish_planner_run_changed(publisher, ctx).await;
                PopulateOutcome::Errored
            }
        }
    }

    /// Whether a project task's kind counts as evidence of operator
    /// pre-seeding for the [`Self::preview`] / [`Self::run_claimed`] refusal
    /// gate. Excludes `design` (the project's own auto-created design task)
    /// and `revision` (review-revision tasks belong to the design task's own
    /// PR chain, not to operator-added implementation work) — everything
    /// else (`project_task`, `investigation`, `task`, `chore`, `followup`)
    /// counts.
    fn is_pre_seed_kind(kind: &str) -> bool {
        kind != TaskKind::Design.as_str() && kind != TaskKind::Revision.as_str()
    }

    /// Resolve a project's `kind = 'design'` task id — every project has
    /// exactly one, auto-created at `ordinal = 0` when the project is
    /// created. Used by [`Self::run_operator`] to build the same
    /// [`PopulateContext`] shape the merge trigger builds, so operator-
    /// initiated runs get an attention-item target and a
    /// `planner_runs.design_task_id` audit column just like trigger runs.
    fn design_task_id_for_project(db: &WorkDb, product_id: &str, project_id: &str) -> anyhow::Result<String> {
        db.list_tasks(product_id, Some(project_id), None, false)?
            .into_iter()
            .find(|t| t.kind == TaskKind::Design)
            .map(|t| t.id)
            .ok_or_else(|| anyhow::anyhow!("project {project_id} has no design task"))
    }

    /// Operator entry point for `boss project plan <project> [--force]`
    /// (design §2 "Reusability" #2). Resolves the project's product and
    /// design task, builds the [`PopulateContext`] the merge trigger would
    /// have built, and runs the identical pipeline with `caller =
    /// "operator"`.
    pub async fn run_operator(
        db: &WorkDb,
        steps: &dyn PopulatorSteps,
        project_id: &str,
        max_tasks: usize,
        force: bool,
        publisher: &dyn ExecutionPublisher,
    ) -> anyhow::Result<PopulateOutcome> {
        let project = db.get_project(project_id)?;
        let design_task_id = Self::design_task_id_for_project(db, &project.product_id, project_id)?;
        let ctx = PopulateContext {
            project_id: project_id.to_owned(),
            product_id: project.product_id.clone(),
            design_task_id,
            pr_url: "n/a (operator-invoked `boss project plan`)".to_owned(),
        };
        Ok(Self::run_with_force(db, steps, &ctx, max_tasks, CALLER_OPERATOR, force, publisher).await)
    }

    /// Read-only preview for `boss project plan <project> --dry-run`
    /// (design §2 "Reusability" #2). Runs the same gather → fetch → plan →
    /// validate steps a real run would, but never claims the `planner_runs`
    /// idempotency gate and never applies — nothing is written. `force`
    /// mirrors the real run's flag so a combined `--dry-run --force`
    /// previews what a forced apply would produce instead of reporting the
    /// pre-seeded refusal.
    pub async fn preview(
        db: &WorkDb,
        steps: &dyn PopulatorSteps,
        project_id: &str,
        max_tasks: usize,
        force: bool,
    ) -> anyhow::Result<PreviewOutcome> {
        if let Some(run) = db.live_planner_run_for_project(project_id)? {
            return Ok(PreviewOutcome::AlreadyPopulated { outcome: run.outcome });
        }

        let project = db.get_project(project_id)?;
        let product_id = project.product_id.clone();
        let force = force || Self::approved_plan_allows_existing(db, project_id, None)?;
        let project_tasks = db.list_project_task_briefs(project_id)?;
        let existing_impl = project_tasks
            .iter()
            .filter(|(_, _, kind)| Self::is_pre_seed_kind(kind))
            .count();
        if existing_impl > 0 && !force {
            return Ok(PreviewOutcome::PreSeeded {
                existing: existing_impl,
                tasks: Self::pre_seed_task_names(&project_tasks),
            });
        }

        match Self::attempt_plan(
            db,
            steps,
            AttemptPlanParams::builder()
                .project_id(project_id)
                .product_id(&product_id)
                .project_tasks(&project_tasks)
                .max_tasks(max_tasks)
                .force(force)
                .build(),
        )
        .await?
        {
            PlanAttempt::Terminal { outcome, body, .. } => Ok(PreviewOutcome::Terminal { outcome, message: body }),
            PlanAttempt::Deferred { message } => Ok(PreviewOutcome::Terminal {
                outcome: PopulateOutcome::Deferred,
                message,
            }),
            PlanAttempt::Valid {
                output, low_confidence, ..
            } => Ok(PreviewOutcome::Valid { output, low_confidence }),
        }
    }

    /// The body after a successful claim. Split out so the claim path can map
    /// any propagated error to a recorded `planner_failed` row.
    async fn run_claimed(
        db: &WorkDb,
        steps: &dyn PopulatorSteps,
        ctx: &PopulateContext,
        run: &PlannerRun,
        max_tasks: usize,
        force: bool,
        publisher: &dyn ExecutionPublisher,
    ) -> anyhow::Result<PopulateOutcome> {
        let run_id = run.id.as_str();
        // 2. Approved plans may include existing prerequisites or rows that
        //    already exist. Let validation check the combined graph and the
        //    Materializer deduplicate names, just as for an operator retry.
        let force = force || Self::approved_plan_allows_existing(db, &ctx.project_id, Some(&ctx.design_task_id))?;
        let project_tasks = db.list_project_task_briefs(&ctx.project_id)?;
        let existing_impl = project_tasks
            .iter()
            .filter(|(_, _, kind)| Self::is_pre_seed_kind(kind))
            .count();
        if existing_impl > 0 && !force {
            let n = existing_impl;
            let task_names = Self::pre_seed_task_names(&project_tasks);
            let tasks = task_names.join(", ");
            tracing::info!(
                project_id = %ctx.project_id,
                existing = n,
                "populator: refusing — project already has implementation task(s) (pre-seeded)",
            );
            Self::finish(
                db,
                ctx,
                run_id,
                PlannerRunPatch::builder()
                    .outcome(PLANNER_OUTCOME_SKIPPED_PRE_SEEDED)
                    .result_summary(format!("refused: project already has {n} implementation task(s): {tasks}"))
                    .build(),
                "Auto-populate skipped: project already has tasks",
                format!(
                    "Skipped auto-populate: existing implementation tasks: {tasks}. \
                     No approved stored plan is eligible to merge with these tasks under the current feature flags. \
                     Inspect `boss project plan <project> --dry-run --force` before retrying with `--force`. \
                     A stored plan is reused without re-planning; only projects without a stored plan invoke the planner."
                ),
                publisher,
            )
            .await;
            return Ok(PopulateOutcome::SkippedPreSeeded {
                existing: n,
                tasks: task_names,
            });
        }

        // 3-6. Gather context, consume stored project plan (or fall back to
        // doc fetch + LLM planner), and validate — shared with the operator's
        // dry-run preview ([`Self::preview`]).
        match Self::attempt_plan(
            db,
            steps,
            AttemptPlanParams::builder()
                .project_id(&ctx.project_id)
                .product_id(&ctx.product_id)
                .design_task_id(&ctx.design_task_id)
                .project_tasks(&project_tasks)
                .run_id(run_id)
                .max_tasks(max_tasks)
                .force(force)
                .build(),
        )
        .await?
        {
            PlanAttempt::Terminal {
                outcome,
                patch,
                title,
                body,
            } => {
                Self::finish(db, ctx, run_id, patch, title, body, publisher).await;
                Ok(outcome)
            }
            PlanAttempt::Deferred { message } => {
                tracing::info!(
                    project_id = %ctx.project_id,
                    message,
                    "populator: GitHub traffic is paused; releasing claim without a terminal outcome"
                );
                if let Err(err) = db.delete_planner_run(run_id) {
                    tracing::warn!(
                        project_id = %ctx.project_id,
                        run_id,
                        ?err,
                        "populator: failed to release claimed planner run after GitHub pause"
                    );
                }
                Self::publish_planner_run_changed(publisher, ctx).await;
                if run.caller == CALLER_MERGE_TRIGGER {
                    Self::surface_deferred(db, ctx, publisher, &message).await;
                }
                Ok(PopulateOutcome::Deferred)
            }
            PlanAttempt::Valid { output, low_confidence } => {
                Self::apply_and_stage(db, ctx, run_id, &output, low_confidence, publisher).await
            }
        }
    }

    /// 3-6. Consume a stored project plan directly when one exists
    /// (short-circuiting the GitHub doc fetch and LLM Planner); otherwise
    /// gather project/product context, fetch the design doc live, run the
    /// Planner, and validate the structured proposal. Shared by the
    /// claimed-run path ([`Self::run_claimed`], `run_id = Some(..)` so
    /// progress is persisted to the `planner_runs` row before the slow LLM
    /// call) and the read-only preview path ([`Self::preview`], `run_id =
    /// None` so nothing is written). Performs no claim, no pre-seeded check,
    /// and no apply — those are the caller's responsibility.
    async fn attempt_plan(
        db: &WorkDb,
        steps: &dyn PopulatorSteps,
        params: AttemptPlanParams<'_>,
    ) -> anyhow::Result<PlanAttempt> {
        // 3. Stored structured project plan (deterministic source of truth).
        //    When a design task has submitted a project plan, materialisation
        //    uses ONLY that stored plan once editorial review has approved it —
        //    never an unapproved plan, and never an LLM fallback that bypasses
        //    editorial review. Invalid stored plans fail loudly and never fall
        //    back to LLM document parsing.
        let stored_plan = match params.design_task_id {
            Some(id) => db.project_plan_for_design_task(id)?,
            None => db.project_plan_for_project(params.project_id)?,
        };
        if let Some(record) = stored_plan {
            tracing::info!(
                project_id = params.project_id,
                design_task_id = %record.design_task_id,
                entries = record.plan.entries.len(),
                edges = record.plan.edges.len(),
                "populator: consuming stored project plan deterministically",
            );
            return Self::attempt_stored_project_plan(
                db,
                &params,
                &record,
                steps.background_coordinator_enabled(),
                steps.stored_plan_merge_validation_enabled(),
                steps.mechanical_refactor_file_count_bypass_enabled(),
            );
        }

        tracing::warn!(
            project_id = params.project_id,
            design_task_id = params.design_task_id.unwrap_or("<none>"),
            "populator: no stored project plan found; falling back to legacy LLM document parsing",
        );

        let AttemptPlanParams {
            project_id,
            product_id,
            project_tasks,
            run_id,
            max_tasks,
            design_task_id,
            ..
        } = params;

        // 3b. Gather context for legacy design docs without a stored plan. The
        //     design-doc pointer was written by `on_design_pr_merged` before
        //     this pass; read it back.
        let project = db.get_project(project_id)?;
        let product = db.get_product(product_id)?;

        let Some(doc_path) = project.design_doc_path.clone() else {
            tracing::warn!(project_id, "populator: project has no design_doc_path pointer");
            return Ok(PlanAttempt::Terminal {
                outcome: PopulateOutcome::DocMissing,
                patch: PlannerRunPatch::builder()
                    .outcome(PLANNER_OUTCOME_DOC_MISSING)
                    .result_summary("project has no design_doc_path pointer")
                    .build(),
                title: "Auto-populate failed: no design doc pointer",
                body: "The design PR merged but no design-doc path was recorded for this project, so the \
                       planner has nothing to read. Set the pointer and re-run `boss project plan <project>`."
                    .to_owned(),
            });
        };

        // Repo the doc lives in: the design-doc pointer's repo (which may be a
        // docs-site override) if set, else the product's primary repo.
        let repo_remote_url = project
            .design_doc_repo_remote_url
            .clone()
            .or_else(|| product.as_ref().and_then(|p| p.repo_remote_url.clone()));
        let Some(repo_remote_url) = repo_remote_url else {
            tracing::warn!(project_id, "populator: no repo_remote_url to fetch the doc from");
            return Ok(PlanAttempt::Terminal {
                outcome: PopulateOutcome::DocMissing,
                patch: PlannerRunPatch::builder()
                    .outcome(PLANNER_OUTCOME_DOC_MISSING)
                    .result_summary("no repo_remote_url resolvable for the design doc")
                    .build(),
                title: "Auto-populate failed: no repo for design doc",
                body: "The design PR merged but neither the project's design-doc pointer nor its product \
                       resolves to a repository URL, so the planner cannot fetch the doc."
                    .to_owned(),
            });
        };
        let git_ref = project
            .design_doc_branch
            .clone()
            .unwrap_or_else(|| DEFAULT_DOC_REF.to_owned());

        let doc_ref = DocRef {
            repo_remote_url: repo_remote_url.clone(),
            git_ref: git_ref.clone(),
            path: doc_path.clone(),
        };
        let doc_ref_summary = format!("{repo_remote_url}|{git_ref}|{doc_path}");

        // 4. Fetch the doc live at the merged ref.
        let doc = match steps.fetch_doc(&repo_remote_url, &doc_path, &git_ref).await {
            DocFetchOutcome::Content(text) => text,
            DocFetchOutcome::DocMissing => {
                tracing::warn!(project_id, doc_path, git_ref, "populator: design doc 404 at merged ref");
                return Ok(PlanAttempt::Terminal {
                    outcome: PopulateOutcome::DocMissing,
                    patch: PlannerRunPatch::builder()
                        .outcome(PLANNER_OUTCOME_DOC_MISSING)
                        .doc_ref(doc_ref_summary.clone())
                        .result_summary(format!("design doc not found at {git_ref}: {doc_path}"))
                        .build(),
                    title: "Auto-populate failed: design doc not found",
                    body: format!(
                        "The design doc `{doc_path}` was not found at `{git_ref}` when the planner \
                         tried to read it (it may have moved after merge). No tasks were created. \
                         Re-run `boss project plan <project>` once the path is correct."
                    ),
                });
            }
            DocFetchOutcome::FetchFailed { reason } => {
                tracing::warn!(project_id, reason, "populator: doc fetch failed");
                return Ok(PlanAttempt::Terminal {
                    outcome: PopulateOutcome::FetchFailed,
                    patch: PlannerRunPatch::builder()
                        .outcome(PLANNER_OUTCOME_FETCH_FAILED)
                        .doc_ref(doc_ref_summary.clone())
                        .result_summary(format!("doc fetch failed: {reason}"))
                        .build(),
                    title: "Auto-populate failed: could not fetch design doc",
                    body: format!(
                        "The planner could not fetch the design doc from GitHub after retries \
                         ({reason}). No tasks were created. Re-run `boss project plan <project>` \
                         once GitHub is reachable."
                    ),
                });
            }
            DocFetchOutcome::Paused => {
                tracing::info!(
                    project_id,
                    "populator: GitHub traffic is paused; deferring auto-populate"
                );
                return Ok(PlanAttempt::Deferred {
                    message: "GitHub traffic is paused; run `boss project plan <project>` to populate manually after traffic resumes."
                        .to_owned(),
                });
            }
        };

        let footprints = match crate::planner::validate_breakdown_footprints(
            &doc,
            boss_engine_planner_validation::footprint::TaskFootprintValidationOptions {
                allow_mechanical_refactor_file_count_bypass: steps.mechanical_refactor_file_count_bypass_enabled(),
            },
        ) {
            Ok(footprints) => footprints,
            Err(reason) => return Ok(Self::bad_breakdown_attempt(reason)),
        };

        // Assemble the Planner input. Existing task names are a dedup hint;
        // design tasks are excluded (the merged design already exists, and the
        // Planner must never re-propose it). Filtering on `kind != design`
        // drops the design task without needing its id.
        let existing_tasks: Vec<TaskBrief> = project_tasks
            .iter()
            .filter(|(_, _, kind)| kind != TaskKind::Design.as_str())
            .map(|(id, name, _)| TaskBrief {
                id: id.clone(),
                name: name.clone(),
            })
            .collect();
        let input_summary = format!(
            "doc_len={} chars, project={}, product={}, existing_tasks={}, max_tasks={}",
            doc.len(),
            project.slug,
            product.as_ref().map(|p| p.slug.as_str()).unwrap_or("?"),
            existing_tasks.len(),
            max_tasks,
        );

        let planner_input = PlannerInput::builder()
            .design_doc(doc)
            .design_doc_ref(doc_ref)
            .project(ProjectContext {
                id: project.id.clone(),
                name: project.name.clone(),
                slug: project.slug.clone(),
                description: project.description.clone(),
                goal: project.goal.clone(),
            })
            .product(ProductContext {
                id: product_id.to_owned(),
                slug: product.as_ref().map(|p| p.slug.clone()).unwrap_or_default(),
                name: product.as_ref().map(|p| p.name.clone()).unwrap_or_default(),
                repo_remote_url,
            })
            .existing_tasks(existing_tasks)
            .max_tasks(max_tasks)
            .build();

        // Record what we're about to send before the (slow) LLM call, so the
        // audit row is informative even if the process dies mid-call. Skipped
        // entirely for a dry-run preview (`run_id = None`) — nothing is
        // written for a preview.
        if let Some(run_id) = run_id {
            let _ = db.update_planner_run(
                run_id,
                PlannerRunPatch::builder()
                    .doc_ref(doc_ref_summary.clone())
                    .model(steps.plan_model())
                    .input_summary(input_summary)
                    .build(),
            );
        }

        // 5. Plan (the one LLM step).
        // Spend is the design task's when the trigger names one; a preview has none.
        let plan_outcome = match design_task_id {
            Some(owner) => steps.plan_for_task(owner, &planner_input).await,
            None => steps.plan(&planner_input).await,
        };
        let mut output = match plan_outcome {
            PlannerOutcome::Success(output) => output,
            failure => {
                let detail = failure.detail();
                tracing::warn!(project_id, outcome = failure.tag(), detail, "populator: planner failed");
                return Ok(PlanAttempt::Terminal {
                    outcome: PopulateOutcome::PlannerFailed {
                        detail: format!("planner {}: {detail}", failure.tag()),
                    },
                    patch: PlannerRunPatch::builder()
                        .outcome(PLANNER_OUTCOME_PLANNER_FAILED)
                        .result_summary(format!("planner {}: {detail}", failure.tag()))
                        .build(),
                    title: "Auto-populate failed: planner error",
                    body: format!(
                        "The planner could not produce a task graph ({detail}). No tasks were \
                         created. Re-run `boss project plan <project>` (configure ANTHROPIC_API_KEY \
                         first if that is the cause)."
                    ),
                });
            }
        };

        if let Err(reason) = crate::planner::attach_task_footprints(&mut output, &footprints) {
            return Ok(Self::bad_breakdown_attempt(reason));
        }

        // Persist the raw structured output + rationale + effort audit before
        // validating, so the operator can always read exactly what the model
        // proposed (design §"Durable audit trail"). Skipped for a preview.
        if let Some(run_id) = run_id {
            let raw_output = serde_json::to_string(&output).unwrap_or_else(|e| format!("<unserializable: {e}>"));
            let _ = db.update_planner_run(
                run_id,
                PlannerRunPatch::builder()
                    .raw_output(raw_output)
                    .notes(output.notes.clone())
                    .effort_audit(output.effort_audit.join("\n"))
                    .build(),
            );
        }

        // 6. Validate the structured proposal.
        Ok(Self::validate_plan_output(output, max_tasks))
    }

    /// Deterministically validate and prepare a stored [`boss_protocol::ProjectPlanRecord`]
    /// for materialisation. Uses the shared rollout policy in [`WorkDb`]:
    /// refuses any unapproved plan when editorial review applies (flag on, or
    /// an active review event / verdict exists) without calling the LLM
    /// planner, while allowing flag-off and pre-existing rows on completed
    /// designs to materialise deterministically.
    fn attempt_stored_project_plan(
        db: &WorkDb,
        params: &AttemptPlanParams<'_>,
        stored: &boss_protocol::ProjectPlanRecord,
        background_coordinator_enabled: bool,
        stored_plan_merge_validation_enabled: bool,
        mechanical_refactor_file_count_bypass_enabled: bool,
    ) -> anyhow::Result<PlanAttempt> {
        use boss_protocol::ProjectPlanReviewStatus;
        if db.project_plan_requires_editorial_approval(stored, background_coordinator_enabled)? {
            let round = stored.review.round.max(1);
            let reason = match stored.review.status {
                ProjectPlanReviewStatus::Pending => format!(
                    "stored project plan for design task {} is still pending background coordinator editorial review (round {round})",
                    stored.design_task_id
                ),
                ProjectPlanReviewStatus::ChangesRequested => {
                    let findings = if stored.review.findings.is_empty() {
                        stored
                            .review
                            .summary
                            .as_deref()
                            .unwrap_or("unresolved editorial review findings")
                            .to_owned()
                    } else {
                        stored.review.findings.join("; ")
                    };
                    format!(
                        "stored project plan for design task {} has unresolved editorial review findings (round {round}): {findings}",
                        stored.design_task_id
                    )
                }
                ProjectPlanReviewStatus::Escalated => format!(
                    "stored project plan for design task {} was escalated for an owner decision after reaching the editorial review cap (round {round})",
                    stored.design_task_id
                ),
                ProjectPlanReviewStatus::Approved => unreachable!(),
            };
            tracing::warn!(
                project_id = params.project_id,
                %reason,
                "populator: refusing to materialize unapproved stored project plan"
            );
            return Ok(PlanAttempt::Terminal {
                outcome: PopulateOutcome::RejectedInvalidBreakdown { reason: reason.clone() },
                patch: PlannerRunPatch::builder()
                    .outcome(PLANNER_OUTCOME_REJECTED_INVALID_BREAKDOWN)
                    .model(PLANNER_MODEL_PROJECT_PLAN)
                    .result_summary(format!("refused: {reason}"))
                    .build(),
                title: "Auto-populate refused: project plan awaiting editorial approval",
                body: format!(
                    "No tasks were created. Materialisation uses only an approved stored project plan: {reason}."
                ),
            });
        }

        stored_plan::attempt_stored_project_plan(
            db,
            params,
            stored,
            stored_plan_merge_validation_enabled,
            mechanical_refactor_file_count_bypass_enabled,
        )
    }

    fn validate_plan_output(output: PlannerOutput, max_tasks: usize) -> PlanAttempt {
        match validate(&output, max_tasks) {
            ValidationResult::NoBreakdown => PlanAttempt::Terminal {
                outcome: PopulateOutcome::NoBreakdown,
                patch: PlannerRunPatch::builder()
                    .outcome(PLANNER_OUTCOME_NO_BREAKDOWN)
                    .result_summary("no task-breakdown section in the doc")
                    .build(),
                title: "Auto-populate: no task breakdown found",
                body: "The design doc for this project had no implementation task-breakdown section, \
                       so no tasks were created. Plan manually, or add a breakdown and re-run \
                       `boss project plan <project>`."
                    .to_owned(),
            },
            ValidationResult::EmptyBreakdown => PlanAttempt::Terminal {
                outcome: PopulateOutcome::EmptyBreakdown,
                patch: PlannerRunPatch::builder()
                    .outcome(PLANNER_OUTCOME_NO_BREAKDOWN)
                    .result_summary("breakdown section present but no tasks extracted")
                    .build(),
                title: "Auto-populate: empty task breakdown",
                body: "The planner found a task-breakdown section but extracted no tasks from it. \
                       No tasks were created. Re-run `boss project plan <project>` or plan manually."
                    .to_owned(),
            },
            ValidationResult::RejectedTooMany { count, max } => PlanAttempt::Terminal {
                outcome: PopulateOutcome::RejectedTooMany { count, max },
                patch: PlannerRunPatch::builder()
                    .outcome(PLANNER_OUTCOME_REJECTED_TOO_MANY)
                    .result_summary(format!("rejected: proposed {count} tasks, cap is {max}"))
                    .build(),
                title: "Auto-populate rejected: too many tasks",
                // Both the merge-trigger attention item and the operator
                // CLI (including `--dry-run`) share this body. Naming the
                // real `--cap` flag makes the remedy copy-pasteable; the
                // merge trigger cannot take a flag itself, but a manual
                // re-run after a terminal rejection works because
                // `rejected_too_many` does not hold the live gate.
                body: format!(
                    "The planner proposed {count} tasks, over the cap of {max}. The whole \
                     proposal was rejected (nothing is silently truncated) and no tasks were \
                     created. Split the project, or re-run `boss project plan <project> --cap \
                     {count}` (or higher)."
                ),
            },
            ValidationResult::RejectedDuplicateHandle { handle } => {
                Self::bad_graph_attempt(format!("duplicate task handle: {handle}"))
            }
            ValidationResult::RejectedUnknownHandle { handle } => {
                Self::bad_graph_attempt(format!("edge references unknown handle: {handle}"))
            }
            ValidationResult::RejectedCycle { cycle } => {
                Self::bad_graph_attempt(format!("dependency cycle: {}", cycle.join(" → ")))
            }
            ValidationResult::Valid { low_confidence } => PlanAttempt::Valid { output, low_confidence },
        }
    }

    fn bad_breakdown_attempt(reason: String) -> PlanAttempt {
        tracing::warn!(reason, "populator: rejected invalid design breakdown");
        PlanAttempt::Terminal {
            outcome: PopulateOutcome::RejectedInvalidBreakdown { reason: reason.clone() },
            patch: PlannerRunPatch::builder()
                .outcome(PLANNER_OUTCOME_REJECTED_INVALID_BREAKDOWN)
                .result_summary(format!("rejected: {reason}"))
                .build(),
            title: "Auto-populate rejected: revise design breakdown",
            body: format!(
                "Return the design doc to its author. No tasks were created. Fix these entries:\n{reason}\n\n\
                 Add numbered Major deliverables, Likely changed files (explicit paths or globs with \
                 approximate counts), and Estimated size: ~N files / ~M changed lines. Split entries \
                 exceeding 3 deliverables, {target} files, or 1,500 changed lines along capability boundaries. \
                 Whole-file deletions of generated lockfiles (package-lock.json, pnpm-lock.yaml, yarn.lock, \
                 Cargo.lock, MODULE.bazel.lock, go.sum, poetry.lock, uv.lock, Gemfile.lock) are not \
                 counted in ~M: list each under Likely changed files marked (delete), exclude its lines from \
                 ~M, and add `Generated deletions: ~K lines (<path>, <path>)` next to Estimated size \
                 (they still count toward the {target}-file limit). Then re-run `boss project plan <project>`. The planner never splits entries.",
                target = boss_protocol::PR_FILE_TARGET
            ),
        }
    }

    /// Build the terminal [`PlanAttempt`] for a rejected malformed graph
    /// (cyclic, unknown-handle, or duplicate-handle proposal — the design's
    /// `rejected_cycle` bucket covers all three). Nothing is written; the
    /// caller decides whether to persist the patch (a claimed run) or
    /// discard it (a preview).
    fn bad_graph_attempt(reason: String) -> PlanAttempt {
        tracing::warn!(reason, "populator: rejected malformed task graph");
        PlanAttempt::Terminal {
            outcome: PopulateOutcome::RejectedBadGraph { reason: reason.clone() },
            patch: PlannerRunPatch::builder()
                .outcome(PLANNER_OUTCOME_REJECTED_CYCLE)
                .result_summary(format!("rejected: {reason}"))
                .build(),
            title: "Auto-populate rejected: malformed task graph",
            body: format!(
                "The planner's proposed task graph was rejected as malformed ({reason}). No tasks \
                 were created. Re-run `boss project plan <project>` or plan manually."
            ),
        }
    }

    /// 7 + 8. Materialize a valid proposal (the single write transaction),
    /// then audit and surface. The tasks are created staged
    /// (`autostart = false`); an operator releases them to begin dispatch.
    /// On success, also publishes a `WorkItemsCreated` batch event on the
    /// project's product topic (design §"Surfacing": "a `work_items_created`
    /// batch event lets it refresh in one round-trip") so the kanban picks up
    /// the newly staged tasks immediately, without waiting on a poll.
    async fn apply_and_stage(
        db: &WorkDb,
        ctx: &PopulateContext,
        run_id: &str,
        output: &PlannerOutput,
        low_confidence: bool,
        publisher: &dyn ExecutionPublisher,
    ) -> anyhow::Result<PopulateOutcome> {
        let result = match Materializer::apply(db, &ctx.project_id, run_id, output) {
            Ok(result) => result,
            Err(err) => {
                // The apply transaction is all-or-nothing: on error nothing
                // was written (no partial graph). Validation already passed on
                // this path, so an apply failure is not a proposal-graph defect
                // the operator can fix by re-planning — it is an apply-time
                // failure (a transient DB error, a same-product violation, or a
                // cycle formed against *existing* project edges that in-memory
                // validation could not see). Record it under `planner_failed`
                // with the real error rather than mislabelling it a malformed
                // graph, and surface an accurate attention item.
                tracing::warn!(project_id = %ctx.project_id, run_id, ?err, "populator: materializer apply failed");
                Self::finish(
                    db,
                    ctx,
                    run_id,
                    PlannerRunPatch::builder()
                        .outcome(PLANNER_OUTCOME_PLANNER_FAILED)
                        .result_summary(format!("apply failed: {err:#}"))
                        .build(),
                    "Auto-populate failed: could not apply task graph",
                    format!(
                        "The planner's proposal passed validation but could not be applied \
                         ({err:#}). No tasks were created (the apply is transactional). Re-run \
                         `boss project plan <project>`."
                    ),
                    publisher,
                )
                .await;
                return Ok(PopulateOutcome::PlannerFailed {
                    detail: format!("apply failed: {err:#}"),
                });
            }
        };

        let created = result.created.len();
        let edges = result.edges_created;
        let skipped = result.skipped.len();
        let summary = format!("staged {created} task(s), {edges} edge(s), {skipped} deduped");
        tracing::info!(
            project_id = %ctx.project_id,
            run_id,
            created,
            edges,
            skipped,
            low_confidence,
            "populator: staged tasks",
        );

        // Kanban refresh signal: load the freshly created rows and push one
        // `WorkItemsCreated` event on the product topic, mirroring the shape
        // `handler_helpers::handle_create_many` replies with for the
        // `CreateManyTasks` RPC — but as a topic push rather than a
        // request/response, since this pass has no originating session to
        // reply to. Best-effort per row: a lookup failure must not abort the
        // pass — the attention item below remains the durable, primary
        // signal regardless of whether this live refresh lands.
        if !result.created.is_empty() {
            let items: Vec<WorkItem> = result
                .created
                .iter()
                .filter_map(|id| match db.get_work_item(id) {
                    Ok(item) => Some(item),
                    Err(err) => {
                        tracing::warn!(
                            project_id = %ctx.project_id,
                            run_id,
                            task_id = %id,
                            ?err,
                            "populator: failed to load newly created task for kanban event",
                        );
                        None
                    }
                })
                .collect();
            if !items.is_empty() {
                publisher
                    .publish_frontend_event_on_product(&ctx.product_id, FrontendEvent::WorkItemsCreated { items })
                    .await;
            }
        }

        let (title, body) = if low_confidence {
            (
                "Auto-populate: review staged tasks (low confidence)",
                format!(
                    "Auto-populated {created} staged task(s) and {edges} dependency edge(s) from the \
                     merged design doc, but the planner flagged **low confidence** in the plan. \
                     Scrutinise the tasks on the kanban, then run `boss project release <project>` to \
                     begin dispatch (or `boss project unpopulate <project>` to undo)."
                ),
            )
        } else {
            (
                "Auto-populate: review & release staged tasks",
                format!(
                    "Auto-populated {created} staged task(s) and {edges} dependency edge(s) from the \
                     merged design doc. They are staged (not dispatching). Review them on the kanban, \
                     then run `boss project release <project>` to begin dispatch (or \
                     `boss project unpopulate <project>` to undo)."
                ),
            )
        };

        Self::finish(
            db,
            ctx,
            run_id,
            PlannerRunPatch::builder()
                .outcome(PLANNER_OUTCOME_STAGED)
                .result_summary(summary)
                .build(),
            title,
            body,
            publisher,
        )
        .await;

        Ok(PopulateOutcome::Staged {
            created,
            edges,
            skipped,
            low_confidence,
        })
    }

    /// Invalidate the product's work topic after a `planner_runs` row settles,
    /// so subscribers refetch the work tree — which carries each project's
    /// latest settled planner run — instead of polling `list_planner_runs`.
    /// `running` → settled is the only populator transition the tree reflects
    /// (the in-flight state comes from the background-work snapshot), and
    /// every settled outcome passes through [`Self::finish`] or the
    /// internal-error path in [`Self::run_with_force`].
    async fn publish_planner_run_changed(publisher: &dyn ExecutionPublisher, ctx: &PopulateContext) {
        publisher
            .publish_work_item_changed(&ctx.product_id, &ctx.project_id, "planner_run_changed")
            .await;
    }

    /// Surface a merge-triggered populate that could not read its design doc
    /// because GitHub traffic is paused. The claim row is already released;
    /// this attention is the only notice of the deferral, so it carries the exact
    /// manual recovery command rather than promising an automatic retry.
    async fn surface_deferred(db: &WorkDb, ctx: &PopulateContext, publisher: &dyn ExecutionPublisher, message: &str) {
        let body = format!(
            "{message}\n\nProject id: `{}`. No tasks were created. Run `boss project plan <project>` \
             after GitHub traffic resumes to populate it manually.",
            ctx.project_id
        );
        match db.create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .group_key(format!("{ATTENTION_GROUP_KEY_PREFIX}|{}", ctx.design_task_id))
                .association_task_id(ctx.design_task_id.clone())
                .source_kind("manual")
                .source_task_id(ctx.design_task_id.clone())
                .proposed_name("Auto-populate deferred: GitHub traffic is paused")
                .proposed_description(body)
                .build(),
        ) {
            Ok((attention, group)) => {
                publisher
                    .publish_frontend_event_on_product(
                        &ctx.product_id,
                        FrontendEvent::AttentionCreated { attention, group },
                    )
                    .await;
            }
            Err(err) => {
                tracing::warn!(
                    project_id = %ctx.project_id,
                    ?err,
                    "populator: failed to surface paused auto-populate"
                );
            }
        }
    }

    /// Update the claimed `planner_runs` row with the terminal patch and raise
    /// the operator-facing attention, publishing `AttentionCreated` on the
    /// project's product topic so the operator sees the outcome-specific text
    /// live rather than only on next poll (design §"Surfacing": "the operator
    /// learns it happened without watching"). Both the DB write and the
    /// publish are best-effort: a failure to surface must not itself panic or
    /// fail the pass (the pass already did the right thing to the DB / is
    /// no-op).
    ///
    /// Raised as a `followup`-kind attention (not the legacy
    /// `work_attention_items` table) so every populate outcome — success,
    /// low-confidence, or an outright failure —
    /// lands on the first-class surface `boss attention list` actually reads.
    /// `title`/`body` double as the followup's `proposed_name` /
    /// `proposed_description`: actioning the group files a task with that
    /// name and body, which for a failure outcome is exactly "investigate
    /// and re-run the populate".
    async fn finish(
        db: &WorkDb,
        ctx: &PopulateContext,
        run_id: &str,
        patch: PlannerRunPatch,
        title: &str,
        body: String,
        publisher: &dyn ExecutionPublisher,
    ) {
        if let Err(err) = db.update_planner_run(run_id, patch) {
            tracing::warn!(project_id = %ctx.project_id, run_id, ?err, "populator: failed to update planner run");
        }
        Self::publish_planner_run_changed(publisher, ctx).await;
        match db.create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .group_key(format!("{ATTENTION_GROUP_KEY_PREFIX}|{}", ctx.design_task_id))
                .association_task_id(ctx.design_task_id.clone())
                .source_kind("manual")
                .source_task_id(ctx.design_task_id.clone())
                .proposed_name(title)
                .proposed_description(body)
                .build(),
        ) {
            Ok((attention, group)) => {
                publisher
                    .publish_frontend_event_on_product(
                        &ctx.product_id,
                        FrontendEvent::AttentionCreated { attention, group },
                    )
                    .await;
            }
            Err(err) => {
                tracing::warn!(project_id = %ctx.project_id, ?err, "populator: failed to raise attention");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Production wiring: install-once capability + background enqueue
// ---------------------------------------------------------------------------

/// Startup-installed configuration for the auto-populate feature. Held in a
/// process-wide [`OnceLock`] so the merge-trigger hook (deep in the poller's
/// call chain, which only has a `&WorkDb`) can enqueue a populate without
/// threading the provider, cap, and publisher through every poller signature.
/// Contexts that never [`install`] it — the merge-poller unit tests, non-server
/// callers — make [`enqueue_from_merge`] a no-op, so no test reaches the
/// network.
pub struct PopulatorConfig {
    /// The engine's utility-model provider, captured at engine startup.
    pub utility: Arc<dyn UtilityModel>,
    /// Hard cap on tasks per populate.
    pub max_tasks: usize,
    /// The engine's shared event publisher (the same `Arc` handed to the
    /// merge poller and execution coordinator). Held as an `Arc` rather than
    /// threaded as `&dyn` because [`enqueue_from_merge`] spawns a `'static`
    /// background task — an owned, cloneable handle is required to outlive
    /// the merge-poller call that triggered the enqueue.
    pub publisher: Arc<dyn ExecutionPublisher>,
    /// Live feature flags handle so merge-triggered populates observe
    /// `background_coordinator` dynamically.
    pub feature_flags: Arc<boss_feature_flags::FeatureFlagsStore>,
}

static POPULATOR: OnceLock<PopulatorConfig> = OnceLock::new();

/// Install the auto-populate capability. Called once at engine startup
/// (`app::server`). Idempotent: a second call is ignored.
pub fn install(config: PopulatorConfig) {
    if POPULATOR.set(config).is_err() {
        tracing::debug!("populator: install called more than once; keeping the first config");
    }
}

/// Enqueue a background populate for a just-merged design PR.
///
/// Called from `merge_poller::mark_merged`. Cheap and synchronous: it clones
/// the (cheap) [`WorkDb`] handle and spawns the multi-second pass on a tokio
/// task so the poller loop never blocks on the LLM call. A no-op when the
/// capability has not been [`install`]ed (tests / non-server contexts).
pub fn enqueue_from_merge(work_db: &WorkDb, ctx: PopulateContext) {
    let Some(config) = POPULATOR.get() else {
        tracing::debug!(project_id = %ctx.project_id, "populator: not installed; skipping auto-populate enqueue");
        return;
    };
    let db = work_db.clone();
    let steps = LivePopulatorSteps {
        utility: config.utility.clone(),
        background_coordinator_enabled: config.feature_flags.is_enabled("background_coordinator"),
        stored_plan_merge_validation_enabled: config
            .feature_flags
            .is_enabled(boss_feature_flags::STORED_PLAN_MERGE_VALIDATION_FLAG),
        mechanical_refactor_file_count_bypass_enabled: config
            .feature_flags
            .is_enabled(boss_feature_flags::PLANNER_MECHANICAL_REFACTOR_FILE_COUNT_BYPASS_FLAG),
    };
    let max_tasks = config.max_tasks;
    let publisher = config.publisher.clone();
    tracing::info!(project_id = %ctx.project_id, pr_url = %ctx.pr_url, "populator: enqueuing auto-populate");
    boss_task_scope::spawn(async move {
        let outcome = Populator::run(&db, &steps, &ctx, max_tasks, publisher.as_ref()).await;
        tracing::info!(
            project_id = %ctx.project_id,
            outcome = outcome.tag(),
            "populator: auto-populate pass complete",
        );
    });
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use boss_work_db::WorkDbTestCreators;

    use crate::test_support::*;
    use boss_protocol::{Confidence, CreateProjectInput, CreateTaskInput, EffortLevel, ProposedEdge, ProposedTask};

    use crate::work::{WorkDb, next_id, now_string};

    // ---- fixtures ----------------------------------------------------------

    fn open() -> WorkDb {
        boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap()
    }

    /// Create a product + project + a `kind=design` task, with the project's
    /// design-doc pointer set (as `on_design_pr_merged` would leave it).
    /// Returns `(product_id, project_id, design_task_id)`.
    fn seed(db: &WorkDb) -> (String, String, String) {
        let product = create_test_product_with_repo(db, "Boss", Some("git@github.com:owner/repo.git"));
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(product.id.clone())
                    .name("Alpha")
                    .goal("build it")
                    .build(),
            )
            .unwrap();
        // `create_project` auto-creates the project's `kind = 'design'` task
        // at ordinal 0; find it rather than creating a second one.
        let design_id = db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|t| t.kind == TaskKind::Design)
            .expect("project should have an auto-created design task")
            .id;
        db.set_project_design_doc(boss_protocol::SetProjectDesignDocInput {
            project_id: project.id.clone(),
            design_doc_path: Some("tools/boss/docs/designs/alpha.md".to_owned()),
            design_doc_branch: Some("main".to_owned()),
            design_doc_repo_remote_url: Some("git@github.com:owner/repo.git".to_owned()),
            unset: false,
        })
        .unwrap();
        (product.id, project.id, design_id)
    }

    fn ctx(product_id: &str, project_id: &str, design_id: &str) -> PopulateContext {
        PopulateContext {
            project_id: project_id.to_owned(),
            product_id: product_id.to_owned(),
            design_task_id: design_id.to_owned(),
            pr_url: "https://github.com/owner/repo/pull/1".to_owned(),
        }
    }

    /// A configurable fake for the two network steps.
    struct FakeSteps {
        doc: DocFetchOutcomeKind,
        plan: PlannerOutcomeKind,
    }

    /// Cloneable descriptors the fake maps to real (non-Clone) outcome enums.
    enum DocFetchOutcomeKind {
        FromPlan,
        Content(String),
        Missing,
        Failed,
        Paused,
    }
    enum PlannerOutcomeKind {
        Success(PlannerOutput),
        NoApiKey,
    }

    #[async_trait]
    impl PopulatorSteps for FakeSteps {
        async fn fetch_doc(&self, _repo: &str, _path: &str, _git_ref: &str) -> DocFetchOutcome {
            match &self.doc {
                DocFetchOutcomeKind::FromPlan => {
                    let doc = match &self.plan {
                        PlannerOutcomeKind::Success(output) => footprint_tests::estimated_doc(output),
                        PlannerOutcomeKind::NoApiKey => "# doc".to_owned(),
                    };
                    DocFetchOutcome::Content(doc)
                }
                DocFetchOutcomeKind::Content(s) => DocFetchOutcome::Content(s.clone()),
                DocFetchOutcomeKind::Missing => DocFetchOutcome::DocMissing,
                DocFetchOutcomeKind::Failed => DocFetchOutcome::FetchFailed {
                    reason: "boom".to_owned(),
                },
                DocFetchOutcomeKind::Paused => DocFetchOutcome::Paused,
            }
        }

        async fn plan(&self, _input: &PlannerInput) -> PlannerOutcome {
            match &self.plan {
                PlannerOutcomeKind::Success(out) => PlannerOutcome::Success(out.clone()),
                PlannerOutcomeKind::NoApiKey => PlannerOutcome::NoApiKey,
            }
        }
    }

    fn ptask(handle: &str, name: &str) -> ProposedTask {
        ProposedTask {
            handle: handle.to_owned(),
            name: name.to_owned(),
            description: format!(
                "Do {name}.\n\n[effort-classification] level=`small` matched-rule=`rule 5` reasons=\"x\""
            ),
            kind: TaskKind::ProjectTask,
            effort: EffortLevel::Small,
            ordinal: 0,
            deferred: false,
        }
    }

    fn plan_output(
        tasks: Vec<ProposedTask>,
        edges: Vec<ProposedEdge>,
        confidence: Confidence,
        breakdown_found: bool,
    ) -> PlannerOutput {
        PlannerOutput {
            tasks,
            edges,
            merge_order_hints: vec![],
            confidence,
            breakdown_found,
            notes: "rationale".to_owned(),
            effort_audit: vec!["[effort-classification] level=`small` matched-rule=`rule 5` reasons=\"x\"".to_owned()],
        }
    }

    fn steps_with(doc: DocFetchOutcomeKind, plan: PlannerOutcomeKind) -> FakeSteps {
        FakeSteps { doc, plan }
    }

    /// Count of open/partially-answered `followup` attention *members* the
    /// Populator raised against `design_id` — the `boss attention list`
    /// visible surface, not the legacy `work_attention_items` table.
    /// Counts members rather than groups: the group key is stable per
    /// design task, so a duplicate raise against the same task joins the
    /// existing group as an additional member rather than forming a new
    /// group, and a group count would not detect it.
    fn open_attention_count(db: &WorkDb, product_id: &str, design_id: &str) -> usize {
        db.list_attention_groups(product_id, None, Some(design_id), Some("followup"), None)
            .unwrap()
            .iter()
            .map(|group| db.list_attentions_for_group(&group.id).unwrap().len())
            .sum()
    }

    /// The single populate-raised followup attention member for `design_id`.
    /// Exactly one member exists because each test drives a single populate
    /// pass; in production the group key is stable per design task, so a
    /// later replan (`boss project plan --force`) against the same task
    /// appends another member to this same still-open group rather than
    /// starting a fresh one — used to assert on `proposed_description`
    /// content.
    fn populate_attention_member(db: &WorkDb, product_id: &str, design_id: &str) -> boss_protocol::Attention {
        let groups = db
            .list_attention_groups(product_id, None, Some(design_id), Some("followup"), None)
            .unwrap();
        let group = groups.first().expect("populate attention group raised");
        let mut members = db.list_attentions_for_group(&group.id).unwrap();
        assert_eq!(
            members.len(),
            1,
            "expected exactly one member in the populate followup group"
        );
        members.remove(0)
    }

    fn project_task_count(db: &WorkDb, product_id: &str, project_id: &str) -> usize {
        db.list_tasks(product_id, Some(project_id), None, false)
            .unwrap()
            .into_iter()
            .filter(|t| t.kind != TaskKind::Design)
            .count()
    }

    mod approved_plan_tests;
    mod footprint_tests;
    mod stored_plan_tests;

    // ---- happy path: stage tasks ------------------------------------------

    #[tokio::test]
    async fn stages_tasks_on_valid_plan() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let output = plan_output(
            vec![ptask("schema", "Add schema"), ptask("engine", "Engine handler")],
            vec![ProposedEdge {
                dependent: "engine".to_owned(),
                prerequisite: "schema".to_owned(),
            }],
            Confidence::High,
            true,
        );
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output));

        let publisher = RecordingPublisher::default();
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &publisher,
        )
        .await;
        assert_eq!(
            outcome,
            PopulateOutcome::Staged {
                created: 2,
                edges: 1,
                skipped: 0,
                low_confidence: false
            }
        );

        // Two staged (autostart=false) tasks now exist in the project.
        assert_eq!(project_task_count(&db, &product_id, &project_id), 2);
        // The planner run landed on `staged`.
        let run = db.live_planner_run_for_project(&project_id).unwrap().unwrap();
        assert_eq!(run.outcome, PLANNER_OUTCOME_STAGED);
        assert!(run.raw_output.is_some(), "raw output persisted for audit");
        assert_eq!(run.model.as_deref(), Some(PLANNER_MODEL));
        // An attention item was raised.
        assert_eq!(open_attention_count(&db, &product_id, &design_id), 1);
        // ... and published live on the product topic, alongside a
        // `WorkItemsCreated` batch event carrying both new tasks so the
        // kanban refreshes in one round-trip (design §"Surfacing").
        assert_eq!(publisher.attentions_created().await, 1);
        assert_eq!(publisher.work_items_created_len().await, Some(2));
        // The run settling invalidates the product's work topic so the work
        // tree (which carries the latest settled planner run) is refetched.
        assert_eq!(
            publisher.lifecycle_reasons().await,
            vec!["planner_run_changed".to_owned()]
        );
    }

    /// Codex-eligibility Phase 2 acceptance criterion (agent-driver design
    /// doc, "Which work-item kinds are Codex-eligible"): a Codex-authored
    /// design doc's `Proposed implementation task breakdown` must parse and
    /// materialise follow-up tasks through the exact same path a
    /// Claude-authored doc goes through. Nothing in this pipeline branches on
    /// which driver wrote the doc — `fetch_doc` reads raw markdown off the
    /// repo and `plan` hands it to the driver-agnostic utility-model
    /// Planner — so this exercises `Populator::run` against doc content and a
    /// breakdown shaped like Codex's own output, seeded into a project with
    /// no pre-existing implementation rows. (The populator's pre-seed
    /// refusal would otherwise skip the run and read as a driver failure
    /// rather than the dedup guard it actually is — see `refuses_pre_seeded_project`.)
    #[tokio::test]
    async fn codex_authored_design_doc_task_breakdown_materialises_followups() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        // Confirm the fixture actually starts clean per the populator's own
        // pre-seed guard (`is_pre_seed_kind`) — a stale fixture here would
        // silently turn this into a `SkippedPreSeeded` run instead of `Staged`.
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);

        let codex_authored_doc = "# Codex driver follow-on: load balancing\n\n\
            ## Proposed implementation task breakdown\n\n\
            ### Per-driver capacity accounting\n\nAttach an in-flight counter at the dispatch gate.\nMajor deliverables:\n1. Capacity accounting.\nLikely changed files:\n- `src/dispatch.rs`\nEstimated size: ~1 files / ~100 changed lines\n\n\
            ### Per-provider rate-limit state\n\nRecord Codex's per-turn `usage` fields. Depends on Per-driver capacity accounting.\nMajor deliverables:\n1. Rate-limit state.\nLikely changed files:\n- `src/usage.rs`\nEstimated size: ~1 files / ~100 changed lines\n";
        let output = plan_output(
            vec![
                ptask("capacity", "Per-driver capacity accounting"),
                ptask("rate-limit", "Per-provider rate-limit state"),
            ],
            vec![ProposedEdge {
                dependent: "rate-limit".to_owned(),
                prerequisite: "capacity".to_owned(),
            }],
            Confidence::High,
            true,
        );
        let steps = steps_with(
            DocFetchOutcomeKind::Content(codex_authored_doc.to_owned()),
            PlannerOutcomeKind::Success(output),
        );

        let publisher = RecordingPublisher::default();
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &publisher,
        )
        .await;

        assert_eq!(
            outcome,
            PopulateOutcome::Staged {
                created: 2,
                edges: 1,
                skipped: 0,
                low_confidence: false,
            },
            "a Codex-authored doc's task breakdown must materialise exactly like a Claude-authored one"
        );
        assert_eq!(project_task_count(&db, &product_id, &project_id), 2);
        assert_eq!(publisher.work_items_created_len().await, Some(2));
    }

    #[tokio::test]
    async fn low_confidence_still_stages_and_flags() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let output = plan_output(vec![ptask("a", "Task A")], vec![], Confidence::Low, true);
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output));
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert_eq!(
            outcome,
            PopulateOutcome::Staged {
                created: 1,
                edges: 0,
                skipped: 0,
                low_confidence: true
            }
        );
        assert_eq!(open_attention_count(&db, &product_id, &design_id), 1);
    }

    // ---- idempotency -------------------------------------------------------

    #[tokio::test]
    async fn second_run_skips_already_populated() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let output = plan_output(vec![ptask("a", "Task A")], vec![], Confidence::High, true);
        let first = Populator::run(
            &db,
            &steps_with(
                DocFetchOutcomeKind::FromPlan,
                PlannerOutcomeKind::Success(output.clone()),
            ),
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert!(matches!(first, PopulateOutcome::Staged { .. }));

        // A second trigger for the same project must skip — the staged row
        // holds the idempotency gate.
        let second = Populator::run(
            &db,
            &steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output)),
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert_eq!(second, PopulateOutcome::SkippedAlreadyPopulated);
        // Still exactly the first batch — no duplicates.
        assert_eq!(project_task_count(&db, &product_id, &project_id), 1);
    }

    // ---- pre-seeded refusal ------------------------------------------------

    #[tokio::test]
    async fn refuses_pre_seeded_project() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        // Operator pre-seeded an implementation task.
        db.create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id.clone())
                .name("Hand-written task")
                .build(),
        )
        .unwrap();

        let steps = steps_with(
            DocFetchOutcomeKind::FromPlan,
            PlannerOutcomeKind::Success(plan_output(vec![ptask("a", "Task A")], vec![], Confidence::High, true)),
        );
        let publisher = RecordingPublisher::default();
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &publisher,
        )
        .await;
        assert!(
            matches!(
                &outcome,
                PopulateOutcome::SkippedPreSeeded { existing: 1, tasks }
                    if tasks.len() == 1 && tasks[0].contains("Hand-written task")
            ),
            "unexpected outcome: {outcome:?}"
        );
        // The planner's task was NOT added; only the pre-seeded one remains.
        assert_eq!(project_task_count(&db, &product_id, &project_id), 1);
        assert_eq!(open_attention_count(&db, &product_id, &design_id), 1);
        // The claimed row went terminal (gate released for a `--force` replan).
        assert!(db.live_planner_run_for_project(&project_id).unwrap().is_none());
        // Refusal still surfaces an attention item live; no tasks were
        // created, so no `WorkItemsCreated` event should have been published.
        assert_eq!(publisher.attentions_created().await, 1);
        assert_eq!(publisher.work_items_created_len().await, None);
    }

    /// Insert a `kind = 'revision'` task bound to the project, mirroring an
    /// AI-review revision on the design task's own PR chain (e.g. what
    /// `merge_trigger` observed as T264 under design task T261).
    fn insert_project_revision_row(db: &WorkDb, product_id: &str, project_id: &str, parent_task_id: &str) -> String {
        let conn = db.connect().unwrap();
        let id = next_id("task");
        let now = now_string();
        conn.execute(
            "INSERT INTO tasks (id, product_id, project_id, kind, name, description, status, created_at, updated_at, autostart, parent_task_id)
             VALUES (?1, ?2, ?3, 'revision', 'Address review findings', '', 'todo', ?4, ?4, 0, ?5)",
            rusqlite::params![id, product_id, project_id, now, parent_task_id],
        )
        .unwrap();
        id
    }

    #[tokio::test]
    async fn design_revision_alone_does_not_count_as_pre_seeded() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        // Only the auto-created design task plus a review-revision on its own
        // PR chain — no operator pre-seeding. The merge trigger must still
        // populate.
        insert_project_revision_row(&db, &product_id, &project_id, &design_id);

        let steps = steps_with(
            DocFetchOutcomeKind::FromPlan,
            PlannerOutcomeKind::Success(plan_output(vec![ptask("a", "Task A")], vec![], Confidence::High, true)),
        );
        let publisher = RecordingPublisher::default();
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &publisher,
        )
        .await;
        assert!(
            matches!(outcome, PopulateOutcome::Staged { .. }),
            "expected populate to proceed despite the design revision, got {outcome:?}"
        );
        // The revision and the newly staged planner task both remain,
        // alongside the design task itself (3 rows total on the project).
        // `list_project_task_briefs` is the source of the pre-seed count
        // and is not kind-filtered; `list_tasks` is flavor-complete too
        // (including revisions), but pre-seed counting uses the brief
        // query + `is_pre_seed_kind` filter rather than list_tasks.
        let briefs = db.list_project_task_briefs(&project_id).unwrap();
        assert_eq!(briefs.len(), 3);
        assert!(briefs.iter().any(|(_, _, kind)| kind == "revision"));
        assert!(briefs.iter().any(|(_, name, _)| name == "Task A"));
    }

    // ---- fetch / plan failures leave nothing behind ------------------------

    #[tokio::test]
    async fn doc_missing_is_a_clean_no_op() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let steps = steps_with(DocFetchOutcomeKind::Missing, PlannerOutcomeKind::NoApiKey);
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert_eq!(outcome, PopulateOutcome::DocMissing);
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
        assert_eq!(open_attention_count(&db, &product_id, &design_id), 1);
    }

    /// A failed run settles the planner row without staging anything, so the
    /// work tree's per-project planner summary changes with no task change to
    /// piggyback on — the transition must publish its own invalidation.
    #[tokio::test]
    async fn failed_run_invalidates_the_product_work_topic() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let steps = steps_with(DocFetchOutcomeKind::Missing, PlannerOutcomeKind::NoApiKey);
        let publisher = RecordingPublisher::default();
        Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &publisher,
        )
        .await;
        let events = publisher.events.lock().await.clone();
        assert_eq!(events, vec![(product_id, project_id, "planner_run_changed".to_owned())]);
    }

    #[tokio::test]
    async fn fetch_failure_is_recorded() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let steps = steps_with(DocFetchOutcomeKind::Failed, PlannerOutcomeKind::NoApiKey);
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert_eq!(outcome, PopulateOutcome::FetchFailed);
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
    }

    #[tokio::test]
    async fn paused_doc_fetch_defers_with_manual_command_and_no_terminal_row() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let steps = steps_with(DocFetchOutcomeKind::Paused, PlannerOutcomeKind::NoApiKey);
        let publisher = RecordingPublisher::default();
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &publisher,
        )
        .await;
        assert_eq!(outcome, PopulateOutcome::Deferred);
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
        assert!(db.live_planner_run_for_project(&project_id).unwrap().is_none());

        // The automatic path cannot retry itself: it must surface the manual
        // recovery command and must not invent a later pass.
        let attentions: Vec<_> = db
            .list_attention_groups(&product_id, None, Some(&design_id), Some("followup"), None)
            .unwrap()
            .iter()
            .flat_map(|group| db.list_attentions_for_group(&group.id).unwrap())
            .collect();
        assert_eq!(attentions.len(), 1, "{attentions:?}");
        let body = attentions[0].proposed_description.as_deref().unwrap_or_default();
        assert!(
            body.contains("boss project plan <project>"),
            "deferred attention must carry the manual command: {body}"
        );
        assert_eq!(publisher.attentions_created().await, 1);
    }

    #[tokio::test]
    async fn planner_no_api_key_is_recorded() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::NoApiKey);
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert!(
            matches!(outcome, PopulateOutcome::PlannerFailed { ref detail } if detail.contains("no utility-model credential"))
        );
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
        assert_eq!(open_attention_count(&db, &product_id, &design_id), 1);
    }

    /// The gap this migration closes: a `planner_failed` outcome must land on
    /// the surface `boss attention list` actually reads
    /// (`WorkDb::list_attention_groups`, the same query the
    /// `ListAttentionGroups` RPC handler runs) — not only on the legacy
    /// `work_attention_items` table, which that CLI surface never queries.
    #[tokio::test]
    async fn planner_failed_outcome_is_visible_via_the_attention_list_query_path() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::NoApiKey);
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert!(
            matches!(outcome, PopulateOutcome::PlannerFailed { ref detail } if detail.contains("no utility-model credential"))
        );

        // Exactly what `boss attention list` queries: no state filter
        // defaults to the actionable `open` + `partially_answered` set, so
        // an item that only lands in `list_attention_groups` output is
        // guaranteed operator-visible.
        let groups = db.list_attention_groups(&product_id, None, None, None, None).unwrap();
        let group = groups
            .iter()
            .find(|g| g.association_task_id.as_deref() == Some(design_id.as_str()))
            .expect("planner_failed raises a group visible via the default (no-filter) attention list query");
        assert_eq!(group.kind, "followup");
        assert_eq!(group.state, "open");

        let members = db.list_attentions_for_group(&group.id).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(
            members[0].proposed_name.as_deref(),
            Some("Auto-populate failed: planner error")
        );
    }

    // ---- validation rejections --------------------------------------------

    #[tokio::test]
    async fn no_breakdown_is_a_clean_no_op() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let output = plan_output(vec![], vec![], Confidence::High, false);
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output));
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert_eq!(outcome, PopulateOutcome::NoBreakdown);
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
        // The run is terminal (no_breakdown is not a live outcome).
        assert!(db.live_planner_run_for_project(&project_id).unwrap().is_none());
    }

    #[tokio::test]
    async fn over_cap_rejects_whole_proposal() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let tasks: Vec<_> = (0..3).map(|i| ptask(&format!("h{i}"), &format!("Task {i}"))).collect();
        let output = plan_output(tasks, vec![], Confidence::High, true);
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output));
        // Cap of 2, proposal of 3.
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            2,
            &RecordingPublisher::default(),
        )
        .await;
        assert_eq!(outcome, PopulateOutcome::RejectedTooMany { count: 3, max: 2 });
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
        assert_eq!(open_attention_count(&db, &product_id, &design_id), 1);

        // Attention body names the real `--cap` flag (merge-trigger path
        // and operator dry-run share this text) so the remedy is followable.
        let attention = populate_attention_member(&db, &product_id, &design_id);
        let body = attention.proposed_description.as_deref().unwrap_or("");
        assert!(
            body.contains("--cap 3"),
            "rejection attention must name --cap with proposed count: {body}"
        );
        // Terminal rejection must not hold the live gate — operator re-run
        // with a higher cap is the other half of the remedy.
        assert!(db.live_planner_run_for_project(&project_id).unwrap().is_none());
    }

    /// Default cap rejects an over-size proposal wholesale; raising the cap
    /// (the operator `--cap` override) admits the same proposal.
    #[tokio::test]
    async fn default_cap_rejects_and_override_admits() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        // One more task than the default guardrail.
        let n = DEFAULT_MAX_TASKS + 1;
        let tasks: Vec<_> = (0..n).map(|i| ptask(&format!("h{i}"), &format!("Task {i}"))).collect();
        let output = plan_output(tasks, vec![], Confidence::High, true);
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output));
        let ctx = ctx(&product_id, &project_id, &design_id);

        let rejected = Populator::run(&db, &steps, &ctx, DEFAULT_MAX_TASKS, &RecordingPublisher::default()).await;
        assert_eq!(
            rejected,
            PopulateOutcome::RejectedTooMany {
                count: n,
                max: DEFAULT_MAX_TASKS,
            }
        );
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);

        // Same proposal, operator override at the proposed count — stages.
        let admitted = Populator::run_operator(&db, &steps, &project_id, n, false, &RecordingPublisher::default())
            .await
            .expect("operator re-run after terminal rejection");
        assert_eq!(
            admitted,
            PopulateOutcome::Staged {
                created: n,
                edges: 0,
                skipped: 0,
                low_confidence: false,
            }
        );
        assert_eq!(project_task_count(&db, &product_id, &project_id), n);
    }

    /// Dry-run preview surfaces the same `--cap` remedy as a real run.
    #[tokio::test]
    async fn preview_over_cap_message_names_cap_flag() {
        let db = open();
        let (_product_id, project_id, _design_id) = seed(&db);
        let tasks: Vec<_> = (0..3).map(|i| ptask(&format!("h{i}"), &format!("Task {i}"))).collect();
        let output = plan_output(tasks, vec![], Confidence::High, true);
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output));
        let preview = Populator::preview(&db, &steps, &project_id, 2, false)
            .await
            .expect("preview");
        match preview {
            PreviewOutcome::Terminal {
                outcome: PopulateOutcome::RejectedTooMany { count: 3, max: 2 },
                message,
            } => {
                assert!(
                    message.contains("--cap 3"),
                    "dry-run rejection must name --cap: {message}"
                );
                // Keep the "not truncated" guarantee visible in the remedy text.
                assert!(
                    message.contains("silently truncated"),
                    "message must still stress whole-proposal rejection: {message}"
                );
            }
            other => panic!("expected RejectedTooMany terminal preview, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn cyclic_proposal_is_rejected() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let output = plan_output(
            vec![ptask("a", "Task A"), ptask("b", "Task B")],
            vec![
                ProposedEdge {
                    dependent: "a".to_owned(),
                    prerequisite: "b".to_owned(),
                },
                ProposedEdge {
                    dependent: "b".to_owned(),
                    prerequisite: "a".to_owned(),
                },
            ],
            Confidence::High,
            true,
        );
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output));
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert!(matches!(outcome, PopulateOutcome::RejectedBadGraph { .. }));
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
        assert_eq!(open_attention_count(&db, &product_id, &design_id), 1);
    }

    // ---- enqueue is a no-op when not installed -----------------------------

    #[tokio::test]
    async fn enqueue_is_noop_when_not_installed() {
        // The global is never installed in unit tests, so this must not spawn
        // a populate (and must not panic without a config).
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        enqueue_from_merge(&db, ctx(&product_id, &project_id, &design_id));
        // No planner run was claimed.
        assert!(db.live_planner_run_for_project(&project_id).unwrap().is_none());
    }

    // ---- operator entry points (`boss project plan`) -----------------------

    #[tokio::test]
    async fn run_operator_stages_tasks_with_caller_operator() {
        let db = open();
        let (product_id, project_id, _design_id) = seed(&db);
        let output = plan_output(vec![ptask("a", "Task A")], vec![], Confidence::High, true);
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output));
        let outcome = Populator::run_operator(
            &db,
            &steps,
            &project_id,
            DEFAULT_MAX_TASKS,
            false,
            &RecordingPublisher::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            PopulateOutcome::Staged {
                created: 1,
                edges: 0,
                skipped: 0,
                low_confidence: false,
            }
        );
        let run = db.live_planner_run_for_project(&project_id).unwrap().unwrap();
        assert_eq!(run.caller, CALLER_OPERATOR);
        assert_eq!(project_task_count(&db, &product_id, &project_id), 1);
    }

    #[tokio::test]
    async fn run_operator_refuses_pre_seeded_without_force() {
        let db = open();
        let (product_id, project_id, _design_id) = seed(&db);
        db.create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id.clone())
                .name("Hand-written task")
                .build(),
        )
        .unwrap();
        let steps = steps_with(
            DocFetchOutcomeKind::FromPlan,
            PlannerOutcomeKind::Success(plan_output(vec![ptask("a", "Task A")], vec![], Confidence::High, true)),
        );
        let outcome = Populator::run_operator(
            &db,
            &steps,
            &project_id,
            DEFAULT_MAX_TASKS,
            false,
            &RecordingPublisher::default(),
        )
        .await
        .unwrap();
        assert!(
            matches!(
                &outcome,
                PopulateOutcome::SkippedPreSeeded { existing: 1, tasks }
                    if tasks.len() == 1 && tasks[0].contains("Hand-written task")
            ),
            "unexpected outcome: {outcome:?}"
        );
        assert_eq!(project_task_count(&db, &product_id, &project_id), 1);
    }

    #[tokio::test]
    async fn run_operator_force_bypasses_pre_seeded_refusal() {
        let db = open();
        let (product_id, project_id, _design_id) = seed(&db);
        db.create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id.clone())
                .name("Hand-written task")
                .build(),
        )
        .unwrap();
        let steps = steps_with(
            DocFetchOutcomeKind::FromPlan,
            PlannerOutcomeKind::Success(plan_output(vec![ptask("a", "Task A")], vec![], Confidence::High, true)),
        );
        let outcome = Populator::run_operator(
            &db,
            &steps,
            &project_id,
            DEFAULT_MAX_TASKS,
            true,
            &RecordingPublisher::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            PopulateOutcome::Staged {
                created: 1,
                edges: 0,
                skipped: 0,
                low_confidence: false,
            }
        );
        // The pre-seeded task is preserved alongside the newly staged one.
        assert_eq!(project_task_count(&db, &product_id, &project_id), 2);
    }

    // ---- dry-run preview (`boss project plan --dry-run`) -------------------

    #[tokio::test]
    async fn preview_reports_valid_proposal_without_writing_anything() {
        let db = open();
        let (product_id, project_id, _design_id) = seed(&db);
        let output = plan_output(vec![ptask("a", "Task A")], vec![], Confidence::High, true);
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output));
        let preview = Populator::preview(&db, &steps, &project_id, DEFAULT_MAX_TASKS, false)
            .await
            .unwrap();
        match preview {
            PreviewOutcome::Valid { output, low_confidence } => {
                assert_eq!(output.tasks.len(), 1);
                assert!(!low_confidence);
            }
            other => panic!("expected Valid, got {other:?}"),
        }
        // Nothing was claimed or written.
        assert!(db.live_planner_run_for_project(&project_id).unwrap().is_none());
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);
    }

    #[tokio::test]
    async fn preview_reports_pre_seeded_without_force() {
        let db = open();
        let (product_id, project_id, _design_id) = seed(&db);
        db.create_task(
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id.clone())
                .name("Hand-written task")
                .build(),
        )
        .unwrap();
        let steps = steps_with(
            DocFetchOutcomeKind::FromPlan,
            PlannerOutcomeKind::Success(plan_output(vec![ptask("a", "Task A")], vec![], Confidence::High, true)),
        );
        let preview = Populator::preview(&db, &steps, &project_id, DEFAULT_MAX_TASKS, false)
            .await
            .unwrap();
        assert!(matches!(preview, PreviewOutcome::PreSeeded { existing: 1, .. }));
        assert_eq!(project_task_count(&db, &product_id, &project_id), 1);
    }

    #[tokio::test]
    async fn preview_reports_already_populated() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let output = plan_output(vec![ptask("a", "Task A")], vec![], Confidence::High, true);
        let steps = steps_with(DocFetchOutcomeKind::FromPlan, PlannerOutcomeKind::Success(output));
        // A real run first stages the batch...
        let first = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert!(matches!(first, PopulateOutcome::Staged { .. }));

        // ...then a preview must report it rather than re-planning.
        let preview = Populator::preview(&db, &steps, &project_id, DEFAULT_MAX_TASKS, false)
            .await
            .unwrap();
        match preview {
            PreviewOutcome::AlreadyPopulated { outcome } => assert_eq!(outcome, PLANNER_OUTCOME_STAGED),
            other => panic!("expected AlreadyPopulated, got {other:?}"),
        }
    }

    struct PanicIfLlmCalledSteps {
        bg_coordinator_enabled: bool,
    }

    #[async_trait]
    impl PopulatorSteps for PanicIfLlmCalledSteps {
        async fn fetch_doc(&self, _repo: &str, _path: &str, _git_ref: &str) -> DocFetchOutcome {
            panic!("materialising a stored project plan must not fetch the design doc for LLM planning");
        }

        async fn plan(&self, _input: &PlannerInput) -> PlannerOutcome {
            panic!("materialising a stored project plan must stay deterministic and never invoke the LLM planner");
        }

        fn background_coordinator_enabled(&self) -> bool {
            self.bg_coordinator_enabled
        }
    }

    fn seed_stored_plan_with_flag(
        db: &WorkDb,
        design_id: &str,
        title_a: &str,
        title_b: &str,
        bg_coordinator_enabled: bool,
    ) -> String {
        let exec = db
            .create_execution(
                crate::work::CreateExecutionInput::builder()
                    .work_item_id(design_id)
                    .kind(boss_protocol::ExecutionKind::ProjectDesign)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let plan = boss_protocol::ProjectPlan {
            entries: vec![
                boss_protocol::ProjectPlanEntry {
                    handle: Some("storage".into()),
                    title: title_a.into(),
                    kind: TaskKind::ProjectTask,
                    deliverables: vec!["Persist review records".into()],
                    likely_changed_files: vec!["src/storage.rs".into()],
                    estimated_changed_files: 2,
                    estimated_changed_lines: 180,
                    generated_deletions: None,
                    effort: EffortLevel::Small,
                    reasoning: "Bounded storage unit.".into(),
                    description: "Add storage schema and queries.".into(),
                    ordinal: Some(1),
                    deferred: false,
                },
                boss_protocol::ProjectPlanEntry {
                    handle: Some("cli".into()),
                    title: title_b.into(),
                    kind: TaskKind::ProjectTask,
                    deliverables: vec!["Expose review CLI".into()],
                    likely_changed_files: vec!["src/cli.rs".into()],
                    estimated_changed_files: 2,
                    estimated_changed_lines: 120,
                    generated_deletions: None,
                    effort: EffortLevel::Small,
                    reasoning: "Bounded CLI unit.".into(),
                    description: "Wire CLI commands.".into(),
                    ordinal: Some(2),
                    deferred: false,
                },
            ],
            edges: vec![ProposedEdge {
                dependent: "cli".into(),
                prerequisite: "storage".into(),
            }],
            merge_order_hints: vec![],
            confidence: Confidence::High,
            notes: "Two capability-scoped units.".into(),
        };
        let payload = boss_protocol::ProjectPlanProposalPayload {
            design_task_id: design_id.to_owned(),
            submitted_execution_id: exec.id.clone(),
            pr_url: Some("https://github.com/owner/repo/pull/1".into()),
            pr_head_sha: Some("head-sha".into()),
            plan,
        };
        let proposal = db
            .submit_worker_proposal_with_apply_flags(
                crate::work::SubmitWorkerProposalInput {
                    execution_id: &exec.id,
                    work_item_id: design_id,
                    kind: boss_protocol::ProposalKind::ProjectPlan,
                    payload_json: &serde_json::to_string(&payload).unwrap(),
                    idempotency_key: &format!("plan-{title_a}-{bg_coordinator_enabled}"),
                },
                crate::work::ProposalApplyFlags::default().with_background_coordinator(bg_coordinator_enabled),
            )
            .unwrap()
            .unwrap()
            .proposal;
        assert_eq!(proposal.state, boss_protocol::ProposalState::Applied);
        exec.id
    }

    fn seed_stored_plan(db: &WorkDb, design_id: &str, title_a: &str, title_b: &str) -> String {
        seed_stored_plan_with_flag(db, design_id, title_a, title_b, true)
    }

    #[tokio::test]
    async fn project_plan_materialisation_uses_only_approved_stored_plan_without_calling_llm() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        seed_stored_plan(&db, &design_id, "Storage capability", "CLI capability");

        let steps = PanicIfLlmCalledSteps {
            bg_coordinator_enabled: true,
        };

        // 1. Pending stored plan is refused without calling the LLM.
        let pending_outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert!(matches!(
            pending_outcome,
            PopulateOutcome::RejectedInvalidBreakdown { .. }
        ));
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);

        // 2. ChangesRequested stored plan is also refused without calling the LLM.
        let event = db.get_active_gatekeeper_event_for_item(&design_id).unwrap().unwrap();
        db.mark_gatekeeper_event_evaluating(&event.id, Some("tok-bg")).unwrap();
        let binding = boss_work_db::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "tok-bg".into(),
        };
        db.resolve_structured_gatekeeper_event(
            &binding,
            &boss_protocol::GatekeeperOutcome {
                situation: "Submitted plan has an editorial issue.".into(),
                decision: "Request changes.".into(),
                reason: "Size estimate needs justification.".into(),
                actions: vec!["Returned findings.".into()],
            },
            boss_protocol::GatekeeperResolution::ProjectPlanReview {
                verdict: boss_protocol::ProjectPlanReviewVerdict::RequestChanges,
                findings: vec!["Clarify CLI scope.".into()],
                question: None,
            },
        )
        .unwrap();
        let changes_outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert!(matches!(
            changes_outcome,
            PopulateOutcome::RejectedInvalidBreakdown { .. }
        ));
        assert_eq!(project_task_count(&db, &product_id, &project_id), 0);

        // 3. Resubmit and approve -> deterministic materialisation succeeds with zero LLM calls.
        seed_stored_plan(&db, &design_id, "Storage slice", "CLI slice");
        let event2 = db.get_active_gatekeeper_event_for_item(&design_id).unwrap().unwrap();
        db.mark_gatekeeper_event_evaluating(&event2.id, Some("tok-bg")).unwrap();
        let binding2 = boss_work_db::gatekeeper_guard::GatekeeperBinding {
            event_id: event2.id,
            spawn_token: "tok-bg".into(),
        };
        db.resolve_structured_gatekeeper_event(
            &binding2,
            &boss_protocol::GatekeeperOutcome {
                situation: "Revised plan satisfies editorial criteria.".into(),
                decision: "Approve.".into(),
                reason: "Capability boundaries and sizes are sound.".into(),
                actions: vec!["Approved stored plan.".into()],
            },
            boss_protocol::GatekeeperResolution::ProjectPlanReview {
                verdict: boss_protocol::ProjectPlanReviewVerdict::Approve,
                findings: vec![],
                question: None,
            },
        )
        .unwrap();

        let approved_outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert_eq!(
            approved_outcome,
            PopulateOutcome::Staged {
                created: 2,
                edges: 1,
                skipped: 0,
                low_confidence: false,
            }
        );
        let tasks = db.list_tasks(&product_id, Some(&project_id), None, false).unwrap();
        let impl_names: Vec<&str> = tasks
            .iter()
            .filter(|t| t.kind != TaskKind::Design)
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(impl_names, vec!["Storage slice", "CLI slice"]);
        let runs = db.list_planner_runs_for_project(&project_id).unwrap();
        assert_eq!(runs[0].model.as_deref(), Some(PLANNER_MODEL_PROJECT_PLAN));
        let summary = runs[0].input_summary.as_deref().unwrap_or_default();
        assert!(
            summary.contains(&format!("design_task={design_id}")),
            "input_summary should record design_task: {summary}"
        );
        assert!(
            summary.contains("review_round=2"),
            "input_summary should record review_round: {summary}"
        );
        assert!(
            summary.contains("reviewed_by=bg_coordinator"),
            "input_summary should record reviewed_by: {summary}"
        );
    }

    #[tokio::test]
    async fn stored_project_plan_materialises_when_background_coordinator_is_off() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        seed_stored_plan_with_flag(&db, &design_id, "Flag-off storage", "Flag-off CLI", false);

        let steps = PanicIfLlmCalledSteps {
            bg_coordinator_enabled: false,
        };
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert_eq!(
            outcome,
            PopulateOutcome::Staged {
                created: 2,
                edges: 1,
                skipped: 0,
                low_confidence: false,
            }
        );
    }

    #[tokio::test]
    async fn pre_existing_stored_plan_on_completed_design_still_materialises_with_flag_on() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        // Simulate a row submitted before editorial review was enabled (`review_round = 0`,
        // `review_status = 'pending'`, no review event or verdict) on an already-done design.
        seed_stored_plan_with_flag(&db, &design_id, "Legacy storage", "Legacy CLI", false);
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&design_id])
            .unwrap();

        let steps = PanicIfLlmCalledSteps {
            bg_coordinator_enabled: true,
        };
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert_eq!(
            outcome,
            PopulateOutcome::Staged {
                created: 2,
                edges: 1,
                skipped: 0,
                low_confidence: false,
            }
        );
    }

    #[tokio::test]
    async fn stored_plan_at_task_cap_with_existing_task_edge_does_not_trip_max_tasks() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        let existing = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product_id.clone())
                    .project_id(project_id.clone())
                    .name("Pre-existing foundation")
                    .build(),
            )
            .unwrap();
        let exec = db
            .create_execution(
                crate::work::CreateExecutionInput::builder()
                    .work_item_id(&design_id)
                    .kind(boss_protocol::ExecutionKind::ProjectDesign)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let plan = boss_protocol::ProjectPlan {
            entries: vec![
                boss_protocol::ProjectPlanEntry {
                    handle: Some("a".into()),
                    title: "Entry A".into(),
                    kind: TaskKind::ProjectTask,
                    deliverables: vec!["Deliver A".into()],
                    likely_changed_files: vec!["src/a.rs".into()],
                    estimated_changed_files: 1,
                    estimated_changed_lines: 60,
                    generated_deletions: None,
                    effort: EffortLevel::Small,
                    reasoning: "Bounded.".into(),
                    description: "Do A.".into(),
                    ordinal: Some(1),
                    deferred: false,
                },
                boss_protocol::ProjectPlanEntry {
                    handle: Some("b".into()),
                    title: "Entry B".into(),
                    kind: TaskKind::ProjectTask,
                    deliverables: vec!["Deliver B".into()],
                    likely_changed_files: vec!["src/b.rs".into()],
                    estimated_changed_files: 1,
                    estimated_changed_lines: 60,
                    generated_deletions: None,
                    effort: EffortLevel::Small,
                    reasoning: "Bounded.".into(),
                    description: "Do B.".into(),
                    ordinal: Some(2),
                    deferred: false,
                },
            ],
            edges: vec![
                ProposedEdge {
                    dependent: "a".into(),
                    prerequisite: existing.id.clone(),
                },
                ProposedEdge {
                    dependent: "b".into(),
                    prerequisite: design_id.clone(),
                },
            ],
            merge_order_hints: vec![],
            confidence: Confidence::High,
            notes: "At cap with edge to existing task.".into(),
        };
        let payload = boss_protocol::ProjectPlanProposalPayload {
            design_task_id: design_id.clone(),
            submitted_execution_id: exec.id.clone(),
            pr_url: Some("https://github.com/owner/repo/pull/1".into()),
            pr_head_sha: Some("head-sha".into()),
            plan,
        };
        let proposal = db
            .submit_worker_proposal_with_apply_flags(
                crate::work::SubmitWorkerProposalInput {
                    execution_id: &exec.id,
                    work_item_id: &design_id,
                    kind: boss_protocol::ProposalKind::ProjectPlan,
                    payload_json: &serde_json::to_string(&payload).unwrap(),
                    idempotency_key: "plan-at-cap",
                },
                crate::work::ProposalApplyFlags::default().with_background_coordinator(false),
            )
            .unwrap()
            .unwrap()
            .proposal;
        assert_eq!(proposal.state, boss_protocol::ProposalState::Applied);

        // max_tasks = 2 equals entries.len(); edges that name existing tasks
        // resolve as aliases and must not push validation over the cap.
        let steps = PanicIfLlmCalledSteps {
            bg_coordinator_enabled: false,
        };
        let outcome = Populator::run_operator(&db, &steps, &project_id, 2, true, &RecordingPublisher::default())
            .await
            .unwrap();
        assert_eq!(
            outcome,
            PopulateOutcome::Staged {
                created: 2,
                edges: 2,
                skipped: 0,
                low_confidence: false,
            }
        );
    }

    #[tokio::test]
    async fn background_coordinator_off_materialises_changes_requested_and_escalated_plans() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        seed_stored_plan(&db, &design_id, "Storage slice", "CLI slice");

        // Move the plan to ChangesRequested while the flag was on.
        let event = db.get_active_gatekeeper_event_for_item(&design_id).unwrap().unwrap();
        db.mark_gatekeeper_event_evaluating(&event.id, Some("tok-bg")).unwrap();
        let binding = boss_work_db::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "tok-bg".into(),
        };
        db.resolve_structured_gatekeeper_event(
            &binding,
            &boss_protocol::GatekeeperOutcome {
                situation: "Submitted plan has findings.".into(),
                decision: "Request changes.".into(),
                reason: "Needs split.".into(),
                actions: vec!["Returned findings.".into()],
            },
            boss_protocol::GatekeeperResolution::ProjectPlanReview {
                verdict: boss_protocol::ProjectPlanReviewVerdict::RequestChanges,
                findings: vec!["Split storage and CLI.".into()],
                question: None,
            },
        )
        .unwrap();

        // Emergency kill switch: turning background_coordinator OFF must allow
        // deterministic materialisation without any database edit.
        let steps = PanicIfLlmCalledSteps {
            bg_coordinator_enabled: false,
        };
        let outcome = Populator::run(
            &db,
            &steps,
            &ctx(&product_id, &project_id, &design_id),
            DEFAULT_MAX_TASKS,
            &RecordingPublisher::default(),
        )
        .await;
        assert_eq!(
            outcome,
            PopulateOutcome::Staged {
                created: 2,
                edges: 1,
                skipped: 0,
                low_confidence: false,
            }
        );
    }
}
