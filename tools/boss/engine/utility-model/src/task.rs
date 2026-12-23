//! The engine-owned inference tasks that route through the utility seam.
//!
//! Each variant is one short helper completion the engine makes *for itself* —
//! never a worker dispatch. The per-task table below is the single place the
//! default model, the billing-bucket key env var, and the model-override env
//! var live; a provider reads it to build its answer and every call site reads
//! its model from the provider rather than from a private constant.

use std::fmt;

/// One short, engine-owned inference call.
///
/// These are deliberately enumerated rather than free-form strings: the set is
/// small, closed, and each member has a distinct latency/cost profile that an
/// operator may want to tune independently (a one-sentence kanban subtitle and
/// a review guide should never be forced onto the same model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UtilityTask {
    /// One-sentence "what is this worker doing" for the kanban card
    /// (`live_status.rs`). Interactive path, fires per worker per tick.
    LiveStatus,
    /// Gerund-phrase pane titlebar label (`pane_summary.rs`). On the pane
    /// spawn path; cached per work item.
    PaneSummary,
    /// Graceful-degradation extraction of design questions / followups from a
    /// transcript tail (`attentions_detector.rs`). Off the hot path.
    AttentionsBackstop,
    /// Single-shot `revision` / `question` classification of one comment
    /// (`boss_engine_comment_classifier`). Detached-async, cheap, frequent.
    CommentIntent,
    /// Compare approved and repaired PR patches before continuing a merge.
    MergeIntentReview,
    /// One-call review guide written from the captured source packet
    /// (`review_guide_single_call` experiment). A treated family's guide is a
    /// single completion, not an agent session, so it cannot explore the
    /// repository; it is fed the packet and nothing else.
    ReviewGuide,
    /// Plain-language review finding decisions and recommendations.
    FindingDecision,
    /// Coordinator thread follow-up classification and one-time seed title
    /// polish (`boss_engine_coordinator_thread_classifier`). Detached, cheap,
    /// and run once per unthreaded owner turn.
    CoordinatorThread,
}

/// Every task, in declaration order. Used by providers that resolve their
/// whole table up front and by the crate's own coverage tests.
pub const ALL_TASKS: [UtilityTask; 8] = [
    UtilityTask::LiveStatus,
    UtilityTask::PaneSummary,
    UtilityTask::AttentionsBackstop,
    UtilityTask::CommentIntent,
    UtilityTask::MergeIntentReview,
    UtilityTask::ReviewGuide,
    UtilityTask::FindingDecision,
    UtilityTask::CoordinatorThread,
];

impl UtilityTask {
    /// Stable snake_case identifier. Appears in logs and forms the suffix of
    /// [`Self::model_env`], so it is part of the operator-facing contract —
    /// renaming one silently breaks an operator's env override.
    pub const fn slug(self) -> &'static str {
        match self {
            Self::LiveStatus => "live_status",
            Self::PaneSummary => "pane_summary",
            Self::AttentionsBackstop => "attentions_backstop",
            Self::CommentIntent => "comment_intent",
            Self::MergeIntentReview => "merge_intent_review",
            Self::ReviewGuide => "review_guide",
            Self::FindingDecision => "finding_decision",
            Self::CoordinatorThread => "coordinator_thread",
        }
    }

    /// Optional per-feature credential env var, checked before the provider's
    /// base credential. These exist to route a feature's spend to a separate
    /// bucket and predate this seam — the values are carried over verbatim so
    /// an operator's existing environment keeps working.
    pub const fn key_env(self) -> Option<&'static str> {
        match self {
            Self::AttentionsBackstop => Some("BOSS_BACKSTOP_API_KEY"),
            Self::CommentIntent => Some("BOSS_INTENT_CLASSIFIER_API_KEY"),
            Self::LiveStatus
            | Self::PaneSummary
            | Self::MergeIntentReview
            | Self::ReviewGuide
            | Self::FindingDecision
            | Self::CoordinatorThread => None,
        }
    }

    /// Env var that overrides this task's model, e.g.
    /// `BOSS_UTILITY_MODEL_LIVE_STATUS`. Per-task rather than global on
    /// purpose: the whole point of the seam is that the cheap interactive
    /// calls and review-guide writing move independently. The value
    /// must be an exact Messages API model id, not a family name.
    pub const fn model_env(self) -> &'static str {
        match self {
            Self::LiveStatus => "BOSS_UTILITY_MODEL_LIVE_STATUS",
            Self::PaneSummary => "BOSS_UTILITY_MODEL_PANE_SUMMARY",
            Self::AttentionsBackstop => "BOSS_UTILITY_MODEL_ATTENTIONS_BACKSTOP",
            Self::CommentIntent => "BOSS_UTILITY_MODEL_COMMENT_INTENT",
            Self::MergeIntentReview => "BOSS_UTILITY_MODEL_MERGE_INTENT_REVIEW",
            Self::ReviewGuide => "BOSS_UTILITY_MODEL_REVIEW_GUIDE",
            Self::FindingDecision => "BOSS_UTILITY_MODEL_FINDING_DECISION",
            Self::CoordinatorThread => "BOSS_UTILITY_MODEL_COORDINATOR_THREAD",
        }
    }

    /// The model family this task runs on when nothing overrides it.
    pub const fn default_family(self) -> UtilityModelFamily {
        match self {
            Self::LiveStatus | Self::AttentionsBackstop | Self::CommentIntent | Self::CoordinatorThread => {
                UtilityModelFamily::Haiku
            }
            Self::PaneSummary | Self::MergeIntentReview | Self::ReviewGuide | Self::FindingDecision => {
                UtilityModelFamily::Sonnet
            }
        }
    }

    /// The exact Messages API model id this task runs on when nothing
    /// overrides it. Derived from [`Self::default_family`] except for tasks
    /// that still send legacy request shapes; bumping a family is a one-line
    /// change in [`UtilityModelFamily::current_model`].
    pub const fn default_model(self) -> &'static str {
        match self {
            // These two still send legacy request shapes; they move or go away separately.
            Self::MergeIntentReview | Self::FindingDecision => PREVIOUS_SONNET_MODEL,
            _ => self.default_family().current_model(),
        }
    }
}

/// The Haiku id that Haiku-family tasks fall back to while the current Haiku
/// is switched off (see [`crate::HaikuSwitchUtilityModel`]).
pub const PREVIOUS_HAIKU_MODEL: &str = "claude-haiku-4-5-20251001";

/// The Sonnet id retained by [`UtilityTask::MergeIntentReview`] and
/// [`UtilityTask::FindingDecision`] until they move or go away separately.
pub const PREVIOUS_SONNET_MODEL: &str = "claude-sonnet-4-6";

/// A model family whose current exact Messages API id lives in one place.
///
/// The Messages API accepts only exact ids, not a bare family name, so
/// [`Self::current_model`] is what every default utility call sends and
/// records for cost. Per-task `BOSS_UTILITY_MODEL_<TASK>` overrides still
/// take an exact id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UtilityModelFamily {
    Haiku,
    Sonnet,
}

impl UtilityModelFamily {
    /// The exact model id the Messages API currently accepts for this family.
    pub const fn current_model(self) -> &'static str {
        match self {
            Self::Haiku => "claude-haiku-5-5",
            Self::Sonnet => "claude-sonnet-5-6",
        }
    }
}

impl fmt::Display for UtilityTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn slugs_are_unique() {
        let slugs: HashSet<&str> = ALL_TASKS.iter().map(|t| t.slug()).collect();
        assert_eq!(slugs.len(), ALL_TASKS.len(), "two tasks share a slug");
    }

    #[test]
    fn model_env_names_are_unique_and_slug_derived() {
        let envs: HashSet<&str> = ALL_TASKS.iter().map(|t| t.model_env()).collect();
        assert_eq!(envs.len(), ALL_TASKS.len(), "two tasks share a model env var");
        for task in ALL_TASKS {
            let expected = format!("BOSS_UTILITY_MODEL_{}", task.slug().to_uppercase());
            assert_eq!(task.model_env(), expected, "{task} model env drifted from its slug");
        }
    }

    /// Guards a Haiku id bump: without this, the new id would silently run at
    /// the model's default effort.
    #[test]
    fn current_haiku_is_sent_low_effort() {
        let model = UtilityModelFamily::Haiku.current_model();
        assert!(boss_claude_client::low_effort_output_config(model).is_some(), "{model}");
    }

    /// Guards a Sonnet id bump: without this, the new id would silently run at
    /// the model's default effort.
    #[test]
    fn current_sonnet_supports_explicit_effort() {
        let model = UtilityModelFamily::Sonnet.current_model();
        assert!(boss_claude_client::low_effort_output_config(model).is_some(), "{model}");
        let medium = boss_claude_client::effort_output_config(model, "medium").expect("medium effort");
        assert_eq!(medium.to_string(), r#"{"effort":"medium"}"#, "{model}");
    }

    #[test]
    fn migrated_sonnet_tasks_use_current_and_legacy_tasks_stay_on_previous() {
        let current_sonnet = UtilityModelFamily::Sonnet.current_model();
        assert_ne!(current_sonnet, PREVIOUS_SONNET_MODEL);
        assert_eq!(UtilityTask::PaneSummary.default_model(), current_sonnet);
        assert_eq!(UtilityTask::ReviewGuide.default_model(), current_sonnet);
        assert_eq!(UtilityTask::MergeIntentReview.default_model(), PREVIOUS_SONNET_MODEL);
        assert_eq!(UtilityTask::FindingDecision.default_model(), PREVIOUS_SONNET_MODEL);
    }

    /// Cost accounting records the exact id a call sent. A family whose
    /// current id has no price row would silently drop those calls from
    /// estimates.
    #[test]
    fn every_family_maps_to_a_model_with_a_price_row() {
        let families: HashSet<UtilityModelFamily> = ALL_TASKS.iter().map(|task| task.default_family()).collect();
        for family in families {
            let model = family.current_model();
            assert!(
                boss_cost_pricing::price_for_model(model).is_some(),
                "{family:?} maps to {model}, which has no price row"
            );
        }
    }

    /// The per-feature billing buckets predate the seam; carrying them over
    /// verbatim is what keeps an existing operator environment working.
    #[test]
    fn key_env_overrides_match_the_pre_seam_env_vars() {
        assert_eq!(UtilityTask::AttentionsBackstop.key_env(), Some("BOSS_BACKSTOP_API_KEY"));
        assert_eq!(
            UtilityTask::CommentIntent.key_env(),
            Some("BOSS_INTENT_CLASSIFIER_API_KEY")
        );
        assert_eq!(UtilityTask::LiveStatus.key_env(), None);
        assert_eq!(UtilityTask::PaneSummary.key_env(), None);
        assert_eq!(UtilityTask::MergeIntentReview.key_env(), None);
        assert_eq!(UtilityTask::ReviewGuide.key_env(), None);
        assert_eq!(UtilityTask::CoordinatorThread.key_env(), None);
    }
}
