use std::path::PathBuf;

use serde::Deserialize;

use crate::app::CubeError;

#[cfg(test)]
std::thread_local! {
    static TEST_CONFIG_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_config_dir(dir: Option<PathBuf>) -> Option<PathBuf> {
    TEST_CONFIG_DIR.with(|slot| slot.replace(dir))
}

pub fn config_dir() -> Result<PathBuf, CubeError> {
    #[cfg(test)]
    if let Some(path) = TEST_CONFIG_DIR.with(|slot| slot.borrow().clone()) {
        return Ok(path);
    }
    if let Some(path) = std::env::var_os("CUBE_CONFIG_DIR") {
        return Ok(PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(path).join("cube"));
    }
    let home = std::env::var_os("HOME")
        .ok_or_else(|| CubeError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "HOME is not set")))?;
    Ok(PathBuf::from(home).join(".config").join("cube"))
}

pub fn config_file_path() -> Result<PathBuf, CubeError> {
    Ok(config_dir()?.join("cube.toml"))
}

/// A user-configured rule that turns a bare `<reponame>` into a clone URL
/// (and optionally a bespoke clone command). Resolvers keep cube ignorant of
/// any particular hosting setup: LinkedIn's `mint`, a corporate GitHub org,
/// etc. all live in the user's config rather than the cube binary.
#[derive(Debug, Clone, Deserialize)]
pub struct RepoResolver {
    /// Human label, surfaced in errors and `cube repo` provenance.
    pub name: String,
    /// Origin URL template. `{name}` is replaced with the resolved
    /// `<reponame>`; the result is recorded as the repo's origin.
    pub origin_pattern: String,
    /// Optional clone command template. When present, the `{name}`-substituted
    /// string is run (in the workspace pool root) in place of `jj git clone`.
    #[serde(default)]
    pub clone_command: Option<String>,
}

impl RepoResolver {
    /// Substitute `{name}` into `origin_pattern`. Returns `None` when the
    /// pattern would yield an empty string (a misconfigured resolver), so the
    /// caller can keep walking the chain.
    pub fn resolve_origin(&self, name: &str) -> Option<String> {
        let url = self.origin_pattern.replace("{name}", name);
        if url.trim().is_empty() { None } else { Some(url) }
    }

    /// The `{name}`-substituted clone command, if this resolver declares one.
    pub fn resolve_clone_command(&self, name: &str) -> Option<String> {
        self.clone_command.as_ref().map(|cmd| cmd.replace("{name}", name))
    }
}

/// Default retention window for a free workspace that is being withheld from
/// the pool because it is unhealthy (dirty, conflicted, or quarantined),
/// before pool GC salvages its work and reclaims it.
///
/// **24 hours, down from 5 days.** The old threshold provably never fired:
/// across a pool of 106 withheld workspaces the oldest had been retained 4.2
/// days (p50 1.3 days), so retention was in practice unbounded while the
/// effective free pool collapsed from 173 to 3 and dispatch started timing
/// out. A threshold that the steady state never reaches is not a threshold.
///
/// Why 24 hours specifically:
///
/// - It matches cube's own lease TTL (`DEFAULT_LEASE_TTL_SECS`, 24h). A
///   holder that has not come back within a day is already presumed dead by
///   cube's clock; retention of that holder's leftovers should not outlive
///   the lease that produced them.
/// - The pool degrades from healthy to all-dirty within hours at the observed
///   dispatch rate (259 leases per audit window, 29 of the last 60 minting
///   fresh workspaces), so anything measured in days is far outside the loop
///   it needs to close.
/// - Expiry is non-destructive: the work is salvaged to a durable record
///   first (see [`crate::app`]'s salvage module), so a shorter window costs
///   findability, not data.
/// - It is the human window too. Someone who has not gone back to yesterday's
///   crashed worker by the next day re-runs the task; they do not resume the
///   tree.
///
/// Override with `[unhealthy-gc] max-age-hours` (or `max-age-days`) in
/// `cube.toml`, or the `CUBE_UNHEALTHY_GC_MAX_AGE_HOURS` /
/// `CUBE_UNHEALTHY_GC_MAX_AGE_DAYS` environment variables.
pub const DEFAULT_UNHEALTHY_GC_MAX_AGE_HOURS: u64 = 24;

const SECS_PER_HOUR: i64 = 3_600;
const HOURS_PER_DAY: u64 = 24;

/// Controls the time-bounded reclaim of free workspaces that have been
/// continuously unhealthy (dirty, conflicted, or quarantined) for too long.
///
/// All unhealthy states share the same threshold. The struct is designed so a
/// separate, more-aggressive threshold for one of them can be added as a new
/// optional field later without a schema/redesign.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UnhealthyGcConfig {
    /// How many hours a free workspace can be retained while unhealthy before
    /// pool GC salvages and resets it. Takes precedence over
    /// [`Self::max_age_days`]. Defaults to
    /// [`DEFAULT_UNHEALTHY_GC_MAX_AGE_HOURS`].
    #[serde(rename = "max-age-hours")]
    pub max_age_hours: Option<u64>,
    /// Day-granularity form of [`Self::max_age_hours`], kept so existing
    /// `cube.toml` files keep working. Retention is now tuned in hours, so
    /// this is the coarse alias rather than the primary knob.
    #[serde(rename = "max-age-days")]
    pub max_age_days: Option<u64>,
}

impl UnhealthyGcConfig {
    /// Returns the configured retention window in seconds.
    ///
    /// Precedence, most specific first: `CUBE_UNHEALTHY_GC_MAX_AGE_HOURS`,
    /// `CUBE_UNHEALTHY_GC_MAX_AGE_DAYS`, `max-age-hours`, `max-age-days`,
    /// then [`DEFAULT_UNHEALTHY_GC_MAX_AGE_HOURS`].
    pub fn max_age_secs(&self) -> i64 {
        let env_u64 = |key: &str| std::env::var(key).ok().and_then(|v| v.parse::<u64>().ok());
        let hours = env_u64("CUBE_UNHEALTHY_GC_MAX_AGE_HOURS")
            .or_else(|| env_u64("CUBE_UNHEALTHY_GC_MAX_AGE_DAYS").map(|d| d.saturating_mul(HOURS_PER_DAY)))
            .or(self.max_age_hours)
            .or_else(|| self.max_age_days.map(|d| d.saturating_mul(HOURS_PER_DAY)))
            .unwrap_or(DEFAULT_UNHEALTHY_GC_MAX_AGE_HOURS);
        (hours as i64).saturating_mul(SECS_PER_HOUR)
    }
}

/// Default per-repo high-water mark for *free* workspaces.
///
/// The pool has no cap on total workspaces and never will — a lease for a
/// reachable repo always succeeds, and admission control is deliberately not
/// how cube bounds disk (see [`PoolConfig`]). This mark is a GC target, not a
/// gate: when a repo holds more free workspaces than this, pool GC trims the
/// surplus back down to it. Leased workspaces do not count toward it and are
/// never touched by it.
///
/// Twenty is sized off the observed steady state rather than the pathological
/// one. The pool that triggered this work had grown to 520 mono workspaces,
/// but the manual cleanup that recovered the machine left 51 across *three*
/// repos and dispatch continued to work; peak concurrent leases observed was
/// 35, of which 30 were orphans with no live agent. Twenty free per repo is
/// therefore several times the warm capacity real dispatch draws on, while
/// making a 500-entry pool structurally impossible.
pub const DEFAULT_MAX_FREE_WORKSPACES: usize = 20;

/// How long a workspace must have been idle before the *routine* pool GC pass
/// will reclaim its build-artifact trees.
///
/// Compaction costs the next lease a cold build, so a workspace released
/// minutes ago — and likely to be re-leased within the hour — keeps its cache.
/// Six hours is well past the point where an incremental cache is still worth
/// much (`main` has moved, dependencies with it) and well short of the 24h
/// retention TTL. The urgent, disk-pressure pass ignores this window entirely:
/// when the volume is near exhaustion a cold build is unambiguously cheaper
/// than a full disk.
pub const DEFAULT_COMPACT_IDLE_HOURS: u64 = 6;

/// Absolute free-space floor below which a lease triggers reclamation.
///
/// 20 GiB is roughly one fully-built mono workspace (the largest observed
/// `target/` was 20.93 GiB), so this is "less than one more worker's worth of
/// headroom left".
pub const DEFAULT_MIN_FREE_BYTES: u64 = 20 * 1024 * 1024 * 1024;

/// Proportional free-space floor, as a percentage of the volume's total size.
///
/// Applied as `max(min_free_bytes, min_free_percent% of total)` so a large
/// volume gets proportionally more headroom than a flat byte floor would give
/// it: on the 1.8 TiB volume that filled to exhaustion, 2% is ~36 GiB.
pub const DEFAULT_MIN_FREE_PERCENT: u64 = 2;

/// How far above the free-space floor a repo-declared workspace cleanup
/// tries to get the volume before it stops.
///
/// The floor ([`DEFAULT_MIN_FREE_BYTES`] / [`DEFAULT_MIN_FREE_PERCENT`]) is
/// the low-water mark: cleanup only starts below it. This is the margin to the
/// high-water mark it stops at. Keeping workspaces warm is what the pool is
/// for, so the margin is deliberately modest — about one fully built mono
/// workspace's out-of-tree build state, so a single episode cleans one or two
/// workspaces rather than wiping the pool.
///
/// 16 GiB is sized off the measurement, not a guess. On 2026-10-21, across the
/// 50 mono output bases on the host that had been built at all (over 1 GiB),
/// the median was 9.7 GiB, nine in ten were at or under 14.7 GiB, and the
/// largest was 16.5 GiB; a base reached 9.8 GiB within about twelve minutes of
/// its workspace's first build. So one cleaned workspace returns about 10 GiB
/// and one margin of 16 GiB means a typical episode cleans one or two
/// workspaces. A margin well below that would stop cleanup while the next
/// build is already refilling the volume; one well above it would cold-start
/// several warm workspaces to buy headroom that one build spends in minutes.
pub const DEFAULT_CLEANUP_HEADROOM_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// Hours a free workspace may stay dirty, conflicted, or quarantined before
/// background prune removes it — after first trying the normal salvage/reset
/// recovery with a non-lease time budget.
///
/// **48 hours.** Aged-unhealthy GC already tries to salvage and reset at 24h
/// ([`DEFAULT_UNHEALTHY_GC_MAX_AGE_HOURS`]). The 2026-12-18 pool snapshot
/// still held 44 free+quarantined and 35 free+dirty because that reset runs
/// on the lease path with a 20s budget, and quarantine reclaim exhausted its
/// 5s budget 303 times against 30 clears (fetch never started). Doubling the
/// retention TTL gives unbounded background recovery a full day after expiry
/// before the workspace and its Bazel output base go away. Healthy idle
/// workspaces are never candidates: warm caches are the point of the pool.
pub const DEFAULT_STUCK_PRUNE_UNHEALTHY_HOURS: u64 = 48;

/// Hours a free workspace's `jj status` probe may keep failing before
/// background prune removes it.
///
/// **6 hours.** Repeat offenders in the same snapshot failed the lease health
/// probe 25–58 times in a week (`jj status --no-pager` killed at 2s; a fresh
/// workspace ran it in 0.15s at load 56). At ~25 leases/hour that is many
/// independent timeouts, well above a load-spike. Six hours is also well
/// inside a working day, so a workspace whose working copy is wedged does not
/// sit in the free list for the 48h unhealthy window. The clock starts at the
/// first recorded failure and clears on the next successful probe.
pub const DEFAULT_STUCK_PRUNE_PROBE_FAIL_HOURS: u64 = 6;

/// Default maximum wait for the per-shared-store Git remote-transport lock
/// (`cube-git-transport.lock`) when no tighter caller deadline applies.
///
/// A contended `jj git push` attempt is bounded at 300s. This wait matches
/// that bound so a fetch can sit behind one full push without spinning
/// forever on a wedged holder. Successful December 2026 `lease.released`
/// resets (`15,053`) measured `reset_ms` of 4.49s at p50, 15.96s at p90,
/// 22.37s at p95, and 41.95s at p99, so 300s is `>7x` p99 fetch/reset
/// latency. Lease-path fetches use
/// [`DEFAULT_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS`] instead, so they stay
/// inside the engine's 90s lease budget.
pub const DEFAULT_GIT_TRANSPORT_LOCK_WAIT_SECS: u64 = 300;

/// Maximum wait for `cube-git-transport.lock` on the lease-path fetch.
///
/// The engine bounds a lease at 90s. p99 successful release reset is 41.95s;
/// 30s of lock wait plus that p99 still finishes inside the 90s budget
/// (~18s of slack). The general 300s wait would make every concurrent lease
/// on a contended store miss that budget.
pub const DEFAULT_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS: u64 = 30;

/// Base backoff in milliseconds before retrying a transient `jj` network
/// command (`2s` before attempt 1, `6s` before attempt 2 -> `8s` total span).
///
/// Sized from 148 December 2026 DNS/SSH failure episodes (60s gap
/// threshold): `106 / 148` (`71.6%`) spanned `<= 8s`. The `2s` + `6s` span
/// covers those short blips. Set to `0` via
/// `[pool] network-retry-backoff-ms = 0` or `CUBE_NETWORK_RETRY_BACKOFF_MS=0`
/// to restore immediate retries.
pub const DEFAULT_NETWORK_RETRY_BACKOFF_MS: u64 = 2_000;

/// Routine interval, in seconds, between background passes that advance idle
/// free workspaces' `.jj/working_copy/checkout` to the shared store's current
/// operation head.
///
/// Sized off *estimates* from `mono`'s operation rate across 186 active hours
/// (median 328 ops/hr, p90 1,132 ops/hr, peak 2,606 ops/hr) and implied op-log
/// walk throughput (~3,900–4,200 ops/s). Those rates are not a wall-clock
/// measurement of catching up a real stale workspace: a 16,800-op linear
/// catch-up in the scale fixture took ~11ms, while the same workspace after
/// `jj op abandon` (diverged / rewritten ops) took ~1.6s. Probe timeouts are
/// driven more by diverged or abandoned operations than by linear distance
/// behind head. Thirty minutes still keeps routine idle workspaces from
/// sitting untouched for hours between passes.
pub const DEFAULT_CATCHUP_INTERVAL_SECS: u64 = 30 * 60;

/// Minimum time, in seconds, a free workspace must sit without lease activity
/// or a prior catch-up before the routine background pass refreshes it.
/// Workspaces that already timed out a lease probe bypass this floor.
pub const DEFAULT_CATCHUP_MIN_IDLE_SECS: u64 = 30 * 60;

/// Pause, in milliseconds, between consecutive workspaces during a background
/// catch-up pass so op-store reads stay staggered rather than bursting.
pub const DEFAULT_CATCHUP_STAGGER_MS: u64 = 500;

/// Initial backoff, in seconds, applied to a free workspace whose pre-lease
/// `jj status` probe timed out. Consecutive timeouts double up to
/// [`MAX_PROBE_BACKOFF_SECS`]; a successful background catch-up clears the
/// backoff immediately.
pub const DEFAULT_PROBE_BACKOFF_INITIAL_SECS: u64 = 10 * 60;

/// Upper bound, in seconds, on per-workspace probe-timeout backoff so a
/// workspace eventually re-enters eligibility even if background catch-up
/// cannot run.
pub const MAX_PROBE_BACKOFF_SECS: i64 = 60 * 60;

/// Directory names, relative to a workspace root, treated as regenerable
/// build output and reclaimed by compaction.
///
/// `target` is Cargo's; `.build` is SwiftPM's. Both are pure compiler output:
/// deleting one costs a rebuild and nothing else, and neither is coupled to
/// any state cube records.
///
/// `node_modules` is deliberately NOT here, though it is the obvious third
/// candidate. It is an *installed dependency tree*, not build output: it needs
/// the network to reconstruct, and cube's own `workspace_setup` table records
/// install steps as completed, so removing it out from under that state leaves
/// a workspace whose setup believes it already ran. It remains available via
/// `[pool] build-artifact-dirs` for anyone who wants it.
///
/// Bazel's outputs need no entry at all: `bazel-out` and friends are symlinks
/// into a single shared output base under `~/Library/Caches/bazel/`, so they
/// occupy no meaningful space in the workspace tree — and compaction refuses
/// to follow symlinks precisely so it can never delete through one into that
/// shared cache.
pub fn default_build_artifact_dirs() -> Vec<String> {
    vec!["target".to_string(), ".build".to_string()]
}

/// Per-repo overrides for the free-workspace high-water mark.
///
/// mono, flunge and checkleft-sandbox have very different footprints (a built
/// mono workspace is tens of GiB; checkleft-sandbox's whole shared store is
/// 0.01 GiB), so the mark is per repo rather than one number for all of them.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RepoPoolConfig {
    /// Overrides [`PoolConfig::max_free_workspaces`] for this repo.
    #[serde(rename = "max-free-workspaces")]
    pub max_free_workspaces: Option<usize>,
}

/// Controls how pool GC bounds workspace disk usage.
///
/// Read this together with the deliberate absence of a cap on the *total*
/// number of workspaces. cube grows the pool on demand and a lease for a
/// reachable repo always succeeds; that is a design decision, not an
/// oversight, and it stands. What was missing was the other half — nothing
/// ever gave disk back. Every knob here is about reclamation, and the only
/// one that can fail a call ([`Self::min_free_bytes`]) keys off the volume's
/// actual free space, never off how many workspaces exist.
#[derive(Debug, Clone, Default, Deserialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(default)]
pub struct PoolConfig {
    /// Default per-repo high-water mark for free workspaces. See
    /// [`DEFAULT_MAX_FREE_WORKSPACES`].
    #[serde(rename = "max-free-workspaces")]
    pub max_free_workspaces: Option<usize>,
    /// Per-repo overrides, keyed by repo id (`[pool.repos.mono]`).
    #[builder(default)]
    pub repos: std::collections::HashMap<String, RepoPoolConfig>,
    /// Directory names reclaimed by compaction. See
    /// [`default_build_artifact_dirs`].
    #[serde(rename = "build-artifact-dirs")]
    pub build_artifact_dirs: Option<Vec<String>>,
    /// Idle window before routine compaction touches a workspace. See
    /// [`DEFAULT_COMPACT_IDLE_HOURS`].
    #[serde(rename = "compact-idle-hours")]
    pub compact_idle_hours: Option<u64>,
    /// Absolute free-space floor. See [`DEFAULT_MIN_FREE_BYTES`].
    #[serde(rename = "min-free-bytes")]
    pub min_free_bytes: Option<u64>,
    /// Proportional free-space floor. See [`DEFAULT_MIN_FREE_PERCENT`].
    #[serde(rename = "min-free-percent")]
    pub min_free_percent: Option<u64>,
    /// Margin above the free-space floor that workspace cleanup stops at. See
    /// [`DEFAULT_CLEANUP_HEADROOM_BYTES`].
    #[serde(rename = "cleanup-headroom-bytes")]
    pub cleanup_headroom_bytes: Option<u64>,
    /// Kill switch for forgetting jj workspace registrations that no cube
    /// workspace accounts for. On unless set to `false`.
    #[serde(rename = "reconcile-jj-workspaces")]
    pub reconcile_jj_workspaces: Option<bool>,
    /// Kill switch for background pruning of workspaces that stay quarantined,
    /// dirty, or probe-failing past a threshold. On unless set to `false`.
    /// `CUBE_POOL_PRUNE_STUCK=0` (or `false`/`off`) turns it off.
    #[serde(rename = "prune-stuck-workspaces")]
    pub prune_stuck_workspaces: Option<bool>,
    /// Hours a free workspace may stay dirty, conflicted, or quarantined
    /// before the background prune removes it (after trying recovery). See
    /// [`DEFAULT_STUCK_PRUNE_UNHEALTHY_HOURS`].
    #[serde(rename = "stuck-prune-unhealthy-hours")]
    pub stuck_prune_unhealthy_hours: Option<u64>,
    /// Hours a free workspace's health probe may keep failing before the
    /// background prune removes it. See [`DEFAULT_STUCK_PRUNE_PROBE_FAIL_HOURS`].
    #[serde(rename = "stuck-prune-probe-fail-hours")]
    pub stuck_prune_probe_fail_hours: Option<u64>,
    /// Kill switch for recording lease-time health probe timeouts/errors and
    /// backing off failing free workspaces exponentially. On unless set to
    /// `false`.
    #[serde(rename = "lease-probe-backoff")]
    pub lease_probe_backoff: Option<bool>,
    /// Kill switch for ordering free workspace health scans by most recently
    /// released first with a persisted rotation cursor tiebreak instead of
    /// fixed `workspace_id` order. On unless set to `false`.
    #[serde(rename = "lease-mru-ordering")]
    pub lease_mru_ordering: Option<bool>,
    /// Kill switch for automatically reclaiming Bazel output bases whose
    /// workspace directory no longer exists when a volume is under disk
    /// pressure. On unless set to `false`.
    #[serde(rename = "reclaim-orphan-bazel-bases")]
    pub reclaim_orphan_bazel_bases: Option<bool>,
    /// Explicit Bazel output-root directories to scan for orphaned output
    /// bases instead of the default host cache directories. An empty list
    /// disables host-directory discovery.
    #[serde(rename = "bazel-output-roots")]
    pub bazel_output_roots: Option<Vec<PathBuf>>,
    /// Kill switch for serializing `cube`-spawned Git remote-transport
    /// operations (`jj git fetch`, `git fetch`, `jj git push`) per shared
    /// repository store so concurrent fetches and pushes do not collide on
    /// Git's remote-tracking ref compare-and-swap transaction. On unless set
    /// to `false` (or `CUBE_SERIALIZE_GIT_TRANSPORT=0`).
    #[serde(rename = "serialize-git-transport")]
    pub serialize_git_transport: Option<bool>,
    /// Maximum seconds to wait for the shared-store Git transport lock when no
    /// tighter caller deadline applies. See [`DEFAULT_GIT_TRANSPORT_LOCK_WAIT_SECS`].
    #[serde(rename = "git-transport-lock-wait-secs")]
    pub git_transport_lock_wait_secs: Option<u64>,
    /// Maximum seconds the lease-path fetch waits for the shared-store Git
    /// transport lock. See [`DEFAULT_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS`].
    #[serde(rename = "git-transport-lock-wait-lease-secs")]
    pub git_transport_lock_wait_lease_secs: Option<u64>,
    /// Base backoff in milliseconds between transient network retries (`0`
    /// disables backoff). See [`DEFAULT_NETWORK_RETRY_BACKOFF_MS`].
    #[serde(rename = "network-retry-backoff-ms")]
    pub network_retry_backoff_ms: Option<u64>,
    /// Kill switch for the expanded transient-network signature list and for
    /// returning post-`update-stale` command errors raw (so network retry can
    /// see them). On unless set to `false` (or `CUBE_EXPANDED_NETWORK_RETRY=0`),
    /// which restores the previous signature list and wraps every
    /// post-`update-stale` error in `StaleRecoveryFailed`.
    #[serde(rename = "expanded-network-retry")]
    pub expanded_network_retry: Option<bool>,
    /// Kill switch for falling back to the shared store's already-fetched
    /// `<main>@<upstream>` during `cube workspace release` when `jj git fetch`
    /// fails transiently AND `@` is already disposable (`--force-reset`) or
    /// locally proven reusable. On unless set to `false` (or
    /// `CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK=0`).
    #[serde(rename = "release-cached-upstream-fallback")]
    pub release_cached_upstream_fallback: Option<bool>,
    /// Kill switch for background op-log catch-up of idle free workspaces. On
    /// unless set to `false`; `CUBE_POOL_CATCHUP_IDLE_WORKSPACES` overrides it.
    #[serde(rename = "catchup-idle-workspaces")]
    pub catchup_idle_workspaces: Option<bool>,
    /// Kill switch for skipping free workspaces that recently timed out a
    /// pre-lease health probe until background catch-up brings them current.
    /// Defaults to [`Self::catchup_idle_workspaces`] so turning catch-up off
    /// disables both together unless explicitly overridden via
    /// `probe-timeout-backoff` or `CUBE_POOL_PROBE_TIMEOUT_BACKOFF`.
    #[serde(rename = "probe-timeout-backoff")]
    pub probe_timeout_backoff: Option<bool>,
    /// Routine cadence, in seconds, for background idle-workspace catch-up.
    #[serde(rename = "catchup-interval-secs")]
    pub catchup_interval_secs: Option<u64>,
    /// Minimum idle/un-refreshed age, in seconds, before routine catch-up
    /// refreshes a free workspace.
    #[serde(rename = "catchup-min-idle-secs")]
    pub catchup_min_idle_secs: Option<u64>,
    /// Pause, in milliseconds, between workspaces in a background catch-up pass.
    #[serde(rename = "catchup-stagger-ms")]
    pub catchup_stagger_ms: Option<u64>,
    /// Initial backoff duration, in seconds, after a pre-lease probe timeout.
    #[serde(rename = "probe-backoff-initial-secs")]
    pub probe_backoff_initial_secs: Option<u64>,
}

impl PoolConfig {
    /// Whether cube retires stale jj workspace registrations.
    /// `CUBE_POOL_RECONCILE_JJ_WORKSPACES` (`0`/`false` or `1`/`true`) wins
    /// over the config file.
    pub fn reconcile_jj_workspaces(&self) -> bool {
        let from_env = std::env::var("CUBE_POOL_RECONCILE_JJ_WORKSPACES")
            .ok()
            .and_then(|value| parse_switch(&value));
        from_env.or(self.reconcile_jj_workspaces).unwrap_or(true)
    }

    /// Whether cube prunes workspaces that stay quarantined, dirty, or
    /// probe-failing past the configured thresholds. On by default.
    /// `CUBE_POOL_PRUNE_STUCK=0` (or `false`/`off`) turns it off.
    pub fn prune_stuck_workspaces(&self) -> bool {
        let from_env = std::env::var("CUBE_POOL_PRUNE_STUCK")
            .ok()
            .and_then(|value| parse_switch(&value));
        from_env.or(self.prune_stuck_workspaces).unwrap_or(true)
    }

    /// Unhealthy (dirty/conflicted/quarantined) age, in seconds, before a
    /// stuck workspace is eligible to prune. `CUBE_POOL_STUCK_PRUNE_UNHEALTHY_HOURS`
    /// overrides the config file.
    pub fn stuck_prune_unhealthy_secs(&self) -> i64 {
        let hours = env_u64("CUBE_POOL_STUCK_PRUNE_UNHEALTHY_HOURS")
            .or(self.stuck_prune_unhealthy_hours)
            .unwrap_or(DEFAULT_STUCK_PRUNE_UNHEALTHY_HOURS);
        (hours as i64).saturating_mul(SECS_PER_HOUR)
    }

    /// Probe-failure age, in seconds, before a stuck workspace is eligible
    /// to prune. `CUBE_POOL_STUCK_PRUNE_PROBE_FAIL_HOURS` overrides the
    /// config file.
    pub fn stuck_prune_probe_fail_secs(&self) -> i64 {
        let hours = env_u64("CUBE_POOL_STUCK_PRUNE_PROBE_FAIL_HOURS")
            .or(self.stuck_prune_probe_fail_hours)
            .unwrap_or(DEFAULT_STUCK_PRUNE_PROBE_FAIL_HOURS);
        (hours as i64).saturating_mul(SECS_PER_HOUR)
    }

    /// Whether lease-time health probe timeouts/errors record backoff state in
    /// the registry and skip backed-off free workspaces on subsequent leases.
    /// `CUBE_POOL_LEASE_PROBE_BACKOFF` (`0`/`false`/`off` or `1`/`true`/`on`)
    /// wins over the config file.
    pub fn lease_probe_backoff(&self) -> bool {
        let from_env = config_env_var("CUBE_POOL_LEASE_PROBE_BACKOFF");
        resolve_switch(from_env.as_deref(), self.lease_probe_backoff, true)
    }

    /// Whether lease health scans prefer the most recently released healthy
    /// free workspaces with a persisted rotation cursor tiebreak instead of
    /// fixed `workspace_id` order. `CUBE_POOL_LEASE_MRU_ORDERING`
    /// (`0`/`false`/`off` or `1`/`true`/`on`) wins over the config file.
    pub fn lease_mru_ordering(&self) -> bool {
        let from_env = config_env_var("CUBE_POOL_LEASE_MRU_ORDERING");
        resolve_switch(from_env.as_deref(), self.lease_mru_ordering, true)
    }

    /// Whether disk-pressure cleanup automatically reclaims Bazel output bases
    /// whose workspace directory no longer exists.
    /// `CUBE_POOL_RECLAIM_ORPHAN_BAZEL_BASES` (`0`/`false`/`off` or
    /// `1`/`true`/`on`) wins over `cube.toml`.
    pub fn reclaim_orphan_bazel_bases(&self) -> bool {
        let from_env = std::env::var("CUBE_POOL_RECLAIM_ORPHAN_BAZEL_BASES").ok();
        self.reclaim_orphan_bazel_bases_with_env(from_env.as_deref())
    }

    fn reclaim_orphan_bazel_bases_with_env(&self, env_val: Option<&str>) -> bool {
        env_val
            .and_then(parse_switch)
            .or(self.reclaim_orphan_bazel_bases)
            .unwrap_or(true)
    }

    /// Explicitly configured Bazel output-root directories, if overridden by
    /// `CUBE_POOL_BAZEL_OUTPUT_ROOTS` (PATH-separated) or
    /// `[pool] bazel-output-roots` in `cube.toml`. `None` means discover the
    /// host's standard Bazel cache roots.
    pub fn configured_bazel_output_roots(&self) -> Option<Vec<PathBuf>> {
        let from_env = std::env::var_os("CUBE_POOL_BAZEL_OUTPUT_ROOTS");
        self.configured_bazel_output_roots_with_env(from_env.as_deref())
    }

    fn configured_bazel_output_roots_with_env(&self, env_val: Option<&std::ffi::OsStr>) -> Option<Vec<PathBuf>> {
        if let Some(raw) = env_val {
            let paths = std::env::split_paths(raw)
                .filter(|p| !p.as_os_str().is_empty())
                .collect();
            return Some(paths);
        }
        self.bazel_output_roots.clone()
    }

    /// Whether cube serializes Git remote-transport operations (`fetch` and
    /// `push`) per shared repository store. `CUBE_SERIALIZE_GIT_TRANSPORT`
    /// overrides `cube.toml`.
    pub fn serialize_git_transport(&self) -> bool {
        let from_env = config_env_var("CUBE_SERIALIZE_GIT_TRANSPORT").and_then(|value| parse_switch(&value));
        from_env.or(self.serialize_git_transport).unwrap_or(true)
    }

    /// Maximum wait for the per-shared-store Git transport lock when the
    /// caller supplies no tighter wall-clock deadline.
    pub fn git_transport_lock_wait(&self) -> std::time::Duration {
        let secs = env_u64("CUBE_GIT_TRANSPORT_LOCK_WAIT_SECS")
            .or(self.git_transport_lock_wait_secs)
            .unwrap_or(DEFAULT_GIT_TRANSPORT_LOCK_WAIT_SECS)
            .max(1);
        std::time::Duration::from_secs(secs)
    }

    /// Maximum wait for the per-shared-store Git transport lock on the
    /// lease-path fetch. `CUBE_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS` overrides
    /// `cube.toml`. Never longer than [`Self::git_transport_lock_wait`].
    pub fn git_transport_lock_wait_lease(&self) -> std::time::Duration {
        let secs = env_u64("CUBE_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS")
            .or(self.git_transport_lock_wait_lease_secs)
            .unwrap_or(DEFAULT_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS)
            .max(1);
        std::time::Duration::from_secs(secs).min(self.git_transport_lock_wait())
    }

    /// Base backoff delay between transient network retries (`Duration::ZERO`
    /// disables backoff). `CUBE_NETWORK_RETRY_BACKOFF_MS` overrides `cube.toml`.
    pub fn network_retry_backoff_base(&self) -> std::time::Duration {
        let ms = env_u64("CUBE_NETWORK_RETRY_BACKOFF_MS")
            .or(self.network_retry_backoff_ms)
            .unwrap_or(DEFAULT_NETWORK_RETRY_BACKOFF_MS);
        std::time::Duration::from_millis(ms)
    }

    /// Whether cube uses the expanded transient-network signature list and
    /// returns post-`update-stale` command errors raw. On by default.
    /// `CUBE_EXPANDED_NETWORK_RETRY=0` (or `false`/`off`) restores the previous
    /// signature list and `StaleRecoveryFailed` wrapping.
    pub fn expanded_network_retry(&self) -> bool {
        let from_env = config_env_var("CUBE_EXPANDED_NETWORK_RETRY").and_then(|value| parse_switch(&value));
        from_env.or(self.expanded_network_retry).unwrap_or(true)
    }

    /// Whether `cube workspace release` may complete a reset against cached
    /// `<main>@<upstream>` when `jj git fetch` fails transiently AND `@` is
    /// already disposable (`--force-reset`) or locally proven reusable.
    /// `CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK` overrides `cube.toml`.
    pub fn release_cached_upstream_fallback(&self) -> bool {
        let from_env = config_env_var("CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK").and_then(|value| parse_switch(&value));
        from_env.or(self.release_cached_upstream_fallback).unwrap_or(true)
    }
    /// Whether background maintenance brings idle free workspaces current with
    /// the shared jj op log. `CUBE_POOL_CATCHUP_IDLE_WORKSPACES` overrides
    /// `cube.toml`.
    pub fn catchup_idle_workspaces(&self) -> bool {
        let from_env = std::env::var("CUBE_POOL_CATCHUP_IDLE_WORKSPACES")
            .ok()
            .and_then(|value| parse_switch(&value));
        from_env.or(self.catchup_idle_workspaces).unwrap_or(true)
    }

    /// Whether pre-lease health scans record and honour backoff on free
    /// workspaces whose `jj status` probe timed out. Follows
    /// [`Self::catchup_idle_workspaces`] unless explicitly set via
    /// `CUBE_POOL_PROBE_TIMEOUT_BACKOFF` or `[pool] probe-timeout-backoff`.
    pub fn probe_timeout_backoff(&self) -> bool {
        let from_env = std::env::var("CUBE_POOL_PROBE_TIMEOUT_BACKOFF")
            .ok()
            .and_then(|value| parse_switch(&value));
        from_env
            .or(self.probe_timeout_backoff)
            .unwrap_or_else(|| self.catchup_idle_workspaces())
    }

    /// Routine interval, in seconds, between background idle-catchup passes.
    pub fn catchup_interval_secs(&self) -> i64 {
        let secs = env_u64("CUBE_POOL_CATCHUP_INTERVAL_SECS")
            .or(self.catchup_interval_secs)
            .unwrap_or(DEFAULT_CATCHUP_INTERVAL_SECS);
        secs.min(i64::MAX as u64) as i64
    }

    /// Minimum idle/un-refreshed age, in seconds, before routine catch-up
    /// touches a free workspace.
    pub fn catchup_min_idle_secs(&self) -> i64 {
        let secs = env_u64("CUBE_POOL_CATCHUP_MIN_IDLE_SECS")
            .or(self.catchup_min_idle_secs)
            .unwrap_or(DEFAULT_CATCHUP_MIN_IDLE_SECS);
        secs.min(i64::MAX as u64) as i64
    }

    /// Inter-workspace stagger delay for background catch-up.
    pub fn catchup_stagger(&self) -> std::time::Duration {
        let ms = env_u64("CUBE_POOL_CATCHUP_STAGGER_MS")
            .or(self.catchup_stagger_ms)
            .unwrap_or(DEFAULT_CATCHUP_STAGGER_MS);
        std::time::Duration::from_millis(ms)
    }

    /// Initial backoff duration, in seconds, after a pre-lease probe timeout.
    pub fn probe_backoff_initial_secs(&self) -> i64 {
        let secs = env_u64("CUBE_POOL_PROBE_BACKOFF_INITIAL_SECS")
            .or(self.probe_backoff_initial_secs)
            .unwrap_or(DEFAULT_PROBE_BACKOFF_INITIAL_SECS)
            .max(1);
        (secs.min(MAX_PROBE_BACKOFF_SECS as u64)) as i64
    }


    /// The free-workspace high-water mark for `repo`: its own override, else
    /// the configured default, else [`DEFAULT_MAX_FREE_WORKSPACES`].
    ///
    /// `CUBE_POOL_MAX_FREE_WORKSPACES` overrides the *default* only, so an
    /// explicit per-repo entry still wins — the env var is an operator's
    /// blunt instrument, not a way to silently retune one repo.
    pub fn max_free_workspaces(&self, repo: &str) -> usize {
        if let Some(per_repo) = self.repos.get(repo).and_then(|r| r.max_free_workspaces) {
            return per_repo;
        }
        env_u64("CUBE_POOL_MAX_FREE_WORKSPACES")
            .map(|v| v as usize)
            .or(self.max_free_workspaces)
            .unwrap_or(DEFAULT_MAX_FREE_WORKSPACES)
    }

    /// Directory names compaction reclaims, relative to a workspace root.
    pub fn build_artifact_dirs(&self) -> Vec<String> {
        self.build_artifact_dirs
            .clone()
            .unwrap_or_else(default_build_artifact_dirs)
    }

    /// Idle window, in seconds, before routine compaction touches a workspace.
    pub fn compact_idle_secs(&self) -> i64 {
        let hours = env_u64("CUBE_POOL_COMPACT_IDLE_HOURS")
            .or(self.compact_idle_hours)
            .unwrap_or(DEFAULT_COMPACT_IDLE_HOURS);
        (hours as i64).saturating_mul(SECS_PER_HOUR)
    }

    /// The free-space floor for a volume of `total_bytes`:
    /// `max(min_free_bytes, min_free_percent% of total)`.
    ///
    /// Below this, a lease reclaims before it does anything else; a mint that
    /// still cannot clear it afterwards fails loudly rather than pushing the
    /// volume over.
    pub fn free_space_floor_bytes(&self, total_bytes: u64) -> u64 {
        let absolute = env_u64("CUBE_POOL_MIN_FREE_BYTES")
            .or(self.min_free_bytes)
            .unwrap_or(DEFAULT_MIN_FREE_BYTES);
        let percent = env_u64("CUBE_POOL_MIN_FREE_PERCENT")
            .or(self.min_free_percent)
            .unwrap_or(DEFAULT_MIN_FREE_PERCENT);
        let proportional = total_bytes / 100 * percent.min(100);
        absolute.max(proportional)
    }
}

impl PoolConfig {
    /// The mark a repo-declared workspace cleanup stops at once it has started:
    /// the free-space floor (its low-water mark) plus
    /// [`DEFAULT_CLEANUP_HEADROOM_BYTES`] of margin.
    pub fn cleanup_high_water_bytes(&self, total_bytes: u64) -> u64 {
        let headroom = env_u64("CUBE_POOL_CLEANUP_HEADROOM_BYTES")
            .or(self.cleanup_headroom_bytes)
            .unwrap_or(DEFAULT_CLEANUP_HEADROOM_BYTES);
        self.free_space_floor_bytes(total_bytes).saturating_add(headroom)
    }
}

fn parse_switch(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "no" => Some(false),
        "1" | "true" | "on" | "yes" => Some(true),
        _ => None,
    }
}

/// Resolve a kill switch from an env value (winning when parseable), then
/// the configured value, then `default`. Pure so tests never touch process
/// env.
fn resolve_switch(from_env: Option<&str>, configured: Option<bool>, default: bool) -> bool {
    from_env.and_then(parse_switch).or(configured).unwrap_or(default)
}

fn env_u64(key: &str) -> Option<u64> {
    config_env_var(key).and_then(|v| v.parse::<u64>().ok())
}

fn config_env_var(key: &str) -> Option<String> {
    #[cfg(test)]
    if let Some(override_val) = TEST_CONFIG_ENV.with(|cell| cell.borrow().get(key).cloned()) {
        return override_val;
    }
    std::env::var(key).ok()
}

#[cfg(test)]
thread_local! {
    static TEST_CONFIG_ENV: std::cell::RefCell<std::collections::HashMap<String, Option<String>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Thread-scoped config environment override for tests, avoiding process-wide
/// `std::env::set_var` races across concurrent test threads.
#[cfg(test)]
pub(crate) struct ScopedTestConfigEnv {
    key: String,
    prior: Option<Option<String>>,
}

#[cfg(test)]
impl ScopedTestConfigEnv {
    pub(crate) fn set(key: &str, value: &str) -> Self {
        let prior = TEST_CONFIG_ENV.with(|cell| cell.borrow_mut().insert(key.to_string(), Some(value.to_string())));
        Self {
            key: key.to_string(),
            prior,
        }
    }
}

#[cfg(test)]
impl Drop for ScopedTestConfigEnv {
    fn drop(&mut self) {
        TEST_CONFIG_ENV.with(|cell| {
            let mut map = cell.borrow_mut();
            match self.prior.take() {
                Some(prev) => {
                    map.insert(self.key.clone(), prev);
                }
                None => {
                    map.remove(&self.key);
                }
            }
        });
    }
}

/// Runtime switches for the bookmark sweep.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct BookmarkGcConfig {
    /// Forget `boss/exec_*` bookmarks whose PR was squash-merged or closed, as
    /// reported by GitHub. On unless set to `false`.
    /// `CUBE_SWEEP_SQUASH_MERGED_BOOKMARKS=0` (or `1`) overrides it.
    #[serde(rename = "sweep-squash-merged")]
    pub sweep_squash_merged: Option<bool>,
}

impl BookmarkGcConfig {
    pub fn sweep_squash_merged(&self) -> bool {
        match std::env::var("CUBE_SWEEP_SQUASH_MERGED_BOOKMARKS").as_deref() {
            Ok("0" | "false") => false,
            Ok("1" | "true") => true,
            _ => self.sweep_squash_merged.unwrap_or(true),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CubeConfig {
    /// Controls the consumed-bookmark sweep.
    #[serde(rename = "bookmark-gc")]
    pub bookmark_gc: BookmarkGcConfig,
    /// Ordered list of repo-name resolvers. The first resolver that produces a
    /// URL wins (see `cube repo ensure`).
    #[serde(rename = "repo-resolvers")]
    pub repo_resolvers: Vec<RepoResolver>,
    /// Controls time-bounded reclaim of long-lived unhealthy free workspaces.
    #[serde(rename = "unhealthy-gc")]
    pub unhealthy_gc: UnhealthyGcConfig,
    /// Controls how pool GC bounds workspace disk usage.
    pub pool: PoolConfig,
}

/// Load cube user config from the standard config file path.
/// Returns a default (all-off) config if the file does not exist or the home
/// directory cannot be determined.
pub fn load_config() -> Result<CubeConfig, CubeError> {
    let path = match config_file_path() {
        Ok(p) => p,
        // If we can't determine where config lives (e.g. HOME unset), treat it
        // as absent and return defaults rather than propagating a hard error.
        Err(_) => return Ok(CubeConfig::default()),
    };
    if !path.exists() {
        return Ok(CubeConfig::default());
    }
    let content = std::fs::read_to_string(&path).map_err(CubeError::Io)?;
    toml::from_str(&content)
        .map_err(|e| CubeError::InvalidArgument(format!("failed to parse cube config at {}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jj_registration_reconcile_is_on_unless_switched_off() {
        let off: CubeConfig = toml::from_str("[pool]\nreconcile-jj-workspaces = false\n").expect("parse");
        assert!(!off.pool.reconcile_jj_workspaces());
        assert!(CubeConfig::default().pool.reconcile_jj_workspaces());
        assert_eq!(parse_switch("off"), Some(false));
        assert_eq!(parse_switch("no"), Some(false));
        assert_eq!(parse_switch("1"), Some(true));
        assert_eq!(parse_switch("yes"), Some(true));
        assert_eq!(parse_switch(""), None);
    }

    #[test]
    fn lease_scan_switches_default_on_and_honour_config() {
        assert!(resolve_switch(None, None, true));
        assert!(!resolve_switch(None, Some(false), true));
        assert!(!resolve_switch(Some("0"), Some(true), true));
        assert!(resolve_switch(Some("on"), Some(false), false));
        assert!(resolve_switch(Some("not-a-switch"), None, true));

        let off: CubeConfig =
            toml::from_str("[pool]\nlease-probe-backoff = false\nlease-mru-ordering = false\n").expect("parse");
        assert_eq!(off.pool.lease_probe_backoff, Some(false));
        assert_eq!(off.pool.lease_mru_ordering, Some(false));
        assert!(!resolve_switch(None, off.pool.lease_probe_backoff, true));
        assert!(!resolve_switch(None, off.pool.lease_mru_ordering, true));
    }

    #[test]
    fn orphan_bazel_base_reclaim_is_on_unless_switched_off() {
        let off: CubeConfig =
            toml::from_str("[pool]\nreclaim-orphan-bazel-bases = false\nbazel-output-roots = [\"/tmp/b1\"]\n")
                .expect("parse");
        assert!(!off.pool.reclaim_orphan_bazel_bases_with_env(None));
        assert!(off.pool.reclaim_orphan_bazel_bases_with_env(Some("1")));
        assert_eq!(
            off.pool.configured_bazel_output_roots_with_env(None),
            Some(vec![PathBuf::from("/tmp/b1")])
        );
        assert_eq!(
            off.pool
                .configured_bazel_output_roots_with_env(Some(std::ffi::OsStr::new("/tmp/env-root"))),
            Some(vec![PathBuf::from("/tmp/env-root")])
        );
        let default = CubeConfig::default();
        assert!(default.pool.reclaim_orphan_bazel_bases_with_env(None));
        assert!(!default.pool.reclaim_orphan_bazel_bases_with_env(Some("0")));
        assert_eq!(default.pool.configured_bazel_output_roots_with_env(None), None);
    }

    #[test]
    fn transport_and_release_reset_switches_parse_and_default_on() {
        let defaults = PoolConfig::default();
        assert!(defaults.serialize_git_transport());
        assert_eq!(
            defaults.git_transport_lock_wait(),
            std::time::Duration::from_secs(DEFAULT_GIT_TRANSPORT_LOCK_WAIT_SECS),
        );
        assert_eq!(
            defaults.git_transport_lock_wait_lease(),
            std::time::Duration::from_secs(DEFAULT_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS),
        );
        assert_eq!(
            defaults.network_retry_backoff_base(),
            std::time::Duration::from_millis(DEFAULT_NETWORK_RETRY_BACKOFF_MS),
        );
        assert!(defaults.expanded_network_retry());
        assert!(defaults.release_cached_upstream_fallback());

        let cfg: CubeConfig = toml::from_str(
            "[pool]\n\
             serialize-git-transport = false\n\
             git-transport-lock-wait-secs = 45\n\
             git-transport-lock-wait-lease-secs = 10\n\
             network-retry-backoff-ms = 0\n\
             expanded-network-retry = false\n\
             release-cached-upstream-fallback = false\n",
        )
        .expect("parse");
        assert!(!cfg.pool.serialize_git_transport());
        assert_eq!(cfg.pool.git_transport_lock_wait(), std::time::Duration::from_secs(45));
        assert_eq!(
            cfg.pool.git_transport_lock_wait_lease(),
            std::time::Duration::from_secs(10)
        );
        assert_eq!(cfg.pool.network_retry_backoff_base(), std::time::Duration::ZERO);
        assert!(!cfg.pool.expanded_network_retry());
        assert!(!cfg.pool.release_cached_upstream_fallback());

        let _env_s = ScopedTestConfigEnv::set("CUBE_SERIALIZE_GIT_TRANSPORT", "1");
        let _env_w = ScopedTestConfigEnv::set("CUBE_GIT_TRANSPORT_LOCK_WAIT_SECS", "90");
        let _env_l = ScopedTestConfigEnv::set("CUBE_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS", "12");
        let _env_b = ScopedTestConfigEnv::set("CUBE_NETWORK_RETRY_BACKOFF_MS", "500");
        let _env_e = ScopedTestConfigEnv::set("CUBE_EXPANDED_NETWORK_RETRY", "true");
        let _env_f = ScopedTestConfigEnv::set("CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK", "true");
        assert!(cfg.pool.serialize_git_transport());
        assert_eq!(cfg.pool.git_transport_lock_wait(), std::time::Duration::from_secs(90));
        assert_eq!(
            cfg.pool.git_transport_lock_wait_lease(),
            std::time::Duration::from_secs(12)
        );
        assert_eq!(
            cfg.pool.network_retry_backoff_base(),
            std::time::Duration::from_millis(500)
        );
        assert!(cfg.pool.expanded_network_retry());
        assert!(cfg.pool.release_cached_upstream_fallback());
    }

    #[test]
    fn idle_catchup_and_probe_backoff_switches_couple_cleanly() {
        let _env = crate::app::tests::support::ENV_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let defaults = CubeConfig::default();
        assert!(defaults.pool.catchup_idle_workspaces());
        assert!(defaults.pool.probe_timeout_backoff());
        assert_eq!(
            defaults.pool.catchup_interval_secs(),
            DEFAULT_CATCHUP_INTERVAL_SECS as i64
        );
        assert_eq!(
            defaults.pool.catchup_min_idle_secs(),
            DEFAULT_CATCHUP_MIN_IDLE_SECS as i64
        );
        assert_eq!(
            defaults.pool.catchup_stagger(),
            std::time::Duration::from_millis(DEFAULT_CATCHUP_STAGGER_MS)
        );
        assert_eq!(
            defaults.pool.probe_backoff_initial_secs(),
            DEFAULT_PROBE_BACKOFF_INITIAL_SECS as i64
        );

        let catchup_off: CubeConfig = toml::from_str("[pool]\ncatchup-idle-workspaces = false\n").expect("parse");
        assert!(!catchup_off.pool.catchup_idle_workspaces());
        assert!(
            !catchup_off.pool.probe_timeout_backoff(),
            "disabling idle catch-up must also disable probe backoff unless explicitly overridden"
        );

        let backoff_only_off: CubeConfig =
            toml::from_str("[pool]\ncatchup-idle-workspaces = true\nprobe-timeout-backoff = false\n").expect("parse");
        assert!(backoff_only_off.pool.catchup_idle_workspaces());
        assert!(!backoff_only_off.pool.probe_timeout_backoff());
    }

    #[test]
    fn default_config_has_no_resolvers() {
        let cfg = CubeConfig::default();
        assert!(cfg.repo_resolvers.is_empty());
    }

    #[test]
    fn parse_resolver_with_clone_command() {
        let toml = "[[repo-resolvers]]\n\
            name = \"mint\"\n\
            origin_pattern = \"org-127256988@github.com:linkedin-multiproduct/{name}.git\"\n\
            clone_command = \"mint clone {name}\"\n";
        let cfg: CubeConfig = toml::from_str(toml).expect("parse");
        assert_eq!(cfg.repo_resolvers.len(), 1);
        let r = &cfg.repo_resolvers[0];
        assert_eq!(r.name, "mint");
        assert_eq!(
            r.origin_pattern,
            "org-127256988@github.com:linkedin-multiproduct/{name}.git"
        );
        assert_eq!(r.clone_command.as_deref(), Some("mint clone {name}"));
    }

    #[test]
    fn parse_resolver_without_clone_command() {
        let toml = "[[repo-resolvers]]\n\
            name = \"corp-github\"\n\
            origin_pattern = \"git@github.example.com:corp/{name}.git\"\n";
        let cfg: CubeConfig = toml::from_str(toml).expect("parse");
        assert_eq!(cfg.repo_resolvers.len(), 1);
        assert_eq!(cfg.repo_resolvers[0].clone_command, None);
    }

    #[test]
    fn parse_multiple_resolvers_preserves_order() {
        let toml = "[[repo-resolvers]]\n\
            name = \"first\"\n\
            origin_pattern = \"git@a.example.com:x/{name}.git\"\n\
            [[repo-resolvers]]\n\
            name = \"second\"\n\
            origin_pattern = \"git@b.example.com:y/{name}.git\"\n";
        let cfg: CubeConfig = toml::from_str(toml).expect("parse");
        assert_eq!(cfg.repo_resolvers.len(), 2);
        assert_eq!(cfg.repo_resolvers[0].name, "first");
        assert_eq!(cfg.repo_resolvers[1].name, "second");
    }

    #[test]
    fn resolve_origin_substitutes_name() {
        let cfg: CubeConfig = toml::from_str(
            "[[repo-resolvers]]\n\
             name = \"mint\"\n\
             origin_pattern = \"org-1@github.com:linkedin-multiproduct/{name}.git\"\n\
             clone_command = \"mint clone {name}\"\n",
        )
        .expect("parse");
        let r = &cfg.repo_resolvers[0];
        assert_eq!(
            r.resolve_origin("frontend-api").as_deref(),
            Some("org-1@github.com:linkedin-multiproduct/frontend-api.git")
        );
        assert_eq!(
            r.resolve_clone_command("frontend-api").as_deref(),
            Some("mint clone frontend-api")
        );
    }

    #[test]
    fn unhealthy_gc_retention_defaults_to_twenty_four_hours() {
        // The old default was 5 days, which the observed pool never reached:
        // the oldest retained workspace was 4.2 days old while dispatch was
        // already failing. A threshold the steady state never crosses is not
        // a threshold.
        assert_eq!(UnhealthyGcConfig::default().max_age_secs(), 24 * 3_600);
    }

    #[test]
    fn unhealthy_gc_max_age_hours_wins_over_max_age_days() {
        let cfg: CubeConfig = toml::from_str("[unhealthy-gc]\nmax-age-hours = 6\nmax-age-days = 5\n").expect("parse");
        assert_eq!(cfg.unhealthy_gc.max_age_secs(), 6 * 3_600);
    }

    #[test]
    fn unhealthy_gc_max_age_days_still_honoured_for_existing_configs() {
        let cfg: CubeConfig = toml::from_str("[unhealthy-gc]\nmax-age-days = 2\n").expect("parse");
        assert_eq!(cfg.unhealthy_gc.max_age_secs(), 48 * 3_600);
    }

    #[test]
    fn pool_defaults_are_the_documented_ones() {
        let pool = PoolConfig::default();
        assert_eq!(pool.max_free_workspaces("mono"), DEFAULT_MAX_FREE_WORKSPACES);
        assert_eq!(pool.compact_idle_secs(), DEFAULT_COMPACT_IDLE_HOURS as i64 * 3_600);
        assert_eq!(pool.build_artifact_dirs(), vec!["target", ".build"]);
        assert!(pool.prune_stuck_workspaces());
        assert_eq!(
            pool.stuck_prune_unhealthy_secs(),
            DEFAULT_STUCK_PRUNE_UNHEALTHY_HOURS as i64 * 3_600
        );
        assert_eq!(
            pool.stuck_prune_probe_fail_secs(),
            DEFAULT_STUCK_PRUNE_PROBE_FAIL_HOURS as i64 * 3_600
        );
    }

    #[test]
    fn stuck_prune_kill_switch_parses_from_toml() {
        let off: CubeConfig = toml::from_str("[pool]\nprune-stuck-workspaces = false\n").expect("parse");
        assert!(!off.pool.prune_stuck_workspaces());
        let hours: CubeConfig =
            toml::from_str("[pool]\nstuck-prune-unhealthy-hours = 12\nstuck-prune-probe-fail-hours = 2\n")
                .expect("parse");
        assert_eq!(hours.pool.stuck_prune_unhealthy_secs(), 12 * 3_600);
        assert_eq!(hours.pool.stuck_prune_probe_fail_secs(), 2 * 3_600);
    }

    #[test]
    fn node_modules_is_not_reclaimed_by_default() {
        // It is an installed dependency tree coupled to cube's setup state,
        // not compiler output — opt-in only. See `default_build_artifact_dirs`.
        assert!(
            !PoolConfig::default()
                .build_artifact_dirs()
                .contains(&"node_modules".to_string())
        );
    }

    #[test]
    fn per_repo_mark_overrides_the_default() {
        let cfg: CubeConfig = toml::from_str(
            "[pool]\n\
             max-free-workspaces = 20\n\
             [pool.repos.flunge]\n\
             max-free-workspaces = 4\n",
        )
        .expect("parse");
        assert_eq!(cfg.pool.max_free_workspaces("flunge"), 4);
        // A repo with no entry falls back to the configured default.
        assert_eq!(cfg.pool.max_free_workspaces("mono"), 20);
    }

    #[test]
    fn free_space_floor_takes_the_larger_of_absolute_and_proportional() {
        let pool = PoolConfig::default();
        // 1.8 TiB: 2% (~36 GiB) dominates the 20 GiB absolute floor.
        let large = 1_800 * 1024 * 1024 * 1024_u64;
        assert_eq!(pool.free_space_floor_bytes(large), large / 100 * 2);
        // 200 GiB: 2% is 4 GiB, so the absolute floor dominates.
        let small = 200 * 1024 * 1024 * 1024_u64;
        assert_eq!(pool.free_space_floor_bytes(small), DEFAULT_MIN_FREE_BYTES);
    }

    #[test]
    fn free_space_floor_honours_explicit_config() {
        let cfg: CubeConfig = toml::from_str("[pool]\nmin-free-bytes = 1024\nmin-free-percent = 0\n").expect("parse");
        assert_eq!(cfg.pool.free_space_floor_bytes(1_000_000), 1024);
    }

    #[test]
    fn cleanup_stops_a_modest_margin_above_the_floor() {
        let pool = PoolConfig::default();
        let total = 1_800 * 1024 * 1024 * 1024_u64;
        assert_eq!(
            pool.cleanup_high_water_bytes(total),
            pool.free_space_floor_bytes(total) + DEFAULT_CLEANUP_HEADROOM_BYTES,
        );
    }

    #[test]
    fn cleanup_headroom_is_configurable() {
        let cfg: CubeConfig =
            toml::from_str("[pool]\nmin-free-bytes = 1000\nmin-free-percent = 0\ncleanup-headroom-bytes = 500\n")
                .expect("parse");
        assert_eq!(cfg.pool.cleanup_high_water_bytes(1_000_000), 1_500);
    }

    #[test]
    fn load_config_returns_default_when_file_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // CUBE_CONFIG_DIR points to a dir that exists but has no cube.toml
        // SAFETY: test-only; no other threads read this env var concurrently.
        unsafe { std::env::set_var("CUBE_CONFIG_DIR", tmp.path()) };
        let cfg = load_config().expect("load");
        unsafe { std::env::remove_var("CUBE_CONFIG_DIR") };
        assert!(cfg.repo_resolvers.is_empty());
    }
}
