//! Selective Done-section loading contract for `GetWorkTree`.
//!
//! The client supplies authoritative UTC epoch-second recency bucket boundaries
//! (derived from its local calendar, timezone, DST rules, and week-start
//! preference) plus the set of expanded Done bucket ids. The engine consumes
//! those boundaries unchanged, projects full card rows only for expanded
//! buckets, and returns compact per-bucket scoped counts (`DoneSectionSummary`)
//! and compact dependency references (`WorkItemReference`) for collapsed ones.

use crate::{TaskKind, TaskStatus};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Canonical bucket id for the Done column's collapsible "Merging" section.
pub const DONE_BUCKET_MERGING: &str = "merging";
/// Canonical bucket id for completed items from today.
pub const DONE_BUCKET_TODAY: &str = "today";
/// Canonical bucket id for completed items from yesterday.
pub const DONE_BUCKET_YESTERDAY: &str = "yesterday";
/// Canonical bucket id for completed items from last week.
pub const DONE_BUCKET_LAST_WEEK: &str = "last-week";
/// Canonical bucket id for older completed items (and unparseable timestamps).
pub const DONE_BUCKET_EARLIER: &str = "earlier";

/// One authoritative recency bucket boundary in UTC epoch seconds.
///
/// Matches timestamps `ts` where `start_epoch_secs <= ts < end_epoch_secs`.
/// `None` denotes an open bound (`start_epoch_secs: None` for the oldest
/// catch-all bucket; `end_epoch_secs: None` for the newest bucket).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DoneRecencyBucketBoundary {
    /// Canonical bucket id (e.g. `"today"`, `"yesterday"`, `"weekday-2"`,
    /// `"last-week"`, `"earlier"`). Must not be `"merging"`.
    pub id: String,
    /// Inclusive lower bound in UTC epoch seconds (`None` = unbounded below).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_epoch_secs: Option<i64>,
    /// Exclusive upper bound in UTC epoch seconds (`None` = unbounded above).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_epoch_secs: Option<i64>,
}

/// Client-supplied selective Done-section loading contract for `GetWorkTree`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DoneSectionSelection {
    /// Canonical bucket ids whose full card rows should be projected and
    /// returned (e.g. `["merging", "today"]`). Any bucket not in this set
    /// is collapsed: its full rows are omitted and only counts/metadata are
    /// returned.
    #[serde(default)]
    pub expanded_buckets: BTreeSet<String>,
    /// Authoritative recency buckets ordered from newest to oldest.
    pub recency_buckets: Vec<DoneRecencyBucketBoundary>,
}

impl DoneSectionSelection {
    /// Validate that bucket ids are non-empty, unique, do not collide with
    /// `"merging"`, have well-ordered bounds, and include a catch-all lower
    /// bound (`start_epoch_secs: None`).
    pub fn validate(&self) -> Result<(), String> {
        if self.recency_buckets.is_empty() {
            return Err("done_sections.recency_buckets must not be empty".into());
        }
        let mut seen = BTreeSet::new();
        let mut has_unbounded_lower = false;
        for bucket in &self.recency_buckets {
            if bucket.id.is_empty() {
                return Err("done_sections.recency_buckets contains an empty bucket id".into());
            }
            if bucket.id == DONE_BUCKET_MERGING {
                return Err("done_sections.recency_buckets must not declare reserved bucket id 'merging'".into());
            }
            if !seen.insert(bucket.id.as_str()) {
                return Err(format!(
                    "done_sections.recency_buckets contains duplicate bucket id '{}'",
                    bucket.id
                ));
            }
            if let (Some(start), Some(end)) = (bucket.start_epoch_secs, bucket.end_epoch_secs)
                && start >= end
            {
                return Err(format!(
                    "done_sections bucket '{}' has invalid bounds [{start}, {end})",
                    bucket.id
                ));
            }
            if bucket.start_epoch_secs.is_none() {
                has_unbounded_lower = true;
            }
        }
        if !has_unbounded_lower {
            return Err(
                "done_sections.recency_buckets must include a catch-all bucket with start_epoch_secs: null".into(),
            );
        }
        Ok(())
    }

    /// Return a normalized copy whose `expanded_buckets` retains only
    /// `"merging"` or ids present in `recency_buckets`.
    pub fn canonicalized(&self) -> Self {
        let valid_ids: BTreeSet<&str> = self.recency_buckets.iter().map(|b| b.id.as_str()).collect();
        let expanded_buckets = self
            .expanded_buckets
            .iter()
            .filter(|id| id.as_str() == DONE_BUCKET_MERGING || valid_ids.contains(id.as_str()))
            .cloned()
            .collect();
        Self {
            expanded_buckets,
            recency_buckets: self.recency_buckets.clone(),
        }
    }

    /// Whether full card rows for `bucket_id` are requested.
    pub fn is_expanded(&self, bucket_id: &str) -> bool {
        self.expanded_buckets.contains(bucket_id)
    }

    /// Classify a completed task timestamp (UTC epoch seconds) into one of
    /// `recency_buckets`. Unparseable (`None`) or unmatched timestamps fall
    /// into the last unbounded-lower bucket (e.g. `"earlier"`).
    pub fn classify_completed_timestamp(&self, epoch_secs: Option<i64>) -> &str {
        if let Some(ts) = epoch_secs {
            for bucket in &self.recency_buckets {
                let ge_start = bucket.start_epoch_secs.is_none_or(|start| ts >= start);
                let lt_end = bucket.end_epoch_secs.is_none_or(|end| ts < end);
                if ge_start && lt_end {
                    return bucket.id.as_str();
                }
            }
        }
        self.recency_buckets
            .iter()
            .rev()
            .find(|bucket| bucket.start_epoch_secs.is_none())
            .or_else(|| self.recency_buckets.last())
            .map(|bucket| bucket.id.as_str())
            .unwrap_or(DONE_BUCKET_EARLIER)
    }

    /// Construct standard Done recency bucket boundaries for a fixed UTC
    /// offset (`tz_offset_secs`) and week-start weekday (`first_weekday`:
    /// 1 = Sunday .. 7 = Saturday, matching Foundation's `Calendar.firstWeekday`).
    pub fn for_local_day(
        now_epoch_secs: i64,
        tz_offset_secs: i32,
        first_weekday: u8,
        expanded_buckets: impl IntoIterator<Item = String>,
    ) -> Self {
        let offset = i64::from(tz_offset_secs);
        let local_day = (now_epoch_secs + offset).div_euclid(86_400);
        let day_start = |day: i64| day * 86_400 - offset;
        let today_start = day_start(local_day);
        let yesterday_start = day_start(local_day - 1);
        // 1970-01-01 (local_day == 0) was Thursday (5 in 1=Sun..7=Sat).
        let weekday = (local_day + 4).rem_euclid(7) + 1;
        let first = i64::from(first_weekday.clamp(1, 7));
        let days_since_start_of_week = (weekday - first).rem_euclid(7);
        let start_of_week = day_start(local_day - days_since_start_of_week);
        let start_of_last_week = day_start(local_day - days_since_start_of_week - 7);

        let mut recency_buckets = vec![
            DoneRecencyBucketBoundary {
                id: DONE_BUCKET_TODAY.into(),
                start_epoch_secs: Some(today_start),
                end_epoch_secs: None,
            },
            DoneRecencyBucketBoundary {
                id: DONE_BUCKET_YESTERDAY.into(),
                start_epoch_secs: Some(yesterday_start),
                end_epoch_secs: Some(today_start),
            },
        ];
        if days_since_start_of_week >= 2 {
            for days_ago in 2..=days_since_start_of_week {
                recency_buckets.push(DoneRecencyBucketBoundary {
                    id: format!("weekday-{days_ago}"),
                    start_epoch_secs: Some(day_start(local_day - days_ago)),
                    end_epoch_secs: Some(day_start(local_day - days_ago + 1)),
                });
            }
        }
        recency_buckets.push(DoneRecencyBucketBoundary {
            id: DONE_BUCKET_LAST_WEEK.into(),
            start_epoch_secs: Some(start_of_last_week),
            end_epoch_secs: Some(start_of_week),
        });
        recency_buckets.push(DoneRecencyBucketBoundary {
            id: DONE_BUCKET_EARLIER.into(),
            start_epoch_secs: None,
            end_epoch_secs: Some(start_of_last_week),
        });

        Self {
            expanded_buckets: expanded_buckets.into_iter().collect(),
            recency_buckets,
        }
        .canonicalized()
    }
}

fn is_zero(v: &usize) -> bool {
    *v == 0
}

/// Compact per-bucket count and scope metadata returned by selective
/// `GetWorkTree` responses for every collapsible Done section (both expanded
/// and collapsed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DoneSectionSummary {
    /// Canonical bucket id (`"merging"` or one of the requested recency bucket ids).
    pub id: String,
    /// Whether full card rows for this bucket were included in `tasks`/`chores`.
    pub expanded: bool,
    /// Total non-folded cards in this bucket across the product.
    #[builder(default)]
    pub total_count: usize,
    /// Non-folded product-level chore/followup cards (`project_id IS NULL`).
    #[serde(default, skip_serializing_if = "is_zero")]
    #[builder(default)]
    pub chore_count: usize,
    /// Non-folded product-level non-chore cards (`project_id IS NULL`).
    #[serde(default, skip_serializing_if = "is_zero")]
    #[builder(default)]
    pub product_task_count: usize,
    /// Non-folded cards per `project_id` (non-zero entries only).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[builder(default)]
    pub project_counts: BTreeMap<String, usize>,
    /// Parked non-revision cards per `project_id` in this bucket (non-zero only;
    /// applies to `"merging"` when a project or in-review task is parked).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[builder(default)]
    pub parked_project_counts: BTreeMap<String, usize>,
    /// Parked non-revision product-level cards in this bucket (applies to `"merging"`).
    #[serde(default, skip_serializing_if = "is_zero")]
    #[builder(default)]
    pub parked_product_count: usize,
}

/// Compact work-item metadata for a task/chore omitted from `tasks`/`chores`
/// (e.g. in a collapsed Done bucket) that is still referenced by a visible
/// item's dependency edge. Preserves prerequisite/dependent display and
/// satisfaction checks without shipping full card rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkItemReference {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_id: Option<i64>,
    pub name: String,
    pub status: TaskStatus,
    pub kind: TaskKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<String>,
}

/// Parse a task `completed_at` / `updated_at` timestamp string into UTC epoch
/// seconds. Accepts all-digit Unix epoch seconds as well as RFC 3339 /
/// ISO 8601 (`YYYY-MM-DD[T ]HH:MM:SS[.frac][Z|±HH:MM]`).
pub fn parse_done_timestamp_secs(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed.parse::<i64>().ok();
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = trimmed.get(0..4)?.parse().ok()?;
    let month: u32 = trimmed.get(5..7)?.parse().ok()?;
    let day: u32 = trimmed.get(8..10)?.parse().ok()?;
    let hour: i64 = trimmed.get(11..13)?.parse().ok()?;
    let minute: i64 = trimmed.get(14..16)?.parse().ok()?;
    let second: i64 = trimmed.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut rest = trimmed.get(19..)?;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        rest = &after_dot[frac_len..];
    }
    let tz_offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else {
        let sign = rest.bytes().next().filter(|b| matches!(b, b'+' | b'-'))?;
        let tz = &rest[1..];
        let (tz_h, tz_m) = if tz.len() == 5 && tz.as_bytes()[2] == b':' {
            (tz[0..2].parse::<i64>().ok()?, tz[3..5].parse::<i64>().ok()?)
        } else if tz.len() == 4 {
            (tz[0..2].parse::<i64>().ok()?, tz[2..4].parse::<i64>().ok()?)
        } else {
            return None;
        };
        if tz_h > 23 || tz_m > 59 {
            return None;
        }
        let secs = tz_h * 3600 + tz_m * 60;
        if sign == b'+' { secs } else { -secs }
    };
    let days = days_from_civil(year, month, day)?;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second.min(59) - tz_offset_secs)
}

/// Howard Hinnant's civil-date to days-since-Unix-epoch conversion, with
/// calendar day validation.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    if day < 1 || day > max_day {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe as i64 - 719_468)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_done_timestamp_handles_rfc3339_offsets_and_unix_seconds() {
        assert_eq!(parse_done_timestamp_secs("1700000000"), Some(1_700_000_000));
        assert_eq!(parse_done_timestamp_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_done_timestamp_secs("2026-03-15T12:30:45.123456Z"),
            Some(1_773_577_845)
        );
        assert_eq!(
            parse_done_timestamp_secs("2026-03-15T07:30:45-05:00"),
            Some(1_773_577_845)
        );
        assert_eq!(parse_done_timestamp_secs("2026-03-15 12:30:45"), Some(1_773_577_845));
        assert_eq!(parse_done_timestamp_secs("not-a-date"), None);
        assert_eq!(parse_done_timestamp_secs("2025-02-29T00:00:00Z"), None);
        assert!(parse_done_timestamp_secs("2024-02-29T00:00:00Z").is_some());
    }

    #[test]
    fn for_local_day_respects_timezone_and_week_start_and_rollover() {
        // 2026-04-08T01:30:00Z is Wednesday in UTC, but Tuesday 20:30 in UTC-5.
        let now_utc = parse_done_timestamp_secs("2026-04-08T01:30:00Z").unwrap();
        let utc_sun = DoneSectionSelection::for_local_day(now_utc, 0, 1, ["today".into()]);
        let ids_utc: Vec<_> = utc_sun.recency_buckets.iter().map(|b| b.id.as_str()).collect();
        // Wednesday with Sunday week start => today (Wed), yesterday (Tue), weekday-2 (Mon), weekday-3 (Sun), last-week, earlier
        assert_eq!(
            ids_utc,
            ["today", "yesterday", "weekday-2", "weekday-3", "last-week", "earlier"]
        );

        let utc_mon = DoneSectionSelection::for_local_day(now_utc, 0, 2, ["today".into()]);
        let ids_mon: Vec<_> = utc_mon.recency_buckets.iter().map(|b| b.id.as_str()).collect();
        // Wednesday with Monday week start => today (Wed), yesterday (Tue), weekday-2 (Mon), last-week, earlier
        assert_eq!(ids_mon, ["today", "yesterday", "weekday-2", "last-week", "earlier"]);

        let minus5_sun = DoneSectionSelection::for_local_day(now_utc, -5 * 3600, 1, ["today".into()]);
        let ids_m5: Vec<_> = minus5_sun.recency_buckets.iter().map(|b| b.id.as_str()).collect();
        // Tuesday in UTC-5 with Sunday week start => today (Tue), yesterday (Mon), weekday-2 (Sun), last-week, earlier
        assert_eq!(ids_m5, ["today", "yesterday", "weekday-2", "last-week", "earlier"]);

        // 2026-04-08T00:30:00Z is "today" in UTC, and still "today" in UTC-5 (Tuesday 19:30).
        // 2026-04-07T23:30:00Z is "yesterday" in UTC, but "today" in UTC-5 (Tuesday 18:30)!
        let ts = parse_done_timestamp_secs("2026-04-07T23:30:00Z").unwrap();
        assert_eq!(utc_sun.classify_completed_timestamp(Some(ts)), "yesterday");
        assert_eq!(minus5_sun.classify_completed_timestamp(Some(ts)), "today");
        assert_eq!(utc_sun.classify_completed_timestamp(None), "earlier");
    }

    #[test]
    fn validation_rejects_malformed_selections() {
        let empty = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            recency_buckets: vec![],
        };
        assert!(empty.validate().is_err());

        let reserved = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            recency_buckets: vec![DoneRecencyBucketBoundary {
                id: DONE_BUCKET_MERGING.into(),
                start_epoch_secs: None,
                end_epoch_secs: None,
            }],
        };
        assert!(reserved.validate().is_err());

        let no_catch_all = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            recency_buckets: vec![DoneRecencyBucketBoundary {
                id: "today".into(),
                start_epoch_secs: Some(100),
                end_epoch_secs: None,
            }],
        };
        assert!(no_catch_all.validate().is_err());
    }
}
