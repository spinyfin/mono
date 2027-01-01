//! Eight-way driver traffic allocation (experiment, configured through Settings).
//!
//! One persisted [`DriverTrafficSplit`] — eight shares summing to exactly
//! 100 — decides how work that dispatches on its own row's driver is divided
//! among the `grok`, `claude`, `codex`, `agy`, `agy-3p`, `kiro`, `bedrock`, and
//! `openrouter` shares. Kiro, Bedrock and OpenRouter default to zero allocated
//! traffic. OpenRouter's share is offered to small coding work and small
//! revisions of implementation tasks only (see
//! [`openrouter_eligibility`]), so it is a fraction of that work rather than of
//! all of it. This generalises the earlier
//! single Codex percentage; see [`boss_protocol::DriverTrafficSplit`]
//! for why the split is modelled as explicit integers with a hard sum
//! constraint rather than an implied remainder or normalised weights.
//!
//! **Which work that is, is mostly not decided here.** Allocation asks
//! [`boss_engine_driver::DriverRegistry::eligible_drivers_for_kind`] — i.e. the
//! dispatch capability gate, `CapabilityResolver::check_dispatch`, resolving
//! the row's `TaskKind` **and** the execution's own `ExecutionKind` (see
//! [`eligible_drivers_for`]) against each driver's declared `CapabilitySet` —
//! which registered drivers may run a work item of that kind, then keeps
//! only drivers whose `launch_implemented()` bit is set, then renormalises
//! over that subset ([`DriverTrafficSplit::driver_for_bucket_among`]).
//! Eligibility is the capability gate ∩ `launch_implemented()`. A share of
//! 0% is off: that driver owns an empty bucket and receives no allocated
//! work. Explicit pins and a sole capability-eligible driver still route
//! at 0%. A driver that fails
//! the capability or `launch_implemented()` bit cannot receive allocated
//! traffic, and widening or narrowing the capability half is a
//! `KindRequirements` / `CapabilitySet` change that this path picks up with
//! no edit of its own.
//! The earlier narrow slice (implementation kinds at `standard` reasoning
//! only) was an artifact of the original Codex experiment, not a statement
//! about capability, and is gone: `reasoning` still selects which *model* a
//! driver runs (`ModelMenu::model_for_reasoning`) but no longer decides
//! *which driver*. The one policy exception is the dedicated
//! design/investigation tier: original designs and `reasoning = investigation`
//! rows are allocated only among drivers that declare a dedicated
//! design/investigation model (`claude`, `codex`, and `agy`; `grok` and `agy-3p` do not).
//! A `DesignPostmortem` is excluded by its distinct kind and remains ordinary
//! traffic-split work.
//!
//! The `ExecutionKind` dimension is why `conflict_resolution` and
//! `ci_remediation` do not silently become codex/grok-eligible just because
//! their underlying `tasks.kind` (an ordinary chore/task/revision) clears
//! every driver's gate on its own: `KindRequirements::for_kind` marks
//! `Capability::CommandOutcomeObservation` required-strict for those two
//! execution kinds — neither codex nor grok declares it — so the gate itself
//! refuses them until that capability is declared elsewhere (see the
//! Codex/Grok driver design docs' "review and conflict resolution" phase).
//! This is deliberately expressed at the gate, not as a second hardcoded
//! kind list here.
//!
//! **Review-batch members and pool-pinned kinds are decided first.** A bound
//! review-batch member (when the probe names that execution) records that
//! member's `requested_driver` with reason `pool`. Unbound reviewers then
//! dispatch on
//! [`boss_engine_storage_values::pool_policy::pool_dispatch_policy_for_worker_id`]'s fixed
//! driver. Both checks run before the tasks-row lookup, so pool-routed
//! kinds record `pool`. Automation triage is not pool-pinned: it is
//! allocated from the traffic split like other unpinned work, even though
//! it prefers the automation pool for slots. See [`decide_execution_driver`]
//! for the full order.
//!
//! One thing allocation itself still declines, and it is not a claim about
//! capability:
//!
//! - **A row with an explicit pin** — see below. The dedicated
//!   design/investigation tier is also intentionally unpinned so it follows
//!   the traffic split across tier-eligible drivers.
//!
//! Assignment is a deterministic hash of the work item's own id placed on
//! the split's `[0, 100)` bucket line — not a coin flip per dispatch
//! attempt — so the same row under the same split always lands on the same
//! driver across retries, redispatch, and recovery. Changing the split moves
//! the boundaries and therefore reallocates some rows that have not been
//! dispatched yet. Decisions are persisted per-execution in
//! `execution_driver_decisions`. Before a claim or a new launch, allocation
//! is revalidated against the current split and row constraints. Unchanged
//! inputs stay stable across retries; running workers keep their driver.
//!
//! An explicit driver pin wins over allocation when the pin clears the
//! dispatch capability gate for the execution: the work item's own `driver`
//! column first, then its product's `default_driver`. A pin of a driver that
//! the gate refuses for this execution kind (today: codex/grok on
//! `conflict_resolution` / `ci_remediation`) is dropped so allocation can
//! place the row among the eligible drivers — otherwise the pin would stall
//! the worker at the spawn-time gate. Allocation only decides rows that
//! expressed no (honourable) preference at either level — which is also what
//! makes the shipped default behaviour-preserving for ordinary kinds (see
//! [`load_driver_traffic_split_conn`]).
//!
//! [`WorkDb::get_execution_driver_decision`] is the read side both real
//! dispatch paths ([`crate::driver_lookup`]'s events-socket resolver
//! and `boss_engine::runner::worker_spawn`'s spawn-config resolver) consult, so
//! an allocated row is actually routed to its driver rather than the
//! recorded decision being an inert audit trail.

use boss_feature_flags::{ExperimentArm, TrialCandidate};
use boss_protocol::{
    DRIVER_SLUG_BEDROCK, DRIVER_SLUG_KIRO, DRIVER_SLUG_OPENROUTER, DRIVER_SLUG_OPENROUTER_ERGO, DriverTrafficLevel,
    DriverTrafficLevels, DriverTrafficLevelsStatus, DriverTrafficSplit,
};
use sha2::{Digest, Sha256};

use crate::*;

pub(crate) mod dispatch;
pub(crate) mod openrouter_eligibility;
pub(crate) mod traffic_split_migration;

/// Metadata KV key for the persisted split, stored as the JSON encoding of
/// [`DriverTrafficSplit`]. Same shape as `dispatch_concurrency_limit` (see
/// `app/handler_helpers.rs`): read fresh at each decision point rather than
/// cached. New executions use it immediately; queued allocations are
/// revalidated before dispatch and launch. Already-running workers retain
/// their recorded routing for hook decoding.
///
/// Deliberately ONE row holding the whole split rather than one row per driver: an
/// operator edit is a single atomic write, so a concurrent dispatch can
/// never read a half-applied edit that transits through an invalid split.
const METADATA_KEY_DRIVER_TRAFFIC_SPLIT: &str = "driver_traffic_split";
/// Optional JSON [`DriverTrafficLevels`]. Absent means the saved percentages
/// are a custom split and Settings shows the closest levels until the first
/// level click stores both.
const METADATA_KEY_DRIVER_TRAFFIC_LEVELS: &str = "driver_traffic_levels";

/// Live feature-flag mirror, read in the same transaction as allocation.
pub(crate) fn bedrock_traffic_allocation_enabled(conn: &Connection) -> Result<bool> {
    metadata_flag_enabled(conn, "bedrock_traffic_allocation")
}

/// Mirror of the `openrouter_traffic_allocation` kill switch. Off removes
/// both OpenRouter shares from automatic routing only; pins still launch.
pub(crate) fn openrouter_traffic_allocation_enabled(conn: &Connection) -> Result<bool> {
    metadata_flag_enabled(conn, boss_feature_flags::OPENROUTER_TRAFFIC_ALLOCATION_FLAG)
}

/// Mirror of the `openrouter_model_scoped_holds` kill switch. Absent is on.
pub(crate) fn openrouter_model_scoped_holds_enabled(conn: &Connection) -> Result<bool> {
    metadata_flag_enabled(conn, boss_feature_flags::OPENROUTER_MODEL_SCOPED_HOLDS_FLAG)
}

/// Mirror of `openrouter_response_host_check`. Off refuses Ergo pins and
/// removes Ergo from automatic routing so it never runs unchecked.
pub(crate) fn openrouter_response_host_check_enabled(conn: &Connection) -> Result<bool> {
    metadata_flag_enabled(conn, boss_feature_flags::OPENROUTER_RESPONSE_HOST_CHECK_FLAG)
}

/// Whether automatic allocation may offer work to `openrouter-ergo`.
/// The work-kind/capability gate is derived directly from `bedrock`'s own
/// eligibility rather than copied; this adds only OpenRouter's own switches.
pub(crate) fn openrouter_ergo_traffic_allowed(conn: &Connection) -> Result<bool> {
    Ok(openrouter_traffic_allocation_enabled(conn)? && openrouter_response_host_check_enabled(conn)?)
}

/// Add `DRIVER_SLUG_OPENROUTER_ERGO` to `drivers` when it derives eligibility
/// from `DRIVER_SLUG_BEDROCK` being present (and `openrouter` being registered
/// and launch-implemented). This keeps Ergo's allowed work identical to
/// Bedrock's from the single definition.
fn include_ergo_if_bedrock_eligible(
    registry: &boss_engine_driver::DriverRegistry,
    candidates: &[&'static str],
    drivers: &mut Vec<&'static str>,
) {
    if candidates.contains(&DRIVER_SLUG_OPENROUTER_ERGO)
        && drivers.contains(&DRIVER_SLUG_BEDROCK)
        && !drivers.contains(&DRIVER_SLUG_OPENROUTER_ERGO)
        && registry
            .get(DRIVER_SLUG_OPENROUTER)
            .is_some_and(|driver| driver.launch_implemented())
    {
        drivers.push(DRIVER_SLUG_OPENROUTER_ERGO);
    }
}

/// Resolved execution driver and model for a chosen traffic-split share.
fn execution_target_for_share(share: &'static str) -> (&'static str, Option<String>) {
    match share {
        DRIVER_SLUG_OPENROUTER_ERGO => (
            DRIVER_SLUG_OPENROUTER,
            Some(boss_engine_driver::opencode::openrouter_models::ERGO_MODEL.to_owned()),
        ),
        DRIVER_SLUG_OPENROUTER => (
            DRIVER_SLUG_OPENROUTER,
            Some(boss_engine_driver::opencode::openrouter_models::DEEPSEEK_FLASH_MODEL.to_owned()),
        ),
        other => (other, None),
    }
}

/// Default-off 5% Bedrock OpenCode route trial. Absent is off: only an
/// explicit `"true"` metadata mirror enrolls families. Key, share, candidate
/// and eligibility live on the collected [`boss_feature_flags::RouteTrialSpec`].
pub use boss_feature_flags::BEDROCK_OPENCODE_TRIAL_5PCT_FLAG;

/// Live kill switch for unpinned automation triage. Absent or anything other
/// than `"false"` is on (the registry default), matching Bedrock's mirror.
pub(crate) fn unpin_automation_triage_enabled(conn: &Connection) -> Result<bool> {
    metadata_flag_enabled(conn, "unpin_automation_triage")
}

/// Live kill switch for the zero-share capability fallback. Absent or
/// anything other than `"false"` is on (the registry default).
pub(crate) fn zero_share_capability_fallback_enabled(conn: &Connection) -> Result<bool> {
    metadata_flag_enabled(conn, "zero_share_capability_fallback")
}

/// Live kill switch for skipping traffic-split drivers that no enabled host
/// can run. Absent or anything other than `"false"` is on.
pub(crate) fn traffic_split_host_capability_enabled(conn: &Connection) -> Result<bool> {
    metadata_flag_enabled(conn, "traffic_split_host_capability")
}

/// Live kill switch for keeping drivers that cannot launch remotely off remote
/// hosts. Absent or anything other than `"false"` is on.
pub(crate) fn local_only_driver_host_placement_enabled(conn: &Connection) -> Result<bool> {
    metadata_flag_enabled(conn, "local_only_driver_host_placement")
}

pub(crate) fn host_capability_exclusion(driver: &str) -> String {
    format!("{driver} excluded: no enabled host can run it")
}

fn metadata_flag_enabled(conn: &Connection, key: &str) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [key], |row| row.get(0))
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// Default-off flags: only an explicit `"true"` mirror is on. Absent is off.
pub(crate) fn metadata_flag_on(conn: &Connection, key: &str) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [key], |row| row.get(0))
        .optional()?;
    Ok(value.as_deref() == Some("true"))
}

/// `execution_driver_decisions.reason`: the row (or its product) pinned a
/// driver; the split was not consulted.
pub const REASON_EXPLICIT: &str = "explicit";
/// `execution_driver_decisions.reason`: the row was placed on the split's
/// bucket line, renormalised over the drivers eligible for its kind.
/// Recorded whichever driver it landed on, so "allocated to claude" stays
/// distinguishable from "allocation never ran".
pub const REASON_ALLOCATION: &str = "allocation";
/// The capability gate permits only this driver, independently of shares.
/// Model/launch restrictions and quota holds still apply.
pub const REASON_CAPABILITY: &str = "capability";
/// `execution_driver_decisions.reason`: the execution dispatches on a
/// pool's fixed driver, which overrides every row and product pin.
pub const REASON_POOL: &str = "pool";
/// `execution_driver_decisions.reason`: allocation did not decide this
/// execution — it is not bound to a `tasks` row. No override; the row
/// resolves through the ordinary precedence chain.
pub const REASON_DEFAULT: &str = "default";
/// `execution_driver_decisions.reason`: allocation refused this execution
/// when its row was created (no eligible driver holds a share). The row still
/// exists so one bad item cannot stop the rest of its product from
/// reconciling; claim-time revalidation refuses it and surfaces the failure.
/// `driver` is `None`, and nothing routes on this reason.
pub const REASON_ALLOCATION_FAILED: &str = "allocation_failed";
/// Availability hold, distinct from an invalid allocation configuration.
pub const REASON_ALLOCATION_WAIT: &str = "allocation_wait";
/// The split picked a concurrency-capped driver (Kiro or Bedrock) while its
/// cap was full, so the row was placed among the remaining eligible drivers.
pub const REASON_ALLOCATION_OVERFLOW: &str = "allocation_overflow";
/// `execution_driver_decisions.reason`: a running route trial sent this
/// eligible treatment family to its candidate driver, independently of the
/// traffic-split share. Overflow of a capped trial candidate still records
/// [`REASON_ALLOCATION_OVERFLOW`].
pub const REASON_TRIAL: &str = "trial";

/// Why allocation refused to choose a driver: no eligible driver holds a
/// share, the persisted split is unreadable, or the work item's kind is not
/// recognised. A distinct type so dispatch can tell this scoped, per-execution
/// refusal from a database or other infrastructure error and fail that one
/// execution visibly instead of retrying it on every drain.
///
/// `split_at_decision` is the split that produced the refusal, when one was
/// loaded. Claim and launch persist it on the `allocation_failed` decision
/// so the audit trail names 0% exclusions even when no driver was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverAllocationRefused {
    pub message: String,
    pub split_at_decision: Option<DriverTrafficSplit>,
}

impl std::fmt::Display for DriverAllocationRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DriverAllocationRefused {}

fn allocation_refused(message: String) -> anyhow::Error {
    anyhow::Error::new(DriverAllocationRefused {
        message,
        split_at_decision: None,
    })
}

fn allocation_refused_with_split(message: String, split: DriverTrafficSplit) -> anyhow::Error {
    anyhow::Error::new(DriverAllocationRefused {
        message,
        split_at_decision: Some(split),
    })
}

/// The reason value written by the superseded single-Codex-percentage
/// scheme. Never written any more; still recognised on read so decisions
/// recorded before this landed keep their meaning instead of silently
/// degrading to `default`.
pub const REASON_LEGACY_PERCENTAGE: &str = "percentage";

/// The routing decision for one execution. `driver` is `None` only for
/// [`REASON_DEFAULT`] and [`REASON_ALLOCATION_FAILED`] — an ineligible row, which falls through to the normal
/// row → product → engine default resolution. [`REASON_POOL`] names the
/// fixed driver the execution will actually run on. `split_at_decision` is
/// set for [`REASON_ALLOCATION`], [`REASON_TRIAL`], and [`REASON_ALLOCATION_FAILED`] so a later
/// analysis can tell which split a given row was placed against, including
/// when every funded driver was at 0%.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverDecision {
    /// Actual model frozen after a successful launch; unknown before launch.
    pub model: Option<String>,
    pub driver: Option<String>,
    pub reason: &'static str,
    pub split_at_decision: Option<DriverTrafficSplit>,
}

impl DriverDecision {
    fn capability(driver: &str) -> Self {
        Self {
            model: None,
            driver: Some(driver.to_owned()),
            reason: REASON_CAPABILITY,
            split_at_decision: None,
        }
    }

    fn explicit(driver: String) -> Self {
        Self {
            model: None,
            driver: Some(driver),
            reason: REASON_EXPLICIT,
            split_at_decision: None,
        }
    }

    fn pool(driver: impl Into<String>) -> Self {
        Self {
            model: None,
            driver: Some(driver.into()),
            reason: REASON_POOL,
            split_at_decision: None,
        }
    }

    pub(crate) fn default_no_override() -> Self {
        Self {
            model: None,
            driver: None,
            reason: REASON_DEFAULT,
            split_at_decision: None,
        }
    }

    pub(crate) fn allocation_failed(split: Option<DriverTrafficSplit>) -> Self {
        Self {
            model: None,
            driver: None,
            reason: REASON_ALLOCATION_FAILED,
            split_at_decision: split,
        }
    }

    pub(crate) fn allocation_wait(split: Option<DriverTrafficSplit>) -> Self {
        Self {
            model: None,
            driver: None,
            reason: REASON_ALLOCATION_WAIT,
            split_at_decision: split,
        }
    }

    fn allocated(driver: &'static str, split: DriverTrafficSplit) -> Self {
        Self {
            model: None,
            driver: Some(driver.to_owned()),
            reason: REASON_ALLOCATION,
            split_at_decision: Some(split),
        }
    }

    fn trial(driver: &'static str, split: DriverTrafficSplit) -> Self {
        Self {
            model: None,
            driver: Some(driver.to_owned()),
            reason: REASON_TRIAL,
            split_at_decision: Some(split),
        }
    }

    fn allocation_overflow(driver: &'static str, split: DriverTrafficSplit) -> Self {
        Self {
            model: None,
            driver: Some(driver.to_owned()),
            reason: REASON_ALLOCATION_OVERFLOW,
            split_at_decision: Some(split),
        }
    }
}

/// Routing plus the drivers this probe skipped as exhausted.
///
/// The list is audit-only: persisted reads reconstruct [`DriverDecision`]
/// without it. Recording uses this set instead of re-deriving eligibility.
pub(crate) struct ProbeDriverRouting {
    pub decision: DriverDecision,
    pub exhausted_drivers: Vec<String>,
    pub overflow_from: Option<&'static str>,
    pub trial_key: Option<&'static str>,
    pub trial_arm: Option<&'static str>,
}

impl ProbeDriverRouting {
    pub(crate) fn new(decision: DriverDecision, exhausted_drivers: Vec<String>) -> Self {
        Self {
            decision,
            exhausted_drivers,
            overflow_from: None,
            trial_key: None,
            trial_arm: None,
        }
    }

    fn with_overflow(decision: DriverDecision, exhausted_drivers: Vec<String>, from: &'static str) -> Self {
        Self {
            decision,
            exhausted_drivers,
            overflow_from: Some(from),
            trial_key: None,
            trial_arm: None,
        }
    }

    fn with_trial(mut self, key: &'static str, arm: ExperimentArm) -> Self {
        self.trial_key = Some(key);
        self.trial_arm = Some(arm.as_str());
        self
    }
}

#[derive(Debug, Clone, Copy)]
struct TrialAssignment {
    key: &'static str,
    arm: ExperimentArm,
}

impl std::fmt::Display for TrialAssignment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} arm", self.key, self.arm.as_str())
    }
}

fn stamp_trial(routing: ProbeDriverRouting, trial: Option<TrialAssignment>) -> ProbeDriverRouting {
    match trial {
        Some(assignment) => routing.with_trial(assignment.key, assignment.arm),
        None => routing,
    }
}

/// The drivers that may take a work item of `kind`, resolved from the
/// dispatch capability gate and nothing else.
///
/// This resolves allocation's code-level restrictions (capability gate ∩
/// `launch_implemented()`). A 0% share is applied by the bucket line
/// itself after reading the current split. It builds the same
/// [`boss_engine_driver::DriverRegistry`] `runner::worker_spawn` builds and asks
/// the same `check_dispatch` question the gate asks immediately before a
/// pane spawns, so allocation cannot choose a driver that the gate would
/// then refuse — the two agree by construction rather than by keeping two
/// lists in step.
///
/// The candidate set is [`DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER`]:
/// allocation can only choose between drivers the split actually holds a
/// share for, and a slug the registry does not recognise is not eligible
/// (fail closed).
///
/// `execution_kind` is threaded through to the gate alongside `kind` because
/// some escalations live on the execution rather than the underlying task
/// row — see [`boss_engine_driver::KindRequirements`]'s doc for
/// `ConflictResolution` / `CiRemediation`, which is exactly why allocation
/// must decline those two kinds rather than treating every `tasks`-bound
/// execution kind as equally eligible.
fn eligible_drivers_for(
    kind: &TaskKind,
    execution_kind: &ExecutionKind,
    model_override: Option<&str>,
    design_or_investigation_tier: bool,
) -> Vec<&'static str> {
    let registry = boss_engine_driver::DriverRegistry::default();
    eligible_drivers_for_in(
        &registry,
        &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER,
        kind,
        execution_kind,
        model_override,
        design_or_investigation_tier,
    )
}

fn eligible_drivers_for_in(
    registry: &boss_engine_driver::DriverRegistry,
    candidates: &[&'static str],
    kind: &TaskKind,
    execution_kind: &ExecutionKind,
    model_override: Option<&str>,
    design_or_investigation_tier: bool,
) -> Vec<&'static str> {
    let mut drivers: Vec<&'static str> = registry
        .eligible_drivers_for_kind(kind, Some(execution_kind), candidates)
        .into_iter()
        .filter(|slug| registry.get(slug).is_some_and(|driver| driver.launch_implemented()))
        .filter(|slug| !design_or_investigation_tier || driver_has_design_investigation_model_in(registry, slug))
        .filter(|slug| {
            model_override.is_none_or(|model| {
                registry
                    .get(slug)
                    .is_some_and(|driver| driver.natively_owns_model(model))
            })
        })
        .collect();
    include_ergo_if_bedrock_eligible(registry, candidates, &mut drivers);
    drivers
}

/// Deterministic hash of `work_item_id` into `[0, 100)`. SHA-256 rather
/// than `std::hash::Hasher` so the mapping is stable across engine
/// versions/restarts, not just within one process — the whole point is
/// that the same row always gets the same answer. Truncation to the first
/// 8 bytes (big-endian) before `% 100` introduces negligible bias for this
/// non-adversarial use.
pub(crate) fn hash_bucket(work_item_id: &str) -> u8 {
    let digest = Sha256::digest(work_item_id.as_bytes());
    let mut first8 = [0u8; 8];
    first8.copy_from_slice(&digest[..8]);
    (u64::from_be_bytes(first8) % 100) as u8
}

/// The bucket in `[0, 100)` a PR family draws for one experiment. Includes the
/// experiment key so two experiments' assignments are independent of each
/// other, and nothing else, so the same family gets the same bucket at every
/// launch and every policy decision for as long as the flags stay put.
///
/// The flags crate takes this bucket as a plain number
/// (`boss_feature_flags::assign_arm`); it never learns what a family is.
pub fn experiment_bucket(family_root_id: &str, experiment_key: &str) -> u8 {
    hash_bucket(&format!("experiment:{experiment_key}:{family_root_id}"))
}

/// Read the persisted driver traffic split using an already-open
/// `Connection`. Callers holding a `WorkDb::connect()` guard (e.g.
/// `insert_execution`, mid-transaction) MUST use this instead of
/// `WorkDb::get_metadata`, which opens its own guard on the same
/// non-reentrant mutex and would deadlock.
///
/// An absent value yields [`DriverTrafficSplit::default`] — `claude = 100`,
/// `grok = 0`, `codex = 0`, `agy = 0`. That is the behaviour-preserving state: `claude`
/// is `boss_engine_effort::ENGINE_DEFAULT_DRIVER`, and rows that pinned a
/// driver at row or product level never reach allocation at all, so an
/// engine that has never had a split configured routes exactly where it
/// always did. `agy` starting at 0 also means shipping this sends nothing
/// to the Antigravity driver until its configured share is explicitly increased.
///
/// Present but invalid data fails closed: falling back to a default split
/// could route work to a driver whose configured share is zero. The CLI and
/// Settings surface the same error.
pub(crate) fn load_driver_traffic_split_conn(conn: &Connection) -> Result<DriverTrafficSplit> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![METADATA_KEY_DRIVER_TRAFFIC_SPLIT],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(DriverTrafficSplit::default());
    };
    let split: DriverTrafficSplit = serde_json::from_str(&raw)
        .map_err(|err| allocation_refused(format!("driver_traffic_split: persisted split is unparseable: {err}")))?;
    split
        .validate()
        .map_err(|err| allocation_refused(format!("driver_traffic_split: persisted split is invalid: {err}")))?;
    Ok(split)
}

fn store_driver_traffic_split_conn(conn: &Connection, split: DriverTrafficSplit) -> Result<DriverTrafficSplit> {
    split.validate()?;
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![METADATA_KEY_DRIVER_TRAFFIC_SPLIT, serde_json::to_string(&split)?],
    )?;
    Ok(split)
}

pub(crate) fn load_driver_traffic_levels_conn(conn: &Connection) -> Result<Option<DriverTrafficLevels>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![METADATA_KEY_DRIVER_TRAFFIC_LEVELS],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    Ok(serde_json::from_str(&raw).ok())
}

fn store_driver_traffic_levels_conn(conn: &Connection, levels: DriverTrafficLevels) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![METADATA_KEY_DRIVER_TRAFFIC_LEVELS, serde_json::to_string(&levels)?],
    )?;
    Ok(())
}

fn delete_driver_traffic_levels_conn(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM metadata WHERE key = ?1",
        params![METADATA_KEY_DRIVER_TRAFFIC_LEVELS],
    )?;
    Ok(())
}

fn levels_for_split(split: DriverTrafficSplit, stored: Option<DriverTrafficLevels>) -> DriverTrafficLevels {
    match stored {
        Some(levels) if levels.to_split().ok() == Some(split) => levels,
        _ => DriverTrafficLevels::closest(split),
    }
}

fn reset_zero_share_post_start_streaks_conn(conn: &Connection, split: DriverTrafficSplit) -> Result<usize> {
    crate::post_start_streak::preserve_reset_boundaries(conn)?;
    let mut cleared = 0;
    for driver in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
        if split.share_for(driver) == Some(0) {
            conn.execute(
                "INSERT OR IGNORE INTO post_start_resets(sequence, driver, worker_kind)
                 SELECT (SELECT MAX(sequence) FROM post_start_terminals), driver, worker_kind
                 FROM post_start_pairs WHERE driver = ?1",
                [driver],
            )?;
            cleared += conn.execute("DELETE FROM post_start_pairs WHERE driver = ?1", [driver])?;
        }
    }
    Ok(cleared)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// [`load_driver_traffic_split_conn`], but opens its own connection.
    /// For callers (RPC handlers, CLI) that are not already inside a
    /// `connect()` guard.
    pub fn get_driver_traffic_split(&self) -> Result<DriverTrafficSplit> {
        let conn = self.connect()?;
        load_driver_traffic_split_conn(&conn)
    }

    /// Live `unpin_automation_triage` kill switch. Missing metadata is on.
    pub fn unpin_automation_triage_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        unpin_automation_triage_enabled(&conn)
    }

    /// Persist `split`, or fail without writing anything when it does not
    /// sum to exactly 100. Nothing is clamped, redistributed, or normalised
    /// — an invalid split is the caller's error to surface, and
    /// all-six-zero is rejected by the same rule as every other bad total.
    ///
    /// Takes effect on new allocations and prevents queued allocations to
    /// zero-share drivers from launching. Running workers are unaffected.
    /// Written as one metadata row, so dispatch never reads a partial edit.
    pub fn set_driver_traffic_split(&self, split: DriverTrafficSplit) -> Result<DriverTrafficSplit> {
        self.set_driver_traffic_split_with_streak_reset(split, true)
    }

    /// Persist the split atomically with ending every current post-start
    /// streak for zero-share drivers. Historical failures and their progression
    /// classification remain intact. `reset_streaks` is the runtime kill switch.
    pub fn set_driver_traffic_split_with_streak_reset(
        &self,
        split: DriverTrafficSplit,
        reset_streaks: bool,
    ) -> Result<DriverTrafficSplit> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let split = store_driver_traffic_split_conn(&tx, split)?;
        delete_driver_traffic_levels_conn(&tx)?;
        if reset_streaks {
            reset_zero_share_post_start_streaks_conn(&tx, split)?;
        }
        tx.commit()?;
        Ok(split)
    }

    /// Persist one driver's level and the percentages that follow from the
    /// full set. Stored levels that still match the current split are the
    /// base; otherwise the closest tuple is used so a custom split converts
    /// on the first click. The last driver that is on cannot be set to Off.
    pub fn set_driver_traffic_level(&self, driver: &str, level: DriverTrafficLevel) -> Result<DriverTrafficSplit> {
        self.set_driver_traffic_level_with_streak_reset(driver, level, true)
    }

    pub fn set_driver_traffic_level_with_streak_reset(
        &self,
        driver: &str,
        level: DriverTrafficLevel,
        reset_streaks: bool,
    ) -> Result<DriverTrafficSplit> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let split = load_driver_traffic_split_conn(&tx)?;
        let stored = load_driver_traffic_levels_conn(&tx)?;
        let next = levels_for_split(split, stored).apply(driver, level)?;
        let new_split = next.to_split()?;
        store_driver_traffic_split_conn(&tx, new_split)?;
        store_driver_traffic_levels_conn(&tx, next)?;
        if reset_streaks {
            reset_zero_share_post_start_streaks_conn(&tx, new_split)?;
        }
        tx.commit()?;
        Ok(new_split)
    }

    /// Convert one driver's level without writing. Used for hover/focus
    /// preview. Does not publish.
    pub fn preview_driver_traffic_level(
        &self,
        driver: &str,
        level: DriverTrafficLevel,
    ) -> Result<(DriverTrafficSplit, DriverTrafficLevelsStatus)> {
        let conn = self.connect()?;
        let split = load_driver_traffic_split_conn(&conn)?;
        let stored = load_driver_traffic_levels_conn(&conn)?;
        let next = levels_for_split(split, stored).apply(driver, level)?;
        let new_split = next.to_split()?;
        Ok((
            new_split,
            DriverTrafficLevelsStatus {
                last_on: next.last_on().map(str::to_owned),
                levels: Some(next),
                ..DriverTrafficLevelsStatus::default()
            }
            .with_preview(),
        ))
    }

    pub fn driver_traffic_levels_status(&self) -> Result<DriverTrafficLevelsStatus> {
        let conn = self.connect()?;
        let split = load_driver_traffic_split_conn(&conn)?;
        let stored = load_driver_traffic_levels_conn(&conn)?;
        Ok(DriverTrafficLevelsStatus::from_stored(split, stored))
    }

    /// End current post-start failure streaks for any driver whose current
    /// persisted traffic share is zero. Used at engine startup so drivers
    /// already at 0% before a restart or upgrade do not keep stale streaks.
    /// Historical failures and their progression classification remain intact.
    /// `reset_streaks` is the runtime kill switch.
    pub fn reset_zero_share_post_start_streaks(&self, reset_streaks: bool) -> Result<usize> {
        if !reset_streaks {
            return Ok(0);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let split = load_driver_traffic_split_conn(&tx)?;
        let cleared = reset_zero_share_post_start_streaks_conn(&tx, split)?;
        tx.commit()?;
        Ok(cleared)
    }

    /// Look up the recorded routing decision for `execution_id`, or `None`
    /// when no row exists (an execution created before this feature
    /// landed, or a kind this module never records for). Callers must not
    /// already hold a `connect()` guard.
    pub fn get_execution_driver_decision(&self, execution_id: &str) -> Result<Option<DriverDecision>> {
        let conn = self.connect()?;
        get_execution_driver_decision_conn(&conn, execution_id)
    }

    /// Whether [`boss_engine_storage_values::worker_kind::WorkerKind::Standard`]
    /// dispatch on `driver` remains independently enabled when `driver` holds a
    /// 0% share in `split` — via a non-archived product `default_driver` pin, a
    /// runnable task pin, an active explicit execution pin, or a still-active
    /// zero-share capability fallback for `latest_execution_id`'s kind under
    /// `split`. Route trials are checked separately against live runtime
    /// feature flags.
    pub fn standard_path_independently_enabled_at_zero_share(
        &self,
        driver: &str,
        split: DriverTrafficSplit,
        latest_execution_id: &str,
    ) -> Result<bool> {
        let driver = driver.trim();
        if driver.is_empty() {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
        standard_path_independently_enabled_at_zero_share_conn(&tx, driver, split, latest_execution_id)
    }
}

fn standard_path_independently_enabled_at_zero_share_conn(
    conn: &Connection,
    driver: &str,
    split: DriverTrafficSplit,
    latest_execution_id: &str,
) -> Result<bool> {
    use boss_engine_storage_values::worker_kind::{WorkerKind, worker_kind_for_execution};

    let has_product_pin: bool = conn
        .query_row(
            "SELECT 1 FROM products
              WHERE status != 'archived'
                AND trim(COALESCE(default_driver, '')) = ?1
              LIMIT 1",
            params![driver],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if has_product_pin {
        return Ok(true);
    }

    let has_runnable_pinned_task: bool = conn
        .query_row(
            "SELECT 1 FROM tasks
              WHERE deleted_at IS NULL
                AND trim(COALESCE(driver, '')) = ?1
                AND (
                    status = 'active'
                    OR (status = 'todo' AND autostart = 1 AND deferred = 0 AND human_driven = 0)
                    OR (status IN ('todo', 'blocked', 'in_review')
                        AND COALESCE(dispatch_failed_reason, '') NOT IN ('', 'deliberate_park'))
                )
              LIMIT 1",
            params![driver],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if has_runnable_pinned_task {
        return Ok(true);
    }

    let mut stmt = conn.prepare(
        "SELECT t.id, we.kind, we.status, we.pre_start_failure_count
           FROM tasks t
           JOIN work_executions we ON we.work_item_id = t.id
          WHERE t.deleted_at IS NULL
            AND trim(COALESCE(t.driver, '')) = ?1
            AND t.status IN ('blocked', 'in_review')
          ORDER BY t.id, CAST(we.created_at AS INTEGER) DESC, we.rowid DESC",
    )?;
    let mut rows = stmt.query(params![driver])?;
    let mut resolved_task: Option<String> = None;
    while let Some(row) = rows.next()? {
        let task_id: String = row.get(0)?;
        if resolved_task.as_deref() == Some(task_id.as_str()) {
            continue;
        }
        let kind_raw: String = row.get(1)?;
        if kind_raw
            .parse::<ExecutionKind>()
            .is_ok_and(|kind| worker_kind_for_execution(&kind) == WorkerKind::Standard)
        {
            let status: String = row.get(2)?;
            let pre_start_failure_count: i64 = row.get(3)?;
            if status == ExecutionStatus::Failed.as_str() && pre_start_failure_count > 0 {
                return Ok(true);
            }
            resolved_task = Some(task_id);
        }
    }
    drop(rows);
    drop(stmt);

    let active_statuses = [
        ExecutionStatus::Queued,
        ExecutionStatus::Ready,
        ExecutionStatus::Claimed,
        ExecutionStatus::Running,
        ExecutionStatus::WaitingHuman,
    ];
    let status_placeholders = active_statuses.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
    let sql = format!(
        "SELECT we.kind
           FROM work_executions we
           JOIN execution_driver_decisions edd ON edd.execution_id = we.id
          WHERE edd.driver = ?
            AND edd.reason = ?
            AND we.status IN ({status_placeholders})"
    );
    let mut query_params: Vec<&str> = Vec::with_capacity(2 + active_statuses.len());
    query_params.push(driver);
    query_params.push(REASON_EXPLICIT);
    for status in &active_statuses {
        query_params.push(status.as_str());
    }
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(query_params))?;
    while let Some(row) = rows.next()? {
        let kind_raw: String = row.get(0)?;
        if kind_raw
            .parse::<ExecutionKind>()
            .is_ok_and(|kind| worker_kind_for_execution(&kind) == WorkerKind::Standard)
        {
            return Ok(true);
        }
    }
    drop(rows);
    drop(stmt);

    if !latest_execution_id.is_empty()
        && capability_fallback_still_targets_driver_conn(conn, driver, split, latest_execution_id)?
    {
        return Ok(true);
    }

    Ok(false)
}

fn filter_by_enabled_hosts(conn: &Connection, drivers: &mut Vec<&'static str>) -> Result<Vec<&'static str>> {
    let mut dropped = Vec::new();
    if traffic_split_host_capability_enabled(conn)?
        && let Some(hosted) = crate::host_storage::hosted_drivers_on_enabled_hosts(conn)?
    {
        let is_hosted = |driver: &str| {
            let lookup = if driver == DRIVER_SLUG_OPENROUTER_ERGO {
                DRIVER_SLUG_OPENROUTER
            } else {
                driver
            };
            hosted.contains(lookup)
        };
        dropped = drivers.iter().copied().filter(|driver| !is_hosted(driver)).collect();
        drivers.retain(|driver| is_hosted(driver));
    }
    Ok(dropped)
}

fn sole_capable_driver(
    capable: &[&'static str],
    launchable_capable: &[&'static str],
    eligible: &[&'static str],
    zero_share_capability_fallback: bool,
) -> Option<&'static str> {
    let sole_capable = if zero_share_capability_fallback {
        launchable_capable
    } else {
        capable
    };
    if let [driver] = sole_capable
        && eligible.contains(driver)
    {
        Some(*driver)
    } else {
        None
    }
}

fn zero_share_fallback_driver(
    split: DriverTrafficSplit,
    capable: &[&'static str],
    launchable_capable: &[&'static str],
    eligible: &[&'static str],
    zero_share_capability_fallback: bool,
) -> Option<&'static str> {
    if zero_share_capability_fallback
        && !eligible.is_empty()
        && !launchable_capable.is_empty()
        && capable.iter().all(|driver| split.share_for(driver) == Some(0))
    {
        launchable_capable
            .iter()
            .copied()
            .find(|driver| eligible.contains(driver))
    } else {
        None
    }
}

fn capability_fallback_still_targets_driver_conn(
    conn: &Connection,
    driver: &str,
    split: DriverTrafficSplit,
    execution_id: &str,
) -> Result<bool> {
    let row: Option<(String, Option<String>, String)> = conn
        .query_row(
            "SELECT we.kind, t.kind, we.work_item_id
               FROM work_executions we
               LEFT JOIN tasks t ON t.id = we.work_item_id
              WHERE we.id = ?1",
            params![execution_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((exec_kind_raw, Some(task_kind_raw), work_item_id)) = row else {
        return Ok(false);
    };
    let (Ok(exec_kind), Ok(task_kind)) = (
        exec_kind_raw.parse::<ExecutionKind>(),
        task_kind_raw.parse::<TaskKind>(),
    ) else {
        return Ok(false);
    };
    let mut eligible = eligible_drivers_for(&task_kind, &exec_kind, None, false);
    filter_by_enabled_hosts(conn, &mut eligible)?;
    let registry = boss_engine_driver::DriverRegistry::shared();
    let mut capable = registry.eligible_drivers_for_kind(
        &task_kind,
        Some(&exec_kind),
        &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER,
    );
    include_ergo_if_bedrock_eligible(registry, &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER, &mut capable);
    let mut launchable_capable = eligible_drivers_for(&task_kind, &exec_kind, None, false);
    if !openrouter_ergo_traffic_allowed(conn)? {
        eligible.retain(|slug| *slug != DRIVER_SLUG_OPENROUTER_ERGO);
        launchable_capable.retain(|slug| *slug != DRIVER_SLUG_OPENROUTER_ERGO);
        capable.retain(|slug| *slug != DRIVER_SLUG_OPENROUTER_ERGO);
    }
    if !bedrock_traffic_allocation_enabled(conn)? {
        eligible.retain(|slug| *slug != DRIVER_SLUG_BEDROCK);
        launchable_capable.retain(|slug| *slug != DRIVER_SLUG_BEDROCK);
    }
    if !openrouter_eligibility::allows(conn, &work_item_id, &exec_kind, &task_kind)? {
        eligible.retain(|slug| *slug != DRIVER_SLUG_OPENROUTER);
        launchable_capable.retain(|slug| *slug != DRIVER_SLUG_OPENROUTER);
        capable.retain(|slug| *slug != DRIVER_SLUG_OPENROUTER);
    }
    let zero_share_capability_fallback = zero_share_capability_fallback_enabled(conn)?;
    let target =
        sole_capable_driver(&capable, &launchable_capable, &eligible, zero_share_capability_fallback).or_else(|| {
            zero_share_fallback_driver(
                split,
                &capable,
                &launchable_capable,
                &eligible,
                zero_share_capability_fallback,
            )
        });
    Ok(target == Some(driver))
}

/// Map `driver, reason, split_at_decision, model` columns starting at
/// `first_col` into a [`DriverDecision`]. Shared by the single-id and batched
/// lookups so a new reason constant is recognised by both.
pub(crate) fn driver_decision_from_columns(
    row: &rusqlite::Row<'_>,
    first_col: usize,
) -> rusqlite::Result<DriverDecision> {
    let reason_raw: String = row.get(first_col + 1)?;
    let reason = match reason_raw.as_str() {
        REASON_EXPLICIT => REASON_EXPLICIT,
        REASON_ALLOCATION => REASON_ALLOCATION,
        REASON_ALLOCATION_OVERFLOW => REASON_ALLOCATION_OVERFLOW,
        REASON_TRIAL => REASON_TRIAL,
        REASON_CAPABILITY => REASON_CAPABILITY,
        REASON_POOL => REASON_POOL,
        REASON_LEGACY_PERCENTAGE => REASON_LEGACY_PERCENTAGE,
        REASON_ALLOCATION_FAILED => REASON_ALLOCATION_FAILED,
        REASON_ALLOCATION_WAIT => REASON_ALLOCATION_WAIT,
        _ => REASON_DEFAULT,
    };
    let split_raw: Option<String> = row.get(first_col + 2)?;
    Ok(DriverDecision {
        model: row.get(first_col + 3)?,
        driver: row.get(first_col)?,
        reason,
        split_at_decision: split_raw.and_then(|raw| serde_json::from_str(&raw).ok()),
    })
}

/// `WorkDb::get_execution_driver_decision`, but reusing an already-open
/// `Connection` (see `load_driver_traffic_split_conn`'s doc for why this
/// split exists).
pub(crate) fn get_execution_driver_decision_conn(
    conn: &Connection,
    execution_id: &str,
) -> Result<Option<DriverDecision>> {
    conn.query_row(
        "SELECT driver, reason, split_at_decision, model
           FROM execution_driver_decisions
          WHERE execution_id = ?1",
        params![execution_id],
        |row| driver_decision_from_columns(row, 0),
    )
    .optional()
    .map_err(Into::into)
}

/// The work-item columns [`decide_execution_driver`] reads: the two pin
/// levels, the kind whose capability requirements decide eligibility, and
/// the automation provenance that says the driver comes from a pool instead.
/// A named row rather than a four-wide tuple so each column is read back by
/// name at the point it is used.
struct AllocationRow {
    explicit_driver: Option<String>,
    model_override: Option<String>,
    task_kind: String,
    reasoning: Option<String>,
    product_default_driver: Option<String>,
}

/// Whether `driver_slug` clears [`boss_engine_driver::CapabilityResolver::check_dispatch`]
/// for `(task_kind, execution_kind)`.
///
/// Unregistered slugs return `true` so the existing `UnknownDriver` failure
/// path still owns them — this helper only yields pins for *known* drivers
/// that the gate refuses (e.g. codex/grok on `ConflictResolution`). Used by
/// allocation, spawn composition, and the events-socket driver lookup so a
/// pin the gate will refuse never outranks a runnable substitute.
pub fn driver_clears_dispatch_gate(driver_slug: &str, task_kind: &TaskKind, execution_kind: &ExecutionKind) -> bool {
    let registry = boss_engine_driver::DriverRegistry::default();
    match registry.resolver(driver_slug) {
        Some(resolver) => resolver.check_dispatch(task_kind, Some(execution_kind)).is_ok(),
        None => true,
    }
}

/// Whether `driver_slug`'s [`boss_engine_driver::ModelMenu`] declares a dedicated
/// design/investigation-tier model. `grok` does not; `claude`, `codex`, and `agy` do.
/// An unregistered slug returns `false` (fail closed) — the same "unknown
/// driver" case is caught elsewhere with a loud `UnknownDriver` error.
///
/// Used both to decide whether a *pinned* driver on a design/investigation
/// row can be honoured without wedging spawn (see [`decide_execution_driver`]'s
/// pinned branch), and to decide whether a *recorded* traffic-allocation
/// decision must be substituted with [`boss_engine_effort::ENGINE_DEFAULT_DRIVER`]
/// at read time (see [`crate::driver_lookup::WorkDb::get_execution_driver_slug`]),
/// mirroring the substitution [`boss_engine_effort::resolve_spawn_config_in`]
/// applies at spawn time for a `TrafficAllocation`/`EngineDefault`-sourced
/// driver.
fn driver_has_design_investigation_model_in(registry: &boss_engine_driver::DriverRegistry, driver_slug: &str) -> bool {
    registry
        .get(driver_slug)
        .is_some_and(|driver| driver.descriptor().model_menu.design_investigation_model.is_some())
}

pub(crate) fn driver_has_design_investigation_model(driver_slug: &str) -> bool {
    let registry = boss_engine_driver::DriverRegistry::default();
    driver_has_design_investigation_model_in(&registry, driver_slug)
}

/// Whether a driver pin may govern an execution of `(task_kind, execution_kind)`.
///
/// The pin must clear the capability gate. On a design/investigation-tier row
/// it must also have a dedicated tier model, unless it is a `tasks.driver`
/// pin (`from_task_pin`): that is an explicit decision whose failure at spawn
/// is the intended signal, so it is never silently routed around. A
/// `products.default_driver` is only a default, so it yields to allocation.
///
/// The single rule allocation, spawn composition and the events-socket driver
/// lookup all apply, so the three cannot disagree about which pin is live.
pub fn pin_is_honourable(
    driver_slug: &str,
    task_kind: Option<&TaskKind>,
    execution_kind: &ExecutionKind,
    design_or_investigation_tier: bool,
    from_task_pin: bool,
) -> bool {
    // An unrecognised task kind is reported as a hard error once allocation
    // runs; keep the pin so that data-integrity failure surface does not move.
    let gate_ok = task_kind.is_none_or(|kind| driver_clears_dispatch_gate(driver_slug, kind, execution_kind));
    let tier_ok = from_task_pin || !design_or_investigation_tier || driver_has_design_investigation_model(driver_slug);
    gate_ok && tier_ok
}

/// The source of a live driver pin selected by [`resolve_honourable_pin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinSource {
    Task,
    Product,
}

impl PinSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "tasks.driver",
            Self::Product => "products.default_driver",
        }
    }
}

/// Resolve the live driver pin that governs `(task_kind, execution_kind)`.
///
/// Checks `tasks.driver` first (`from_task_pin = true`). If absent or refused
/// by [`pin_is_honourable`], checks `products.default_driver` independently
/// (`from_task_pin = false`, keeping the tier-model rule for product defaults).
/// Returns `None` when neither pin is honourable.
///
/// The single pin-precedence rule allocation, spawn composition and the
/// events-socket driver lookup all apply, so the three cannot disagree when
/// a task pin is refused while the product default is eligible.
pub fn resolve_honourable_pin<'a>(
    task_driver: Option<&'a str>,
    product_default_driver: Option<&'a str>,
    task_kind: Option<&TaskKind>,
    execution_kind: &ExecutionKind,
    design_or_investigation_tier: bool,
) -> Option<(&'a str, PinSource)> {
    if let Some(pin) = task_driver
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|pin| pin_is_honourable(pin, task_kind, execution_kind, design_or_investigation_tier, true))
    {
        return Some((pin, PinSource::Task));
    }
    product_default_driver
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|pin| pin_is_honourable(pin, task_kind, execution_kind, design_or_investigation_tier, false))
        .map(|pin| (pin, PinSource::Product))
}

/// Decide which driver governs a newly-created execution row and why.
/// Called from insertion and dispatch revalidation, using the open `Connection`
/// (never `WorkDb::connect()` — see `load_driver_traffic_split_conn`).
///
/// Precedence (this is also the order of the checks below):
/// 1. A bound review-batch member, when `probe` names that execution,
///    records the member's `requested_driver` with reason `pool`.
/// 2. If the execution kind dispatches on a pool with a fixed driver
///    (`pr_review`, `pr_review_guide`), record that driver. This check runs
///    before the tasks-row lookup, so pool-routed kinds record `pool`.
///    [`boss_engine_storage_values::pool_policy::kind_always_dispatches_on_pool_driver`]
///    covers the review-pool kinds; review guides use their fixed Codex pin.
///    Their `pool` decision names the driver the
///    worker actually runs on, matching what the events-socket resolver
///    ([`crate::driver_lookup::WorkDb::get_execution_driver_slug`])
///    independently returns — see that function's doc.
///
///    **This is why PR review does not participate in the split.** It is a
///    decision, not an omission: reviews dispatch on the review pool's fixed
///    driver at a fixed strong model tier precisely so that who authored a
///    change cannot determine who reviews it (see
///    `pool_dispatch_policy_for_worker_id`'s doc). Putting reviews in the
///    split would either be inert (spawn ignores the allocation) or, if the
///    pool pin were removed to make it bite, would undo that independence
///    and the reviewer-model choice with it. Reviews participating is a
///    change to reviewer dispatch policy — one function, deliberately — not
///    a change to allocation.
///
///    Automation triage is the opposite decision: it is not tied to a
///    reviewer identity, so it is allocated from the traffic split (and
///    rerouted on quota like other unpinned work) rather than recorded as
///    `pool`. It has no `tasks` row, so this check runs before the tasks
///    lookup and uses [`TaskKind::Chore`] as the capability stand-in.
/// 3. Otherwise the work item's own explicit `driver` column wins **when
///    that driver clears the capability gate for this execution kind**.
/// 4. Otherwise the product's `default_driver` wins under the same gate
///    check. Both of these are an operator saying "this work goes there";
///    allocation only decides rows that expressed no honourable preference.
///    A pin the gate refuses for this execution (e.g. `tasks.driver =
///    codex` on `ConflictResolution`) is dropped — not recorded as
///    `explicit` — so the row can still dispatch on an eligible driver
///    instead of stalling at the spawn-time gate. Respecting a pin that
///    *does* clear the gate is also what makes the shipped default split
///    byte-for-byte behaviour-preserving for ordinary kinds.
/// 5. An honourable pin has already returned. A trimmed, non-empty
///    `model_override` restricts candidates through [`eligible_drivers_for`]
///    and `AgentDriver::natively_owns_model` before applying the split.
/// 6. If the capability gate permits exactly one launchable driver and it
///    meets the model/launch requirements, use it even at 0%, like an
///    explicit pin. Quota exhaustion still parks the execution with a
///    visible wait reason. When several drivers are capable but all of
///    them hold 0% (e.g. conflict resolution / CI remediation with
///    claude=bedrock=0), fall back to the first capable eligible driver in
///    bucket order instead of refusing; a valid split sums to 100, so this
///    cannot fire for ordinary work or when a model/tier restriction is
///    what excluded a funded driver.
/// 7. Otherwise, place the work item's own id on the split's bucket line,
///    renormalised over exactly the drivers eligible for the row's
///    [`TaskKind`] ([`eligible_drivers_for`]).
/// 8. Not a `tasks` row at all — no override.
///
/// Errors when the kind is unrecognised, no driver is eligible, or eligible
/// drivers hold no share (except the capability-pin cases above).
/// Model, reasoning, and `launch_implemented()`
/// restrictions never turn that failure into an engine-default fallback:
/// zero means zero. The refusal carries the split that produced it so an
/// `allocation_failed` decision can persist the 0% exclusions.
pub fn decide_execution_driver(conn: &Connection, work_item_id: &str, kind: ExecutionKind) -> Result<DriverDecision> {
    Ok(decide_execution_driver_for_probe(conn, work_item_id, kind, None)?.decision)
}
pub(crate) fn decide_execution_driver_for_probe(
    conn: &Connection,
    work_item_id: &str,
    kind: ExecutionKind,
    probe: Option<&str>,
) -> Result<ProbeDriverRouting> {
    if let Some(execution_id) = probe
        && let Some(member) = crate::review_batches::member_for_execution_in(conn, execution_id)?
    {
        let requested = crate::review::review_driver_recovery::resolve(conn, &member, execution_id)?;
        return enforce_concurrency_limit(
            conn,
            work_item_id,
            None,
            &[],
            probe,
            ProbeDriverRouting::new(DriverDecision::pool(requested), Vec::new()),
        );
    }
    // Guides have a fixed Codex profile, including when their comparison id
    // has no task row. Revalidate that driver instead of clearing its hold
    // through the missing-task default path.
    let unpin_automation = unpin_automation_triage_enabled(conn)?;
    if let Some(pool_driver) =
        boss_engine_storage_values::pool_policy::pool_driver_slug_for_execution_kind_with(&kind, unpin_automation)
            .or_else(|| {
                (kind == ExecutionKind::PrReviewGuide)
                    .then_some(boss_engine_storage_values::pool_policy::REVIEW_GUIDE_DRIVER)
            })
    {
        let available = if matches!(kind, ExecutionKind::PrReview | ExecutionKind::PrReviewGuide) {
            crate::driver_exhaustion::available_drivers_for_review_pool(conn, &[pool_driver], probe)?
        } else {
            crate::driver_exhaustion::available_drivers_with_model(conn, &[pool_driver], probe, None)?
        };
        return enforce_concurrency_limit(
            conn,
            work_item_id,
            None,
            &[],
            probe,
            ProbeDriverRouting::new(DriverDecision::pool(pool_driver), available.exhausted),
        );
    }
    // Triage is not bound to a `tasks` row and is not pool-pinned. Allocate
    // it from the traffic split with `TaskKind::Chore` as the capability
    // stand-in (no extra required-strict capabilities), so quota exhaustion
    // reroutes it like other unpinned work.
    if kind == ExecutionKind::AutomationTriage {
        return allocate_from_task_kind(conn, work_item_id, kind, TaskKind::Chore, None, false, probe);
    }
    let row = conn
        .query_row(
            "SELECT t.driver, t.model_override, t.kind, t.reasoning, p.default_driver
               FROM tasks t
               LEFT JOIN products p ON p.id = t.product_id
              WHERE t.id = ?1",
            params![work_item_id],
            |row| {
                Ok(AllocationRow {
                    explicit_driver: row.get(0)?,
                    model_override: row.get(1)?,
                    task_kind: row.get(2)?,
                    reasoning: row.get(3)?,
                    product_default_driver: row.get(4)?,
                })
            },
        )
        .optional()?;
    let Some(row) = row else {
        // Not a `tasks` row at all (e.g. an `answer_agent` execution bound
        // to a comment id) — nothing to route.
        return Ok(ProbeDriverRouting::new(
            DriverDecision::default_no_override(),
            Vec::new(),
        ));
    };
    let task_kind_raw = row.task_kind;
    let task_kind: Result<TaskKind, _> = task_kind_raw.parse();
    let reasoning: Option<ReasoningMode> = row
        .reasoning
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(str::parse)
        .transpose()
        .map_err(|err| {
            allocation_refused(format!(
                "driver_traffic_split: work item {work_item_id} has invalid reasoning: {err}"
            ))
        })?;
    let design_or_investigation_tier =
        boss_engine_effort::is_design_or_investigation_tier(task_kind.as_ref().ok(), reasoning);
    let model_override = row
        .model_override
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty());
    let task_pin = row.explicit_driver.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let product_pin = row
        .product_default_driver
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some((driver, source)) = resolve_honourable_pin(
        task_pin,
        product_pin,
        task_kind.as_ref().ok(),
        &kind,
        design_or_investigation_tier,
    ) {
        if source == PinSource::Product
            && let Some(dropped) = task_pin
        {
            tracing::info!(
                work_item_id = %work_item_id,
                execution_kind = %kind,
                pinned_driver = %dropped,
                pin_source = PinSource::Task.as_str(),
                fallback_driver = %driver,
                "dropping task driver pin that fails the capability gate for this execution kind; \
                 falling through to eligible product default driver",
            );
        }
        // Honour the pin selected by `resolve_honourable_pin`: it clears the
        // capability gate for this execution kind (a product default of
        // codex/grok must not stall ConflictResolution / CiRemediation) and,
        // for a product default on a tier row, has a dedicated tier model.
        let exhausted =
            crate::driver_exhaustion::available_drivers_with_model(conn, &[driver], probe, model_override)?.exhausted;
        let mut decision = DriverDecision::explicit(driver.to_owned());
        if driver == DRIVER_SLUG_OPENROUTER {
            decision.model = model_override.map(str::to_owned);
        }
        return enforce_concurrency_limit(
            conn,
            work_item_id,
            task_kind.as_ref().ok(),
            &[],
            probe,
            ProbeDriverRouting::new(decision, exhausted),
        );
    }
    if task_pin.is_some() || product_pin.is_some() {
        tracing::info!(
            work_item_id = %work_item_id,
            execution_kind = %kind,
            task_driver = ?task_pin,
            product_default_driver = ?product_pin,
            "dropping driver pin that fails the capability gate or design/investigation tier model \
             requirement for this execution kind; allocating among eligible drivers instead",
        );
    }
    let task_kind: TaskKind = task_kind.map_err(|err| {
        allocation_refused(format!(
            "driver_traffic_split: work item {work_item_id} has unrecognised kind {task_kind_raw:?} ({err}); \
             refusing to allocate a driver for a kind whose capability requirements this engine cannot resolve",
        ))
    })?;
    allocate_from_task_kind(
        conn,
        work_item_id,
        kind,
        task_kind,
        model_override,
        design_or_investigation_tier,
        probe,
    )
}

/// Coarse trial class for a launch. Compared against
/// [`boss_feature_flags::RouteTrialSpec::eligibility`] `classes`.
fn trial_launch_class(task_kind: &TaskKind, execution_kind: &ExecutionKind) -> Option<&'static str> {
    match (task_kind, execution_kind) {
        (TaskKind::Revision, _) | (_, ExecutionKind::RevisionImplementation) => Some("revision"),
        (
            TaskKind::Task | TaskKind::Chore | TaskKind::Followup | TaskKind::ProjectTask,
            ExecutionKind::TaskImplementation | ExecutionKind::ChoreImplementation,
        ) => Some("implementation"),
        _ => None,
    }
}

fn task_reasoning(conn: &Connection, task_id: &str) -> Result<Option<String>> {
    match conn.query_row("SELECT reasoning FROM tasks WHERE id=?1", [task_id], |row| {
        row.get::<_, Option<String>>(0)
    }) {
        Ok(value) => Ok(value.filter(|s| !s.is_empty())),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn trial_candidate_slug(spec: boss_feature_flags::RouteTrialSpec) -> &'static str {
    match spec.candidate {
        TrialCandidate::Driver(slug) | TrialCandidate::Model { driver: slug, .. } => slug,
    }
}

fn availability_hold(err: &anyhow::Error) -> bool {
    err.downcast_ref::<DriverAllocationWait>().is_some() || err.downcast_ref::<crate::DriverPacingSlotWait>().is_some()
}

/// Enrol an eligible family in the collected route trial, or `None` when the
/// trial is off, held, or the launch is out of spec.
fn trial_assignment(
    conn: &Connection,
    work_item_id: &str,
    kind: &ExecutionKind,
    task_kind: &TaskKind,
    eligible: &[&'static str],
) -> Result<Option<TrialAssignment>> {
    let Some(spec) = boss_feature_flags::route_trial_spec(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG) else {
        return Ok(None);
    };
    let mut on = Vec::new();
    for trial in boss_feature_flags::ROUTE_TRIAL_REGISTRY.iter() {
        if metadata_flag_on(conn, trial.key)? {
            on.push(trial.key);
        }
    }
    let flag = |name: &str| on.contains(&name);
    let state = boss_feature_flags::trial_state(boss_feature_flags::ROUTE_TRIAL_REGISTRY.as_slice(), spec.key, &flag);
    let Some(class) = trial_launch_class(task_kind, kind) else {
        return Ok(None);
    };
    if !spec.eligibility.classes.contains(&class) {
        return Ok(None);
    }
    let candidate = trial_candidate_slug(spec);
    if !eligible.contains(&candidate) {
        return Ok(None);
    }
    let family = crate::experiment_family_root(conn, kind, work_item_id)?;
    let reasoning = task_reasoning(conn, &family)?;
    // Unclassified roots dispatch as Standard; the trial names that same default.
    let reasoning = reasoning.as_deref().unwrap_or("standard");
    if !spec.eligibility.root.reasoning.is_empty() && !spec.eligibility.root.reasoning.contains(&reasoning) {
        return Ok(None);
    }
    let bucket = experiment_bucket(&family, spec.key);
    let Some(arm) = boss_feature_flags::assign_trial_arm(state, bucket, spec.treatment_buckets) else {
        return Ok(None);
    };
    Ok(Some(TrialAssignment { key: spec.key, arm }))
}

/// Send a treatment family to the trial candidate when that driver is
/// available. Credential and CLI admission holds keep treatment waiting.
/// Quota and pacing holds fall through to the ordinary split while recording
/// the treatment arm. Disabling the trial releases treatment holds. Overflow candidates are the
/// availability-filtered remainder, not the raw eligible list.
fn try_treatment_launch(
    conn: &Connection,
    work_item_id: &str,
    task_kind: &TaskKind,
    eligible: &[&'static str],
    model_override: Option<&str>,
    probe: Option<&str>,
    trial_key: &'static str,
) -> Result<Option<ProbeDriverRouting>> {
    let Some(spec) = boss_feature_flags::route_trial_spec(trial_key) else {
        return Ok(None);
    };
    let candidate = trial_candidate_slug(spec);
    let split = load_driver_traffic_split_conn(conn)?;
    match crate::driver_exhaustion::available_drivers_with_model(conn, &[candidate], probe, model_override) {
        Ok(filtered) if filtered.available.contains(&candidate) => {
            let overflow_candidates: Vec<_> = eligible.iter().copied().filter(|driver| *driver != candidate).collect();
            let (overflow_available, overflow_exhausted) = match crate::driver_exhaustion::available_drivers_with_model(
                conn,
                &overflow_candidates,
                probe,
                model_override,
            ) {
                Ok(available) => (available.available, available.exhausted),
                Err(err) if availability_hold(&err) => (
                    Vec::new(),
                    overflow_candidates.iter().map(|driver| (*driver).to_owned()).collect(),
                ),
                Err(err) => return Err(err),
            };
            let mut exhausted = filtered.exhausted;
            exhausted.extend(overflow_exhausted);
            let routing = ProbeDriverRouting::new(DriverDecision::trial(candidate, split), exhausted);
            Ok(Some(enforce_concurrency_limit(
                conn,
                work_item_id,
                Some(task_kind),
                &overflow_available,
                probe,
                routing,
            )?))
        }
        Ok(_) => Ok(None),
        Err(err)
            if err
                .downcast_ref::<DriverAllocationWait>()
                .is_some_and(|wait| wait.credentials || wait.admission.is_some()) =>
        {
            Err(err)
        }
        Err(err) if availability_hold(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Place unpinned work on the traffic split among drivers eligible for
/// `(task_kind, execution_kind)`. Shared by ordinary task-bound rows and
/// automation triage (which has no `tasks` row).
fn allocate_from_task_kind(
    conn: &Connection,
    work_item_id: &str,
    kind: ExecutionKind,
    task_kind: TaskKind,
    model_override: Option<&str>,
    design_or_investigation_tier: bool,
    probe: Option<&str>,
) -> Result<ProbeDriverRouting> {
    let bedrock_traffic = bedrock_traffic_allocation_enabled(conn)?;
    // Kill switch: off restores strict "zero means zero" routing, where a
    // sole capable driver is pinned only by the capability gate alone and
    // no zero-share fallback exists.
    let zero_share_capability_fallback = zero_share_capability_fallback_enabled(conn)?;
    let mut eligible = eligible_drivers_for(&task_kind, &kind, model_override, design_or_investigation_tier);
    // Both arms and treatment overflow use the same host-capable pool. A
    // family cannot enter a trial whose candidate has no enabled host.
    let host_capability_dropped = filter_by_enabled_hosts(conn, &mut eligible)?;
    // Applies to all three driver sets below. Were OpenRouter left in
    // `capable`, its share would suppress the zero-share fallback that CI and
    // conflict work depends on, and that work would be refused.
    let openrouter_allowed = openrouter_eligibility::allows(conn, work_item_id, &kind, &task_kind)?;
    if !openrouter_allowed {
        eligible.retain(|driver| *driver != DRIVER_SLUG_OPENROUTER);
    }
    let openrouter_ergo_allowed = openrouter_ergo_traffic_allowed(conn)?;
    if !openrouter_ergo_allowed {
        eligible.retain(|driver| *driver != DRIVER_SLUG_OPENROUTER_ERGO);
    }
    let trial = trial_assignment(conn, work_item_id, &kind, &task_kind, &eligible)?;
    if let Some(assignment) = trial
        .as_ref()
        .filter(|assignment| assignment.arm == ExperimentArm::Treatment)
        && let Some(routing) = try_treatment_launch(
            conn,
            work_item_id,
            &task_kind,
            &eligible,
            model_override,
            probe,
            assignment.key,
        )
        .map_err(|error| error.context(*assignment))?
    {
        return Ok(routing.with_trial(assignment.key, assignment.arm));
    }
    // Capability gate + launch availability alone, without the model/tier
    // filters. Used to tell a capability-stranded kind (every driver that
    // can do the work is at 0%) from a model/tier restriction that excludes
    // a funded driver.
    let mut launchable_capable = eligible_drivers_for(&task_kind, &kind, None, false);
    if !bedrock_traffic {
        eligible.retain(|driver| *driver != boss_protocol::DRIVER_SLUG_BEDROCK);
        launchable_capable.retain(|driver| *driver != boss_protocol::DRIVER_SLUG_BEDROCK);
    }
    // Inspect the capability gate alone: a model override, tier restriction,
    // disabled launch, or quota exhaustion must not turn ordinary work into
    // a pin to a zero-share driver. Never substitute an incapable driver.
    let registry = boss_engine_driver::DriverRegistry::shared();
    let mut capable =
        registry.eligible_drivers_for_kind(&task_kind, Some(&kind), &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER);
    include_ergo_if_bedrock_eligible(registry, &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER, &mut capable);
    if !openrouter_allowed {
        launchable_capable.retain(|driver| *driver != DRIVER_SLUG_OPENROUTER);
        capable.retain(|driver| *driver != DRIVER_SLUG_OPENROUTER);
    }
    if !openrouter_ergo_allowed {
        launchable_capable.retain(|driver| *driver != DRIVER_SLUG_OPENROUTER_ERGO);
        capable.retain(|driver| *driver != DRIVER_SLUG_OPENROUTER_ERGO);
    }
    if let Some(driver) = sole_capable_driver(&capable, &launchable_capable, &eligible, zero_share_capability_fallback)
    {
        let exhausted = crate::driver_exhaustion::available_drivers(conn, &[driver], probe)?.exhausted;
        return enforce_concurrency_limit(
            conn,
            work_item_id,
            Some(&task_kind),
            &[],
            probe,
            ProbeDriverRouting::new(DriverDecision::capability(driver), exhausted),
        )
        .map(|routing| stamp_trial(routing, trial));
    }
    let split = load_driver_traffic_split_conn(conn)?;
    let host_capability_exclusions: Vec<String> = host_capability_dropped
        .into_iter()
        .filter(|driver| split.share_for(driver).is_some_and(|share| share > 0))
        .map(host_capability_exclusion)
        .collect();
    let funded: Vec<_> = eligible
        .iter()
        .copied()
        .filter(|driver| split.driver_for_bucket_among(0, &[*driver]).is_ok())
        .collect();
    let (eligible, exhausted_drivers): (Vec<&'static str>, Vec<String>) = if funded.is_empty() {
        // A kind whose capable drivers all hold 0% would otherwise be
        // stranded while the split funds drivers that cannot do the work
        // (conflict resolution / CI remediation with claude=bedrock=0).
        // Fall back to the first capable eligible driver in bucket
        // order. The `capable` check keeps this from firing when a
        // funded driver is capability-eligible but excluded by a kill
        // switch, launch restriction, model override, or tier restriction:
        // those remain real zeroes for ordinary work.
        if let Some(driver) = zero_share_fallback_driver(
            split,
            &capable,
            &launchable_capable,
            &eligible,
            zero_share_capability_fallback,
        ) {
            let exhausted = crate::driver_exhaustion::available_drivers(conn, &[driver], probe)?.exhausted;
            return enforce_concurrency_limit(
                conn,
                work_item_id,
                Some(&task_kind),
                &[],
                probe,
                ProbeDriverRouting::new(DriverDecision::capability(driver), exhausted),
            )
            .map(|routing| stamp_trial(routing, trial));
        }
        (eligible, Vec::new())
    } else {
        let filtered = crate::driver_exhaustion::available_drivers_with_model(conn, &funded, probe, model_override)
            .map_err(|err| {
                if let Some(wait) = err.downcast_ref::<DriverAllocationWait>() {
                    let mut wait = wait.clone();
                    wait.split = Some(split);
                    anyhow::Error::new(wait)
                } else if let Some(slot_wait) = err.downcast_ref::<crate::DriverPacingSlotWait>() {
                    let mut slot_wait = slot_wait.clone();
                    slot_wait.split = Some(split);
                    anyhow::Error::new(slot_wait)
                } else {
                    err
                }
            })?;
        (filtered.available, filtered.exhausted)
    };
    let exclusions = split.zero_share_exclusions_among(&eligible);
    let share = allocate_among(split, work_item_id, &task_kind, &eligible).map_err(|err| {
        let mut parts = vec![err.to_string()];
        if !exclusions.is_empty() {
            parts.push(exclusions.join("; "));
        }
        if !host_capability_exclusions.is_empty() {
            parts.push(host_capability_exclusions.join("; "));
        }
        allocation_refused_with_split(parts.join("; "), split)
    })?;
    let (driver, model) = execution_target_for_share(share);
    let mut decision = DriverDecision::allocated(driver, split);
    decision.model = model;
    enforce_concurrency_limit(
        conn,
        work_item_id,
        Some(&task_kind),
        &eligible,
        probe,
        ProbeDriverRouting::new(decision, exhausted_drivers),
    )
    .map(|routing| stamp_trial(routing, trial))
}

/// When allocation (or a pin) chose a concurrency-capped driver (Kiro,
/// Bedrock, OpenRouter DeepSeek or OpenRouter Ergo) and its cap is full,
/// overflow unpinned Kiro, Bedrock and OpenRouter Ergo launches onto remaining
/// eligible uncapped drivers, else hold. Explicit pins and sole-capability
/// choices cannot overflow. OpenRouter DeepSeek work over its maximum still
/// waits, so its configured share is what runs there.
fn enforce_concurrency_limit(
    conn: &Connection,
    work_item_id: &str,
    task_kind: Option<&TaskKind>,
    overflow_eligible: &[&'static str],
    probe: Option<&str>,
    routing: ProbeDriverRouting,
) -> Result<ProbeDriverRouting> {
    let Some(driver) = routing.decision.driver.as_deref() else {
        return Ok(routing);
    };
    let is_ergo = driver == DRIVER_SLUG_OPENROUTER
        && routing
            .decision
            .model
            .as_deref()
            .and_then(boss_engine_driver::opencode::openrouter_models::find)
            .is_some_and(|def| def.spec.id == boss_engine_driver::opencode::openrouter_models::ERGO_MODEL);
    let capped_driver = match driver {
        DRIVER_SLUG_OPENROUTER if is_ergo => DRIVER_SLUG_OPENROUTER_ERGO,
        DRIVER_SLUG_OPENROUTER => DRIVER_SLUG_OPENROUTER,
        DRIVER_SLUG_KIRO => DRIVER_SLUG_KIRO,
        DRIVER_SLUG_BEDROCK => DRIVER_SLUG_BEDROCK,
        _ => return Ok(routing),
    };
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if !crate::kiro_concurrency::at_limit_for_driver(conn, capped_driver, probe, now)? {
        return Ok(routing);
    }
    let may_overflow = capped_driver != DRIVER_SLUG_OPENROUTER
        && (routing.decision.reason == REASON_ALLOCATION || routing.decision.reason == REASON_TRIAL);
    if may_overflow {
        let mut remaining = Vec::with_capacity(overflow_eligible.len());
        for &candidate in overflow_eligible {
            if candidate == capped_driver {
                continue;
            }
            if !crate::kiro_concurrency::at_limit_for_driver(conn, candidate, probe, now)? {
                remaining.push(candidate);
            }
        }
        if let Some(kind) = task_kind
            && let Ok(overflow_share) = allocate_among(
                routing.decision.split_at_decision.unwrap_or_default(),
                work_item_id,
                kind,
                &remaining,
            )
        {
            let split = routing.decision.split_at_decision.unwrap_or_default();
            let (overflow_driver, overflow_model) = execution_target_for_share(overflow_share);
            let mut decision = DriverDecision::allocation_overflow(overflow_driver, split);
            decision.model = overflow_model;
            return Ok(ProbeDriverRouting::with_overflow(
                decision,
                routing.exhausted_drivers,
                capped_driver,
            ));
        }
    }
    Err(crate::kiro_concurrency::wait_for_headroom_for(capped_driver, routing.decision.split_at_decision, now).into())
}

/// Place `work_item_id` on `split`'s bucket line restricted to `eligible`,
/// or fail loudly.
///
/// `hash_bucket` is in `[0, 100)`, and
/// [`DriverTrafficSplit::driver_for_bucket_among`] partitions that space
/// into half-open intervals sized by the shares the eligible drivers hold
/// *relative to each other* — so an eligible driver at 0 owns an empty
/// interval and is literally unreachable, an ineligible one is not on the
/// line at all, and there is no rounding gap or off-by-one leakage between
/// them.
///
/// Split out from [`decide_execution_driver`] so the failure paths (nothing
/// eligible; everything eligible at 0) are exercisable with a restricted
/// eligible set. The dedicated design/investigation tier is one real producer:
/// it excludes Grok even though Grok clears the capability gate.
fn allocate_among(
    split: DriverTrafficSplit,
    work_item_id: &str,
    kind: &TaskKind,
    eligible: &[&'static str],
) -> Result<&'static str> {
    split
        .driver_for_bucket_among(hash_bucket(work_item_id), eligible)
        .map_err(|err| {
            tracing::error!(
                work_item_id,
                %kind,
                ?eligible,
                ?split,
                %err,
                "driver_traffic_split: cannot allocate a driver for this work item",
            );
            allocation_refused(format!(
                "driver_traffic_split: cannot allocate a driver for work item {work_item_id} (kind {kind}): {err}"
            ))
        })
}

/// Decide and persist the driver for a newly inserted execution, including
/// the `work_executions.driver` stamp so a pre-start failure still lists
/// under `--driver`. Allocation refusals stay on this row instead of
/// rolling back the insert.
pub(crate) fn record_allocated_driver_at_insert(
    conn: &Connection,
    execution_id: &str,
    work_item_id: &str,
    kind: ExecutionKind,
    now: &str,
) -> Result<()> {
    record_allocated_driver(conn, execution_id, work_item_id, kind, now, true)
}

/// Record routing for a resume whose retry timing is owned by its recovery path.
pub(crate) fn record_allocated_driver_for_resume(
    conn: &Connection,
    execution_id: &str,
    work_item_id: &str,
    kind: ExecutionKind,
    now: &str,
) -> Result<()> {
    record_allocated_driver(conn, execution_id, work_item_id, kind, now, false)
}

fn record_allocated_driver(
    conn: &Connection,
    execution_id: &str,
    work_item_id: &str,
    kind: ExecutionKind,
    now: &str,
    park: bool,
) -> Result<()> {
    let routing = match decide_execution_driver_for_probe(conn, work_item_id, kind, Some(execution_id)) {
        Ok(routing) => routing,
        Err(err) if err.is::<DriverAllocationWait>() => {
            let wait = err.downcast_ref::<DriverAllocationWait>().unwrap();
            if park {
                crate::driver_exhaustion::park_allocation(conn, execution_id, wait)?;
            }
            stamp_trial(
                ProbeDriverRouting::new(DriverDecision::allocation_wait(wait.split), wait.drivers.clone()),
                err.downcast_ref::<TrialAssignment>().copied(),
            )
        }
        Err(err) if err.downcast_ref::<DriverAllocationRefused>().is_some() => {
            tracing::warn!(
                execution_id,
                work_item_id,
                error = %format!("{err:#}"),
                "driver allocation refused at insert; recording the refusal so dispatch fails this execution visibly",
            );
            ProbeDriverRouting::new(
                DriverDecision::allocation_failed(
                    err.downcast_ref::<DriverAllocationRefused>()
                        .and_then(|refused| refused.split_at_decision),
                ),
                Vec::new(),
            )
        }
        Err(err) => return Err(err),
    };
    record_execution_driver_decision_with_overflow(conn, execution_id, work_item_id, now, &routing)?;
    crate::route_shadow::mark_decision(conn, execution_id);
    Ok(())
}

/// Persist `decision` in the transaction that inserts or claims the
/// execution, and refresh it if launch composition finds changed inputs.
/// This durable record also routes subsequent worker hook events.
///
/// `exhausted_drivers` is the set this decision actually skipped, so the
/// audit row names the same exclusions the routing used.
pub(crate) fn record_execution_driver_decision(
    conn: &Connection,
    execution_id: &str,
    work_item_id: &str,
    decision: &DriverDecision,
    now: &str,
    exhausted_drivers: &[String],
) -> Result<bool> {
    record_execution_driver_decision_with_overflow(
        conn,
        execution_id,
        work_item_id,
        now,
        &ProbeDriverRouting::new(decision.clone(), exhausted_drivers.to_vec()),
    )
}

/// Returns `true` when the row was inserted or any of `(driver, reason,
/// split_at_decision)` changed from the previous row for `execution_id`.
pub(crate) fn record_execution_driver_decision_with_overflow(
    conn: &Connection,
    execution_id: &str,
    work_item_id: &str,
    now: &str,
    routing: &ProbeDriverRouting,
) -> Result<bool> {
    let decision = &routing.decision;
    let split_json = {
        let mut snapshot = match decision.split_at_decision {
            Some(split) => serde_json::to_value(split)?,
            None if routing.trial_key.is_some() || decision.reason == REASON_ALLOCATION_OVERFLOW => {
                serde_json::json!({})
            }
            None => serde_json::Value::Null,
        };
        if !snapshot.is_null() {
            if let Some(split) = decision.split_at_decision {
                let mut exclusions = split.zero_share_exclusions();
                let now = boss_engine_utils::epoch_time::now_epoch_secs();
                let entries = crate::driver_exhaustion::effective_exhaustion(conn)?;
                let refusals = crate::driver_cli_admission::refusals(conn)?;
                if traffic_split_host_capability_enabled(conn)?
                    && let Some(hosted) = crate::host_storage::hosted_drivers_on_enabled_hosts(conn)?
                {
                    for driver in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
                        if split.share_for(driver).is_some_and(|share| share > 0) && !hosted.contains(driver) {
                            exclusions.push(host_capability_exclusion(driver));
                        }
                    }
                }
                for driver in &routing.exhausted_drivers {
                    if let Some(reason) = refusals.get(driver) {
                        exclusions.push(format!("{driver}: CLI admission refused: {reason}"));
                    }
                    if driver == DRIVER_SLUG_BEDROCK {
                        let budget = crate::bedrock_budget::evaluate(conn, now);
                        if budget.held {
                            exclusions.push(format!(
                                "{driver}: {}",
                                budget.reason.as_deref().unwrap_or("monthly dollar limit reached")
                            ));
                        }
                    }
                    if driver == DRIVER_SLUG_OPENROUTER || driver == DRIVER_SLUG_OPENROUTER_ERGO {
                        let budget =
                            crate::openrouter_budget::evaluate(conn, now, crate::openrouter_budget::WeekZone::Local);
                        if budget.held {
                            exclusions.push(format!(
                                "{driver}: {}",
                                budget.reason.as_deref().unwrap_or("weekly dollar limit reached")
                            ));
                        }
                    }
                    if let Some(until) = crate::driver_exhaustion::driver_blocking_until(&entries, driver, None, now) {
                        exclusions.push(format!(
                            "{driver}: quota exhausted until {}",
                            boss_engine_utils::iso8601::format_epoch_iso8601(until)
                        ));
                    }
                }
                snapshot["exclusions"] = serde_json::to_value(exclusions)?;
            }
            if let (Some(key), Some(arm)) = (routing.trial_key, routing.trial_arm) {
                snapshot["trial_key"] = serde_json::json!(key);
                snapshot["trial_arm"] = serde_json::json!(arm);
            }
            if decision.reason == REASON_ALLOCATION_OVERFLOW {
                match routing.overflow_from {
                    Some(DRIVER_SLUG_BEDROCK) => {
                        snapshot["bedrock_overflow"] = serde_json::json!(true);
                        snapshot["overflow_from"] = serde_json::json!(DRIVER_SLUG_BEDROCK);
                    }
                    Some(other) => {
                        if other == DRIVER_SLUG_KIRO {
                            snapshot["kiro_overflow"] = serde_json::json!(true);
                        }
                        snapshot["overflow_from"] = serde_json::json!(other);
                    }
                    None => {
                        snapshot["kiro_overflow"] = serde_json::json!(true);
                    }
                }
            }
            Some(serde_json::to_string(&snapshot)?)
        } else {
            None
        }
    };
    let previous: Option<(Option<String>, String, Option<String>)> = conn
        .query_row(
            "SELECT driver, reason, split_at_decision
               FROM execution_driver_decisions
              WHERE execution_id = ?1",
            [execution_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let changed = match previous {
        None => true,
        Some((prev_driver, prev_reason, prev_split)) => {
            prev_driver != decision.driver || prev_reason != decision.reason || prev_split != split_json
        }
    };
    conn.execute(
        "INSERT INTO execution_driver_decisions
            (execution_id, work_item_id, driver, reason, split_at_decision, created_at, model)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(execution_id) DO UPDATE SET
            work_item_id = excluded.work_item_id,
            driver = excluded.driver,
            reason = excluded.reason,
            split_at_decision = excluded.split_at_decision,
            created_at = excluded.created_at,
            model = COALESCE(
                excluded.model,
                CASE WHEN (SELECT model FROM work_executions WHERE id = excluded.execution_id) IS NOT NULL
                     THEN execution_driver_decisions.model
                     ELSE NULL
                END
            )",
        params![
            execution_id,
            work_item_id,
            decision.driver,
            decision.reason,
            split_json,
            now,
            decision.model,
        ],
    )?;
    stamp_allocated_driver(conn, execution_id, decision)?;
    Ok(changed)
}

/// Keep unlaunched execution identity in sync with allocation, including withdrawal.
/// A successful launch freezes identity by recording a non-empty model.
pub(crate) fn stamp_allocated_driver(conn: &Connection, execution_id: &str, decision: &DriverDecision) -> Result<()> {
    let driver = decision.driver.as_deref().filter(|driver| !driver.is_empty());
    conn.execute(
        "UPDATE work_executions SET driver = ?2
         WHERE id = ?1 AND (model IS NULL OR model = '') AND driver IS NOT ?2",
        params![execution_id, driver],
    )?;
    Ok(())
}

pub(crate) mod sol_selection {
    //! Durable automatic model decisions; independent of mutable task classification.
    use crate::*;
    use boss_engine_effort::sol::{DEFAULT_SOL_PERCENTAGE, SOL_MODEL, use_sol};

    /// Statuses that mean the worker itself failed. Cancellation, supersession
    /// and post-crash orphan recovery are operator or engine events, so they
    /// never push work off Sol.
    const FAILURE_STATUSES: &str = "'failed','abandoned'";

    #[work_db_boundary::instrument]
    impl WorkDb {
        pub fn get_codex_sol_percentage(&self) -> Result<u8> {
            let conn = self.connect()?;
            percentage(&conn)
        }

        pub fn set_codex_sol_percentage(&self, value: u8) -> Result<u8> {
            anyhow::ensure!(value <= 100, "Codex Sol percentage must be between 0 and 100");
            self.connect()?.execute(
                "INSERT INTO metadata(key,value) VALUES ('codex_sol_percentage',?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [value.to_string()],
            )?;
            Ok(value)
        }

        /// Idempotent across compose retries and restarts. The draw is namespaced
        /// separately from the work-item driver split and stored with its threshold.
        ///
        /// A stored decision is only reused where it still describes this
        /// launch: an `ineligible` row is redrawn once the work becomes
        /// eligible, and a Sol draw for an execution that never launched is
        /// redrawn so a lowered share (or a failed preflight followed by a 0%
        /// setting) takes effect on pre-start retries.
        pub fn select_codex_sol_model(
            &self,
            execution_id: &str,
            eligible: bool,
            current_model: &str,
        ) -> Result<String> {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
            let percentage = percentage(&tx)?;
            // A failed run also counts: some recovery paths reuse an execution row.
            // A durable prior failure never clears when a later Astra retry succeeds.
            let escalated: bool = tx.query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM sol_failed_work_items WHERE work_item_id=?1) OR EXISTS (
                SELECT 1 FROM work_executions e
                WHERE e.work_item_id=?1 AND e.model=?2
                  AND (e.status IN ({FAILURE_STATUSES})
                       OR e.run_undeclared_at IS NOT NULL
                       OR e.run_done_outcome='blocked'
                       OR EXISTS (SELECT 1 FROM work_runs r WHERE r.execution_id=e.id
                           AND r.status IN ({FAILURE_STATUSES})))
            )"
                ),
                params![execution.work_item_id, SOL_MODEL],
                |row| row.get(0),
            )?;
            let stored = tx
                .query_row(
                    "SELECT arm, selected_model FROM execution_sol_decisions WHERE execution_id=?1",
                    [execution_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            if let Some((arm, model)) = stored {
                let stale_ineligible = arm == "ineligible" && eligible;
                let unlaunched_sol = model == SOL_MODEL && execution.model.is_none();
                if !stale_ineligible && !unlaunched_sol {
                    // A stored model is meaningless once the work is ineligible
                    // (e.g. an override was added or cleared since).
                    if !eligible {
                        return Ok(current_model.to_owned());
                    }
                    if model == SOL_MODEL && escalated {
                        tx.execute(
                            "UPDATE execution_sol_decisions SET selected_model=?2,escalated=1 WHERE execution_id=?1",
                            params![execution_id, current_model],
                        )?;
                        tx.commit()?;
                        return Ok(current_model.to_owned());
                    }
                    return Ok(model);
                }
                tx.execute(
                    "DELETE FROM execution_sol_decisions WHERE execution_id=?1",
                    [execution_id],
                )?;
            }
            let bucket = super::hash_bucket(&format!("codex-sol:{execution_id}"));
            let sol = use_sol(eligible, escalated, bucket, percentage);
            let selected = if sol { SOL_MODEL } else { current_model };
            let arm = if !eligible {
                "ineligible"
            } else if sol {
                "sol"
            } else {
                "astra"
            };
            tx.execute(
                "INSERT INTO execution_sol_decisions VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![execution_id, eligible, bucket, percentage, escalated, arm, selected],
            )?;
            if eligible && execution.kind != ExecutionKind::AutomationTriage {
                enroll(&tx, &execution.work_item_id)?;
            }
            tx.commit()?;
            Ok(selected.to_owned())
        }
    }

    /// Open the family's outcome row and remember the PR head already
    /// published, so the first head pushed afterwards (while the enrolled
    /// worker is still running, or later) is the one CI is judged on.
    fn enroll(conn: &Connection, work_item_id: &str) -> Result<()> {
        let root = crate::chain_helpers::chain_root(conn, work_item_id)?;
        let head: Option<String> = conn
            .query_row("SELECT pr_head_sha FROM tasks WHERE id=?1", [&root], |r| r.get(0))
            .optional()?
            .flatten();
        conn.execute(
            "INSERT INTO sol_pr_outcomes(work_item_id,baseline_head) VALUES (?1,?2)
             ON CONFLICT(work_item_id) DO UPDATE SET baseline_head=excluded.baseline_head
             WHERE first_head IS NULL",
            params![root, head],
        )?;
        Ok(())
    }

    /// Idempotently stamp the family's merge time; a no-op for families that
    /// never enrolled. Shared by the merge poller and the worker-completion
    /// path that finds its PR already merged.
    pub(crate) fn record_merge(conn: &Connection, work_item_id: &str, now: &str) -> Result<()> {
        crate::family_outcomes::ledger_record_merge(conn, "sol_pr_outcomes", work_item_id, now)
    }

    fn percentage(conn: &Connection) -> Result<u8> {
        let raw: Option<String> = conn
            .query_row("SELECT value FROM metadata WHERE key='codex_sol_percentage'", [], |r| {
                r.get(0)
            })
            .optional()?;
        let value = raw
            .map(|v| v.parse::<u8>())
            .transpose()?
            .unwrap_or(DEFAULT_SOL_PERCENTAGE);
        anyhow::ensure!(value <= 100, "persisted Codex Sol percentage must be between 0 and 100");
        Ok(value)
    }

    /// Record only the first head published after enrollment and that head's
    /// first terminal CI result, independent of whether the enrolled worker has
    /// finished. A later head or CI rerun cannot turn a failed first attempt
    /// into a success, and the head that existed at enrollment never counts.
    /// Families that never enrolled have no outcome row, so this is two cheap
    /// primary-key updates for them.
    pub(crate) fn observe_ci(conn: &Connection, item: &str, head: Option<&str>, state: &str) -> Result<()> {
        crate::family_outcomes::ledger_observe_ci(conn, "sol_pr_outcomes", item, head, state)
    }

    /// Reuse the indexed review-family walk, including tombstoned revisions.
    pub(crate) fn family_cte() -> String {
        crate::family_outcomes::family_cte("?1")
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
        use boss_engine_effort::sol::ASTRA_MODEL;

        #[test]
        fn setting_and_draw_are_durable_and_zero_preserves_the_existing_model() {
            let (_dir, db) = open_db();
            assert_eq!(db.get_codex_sol_percentage().unwrap(), 100);
            assert!(db.set_codex_sol_percentage(101).is_err());
            let product = create_product(&db);
            let task = create_test_chore(&db, &product, "selection");
            let execution = create_ready_chore_execution(&db, &task.id);
            db.set_codex_sol_percentage(0).unwrap();
            assert_eq!(
                db.select_codex_sol_model(&execution.id, true, ASTRA_MODEL).unwrap(),
                ASTRA_MODEL
            );
            db.set_codex_sol_percentage(100).unwrap();
            assert_eq!(
                db.select_codex_sol_model(&execution.id, true, ASTRA_MODEL).unwrap(),
                ASTRA_MODEL
            );
            let conn = db.connect().unwrap();
            let (eligible, threshold, bucket, arm): (bool, u8, u8, String) = conn
                .query_row(
                    "SELECT eligible,percentage,bucket,arm FROM execution_sol_decisions WHERE execution_id=?1",
                    [&execution.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert!(eligible);
            assert_eq!(threshold, 0);
            assert_eq!(
                bucket,
                crate::driver_allocation::hash_bucket(&format!("codex-sol:{}", execution.id))
            );
            assert_eq!(arm, "astra");
            drop(conn);
            let other = create_test_chore(&db, &product, "other driver");
            let other_execution = create_ready_chore_execution(&db, &other.id);
            assert_eq!(
                db.select_codex_sol_model(&other_execution.id, false, "opus").unwrap(),
                "opus"
            );
        }

        #[test]
        fn worker_failure_states_escalate_permanently_for_the_same_item() {
            for status in ["failed", "abandoned"] {
                let (_dir, db) = open_db();
                let product = create_product(&db);
                let task = create_test_chore(&db, &product, status);
                db.set_codex_sol_percentage(100).unwrap();
                let first = create_ready_chore_execution(&db, &task.id);
                assert_eq!(
                    db.select_codex_sol_model(&first.id, true, ASTRA_MODEL).unwrap(),
                    SOL_MODEL
                );
                db.record_execution_launch_config(&first.id, "codex", SOL_MODEL, None)
                    .unwrap();
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET status=?2 WHERE id=?1",
                        params![first.id, status],
                    )
                    .unwrap();
                assert_eq!(
                    db.select_codex_sol_model(&first.id, true, ASTRA_MODEL).unwrap(),
                    ASTRA_MODEL
                );
                // Rearming the original row must not erase its failure history.
                db.connect()
                    .unwrap()
                    .execute("UPDATE work_executions SET status='completed' WHERE id=?1", [&first.id])
                    .unwrap();
                let second = create_ready_chore_execution(&db, &task.id);
                assert_eq!(
                    db.select_codex_sol_model(&second.id, true, ASTRA_MODEL).unwrap(),
                    ASTRA_MODEL,
                    "{status}"
                );
                db.record_execution_launch_config(&second.id, "codex", ASTRA_MODEL, None)
                    .unwrap();
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET status='completed' WHERE id=?1",
                        [&second.id],
                    )
                    .unwrap();
                let third = create_ready_chore_execution(&db, &task.id);
                assert_eq!(
                    db.select_codex_sol_model(&third.id, true, ASTRA_MODEL).unwrap(),
                    ASTRA_MODEL
                );
                let unrelated = create_test_chore(&db, &product, "unrelated");
                let other = create_ready_chore_execution(&db, &unrelated.id);
                assert_eq!(
                    db.select_codex_sol_model(&other.id, true, ASTRA_MODEL).unwrap(),
                    SOL_MODEL
                );
            }
        }

        #[test]
        fn operator_and_recovery_states_do_not_escalate() {
            for status in ["cancelled", "orphaned"] {
                let (_dir, db) = open_db();
                let task = create_test_chore(&db, create_product(&db), status);
                db.set_codex_sol_percentage(100).unwrap();
                let first = create_ready_chore_execution(&db, &task.id);
                db.select_codex_sol_model(&first.id, true, ASTRA_MODEL).unwrap();
                db.record_execution_launch_config(&first.id, "codex", SOL_MODEL, None)
                    .unwrap();
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET status=?2 WHERE id=?1",
                        params![first.id, status],
                    )
                    .unwrap();
                let second = create_ready_chore_execution(&db, &task.id);
                assert_eq!(
                    db.select_codex_sol_model(&second.id, true, ASTRA_MODEL).unwrap(),
                    SOL_MODEL,
                    "{status}"
                );
            }
        }

        #[test]
        fn stale_ineligible_decision_is_redrawn_not_reapplied() {
            let (_dir, db) = open_db();
            let task = create_test_chore(&db, create_product(&db), "override cleared");
            db.set_codex_sol_percentage(0).unwrap();
            let execution = create_ready_chore_execution(&db, &task.id);
            assert_eq!(
                db.select_codex_sol_model(&execution.id, false, "custom-override")
                    .unwrap(),
                "custom-override"
            );
            // The override is gone: the stored override model must not come back.
            assert_eq!(
                db.select_codex_sol_model(&execution.id, true, ASTRA_MODEL).unwrap(),
                ASTRA_MODEL
            );
            let arm: String = db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT arm FROM execution_sol_decisions WHERE execution_id=?1",
                    [&execution.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(arm, "astra");
            // And an eligible row never leaks its model into a now-ineligible launch.
            assert_eq!(
                db.select_codex_sol_model(&execution.id, false, "custom-override")
                    .unwrap(),
                "custom-override"
            );
        }

        #[test]
        fn unlaunched_sol_draw_follows_a_lowered_share_but_a_launched_one_is_durable() {
            let (_dir, db) = open_db();
            let task = create_test_chore(&db, create_product(&db), "preflight failed");
            db.set_codex_sol_percentage(100).unwrap();
            let execution = create_ready_chore_execution(&db, &task.id);
            assert_eq!(
                db.select_codex_sol_model(&execution.id, true, ASTRA_MODEL).unwrap(),
                SOL_MODEL
            );
            // The launch failed before a model was recorded; the operator sets 0%.
            db.set_codex_sol_percentage(0).unwrap();
            assert_eq!(
                db.select_codex_sol_model(&execution.id, true, ASTRA_MODEL).unwrap(),
                ASTRA_MODEL
            );

            let launched = create_ready_chore_execution(&db, &task.id);
            db.set_codex_sol_percentage(100).unwrap();
            assert_eq!(
                db.select_codex_sol_model(&launched.id, true, ASTRA_MODEL).unwrap(),
                SOL_MODEL
            );
            db.record_execution_launch_config(&launched.id, "codex", SOL_MODEL, None)
                .unwrap();
            db.set_codex_sol_percentage(0).unwrap();
            assert_eq!(
                db.select_codex_sol_model(&launched.id, true, ASTRA_MODEL).unwrap(),
                SOL_MODEL
            );
        }

        fn set_head_and_state(db: &WorkDb, task: &str, head: &str) {
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET pr_head_sha=?2 WHERE id=?1", params![task, head])
                .unwrap();
        }

        fn first_ci(db: &WorkDb, task: &str) -> Option<String> {
            db.connect()
                .unwrap()
                .query_row(
                    "SELECT first_ci FROM sol_pr_outcomes WHERE work_item_id=?1",
                    [task],
                    |r| r.get(0),
                )
                .unwrap()
        }

        #[test]
        fn first_ci_failure_is_kept_while_the_worker_is_live_and_after_reruns() {
            let (_dir, db) = open_db();
            let task = create_test_chore(&db, create_product(&db), "live ci");
            db.set_codex_sol_percentage(100).unwrap();
            set_head_and_state(&db, &task.id, "before");
            let execution = create_ready_chore_execution(&db, &task.id);
            db.select_codex_sol_model(&execution.id, true, ASTRA_MODEL).unwrap();
            db.record_execution_launch_config(&execution.id, "codex", SOL_MODEL, None)
                .unwrap();
            let observe = |head: &str, state: &str| {
                let conn = db.connect().unwrap();
                observe_ci(&conn, &task.id, Some(head), state).unwrap();
            };
            // The execution is still running (no pr_head_after yet); the head
            // that predates enrollment never counts.
            observe("before", "success");
            assert_eq!(first_ci(&db, &task.id), None);
            observe("first", "in_progress");
            observe("first", "fail");
            // A rerun on the same head, or a fix on a new head, cannot rewrite it.
            observe("first", "success");
            observe("fix", "success");
            assert_eq!(first_ci(&db, &task.id).as_deref(), Some("fail"));
        }

        #[test]
        fn families_that_never_enrolled_record_nothing() {
            let (_dir, db) = open_db();
            let task = create_test_chore(&db, create_product(&db), "ineligible");
            let execution = create_ready_chore_execution(&db, &task.id);
            db.select_codex_sol_model(&execution.id, false, ASTRA_MODEL).unwrap();
            let conn = db.connect().unwrap();
            observe_ci(&conn, &task.id, Some("head"), "fail").unwrap();
            let rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM sol_pr_outcomes", [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, 0);
        }

        #[test]
        fn undeclared_exit_escalates_but_a_successful_sol_run_does_not() {
            for undeclared in [false, true] {
                let (_dir, db) = open_db();
                let task = create_test_chore(&db, create_product(&db), "exit");
                db.set_codex_sol_percentage(100).unwrap();
                let first = create_ready_chore_execution(&db, &task.id);
                db.select_codex_sol_model(&first.id, true, ASTRA_MODEL).unwrap();
                db.record_execution_launch_config(&first.id, "codex", SOL_MODEL, None)
                    .unwrap();
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET status='completed',run_undeclared_at=?2 WHERE id=?1",
                        params![first.id, undeclared.then_some("1")],
                    )
                    .unwrap();
                let second = create_ready_chore_execution(&db, &task.id);
                assert_eq!(
                    db.select_codex_sol_model(&second.id, true, ASTRA_MODEL).unwrap(),
                    if undeclared { ASTRA_MODEL } else { SOL_MODEL }
                );
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod levels_tests;

#[cfg(test)]
mod launch_tests;

#[cfg(test)]
mod openrouter_ergo_tests;
#[cfg(test)]
mod openrouter_limit_tests;
#[cfg(test)]
mod openrouter_share_tests;
#[cfg(test)]
mod trial_tests;

#[cfg(test)]
mod capability_tests;

#[cfg(test)]
mod host_capability_tests;
