//! Quota intervals measured against immutable, sparse boundary counters.
use super::*;
use boss_engine_storage_values::{QuotaRunCounterSnapshot, QuotaSampleRow};
use boss_protocol::{DriverQuotaLimit, DriverQuotaReading};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum QuotaSeriesKey {
    /// Per-allowance series from `DriverQuotaReading.windows`. Keyed by both
    /// `limit_id` and `window` so distinct model-group allowances of the same
    /// duration stay separate while a duration change does not pair across
    /// incompatible windows.
    Limit { id: String, window: DriverQuotaWindow },
    /// Legacy summary-only snapshot stored before per-window persistence.
    Summary(DriverQuotaWindow),
}

#[derive(Clone, Copy)]
pub(crate) enum WindowPoint<'a> {
    Limit(&'a DriverQuotaLimit),
    Summary(&'a DriverQuotaReading),
}

impl<'a> WindowPoint<'a> {
    fn used_percent(self) -> f64 {
        match self {
            Self::Limit(limit) => limit.used_percent,
            Self::Summary(reading) => reading.used_percent,
        }
    }

    pub(crate) fn window(self) -> DriverQuotaWindow {
        match self {
            Self::Limit(limit) => limit.window,
            Self::Summary(reading) => reading.window,
        }
    }

    fn resets_at_epoch_s(self) -> Option<i64> {
        match self {
            Self::Limit(limit) => limit.resets_at_epoch_s,
            Self::Summary(reading) => reading.resets_at_epoch_s,
        }
    }

    fn resets_at_text(self) -> Option<&'a str> {
        match self {
            Self::Limit(limit) => limit.resets_at_text.as_deref(),
            Self::Summary(reading) => reading.resets_at_text.as_deref(),
        }
    }

    pub(crate) fn limit_id(self) -> Option<&'a str> {
        match self {
            Self::Limit(limit) => Some(limit.id.as_str()),
            Self::Summary(_) => None,
        }
    }

    pub(crate) fn limit_label(self) -> Option<&'a str> {
        match self {
            Self::Limit(limit) => Some(limit.label.as_str()),
            Self::Summary(_) => None,
        }
    }

    fn model_group(self) -> Option<&'a str> {
        match self {
            Self::Limit(limit) => limit.model_group.as_deref(),
            Self::Summary(_) => None,
        }
    }

    fn covers_all_models(self) -> bool {
        match self {
            Self::Limit(limit) => limit.covers_all_models,
            // Legacy headline snapshots contain no provider-derived model scope.
            Self::Summary(_) => false,
        }
    }
}

/// Expand a reading into its allowance series, falling back to the legacy
/// summary only when no per-window readings exist. History and chart buckets
/// share these points so their window identities and labels stay consistent.
pub(crate) fn series_points(reading: &DriverQuotaReading) -> impl Iterator<Item = WindowPoint<'_>> {
    reading
        .windows
        .iter()
        .map(WindowPoint::Limit)
        .chain(reading.windows.is_empty().then_some(WindowPoint::Summary(reading)))
}

/// Pair consecutive successful quota readings per driver and allowance window,
/// and subtract immutable per-run counter captures paired by `sample_id`.
///
/// Failures stay in `samples` and are not interval endpoints; a later
/// reading of the same window pairs across a failure. Additional readings for
/// the same `(driver, window)` in the same epoch second stay in `samples`
/// without overwriting the earlier reading's anchor or mutating any prior
/// interval. Token totals are filtered to the interval's driver.
pub fn build_quota_history(
    samples: &[QuotaSampleRow],
    captures: &BTreeMap<i64, Vec<QuotaRunCounterSnapshot>>,
) -> DriverQuotaHistory {
    let deltas = token_deltas(samples, captures);
    let mut intervals = Vec::new();
    let mut last_reading: HashMap<(String, QuotaSeriesKey), (usize, i64, i64, WindowPoint<'_>)> = HashMap::new();
    for (sample_idx, row) in samples.iter().enumerate() {
        let sample = &row.entry;
        let DriverQuotaOutcome::Reading(reading) = &sample.outcome else {
            continue;
        };
        for point in series_points(reading) {
            let series_key = match point {
                WindowPoint::Limit(limit) => QuotaSeriesKey::Limit {
                    id: limit.id.clone(),
                    window: limit.window,
                },
                WindowPoint::Summary(reading) => QuotaSeriesKey::Summary(reading.window),
            };
            let key = (sample.driver.clone(), series_key);
            if let Some((start_idx, start_sample_id, start_epoch_s, start_point)) = last_reading.get(&key).copied() {
                // Multiple readings in the same second for the same driver and
                // window keep the first reading as the interval anchor so prior
                // intervals stay immutable and no subsequent delta is dropped.
                if sample.observed_at_epoch_s <= start_epoch_s {
                    continue;
                }
                let mut fold = RunFold::default();
                let mut by_model: BTreeMap<String, RunFold> = BTreeMap::new();
                let baseline = captures.get(&start_sample_id);
                let endpoint = captures.get(&row.sample_id);
                let tokens_unknown = baseline.is_none() || endpoint.is_none();
                let records = deltas
                    .get(sample.driver.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let first = records.partition_point(|(idx, _)| *idx <= start_idx);
                let last = records.partition_point(|(idx, _)| *idx <= sample_idx);
                for (_, delta) in &records[first..last] {
                    fold_quota_delta(&mut fold, delta, &sample.driver);
                    fold_quota_delta(
                        by_model.entry(label_or_none(delta.model.as_deref())).or_default(),
                        delta,
                        &sample.driver,
                    );
                }
                intervals.push(
                    DriverQuotaHistoryInterval::builder()
                        .driver(&sample.driver)
                        .maybe_limit_id(point.limit_id())
                        .maybe_limit_label(point.limit_label())
                        .maybe_model_group(point.model_group())
                        .covers_all_models(point.covers_all_models())
                        .tokens_unknown(tokens_unknown)
                        .crossed_reset(crossed_reset(start_point, point, sample.observed_at_epoch_s))
                        .by_model(finish_buckets(by_model))
                        .end_epoch_s(sample.observed_at_epoch_s)
                        .end_used_percent(point.used_percent())
                        .start_epoch_s(start_epoch_s)
                        .start_used_percent(start_point.used_percent())
                        .tokens(fold.finish())
                        .window(point.window())
                        .build(),
                );
            }
            last_reading.insert(key, (sample_idx, row.sample_id, sample.observed_at_epoch_s, point));
        }
    }
    DriverQuotaHistory {
        intervals,
        samples: samples.iter().map(|row| row.entry.clone()).collect(),
    }
}

fn crossed_reset(start: WindowPoint<'_>, end: WindowPoint<'_>, end_observed_at: i64) -> bool {
    if start.resets_at_epoch_s().is_some_and(|reset| reset <= end_observed_at) {
        return true;
    }
    if let (Some(start_reset), Some(end_reset)) = (start.resets_at_epoch_s(), end.resets_at_epoch_s())
        && start_reset != end_reset
    {
        return true;
    }
    if let (Some(start_text), Some(end_text)) = (start.resets_at_text(), end.resets_at_text())
        && start_text != end_text
    {
        return true;
    }
    if start.resets_at_epoch_s().is_none()
        && end.resets_at_epoch_s().is_none()
        && end.used_percent() < start.used_percent()
    {
        return true;
    }
    false
}

struct QuotaCounterDelta {
    model: Option<String>,
    tokens: RunTokens,
    agent_active_ms: Option<i64>,
    usage_unavailable: bool,
}

fn fold_quota_delta(fold: &mut RunFold, delta: &QuotaCounterDelta, driver: &str) {
    // Captures hold the stored counters, so a Codex delta's `input` still
    // contains its cache reads. The subtraction commutes with taking the
    // difference of two captures, so normalising the delta is exact.
    let tokens = normalise_run_tokens(Some(driver), delta.tokens);
    fold.add(&RunSample {
        tokens,
        agent_active_ms: delta.agent_active_ms,
        usage_unavailable: delta.usage_unavailable.then_some("usage unavailable"),
        usd: UsdOutcome::NotRequested,
        credit_billed: is_credit_billed_run(Some(driver), tokens, false),
        provider_credits: None,
        convention: input_convention(Some(driver).filter(|slug| !slug.is_empty())),
    });
}

/// Index per-step deltas once per driver in `samples` order. Captures are
/// sparse: a run absent from a capture is treated as unchanged, and a finished
/// run whose counters did not change emits no delta even when some counter
/// classes are absent or usage is unavailable.
fn token_deltas<'a>(
    samples: &'a [QuotaSampleRow],
    captures: &'a BTreeMap<i64, Vec<QuotaRunCounterSnapshot>>,
) -> HashMap<&'a str, Vec<(usize, QuotaCounterDelta)>> {
    let mut deltas: HashMap<&'a str, Vec<(usize, QuotaCounterDelta)>> = HashMap::new();
    let mut driver_state: HashMap<&'a str, (i64, HashMap<&'a str, &'a QuotaRunCounterSnapshot>)> = HashMap::new();

    for (sample_idx, row) in samples.iter().enumerate() {
        let Some(records) = captures.get(&row.sample_id) else {
            continue;
        };
        let driver = row.entry.driver.as_str();
        let observed_at = row.entry.observed_at_epoch_s;
        if let Some((prev_at, last_state)) = driver_state.get_mut(driver) {
            let driver_deltas = deltas.entry(driver).or_default();
            for current in records {
                let baseline = last_state.get(current.run_id.as_str()).copied();
                let could_have_spent = match baseline {
                    None => true,
                    Some(prev) => !prev.finished || !prev.counters_equal(current),
                };
                if could_have_spent {
                    driver_deltas.push((sample_idx, quota_counter_delta(current, baseline, *prev_at)));
                }
                last_state.insert(current.run_id.as_str(), current);
            }
            *prev_at = observed_at;
        } else {
            let initial = records.iter().map(|record| (record.run_id.as_str(), record)).collect();
            driver_state.insert(driver, (observed_at, initial));
        }
    }
    deltas
}

fn quota_counter_delta(
    current: &QuotaRunCounterSnapshot,
    previous: Option<&QuotaRunCounterSnapshot>,
    start: i64,
) -> QuotaCounterDelta {
    let new_run = previous.is_none() && current.created_at_epoch_s >= start;
    fn subtract(end: Option<i64>, start: Option<i64>, new_run: bool) -> Option<i64> {
        let start = if new_run { Some(0) } else { start }?;
        end.and_then(|end| end.checked_sub(start)).filter(|delta| *delta >= 0)
    }
    QuotaCounterDelta {
        model: current.model.clone(),
        tokens: RunTokens {
            input: subtract(current.input_tokens, previous.and_then(|p| p.input_tokens), new_run),
            output: subtract(current.output_tokens, previous.and_then(|p| p.output_tokens), new_run),
            cache_creation: subtract(
                current.cache_creation_tokens,
                previous.and_then(|p| p.cache_creation_tokens),
                new_run,
            ),
            cache_read: subtract(
                current.cache_read_tokens,
                previous.and_then(|p| p.cache_read_tokens),
                new_run,
            ),
        },
        agent_active_ms: subtract(
            current.agent_active_ms,
            previous.and_then(|p| p.agent_active_ms),
            new_run,
        ),
        usage_unavailable: current.usage_unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::DriverQuotaEntry;

    fn weekly_reading(sample_id: i64, driver: &str, at: i64, percent: f64) -> QuotaSampleRow {
        QuotaSampleRow {
            sample_id,
            entry: DriverQuotaEntry {
                driver: driver.to_owned(),
                observed_at_epoch_s: at,
                outcome: DriverQuotaOutcome::Reading(
                    DriverQuotaReading::builder()
                        .used_percent(percent)
                        .window(DriverQuotaWindow::Weekly)
                        .source("test")
                        .build(),
                ),
            },
        }
    }

    /// One run's counters as stored at a reading.
    fn stored_counters(run_id: &str, input: i64, cache_read: i64, finished: bool) -> QuotaRunCounterSnapshot {
        QuotaRunCounterSnapshot::builder()
            .run_id(run_id)
            .created_at_epoch_s(150)
            .input_tokens(input)
            .output_tokens(10)
            .cache_creation_tokens(0)
            .cache_read_tokens(cache_read)
            .finished(finished)
            .build()
    }

    #[test]
    fn history_carries_all_models_independently_of_summary() {
        let mut samples = vec![
            weekly_reading(1, "codex", 100, 3.0),
            weekly_reading(2, "codex", 200, 4.0),
        ];
        for sample in &mut samples {
            let DriverQuotaOutcome::Reading(reading) = &mut sample.entry.outcome else {
                unreachable!()
            };
            reading.windows = vec![
                DriverQuotaLimit::builder()
                    .id("codex:secondary")
                    .label("secondary")
                    .applies_to_dispatch(true)
                    .covers_all_models(true)
                    .used_percent(reading.used_percent)
                    .window(DriverQuotaWindow::Weekly)
                    .source("test")
                    .build(),
            ];
        }
        let history = build_quota_history(&samples, &BTreeMap::new());
        assert!(history.intervals[0].covers_all_models);
    }

    #[test]
    fn codex_cache_reads_are_counted_once() {
        let samples = vec![
            weekly_reading(1, "claude", 100, 3.0),
            weekly_reading(2, "codex", 100, 10.0),
            weekly_reading(3, "claude", 200, 4.5),
            weekly_reading(4, "codex", 200, 11.0),
            weekly_reading(5, "codex", 300, 12.0),
        ];
        // Both runs store input 100 and cache reads 80. Codex's stored input
        // includes those reads; Claude's does not.
        let captures = BTreeMap::from([
            (1, vec![]),
            (2, vec![]),
            (3, vec![stored_counters("run_c", 100, 80, true)]),
            (4, vec![stored_counters("run_x", 100, 80, false)]),
            // The same Codex run later: 50 more input, 30 of it cached.
            (5, vec![stored_counters("run_x", 150, 110, true)]),
        ]);
        let history = build_quota_history(&samples, &captures);
        let interval = |driver: &str, start: i64| {
            history
                .intervals
                .iter()
                .find(|i| i.driver == driver && i.start_epoch_s == start)
                .expect("interval")
        };
        let claude = interval("claude", 100);
        assert_eq!(claude.tokens.input_tokens, Some(100));
        assert_eq!(claude.tokens.cache_read_tokens, Some(80));
        assert_eq!(claude.tokens.total_tokens, 190);
        let codex = interval("codex", 100);
        assert_eq!(codex.tokens.input_tokens, Some(20));
        assert_eq!(codex.tokens.cache_read_tokens, Some(80));
        assert_eq!(codex.tokens.total_tokens, 110);
        assert!(!codex.tokens.contains_gross);
        // A later step of the same run is the difference of two stored
        // captures, normalised the same way.
        let codex_later = interval("codex", 200);
        assert_eq!(codex_later.tokens.input_tokens, Some(20));
        assert_eq!(codex_later.tokens.cache_read_tokens, Some(30));
        assert_eq!(codex_later.tokens.total_tokens, 50);
    }
}
