//! Read-only execution corrections from the durable ledger, in the report's
//! database snapshot. A suspension quantity never becomes a fabricated edge.

use std::collections::BTreeMap;

use boss_host_suspension::{OverlapCoverage, SampleBracket, SuspensionOverlap, bounded_suspension_overlap};
use boss_protocol::{DurationCorrection, ExecutionDurationTiming, TimingQuality};

use super::*;

const RESOLUTION_MS: u64 = 1_000;

pub(crate) struct ExecutionTimingWindow<'a> {
    pub host_id: &'a str,
    pub start_wall_unix_ms: i64,
    pub end_wall_unix_ms: i64,
}

struct IndexedWindows<T> {
    items: Vec<T>,
    starts: Vec<i64>,
    ends: Vec<i64>,
    prefix_max_end: Vec<i64>,
}

impl<T> IndexedWindows<T> {
    fn new(items: Vec<T>, bounds: impl Fn(&T) -> (i64, i64)) -> Self {
        let mut starts = Vec::with_capacity(items.len());
        let mut ends = Vec::with_capacity(items.len());
        let mut prefix_max_end = Vec::with_capacity(items.len());
        let mut max_end = i64::MIN;
        for item in &items {
            let (a, b) = bounds(item);
            let lo = a.min(b);
            let hi = a.max(b);
            starts.push(lo);
            ends.push(hi);
            max_end = max_end.max(hi);
            prefix_max_end.push(max_end);
        }
        Self {
            items,
            starts,
            ends,
            prefix_max_end,
        }
    }

    fn overlapping(&self, start: i64, end: i64, cap: usize) -> Vec<&T> {
        let upper = self.starts.partition_point(|&lo| lo <= end);
        let lower = self.prefix_max_end[..upper].partition_point(|&hi| hi < start);
        (lower..upper)
            .filter(|&i| self.ends[i] >= start)
            .take(cap)
            .map(|i| &self.items[i])
            .collect()
    }
}

/// Host suspension brackets covering one host's span, indexed for window
/// lookups. Shared by the execution projection and the per-turn projection so
/// both read the ledger the same way.
pub(crate) struct HostBracketWindows(IndexedWindows<StoredHostTimingBracket>);

/// Single-target spans are bounded at the query level; batched spans are read
/// whole and capped per window instead.
fn single_target_limit(target_count: usize) -> Option<i64> {
    (target_count == 1).then_some(HOST_TIMING_WINDOW_QUERY_MAX)
}

impl HostBracketWindows {
    pub(crate) fn load(
        conn: &Connection,
        host: &str,
        min_start: i64,
        max_end: i64,
        target_count: usize,
    ) -> Result<Self> {
        let brackets =
            query_host_suspension_brackets(conn, host, min_start, max_end, single_target_limit(target_count))?;
        Ok(Self(IndexedWindows::new(brackets, |b| {
            (b.start_wall_unix_ms, b.end_wall_unix_ms)
        })))
    }

    pub(crate) fn overlapping(&self, start: i64, end: i64) -> Vec<&StoredHostTimingBracket> {
        self.0.overlapping(start, end, HOST_TIMING_WINDOW_QUERY_MAX as usize)
    }
}

/// Sleep overlap of one wall window against the brackets that overlap it,
/// with the discontinuity, query-cap and coverage-start facts every caller
/// must apply before trusting the overlap.
pub(crate) struct WindowOverlap {
    pub sleep: SuspensionOverlap,
    pub measured: Vec<SampleBracket>,
    pub discontinuity: bool,
    /// The bracket query hit its hard cap, so a later discontinuity may be omitted.
    pub capped: bool,
    /// The window starts before host timing was first recorded.
    pub before_coverage: bool,
}

pub(crate) fn classify_window_overlap(
    host: &str,
    start: i64,
    end: i64,
    since: Option<i64>,
    stored: &[&StoredHostTimingBracket],
    resolution_ms: u64,
) -> WindowOverlap {
    let measured: Vec<_> = stored.iter().filter_map(|b| b.measured.clone()).collect();
    let sleep = bounded_suspension_overlap(host, start, end, &measured, resolution_ms);
    let discontinuity = sleep.coverage == OverlapCoverage::Discontinuity
        || stored.iter().any(|b| {
            b.discontinuity.is_some()
                && touches(
                    start,
                    end,
                    b.start_wall_unix_ms.min(b.end_wall_unix_ms),
                    b.start_wall_unix_ms.max(b.end_wall_unix_ms),
                )
        });
    WindowOverlap {
        sleep,
        measured,
        discontinuity,
        capped: stored.len() >= HOST_TIMING_WINDOW_QUERY_MAX as usize,
        before_coverage: since.is_none_or(|s| start < s.saturating_mul(1000)),
    }
}

pub(crate) fn project_execution_timings(
    conn: &Connection,
    windows: &[ExecutionTimingWindow<'_>],
    since: Option<i64>,
) -> Result<Vec<ExecutionDurationTiming>> {
    if windows.is_empty() {
        return Ok(Vec::new());
    }
    let has_ledger: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM host_suspension_brackets LIMIT 1)
            OR EXISTS (SELECT 1 FROM engine_availability_intervals LIMIT 1)",
        [],
        |row| row.get(0),
    )?;
    if !has_ledger {
        return Ok(windows
            .iter()
            .map(|window| {
                project(
                    window.host_id,
                    window.start_wall_unix_ms,
                    window.end_wall_unix_ms,
                    since,
                    &[],
                    &[],
                )
            })
            .collect());
    }
    let mut by_host: BTreeMap<&str, (i64, i64, Vec<usize>)> = BTreeMap::new();
    for (idx, window) in windows.iter().enumerate() {
        by_host
            .entry(window.host_id)
            .and_modify(|(min_start, max_end, indices)| {
                *min_start = (*min_start).min(window.start_wall_unix_ms);
                *max_end = (*max_end).max(window.end_wall_unix_ms);
                indices.push(idx);
            })
            .or_insert_with(|| (window.start_wall_unix_ms, window.end_wall_unix_ms, vec![idx]));
    }
    let mut results: Vec<Option<ExecutionDurationTiming>> = vec![None; windows.len()];
    for (host, (min_start, max_end, indices)) in by_host {
        let limit = single_target_limit(indices.len());
        let brackets = HostBracketWindows::load(conn, host, min_start, max_end, indices.len())?;
        let availability = IndexedWindows::new(
            query_engine_availability_intervals(conn, host, min_start, max_end, limit)?,
            |a| (a.lower_bound_wall_unix_ms, a.upper_bound_wall_unix_ms),
        );
        for idx in indices {
            let window = &windows[idx];
            let exec_brackets = brackets.overlapping(window.start_wall_unix_ms, window.end_wall_unix_ms);
            let exec_availability = availability.overlapping(
                window.start_wall_unix_ms,
                window.end_wall_unix_ms,
                HOST_TIMING_WINDOW_QUERY_MAX as usize,
            );
            results[idx] = Some(project(
                host,
                window.start_wall_unix_ms,
                window.end_wall_unix_ms,
                since,
                &exec_brackets,
                &exec_availability,
            ));
        }
    }
    Ok(results
        .into_iter()
        .map(|result| result.expect("every execution timing window projected"))
        .collect())
}

#[cfg(test)]
pub(crate) fn project_execution_timing(
    conn: &Connection,
    host: &str,
    start: i64,
    end: i64,
    since: Option<i64>,
) -> Result<ExecutionDurationTiming> {
    let mut projected = project_execution_timings(
        conn,
        &[ExecutionTimingWindow {
            host_id: host,
            start_wall_unix_ms: start,
            end_wall_unix_ms: end,
        }],
        since,
    )?;
    Ok(projected.pop().expect("single window projected"))
}

fn touches(start: i64, end: i64, lo: i64, hi: i64) -> bool {
    if start == end || lo == hi {
        lo <= end && hi >= start
    } else {
        lo < end && hi > start
    }
}

fn project(
    host: &str,
    start: i64,
    end: i64,
    since: Option<i64>,
    stored: &[&StoredHostTimingBracket],
    availability: &[&EngineAvailabilityInterval],
) -> ExecutionDurationTiming {
    let span = end.saturating_sub(start) as u64;
    let WindowOverlap {
        sleep,
        measured,
        discontinuity,
        capped,
        before_coverage,
    } = classify_window_overlap(host, start, end, since, stored, RESOLUTION_MS);
    // Reaching the hard cap is conservatively incomplete, even if the rows
    // happen to cover the window: a later discontinuity may be omitted.
    let quality = if capped {
        TimingQuality::QueryLimit
    } else if discontinuity {
        TimingQuality::Discontinuity
    } else if before_coverage {
        TimingQuality::BeforeCoverage
    } else {
        match sleep.coverage {
            OverlapCoverage::Full if sleep.point_suspended_ms.is_some() => TimingQuality::Measured,
            OverlapCoverage::Full | OverlapCoverage::Partial => TimingQuality::Partial,
            _ => TimingQuality::Missing,
        }
    };
    let bounds_valid = !matches!(quality, TimingQuality::Discontinuity | TimingQuality::QueryLimit);
    let sleep_min = sleep.suspended_min_ms.min(span);
    let sleep_max = sleep.suspended_max_ms.saturating_add(sleep.uncovered_ms).min(span);
    let wall_excl_sleep = correction(quality, span, sleep_min, sleep_max, bounds_valid);

    let relevant: Vec<_> = availability
        .iter()
        .filter(|a| {
            touches(
                start,
                end,
                a.lower_bound_wall_unix_ms.min(a.upper_bound_wall_unix_ms),
                a.lower_bound_wall_unix_ms.max(a.upper_bound_wall_unix_ms),
            )
        })
        .collect();
    let reversed = relevant
        .iter()
        .any(|a| a.upper_bound_wall_unix_ms < a.lower_bound_wall_unix_ms);
    let uncertain_exit = relevant.iter().any(|a| !a.confirmed);
    let confirmed = union_windows(
        start,
        end,
        relevant
            .iter()
            .filter(|a| a.confirmed)
            .map(|a| (a.lower_bound_wall_unix_ms, a.upper_bound_wall_unix_ms)),
    );
    let possible = union_windows(
        start,
        end,
        relevant
            .iter()
            .map(|a| (a.lower_bound_wall_unix_ms, a.upper_bound_wall_unix_ms)),
    );
    // |sleep ∪ down| = |down| + |sleep outside down|. Subtracting
    // two independently summed overlaps would count sleep during restart twice.
    let confirmed_union = union_suspension_bounds(host, start, end, &measured, &confirmed);
    let possible_union = union_suspension_bounds(host, start, end, &measured, &possible);
    let down_quality = if availability.len() >= HOST_TIMING_WINDOW_QUERY_MAX as usize {
        TimingQuality::QueryLimit
    } else if reversed {
        TimingQuality::Discontinuity
    } else if matches!(quality, TimingQuality::Measured | TimingQuality::Partial) {
        if uncertain_exit {
            TimingQuality::UncertainExit
        } else if sleep.coverage == OverlapCoverage::Full {
            TimingQuality::Measured
        } else {
            quality
        }
    } else {
        quality
    };
    let down_bounds_valid =
        bounds_valid && !matches!(down_quality, TimingQuality::Discontinuity | TimingQuality::QueryLimit);
    let wall_excl_sleep_and_engine_down = correction(
        down_quality,
        span,
        confirmed_union.lower,
        possible_union.upper,
        down_bounds_valid,
    );
    ExecutionDurationTiming::builder()
        .host_id(host)
        .maybe_coverage_start_epoch_s(since)
        .covered_ms(sleep.covered_ms)
        .uncovered_ms(sleep.uncovered_ms)
        .resolution_ms(RESOLUTION_MS)
        .wall_excl_sleep(wall_excl_sleep)
        .wall_excl_sleep_and_engine_down(wall_excl_sleep_and_engine_down)
        .maybe_engine_unavailable_min_ms(down_bounds_valid.then(|| window_length(&confirmed)))
        .maybe_engine_unavailable_max_ms(down_bounds_valid.then(|| {
            window_length(&possible)
                .saturating_add(possible_union.uncovered_outside_down)
                .min(span)
        }))
        .build()
}

fn correction(quality: TimingQuality, span: u64, min: u64, max: u64, valid: bool) -> DurationCorrection {
    let lower = span.saturating_sub(max);
    let upper = span.saturating_sub(min);
    let quality = if quality == TimingQuality::Measured && upper - lower > RESOLUTION_MS {
        TimingQuality::Partial
    } else {
        quality
    };
    DurationCorrection {
        quality,
        point_ms: (valid && quality == TimingQuality::Measured && upper - lower <= RESOLUTION_MS)
            .then(|| lower + (upper - lower) / 2),
        lower_bound_ms: valid.then_some(lower),
        upper_bound_ms: valid.then_some(upper),
    }
}

fn union_windows(start: i64, end: i64, windows: impl Iterator<Item = (i64, i64)>) -> Vec<(i64, i64)> {
    let mut windows: Vec<_> = windows
        .map(|(a, b)| (a.max(start), b.min(end)))
        .filter(|(a, b)| a < b)
        .collect();
    windows.sort_unstable();
    let mut union: Vec<(i64, i64)> = Vec::new();
    for (a, b) in windows {
        if let Some(last) = union.last_mut()
            && a <= last.1
        {
            last.1 = last.1.max(b);
        } else {
            union.push((a, b));
        }
    }
    union
}

fn window_length(windows: &[(i64, i64)]) -> u64 {
    windows.iter().map(|(a, b)| (b - a) as u64).sum()
}

struct UnionBounds {
    lower: u64,
    upper: u64,
    uncovered_outside_down: u64,
}

fn union_suspension_bounds(
    host: &str,
    start: i64,
    end: i64,
    brackets: &[SampleBracket],
    down: &[(i64, i64)],
) -> UnionBounds {
    let mut lower = window_length(down);
    let mut upper = lower;
    let mut uncovered_outside_down = 0u64;
    let mut cursor = start;
    for &(a, b) in down.iter().chain(std::iter::once(&(end, end))) {
        if cursor < a {
            let overlap = bounded_suspension_overlap(host, cursor, a, brackets, RESOLUTION_MS);
            lower = lower.saturating_add(overlap.suspended_min_ms);
            upper = upper
                .saturating_add(overlap.suspended_max_ms)
                .saturating_add(overlap.uncovered_ms);
            uncovered_outside_down = uncovered_outside_down.saturating_add(overlap.uncovered_ms);
        }
        cursor = b;
    }
    let span = (end - start) as u64;
    UnionBounds {
        lower: lower.min(span),
        upper: upper.min(span),
        uncovered_outside_down: uncovered_outside_down.min(span),
    }
}

#[cfg(test)]
#[path = "host_timing_projection_tests.rs"]
mod tests;
