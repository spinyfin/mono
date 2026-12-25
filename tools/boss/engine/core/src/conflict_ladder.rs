//! Escalation ladder for in-review merge conflicts.
//!
//! Rung 1 leases a workspace and runs an engine-direct rebase. Cube can
//! collapse replay-only conflicts when it proves that the final tree is
//! unchanged. A clean pushed result retires without dispatching a worker.
//! Live writers defer workspace work so the engine cannot rewrite history
//! underneath an active worker.
//!
//! Rung 0 applies deterministic resolvers to residual conflicts: lockfile
//! regeneration, the per-path rules in the Boss-side
//! `conflict-recipes.toml`, and keep-both for same-spot insertions. Every
//! file must resolve and the result must push before the attempt retires.
//! Otherwise a bounded residue qualifies for the small rung-2 worker;
//! larger conflicts use the full rung-3 worker. Worker dispatch acquires
//! and positions its own lease.
//!
//! ## Mechanical-resolution deletion gate
//!
//! Every pushed mechanical resolution passes the same both-parent deletion
//! tripwire as worker resolutions. A flagged deletion halts the attempt in
//! `blocked: deletion_signoff` until a human explicitly approves it.
//! Neither checkpoint errors nor a clean rebase bypass this gate. CI and
//! review failures use the ordinary revision lifecycle.
//! Attempts deduplicate identical base/head states, and the churn guard
//! bounds attempts across changing states.

use boss_deterministic_resolvers::{
    ConflictRecipe, ConflictRecipesStore, ConflictRules, ConflictedFile, DeclinedFile, FailedFile, KeepBothRule,
    RegistryResolution, ResolvedFile, ResolverRegistry,
};
use boss_protocol::{ConflictRecipeView, ConflictRulesView, FrontendEvent, KeepBothRuleView};

use boss_execution_contracts::{CubeClient, ExecutionPublisher};

use crate::merge_poller::stored_pr_number;
use crate::work::{ConflictResolution, PendingMergeCheck, WorkDb};
use boss_host_execution::types::CubeWorkspaceLease;

/// Builds the rung-0 resolver registry for a base revision (e.g.
/// `main@origin`). Production uses [`configured_resolvers`] over the
/// per-path rules; tests inject a registry whose resolvers do not need a
/// host toolchain.
pub(crate) type ResolverFactory<'a> = &'a (dyn Fn(&str) -> ResolverRegistry + Send + Sync);

/// The shipped lockfile and keep-both resolvers, seeded from `base_revision`.
#[cfg(test)]
pub(crate) fn builtin_resolvers(base_revision: &str) -> ResolverRegistry {
    ResolverRegistry::with_builtins_from_base(base_revision)
}

/// The per-path conflict rules, read from
/// `conflict-recipes.toml` beside the work database. The file is Boss-side
/// configuration, never part of a product repository, so a PR cannot
/// change what the engine runs on its own conflict.
///
/// Read once per attempt, so an edit takes effect on the next conflict
/// without a restart. A missing file is the normal case and yields no
/// rules. A file that does not parse yields no rules either, and says so:
/// half of a broken rule file is not applied.
pub(crate) fn load_conflict_rules(work_db: &WorkDb) -> ConflictRules {
    if work_db.is_in_memory() {
        return ConflictRules::default();
    }
    let Some(state_root) = work_db.path().parent() else {
        return ConflictRules::default();
    };
    let store = ConflictRecipesStore::new(ConflictRecipesStore::default_path(state_root));
    match store.load_rules() {
        Ok(rules) => rules,
        Err(err) => {
            tracing::warn!(
                path = %store.path().display(),
                error = %format!("{err:#}"),
                "conflict_ladder: conflict rules file is invalid; ignoring all configured rules",
            );
            ConflictRules::default()
        }
    }
}

/// The rules [`load_conflict_rules`] reads, in their wire form, for the
/// worker-facing `GetConflictRules` read. Workers get the same rules rung 0
/// runs with, from the engine, never from the Boss state directory.
pub fn conflict_rules_view(work_db: &WorkDb) -> ConflictRulesView {
    let ConflictRules { recipes, keep_both } = load_conflict_rules(work_db);
    ConflictRulesView {
        recipes: recipes
            .into_iter()
            .map(
                |ConflictRecipe {
                     name,
                     glob,
                     resolve_command,
                     verify_command,
                     workdir,
                 }| ConflictRecipeView {
                    name,
                    glob,
                    resolve_command,
                    verify_command,
                    workdir,
                },
            )
            .collect(),
        keep_both: keep_both
            .into_iter()
            .map(
                |KeepBothRule {
                     name,
                     glob,
                     format_command,
                 }| KeepBothRuleView {
                    name,
                    glob,
                    format_command,
                },
            )
            .collect(),
        ..Default::default()
    }
}

/// The shipped resolvers plus `rules`, seeded from `base_revision`. Rules
/// that do not compile are dropped as a set, with a warning.
pub(crate) fn configured_resolvers(rules: &ConflictRules, base_revision: &str) -> ResolverRegistry {
    ResolverRegistry::with_rules_from_base(base_revision, rules).unwrap_or_else(|err| {
        tracing::warn!(
            error = %err,
            "conflict_ladder: a per-path conflict rule is invalid; rung 0 runs with the built-in resolvers only",
        );
        ResolverRegistry::with_builtins_from_base(base_revision)
    })
}

/// A leased workspace plus the resolver registry rung 0 uses against it.
pub(crate) struct RungWorkspace<'a> {
    pub(crate) lease: &'a CubeWorkspaceLease,
    pub(crate) resolvers: ResolverFactory<'a>,
    /// Remote-tracking ref the PR was rebased onto, as cube reported it
    /// (its GitHub remote is not necessarily named `origin`). `None` falls
    /// back to `<base_branch>@origin`.
    pub(crate) base_ref: Option<String>,
    pub(crate) refusal: WorkspaceRefusal,
    /// Draft delivery carry-forward policy for this mechanical rung.
    pub(crate) carry_policy: DraftCarryForwardPolicy,
}

/// The escalation-ladder rung a resolution was produced at, recorded in
/// `conflict_resolutions.resolved_by_rung` for telemetry. Rung 0
/// (deterministic resolvers) and rung 1 (engine-direct rebase) are produced
/// by this harness; rung 2 (the small focused resolution agent) is
/// stamped by [`rung2_eligible`]'s caller before it spawns the revision;
/// rung 3 (full worker) is stamped by the existing retire paths.
const RUNG_DETERMINISTIC_RESOLVER: i64 = 0;
const RUNG_ENGINE_DIRECT_REBASE: i64 = 1;

/// Prefix stamped on every rung-1 lease's `--task` label, followed by
/// `crate::ladder_lease_reap::engine_install_id()` and a space, then
/// `candidate.work_item_id` (see `try_mechanical_rungs` below). Exposed so
/// `crate::ladder_lease_reap`'s startup sweep can scope itself to exactly
/// the leases this engine's conflict-ladder code created *on this
/// install* — never a worker or human lease, and never a lease created by
/// a different engine install sharing the same cube pool.
pub(crate) const RUNG1_TASK_LABEL_PREFIX: &str = "conflict-ladder rung1 ";

/// Prefix stamped on merge-intent lockfile-verification leases, followed by
/// `crate::ladder_lease_reap::engine_install_id()` and a space, then a
/// purpose suffix. Distinct from [`RUNG1_TASK_LABEL_PREFIX`] so `cube
/// workspace list` does not label a verifier lease as ladder rung 1, while
/// remaining in the startup reaper's engine-owned short-lease set.
pub(crate) const LOCKFILE_VERIFY_TASK_LABEL_PREFIX: &str = "merge-intent lockfile-verify ";

/// Enable deterministic resolution after rung 1 leaves residual conflicts.
/// Both mechanical rungs vet their pushed result with the deletion tripwire.
/// Lockfile-only residuals can therefore retire without a worker, including
/// repeat conflicts (see spinyfin/mono#2032).
const RUNG0_APPLY_LIVE: bool = true;

/// Rung 2: the escalation-ladder rung a resolution was produced at when
/// a small, focused, pre-staged agent — not a cold full worker — resolved
/// it. Recorded in `conflict_resolutions.resolved_by_rung` by
/// [`crate::conflict_watch`] via [`crate::work::WorkDb::stamp_conflict_resolution_rung`]
/// at spawn time, before the revision has actually run, so the later
/// default-to-rung-3 stamp (`mark_conflict_resolution_succeeded`) is a
/// no-op `COALESCE`.
pub(crate) const RUNG_SMALL_RESOLUTION_AGENT: i64 = 2;

/// Upper bound on residual conflicted files rung 2 will accept. Above this,
/// the conflict is treated as large/architectural (design's rung-3 decline
/// condition) and climbs straight to the full worker. Conservative default
/// (single-file only) pending the open design question ("should rung 2 be
/// capped to single-file semantic conflicts in v1?",
/// `merge-conflict-reduction-and-fast-resolution-for-parallel-tasks.attentions.json`)
/// — easy to raise once the small-agent profile has telemetry behind it.
pub(crate) const RUNG2_MAX_RESIDUAL_FILES: usize = 1;
/// Result of running the mechanical rungs against a fresh conflict attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LadderOutcome {
    /// A mechanical rung produced a resolution: the attempt is retired, the
    /// parent is back in Review, and the success events are published. The
    /// caller must NOT spawn a worker revision.
    Retired,
    /// A mechanical rung (0 or 1) pushed a resolution, but the
    /// both-parents deletion tripwire rejected it
    /// ([`halt_attempt_for_deletion_signoff`]): the attempt is halted in
    /// `blocked: deletion_signoff` pending operator sign-off — the same
    /// state rung 2/3's worker-driven resolutions land in on the same
    /// tripwire — rather than retired as a success. Like `Retired`, the
    /// caller must NOT spawn a worker revision (there is no automatic
    /// remediation for a flagged deletion), but callers must not log or
    /// report this as an auto-resolution.
    ///
    /// `had_conflicts` is true when a mechanical rung actually resolved
    /// residual conflicted files (rung 0) before the tripwire fired. A
    /// clean rung-1 rebase that never conflicted reports `false` so a
    /// CI-merge rebase can stay tagged `ci_merge_rebase` instead of being
    /// reclassified as a succeeded conflict.
    HaltedForSignoff { had_conflicts: bool },
    /// No mechanical rung produced a resolution (rung 1 unavailable, the
    /// rebase errored, or residual conflicts remain). The caller falls
    /// through to the existing worker-spawn path. Any leased workspace has
    /// already been released.
    ///
    /// `residual_conflict_files` is the number of files rung 1's rebase
    /// left conflicted, when known — `None` when the harness never got far
    /// enough to run the rebase (ensure_repo/goto/rebase-transport
    /// failures) or the rebase was clean-but-unpushed. The caller passes
    /// this to [`rung2_eligible`] to decide whether the next worker spawn
    /// should use rung 2's small-agent profile or climb straight to rung 3.
    ///
    /// `reason` is the specific, true cause of the fall-through (e.g. "rung
    /// 0 resolved every residual file but the push failed" vs. "rung 0
    /// declined: no applicable resolver"), carried alongside the enum
    /// variant so a caller logging the canonical routing verdict (see
    /// [`log_routing_verdict`]) reports the real cause instead of a generic
    /// stand-in — conflating distinct causes under one static message was
    /// exactly the verdict-mislabel bug this field exists to prevent.
    FellThrough {
        residual_conflict_files: Option<usize>,
        reason: &'static str,
    },
    /// Rung 1 could not even be attempted this pass: leasing a workspace
    /// failed twice in a row (the initial attempt and one retry — see
    /// [`lease_workspace_with_one_retry`]). This is deliberately distinct from
    /// [`Self::FellThrough`]: a lease failure is an infrastructure hiccup
    /// (the incident that motivated this variant was a transient cube
    /// dirty-reclaim refusal — `LeaseExpiredWorkspaceDirty`, cube exit code
    /// 7 — that a retry 3 seconds later cleared), not evidence that the
    /// conflict is large/semantic. The caller must NOT spawn a worker
    /// revision on this signal — escalating straight to the most expensive
    /// rung on a pure infra failure is exactly the bug this variant exists
    /// to close. The attempt stays `pending` with no `revision_task_id`, so
    /// the ladder is retried in full on the next `conflict_watch` tick.
    ///
    /// Only the lease failure produces this. A resolver that ran and failed
    /// on a conflict whose every leftover file is a generated lockfile is
    /// deterministic for the PR head and is reported through
    /// [`Self::LockfileRegenerationFailed`] instead, so it cannot retry
    /// silently forever; a resolver failure on a mixed conflict falls
    /// through to a worker.
    MechanicalRungsUnavailable,
    /// A worker is live on this PR's chain (the root or any revision, in
    /// `claimed`, `running` or `waiting_human`; reviews excluded), so the
    /// engine must not rewrite the PR branch's commits in the shared jj store
    /// underneath it. Checked before any repo access or lease, so nothing was
    /// leased, positioned or rebased. The caller spawns nothing and leaves the
    /// attempt `pending` (retried on a later tick, like
    /// [`Self::MechanicalRungsUnavailable`]); the live writer owns the branch
    /// until it finishes, and a conflict it leaves behind is picked up then.
    DeferredForLiveWriter,
    /// Cube refused workspace preparation. The failed attempt and its error
    /// remain visible while the background queue checks for recovery; no
    /// worker revision can fix a workspace it cannot enter.
    WorkspacePreparationFailed,
    /// Every residual conflicted file was a generated lockfile, but its
    /// regeneration failed operationally (tool missing from `PATH`, no
    /// network, the tool itself erroring, the lockfile absent on the base).
    /// The attempt has been marked `failed` with the specific resolver
    /// reason, an attention item names it, and the parent stays
    /// `blocked: merge_conflict`. The caller must NOT spawn a worker (the
    /// failure is environmental, not a semantic conflict) and must not
    /// retry: the terminal attempt row is keyed on the PR head, so a new
    /// attempt only starts once a new head is pushed (or a human retries).
    LockfileRegenerationFailed,
}

/// Emits the single canonical decision line for a conflicted-PR
/// evaluation, so "did the deterministic path fire, and why (not)?" is
/// always answerable from the engine trace by grepping this one event
/// name — instead of reconstructing it from scattered debug-level branch
/// logging or, worse, finding nothing at all (mono#1398/#1764,
/// spinyfin/mono#2032: this decision has previously been silent).
///
/// `verdict` is one of:
/// - `"deterministic"` — a mechanical rung (0 or 1) produced or halted a
///   resolution; no worker revision was spawned.
/// - `"generic"` — no mechanical rung applied; a full (or small-agent,
///   rung 2) worker revision will be spawned.
/// - `"skip"` — the ladder was never attempted at all (e.g. the
///   `conflict_ladder_mechanical_rebase` feature flag was set to `false`).
pub(crate) fn log_routing_verdict(
    work_item_id: &str,
    pr: Option<u64>,
    conflicted_files: &[String],
    verdict: &str,
    reason: &str,
) {
    tracing::info!(
        work_item_id,
        pr,
        conflicted_files = ?conflicted_files,
        verdict,
        reason,
        "conflict_ladder: routing verdict",
    );
}

/// Persist decisions for CLI inspection and bounded tier/outcome counters.
/// A blank `reason` is replaced with `{tier} {outcome}` so every ladder exit
/// writes a non-null history entry even when per-file details were empty.
pub(crate) fn record_tier(work_db: &WorkDb, attempt: &ConflictResolution, tier: &str, outcome: &str, reason: &str) {
    let fallback;
    let reason = if reason.trim().is_empty() {
        fallback = format!("{tier} {outcome}");
        fallback.as_str()
    } else {
        reason
    };
    if let Err(err) = work_db.record_conflict_ladder_outcome(&attempt.id, tier, outcome, reason) {
        tracing::error!(attempt_id = %attempt.id, tier, outcome, ?err, "conflict_ladder: could not persist tier decision");
    }
}

fn format_declined_file(file: &DeclinedFile) -> String {
    if file.matched_resolver {
        format!("{}: resolver ran and declined: {}", file.path, file.reason)
    } else {
        format!("{}: no resolver applies to this file", file.path)
    }
}

/// Record a rung-0 registry decline/failure. Empty per-file lists still
/// persist `reason` rather than leaving `ladder_reason` NULL.
pub(crate) fn record_rung0_registry_decline(
    work_db: &WorkDb,
    attempt: &ConflictResolution,
    declined: &[DeclinedFile],
    failed: &[FailedFile],
    reason: &str,
) {
    let details = declined
        .iter()
        .map(format_declined_file)
        .chain(failed.iter().map(|f| format!("{}: {}", f.path, f.reason)))
        .collect::<Vec<_>>()
        .join("; ");
    record_tier(
        work_db,
        attempt,
        "deterministic",
        if failed.is_empty() { "declined" } else { "failed" },
        if details.is_empty() { reason } else { &details },
    );
}

/// Rung 2 eligibility: a bounded set of residual conflicted files is
/// "genuine semantic overlap" a small focused agent may attempt; zero files
/// means rung 1 never actually left a residue to hand off (a lease/goto/
/// rebase-transport failure, or a clean-but-unpushed rebase) and more than
/// [`RUNG2_MAX_RESIDUAL_FILES`] is treated as a large/architectural conflict
/// that declines rung 2 up front, per the design's rung-3 decline condition.
pub(crate) fn rung2_eligible(residual_conflict_files: Option<usize>) -> bool {
    matches!(residual_conflict_files, Some(n) if n > 0 && n <= RUNG2_MAX_RESIDUAL_FILES)
}

/// What a rung does when Cube refuses to prepare its workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceRefusal {
    /// Fail the attempt and surface a conflict stop: the PR needs the rebase.
    StopRemediation,
    /// Drop the attempt and leave the card as it is: the rebase was optional.
    DropAttempt,
}

/// Runtime policy controlling draft PR delivery carry-forward after a
/// mechanical engine rebase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DraftCarryForwardPolicy {
    pub enabled: bool,
    pub declarations_required: bool,
}

impl Default for DraftCarryForwardPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            declarations_required: true,
        }
    }
}

impl DraftCarryForwardPolicy {
    /// Resolve the kill switch and run-terminal policy at a mechanical-rung
    /// entry point. Callers pass the result explicitly so no path silently
    /// falls back to the defaults.
    pub fn from_feature_flags(flags: Option<&boss_feature_flags::FeatureFlagsStore>) -> Self {
        match flags {
            Some(flags) => {
                let terminal = flags.worker_terminal_policy();
                Self {
                    enabled: flags.is_enabled(boss_feature_flags::DRAFT_PR_ENGINE_REBASE_CARRY_FORWARD_FLAG),
                    declarations_required: terminal.run_done && terminal.inference_recovery_only,
                }
            }
            None => Self::default(),
        }
    }
}

/// How one mechanical-rung invocation treats a refused workspace and draft
/// delivery carry-forward. Bundled so the rung internals stay under the
/// argument-count lint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RungExecutionPolicy {
    pub(crate) refusal: WorkspaceRefusal,
    pub(crate) carry_policy: DraftCarryForwardPolicy,
}

/// Attempt the mechanical rungs (rung 1 today) for a freshly-detected,
/// live conflict attempt. Returns [`LadderOutcome::Retired`] when the
/// conflict was resolved with no agent, or [`LadderOutcome::FellThrough`]
/// when the caller should continue to the worker-spawn path.
///
/// Any error along the lease → position → rebase path is non-fatal: it is
/// logged and treated as "rung 1 unavailable", so a transient cube/GitHub
/// failure degrades to today's worker path rather than dropping the signal.
pub async fn try_mechanical_rungs(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: &dyn CubeClient,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    policy: DraftCarryForwardPolicy,
) -> LadderOutcome {
    let refusal = WorkspaceRefusal::StopRemediation;
    try_mechanical_rungs_on_refusal(work_db, publisher, cube_client, candidate, attempt, refusal, policy).await
}

/// [`try_mechanical_rungs`] with the caller's choice of what a refused
/// workspace does to the card.
pub(crate) async fn try_mechanical_rungs_on_refusal(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: &dyn CubeClient,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    refusal: WorkspaceRefusal,
    policy: DraftCarryForwardPolicy,
) -> LadderOutcome {
    let rules = load_conflict_rules(work_db);
    if !rules.is_empty() {
        tracing::info!(
            recipes = rules.recipes.len(),
            keep_both_rules = rules.keep_both.len(),
            "conflict_ladder: loaded per-path conflict rules for rung 0",
        );
    }
    let resolvers = |base_revision: &str| configured_resolvers(&rules, base_revision);
    run_mechanical_rungs(
        work_db,
        publisher,
        cube_client,
        candidate,
        attempt,
        &resolvers,
        RungExecutionPolicy {
            refusal,
            carry_policy: policy,
        },
    )
    .await
}

/// [`try_mechanical_rungs`] with an injectable rung-0 resolver registry.
#[cfg(test)]
pub(crate) async fn try_mechanical_rungs_with(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: &dyn CubeClient,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    resolvers: ResolverFactory<'_>,
    policy: DraftCarryForwardPolicy,
) -> LadderOutcome {
    let refusal = WorkspaceRefusal::StopRemediation;
    run_mechanical_rungs(
        work_db,
        publisher,
        cube_client,
        candidate,
        attempt,
        resolvers,
        RungExecutionPolicy {
            refusal,
            carry_policy: policy,
        },
    )
    .await
}

async fn run_mechanical_rungs(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: &dyn CubeClient,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    resolvers: ResolverFactory<'_>,
    policy: RungExecutionPolicy,
) -> LadderOutcome {
    let Some(pr_number) = stored_pr_number(&candidate.pr_url).filter(|n| *n > 0) else {
        tracing::debug!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            "conflict_ladder: could not parse PR number; skipping rung 1",
        );
        let reason = "could not parse a PR number from pr_url; mechanical rungs skipped";
        log_routing_verdict(&candidate.work_item_id, None, &[], "generic", reason);
        record_tier(work_db, attempt, "engine_rebase", "fell_through", reason);
        return LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason,
        };
    };
    let pr_number = pr_number as u64;

    // The engine's rebase and push rewrite the PR branch's history in the
    // shared jj store, and a live worker on the same chain follows those
    // rewrites from its own workspace at the same time. Concurrent operations
    // on one branch are what produce divergence, so prevent the overlap
    // instead of repairing it afterwards: with a live writer, do nothing now.
    // The hold also keeps dispatch from starting a worker on this chain while
    // the lease, rebase and push below are running, and is released when this
    // function returns on any path.
    let _chain_hold = match hold_chain_for_engine_rebase(work_db, &candidate.work_item_id) {
        Ok(hold) => hold,
        Err(writers) => {
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr = pr_number,
                attempt_id = %attempt.id,
                live_writers = %writers,
                "conflict_ladder: a worker is live on this PR's chain; deferring the engine rebase",
            );
            log_routing_verdict(
                &candidate.work_item_id,
                Some(pr_number),
                &[],
                "skip",
                "a worker is live on this PR's chain; engine rebase deferred until it finishes",
            );
            record_tier(
                work_db,
                attempt,
                "engine_rebase",
                "deferred",
                if writers.trim().is_empty() {
                    "a worker is live on this PR's chain; engine rebase deferred until it finishes"
                } else {
                    &writers
                },
            );
            return LadderOutcome::DeferredForLiveWriter;
        }
    };

    // A prior conflict attempt on the same PR head and unchanged observed base
    // that already checkpointed a local resolution in `preserved/<exec>` must
    // be resumed directly by the next worker (`recovery_predecessor` +
    // `restore_preserved`), not discarded by another `cube workspace rebase`
    // rewriting the PR bookmark onto conflicted commits. When the target base
    // has moved, the query returns `false` so Rung 1 can try a fresh rebase.
    if work_db
        .conflict_attempt_has_preserved_predecessor(&attempt.id)
        .unwrap_or(false)
    {
        let reason = "prior conflict attempt already preserved a local resolution; skipping engine rebase";
        log_routing_verdict(&candidate.work_item_id, Some(pr_number), &[], "generic", reason);
        record_tier(work_db, attempt, "engine_rebase", "fell_through", reason);
        return LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason,
        };
    }

    // One INFO line at ladder entry so "was any mechanical rung invoked for
    // this conflict?" is answerable from the engine trace (mono#1398/#1764:
    // the ladder was running silently / never reached). Escalation and
    // outcome lines follow from `run_rung1_in_lease_with` / `attempt_rung0`.
    tracing::info!(
        work_item_id = %candidate.work_item_id,
        pr = pr_number,
        attempt_id = %attempt.id,
        "conflict_ladder: entering mechanical rungs (rung 1 engine-direct rebase)",
    );

    // The engine-direct rebase needs a workspace positioned on the PR. Resolve
    // the task's effective repo (per-task override beats the product default)
    // to lease against.
    let repo_remote = match work_db.resolve_repo_for_task(&candidate.work_item_id) {
        Ok(Some(url)) => url,
        Ok(None) => {
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                "conflict_ladder: no repo_remote_url resolves for work item; skipping rung 1",
            );
            let reason = "no repo_remote_url resolves for this work item; mechanical rungs skipped";
            log_routing_verdict(&candidate.work_item_id, Some(pr_number), &[], "generic", reason);
            record_tier(work_db, attempt, "engine_rebase", "fell_through", reason);
            return LadderOutcome::FellThrough {
                residual_conflict_files: None,
                reason,
            };
        }
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                ?err,
                "conflict_ladder: failed to resolve repo_remote_url; skipping rung 1",
            );
            let reason = "failed to resolve repo_remote_url; mechanical rungs skipped";
            log_routing_verdict(&candidate.work_item_id, Some(pr_number), &[], "generic", reason);
            record_tier(
                work_db,
                attempt,
                "engine_rebase",
                "fell_through",
                &format!("{reason}: {err:#}"),
            );
            return LadderOutcome::FellThrough {
                residual_conflict_files: None,
                reason,
            };
        }
    };

    let repo = match cube_client.ensure_repo(&repo_remote).await {
        Ok(repo) => repo,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                repo_remote = %repo_remote,
                error = %format!("{err:#}"),
                "conflict_ladder: ensure_repo failed; skipping rung 1",
            );
            let reason = "ensure_repo failed; mechanical rungs skipped";
            log_routing_verdict(&candidate.work_item_id, Some(pr_number), &[], "generic", reason);
            record_tier(
                work_db,
                attempt,
                "engine_rebase",
                "fell_through",
                &format!("{reason}: {err:#}"),
            );
            return LadderOutcome::FellThrough {
                residual_conflict_files: None,
                reason,
            };
        }
    };

    let task_label = format!(
        "{RUNG1_TASK_LABEL_PREFIX}{} {}",
        crate::ladder_lease_reap::engine_install_id(),
        candidate.work_item_id
    );
    let lease = match lease_workspace_with_one_retry(cube_client, &repo.repo_id, &task_label).await {
        Ok(lease) => lease,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                repo_id = %repo.repo_id,
                error = %format!("{err:#}"),
                "conflict_ladder: could not lease a workspace for rung 1 after retry; mechanical rungs \
                 unavailable this attempt",
            );
            // A lease-stage error (unreachable remote, clone or fetch failure)
            // is not by itself a deterministic refusal of this PR's branch, so
            // the next conflict_watch tick tries again, but only a bounded
            // number of consecutive times: a persistent failure (unregistered
            // repo, clone failure) must fail the attempt with Cube's last
            // error and surface it, not spin silently.
            let failures = match work_db.record_rung1_lease_failure(&attempt.id) {
                Ok(count) => count,
                Err(db_err) => {
                    tracing::error!(attempt_id = %attempt.id, ?db_err, "conflict_ladder: could not count rung-1 lease failure");
                    0
                }
            };
            if failures >= boss_work_db::MAX_RUNG1_LEASE_FAILURES {
                log_routing_verdict(
                    &candidate.work_item_id,
                    Some(pr_number),
                    &[],
                    "skip",
                    "rung-1 lease kept failing; attempt failed with the last Cube error",
                );
                halt_workspace_failure(work_db, publisher, candidate, attempt, &err, policy.refusal).await;
                return LadderOutcome::WorkspacePreparationFailed;
            }
            log_routing_verdict(
                &candidate.work_item_id,
                Some(pr_number),
                &[],
                "skip",
                "could not lease a workspace for rung 1 after one retry; mechanical rungs unavailable \
                 this attempt, ladder will retry on the next conflict_watch tick",
            );
            record_tier(
                work_db,
                attempt,
                "engine_rebase",
                "unavailable",
                &format!("workspace lease failed after retry: {err:#}"),
            );
            return LadderOutcome::MechanicalRungsUnavailable;
        }
    };

    // Persist that a mechanical rung is now in flight against this attempt,
    // stamping the lease/workspace, so a restart mid-rung is recoverable
    // rather than silently stranded (the 2026-07-18 incident). Cleared
    // unconditionally below once the rung concludes. Best-effort: a failure
    // to stamp only weakens restart recovery, it must not abort the rung.
    if let Err(err) = work_db.stamp_conflict_resolution_mechanical_rung(
        &attempt.id,
        RUNG_ENGINE_DIRECT_REBASE,
        &lease.lease_id,
        &lease.workspace_id,
    ) {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            attempt_id = %attempt.id,
            ?err,
            "conflict_ladder: failed to persist in-flight mechanical-rung marker; restart recovery weakened",
        );
    }

    // From here the lease is held: track it so the engine shutdown path can
    // release it if this process exits before the unconditional release
    // below runs (see `crate::ladder_lease_registry` — closes the
    // 2026-07-18 leaked-lease incident), then run the rung and release
    // unconditionally.
    crate::ladder_lease_registry::register(&lease);
    let workspace = RungWorkspace {
        lease: &lease,
        resolvers,
        base_ref: None,
        refusal: policy.refusal,
        carry_policy: policy.carry_policy,
    };
    let outcome = run_rung1_in_lease_with(
        work_db,
        publisher,
        cube_client,
        candidate,
        attempt,
        pr_number,
        &workspace,
    )
    .await;

    // A signoff halt clears the marker in its atomic retirement transaction.
    // If that write failed, retain the guard until recovery can persist the
    // rejection. Other outcomes release the marker here; a failed clear is
    // recovered by reconcile_orphaned_conflict_ladder_attempts at engine startup.
    if !matches!(outcome, LadderOutcome::HaltedForSignoff { .. })
        && let Err(err) = work_db.clear_conflict_resolution_mechanical_rung(&attempt.id)
    {
        tracing::error!(
            work_item_id = %candidate.work_item_id,
            attempt_id = %attempt.id,
            ?err,
            "failed to clear mechanical-rung marker; engine-startup reconciliation recovers it",
        );
    }

    if let Err(err) = cube_client.release_workspace(&lease.lease_id).await {
        tracing::debug!(
            work_item_id = %candidate.work_item_id,
            lease_id = %lease.lease_id,
            ?err,
            "conflict_ladder: releasing rung-1 workspace failed (likely already released)",
        );
    }
    crate::ladder_lease_registry::unregister(&lease.lease_id);
    outcome
}

/// Lease a rung-1 workspace, retrying once on any error.
///
/// The lease step is the one mechanical-rung failure mode known in
/// practice to be transient: `cube workspace lease` reclaiming an expired
/// lease refuses to touch a dirty working copy
/// (`LeaseExpiredWorkspaceDirty`, cube exit code 7) until cube's own
/// expiry sweep has cleared it — and that sweep runs as a side effect of
/// the *first* lease attempt itself, so an immediate second attempt lands
/// on a clean path. The 2026-07-16 incident that motivated this retry saw
/// exactly that: a full agent's own lease of the same workspace succeeded
/// 3 seconds after the ladder's first (and only) attempt had failed.
///
/// Deliberately one retry, not a loop: if the second attempt also fails,
/// this is either a genuinely-down cube or a stuck workspace, and further
/// retries here would only delay the ladder without helping — the caller
/// treats a persistent failure as [`LadderOutcome::MechanicalRungsUnavailable`]
/// so the next `conflict_watch` tick tries again from scratch instead of
/// escalating straight to a worker.
///
/// Shared with merge-intent lockfile verification so the retry-once policy
/// cannot drift between those short-lived engine leases.
pub(crate) async fn lease_workspace_with_one_retry(
    cube_client: &dyn CubeClient,
    repo_id: &str,
    task_label: &str,
) -> anyhow::Result<CubeWorkspaceLease> {
    match cube_client.lease_workspace(repo_id, task_label, None, false, &[]).await {
        Ok(lease) => Ok(lease),
        Err(first_err) => {
            tracing::debug!(
                repo_id,
                error = %format!("{first_err:#}"),
                "engine: workspace lease failed; retrying once",
            );
            cube_client
                .lease_workspace(repo_id, task_label, None, false, &[])
                .await
                .map_err(|second_err| second_err.context(format!("first lease attempt also failed: {first_err:#}")))
        }
    }
}

/// Position the leased workspace on the PR head, run the engine-direct
/// rebase, and act on the outcome. Split out so the caller can release the
/// lease unconditionally regardless of which branch this returns from.
pub(crate) async fn run_rung1_in_lease_with(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: &dyn CubeClient,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    pr_number: u64,
    workspace: &RungWorkspace<'_>,
) -> LadderOutcome {
    let lease = workspace.lease;
    if let Err(err) = cube_client.goto_workspace(&lease.workspace_path, pr_number).await {
        if err
            .downcast_ref::<boss_host_execution::cube::CubeCliError>()
            .is_some_and(|error| error.retryable())
        {
            let failures = work_db.record_rung1_lease_failure(&attempt.id).unwrap_or_else(|error| {
                tracing::error!(?error, "could not count transient rung-1 goto failure");
                0
            });
            if failures < boss_work_db::MAX_RUNG1_LEASE_FAILURES {
                record_tier(
                    work_db,
                    attempt,
                    "engine_rebase",
                    "unavailable",
                    &format!("transient goto failure: {err:#}"),
                );
                return LadderOutcome::MechanicalRungsUnavailable;
            }
        }
        if err.is::<boss_host_execution::cube::CubeCliError>() || crate::work::conflict_workspace_failed(attempt) {
            halt_workspace_failure(work_db, publisher, candidate, attempt, &err, workspace.refusal).await;
            return LadderOutcome::WorkspacePreparationFailed;
        }
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            pr = pr_number,
            error = %format!("{err:#}"),
            "conflict_ladder: goto_workspace failed; falling through to worker",
        );
        let reason = "goto_workspace failed; mechanical rungs unavailable";
        log_routing_verdict(&candidate.work_item_id, Some(pr_number), &[], "generic", reason);
        record_tier(
            work_db,
            attempt,
            "engine_rebase",
            "fell_through",
            &format!("{reason}: {err:#}"),
        );
        return LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason,
        };
    }

    if let Err(err) = work_db.clear_rung1_lease_failures(&attempt.id) {
        tracing::warn!(attempt_id = %attempt.id, ?err, "conflict_ladder: could not reset rung-1 lease failure count");
    }

    let rebase = match cube_client.rebase_workspace(&lease.workspace_path, pr_number).await {
        Ok(outcome) => outcome,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr = pr_number,
                error = %format!("{err:#}"),
                "conflict_ladder: engine-direct rebase failed; falling through to worker",
            );
            let reason = "engine-direct rebase (rung 1) failed; mechanical rungs unavailable";
            log_routing_verdict(&candidate.work_item_id, Some(pr_number), &[], "generic", reason);
            record_tier(
                work_db,
                attempt,
                "engine_rebase",
                "fell_through",
                &format!("{reason}: {err:#}"),
            );
            return LadderOutcome::FellThrough {
                residual_conflict_files: None,
                reason,
            };
        }
    };

    if rebase.clean {
        if rebase.pushed {
            // Vet rung 1's pushed resolution against the
            // both-parents deletion tripwire before auto-retiring.
            let deletions = verify_deletion_tripwire(work_db, cube_client, candidate, attempt, pr_number).await;
            if !deletions.is_empty() {
                let head_before = attempt.head_sha_before.as_deref();
                let pushed_head = pushed_head_after(work_db, cube_client, candidate, pr_number, head_before).await;
                halt_attempt_for_deletion_signoff(
                    work_db,
                    publisher,
                    candidate,
                    attempt,
                    RUNG_ENGINE_DIRECT_REBASE,
                    &[],
                    FlaggedPush {
                        deletions: &deletions,
                        head: pushed_head.as_deref(),
                        carry_policy: workspace.carry_policy,
                    },
                )
                .await;
                return LadderOutcome::HaltedForSignoff { had_conflicts: false };
            }
            // Rung 1 rebased cleanly and pushed the updated branch — the PR is
            // resolved with no agent. Retire the attempt at rung 1.
            let pushed_head = pushed_head_after(
                work_db,
                cube_client,
                candidate,
                pr_number,
                attempt.head_sha_before.as_deref(),
            )
            .await;
            retire_attempt_at_rung(
                work_db,
                publisher,
                candidate,
                attempt,
                RungRetirement {
                    rung: RUNG_ENGINE_DIRECT_REBASE,
                    conflicted_files: &[],
                    pushed_head: pushed_head.as_deref(),
                    carry_policy: workspace.carry_policy,
                },
            )
            .await;
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr = pr_number,
                attempt_id = %attempt.id,
                // Non-zero distinguishes "the rebase never conflicted" from
                // "it conflicted only on replayed ancestors, which cube
                // collapsed after proving the pushed tree unchanged". Both
                // are legitimate rung-1 retires, but they are different
                // events and the trace must not blur them.
                linearized_commits = rebase.linearized_commits,
                "conflict_ladder: rung 1 (engine-direct rebase) resolved and pushed; auto-retired with no agent",
            );
            return LadderOutcome::Retired;
        }
        // Clean but not pushed: the harness always drives a pushing rebase, so
        // this means the push was skipped upstream. Don't retire on an
        // unpushed branch — fall through so the worker updates the PR.
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            pr = pr_number,
            "conflict_ladder: rung 1 rebased clean but reported unpushed; falling through to worker",
        );
        let reason = "rung 1 rebased clean but the push was skipped upstream; mechanical resolution not landed";
        log_routing_verdict(&candidate.work_item_id, Some(pr_number), &[], "generic", reason);
        record_tier(work_db, attempt, "engine_rebase", "fell_through", reason);
        return LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason,
        };
    }

    record_tier(
        work_db,
        attempt,
        "engine_rebase",
        "residual_conflicts",
        &format!(
            "residual files: {}; replay collapse: {}",
            rebase.conflicted_files.join(", "),
            rebase.linearize_decline.as_deref().unwrap_or("not reported")
        ),
    );
    // Residual conflicts after the structural rebase are genuine overlap.
    // Try rung 0 (deterministic resolvers) first — controlled by
    // RUNG0_APPLY_LIVE (see its doc comment). `attempt_rung0` itself
    // decides whether every residual file actually resolves, and the deletion gate
    // vets any pushed result against the deletion tripwire before retiring.
    // If rung 0 is gated off, declines, or its resolution is halted for
    // sign-off, the caller uses the residual file count to decide between
    // rung 2 (a small focused agent, when the residue is bounded — see
    // `rung2_eligible`) and rung 3 (full worker, for a large/architectural
    // conflict).
    let rung0_fallthrough_reason: &'static str = if RUNG0_APPLY_LIVE {
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr = pr_number,
            attempt_id = %attempt.id,
            residual_conflicts = rebase.conflicted_files.len(),
            "conflict_ladder: escalating to rung 0 (deterministic resolvers) for rung-1 residue",
        );
        // Update the durable in-flight marker to rung 0 so a restart during
        // the deterministic-resolver apply/push is recovered as a rung-0
        // death, not a rung-1 one.
        if let Err(err) = work_db.stamp_conflict_resolution_mechanical_rung(
            &attempt.id,
            RUNG_DETERMINISTIC_RESOLVER,
            &lease.lease_id,
            &lease.workspace_id,
        ) {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                attempt_id = %attempt.id,
                ?err,
                "conflict_ladder: failed to update in-flight marker to rung 0; restart recovery weakened",
            );
        }
        let rung0_workspace = RungWorkspace {
            lease: workspace.lease,
            resolvers: workspace.resolvers,
            base_ref: rebase.main_ref.clone().or_else(|| workspace.base_ref.clone()),
            refusal: workspace.refusal,
            carry_policy: workspace.carry_policy,
        };
        let rung0_outcome = attempt_rung0_with(
            work_db,
            publisher,
            cube_client,
            candidate,
            attempt,
            &rung0_workspace,
            &rebase.conflicted_files,
        )
        .await;
        // Carry rung 0's own fall-through reason into the routing verdict
        // below instead of a generic stand-in — collapsing every rung-0
        // decline cause (no applicable resolver, a resolver failing
        // operationally, or a resolved-but-unpushed result) into one static
        // "did not resolve every residual file" message previously
        // misdiagnosed a resolved-but-push-rejected result as an unresolved
        // one.
        match rung0_outcome {
            LadderOutcome::FellThrough { reason, .. } => reason,
            other => return other,
        }
    } else {
        // Rung 0 is compile-time gated off (see `RUNG0_APPLY_LIVE`). Emit one
        // line so the engine trace records *why* the deterministic resolvers
        // show zero activity — a config fact, not a dispatch/logging bug
        // (mono#1398/#1764).
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr = pr_number,
            attempt_id = %attempt.id,
            residual_conflicts = rebase.conflicted_files.len(),
            rung0_apply_live = RUNG0_APPLY_LIVE,
            "conflict_ladder: rung 0 (deterministic resolvers) gated off; not attempted — climbing to rung 2/3",
        );
        record_tier(
            work_db,
            attempt,
            "deterministic",
            "skipped",
            "deterministic resolvers disabled",
        );
        "rung 0 compile-gated off (RUNG0_APPLY_LIVE=false); falling through to rung 2/3"
    };

    let residual_conflict_files = rebase.conflicted_files.len();
    tracing::info!(
        work_item_id = %candidate.work_item_id,
        pr = pr_number,
        attempt_id = %attempt.id,
        residual_conflicts = residual_conflict_files,
        // Which guard refused cube's replay-only collapse. Without it every
        // rung-1 fall-through reads the same in the trace, and "the head
        // carried a real conflict" cannot be told from "the collapse ran and
        // then the tree drifted" — the blind spot the mechanical path is
        // meant to close, not reproduce.
        linearize_decline = rebase.linearize_decline.as_deref().unwrap_or("none"),
        "conflict_ladder: rung 1 left residual conflicts; falling through to rung 2/3",
    );
    log_routing_verdict(
        &candidate.work_item_id,
        Some(pr_number),
        &rebase.conflicted_files,
        "generic",
        rung0_fallthrough_reason,
    );
    LadderOutcome::FellThrough {
        residual_conflict_files: Some(residual_conflict_files),
        reason: rung0_fallthrough_reason,
    }
}

async fn halt_workspace_failure(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    error: &anyhow::Error,
    refusal: WorkspaceRefusal,
) {
    tracing::warn!(attempt_id = %attempt.id, error = %format!("{error:#}"), "conflict_ladder: workspace preparation refused; no worker spawned");
    if refusal == WorkspaceRefusal::DropAttempt {
        if let Err(err) = work_db.abandon_conflict_resolution_for_supersede(&attempt.id, "optional_rebase_refused") {
            tracing::error!(attempt_id = %attempt.id, ?err, "conflict_ladder: failed to drop a refused optional rebase");
        }
        return;
    }
    match work_db.fail_conflict_workspace(&attempt.id, &format!("{error:#}")) {
        Ok(Some(_)) => {
            publisher
                .publish_work_item_changed(
                    &candidate.product_id,
                    &candidate.work_item_id,
                    "conflict_workspace_failed",
                )
                .await
        }
        Ok(None) => {}
        Err(err) => {
            tracing::error!(attempt_id = %attempt.id, ?err, "conflict_ladder: failed to persist workspace refusal")
        }
    }
}

/// Attention kind filed when a lockfile-only conflict could not be
/// regenerated mechanically.
pub(crate) use boss_engine_storage_values::attention_kinds::LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND;

/// Lower the lockfile-regeneration attention once the condition no longer
/// holds: a mechanical retry, a human (or engine) clearing the conflict, or
/// a re-armed attempt. Best-effort; a miss is logged.
pub(crate) fn clear_lockfile_regeneration_failed_attention(work_db: &WorkDb, work_item_id: &str) {
    if let Err(err) =
        work_db.resolve_external_tracker_attention(work_item_id, LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND)
    {
        tracing::warn!(work_item_id, ?err, "failed to clear lockfile-regeneration attention",);
    }
}

/// Terminate a lockfile-only attempt whose regeneration failed operationally:
/// stamp the attempt `failed` with the specific resolver reason (which also
/// ends the per-tick retry, since the row owns the head key), and
/// file an attention item. The parent stays `blocked: merge_conflict`.
pub(crate) async fn halt_attempt_for_lockfile_failure(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    conflicted_files: &[String],
    reason: &str,
) {
    tracing::warn!(
        work_item_id = %candidate.work_item_id,
        attempt_id = %attempt.id,
        %reason,
        "conflict_ladder: generated lockfile regeneration failed; attempt marked failed, no worker spawned",
    );
    log_routing_verdict(
        &candidate.work_item_id,
        stored_pr_number(&candidate.pr_url).map(|n| n as u64),
        conflicted_files,
        "deterministic",
        "lockfile-only conflict: regeneration failed operationally; attempt failed, no worker spawned",
    );
    if let Err(err) =
        work_db.mark_conflict_resolution_failed(&attempt.id, &format!("lockfile_regeneration_failed: {reason}"))
    {
        tracing::warn!(attempt_id = %attempt.id, ?err, "conflict_ladder: failed to stamp lockfile-regeneration failure");
    }
    let files = conflicted_files
        .iter()
        .map(|f| format!("- `{f}`"))
        .collect::<Vec<_>>()
        .join("\n");
    // Idempotent: a re-armed attempt that fails again refreshes the one open
    // item instead of piling up another with a stale reason.
    if let Err(err) = work_db.upsert_external_tracker_attention(
        &candidate.work_item_id,
        LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND,
        "Lockfile conflict could not be regenerated automatically",
        &format!(
            "PR {} conflicts only in generated lockfiles, but regenerating them failed:\n\n{files}\n\n\
             Reason: {reason}\n\nThe attempt is marked failed and will not retry automatically until a new commit \
             is pushed to the PR head. Fix the resolver environment, then request merge to retry the conflict fix.",
            candidate.pr_url
        ),
    ) {
        tracing::warn!(attempt_id = %attempt.id, ?err, "conflict_ladder: failed to file lockfile-regeneration attention");
    }
    publisher
        .publish_work_item_changed(
            &candidate.product_id,
            &candidate.work_item_id,
            "conflict_lockfile_regeneration_failed",
        )
        .await;
}

/// Claim the PR's chain for an engine rebase, or describe what stands in the
/// way: live writers on the chain, a failed lookup, or another engine rebase.
/// A failed lookup also refuses: rewriting a branch a worker may be on,
/// because the check could not run, is the unsafe direction. The returned hold
/// is visible to the dispatch chain guard until it is dropped.
pub(crate) fn hold_chain_for_engine_rebase(
    work_db: &WorkDb,
    chain_item_id: &str,
) -> Result<crate::work::EngineRebaseHold, String> {
    work_db
        .try_hold_chain_for_engine_rebase(chain_item_id)
        .map_err(|blocker| blocker.to_string())
}

/// Rung 0: feed rung-1's residual conflicted files to the deterministic-
/// resolver registry (`boss_deterministic_resolvers`). If every file
/// resolves, land the result — advance the workspace's branch bookmark and
/// push via [`CubeClient::push_resolution`] (`cube workspace push`) — and
/// retire the attempt at rung 0. Returns [`LadderOutcome::FellThrough`]
/// when any file declines or the push fails, leaving the attempt untouched
/// so the caller's existing rung-3 fallback takes over exactly as it does
/// today.
///
/// A free function (rather than inlined into [`run_rung1_in_lease_with`]) so
/// this rung's actual mechanics are unit-testable in isolation from the
/// [`RUNG0_APPLY_LIVE`] gate at its one live call site.
///
/// Re-derives the PR number from `candidate.pr_url` rather than taking it
/// as a parameter (`try_mechanical_rungs` already validated it parses
/// before leasing a workspace) — one fewer argument keeps this under
/// clippy's `too_many_arguments` limit.
#[cfg(test)]
pub(crate) async fn attempt_rung0(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: &dyn CubeClient,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    lease: &CubeWorkspaceLease,
    residual_paths: &[String],
) -> LadderOutcome {
    let workspace = RungWorkspace {
        lease,
        resolvers: &builtin_resolvers,
        base_ref: None,
        refusal: WorkspaceRefusal::StopRemediation,
        carry_policy: DraftCarryForwardPolicy::default(),
    };
    attempt_rung0_with(
        work_db,
        publisher,
        cube_client,
        candidate,
        attempt,
        &workspace,
        residual_paths,
    )
    .await
}

/// [`attempt_rung0`] with an injectable rung-0 resolver registry.
pub(crate) async fn attempt_rung0_with(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: &dyn CubeClient,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    workspace: &RungWorkspace<'_>,
    residual_paths: &[String],
) -> LadderOutcome {
    let lease = workspace.lease;
    let Some(pr_number) = stored_pr_number(&candidate.pr_url).filter(|n| *n > 0) else {
        // Unreachable via the live call site (try_mechanical_rungs already
        // parsed this successfully before leasing), but attempt_rung0 is
        // also called directly by tests, so this stays a clean decline
        // rather than a panic.
        tracing::debug!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            "conflict_ladder: rung 0 could not parse PR number; declining",
        );
        record_tier(
            work_db,
            attempt,
            "deterministic",
            "fell_through",
            "could not parse PR number",
        );
        return LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason: "rung 0 could not parse a PR number from pr_url",
        };
    };
    let pr_number = pr_number as u64;

    // Rung 1's `conflicted_files` are bare paths — `coordinator::parse_rebase_payload`
    // strips jj's trailing conflict-type descriptor (e.g. "    2-sided conflict")
    // before these ever reach here. They are not the merge-tree-derived diagnosis
    // `boss_conflict_diagnosis` produces elsewhere — there is no marker-tree
    // available here, so `shape` is the same generic "content" the
    // producer-rebase diagnosis path uses for the same reason (see `conflict_res.rs`).
    let files: Vec<ConflictedFile> = residual_paths
        .iter()
        .map(|path| ConflictedFile {
            path: path.clone(),
            marker_count: None,
            shape: "content".to_owned(),
        })
        .collect();

    let base_ref = workspace
        .base_ref
        .clone()
        .unwrap_or_else(|| format!("{}@origin", attempt.base_branch));
    let registry = (workspace.resolvers)(&base_ref);
    let resolved: Vec<ResolvedFile> = match registry.resolve_all(&lease.workspace_path, &files).await {
        RegistryResolution::AllResolved(resolved) => resolved,
        RegistryResolution::Declined {
            resolved,
            declined,
            failed,
        } => {
            // Distinguish "no registered resolver applies to this file" from
            // "a resolver matched and ran, then itself declined" — collapsing
            // both into one generic message previously sent diagnosis down
            // the wrong path (mono#2067 reconciliation): a resolver-matched
            // decline means rung 0's registry logic needs attention, while a
            // no-resolver-applies file means the residue is simply out of
            // rung 0's coverage. Per-file reasons make either case
            // answerable straight from this trace line.
            let per_file: Vec<String> = declined.iter().map(format_declined_file).collect();
            // Tell the truth in the verdict: a resolver that *matched and
            // ran* but whose command failed operationally (e.g. `bazel mod
            // deps` erroring in a cold workspace because a gitignored
            // artifact is absent) is a fixable environment problem, not the
            // benign "this file has no resolver" case. Log the two
            // distinctly so the trace isn't misread as "rung 0 doesn't
            // apply here" when the real story is "rung 0's environment is
            // broken". Control flow is identical — both climb to the worker.
            let reason = if failed.is_empty() {
                tracing::info!(
                    work_item_id = %candidate.work_item_id,
                    pr = pr_number,
                    resolved = resolved.len(),
                    declined = declined.len(),
                    declined_files = ?per_file,
                    "conflict_ladder: rung 0 declined; climbing to worker",
                );
                "rung 0 declined: one or more residual files have no applicable deterministic \
                 resolver, or a matched resolver declined"
            } else {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    pr = pr_number,
                    resolved = resolved.len(),
                    declined = declined.len(),
                    declined_files = ?per_file,
                    failed = failed.len(),
                    first_failure = %failed.first().map(|f| f.reason.as_str()).unwrap_or_default(),
                    "conflict_ladder: rung 0 attempted but a resolver failed operationally (environment/tooling, not a decline); climbing to worker",
                );
                "rung 0 attempted but a resolver failed operationally (environment/tooling issue, \
                 not a decline)"
            };
            record_rung0_registry_decline(work_db, attempt, &declined, &failed, reason);
            if files
                .iter()
                .all(|file| boss_deterministic_resolvers::is_generated_lockfile(&file.path))
            {
                let specific = failed
                    .first()
                    .map(|f| format!("{}: {}", f.path, f.reason))
                    .or_else(|| declined.first().map(|d| format!("{}: {}", d.path, d.reason)))
                    .unwrap_or_else(|| reason.to_owned());
                halt_attempt_for_lockfile_failure(work_db, publisher, candidate, attempt, residual_paths, &specific)
                    .await;
                return LadderOutcome::LockfileRegenerationFailed;
            }
            return LadderOutcome::FellThrough {
                residual_conflict_files: None,
                reason,
            };
        }
    };

    if let Err(err) = cube_client.push_resolution(&lease.workspace_path, pr_number).await {
        if files
            .iter()
            .all(|file| boss_deterministic_resolvers::is_generated_lockfile(&file.path))
        {
            // A lockfile-only conflict is never a semantic one: a worker would
            // only hit the same push failure, so halt terminally for this head.
            let specific = format!("push failed: {err:#}");
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr = pr_number,
                error = %specific,
                "conflict_ladder: rung 0 regenerated every lockfile but the push failed; halting without a worker",
            );
            halt_attempt_for_lockfile_failure(work_db, publisher, candidate, attempt, residual_paths, &specific).await;
            return LadderOutcome::LockfileRegenerationFailed;
        }
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            pr = pr_number,
            error = %format!("{err:#}"),
            "conflict_ladder: rung 0 resolved every residual file but the push failed; climbing to worker",
        );
        record_tier(
            work_db,
            attempt,
            "deterministic",
            "push_failed",
            &format!("resolution push/gate failed: {err:#}"),
        );
        return LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason: "rung 0 resolved every residual file but pushing the resolution failed",
        };
    }

    // Vet rung 0's pushed resolution against the both-parents
    // deletion tripwire before auto-retiring.
    let deletions = verify_deletion_tripwire(work_db, cube_client, candidate, attempt, pr_number).await;
    if !deletions.is_empty() {
        let head_before = attempt.head_sha_before.as_deref();
        let pushed_head = pushed_head_after(work_db, cube_client, candidate, pr_number, head_before).await;
        halt_attempt_for_deletion_signoff(
            work_db,
            publisher,
            candidate,
            attempt,
            RUNG_DETERMINISTIC_RESOLVER,
            residual_paths,
            FlaggedPush {
                deletions: &deletions,
                head: pushed_head.as_deref(),
                carry_policy: workspace.carry_policy,
            },
        )
        .await;
        return LadderOutcome::HaltedForSignoff { had_conflicts: true };
    }

    let pushed_head = pushed_head_after(
        work_db,
        cube_client,
        candidate,
        pr_number,
        attempt.head_sha_before.as_deref(),
    )
    .await;
    retire_attempt_at_rung(
        work_db,
        publisher,
        candidate,
        attempt,
        RungRetirement {
            rung: RUNG_DETERMINISTIC_RESOLVER,
            conflicted_files: residual_paths,
            pushed_head: pushed_head.as_deref(),
            carry_policy: workspace.carry_policy,
        },
    )
    .await;
    tracing::info!(
        work_item_id = %candidate.work_item_id,
        pr = pr_number,
        attempt_id = %attempt.id,
        resolved_files = resolved.len(),
        "conflict_ladder: rung 0 (deterministic resolvers) resolved and pushed; auto-retired with no agent",
    );
    LadderOutcome::Retired
}

/// The PR head right after a mechanical rung pushed, or `None` when the repo
/// or the head cannot be resolved (nothing is guessed).
///
/// A GitHub read that still shows `head_before` is the pre-push head: GitHub
/// has not caught up, and storing that value would drop the hop
/// (`before == after`). Retry, then leave the produced head unknown rather
/// than recording a no-op.
fn head_is_the_rung_push(head: &str, head_before: Option<&str>) -> bool {
    !head.is_empty() && head_before.is_none_or(|before| before.is_empty() || before != head)
}

async fn pushed_head_after(
    work_db: &WorkDb,
    cube_client: &dyn CubeClient,
    candidate: &PendingMergeCheck,
    pr_number: u64,
    head_before: Option<&str>,
) -> Option<String> {
    let repo_slug = work_db
        .resolve_repo_for_task(&candidate.work_item_id)
        .ok()
        .flatten()
        .and_then(|remote| crate::completion::parse_repo_slug(&remote).ok())?;
    for attempt in 0..5 {
        let head = cube_client
            .pr_head_sha(&repo_slug, pr_number)
            .await
            .filter(|head| !head.is_empty())?;
        if head_is_the_rung_push(&head, head_before) {
            return Some(head);
        }
        if attempt + 1 < 5 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    tracing::warn!(
        work_item_id = %candidate.work_item_id,
        pr = pr_number,
        head_before = ?head_before,
        "conflict_ladder: could not observe pushed PR head after 5 attempts; draft delivery carry-forward will be skipped",
    );
    None
}

/// Everything a mechanical rung produced before retiring its attempt.
struct RungRetirement<'a> {
    rung: i64,
    conflicted_files: &'a [String],
    pushed_head: Option<&'a str>,
    carry_policy: DraftCarryForwardPolicy,
}

/// Retire a `conflict_resolutions` attempt a mechanical rung (0 or 1)
/// resolved: clear the upfront `blocked: merge_conflict` flip back to
/// `in_review`, mark the attempt `succeeded` stamped `resolved_by_rung =
/// rung`, clear the in-flight signal, and publish the success events.
/// Mirrors the retire half of [`crate::conflict_watch::on_resolved`] for
/// the "we resolved it ourselves" case, reusing the same `WorkDb`
/// primitives.
async fn retire_attempt_at_rung(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    retirement: RungRetirement<'_>,
) {
    let RungRetirement {
        rung,
        conflicted_files,
        pushed_head,
        carry_policy,
    } = retirement;
    let is_ci_merge_rebase = attempt.event_source == crate::work::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE;
    let is_clean_ci_merge_rebase = is_ci_merge_rebase && conflicted_files.is_empty();
    if is_ci_merge_rebase && !conflicted_files.is_empty() {
        // Rung 0 resolved real conflicted files during a CI-merge rebase:
        // promote the row to a real conflict before recording the retired tier
        // outcome and publishing `ConflictResolutionSucceeded`, so withheld
        // prior outcomes replay once and the new retired outcome counts once.
        if let Err(err) = work_db.reclassify_ci_merge_rebase_as_conflict(&attempt.id) {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                attempt_id = %attempt.id,
                ?err,
                "conflict_ladder: failed to reclassify rung-0 CI-merge rebase as conflict before retiring",
            );
        }
    }
    if is_clean_ci_merge_rebase {
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr = stored_pr_number(&candidate.pr_url).map(|n| n as u64),
            attempt_id = %attempt.id,
            rung,
            "conflict_ladder: CI-merge rebase completed cleanly at mechanical rung; skipping conflict telemetry and conflict-cleared event",
        );
    } else {
        log_routing_verdict(
            &candidate.work_item_id,
            stored_pr_number(&candidate.pr_url).map(|n| n as u64),
            conflicted_files,
            "deterministic",
            &format!("mechanical rung {rung} resolved every conflicted file; no worker spawned"),
        );

        record_tier(
            work_db,
            attempt,
            if rung == 0 { "deterministic" } else { "engine_rebase" },
            "retired",
            "resolution pushed and deletion tripwire passed",
        );
    }
    clear_lockfile_regeneration_failed_attention(work_db, &candidate.work_item_id);

    // The parent was flipped to `blocked: merge_conflict` upfront by
    // `on_conflict_detected`; clear it back to `in_review`. The WHERE guard
    // only clears engine-owned rows, so a human-moved row is left alone.
    let task_transitioned = match work_db.clear_chore_blocked_merge_conflict(&candidate.work_item_id, &candidate.pr_url)
    {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                rung,
                ?err,
                "conflict_ladder: failed to clear block on retire",
            );
            false
        }
    };

    // The rebase/push payload does not return the pushed head, so the caller
    // reads it from GitHub right after the push (`pushed_head_after`). A read
    // that still shows the pre-push head is treated as unknown and retried;
    // when the read fails the head stays unrecorded: a later outside push must
    // never be recorded as this fix's result.
    // A concurrent abandon/supersede/success makes the mark a no-op
    // (`Ok(None)`); the signal clear and parent broadcast below must still
    // run, since the parent was already flipped back to `in_review`.
    let marked = match work_db.mark_conflict_resolution_succeeded_at_rung(&attempt.id, pushed_head, rung) {
        Ok(updated) => updated,
        Err(err) => {
            tracing::warn!(%err, "conflict_ladder: failed to mark attempt succeeded");
            None
        }
    };

    // If this PR is an engine-owned draft whose previous head was already
    // delivered, carry that delivery forward to the head this engine rebase
    // just pushed so the draft is not stranded.
    if !carry_policy.enabled {
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            rung,
            "conflict_ladder: draft PR engine-rebase carry-forward disabled by flag; skipping",
        );
    } else if let (Some(previous_head), Some(new_head)) = (attempt.head_sha_before.as_deref(), pushed_head) {
        match work_db.advance_draft_pr_delivery_for_engine_rebase(
            &candidate.pr_url,
            previous_head,
            new_head,
            carry_policy.declarations_required,
        ) {
            Ok(true) => tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                previous_head,
                new_head,
                rung,
                "conflict_ladder: carried draft PR delivery forward to engine-rebased head",
            ),
            Ok(false) => {
                if work_db
                    .draft_publication(&candidate.pr_url)
                    .ok()
                    .flatten()
                    .is_some_and(|row| row.published_at.is_none() && !row.manual)
                {
                    tracing::warn!(
                        work_item_id = %candidate.work_item_id,
                        pr_url = %candidate.pr_url,
                        previous_head,
                        new_head,
                        rung,
                        declarations_required = carry_policy.declarations_required,
                        "conflict_ladder: draft PR delivery was not carried forward after engine rebase",
                    );
                }
            }
            Err(err) => tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                previous_head,
                new_head,
                rung,
                ?err,
                "conflict_ladder: failed to carry draft PR delivery forward after engine rebase",
            ),
        }
    } else if work_db
        .draft_publication(&candidate.pr_url)
        .ok()
        .flatten()
        .is_some_and(|row| row.published_at.is_none() && !row.manual)
    {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            head_before = ?attempt.head_sha_before,
            pushed_head = ?pushed_head,
            rung,
            "conflict_ladder: skipped draft PR delivery carry-forward because pre-push or post-push head was unknown",
        );
    }

    // Clear the in-flight merge_conflict signal so `maybe_clear_blocked` does
    // not re-fire on the next probe. No-op when no signal row exists.
    if let Err(err) = work_db.clear_merge_conflict_signal_only(&candidate.work_item_id) {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            rung,
            ?err,
            "conflict_ladder: failed to clear in-flight signal on retire",
        );
    }

    // The conflict really lifted, so a "Merge paused" label left by an earlier
    // stop no longer has a cause.
    match work_db.clear_stopped_merge_label_on_conflict_lift(&candidate.work_item_id) {
        Ok(_) => {}
        Err(err) => tracing::warn!(
            work_item_id = %candidate.work_item_id,
            rung,
            ?err,
            "conflict_ladder: failed to clear stale merge-paused label on retire",
        ),
    }

    if !is_clean_ci_merge_rebase && let Some(attempt) = marked {
        publisher
            .publish_frontend_event_on_product(
                &candidate.product_id,
                FrontendEvent::ConflictResolutionSucceeded {
                    attempt: work_db.remediation_entry(attempt.list_entry()),
                    product_id: candidate.product_id.clone(),
                    work_item_id: candidate.work_item_id.clone(),
                    attempt_id: attempt.id.clone(),
                    pr_url: candidate.pr_url.clone(),
                },
            )
            .await;
    }

    publisher.request_pr_reconcile(&candidate.pr_url).await;

    // Broadcast the parent status change only when it actually transitioned
    // (blocked → in_review). Mirrors `on_resolved`.
    if task_transitioned {
        publisher
            .publish_work_item_changed(
                &candidate.product_id,
                &candidate.work_item_id,
                "merge_conflict_resolved",
            )
            .await;
    }
}

/// Verify a mechanical rung's pushed resolution against the both-parent
/// deletion tripwire before retiring the attempt. Delegates to
/// [`CubeClient::verify_deletion_tripwire`] (test doubles fail open with
/// no network call by default; only [`crate::cube_client::CommandCubeClient`]
/// makes the real gh-backed check).
///
/// Re-derives the repo slug from `work_db` rather than adding a parameter
/// to every call site — mirrors [`attempt_rung0`]'s existing
/// re-derive-rather-than-thread pattern for `pr_number`. Returns an empty
/// set (fails open) when `head_sha_before` / `base_sha_at_trigger` are
/// unrecorded on the attempt or the repo slug is unresolvable.
///
/// **Fail-open has no backstop on these rungs.** The worker-driven rung
/// 2/3 path is double-checked: even if this tripwire itself failed open,
/// the spawned `pr_review` pass re-derives the same
/// `compute_merged_parent_deletions` check on the worker's actual PR
/// output before it can retire. Rungs 0 and 1 retire straight to
/// `in_review` with **no worker spawned at all**, so a transient
/// `gh`/network error here (in [`crate::cube_client::CommandCubeClient`]'s
/// `fetch_pr_head_sha` or the `gh compare` calls inside
/// `compute_merged_parent_deletions`) — as opposed to a genuinely clean
/// tripwire result — silently auto-retires a possibly-deletion-bearing
/// mechanical resolution with nothing left to catch it. This is a known,
/// currently-accepted gap, not
/// an oversight.
async fn verify_deletion_tripwire(
    work_db: &WorkDb,
    cube_client: &dyn CubeClient,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    pr_number: u64,
) -> Vec<String> {
    let (Some(head_before), Some(base_sha)) = (
        attempt.head_sha_before.as_deref(),
        attempt.base_sha_at_trigger.as_deref(),
    ) else {
        return Vec::new();
    };
    let Some(repo_slug) = work_db
        .resolve_repo_for_task(&candidate.work_item_id)
        .ok()
        .flatten()
        .and_then(|remote| crate::completion::parse_repo_slug(&remote).ok())
    else {
        return Vec::new();
    };
    cube_client
        .verify_deletion_tripwire(&repo_slug, head_before, base_sha, pr_number)
        .await
}

/// A pushed mechanical resolution the deletion tripwire rejected.
struct FlaggedPush<'a> {
    deletions: &'a [String],
    /// The head it pushed, when GitHub reported it.
    head: Option<&'a str>,
    /// The carry-forward policy to record with the halted outcome.
    carry_policy: DraftCarryForwardPolicy,
}

/// Halt a `conflict_resolutions` attempt a mechanical rung (0 or 1) pushed
/// but the deletion tripwire rejected: stamp the attempt
/// `succeeded` at `rung` (it did produce a mechanical resolution — the
/// telemetry fact stands independent of the safety gate), flip the parent
/// from `blocked: merge_conflict` to `blocked: deletion_signoff` via
/// [`WorkDb::halt_conflict_resolution_for_deletion_signoff`], which files the same
/// operator sign-off attention item `completion.rs`'s worker-driven
/// `pr_review` path files for rung 2/3 inside its transaction (listing the
/// removed surfaces recorded with the outcome) — so a deletion halts
/// identically regardless of which rung produced it. Does NOT publish
/// `ConflictResolutionSucceeded` (this is not a success) and does not spawn
/// any worker (there is no automatic remediation for a flagged deletion —
/// flagged deletions require explicit human approval).
async fn halt_attempt_for_deletion_signoff(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    rung: i64,
    conflicted_files: &[String],
    flagged: FlaggedPush<'_>,
) {
    let FlaggedPush {
        deletions,
        head: pushed_head,
        carry_policy,
    } = flagged;
    // A clean CI-merge rebase (no conflicted files) is not a conflict-routing
    // decision; only log the verdict when a conflict was actually resolved.
    let had_conflicts = !conflicted_files.is_empty();
    let clean_ci_merge_rebase =
        attempt.event_source == crate::work::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE && !had_conflicts;
    if !clean_ci_merge_rebase {
        log_routing_verdict(
            &candidate.work_item_id,
            stored_pr_number(&candidate.pr_url).map(|n| n as u64),
            conflicted_files,
            "deterministic",
            &format!(
                "mechanical rung {rung} resolved every conflicted file but the deletion tripwire halted it pending sign-off"
            ),
        );
    }

    if let Err(err) = work_db.halt_conflict_resolution_for_deletion_signoff_with_reclassify(
        &attempt.id,
        rung,
        deletions,
        had_conflicts,
        pushed_head,
        boss_work_db::DraftCarryForwardSettings {
            enabled: carry_policy.enabled,
            declarations_required: carry_policy.declarations_required,
        },
    ) {
        tracing::error!(attempt_id = %attempt.id, ?err, "could not persist atomic deletion-signoff halt");
        return;
    }

    publisher
        .publish_work_item_changed(
            &candidate.product_id,
            &candidate.work_item_id,
            "pr_review_deletion_signoff",
        )
        .await;

    let carry_note = if carry_policy.enabled {
        "deferred until approval"
    } else {
        "disabled by flag"
    };
    tracing::warn!(
        work_item_id = %candidate.work_item_id,
        pr_url = %candidate.pr_url,
        rung,
        removed = deletions.len(),
        pushed_head = ?pushed_head,
        "conflict_ladder: merge-parent deletion tripwire fired for a mechanical rung; halted in \
         blocked:deletion_signoff pending operator sign-off (draft PR delivery carry-forward {carry_note})",
    );
}

#[cfg(test)]
#[path = "conflict_ladder_tests.rs"]
mod tests;
