//! Conservative chart buckets over the existing immutable quota intervals.
use std::collections::BTreeMap;

use boss_protocol::{
    DriverQuotaHistory, DriverQuotaOutcome, DriverQuotaUsageBucket, DriverQuotaWindow, UsageBucketWidth,
};
use boss_usage_report::series::bucket_start_epoch_s;

type Key = (String, String, i64);

fn key(driver: &str, limit: Option<&str>, window: DriverQuotaWindow, start: i64) -> Key {
    (driver.to_owned(), format!("{limit:?}/{window:?}"), start)
}

fn empty(
    driver: &str,
    id: Option<&str>,
    label: Option<&str>,
    window: DriverQuotaWindow,
    start: i64,
) -> DriverQuotaUsageBucket {
    DriverQuotaUsageBucket::builder()
        .driver(driver)
        .maybe_limit_id(id)
        .maybe_limit_label(label)
        .window(window)
        .start_epoch_s(start)
        .crossed_reset(false)
        .has_gap(false)
        .observed_seconds(0)
        .build()
}

/// Attribute whole observed pairs to the bucket containing their endpoint.
/// Splitting a pair would invent the timing of quota burn and tokens.
/// A gap or failed probe is excluded from that bucket's sums; a reset is
/// excluded from the quota delta and keeps measured tokens. Other intervals
/// in the same bucket still contribute. `has_gap` / `crossed_reset` mark the
/// bucket so the card can show those intervals without blanking the rest.
/// An idle measured interval (`runs_total == 0`, both captures present)
/// contributes zero of every class. Missing classes, unmeasured runs and
/// credit-billed / gross intervals stay unknown and do not become zero.
pub fn build_quota_usage_buckets(
    history: &DriverQuotaHistory,
    width: UsageBucketWidth,
    max_gap_seconds: i64,
) -> Vec<DriverQuotaUsageBucket> {
    let mut buckets: BTreeMap<Key, DriverQuotaUsageBucket> = BTreeMap::new();
    let mut failures: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
    for sample in &history.samples {
        let start = bucket_start_epoch_s(sample.observed_at_epoch_s, width);
        match &sample.outcome {
            DriverQuotaOutcome::Reading(reading) => {
                let windows: Vec<_> = if reading.windows.is_empty() {
                    vec![(None, None, reading.window)]
                } else {
                    reading
                        .windows
                        .iter()
                        .map(|w| (Some(w.id.as_str()), Some(w.label.as_str()), w.window))
                        .collect()
                };
                for (id, label, window) in windows {
                    buckets
                        .entry(key(&sample.driver, id, window, start))
                        .or_insert_with(|| empty(&sample.driver, id, label, window, start));
                }
            }
            DriverQuotaOutcome::Unavailable { .. } => {
                failures
                    .entry(&sample.driver)
                    .or_default()
                    .push(sample.observed_at_epoch_s);
            }
        }
    }
    for interval in &history.intervals {
        let start = bucket_start_epoch_s(interval.end_epoch_s, width);
        let failed = failures.get(interval.driver.as_str()).is_some_and(|times| {
            let index = times.partition_point(|at| *at <= interval.start_epoch_s);
            times.get(index).is_some_and(|at| *at < interval.end_epoch_s)
        });
        let gap = failed || interval.end_epoch_s - interval.start_epoch_s > max_gap_seconds;
        {
            let bucket = buckets
                .entry(key(
                    &interval.driver,
                    interval.limit_id.as_deref(),
                    interval.window,
                    start,
                ))
                .or_insert_with(|| {
                    empty(
                        &interval.driver,
                        interval.limit_id.as_deref(),
                        interval.limit_label.as_deref(),
                        interval.window,
                        start,
                    )
                });
            bucket.has_gap |= gap;
            bucket.crossed_reset |= interval.crossed_reset;
        }
        if gap {
            continue;
        }
        let bucket = buckets
            .get_mut(&key(
                &interval.driver,
                interval.limit_id.as_deref(),
                interval.window,
                start,
            ))
            .expect("inserted bucket");
        let first = bucket.observed_seconds == 0;
        bucket.observed_seconds += interval.end_epoch_s - interval.start_epoch_s;
        if !interval.crossed_reset {
            let delta = interval.end_used_percent - interval.start_used_percent;
            if delta.is_finite() {
                *bucket.used_percent_change.get_or_insert(0.0) += delta;
            } else {
                bucket.has_gap = true;
            }
        }
        let tokens = &interval.tokens;
        let idle = !interval.tokens_unknown && tokens.runs_total == 0;
        let unknown = interval.tokens_unknown || tokens.runs_unmeasured > 0 || tokens.contains_gross;
        for (total, value) in [
            (&mut bucket.input_tokens, tokens.input_tokens),
            (&mut bucket.output_tokens, tokens.output_tokens),
            (&mut bucket.cache_creation_tokens, tokens.cache_creation_tokens),
            (&mut bucket.cache_read_tokens, tokens.cache_read_tokens),
        ] {
            let value = if idle {
                Some(0)
            } else {
                (!unknown).then_some(value).flatten()
            };
            *total = if first {
                value
            } else {
                total.zip(value).and_then(|(a, b)| a.checked_add(b))
            };
        }
    }
    // A failed probe after the last successful pair still makes its bucket
    // incomplete. Keep failures visible even when no pair crosses them.
    let templates: BTreeMap<_, _> = buckets
        .iter()
        .map(|((driver, series, _), bucket)| ((driver.clone(), series.clone()), bucket.clone()))
        .collect();
    for ((driver, series), template) in templates {
        for at in failures.get(driver.as_str()).into_iter().flatten() {
            let start = bucket_start_epoch_s(*at, width);
            buckets
                .entry((driver.clone(), series.clone(), start))
                .or_insert_with(|| {
                    empty(
                        &driver,
                        template.limit_id.as_deref(),
                        template.limit_label.as_deref(),
                        template.window,
                        start,
                    )
                })
                .has_gap = true;
        }
    }
    buckets.into_values().collect()
}

#[cfg(test)]
#[path = "quota_series_tests.rs"]
mod tests;
