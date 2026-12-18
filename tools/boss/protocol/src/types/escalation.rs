//! Wire types and policy constants for urgent fleet-episode escalations.
//!
//! Field ordering follows `types.rs`: identity fields first, then required
//! non-`Option` fields alphabetically, then optional `Option<T>` fields
//! alphabetically.

use serde::{Deserialize, Serialize};

/// Maximum character count accepted for the background reviewer's short
/// escalation note.
pub const ESCALATION_NOTE_MAX_CHARS: usize = 500;

/// Persistence floor (seconds) before an `infrastructure_unreachable` episode
/// may be escalated (30 minutes).
pub const ESCALATION_PERSISTENCE_INFRASTRUCTURE_SECS: i64 = 30 * 60;

/// Persistence floor (seconds) before a `ci_stalled` episode may be escalated
/// (45 minutes).
pub const ESCALATION_PERSISTENCE_CI_STALLED_SECS: i64 = 45 * 60;

/// Persistence floor (seconds) before a `merge_detection_stalled` episode may
/// be escalated (30 minutes).
pub const ESCALATION_PERSISTENCE_MERGE_DETECTION_SECS: i64 = 30 * 60;

/// Minimum waiting PRs required by the `ci_stalled` impact floor.
pub const ESCALATION_CI_STALL_MIN_WAITING_PRS: usize = 3;

/// Per-episode dedup window (6 hours).
pub const ESCALATION_EPISODE_DEDUP_SECS: i64 = 6 * 3600;

/// Rolling 24-hour escalation cap across all conditions.
pub const ESCALATION_CAP_24H_WINDOW_SECS: i64 = 24 * 3600;
pub const ESCALATION_CAP_24H_MAX: u64 = 2;

/// Rolling 7-day escalation cap across all conditions.
pub const ESCALATION_CAP_7D_WINDOW_SECS: i64 = 7 * 86_400;
pub const ESCALATION_CAP_7D_MAX: u64 = 4;

/// Return the persistence floor in seconds for conditions on the closed
/// escalation allowlist, or `None` for any condition not eligible for
/// escalation.
pub fn escalation_persistence_floor_secs(kind: crate::ConditionKind) -> Option<i64> {
    match kind {
        crate::ConditionKind::InfrastructureUnreachable => Some(ESCALATION_PERSISTENCE_INFRASTRUCTURE_SECS),
        crate::ConditionKind::CiStalled => Some(ESCALATION_PERSISTENCE_CI_STALLED_SECS),
        crate::ConditionKind::MergeDetectionStalled => Some(ESCALATION_PERSISTENCE_MERGE_DETECTION_SECS),
        _ => None,
    }
}

/// Typed reason an escalation request was refused and counted by the engine.
///
/// Calls made while `fleet_episode_review` is off return
/// [`EscalationRequestOutcome::Disabled`] before any escalation or refusal
/// record is written and therefore do not appear here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationRefusalReason {
    /// Note was blank or exceeded [`ESCALATION_NOTE_MAX_CHARS`].
    InvalidNote,
    /// No `fleet_episodes` row exists for the supplied episode id.
    EpisodeNotFound,
    /// Episode is closed or no longer present in the live condition registry.
    EpisodeNotActive,
    /// Episode condition kind is not on the closed escalation list.
    ConditionNotAllowed,
    /// Live condition has not persisted long enough to satisfy its floor.
    PersistenceFloorUnmet,
    /// Live condition evidence does not satisfy its impact floor (or its
    /// backing detector flag is off).
    ImpactFloorUnmet,
    /// Same episode was already escalated within the last six hours.
    EpisodeAlreadyEscalated,
    /// Cross-condition 24-hour cap (2) is already full.
    #[serde(rename = "rate_cap_24h")]
    RateCap24h,
    /// Cross-condition 7-day cap (4) is already full.
    #[serde(rename = "rate_cap_7d")]
    RateCap7d,
}

impl EscalationRefusalReason {
    pub const ALL: &'static [Self] = &[
        Self::InvalidNote,
        Self::EpisodeNotFound,
        Self::EpisodeNotActive,
        Self::ConditionNotAllowed,
        Self::PersistenceFloorUnmet,
        Self::ImpactFloorUnmet,
        Self::EpisodeAlreadyEscalated,
        Self::RateCap24h,
        Self::RateCap7d,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidNote => "invalid_note",
            Self::EpisodeNotFound => "episode_not_found",
            Self::EpisodeNotActive => "episode_not_active",
            Self::ConditionNotAllowed => "condition_not_allowed",
            Self::PersistenceFloorUnmet => "persistence_floor_unmet",
            Self::ImpactFloorUnmet => "impact_floor_unmet",
            Self::EpisodeAlreadyEscalated => "episode_already_escalated",
            Self::RateCap24h => "rate_cap_24h",
            Self::RateCap7d => "rate_cap_7d",
        }
    }
}

impl std::fmt::Display for EscalationRefusalReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for EscalationRefusalReason {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "invalid_note" => Ok(Self::InvalidNote),
            "episode_not_found" => Ok(Self::EpisodeNotFound),
            "episode_not_active" => Ok(Self::EpisodeNotActive),
            "condition_not_allowed" => Ok(Self::ConditionNotAllowed),
            "persistence_floor_unmet" => Ok(Self::PersistenceFloorUnmet),
            "impact_floor_unmet" => Ok(Self::ImpactFloorUnmet),
            "episode_already_escalated" => Ok(Self::EpisodeAlreadyEscalated),
            "rate_cap_24h" => Ok(Self::RateCap24h),
            "rate_cap_7d" => Ok(Self::RateCap7d),
            other => Err(format!("unknown escalation refusal reason `{other}`")),
        }
    }
}

/// Lifecycle status of an accepted escalation record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationStatus {
    /// Passed every engine check while delivery was off (shadow study).
    WouldHaveFired,
    /// Delivered to the interactive coordinator.
    Delivered,
    /// Withdrawn after the underlying condition cleared before delivery.
    Withdrawn,
}

impl EscalationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WouldHaveFired => "would_have_fired",
            Self::Delivered => "delivered",
            Self::Withdrawn => "withdrawn",
        }
    }
}

impl std::fmt::Display for EscalationStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for EscalationStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "would_have_fired" => Ok(Self::WouldHaveFired),
            "delivered" => Ok(Self::Delivered),
            "withdrawn" => Ok(Self::Withdrawn),
            other => Err(format!("unknown escalation status `{other}`")),
        }
    }
}

/// Origin of an escalation record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationSource {
    Reviewer,
    EngineAlone,
}

impl EscalationSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reviewer => "reviewer",
            Self::EngineAlone => "engine_alone",
        }
    }
}

impl std::fmt::Display for EscalationSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for EscalationSource {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "reviewer" => Ok(Self::Reviewer),
            "engine_alone" => Ok(Self::EngineAlone),
            other => Err(format!("unknown escalation source `{other}`")),
        }
    }
}

/// Engine's authoritative record for one accepted fleet-episode escalation,
/// returned on acceptance and by [`crate::FrontendRequest::VerifyEscalation`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct EscalationRecord {
    pub id: String,
    pub episode_id: String,
    /// Current engine condition when still active, or the latest stored
    /// condition snapshot once the episode has cleared.
    pub condition: crate::EngineCondition,
    /// Human-readable engine evidence backing the condition.
    pub evidence: String,
    pub requested_at_epoch_s: i64,
    pub reviewer_note: String,
    pub source: EscalationSource,
    pub status: EscalationStatus,
    /// Whether the underlying episode is currently open and present in the
    /// live condition registry at verification time.
    pub still_active: bool,
    /// Delivery time (Unix epoch seconds), or `None` when recorded as
    /// `would_have_fired` or withdrawn before delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at_epoch_s: Option<i64>,
    /// Episode closure time (Unix epoch seconds) once closed in storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_closed_at_epoch_s: Option<i64>,
}

/// Typed reply payload for [`crate::FrontendRequest::RequestEscalation`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum EscalationRequestOutcome {
    /// `fleet_episode_review` is off; returned before writing any record.
    Disabled { message: String },
    /// Failed an engine admission check; refused and counted.
    Refused {
        reason: EscalationRefusalReason,
        message: String,
    },
    /// Passed every check and recorded as `would_have_fired`.
    WouldHaveFired { escalation: Box<EscalationRecord> },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn refusal_reasons_round_trip_string_and_serde() {
        for &reason in EscalationRefusalReason::ALL {
            assert_eq!(EscalationRefusalReason::from_str(reason.as_str()).unwrap(), reason);
            let encoded = serde_json::to_string(&reason).unwrap();
            assert_eq!(encoded, format!("\"{}\"", reason.as_str()));
            let decoded: EscalationRefusalReason = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, reason);
        }
    }

    #[test]
    fn escalation_persistence_floors_match_closed_condition_list() {
        assert_eq!(
            escalation_persistence_floor_secs(crate::ConditionKind::InfrastructureUnreachable),
            Some(1800)
        );
        assert_eq!(
            escalation_persistence_floor_secs(crate::ConditionKind::CiStalled),
            Some(2700)
        );
        assert_eq!(
            escalation_persistence_floor_secs(crate::ConditionKind::MergeDetectionStalled),
            Some(1800)
        );
        assert_eq!(
            escalation_persistence_floor_secs(crate::ConditionKind::DriverQuotaExhausted),
            None
        );
        assert_eq!(
            escalation_persistence_floor_secs(crate::ConditionKind::DriverCredentialFailure),
            None
        );
    }

    #[test]
    fn escalation_request_outcome_wire_tags_are_stable() {
        let disabled = serde_json::to_value(EscalationRequestOutcome::Disabled {
            message: "fleet_episode_review is off".into(),
        })
        .unwrap();
        assert_eq!(disabled["outcome"], "disabled");

        let refused = serde_json::to_value(EscalationRequestOutcome::Refused {
            reason: EscalationRefusalReason::RateCap24h,
            message: "24h cap reached".into(),
        })
        .unwrap();
        assert_eq!(refused["outcome"], "refused");
        assert_eq!(refused["reason"], "rate_cap_24h");
    }
}
