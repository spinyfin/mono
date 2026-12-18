//! The cache in front of the probes, and the refresh policy it enforces.
//!
//! # Refresh policy
//!
//! - **Lazy for app reads.** Opening Preferences on a warm cache does not
//!   probe. Engine startup does not wait on a cycle. A separate 15-minute
//!   background sampler (kill-switched, token-free drivers only) keeps the
//!   retained series populated when nobody has the pane open.
//! - **TTL [`DEFAULT_TTL`] (15 minutes).** An ordinary read older than this
//!   runs one cycle; anything fresher is served straight from memory. One
//!   provider call per probe per quarter-hour of active looking is not hammering.
//! - **Explicit refresh bypasses the TTL but not the floor.** An explicit
//!   refresh checks each driver independently. Failures have a five-second backoff;
//!   successful readings retain
//!   [`DEFAULT_MIN_REFRESH_INTERVAL`] (60 seconds); a refusal is reported as
//!   `refresh_throttled` on the snapshot, so a held-down button cannot turn
//!   into a request loop and the UI can still say why the timestamp did not
//!   move.
//! - **Reads never wait on a cycle.** [`QuotaCache::lookup`] returns the
//!   cached snapshot immediately and says whether a cycle is due; the RPC
//!   handler replies with that and, if needed, runs [`QuotaCache::snapshot`]
//!   on a background task. Opening Preferences does not stall other app
//!   RPCs behind the child-process probes.
//! - **Concurrent cycles coalesce.** A dedicated mutex serializes
//!   [`QuotaCache::snapshot`] so two windows opening at once produce one set
//!   of probes, not two. The snapshot mutex is not held while probes run.
//!
//! # Not a dispatch slot
//!
//! A cycle has one future per probe owned by this struct. It allocates no worker
//! slot, creates no execution row, opens no pane, and never consults the
//! dispatcher — the engine's concurrency accounting is derived from execution
//! rows, and this code cannot create one (it does not depend on the crate
//! that can). [`QuotaCache`] holds nothing but probes and a snapshot.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use boss_protocol::{
    DRIVER_QUOTA_ORDER, DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaOutcome, DriverQuotaSnapshot,
};

use crate::{DEFAULT_PROBE_TIMEOUT, DriverCredentialProbe, DriverQuotaProbe, now_epoch_s};

/// How long a cycle's results are served without re-probing.
pub const DEFAULT_TTL: Duration = Duration::from_secs(15 * 60);

/// Floor between successful readings, even for an explicit refresh.
pub const DEFAULT_MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// Short anti-hammer delay after a failed attempt.
const FAILURE_RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// The probes a cache drives, one per implemented driver.
pub type QuotaProbeSet = Vec<Arc<dyn DriverQuotaProbe>>;

/// Dedicated host-authentication probes for credential-hold recovery.
pub type CredentialProbeSet = Vec<Arc<dyn DriverCredentialProbe>>;

/// Result of [`QuotaCache::lookup`]: whatever is already cached, plus
/// whether the caller should start a background cycle.
#[derive(Debug, Clone)]
pub struct QuotaLookup {
    pub snapshot: DriverQuotaSnapshot,
    pub should_probe: bool,
}

/// Cached provider quota readings plus the policy governing when to re-probe.
pub struct QuotaCache {
    probes: QuotaProbes,
    ttl: Duration,
    min_refresh_interval: Duration,
    probe_timeout: Duration,
    locks: QuotaLocks,
}

struct QuotaProbes {
    quota: QuotaProbeSet,
    credentials: CredentialProbeSet,
}

/// Snapshot, cycle mutex, and persist sink, grouped so [`QuotaCache`]
/// stays at five named fields (the giant-structs check) without
/// collapsing the two locks into one — cached reads must not wait on a
/// running cycle.
struct QuotaLocks {
    state: std::sync::Mutex<CacheState>,
    cycle: tokio::sync::Mutex<()>,
    /// Set once by the composition root after `WorkDb` exists. Probe
    /// outcomes still land in memory when this is empty (tests, early boot).
    sink: OnceLock<Arc<dyn QuotaSnapshotSink>>,
}

/// Persists one probe outcome. The cache never depends on the work DB;
/// the engine supplies an adapter after construction.
pub trait QuotaSnapshotSink: Send + Sync {
    fn persist(&self, entry: &DriverQuotaEntry);
}

#[derive(Default)]
struct CacheState {
    /// Last known figures, merged per driver as a running cycle's probes
    /// land. `generated_at_epoch_s` only moves when the whole cycle ends.
    snapshot: DriverQuotaSnapshot,
    /// Drivers whose probe is running in the current cycle, if any.
    pending: Vec<String>,
}

impl QuotaCache {
    /// Build a cache over the given probes with the default policy.
    pub fn new(probes: QuotaProbeSet) -> Self {
        Self {
            probes: QuotaProbes {
                quota: probes,
                credentials: Vec::new(),
            },
            ttl: DEFAULT_TTL,
            min_refresh_interval: DEFAULT_MIN_REFRESH_INTERVAL,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            locks: QuotaLocks {
                state: std::sync::Mutex::new(CacheState::default()),
                cycle: tokio::sync::Mutex::new(()),
                sink: OnceLock::new(),
            },
        }
    }

    /// Attach dedicated credential-recovery probes. These take precedence over
    /// quota probes in [`Self::probe_credentials`] and do not appear in
    /// [`Self::snapshot`].
    pub fn with_credential_probes(mut self, probes: CredentialProbeSet) -> Self {
        self.probes.credentials = probes;
        self
    }

    /// Return the latest cached snapshot with the current in-flight drivers,
    /// without running a probe. Synchronous so health and condition aggregators
    /// can read already-collected provider figures in O(1).
    pub fn cached_snapshot(&self) -> DriverQuotaSnapshot {
        let state = self.locks.state.lock().expect("quota cache mutex poisoned");
        let mut snapshot = state.snapshot.clone();
        snapshot.pending_drivers = state.pending.clone();
        snapshot
    }

    /// Fresh authenticated provider check, independent of cached UI figures
    /// and without waiting on an in-flight Preferences quota cycle.
    /// Unknown, failed, or timed-out probes cannot restore dispatch.
    pub async fn probe_credentials(&self, driver: &str) -> bool {
        if let Some(probe) = self.probes.credentials.iter().find(|probe| probe.driver() == driver) {
            return tokio::time::timeout(self.probe_timeout, probe.probe_credentials())
                .await
                .unwrap_or(false);
        }
        let Some(probe) = self.probes.quota.iter().find(|probe| probe.driver() == driver) else {
            return false;
        };
        matches!(
            tokio::time::timeout(probe.timeout().unwrap_or(self.probe_timeout), probe.probe()).await,
            Ok(DriverQuotaOutcome::Reading(_))
        )
    }

    /// Override the timing policy. Tests use this to avoid sleeping.
    #[cfg(test)]
    pub fn with_policy(mut self, ttl: Duration, min_refresh_interval: Duration, probe_timeout: Duration) -> Self {
        self.ttl = ttl;
        self.min_refresh_interval = min_refresh_interval;
        self.probe_timeout = probe_timeout;
        self
    }

    /// Install the persist sink. Later calls are ignored.
    pub fn set_sink(&self, sink: Arc<dyn QuotaSnapshotSink>) {
        let _ = self.locks.sink.set(sink);
    }

    fn eligible(
        &self,
        state: &CacheState,
        refresh: bool,
        driver: Option<&str>,
    ) -> (QuotaProbeSet, boss_protocol::DriverQuotaRefreshResult) {
        let mut result = boss_protocol::DriverQuotaRefreshResult::default();
        let now = now_epoch_s();
        let probes = self
            .probes
            .quota
            .iter()
            .filter(|probe| {
                let mut selected = false;
                for slug in crate::agy::snapshot_slugs_for_probe(probe.driver()) {
                    if driver.is_some_and(|driver| slug != driver) {
                        continue;
                    }
                    let entry = state.snapshot.entries.iter().find(|entry| entry.driver == slug);
                    let failed =
                        entry.is_some_and(|entry| matches!(entry.outcome, DriverQuotaOutcome::Unavailable { .. }));
                    let floor = if !refresh {
                        self.ttl
                    } else if failed {
                        FAILURE_RETRY_BACKOFF
                    } else {
                        self.min_refresh_interval
                    };
                    let due = entry
                        .is_none_or(|entry| now.saturating_sub(entry.observed_at_epoch_s) >= floor.as_secs() as i64);
                    if due {
                        result.refreshed.push(slug);
                        selected = true;
                    } else if failed && refresh {
                        result.retry_backoff.push(slug);
                    } else {
                        result.checked_recently.push(slug);
                    }
                }
                selected
            })
            .cloned()
            .collect();
        (probes, result)
    }

    /// Cached snapshot plus whether a probe cycle is due.
    ///
    /// Never runs a probe. The RPC handler replies with `snapshot` on the
    /// request loop and, when `should_probe` is set, runs [`Self::snapshot`]
    /// on a background task so other app RPCs are not stalled.
    pub async fn lookup(&self, refresh: bool) -> QuotaLookup {
        self.lookup_driver(refresh, None).await
    }

    /// Read cached results and schedule only eligible probes for the requested driver.
    pub async fn lookup_driver(&self, refresh: bool, driver: Option<&str>) -> QuotaLookup {
        let state = self.locks.state.lock().expect("quota cache mutex poisoned");
        let (probes, result) = self.eligible(&state, refresh, driver);
        let should_probe = !probes.is_empty() || !state.pending.is_empty();
        let mut snapshot = state.snapshot.clone();
        snapshot.refresh_throttled = refresh && !should_probe;
        snapshot.refresh_result = refresh.then_some(result.clone());
        snapshot.pending_drivers = if state.pending.is_empty() {
            result.refreshed
        } else {
            state.pending.clone()
        };
        QuotaLookup { snapshot, should_probe }
    }

    /// Return the current snapshot, probing first if policy says to.
    ///
    /// `refresh` marks an explicit refresh request from the UI. See the
    /// module doc for exactly what each flag combination does. The snapshot
    /// mutex is not held while probes run; concurrent callers share one
    /// cycle via the cycle lock. The RPC handler uses [`Self::lookup`] to
    /// reply immediately, then this method on a background task.
    pub async fn snapshot(&self, refresh: bool) -> DriverQuotaSnapshot {
        self.snapshot_with_progress(refresh, |_| {}).await
    }

    /// Like [`Self::snapshot`], but calls `progress` with a partial snapshot
    /// each time one driver's probe completes, so a fast driver's result is
    /// visible without waiting for the slowest. Every partial snapshot carries
    /// the latest known entry for each driver (this cycle's where it has
    /// landed, the previous cycle's otherwise) and lists the still-running
    /// drivers in `pending_drivers`. The final snapshot is returned, not
    /// passed to `progress`.
    pub async fn snapshot_with_progress(
        &self,
        refresh: bool,
        progress: impl Fn(DriverQuotaSnapshot),
    ) -> DriverQuotaSnapshot {
        self.snapshot_driver_with_progress(refresh, None, progress).await
    }

    /// Execute a row retry or whole-panel refresh using the same per-driver policy.
    pub async fn snapshot_driver_with_progress(
        &self,
        refresh: bool,
        driver: Option<&str>,
        progress: impl Fn(DriverQuotaSnapshot),
    ) -> DriverQuotaSnapshot {
        let _cycle = self.locks.cycle.lock().await;
        let (probes, drivers) = {
            let mut state = self.locks.state.lock().expect("quota cache mutex poisoned");
            let (probes, result) = self.eligible(&state, refresh, driver);
            state.snapshot.refresh_throttled = refresh && probes.is_empty();
            state.snapshot.refresh_result = refresh.then_some(result.clone());
            if probes.is_empty() {
                return state.snapshot.clone();
            }
            state.pending = result.refreshed.clone();
            (probes, result.refreshed)
        };
        let new_snapshot = self.run_cycle(&probes, &drivers, &progress).await;
        let mut state = self.locks.state.lock().expect("quota cache mutex poisoned");
        state.snapshot = new_snapshot;
        state.pending.clear();
        state.snapshot.clone()
    }

    /// Probe every driver whose [`DriverQuotaProbe::spends_model_tokens`] is
    /// false. Used by the background sampler. Does not replace the cached
    /// snapshot as a whole — unsampled drivers keep their last reading.
    /// `generated_at_epoch_s` moves only when every probe in the set was
    /// eligible, so a skipped driver cannot look fresh until its own TTL.
    /// The scheduler controls background cadence independently of app cache age;
    /// probe completion time must not cause the next scheduled tick to be skipped.
    pub async fn sample_token_free(&self) -> usize {
        let probes: Vec<Arc<dyn DriverQuotaProbe>> = self
            .probes
            .quota
            .iter()
            .filter(|probe| !probe.spends_model_tokens())
            .cloned()
            .collect();
        if probes.is_empty() {
            return 0;
        }
        let _cycle = self.locks.cycle.lock().await;
        {
            let mut state = self.locks.state.lock().expect("quota cache mutex poisoned");
            state.pending = pending_slugs(probes.iter().map(|probe| probe.driver()));
        }
        let mut join_set = tokio::task::JoinSet::new();
        for probe in &probes {
            spawn_probe_task(&mut join_set, Arc::clone(probe), self.probe_timeout);
        }
        let mut landed = 0usize;
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(entry) => {
                    landed += 1;
                    let expanded = crate::agy::fanout_entry(entry);
                    let _ = self.record_landed(&expanded).await;
                }
                Err(err) => tracing::error!(?err, "driver_quota: background probe task failed"),
            }
        }
        let sampled_all = probes.len() == self.probes.quota.len();
        let mut state = self.locks.state.lock().expect("quota cache mutex poisoned");
        state.pending.clear();
        if sampled_all {
            state.snapshot.generated_at_epoch_s = Some(now_epoch_s());
            state.snapshot.refresh_throttled = false;
            state.snapshot.pending_drivers.clear();
        }
        landed
    }

    /// Run every probe concurrently under its own deadline.
    async fn run_cycle(
        &self,
        probes: &QuotaProbeSet,
        drivers: &[String],
        progress: &impl Fn(DriverQuotaSnapshot),
    ) -> DriverQuotaSnapshot {
        let mut join_set = tokio::task::JoinSet::new();
        for probe in probes {
            spawn_probe_task(&mut join_set, Arc::clone(probe), self.probe_timeout);
        }
        let mut entries: Vec<DriverQuotaEntry> = Vec::new();
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(entry) => {
                    // Shared provider probes may return other rows. Preserve those rows
                    // when their own cooldown made them ineligible for this request.
                    let expanded: Vec<_> = crate::agy::fanout_entry(entry)
                        .into_iter()
                        .filter(|entry| drivers.contains(&entry.driver))
                        .collect();
                    let partial = self.record_landed(&expanded).await;
                    entries.extend(expanded);
                    progress(partial);
                }
                // A panicking probe must not take the whole cycle down.
                // Missing outcomes become explicit failures below, so an old
                // cached reading cannot masquerade as a successful check.
                Err(err) => tracing::error!(?err, "driver_quota: probe task failed"),
            }
        }
        let missing: Vec<_> = drivers
            .iter()
            .filter(|driver| !entries.iter().any(|entry| entry.driver == **driver))
            .map(|driver| DriverQuotaEntry {
                driver: driver.clone(),
                observed_at_epoch_s: now_epoch_s(),
                outcome: DriverQuotaOutcome::Unavailable {
                    kind: DriverQuotaFailureKind::ProbeFailed,
                    reason: "quota check failed unexpectedly".into(),
                },
            })
            .collect();
        if !missing.is_empty() {
            self.record_landed(&missing).await;
            entries.extend(missing);
        }
        sort_for_display(&mut entries);

        for entry in &entries {
            match &entry.outcome {
                DriverQuotaOutcome::Reading(reading) => tracing::debug!(
                    driver = %entry.driver,
                    used_percent = reading.used_percent,
                    source = %reading.source,
                    "driver_quota: reading",
                ),
                DriverQuotaOutcome::Unavailable { kind, reason } => tracing::info!(
                    driver = %entry.driver,
                    kind = kind.as_str(),
                    %reason,
                    "driver_quota: unavailable",
                ),
            }
        }

        let mut snapshot = self.cached_snapshot();
        snapshot.generated_at_epoch_s = Some(now_epoch_s());
        snapshot.pending_drivers.clear();
        snapshot.history = None;
        snapshot
    }

    /// Fold landed probe entries into the running cycle's state and return the
    /// partial snapshot to publish.
    async fn record_landed(&self, landed: &[DriverQuotaEntry]) -> DriverQuotaSnapshot {
        let partial = {
            let mut state = self.locks.state.lock().expect("quota cache mutex poisoned");
            for entry in landed {
                match state
                    .snapshot
                    .entries
                    .iter_mut()
                    .find(|existing| existing.driver == entry.driver)
                {
                    Some(existing) => *existing = entry.clone(),
                    None => state.snapshot.entries.push(entry.clone()),
                }
                state.pending.retain(|driver| *driver != entry.driver);
            }
            sort_for_display(&mut state.snapshot.entries);
            let mut partial = state.snapshot.clone();
            partial.refresh_throttled = false;
            partial.pending_drivers = state.pending.clone();
            partial
        };
        for entry in landed {
            self.persist_entry(entry).await;
        }
        partial
    }

    async fn persist_entry(&self, entry: &DriverQuotaEntry) {
        let Some(sink) = self.locks.sink.get().cloned() else {
            return;
        };
        let entry = entry.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || sink.persist(&entry)).await {
            tracing::warn!(?err, "driver_quota: persist task failed");
        }
    }
}

fn spawn_probe_task(
    join_set: &mut tokio::task::JoinSet<DriverQuotaEntry>,
    probe: Arc<dyn DriverQuotaProbe>,
    timeout: Duration,
) {
    let timeout = probe.timeout().unwrap_or(timeout);
    boss_task_scope::spawn_into(join_set, async move {
        let driver = probe.driver().to_owned();
        let outcome = match tokio::time::timeout(timeout, probe.probe()).await {
            Ok(outcome) => outcome,
            Err(_) => DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::Timeout,
                reason: format!("no answer within {}s", timeout.as_secs()),
            },
        };
        DriverQuotaEntry {
            driver,
            observed_at_epoch_s: now_epoch_s(),
            outcome,
        }
    });
}

fn pending_slugs<'a>(drivers: impl Iterator<Item = &'a str>) -> Vec<String> {
    drivers.flat_map(crate::agy::snapshot_slugs_for_probe).collect()
}

/// Stable presentation order regardless of which probe answered first.
fn sort_for_display(entries: &mut [DriverQuotaEntry]) {
    entries.sort_by_key(|entry| {
        DRIVER_QUOTA_ORDER
            .iter()
            .position(|slug| *slug == entry.driver)
            .unwrap_or(usize::MAX)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use boss_protocol::{DriverQuotaReading, DriverQuotaWindow};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CredentialProbe(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl DriverQuotaProbe for CredentialProbe {
        fn driver(&self) -> &'static str {
            "agy"
        }
        async fn probe(&self) -> DriverQuotaOutcome {
            if self.0.load(Ordering::SeqCst) {
                CountingProbe::new("agy", 100.0).probe().await
            } else {
                DriverQuotaOutcome::Unavailable {
                    kind: DriverQuotaFailureKind::NotAuthenticated,
                    reason: "sign in".into(),
                }
            }
        }
    }

    #[tokio::test]
    async fn credential_recovery_requires_a_fresh_success_even_with_a_cached_reading() {
        let probe = Arc::new(CredentialProbe(std::sync::atomic::AtomicBool::new(true)));
        let cache = QuotaCache::new(vec![probe.clone()]);
        assert!(matches!(
            cache.snapshot(false).await.entries[0].outcome,
            DriverQuotaOutcome::Reading(_)
        ));
        probe.0.store(false, Ordering::SeqCst);
        assert!(!cache.probe_credentials("agy").await);
        assert!(!cache.probe_credentials("unknown").await);
        probe.0.store(true, Ordering::SeqCst);
        assert!(
            cache.probe_credentials("agy").await,
            "authenticated even when quota is exhausted"
        );
    }

    struct DedicatedCredentialProbe {
        driver: &'static str,
        ok: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl DriverCredentialProbe for DedicatedCredentialProbe {
        fn driver(&self) -> &'static str {
            self.driver
        }
        async fn probe_credentials(&self) -> bool {
            self.ok.load(Ordering::SeqCst)
        }
    }

    #[tokio::test]
    async fn dedicated_credential_probes_override_quota_probes_and_stay_out_of_snapshots() {
        let agy_quota = CountingProbe::new("agy", 10.0);
        let agy_cred = Arc::new(DedicatedCredentialProbe {
            driver: "agy",
            ok: std::sync::atomic::AtomicBool::new(false),
        });
        let kiro_cred = Arc::new(DedicatedCredentialProbe {
            driver: "kiro",
            ok: std::sync::atomic::AtomicBool::new(true),
        });
        let cache = QuotaCache::new(vec![agy_quota]).with_credential_probes(vec![agy_cred.clone(), kiro_cred]);

        // agy's dedicated credential probe fails even though the quota probe succeeds.
        assert!(!cache.probe_credentials("agy").await);
        agy_cred.ok.store(true, Ordering::SeqCst);
        assert!(cache.probe_credentials("agy").await);

        // kiro recovers via its dedicated credential probe without appearing in UI quota snapshots.
        assert!(cache.probe_credentials("kiro").await);
        let snapshot = cache.snapshot(false).await;
        assert!(
            snapshot.entries.iter().all(|entry| entry.driver != "kiro"),
            "credential-only probes must not pollute quota snapshots"
        );
    }

    struct CountingProbe {
        driver: &'static str,
        calls: AtomicUsize,
        percent: f64,
        spends_model_tokens: bool,
    }

    impl CountingProbe {
        fn new(driver: &'static str, percent: f64) -> Arc<Self> {
            Arc::new(Self {
                driver,
                calls: AtomicUsize::new(0),
                percent,
                spends_model_tokens: true,
            })
        }

        fn token_free(driver: &'static str, percent: f64) -> Arc<Self> {
            Arc::new(Self {
                driver,
                calls: AtomicUsize::new(0),
                percent,
                spends_model_tokens: false,
            })
        }
    }

    #[async_trait]
    impl DriverQuotaProbe for CountingProbe {
        fn driver(&self) -> &'static str {
            self.driver
        }
        fn spends_model_tokens(&self) -> bool {
            self.spends_model_tokens
        }
        async fn probe(&self) -> DriverQuotaOutcome {
            tokio::time::sleep(Duration::from_millis(1)).await;
            self.calls.fetch_add(1, Ordering::SeqCst);
            DriverQuotaOutcome::Reading(DriverQuotaReading {
                windows: Vec::new(),
                display_only_reason: None,
                credits: None,
                used_percent: self.percent,
                window: DriverQuotaWindow::Weekly,
                resets_at_epoch_s: None,
                resets_at_text: None,
                source: "test".to_owned(),
            })
        }
    }

    struct SlowProbe;

    #[async_trait]
    impl DriverQuotaProbe for SlowProbe {
        fn driver(&self) -> &'static str {
            "codex"
        }
        async fn probe(&self) -> DriverQuotaOutcome {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            unreachable!("probe should have been cut off by its deadline")
        }
    }

    fn kind_of(entry: &DriverQuotaEntry) -> Option<DriverQuotaFailureKind> {
        match &entry.outcome {
            DriverQuotaOutcome::Unavailable { kind, .. } => Some(*kind),
            DriverQuotaOutcome::Reading(_) => None,
        }
    }

    #[tokio::test]
    async fn first_read_probes_and_second_read_within_ttl_does_not() {
        let probe = CountingProbe::new("claude", 7.0);
        let cache = QuotaCache::new(vec![probe.clone()]);

        let first = cache.snapshot(false).await;
        assert_eq!(first.entries.len(), 1);
        assert!(first.generated_at_epoch_s.is_some());
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);

        let second = cache.snapshot(false).await;
        assert_eq!(second.entries.len(), 1);
        assert_eq!(
            probe.calls.load(Ordering::SeqCst),
            1,
            "opening Preferences again must not re-probe inside the TTL"
        );
    }

    #[tokio::test]
    async fn expired_ttl_triggers_exactly_one_new_cycle() {
        let probe = CountingProbe::new("claude", 7.0);
        let cache =
            QuotaCache::new(vec![probe.clone()]).with_policy(Duration::ZERO, Duration::ZERO, DEFAULT_PROBE_TIMEOUT);
        cache.snapshot(false).await;
        cache.snapshot(false).await;
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn explicit_refresh_inside_the_floor_is_throttled_not_silently_ignored() {
        let probe = CountingProbe::new("claude", 7.0);
        let cache = QuotaCache::new(vec![probe.clone()]).with_policy(
            DEFAULT_TTL,
            Duration::from_secs(3600),
            DEFAULT_PROBE_TIMEOUT,
        );
        let first = cache.snapshot(false).await;
        assert!(!first.refresh_throttled);

        let second = cache.snapshot(true).await;
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1, "floor must hold");
        assert!(
            second.refresh_throttled,
            "a declined refresh must be visible, not a frozen timestamp"
        );
        assert_eq!(second.generated_at_epoch_s, first.generated_at_epoch_s);
    }

    #[tokio::test]
    async fn explicit_refresh_past_the_floor_reprobes_even_inside_the_ttl() {
        let probe = CountingProbe::new("claude", 7.0);
        let cache = QuotaCache::new(vec![probe.clone()]).with_policy(
            Duration::from_secs(3600),
            Duration::ZERO,
            DEFAULT_PROBE_TIMEOUT,
        );
        cache.snapshot(false).await;
        let refreshed = cache.snapshot(true).await;
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
        assert!(!refreshed.refresh_throttled);
    }

    #[tokio::test]
    async fn a_hung_probe_becomes_a_timeout_entry_and_does_not_block_the_others() {
        let claude = CountingProbe::new("claude", 1.0);
        let cache = QuotaCache::new(vec![claude, Arc::new(SlowProbe)]).with_policy(
            DEFAULT_TTL,
            DEFAULT_MIN_REFRESH_INTERVAL,
            Duration::from_millis(50),
        );
        let snapshot = cache.snapshot(false).await;
        assert_eq!(snapshot.entries.len(), 2);
        let codex = snapshot
            .entries
            .iter()
            .find(|e| e.driver == "codex")
            .expect("codex entry present");
        assert_eq!(kind_of(codex), Some(DriverQuotaFailureKind::Timeout));
        assert!(
            matches!(
                snapshot
                    .entries
                    .iter()
                    .find(|e| e.driver == "claude")
                    .map(|e| &e.outcome),
                Some(DriverQuotaOutcome::Reading(_))
            ),
            "a hung driver must not suppress a healthy one",
        );
    }

    #[tokio::test]
    async fn entries_are_ordered_for_display_not_by_completion() {
        let cache = QuotaCache::new(vec![
            CountingProbe::new("agy", 4.0),
            CountingProbe::new("grok", 1.0),
            CountingProbe::new("kiro", 0.2),
            CountingProbe::new("claude", 2.0),
            CountingProbe::new("codex", 3.0),
        ]);
        let snapshot = cache.snapshot(false).await;
        let order: Vec<&str> = snapshot.entries.iter().map(|e| e.driver.as_str()).collect();
        assert_eq!(order, DRIVER_QUOTA_ORDER.to_vec());
    }

    struct FailingAgyProbe;

    #[async_trait]
    impl DriverQuotaProbe for FailingAgyProbe {
        fn driver(&self) -> &'static str {
            "agy"
        }
        async fn probe(&self) -> DriverQuotaOutcome {
            DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::ProbeFailed,
                reason: "agy could not report quota".to_owned(),
            }
        }
    }

    #[tokio::test]
    async fn a_failed_agy_probe_marks_both_group_entries() {
        let cache = QuotaCache::new(vec![Arc::new(FailingAgyProbe)]);
        let snapshot = cache.snapshot(false).await;
        assert_eq!(
            snapshot.entries.iter().map(|e| e.driver.as_str()).collect::<Vec<_>>(),
            vec!["agy", "agy-3p"]
        );
        for entry in &snapshot.entries {
            assert_eq!(kind_of(entry), Some(DriverQuotaFailureKind::ProbeFailed));
        }
    }

    #[tokio::test]
    async fn lookup_lists_agy_3p_as_pending_with_the_agy_probe() {
        let cache = QuotaCache::new(vec![CountingProbe::new("agy", 1.0)]);
        let lookup = cache.lookup(false).await;
        assert!(lookup.should_probe);
        assert_eq!(
            lookup.snapshot.pending_drivers,
            vec!["agy".to_owned(), "agy-3p".to_owned()]
        );
    }

    #[tokio::test]
    async fn lookup_does_not_probe_and_reports_when_a_cycle_is_due() {
        let probe = CountingProbe::new("claude", 7.0);
        let cache = QuotaCache::new(vec![probe.clone()]);
        let first = cache.lookup(false).await;
        assert!(first.should_probe);
        assert!(first.snapshot.entries.is_empty());
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);

        cache.snapshot(false).await;
        let warm = cache.lookup(false).await;
        assert!(!warm.should_probe);
        assert_eq!(warm.snapshot.entries.len(), 1);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn concurrent_readers_share_one_cycle() {
        let probe = CountingProbe::new("claude", 7.0);
        let cache = Arc::new(QuotaCache::new(vec![probe.clone()]));
        let a = {
            let c = Arc::clone(&cache);
            tokio::spawn(async move { c.snapshot(false).await })
        };
        let b = {
            let c = Arc::clone(&cache);
            tokio::spawn(async move { c.snapshot(false).await })
        };
        let (a, b) = (a.await.expect("join"), b.await.expect("join"));
        assert_eq!(a.entries.len(), 1);
        assert_eq!(b.entries.len(), 1);
        assert_eq!(
            probe.calls.load(Ordering::SeqCst),
            1,
            "two windows opening at once must not double-probe the providers"
        );
    }

    struct GatedProbe {
        driver: &'static str,
        gate: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl DriverQuotaProbe for GatedProbe {
        fn driver(&self) -> &'static str {
            self.driver
        }
        async fn probe(&self) -> DriverQuotaOutcome {
            self.gate.notified().await;
            DriverQuotaOutcome::Reading(DriverQuotaReading {
                windows: Vec::new(),
                display_only_reason: None,
                credits: None,
                used_percent: 9.0,
                window: DriverQuotaWindow::Weekly,
                resets_at_epoch_s: None,
                resets_at_text: None,
                source: "test".to_owned(),
            })
        }
    }

    #[tokio::test]
    async fn a_fast_driver_is_published_while_a_slow_one_is_still_pending() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let cache = Arc::new(QuotaCache::new(vec![
            CountingProbe::new("claude", 1.0),
            Arc::new(GatedProbe {
                driver: "codex",
                gate: Arc::clone(&gate),
            }),
        ]));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cycle = {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move {
                cache
                    .snapshot_with_progress(false, move |partial| {
                        let _ = tx.send(partial);
                    })
                    .await
            })
        };
        let partial = rx.recv().await.expect("claude lands first");
        assert_eq!(partial.entries.len(), 1);
        assert_eq!(partial.entries[0].driver, "claude");
        assert_eq!(partial.pending_drivers, vec!["codex".to_owned()]);
        assert!(partial.generated_at_epoch_s.is_none(), "the cycle has not finished");

        let published = cache.cached_snapshot();
        assert_eq!(published.pending_drivers, vec!["codex".to_owned()]);
        assert_eq!(published.entries, partial.entries);
        let mid = cache.lookup(false).await;
        assert!(mid.should_probe);
        assert_eq!(mid.snapshot.pending_drivers, vec!["codex".to_owned()]);

        gate.notify_one();
        let done = cycle.await.expect("join");
        assert_eq!(done.entries.len(), 2);
        assert!(done.pending_drivers.is_empty());
        assert!(done.generated_at_epoch_s.is_some());
    }

    #[tokio::test]
    async fn an_accepted_refresh_after_a_declined_one_is_not_reported_throttled() {
        let probe = CountingProbe::new("claude", 7.0);
        let cache = QuotaCache::new(vec![probe.clone()]).with_policy(
            DEFAULT_TTL,
            Duration::from_secs(3600),
            DEFAULT_PROBE_TIMEOUT,
        );
        cache.snapshot(false).await;
        let declined = cache.lookup(true).await;
        assert!(declined.snapshot.refresh_throttled);
        assert!(!declined.should_probe);
        assert!(declined.snapshot.pending_drivers.is_empty());

        // Age the cached cycle past the floor instead of sleeping through it.
        {
            let mut state = cache.locks.state.lock().unwrap();
            for entry in &mut state.snapshot.entries {
                entry.observed_at_epoch_s -= 7200;
            }
        }
        let accepted = cache.lookup(true).await;
        assert!(accepted.should_probe);
        assert!(
            !accepted.snapshot.refresh_throttled,
            "a stale decline must not describe the accepted request"
        );
        assert_eq!(accepted.snapshot.pending_drivers, vec!["claude".to_owned()]);
    }

    struct RecordingSink {
        entries: std::sync::Mutex<Vec<DriverQuotaEntry>>,
    }

    impl QuotaSnapshotSink for RecordingSink {
        fn persist(&self, entry: &DriverQuotaEntry) {
            self.entries.lock().expect("sink mutex").push(entry.clone());
        }
    }

    #[tokio::test]
    async fn every_landed_probe_is_persisted() {
        let probe = CountingProbe::new("claude", 7.0);
        let cache = QuotaCache::new(vec![probe]);
        let sink = Arc::new(RecordingSink {
            entries: std::sync::Mutex::new(Vec::new()),
        });
        cache.set_sink(sink.clone());
        cache.snapshot(false).await;
        let stored = sink.entries.lock().expect("sink mutex");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].driver, "claude");
        match &stored[0].outcome {
            DriverQuotaOutcome::Reading(reading) => assert_eq!(reading.used_percent, 7.0),
            other => panic!("expected a reading, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn app_and_background_cycles_persist_every_expanded_driver_entry() {
        for background in [false, true] {
            let cache = QuotaCache::new(vec![CountingProbe::token_free("agy", 7.0)]);
            let sink = Arc::new(RecordingSink {
                entries: std::sync::Mutex::new(Vec::new()),
            });
            cache.set_sink(sink.clone());
            if background {
                assert_eq!(cache.sample_token_free().await, 1);
            } else {
                cache.snapshot(false).await;
            }
            let snapshot = cache.cached_snapshot();
            assert_eq!(
                snapshot
                    .entries
                    .iter()
                    .map(|entry| entry.driver.as_str())
                    .collect::<Vec<_>>(),
                vec!["agy", "agy-3p"]
            );
            assert!(cache.lookup(false).await.snapshot.pending_drivers.is_empty());
            assert_eq!(*sink.entries.lock().expect("sink mutex"), snapshot.entries);
        }
    }

    #[tokio::test]
    async fn background_sampling_is_independent_of_completion_ttl() {
        let probe = CountingProbe::token_free("codex", 2.0);
        let cache = QuotaCache::new(vec![probe.clone()]);
        assert_eq!(cache.sample_token_free().await, 1);
        // Simulate a probe completing after its scheduled tick. The next tick
        // sees an app snapshot younger than DEFAULT_TTL, but must still sample.
        for expected_calls in 2..=3 {
            cache
                .locks
                .state
                .lock()
                .expect("quota cache mutex poisoned")
                .snapshot
                .generated_at_epoch_s = Some(now_epoch_s() - (DEFAULT_TTL.as_secs() as i64 - 1));
            assert_eq!(cache.sample_token_free().await, 1);
            assert_eq!(probe.calls.load(Ordering::SeqCst), expected_calls);
        }
    }

    #[tokio::test]
    async fn sample_token_free_skips_token_spending_drivers_and_keeps_their_entries() {
        let spending = CountingProbe::new("claude", 1.0);
        let free = CountingProbe::token_free("codex", 2.0);
        let cache = QuotaCache::new(vec![spending.clone(), free.clone()]).with_policy(
            Duration::from_secs(0),
            Duration::from_secs(0),
            DEFAULT_PROBE_TIMEOUT,
        );
        cache.snapshot(false).await;
        assert_eq!(spending.calls.load(Ordering::SeqCst), 1);
        assert_eq!(free.calls.load(Ordering::SeqCst), 1);

        let landed = cache.sample_token_free().await;
        assert_eq!(landed, 1);
        assert_eq!(
            spending.calls.load(Ordering::SeqCst),
            1,
            "token-spending probe must not run"
        );
        assert_eq!(free.calls.load(Ordering::SeqCst), 2);
        let snapshot = cache.lookup(false).await.snapshot;
        assert_eq!(snapshot.entries.len(), 2);
        assert!(snapshot.entries.iter().any(|e| e.driver == "claude"));
        assert!(snapshot.entries.iter().any(|e| e.driver == "codex"));
    }

    #[tokio::test]
    async fn sample_token_free_does_not_mark_the_snapshot_fresh_when_a_driver_was_skipped() {
        let spending = CountingProbe::new("claude", 1.0);
        let free = CountingProbe::token_free("codex", 2.0);
        let cache = QuotaCache::new(vec![spending, free]);
        let landed = cache.sample_token_free().await;
        assert_eq!(landed, 1);
        let lookup = cache.lookup(false).await;
        assert!(
            lookup.snapshot.generated_at_epoch_s.is_none(),
            "a partial background sample must not look like a finished cycle"
        );
        assert!(lookup.should_probe, "the skipped driver must still be due");
    }
}

#[cfg(test)]
#[path = "cache_retry_tests.rs"]
mod retry_tests;
