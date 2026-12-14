use boss_engine_effort::PoolModelTier;
use boss_protocol::ExecutionKind;

/// Review guides always use the Codex Astra profile.
pub const REVIEW_GUIDE_DRIVER: &str = "codex";

/// Hard cap on the review worker pool. The runtime config can request a
/// smaller pool via `BOSS_REVIEW_POOL_SIZE`, but values above this are
/// clamped. The third pool, modeled on the automation pool, that runs the
/// always-Opus `pr_review` reviewer agents. See design:
/// automated-reviewer-pass-on-every-agent-authored-pr.md
///
/// Raised from 8 to 16 (design: multi-agent-code-review.md, "Expand the
/// static review pool to 16 slots") so a four-unit pre-merge batch
/// reservation (`crate::work::can_admit_review_batch_in_tx`) can admit up
/// to four concurrent pre-merge PRs without leaf reviewers starving their
/// own supervisors. Global review-pool slot ids now span 25–40 (was
/// 25–32) — see `slot_id_from_worker_id` and `worker_id_for_slot`.
pub const MAX_REVIEW_POOL_SIZE: usize = 16;

/// Default review-pool slot count when `BOSS_REVIEW_POOL_SIZE` is unset.
/// Raised to 16 to match [`MAX_REVIEW_POOL_SIZE`] so the pool's weighted
/// admission accounting (four units per pre-merge batch, one per post-merge
/// batch) has its full static capacity available by default rather than
/// requiring an operator override.
pub const DEFAULT_REVIEW_POOL_SIZE: usize = 16;

/// Worker ID prefix for automation-pool slots. Distinct from the main-pool
/// `"worker-"` prefix so `pool_for_worker_id` can route releases to the
/// correct pool without an extra DB round-trip.
pub const AUTOMATION_WORKER_ID_PREFIX: &str = "auto-worker-";

/// Worker ID prefix for review-pool slots. Distinct from both the main-pool
/// `"worker-"` and automation-pool `"auto-worker-"` prefixes so
/// `pool_for_worker_id` can route releases to the review pool.
pub const REVIEW_WORKER_ID_PREFIX: &str = "review-";

/// Worker ID prefix for progression-pool slots. Distinct from the main,
/// automation, and review prefixes so `pool_for_worker_id` routes a release to
/// the progression pool and a progression slot is never mistaken for
/// interactive capacity.
pub const PROGRESSION_WORKER_ID_PREFIX: &str = "progression-";

/// Hard cap on the progression worker pool. This bounds the slot namespace
/// (progression slots follow the review range), not the operating size: the
/// operating size is `progression.pool_size`
/// ([`crate::progression::ProgressionSettings::pool_size`]), which the runtime
/// clamps to this ceiling. Progression agents run on a laptop that is already
/// constrained on concurrent work, so the ceiling is deliberately small.
pub const MAX_PROGRESSION_POOL_SIZE: usize = 4;

/// Driver slug the review pool dispatches on, independent of whatever
/// `tasks.driver` the reviewed row itself carries. Named so the reason is
/// legible at every call site: reviews stay on Opus, and Opus is a Claude
/// model, so the reviewer driver is Claude — never inherited from (and never
/// varying with) the row under review.
pub const REVIEWER_POOL_DRIVER: &str = "claude";

/// Driver + model-tier dispatch policy for a pool-level worker
/// (the review pool).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolDispatchPolicy {
    /// Driver slug the pool worker dispatches on. Overrides whatever
    /// `tasks.driver` the reviewed row itself carries — see
    /// [`pool_dispatch_policy_for_worker_id`]'s doc comment for why.
    pub driver: &'static str,
    /// Model-tier override within that driver's menu
    /// (`resolve_spawn_config` precedence step 2).
    pub model_tier: PoolModelTier,
}

/// Returns the live pool-level dispatch policy for `worker_id` (automation
/// triage unpinned). See [`pool_dispatch_policy_for_worker_id_with`].
pub fn pool_dispatch_policy_for_worker_id(worker_id: &str) -> Option<PoolDispatchPolicy> {
    pool_dispatch_policy_for_worker_id_with(worker_id, true)
}

/// Returns the pool-level dispatch policy for the given `worker_id`, or
/// `None` for pools that have no override (main, progression, and — when
/// `unpin_automation` is true — automation): those dispatch on the row's
/// own `driver` / effort-driven model, falling through to the product/engine
/// default.
///
/// **Single resolution point** for review-pool dispatch policy — no other
/// call site should special-case a driver for pool dispatch. The review pool
/// (`review-N`) always dispatches on [`REVIEWER_POOL_DRIVER`] at
/// [`PoolModelTier::Strong`] (Opus), per the automated-reviewer design §5.
/// When `unpin_automation` is true (the live default), automation-pool slots
/// (`auto-worker-N`) have no policy: triage and automation-produced work take
/// the driver and model their own row allocated, the same way main-pool work
/// does. When it is false, those slots restore the previous Claude/Opus pin.
///
/// This function takes only `worker_id` — deliberately, not the reviewed
/// row's `driver` column — so the reviewer's dispatch policy cannot vary
/// with who authored the work under review. Who authored a change must not
/// determine who reviews it: a codex-authored chore gets a Claude reviewer
/// on Opus exactly like a Claude-authored one, never a codex reviewer that
/// inherited the row's own driver (the original bug: a hard-coded `"opus"`
/// model string reaching whatever driver the reviewed row happened to carry,
/// which 400s instantly against a non-Claude CLI). That independence is a
/// review concern; it does not apply to automation triage.
///
/// The model half is a driver-relative [`PoolModelTier`] rather than a
/// literal model slug, resolved against [`REVIEWER_POOL_DRIVER`]'s menu by
/// [`boss_engine_effort::resolve_spawn_config`] — never applied as a raw string
/// before a driver is known.
///
/// Follow-on work (configurable reviewer model, load balancing across
/// reviewer models, two-party review with two distinct reviewers on one PR)
/// only needs to change what this function returns.
pub fn pool_dispatch_policy_for_worker_id_with(worker_id: &str, unpin_automation: bool) -> Option<PoolDispatchPolicy> {
    let pin_automation = !unpin_automation && worker_id.starts_with(AUTOMATION_WORKER_ID_PREFIX);
    if worker_id.starts_with(REVIEW_WORKER_ID_PREFIX) || pin_automation {
        Some(PoolDispatchPolicy {
            driver: REVIEWER_POOL_DRIVER,
            model_tier: PoolModelTier::Strong,
        })
    } else {
        None
    }
}

/// `true` when EVERY execution of `kind` runs on a pool whose driver is
/// pinned by [`pool_dispatch_policy_for_worker_id`], rather than on the
/// driver its work item resolves to.
///
/// The companion of that function for callers that have a kind but no worker
/// id yet — chiefly `crate::work::driver_allocation`, which decides a
/// row's driver when its execution row is created, long before a pool slot
/// is claimed. Traffic allocation records the pool's fixed driver for these
/// executions (reason `pool`) rather than allocating them: their driver is
/// already decided elsewhere, so an allocation would be a decision record
/// that does not describe where the worker actually ran.
///
/// `pr_review` (review pool) is the kind that is *always* pool-bound by kind
/// alone. When `unpin_automation` is true (the live default),
/// `automation_triage` prefers the automation pool but is not driver-pinned:
/// traffic allocation places it on the split like other unpinned work, and a
/// claimed `auto-worker-N` slot does not override that choice. When it is
/// false, triage records the previous Claude pool pin. Ordinary work
/// originating from an automation also prefers the automation pool, but can
/// spill to an ordinary `worker-N` slot, so provenance alone is not a
/// pool-driver guarantee and is intentionally not included here.
pub fn kind_always_dispatches_on_pool_driver(kind: &ExecutionKind) -> bool {
    kind_always_dispatches_on_pool_driver_with(kind, true)
}

pub fn kind_always_dispatches_on_pool_driver_with(kind: &ExecutionKind, unpin_automation: bool) -> bool {
    match kind {
        ExecutionKind::PrReview => true,
        ExecutionKind::AutomationTriage => !unpin_automation,
        // Pool-bound (review pool) but NOT on `REVIEWER_POOL_DRIVER`
        // ("claude") — this kind pins its own fixed `codex`/`gpt-6-astra`
        // profile in `compose_worker_spawn`, independent of this generic
        // pool-driver mechanism. See `execution_targets_review_pool`.
        ExecutionKind::PrReviewGuide => false,
        ExecutionKind::AnswerAgent
        | ExecutionKind::ChoreImplementation
        | ExecutionKind::CiRemediation
        | ExecutionKind::ConflictResolution
        | ExecutionKind::InvestigationImplementation
        | ExecutionKind::ProductDesign
        | ExecutionKind::ProjectDesign
        | ExecutionKind::RevisionImplementation
        | ExecutionKind::TaskImplementation => false,
        // Pool-bound (the progression pool) but not driver-pinned: a
        // progression agent runs on the product's default driver and model, so
        // traffic allocation keeps deciding it like any other kind.
        ExecutionKind::Progression => false,
    }
}

/// Driver slug every execution of a pool-bound [`ExecutionKind`] actually
/// runs on — the companion of [`kind_always_dispatches_on_pool_driver`] for
/// callers that have a kind but no worker id (notably
/// `crate::work::driver_lookup`'s events-socket resolver).
///
/// Returns [`REVIEWER_POOL_DRIVER`] for `pr_review` (and, when the kill
/// switch is off, for `automation_triage`) and `None` for kinds that are
/// not pool-pinned. Matches what [`pool_dispatch_policy_for_worker_id_with`]
/// returns for a `review-*` slot today, so a reviewed row's live
/// `tasks.driver` pin cannot select the wrong normaliser for the reviewer
/// worker's hook stream.
pub fn pool_driver_slug_for_execution_kind(kind: &ExecutionKind) -> Option<&'static str> {
    pool_driver_slug_for_execution_kind_with(kind, true)
}

pub fn pool_driver_slug_for_execution_kind_with(kind: &ExecutionKind, unpin_automation: bool) -> Option<&'static str> {
    kind_always_dispatches_on_pool_driver_with(kind, unpin_automation).then_some(REVIEWER_POOL_DRIVER)
}

/// Default value for the engine's `max_review_cycles` setting. Matches the
/// "~3 cycles at worst" mental model from the review-cycle-cap design, §7.
pub const DEFAULT_MAX_REVIEW_CYCLES: usize = 3;

/// Default threshold for the no-op / trivial-diff skip gate (review-cycle-cap
/// design, §8).
/// Zero means "skip only when the effective diff is literally empty (0 changed
/// lines)"; operators can raise this to also skip small cosmetic-only pushes.
pub const DEFAULT_MIN_REVIEW_CHANGED_LINES: u64 = 0;

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::ExecutionKind;

    #[test]
    fn kill_switch_off_restores_the_automation_pool_claude_pin() {
        let pinned = PoolDispatchPolicy {
            driver: REVIEWER_POOL_DRIVER,
            model_tier: PoolModelTier::Strong,
        };
        assert_eq!(
            pool_dispatch_policy_for_worker_id_with("auto-worker-1", false),
            Some(pinned)
        );
        assert_eq!(pool_dispatch_policy_for_worker_id_with("auto-worker-1", true), None);
        assert_eq!(pool_dispatch_policy_for_worker_id("auto-worker-1"), None);
        assert_eq!(pool_dispatch_policy_for_worker_id("review-1"), Some(pinned));
        assert!(kind_always_dispatches_on_pool_driver_with(
            &ExecutionKind::AutomationTriage,
            false
        ));
        assert!(!kind_always_dispatches_on_pool_driver_with(
            &ExecutionKind::AutomationTriage,
            true
        ));
        assert_eq!(
            pool_driver_slug_for_execution_kind_with(&ExecutionKind::AutomationTriage, false),
            Some(REVIEWER_POOL_DRIVER)
        );
    }
}

/// No hook event for this long while a worker is `working` with no tool
/// in flight ⇒ presumed wedged. 30 minutes is deliberately generous: a
/// healthy worker emits a `PreToolUse`/`PostToolUse`/`UserPromptSubmit`
/// hook far more often than this, so the threshold sits well clear of
/// normal think/stream gaps while still bounding the indefinite hang the
/// incident exhibited (~35 min and counting before manual recovery).
pub const DEFAULT_STALE_THRESHOLD_SECS: i64 = 1_800;
