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
    /// Also project the chain root (and its folded revisions) of every visible
    /// revision, even when that root's Done bucket is collapsed. The navigator
    /// shows one row per family, so a visible revision needs its root.
    #[serde(default)]
    pub visible_revision_roots: bool,
}

impl DoneSectionSelection {
    /// Validate that bucket ids are non-empty, unique, do not collide with
    /// `"merging"`, and form a contiguous, non-overlapping newest-to-oldest
    /// partition of `(-∞, +∞)` (open upper bound on the newest bucket, open
    /// catch-all lower bound on the oldest bucket).
    pub fn validate(&self) -> Result<(), String> {
        if self.recency_buckets.is_empty() {
            return Err("done_sections.recency_buckets must not be empty".into());
        }
        let mut seen = BTreeSet::new();
        let last_idx = self.recency_buckets.len() - 1;
        for (idx, bucket) in self.recency_buckets.iter().enumerate() {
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
            if idx == 0 && bucket.end_epoch_secs.is_some() {
                return Err(format!(
                    "done_sections newest bucket '{}' must have end_epoch_secs: null",
                    bucket.id
                ));
            }
            if idx > 0 && bucket.end_epoch_secs.is_none() {
                return Err(format!(
                    "done_sections bucket '{}' must specify end_epoch_secs (only the newest bucket may be unbounded above)",
                    bucket.id
                ));
            }
            if idx < last_idx && bucket.start_epoch_secs.is_none() {
                return Err(format!(
                    "done_sections bucket '{}' must specify start_epoch_secs (only the oldest catch-all bucket may be unbounded below)",
                    bucket.id
                ));
            }
            if idx == last_idx && bucket.start_epoch_secs.is_some() {
                return Err(
                    "done_sections.recency_buckets must end with a catch-all bucket with start_epoch_secs: null".into(),
                );
            }
            if idx > 0 {
                let prev = &self.recency_buckets[idx - 1];
                let prev_start = prev.start_epoch_secs.expect("checked non-last start_epoch_secs");
                let curr_end = bucket.end_epoch_secs.expect("checked non-first end_epoch_secs");
                if curr_end > prev_start {
                    return Err(format!(
                        "done_sections buckets '{}' and '{}' overlap or are unordered (prev start={prev_start}, next end={curr_end})",
                        prev.id, bucket.id
                    ));
                }
                if curr_end < prev_start {
                    return Err(format!(
                        "done_sections buckets '{}' and '{}' have a gap (prev start={prev_start}, next end={curr_end})",
                        prev.id, bucket.id
                    ));
                }
            }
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
            visible_revision_roots: self.visible_revision_roots,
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
        let last_week_end = start_of_week.min(yesterday_start);
        recency_buckets.push(DoneRecencyBucketBoundary {
            id: DONE_BUCKET_LAST_WEEK.into(),
            start_epoch_secs: Some(start_of_last_week),
            end_epoch_secs: Some(last_week_end),
        });
        recency_buckets.push(DoneRecencyBucketBoundary {
            id: DONE_BUCKET_EARLIER.into(),
            start_epoch_secs: None,
            end_epoch_secs: Some(start_of_last_week),
        });

        Self {
            expanded_buckets: expanded_buckets.into_iter().collect(),
            recency_buckets,
            visible_revision_roots: false,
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
    /// Parked product-level chores, for counts when the chores filter is off.
    #[serde(default, skip_serializing_if = "is_zero")]
    #[builder(default)]
    pub parked_chore_count: usize,
    /// Queue warnings remain visible in collapsed Merging headers, scoped to
    /// the same project/chores/parked filters as their cards.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[builder(default)]
    pub queue_notices: BTreeMap<String, DoneQueueNotice>,
    /// Scoped counts for the board's blocked-only filter (Merging can include
    /// blocked conflict-resolution work).
    #[serde(default, skip_serializing_if = "DoneBlockedCounts::is_empty")]
    #[builder(default)]
    pub blocked_counts: DoneBlockedCounts,
}

/// Counts of blocked cards, including the parked subset for each scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DoneBlockedCounts {
    pub project_counts: BTreeMap<String, usize>,
    pub chore_count: usize,
    pub product_task_count: usize,
    pub parked_project_counts: BTreeMap<String, usize>,
    pub parked_product_count: usize,
    pub parked_chore_count: usize,
}

impl DoneBlockedCounts {
    fn is_empty(&self) -> bool {
        self.project_counts.is_empty() && self.chore_count == 0 && self.product_task_count == 0
    }
}

/// A stalled queue warning carried independently of the omitted card row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DoneQueueNotice {
    pub project_id: Option<String>,
    pub chore: bool,
    pub parked: bool,
    pub blocked: bool,
    pub section_order: Option<i64>,
    pub queue_state: String,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_local_day_respects_timezone_and_week_start_and_rollover() {
        // 2026-04-08T01:30:00Z (1_775_611_800) is Wednesday in UTC, Tuesday 20:30 in UTC-5.
        let now_utc = 1_775_611_800i64;
        let utc_sun = DoneSectionSelection::for_local_day(now_utc, 0, 1, ["today".into()]);
        assert!(utc_sun.validate().is_ok());
        let ids_utc: Vec<_> = utc_sun.recency_buckets.iter().map(|b| b.id.as_str()).collect();
        // Wednesday with Sunday week start => today (Wed), yesterday (Tue), weekday-2 (Mon), weekday-3 (Sun), last-week, earlier
        assert_eq!(
            ids_utc,
            ["today", "yesterday", "weekday-2", "weekday-3", "last-week", "earlier"]
        );

        let utc_mon = DoneSectionSelection::for_local_day(now_utc, 0, 2, ["today".into()]);
        assert!(utc_mon.validate().is_ok());
        let ids_mon: Vec<_> = utc_mon.recency_buckets.iter().map(|b| b.id.as_str()).collect();
        // Wednesday with Monday week start => today (Wed), yesterday (Tue), weekday-2 (Mon), last-week, earlier
        assert_eq!(ids_mon, ["today", "yesterday", "weekday-2", "last-week", "earlier"]);

        let minus5_sun = DoneSectionSelection::for_local_day(now_utc, -5 * 3600, 1, ["today".into()]);
        assert!(minus5_sun.validate().is_ok());
        let ids_m5: Vec<_> = minus5_sun.recency_buckets.iter().map(|b| b.id.as_str()).collect();
        // Tuesday in UTC-5 with Sunday week start => today (Tue), yesterday (Mon), weekday-2 (Sun), last-week, earlier
        assert_eq!(ids_m5, ["today", "yesterday", "weekday-2", "last-week", "earlier"]);

        // 2026-04-07T23:30:00Z (1_775_604_600) is "yesterday" in UTC, "today" in UTC-5 (Tuesday 18:30).
        let ts = 1_775_604_600i64;
        assert_eq!(utc_sun.classify_completed_timestamp(Some(ts)), "yesterday");
        assert_eq!(minus5_sun.classify_completed_timestamp(Some(ts)), "today");
        assert_eq!(utc_sun.classify_completed_timestamp(None), "earlier");

        // Every day of the week and every first_weekday produces a valid contiguous partition.
        for day_offset in 0..7 {
            for first_weekday in 1..=7 {
                let sel = DoneSectionSelection::for_local_day(
                    now_utc + day_offset * 86_400,
                    0,
                    first_weekday,
                    ["today".into()],
                );
                assert!(
                    sel.validate().is_ok(),
                    "day_offset={day_offset}, first_weekday={first_weekday}: {:?}",
                    sel.validate()
                );
            }
        }
    }

    #[test]
    fn validation_rejects_malformed_selections() {
        let empty = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            visible_revision_roots: false,
            recency_buckets: vec![],
        };
        assert!(empty.validate().is_err());

        let reserved = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            visible_revision_roots: false,
            recency_buckets: vec![DoneRecencyBucketBoundary {
                id: DONE_BUCKET_MERGING.into(),
                start_epoch_secs: None,
                end_epoch_secs: None,
            }],
        };
        assert!(reserved.validate().is_err());

        let no_catch_all = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            visible_revision_roots: false,
            recency_buckets: vec![DoneRecencyBucketBoundary {
                id: "today".into(),
                start_epoch_secs: Some(100),
                end_epoch_secs: None,
            }],
        };
        assert!(no_catch_all.validate().is_err());

        // Overlapping adjacent buckets: today [100, inf), earlier (-inf, 150)
        let overlapping = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            visible_revision_roots: false,
            recency_buckets: vec![
                DoneRecencyBucketBoundary {
                    id: "today".into(),
                    start_epoch_secs: Some(100),
                    end_epoch_secs: None,
                },
                DoneRecencyBucketBoundary {
                    id: "earlier".into(),
                    start_epoch_secs: None,
                    end_epoch_secs: Some(150),
                },
            ],
        };
        assert!(overlapping.validate().unwrap_err().contains("overlap"));

        // Gapped adjacent buckets: today [200, inf), earlier (-inf, 100)
        let gapped = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            visible_revision_roots: false,
            recency_buckets: vec![
                DoneRecencyBucketBoundary {
                    id: "today".into(),
                    start_epoch_secs: Some(200),
                    end_epoch_secs: None,
                },
                DoneRecencyBucketBoundary {
                    id: "earlier".into(),
                    start_epoch_secs: None,
                    end_epoch_secs: Some(100),
                },
            ],
        };
        assert!(gapped.validate().unwrap_err().contains("gap"));

        // Unordered buckets (oldest before newest)
        let unordered = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            visible_revision_roots: false,
            recency_buckets: vec![
                DoneRecencyBucketBoundary {
                    id: "earlier".into(),
                    start_epoch_secs: None,
                    end_epoch_secs: Some(100),
                },
                DoneRecencyBucketBoundary {
                    id: "today".into(),
                    start_epoch_secs: Some(100),
                    end_epoch_secs: None,
                },
            ],
        };
        assert!(unordered.validate().is_err());

        // Unordered middle buckets: today [300, inf), last-week [100, 200), yesterday [200, 300), earlier (-inf, 100)
        let unordered_middle = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            visible_revision_roots: false,
            recency_buckets: vec![
                DoneRecencyBucketBoundary {
                    id: "today".into(),
                    start_epoch_secs: Some(300),
                    end_epoch_secs: None,
                },
                DoneRecencyBucketBoundary {
                    id: "last-week".into(),
                    start_epoch_secs: Some(100),
                    end_epoch_secs: Some(200),
                },
                DoneRecencyBucketBoundary {
                    id: "yesterday".into(),
                    start_epoch_secs: Some(200),
                    end_epoch_secs: Some(300),
                },
                DoneRecencyBucketBoundary {
                    id: "earlier".into(),
                    start_epoch_secs: None,
                    end_epoch_secs: Some(100),
                },
            ],
        };
        assert!(unordered_middle.validate().is_err());

        // Single catch-all bucket is valid.
        let single = DoneSectionSelection {
            expanded_buckets: BTreeSet::new(),
            visible_revision_roots: false,
            recency_buckets: vec![DoneRecencyBucketBoundary {
                id: "earlier".into(),
                start_epoch_secs: None,
                end_epoch_secs: None,
            }],
        };
        assert!(single.validate().is_ok());
    }
}
