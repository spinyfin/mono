//! Wire types for the read-only attention health report (`boss report attention`).
//!
//! The report is a generic list of titled sections, each containing ordered
//! labelled values, so later work adds new measurement sections in storage
//! queries without changing the wire contract or app decoders.

use serde::{Deserialize, Serialize};

/// Snapshot returned by [`crate::FrontendRequest::GetAttentionReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttentionReport {
    /// Unix timestamp (seconds) at which the engine computed this report.
    pub generated_at_epoch_s: i64,
    /// Ordered measurement sections.
    pub sections: Vec<AttentionReportSection>,
    /// Inclusive lower bound (Unix epoch seconds) applied to flow/outcome
    /// metrics, or `None` when all-time. Point-in-time open-backlog metrics
    /// always reflect live state at `generated_at_epoch_s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_epoch_s: Option<i64>,
}

/// Typed value carried by an [`AttentionReportValue`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttentionReportMetric {
    /// Non-negative integer count.
    Count { count: u64 },
    /// Duration in whole seconds, or `None` when no samples exist.
    DurationSecs {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<i64>,
    },
    /// Ratio in `[0.0, 1.0]` with its backing `numerator` and `denominator`.
    /// `ratio` is `None` when `denominator == 0`.
    Share {
        denominator: u64,
        numerator: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ratio: Option<f64>,
    },
    /// Plain-text summary value (for example a list of stale kinds or `"none"`).
    Text { text: String },
}

impl AttentionReportMetric {
    pub fn count(count: u64) -> Self {
        Self::Count { count }
    }

    pub fn duration_secs(seconds: Option<i64>) -> Self {
        Self::DurationSecs { seconds }
    }

    pub fn share(numerator: u64, denominator: u64) -> Self {
        let ratio = (denominator > 0).then(|| numerator as f64 / denominator as f64);
        Self::Share {
            denominator,
            numerator,
            ratio,
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

/// One titled section of an [`AttentionReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttentionReportSection {
    /// Stable machine identifier (for example `"card_questions"`).
    pub id: String,
    /// Human-readable section heading (for example `"Card questions"`).
    pub title: String,
    /// Ordered labelled values belonging to this section.
    pub values: Vec<AttentionReportValue>,
    /// Optional short scope description rendered beneath the section title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One labelled measurement inside an [`AttentionReportSection`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttentionReportValue {
    /// Stable machine key unique within the section.
    pub key: String,
    /// Human-readable label shown in the CLI and app pane.
    pub label: String,
    /// Typed measurement value.
    pub value: AttentionReportMetric,
    /// Optional subgroup heading (for example a producer name or trigger kind)
    /// so generic renderers can indent related rows together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Optional clarifying note (for example a clearing owner or coarseness
    /// disclosure when stored data cannot separate sub-buckets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl AttentionReportValue {
    pub fn count(key: impl Into<String>, label: impl Into<String>, count: u64) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            value: AttentionReportMetric::count(count),
            group: None,
            note: None,
        }
    }

    pub fn duration_secs(key: impl Into<String>, label: impl Into<String>, seconds: Option<i64>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            value: AttentionReportMetric::duration_secs(seconds),
            group: None,
            note: None,
        }
    }

    pub fn share(key: impl Into<String>, label: impl Into<String>, numerator: u64, denominator: u64) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            value: AttentionReportMetric::share(numerator, denominator),
            group: None,
            note: None,
        }
    }

    pub fn text(key: impl Into<String>, label: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            value: AttentionReportMetric::text(text),
            group: None,
            note: None,
        }
    }

    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_report_round_trips_all_metric_variants() {
        let report = AttentionReport {
            generated_at_epoch_s: 1_790_000_000,
            since_epoch_s: Some(1_789_395_200),
            sections: vec![AttentionReportSection {
                id: "card_questions".into(),
                title: "Card questions".into(),
                description: Some("Windowed outcomes and open backlog.".into()),
                values: vec![
                    AttentionReportValue::count("opened", "Opened", 12),
                    AttentionReportValue::share("acted_on_share", "Acted-on share", 3, 12).with_group("Closed"),
                    AttentionReportValue::share("empty_share", "Empty share", 0, 0),
                    AttentionReportValue::duration_secs("median", "Median time to answer", Some(420)),
                    AttentionReportValue::duration_secs("missing", "No samples", None),
                    AttentionReportValue::text("stale_kinds", "Stale kinds", "none").with_note("Checked over 30d"),
                ],
            }],
        };

        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["sections"][0]["values"][0]["value"]["kind"], "count");
        assert_eq!(json["sections"][0]["values"][1]["value"]["kind"], "share");
        assert_eq!(json["sections"][0]["values"][1]["value"]["ratio"], 0.25);
        assert!(json["sections"][0]["values"][2]["value"].get("ratio").is_none());
        assert_eq!(json["sections"][0]["values"][3]["value"]["kind"], "duration_secs");
        assert!(json["sections"][0]["values"][4]["value"].get("seconds").is_none());
        assert_eq!(json["sections"][0]["values"][5]["value"]["kind"], "text");

        let decoded: AttentionReport = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, report);
    }
}
