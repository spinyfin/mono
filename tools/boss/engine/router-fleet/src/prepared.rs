//! History-indexed fleet snapshot preparation so repeated shadow routing
//! decisions against the same loaded inputs avoid rescanning finished runs or
//! cloning quota history.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, PoisonError};

use boss_engine_router::{AllowanceId, DriverState, FleetSnapshot, Hold};
use boss_protocol::{DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_KIRO, DriverQuotaEntry, DriverTrafficSplit};
use boss_work_db::{RouterFleetFinished, RouterFleetInputs};

use crate::snapshot::{
    CapReadings, allowance_for, apply_credential_holds, apply_quota_holds, apply_running_and_demand,
    build_burn_intervals, cli_hold, credit_coverage, driver_enabled, group_samples_by_driver, overlap,
    populate_driver_windows,
};

/// Finished-run index work recorded during a shadow routing call.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FinishedIndexWorkCounts {
    /// Finished-run index lookups performed (`DriverFinishedIndex::overlap`).
    pub lookups: usize,
    /// Finished-run index entries probed while binary-searching (`DriverFinishedIndex::prefix_sum`).
    pub entries_examined: usize,
    /// Finished-run rows passed to [`DriverFinishedIndex::build`].
    pub rows_indexed: usize,
}

/// Quota-sample work recorded during a shadow routing call.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct QuotaSampleWorkCounts {
    /// Quota samples inspected while finding the latest usable sample per driver.
    pub visited: usize,
    /// Quota samples grouped into per-driver history (`clone_samples_by_driver` or
    /// `group_samples_by_driver`).
    pub grouped: usize,
}

/// Work counters recorded during a shadow routing call for verifying that
/// decision work does not scale with retained history.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DecisionWorkCounts {
    /// Quota samples visited and grouped.
    pub quota_samples: QuotaSampleWorkCounts,
    /// Finished-run index lookups, entries examined, and rows indexed.
    pub finished_index: FinishedIndexWorkCounts,
    /// Live runs inspected across all drivers.
    pub live_runs_visited: usize,
    /// Burn intervals built from scratch (`build_burn_intervals`).
    pub burn_intervals_built: usize,
    /// Burn intervals patched or restored for the excluded execution.
    pub burn_intervals_patched: usize,
}

thread_local! {
    static ACTIVE_WORK_COUNTS: Cell<Option<DecisionWorkCounts>> = const { Cell::new(None) };
}

fn bump_work_count(update: impl FnOnce(&mut DecisionWorkCounts)) {
    ACTIVE_WORK_COUNTS.with(|slot| {
        if let Some(mut counts) = slot.get() {
            update(&mut counts);
            slot.set(Some(counts));
        }
    });
}

pub(crate) fn record_quota_sample_visited() {
    bump_work_count(|c| c.quota_samples.visited += 1);
}

pub(crate) fn record_quota_samples_grouped(n: usize) {
    bump_work_count(|c| c.quota_samples.grouped += n);
}

pub(crate) fn record_finished_index_lookup() {
    bump_work_count(|c| c.finished_index.lookups += 1);
}

pub(crate) fn record_finished_index_entry_examined() {
    bump_work_count(|c| c.finished_index.entries_examined += 1);
}

pub(crate) fn record_finished_rows_indexed(n: usize) {
    bump_work_count(|c| c.finished_index.rows_indexed += n);
}

pub(crate) fn record_live_run_visited() {
    bump_work_count(|c| c.live_runs_visited += 1);
}

pub(crate) fn record_burn_interval_built() {
    bump_work_count(|c| c.burn_intervals_built += 1);
}

pub(crate) fn record_burn_interval_patched() {
    bump_work_count(|c| c.burn_intervals_patched += 1);
}

/// Run `f` on the current thread while recording [`DecisionWorkCounts`].
#[doc(hidden)]
pub fn with_work_counts<R>(f: impl FnOnce() -> R) -> (R, DecisionWorkCounts) {
    struct ResetGuard(Option<DecisionWorkCounts>);
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            ACTIVE_WORK_COUNTS.with(|slot| slot.set(self.0));
        }
    }
    let previous = ACTIVE_WORK_COUNTS.with(|slot| slot.replace(Some(DecisionWorkCounts::default())));
    let _guard = ResetGuard(previous);
    let result = f();
    let counts = ACTIVE_WORK_COUNTS.with(|slot| slot.get().unwrap_or_default());
    (result, counts)
}

pub(crate) const DRIVER_COUNT: usize = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER.len();

pub(crate) fn driver_index(slug: &str) -> Option<usize> {
    DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER
        .iter()
        .position(|candidate| *candidate == slug)
}

/// Piecewise-linear cumulative worker-seconds curve for one driver's finished
/// executions. Built once in `O(R log R)` and queried in `O(log R)`.
#[derive(Debug, Default)]
pub(crate) struct DriverFinishedIndex {
    /// Sorted, strictly increasing event timestamps.
    times: Vec<i64>,
    /// Active worker count on `[times[i], times[i + 1])`. Zero at the last entry.
    active: Vec<u64>,
    /// Exact cumulative worker-seconds on `(-inf, times[i]]` in `u128`.
    cumulative: Vec<u128>,
}

impl DriverFinishedIndex {
    pub(crate) fn build(runs: &[&RouterFleetFinished]) -> Self {
        record_finished_rows_indexed(runs.len());
        if runs.is_empty() {
            return Self::default();
        }
        let mut events: Vec<(i64, i64)> = Vec::with_capacity(runs.len() * 2);
        for row in runs {
            if row.finished_at_epoch_s <= row.started_at_epoch_s {
                continue;
            }
            events.push((row.started_at_epoch_s, 1));
            events.push((row.finished_at_epoch_s, -1));
        }
        if events.is_empty() {
            return Self::default();
        }
        events.sort_unstable_by_key(|&(t, _)| t);

        let mut times = Vec::with_capacity(events.len());
        let mut active = Vec::with_capacity(events.len());
        let mut cumulative = Vec::with_capacity(events.len());

        let mut cur_active: i64 = 0;
        let mut cum: u128 = 0;
        let mut prev_t: Option<i64> = None;

        let mut idx = 0;
        while idx < events.len() {
            let t = events[idx].0;
            let mut delta: i64 = 0;
            while idx < events.len() && events[idx].0 == t {
                delta += events[idx].1;
                idx += 1;
            }
            if let Some(pt) = prev_t {
                let dt = (t as i128 - pt as i128) as u128;
                cum = cum.saturating_add(dt.saturating_mul(cur_active as u128));
            }
            cur_active += delta;
            debug_assert!(cur_active >= 0);
            times.push(t);
            active.push(cur_active as u64);
            cumulative.push(cum);
            prev_t = Some(t);
        }

        Self {
            times,
            active,
            cumulative,
        }
    }

    /// Cumulative worker-seconds on `(-inf, t]`.
    fn prefix_sum(&self, t: i64) -> u128 {
        let lo = self.times.partition_point(|&et| {
            record_finished_index_entry_examined();
            et <= t
        });
        if lo == 0 {
            return 0;
        }
        let i = lo - 1;
        let dt = (t as i128 - self.times[i] as i128) as u128;
        self.cumulative[i].saturating_add(dt.saturating_mul(u128::from(self.active[i])))
    }

    /// Total overlap in seconds of all indexed finished runs with `[start, end]`.
    pub(crate) fn overlap(&self, start: i64, end: i64) -> u64 {
        record_finished_index_lookup();
        if start >= end || self.times.is_empty() {
            return 0;
        }
        let diff = self.prefix_sum(end).saturating_sub(self.prefix_sum(start));
        u64::try_from(diff).unwrap_or(u64::MAX)
    }
}

/// Group finished runs by driver index and build a [`DriverFinishedIndex`] for
/// each driver in one pass.
pub(crate) fn build_finished_indices(finished: &[RouterFleetFinished]) -> [DriverFinishedIndex; DRIVER_COUNT] {
    let mut grouped: [Vec<&RouterFleetFinished>; DRIVER_COUNT] = std::array::from_fn(|_| Vec::new());
    for row in finished {
        if let Some(di) = driver_index(row.driver.as_str()) {
            grouped[di].push(row);
        }
    }
    std::array::from_fn(|di| DriverFinishedIndex::build(&grouped[di]))
}

/// Group quota samples by driver, cloning each entry so prepared decisions
/// can reuse the grouped history without regrouping.
fn clone_samples_by_driver(samples: &[DriverQuotaEntry]) -> [Vec<DriverQuotaEntry>; DRIVER_COUNT] {
    record_quota_samples_grouped(samples.len());
    let mut samples_by_driver: [Vec<DriverQuotaEntry>; DRIVER_COUNT] = std::array::from_fn(|_| Vec::new());
    for sample in samples {
        if let Some(di) = driver_index(sample.driver.as_str()) {
            samples_by_driver[di].push(sample.clone());
        }
    }
    samples_by_driver
}

#[derive(Debug)]
struct LiveRun {
    execution_id: String,
    started_at: i64,
}

#[derive(Debug, Clone, Copy)]
struct BurnRef {
    end_epoch_s: i64,
    start_epoch_s: i64,
    interval_idx: usize,
    is_auxiliary: bool,
}

#[derive(Debug, Clone, Copy)]
enum ConcurrencySlot {
    Kiro,
    Bedrock,
}

#[derive(Debug)]
struct MutableSnapshot {
    snapshot: FleetSnapshot,
    /// Burn interval indices patched for the previously excluded execution,
    /// restored from `all_live_burn` on the next call.
    dirty_intervals: Vec<usize>,
}

struct HistoryIndex {
    finished_indices: [DriverFinishedIndex; DRIVER_COUNT],
    live_by_driver: [Vec<LiveRun>; DRIVER_COUNT],
    live_driver_by_exec: HashMap<String, usize>,
    base_running: [u32; DRIVER_COUNT],
    samples_by_driver: [Vec<DriverQuotaEntry>; DRIVER_COUNT],
}

struct ConcurrencyInputs {
    caps: CapReadings,
    slots: HashMap<String, ConcurrencySlot>,
}

struct BurnIndex {
    /// Burn interval references per driver, sorted by `end_epoch_s` ascending.
    by_driver_by_end: [Vec<BurnRef>; DRIVER_COUNT],
    /// Finished-only burn totals for intervals that overlap at least one live run
    /// (used only if an `all_live` total saturated at `u64::MAX`).
    finished_only: HashMap<usize, (u64, u64)>,
    /// All-live burn totals for every interval overlapped by any live run.
    all_live: HashMap<usize, (u64, u64)>,
}

struct HoldInputs {
    base: [Vec<Hold>; DRIVER_COUNT],
    cli_refusals: [Option<String>; DRIVER_COUNT],
}

/// Precomputed fleet snapshot state built once per loaded [`RouterFleetInputs`].
///
/// Reusing this across shadow routing decisions avoids cloning quota history,
/// rescanning finished runs, and reallocating burn intervals on every decision.
pub(crate) struct PreparedFleetSnapshot {
    history: HistoryIndex,
    holds: HoldInputs,
    concurrency: ConcurrencyInputs,
    burn: BurnIndex,
    mutable: Mutex<MutableSnapshot>,
}

impl PreparedFleetSnapshot {
    pub(crate) fn new(inputs: &RouterFleetInputs) -> Self {
        let finished_indices = build_finished_indices(&inputs.finished);

        let mut live_by_driver: [Vec<LiveRun>; DRIVER_COUNT] = std::array::from_fn(|_| Vec::new());
        let mut live_driver_by_exec = HashMap::with_capacity(inputs.live.len());
        let mut base_running = [0_u32; DRIVER_COUNT];
        for row in &inputs.live {
            if let Some(di) = driver_index(row.driver.as_str()) {
                base_running[di] = base_running[di].saturating_add(1);
                live_driver_by_exec.insert(row.execution_id.clone(), di);
                if let Some(started_at) = row.started_at_epoch_s {
                    live_by_driver[di].push(LiveRun {
                        execution_id: row.execution_id.clone(),
                        started_at,
                    });
                }
            }
        }

        let samples_by_driver = clone_samples_by_driver(&inputs.quota_samples);

        let mut base_drivers = BTreeMap::new();
        for slug in &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
            base_drivers.insert(
                (*slug).to_owned(),
                DriverState {
                    enabled: driver_enabled(inputs, slug),
                    credit_coverage: credit_coverage(inputs, slug),
                    ..DriverState::default()
                },
            );
        }
        apply_quota_holds(&mut base_drivers, inputs);
        apply_credential_holds(&mut base_drivers, inputs);
        apply_running_and_demand(&mut base_drivers, inputs);

        let base_holds: [Vec<Hold>; DRIVER_COUNT] = std::array::from_fn(|di| {
            let slug = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER[di];
            base_drivers
                .get(slug)
                .map(|state| state.holds.clone())
                .unwrap_or_default()
        });
        let cli_refusals: [Option<String>; DRIVER_COUNT] = std::array::from_fn(|di| {
            let slug = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER[di];
            inputs.cli_refusals.get(slug).cloned()
        });

        let concurrency_slots = inputs
            .concurrency_slots()
            .iter()
            .filter_map(|(exec_id, driver)| match driver.as_str() {
                DRIVER_SLUG_KIRO => Some((exec_id.clone(), ConcurrencySlot::Kiro)),
                DRIVER_SLUG_BEDROCK => Some((exec_id.clone(), ConcurrencySlot::Bedrock)),
                _ => None,
            })
            .collect();

        // Build finished-only burn intervals once.
        let sample_refs = group_samples_by_driver(&inputs.quota_samples);
        let mut burn_intervals = build_burn_intervals(&sample_refs, |driver, start, end| {
            driver_index(driver).map_or(0, |di| finished_indices[di].overlap(start, end))
        });

        // Index burn intervals by driver and end_epoch_s for fast live updates.
        let mut burn_by_driver_by_end: [Vec<BurnRef>; DRIVER_COUNT] = std::array::from_fn(|_| Vec::new());
        let agy_3p_idx = driver_index(DRIVER_SLUG_AGY_3P);
        for (interval_idx, interval) in burn_intervals.iter().enumerate() {
            if let Some(native_slug) = native_driver_for_allowance(interval.allowance)
                && let Some(di) = driver_index(native_slug)
            {
                burn_by_driver_by_end[di].push(BurnRef {
                    end_epoch_s: interval.end_epoch_s,
                    start_epoch_s: interval.start_epoch_s,
                    interval_idx,
                    is_auxiliary: false,
                });
            }
            if interval.allowance == AllowanceId::Gemini
                && let Some(di) = agy_3p_idx
            {
                burn_by_driver_by_end[di].push(BurnRef {
                    end_epoch_s: interval.end_epoch_s,
                    start_epoch_s: interval.start_epoch_s,
                    interval_idx,
                    is_auxiliary: true,
                });
            }
        }
        for refs in &mut burn_by_driver_by_end {
            refs.sort_unstable_by_key(|r| r.end_epoch_s);
        }

        // Apply all live runs once and remember finished-only and all-live totals
        // for the intervals actually overlapped by any live run.
        let mut finished_only_burn: HashMap<usize, (u64, u64)> = HashMap::new();
        let mut all_live_burn: HashMap<usize, (u64, u64)> = HashMap::new();
        for (di, runs) in live_by_driver.iter().enumerate() {
            if runs.is_empty() {
                continue;
            }
            let refs = &burn_by_driver_by_end[di];
            for run in runs {
                let first = refs.partition_point(|r| r.end_epoch_s <= run.started_at);
                for br in &refs[first..] {
                    let add = overlap(run.started_at, br.end_epoch_s, br.start_epoch_s, br.end_epoch_s);
                    if add == 0 {
                        continue;
                    }
                    let interval = &mut burn_intervals[br.interval_idx];
                    finished_only_burn
                        .entry(br.interval_idx)
                        .or_insert((interval.native_worker_seconds, interval.auxiliary_worker_seconds));
                    if br.is_auxiliary {
                        interval.auxiliary_worker_seconds = interval.auxiliary_worker_seconds.saturating_add(add);
                    } else {
                        interval.native_worker_seconds = interval.native_worker_seconds.saturating_add(add);
                    }
                    all_live_burn.insert(
                        br.interval_idx,
                        (interval.native_worker_seconds, interval.auxiliary_worker_seconds),
                    );
                }
            }
        }

        let snapshot = FleetSnapshot {
            drivers: base_drivers,
            now_epoch_s: 0,
            admission: Default::default(),
            burn_intervals,
        };

        Self {
            history: HistoryIndex {
                finished_indices,
                live_by_driver,
                live_driver_by_exec,
                base_running,
                samples_by_driver,
            },
            holds: HoldInputs {
                base: base_holds,
                cli_refusals,
            },
            concurrency: ConcurrencyInputs {
                caps: CapReadings::from_inputs(inputs),
                slots: concurrency_slots,
            },
            burn: BurnIndex {
                by_driver_by_end: burn_by_driver_by_end,
                finished_only: finished_only_burn,
                all_live: all_live_burn,
            },
            mutable: Mutex::new(MutableSnapshot {
                snapshot,
                dirty_intervals: Vec::new(),
            }),
        }
    }

    /// Update the reusable [`FleetSnapshot`] in place for `(excluding_execution,
    /// now_epoch_s)` and run `f` against it without cloning history.
    pub(crate) fn with_snapshot<R>(
        &self,
        excluding_execution: &str,
        now_epoch_s: i64,
        f: impl FnOnce(&FleetSnapshot) -> R,
    ) -> R {
        let mut guard = self.mutable.lock().unwrap_or_else(PoisonError::into_inner);
        let MutableSnapshot {
            snapshot,
            dirty_intervals,
        } = &mut *guard;

        // Restore any burn intervals modified by the previous excluded execution.
        for idx in dirty_intervals.drain(..) {
            record_burn_interval_patched();
            if let Some(&(native, auxiliary)) = self.burn.all_live.get(&idx) {
                let interval = &mut snapshot.burn_intervals[idx];
                interval.native_worker_seconds = native;
                interval.auxiliary_worker_seconds = auxiliary;
            }
        }

        // Remove only the excluded live run's contribution from its overlapping
        // burn intervals.
        let excluded_driver = self.history.live_driver_by_exec.get(excluding_execution).copied();
        if let Some(di) = excluded_driver
            && let Some(run) = self.history.live_by_driver[di]
                .iter()
                .find(|r| r.execution_id == excluding_execution)
        {
            let refs = &self.burn.by_driver_by_end[di];
            let first = refs.partition_point(|r| r.end_epoch_s <= run.started_at);
            for br in &refs[first..] {
                let sub = overlap(run.started_at, br.end_epoch_s, br.start_epoch_s, br.end_epoch_s);
                if sub == 0 {
                    continue;
                }
                let interval = &mut snapshot.burn_intervals[br.interval_idx];
                if br.is_auxiliary {
                    if interval.auxiliary_worker_seconds == u64::MAX {
                        let base = self.burn.finished_only.get(&br.interval_idx).map_or(0, |&(_, aux)| aux);
                        interval.auxiliary_worker_seconds = base.saturating_add(self.live_worker_seconds_excluding(
                            di,
                            br.start_epoch_s,
                            br.end_epoch_s,
                            excluding_execution,
                        ));
                    } else {
                        interval.auxiliary_worker_seconds = interval.auxiliary_worker_seconds.saturating_sub(sub);
                    }
                } else if interval.native_worker_seconds == u64::MAX {
                    let base = self.burn.finished_only.get(&br.interval_idx).map_or(0, |&(nat, _)| nat);
                    interval.native_worker_seconds = base.saturating_add(self.live_worker_seconds_excluding(
                        di,
                        br.start_epoch_s,
                        br.end_epoch_s,
                        excluding_execution,
                    ));
                } else {
                    interval.native_worker_seconds = interval.native_worker_seconds.saturating_sub(sub);
                }
                dirty_intervals.push(br.interval_idx);
                record_burn_interval_patched();
            }
        }

        let excluded_slot = self.concurrency.slots.get(excluding_execution).copied();
        snapshot.now_epoch_s = now_epoch_s;

        for (di, slug) in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER.iter().enumerate() {
            let Some(state) = snapshot.drivers.get_mut(*slug) else {
                continue;
            };
            state.running = if excluded_driver == Some(di) {
                self.history.base_running[di].saturating_sub(1)
            } else {
                self.history.base_running[di]
            };

            state.holds.clear();
            state.holds.extend_from_slice(&self.holds.base[di]);
            if let Some(reason) = &self.holds.cli_refusals[di] {
                state.holds.push(cli_hold(reason, now_epoch_s));
            }

            populate_driver_windows(
                state,
                slug,
                &self.history.samples_by_driver[di],
                now_epoch_s,
                |driver, start, end| self.worker_seconds(driver, start, end, excluding_execution),
            );

            let excluded_slug = excluded_slot.map(|slot| match slot {
                ConcurrencySlot::Kiro => DRIVER_SLUG_KIRO,
                ConcurrencySlot::Bedrock => DRIVER_SLUG_BEDROCK,
            });
            self.concurrency.caps.apply(slug, state, excluded_slug, now_epoch_s);
        }

        f(snapshot)
    }

    fn worker_seconds(&self, driver: &str, start: i64, end: i64, excluding_execution: &str) -> u64 {
        if start >= end {
            return 0;
        }
        let Some(di) = driver_index(driver) else {
            return 0;
        };
        let finished = self.history.finished_indices[di].overlap(start, end);
        let live = self.live_worker_seconds_excluding(di, start, end, excluding_execution);
        finished.saturating_add(live)
    }

    fn live_worker_seconds_excluding(&self, di: usize, start: i64, end: i64, excluding_execution: &str) -> u64 {
        let mut seconds = 0_u64;
        for run in &self.history.live_by_driver[di] {
            record_live_run_visited();
            if run.execution_id == excluding_execution {
                continue;
            }
            seconds = seconds.saturating_add(overlap(run.started_at, end, start, end));
        }
        seconds
    }
}

fn native_driver_for_allowance(allowance: AllowanceId) -> Option<&'static str> {
    DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER
        .iter()
        .copied()
        .find(|slug| allowance_for(slug) == Some(allowance))
}

#[cfg(test)]
#[path = "prepared_tests.rs"]
mod tests;
