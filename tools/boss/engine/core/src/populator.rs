//! Materialise validated worker-submitted project plans after design merge or
//! an explicit `boss project plan` request. Missing plans fail explicitly; this path performs no
//! inference or network calls. Claims, validation, staging and audit remain
//! shared by automatic population and manual retries.

use std::sync::{Arc, OnceLock};

use boss_protocol::{
    CreateAttentionInput, FrontendEvent, PLANNER_OUTCOME_PLANNER_FAILED, PLANNER_OUTCOME_REJECTED_INVALID_BREAKDOWN,
    PLANNER_OUTCOME_SKIPPED_PRE_SEEDED, PLANNER_OUTCOME_STAGED, PlannerOutput, PlannerRun, TaskKind, WorkItem,
};

use crate::materializer::Materializer;
use crate::work::{ClaimPlannerRunInput, PlannerRunPatch, WorkDb};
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
/// Populator records the authoritative merged pointer in its audit trail.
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
// Runtime policy
// ---------------------------------------------------------------------------

/// Runtime policy for deterministic submitted-plan materialisation.
pub trait PopulatorSteps: Send + Sync {
    /// Route explicit missing-plan recovery to a design worker.
    fn project_plan_worker_recovery_enabled(&self) -> bool {
        true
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

/// Production runtime policy, read from live feature flags for each pass.
pub struct LivePopulatorSteps {
    pub project_plan_worker_recovery_enabled: bool,
    /// Live value of the `background_coordinator` feature flag.
    pub background_coordinator_enabled: bool,
    /// Live value of the `stored_plan_merge_validation` feature flag.
    pub stored_plan_merge_validation_enabled: bool,
    /// Live value of the `planner_mechanical_refactor_file_count_bypass` flag.
    pub mechanical_refactor_file_count_bypass_enabled: bool,
}

impl PopulatorSteps for LivePopulatorSteps {
    fn project_plan_worker_recovery_enabled(&self) -> bool {
        self.project_plan_worker_recovery_enabled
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
    /// A breakdown section was present but yielded no tasks. No-op.
    EmptyBreakdown,
    /// Proposal exceeded the cap; rejected whole (never truncated).
    RejectedTooMany { count: usize, max: usize },
    /// Proposal's graph was cyclic, or referenced an unknown/duplicate
    /// handle. Rejected whole.
    RejectedBadGraph { reason: String },
    /// The design doc's author-declared breakdown failed footprint
    /// validation, or the validated output did not match those entries.
    RejectedInvalidBreakdown { reason: String },
    /// The stored project plan was submitted for a different design PR than
    /// the one currently bound to the design task.
    RejectedStalePlan,
    /// No worker-submitted plan exists. No implementation tasks were created.
    MissingPlan,
    /// An existing or newly created design worker owns the missing plan.
    /// `hold` says what has to happen before that worker runs, if anything.
    DesignRequested { task_id: String, hold: Option<String> },
    /// A validated plan could not be applied transactionally.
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
            PopulateOutcome::EmptyBreakdown => "empty_breakdown",
            PopulateOutcome::RejectedTooMany { .. } => "rejected_too_many",
            PopulateOutcome::RejectedBadGraph { .. } => "rejected_cycle",
            PopulateOutcome::RejectedInvalidBreakdown { .. } => "rejected_invalid_breakdown",
            PopulateOutcome::RejectedStalePlan => "rejected_stale_plan",
            PopulateOutcome::Staged { .. } => "staged",
            PopulateOutcome::MissingPlan => "missing_plan",
            PopulateOutcome::DesignRequested { .. } => "design_requested",
            PopulateOutcome::PlannerFailed { .. } => "planner_failed",
            PopulateOutcome::Errored => "errored",
        }
    }
}

/// Result of [`Populator::attempt_plan`] — the load → validate steps shared by a claimed run ([`Populator::run_claimed`]) and a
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
    /// One of the validation failure or no-op outcomes a real run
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
    run_id: Option<&'a str>,
    max_tasks: usize,
    force: bool,
}

/// The Populator. A zero-sized entry point; the pass holds no state.
pub struct Populator;

impl Populator {
    /// Run one populate pass for the project named in `ctx`.
    ///
    /// Claims the project, validates its stored plan, applies it transactionally,
    /// then records the result and publishes an attention item.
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

        // From here every early return records a terminal outcome on the
        // claimed row. Terminal failures release the idempotency gate for a later re-plan.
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

    /// Resolve the design task for a project: the one that submitted the stored
    /// plan, else the first `kind = 'design'` task (the original, auto-created
    /// at `ordinal = 0` with the project). Used by [`Self::run_operator`] to build the same
    /// [`PopulateContext`] shape the merge trigger builds, so operator-
    /// initiated runs get an attention-item target and a
    /// `planner_runs.design_task_id` audit column just like trigger runs.
    fn design_task_id_for_project(db: &WorkDb, product_id: &str, project_id: &str) -> anyhow::Result<String> {
        if let Some(record) = db.project_plan_for_project(project_id)? {
            return Ok(record.design_task_id);
        }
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
        let has_existing_tasks = db
            .list_project_task_briefs(project_id)?
            .iter()
            .any(|(_, _, kind)| Self::is_pre_seed_kind(kind));
        if (force || !has_existing_tasks)
            && steps.project_plan_worker_recovery_enabled()
            && db.live_planner_run_for_project(project_id)?.is_none()
            && db.project_plan_for_project(project_id)?.is_none()
            && let Some(recovery) = db.request_project_plan_worker(project_id, has_existing_tasks)?
        {
            return Ok(PopulateOutcome::DesignRequested {
                task_id: recovery.task.id,
                hold: recovery.hold,
            });
        }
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
    /// (design §2 "Reusability" #2). Runs the same load → validate steps a real run would, but never claims the `planner_runs`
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
        let force = force || Self::plan_allows_existing(db, steps, project_id, None)?;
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
                .max_tasks(max_tasks)
                .force(force)
                .build(),
        )
        .await?
        {
            PlanAttempt::Terminal { outcome, body, .. } => Ok(PreviewOutcome::Terminal { outcome, message: body }),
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
        // 2. Approved plans, and plans recovered by a forced request, may include
        //    existing prerequisites or rows that already exist. Let validation
        //    check the combined graph and the Materializer deduplicate names,
        //    just as for a forced retry.
        let force = force || Self::plan_allows_existing(db, steps, &ctx.project_id, Some(&ctx.design_task_id))?;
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
                    .result_summary(format!(
                        "refused: project already has {n} implementation task(s): {tasks}"
                    ))
                    .build(),
                "Auto-populate skipped: project already has tasks",
                format!(
                    "Skipped auto-populate: existing implementation tasks: {tasks}. \
                     No approved stored plan is eligible to merge with these tasks under the current feature flags. \
                     Inspect `boss project plan <project> --dry-run --force` before retrying with `--force`. \
                     A stored plan is reused without re-planning; missing plans require a design worker."
                ),
                publisher,
            )
            .await;
            return Ok(PopulateOutcome::SkippedPreSeeded {
                existing: n,
                tasks: task_names,
            });
        }

        // Consume and validate the stored project plan — shared with the operator's
        // dry-run preview ([`Self::preview`]).
        match Self::attempt_plan(
            db,
            steps,
            AttemptPlanParams::builder()
                .project_id(&ctx.project_id)
                .product_id(&ctx.product_id)
                .design_task_id(&ctx.design_task_id)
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
            PlanAttempt::Valid { output, low_confidence } => {
                Self::apply_and_stage(db, ctx, run_id, &output, low_confidence, publisher).await
            }
        }
    }

    /// Load and validate a submitted plan. A preview performs no writes;
    /// a claimed run records its validation result in the audit ledger.
    async fn attempt_plan(
        db: &WorkDb,
        steps: &dyn PopulatorSteps,
        params: AttemptPlanParams<'_>,
    ) -> anyhow::Result<PlanAttempt> {
        // 3. Stored structured project plan (deterministic source of truth).
        //    When a design task has submitted a project plan, materialisation
        //    uses ONLY that stored plan once editorial review has approved it —
        //    never an unapproved plan. Invalid stored plans fail loudly; there is
        //    no other source of tasks.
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

        let message = missing_plan_message(steps.project_plan_worker_recovery_enabled());
        Ok(PlanAttempt::Terminal {
            outcome: PopulateOutcome::MissingPlan,
            patch: PlannerRunPatch::builder()
                .outcome(PLANNER_OUTCOME_PLANNER_FAILED)
                .result_summary(message)
                .build(),
            title: "Auto-populate stopped: no submitted project plan",
            body: message.to_owned(),
        })
    }

    /// Deterministically validate and prepare a stored [`boss_protocol::ProjectPlanRecord`]
    /// for materialisation. Uses the shared rollout policy in [`WorkDb`]:
    /// refuses any unapproved plan when editorial review applies (flag on, or
    /// an active review event / verdict exists), while allowing flag-off and pre-existing rows on completed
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
                ProjectPlanReviewStatus::AwaitingMergeApproval => format!(
                    "stored project plan for design task {} is awaiting the repo owner's explicit Merge approval of its plan size and scope disclosures (round {round})",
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
                        "The submitted plan passed validation but could not be applied \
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

        let mut repository_note = String::new();
        if !result.repository_held.is_empty() {
            repository_note.push_str(&format!(
                " Held with a repository mismatch because their plan entry names a repository their product \
                 does not work in: {}. To resolve a hold, file the work in the product that owns the \
                 repository, re-create the held task's blocking edges (both its prerequisites and its \
                 dependents) on the replacement, and only then archive the held task; moving it on the \
                 board does not change its product.",
                result.repository_held.join(", ")
            ));
        }
        if !result.repository_disagreements.is_empty() {
            repository_note.push_str(&format!(
                " Existing tasks left unchanged although their plan entry names a different repository \
                 (already started or declared separately): {}.",
                result.repository_disagreements.join(", ")
            ));
        }

        let (title, body) = if low_confidence {
            (
                "Auto-populate: review staged tasks (low confidence)",
                format!(
                    "Auto-populated {created} staged task(s) and {edges} dependency edge(s) from the \
                     merged design doc, but the submitted plan is marked **low confidence**. \
                     Scrutinise the tasks on the kanban, then run `boss project release <project>` to \
                     begin dispatch (or `boss project unpopulate <project>` to undo).{repository_note}"
                ),
            )
        } else {
            (
                "Auto-populate: review & release staged tasks",
                format!(
                    "Auto-populated {created} staged task(s) and {edges} dependency edge(s) from the \
                     merged design doc. They are staged (not dispatching). Review them on the kanban, \
                     then run `boss project release <project>` to begin dispatch (or \
                     `boss project unpopulate <project>` to undo).{repository_note}"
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

    /// Settle the run, invalidate the product work topic, and surface attention.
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

/// Explain missing-plan recovery using the current runtime policy.
pub fn missing_plan_message(recovery_enabled: bool) -> &'static str {
    if recovery_enabled {
        "No submitted project plan exists for this design. No implementation tasks were created. Run `boss project plan <project>` to request a design worker that submits a plan with `boss propose project-plan`."
    } else {
        "No submitted project plan exists for this design. No implementation tasks were created. Automatic recovery task creation is disabled by project_plan_worker_recovery. A design worker must submit a plan with `boss propose project-plan` before population can proceed."
    }
}

// ---------------------------------------------------------------------------
// Production wiring: install-once capability + background enqueue
// ---------------------------------------------------------------------------

/// Startup-installed configuration for the auto-populate feature. Held in a
/// process-wide [`OnceLock`] so the merge-trigger hook (deep in the poller's
/// call chain, which only has a `&WorkDb`) can enqueue a populate without
/// threading the policy, cap, and publisher through every poller signature.
/// Contexts that never [`install`] it — the merge-poller unit tests, non-server
/// callers — make [`enqueue_from_merge`] a no-op.
pub struct PopulatorConfig {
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
/// task so the poller loop never blocks on materialisation. A no-op when the
/// capability has not been [`install`]ed (tests / non-server contexts).
pub fn enqueue_from_merge(work_db: &WorkDb, ctx: PopulateContext) {
    let Some(config) = POPULATOR.get() else {
        tracing::debug!(project_id = %ctx.project_id, "populator: not installed; skipping auto-populate enqueue");
        return;
    };
    let db = work_db.clone();
    let steps = LivePopulatorSteps {
        project_plan_worker_recovery_enabled: config.feature_flags.is_enabled("project_plan_worker_recovery"),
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
    use boss_protocol::{Confidence, CreateProjectInput, CreateTaskInput, EffortLevel, ProposedEdge};

    use crate::work::WorkDb;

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
    mod recovery_tests;
    mod repository_tests;
    mod stored_plan_tests;

    struct StoredPlanSteps {
        bg_coordinator_enabled: bool,
    }

    impl PopulatorSteps for StoredPlanSteps {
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
                    target_repo_remote_url: None,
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
                    target_repo_remote_url: None,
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
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2, pr_head_sha = ?3 WHERE id = ?1",
                rusqlite::params![design_id, payload.pr_url, payload.pr_head_sha],
            )
            .unwrap();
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
    async fn project_plan_materialisation_uses_only_approved_stored_plan() {
        let db = open();
        let (product_id, project_id, design_id) = seed(&db);
        seed_stored_plan(&db, &design_id, "Storage capability", "CLI capability");

        let steps = StoredPlanSteps {
            bg_coordinator_enabled: true,
        };

        // 1. Pending stored plan is refused.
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

        // 2. ChangesRequested stored plan is also refused.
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

        // 3. Resubmit and approve -> deterministic materialisation succeeds.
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

        let steps = StoredPlanSteps {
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

        let steps = StoredPlanSteps {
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
                    target_repo_remote_url: None,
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
                    target_repo_remote_url: None,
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
        let steps = StoredPlanSteps {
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
        let steps = StoredPlanSteps {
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
