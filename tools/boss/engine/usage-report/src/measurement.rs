//! Why a run lacks a token class or a price.
//!
//! An absent class is either one the driver never exposes or one this run
//! should have reported. An absent price is either a table gap or a model the
//! run never recorded precisely enough to look up. Readouts, the experiment
//! outcomes and the quota fit all ask here, so they cannot disagree about
//! which gap is a fault.

use boss_protocol::{
    ExecutionKind, ExecutionStatus, MIXED_MODEL_SENTINEL, driver_reports_cache_writes, is_coordinator_usage_kind,
};

use crate::classify::{SYNTHETIC_MODEL, cause, is_credit_billed_driver};
use crate::fold::UsdOutcome;

/// 2026-07-27T09:23:00Z (2026-07-27 04:23 America/Chicago, CDT) — the
/// instant per-run token capture went live. Every `work_runs` row created
/// before this has NULL token columns by construction, not by data loss.
pub const TOKEN_CAPTURE_START_EPOCH_S: i64 = 1_785_144_180;

pub const CLASS_INPUT: &str = "input";
pub const CLASS_OUTPUT: &str = "output";
pub const CLASS_CACHE_CREATION: &str = "cache_creation";
pub const CLASS_CACHE_READ: &str = "cache_read";

/// What an individual run's value for one token class means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassState {
    Measured,
    /// The driver does not expose this class, so its absence is not a fault.
    NotProvided,
    /// The driver exposes this class and the run did not record it.
    Missing,
}

/// Whether `driver` exposes `class` at all. A credit-billed driver reports no
/// token class. A run that does carry a value is measured either way.
pub fn driver_provides_class(driver: Option<&str>, class: &str) -> bool {
    if is_credit_billed_driver(driver) {
        return false;
    }
    class != CLASS_CACHE_CREATION || driver.is_none_or(driver_reports_cache_writes)
}

/// Classify one token class of one run.
pub fn class_state(driver: Option<&str>, class: &str, value: Option<i64>) -> ClassState {
    if value.is_some() {
        ClassState::Measured
    } else if driver_provides_class(driver, class) {
        ClassState::Missing
    } else {
        ClassState::NotProvided
    }
}

/// Whether an unpriceable cause says the model, rather than the tokens or the
/// driver, blocked the price.
pub fn is_model_cause(why: &str) -> bool {
    matches!(
        why,
        cause::UNKNOWN_MODEL | cause::MODEL_MIXED | cause::MODEL_NOT_RECORDED | cause::MODEL_VERSION_NOT_RECORDED
    )
}

/// Claude launch aliases name a family, not a priced version: what `opus`
/// meant changed with each release.
fn is_versionless_alias(model: &str) -> bool {
    matches!(
        model.to_ascii_lowercase().as_str(),
        "fable" | "opus" | "sonnet" | "haiku"
    )
}

/// Why the recorded models gave no table entry: which of "mixed", "nothing
/// recorded", "only a versionless alias recorded" or "not in the table".
fn model_cause(run_model: Option<&str>, execution_model: Option<&str>) -> &'static str {
    let real = |model: Option<&str>| {
        model
            .filter(|m| !m.is_empty() && *m != SYNTHETIC_MODEL)
            .map(str::to_owned)
    };
    if run_model == Some(MIXED_MODEL_SENTINEL) {
        return cause::MODEL_MIXED;
    }
    match real(run_model).or_else(|| real(execution_model)) {
        None => cause::MODEL_NOT_RECORDED,
        Some(model) if is_versionless_alias(&model) => cause::MODEL_VERSION_NOT_RECORDED,
        Some(_) => cause::UNKNOWN_MODEL,
    }
}

/// Replace the generic [`cause::UNKNOWN_MODEL`] with the specific reason the
/// recorded models could not be looked up. Every other outcome is unchanged.
pub fn refine_model_cause(usd: UsdOutcome, run_model: Option<&str>, execution_model: Option<&str>) -> UsdOutcome {
    match usd {
        UsdOutcome::Unpriceable(cause::UNKNOWN_MODEL) => {
            UsdOutcome::Unpriceable(model_cause(run_model, execution_model))
        }
        other => other,
    }
}

/// The label a pricing gap is listed under: the model the table lacks, or why
/// there is no single model to look up.
pub fn pricing_gap_label(why: &str, priceable_model: Option<&str>) -> String {
    match why {
        cause::MODEL_MIXED => "(several models in one run)".to_owned(),
        cause::MODEL_VERSION_NOT_RECORDED => {
            format!("{} (version not recorded)", priceable_model.unwrap_or("unknown"))
        }
        _ => priceable_model.unwrap_or("(no model recorded)").to_owned(),
    }
}

/// What decides whether a run ever launched an agent.
#[derive(Debug, Clone, Copy, bon::Builder)]
pub struct LaunchEvidence<'a> {
    pub execution_kind: &'a str,
    pub execution_status: &'a str,
    /// `work_executions.model`, which the engine writes when the agent launches.
    pub execution_model: Option<&'a str>,
    pub run_model: Option<&'a str>,
    /// Any token class or provider credit was recorded.
    pub has_usage: bool,
    pub created_at_epoch_s: i64,
    pub capture_start_epoch_s: i64,
}

/// Whether the run ended without launching an agent, so it called no model
/// and has no usage to be missing.
///
/// The absence of the launch marker is trusted only where the marker is
/// always written: after token capture began, on an execution that ended
/// without completing, and not for coordinator slices or review guides, whose
/// launches are not recorded through it.
pub fn never_launched(run: LaunchEvidence<'_>) -> bool {
    let recorded = |model: Option<&str>| model.is_some_and(|m| !m.is_empty());
    !run.has_usage
        && !recorded(run.execution_model)
        && !recorded(run.run_model)
        && run.created_at_epoch_s >= run.capture_start_epoch_s
        && !is_coordinator_usage_kind(run.execution_kind)
        && run.execution_kind != ExecutionKind::PrReviewGuide.as_str()
        && run
            .execution_status
            .parse::<ExecutionStatus>()
            .is_ok_and(|status| status.is_terminal() && status != ExecutionStatus::Completed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_class_the_driver_never_exposes_is_not_missing() {
        assert_eq!(
            class_state(Some("grok"), CLASS_CACHE_CREATION, None),
            ClassState::NotProvided
        );
        assert_eq!(class_state(Some("grok"), CLASS_INPUT, None), ClassState::Missing);
        assert_eq!(
            class_state(Some("claude"), CLASS_CACHE_CREATION, None),
            ClassState::Missing
        );
        // A Codex rollout that does report cache writes is measured, zero included.
        assert_eq!(
            class_state(Some("codex"), CLASS_CACHE_CREATION, Some(0)),
            ClassState::Measured
        );
        // Credits replace every token class.
        assert_eq!(class_state(Some("kiro"), CLASS_OUTPUT, None), ClassState::NotProvided);
        // An unrecorded driver cannot excuse a gap.
        assert_eq!(class_state(None, CLASS_CACHE_CREATION, None), ClassState::Missing);
    }

    #[test]
    fn a_missing_price_names_what_the_run_failed_to_record() {
        let refine = |run, launch| refine_model_cause(UsdOutcome::Unpriceable(cause::UNKNOWN_MODEL), run, launch);
        assert_eq!(
            refine(Some(MIXED_MODEL_SENTINEL), Some("opus")),
            UsdOutcome::Unpriceable(cause::MODEL_MIXED)
        );
        assert_eq!(refine(None, None), UsdOutcome::Unpriceable(cause::MODEL_NOT_RECORDED));
        assert_eq!(
            refine(Some(SYNTHETIC_MODEL), None),
            UsdOutcome::Unpriceable(cause::MODEL_NOT_RECORDED)
        );
        assert_eq!(
            refine(Some(SYNTHETIC_MODEL), Some("opus")),
            UsdOutcome::Unpriceable(cause::MODEL_VERSION_NOT_RECORDED)
        );
        assert_eq!(
            refine(Some("claude-opus-9"), Some("opus")),
            UsdOutcome::Unpriceable(cause::UNKNOWN_MODEL)
        );
        // Only the generic model cause is refined.
        assert_eq!(
            refine_model_cause(UsdOutcome::Unpriceable(cause::TOKENS_INCOMPLETE), None, None),
            UsdOutcome::Unpriceable(cause::TOKENS_INCOMPLETE)
        );
    }

    #[test]
    fn only_an_ended_run_without_a_launch_marker_never_launched() {
        let run = LaunchEvidence {
            execution_kind: "chore_implementation",
            execution_status: "failed",
            execution_model: None,
            run_model: None,
            has_usage: false,
            created_at_epoch_s: 200,
            capture_start_epoch_s: 100,
        };
        assert!(never_launched(run));
        assert!(!never_launched(LaunchEvidence {
            execution_model: Some("opus"),
            ..run
        }));
        assert!(!never_launched(LaunchEvidence { has_usage: true, ..run }));
        assert!(!never_launched(LaunchEvidence {
            execution_status: "running",
            ..run
        }));
        // It finished its work, so an agent ran whatever the marker says.
        assert!(!never_launched(LaunchEvidence {
            execution_status: "completed",
            ..run
        }));
        // Before capture began the marker was not always written.
        assert!(!never_launched(LaunchEvidence {
            created_at_epoch_s: 50,
            ..run
        }));
        assert!(!never_launched(LaunchEvidence {
            execution_kind: "pr_review_guide",
            ..run
        }));
    }
}
