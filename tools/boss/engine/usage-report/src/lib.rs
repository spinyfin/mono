//! Run-grain token usage rows and bucketed usage series: the pure builders
//! behind `boss cost rows`, `boss cost series`, and the Token Usage window.
//!
//! The work database projects flat [`UsageWindowRecords`] or
//! [`UsageSeriesRecords`]; [`rows`] and [`series`] fold them into the
//! `boss_protocol` wire shapes with every figure computed here, so the rules a
//! usage figure must honour (NULL is never zero, list totals sum direct only,
//! inclusive exists only on a chain root, gross input is never ranked against
//! net, zero denominators yield `None` ratios) live in exactly one place.
//! Nothing in this crate reads a database, a clock or a rate table: the engine
//! hands each in as data.
//!
//! The dependency edges are one way: this crate uses `boss_protocol` and the
//! launch-arm codec in `boss_feature_flags`. The work database depends on it
//! for the record types and the engine
//! depends on it for the builders, never the reverse. The USD rate table stays
//! in the engine and reaches the builders through [`UsdEstimator`].

mod calendar_day;
pub mod classify;
mod coordinator_context;
mod dimensions;
pub mod driver_coverage;
pub mod duration;
pub mod end_reason;
pub mod fold;
pub mod measurement;
pub mod paging;
pub mod record;
pub mod rows;
pub mod series;
pub mod stage_breakdown;
mod tool_class;
mod waste;

pub use boss_protocol::PROVIDER_CREDIT_UNIT_KIRO;
pub use classify::{
    CaveatInput, PricedTokens, PricingNotes, UsdEstimateResult, UsdEstimator, cause, caveat, effective_run_model,
    input_convention, normalise_run_tokens, price_run_tokens, priceable_run_model, run_caveats, run_coverage,
    spend_class,
};
pub use dimensions::{
    PIPELINE_STAGES, UTILITY_CALL_ID_PREFIX, UTILITY_CALL_KIND_PREFIX, is_utility_call_kind, pipeline_stage_of,
};
pub use driver_coverage::{DriverCoverageFold, DriverRun};
pub use duration::build_execution_duration_report;
pub use end_reason::{EndReason, EndReasonInput, classify_end_reason, code as end_reason_code};
pub use fold::{
    CallFold, CreditUsd, RunCalls, RunFold, RunSample, RunTokens, ToolCallFold, UsdOutcome, credit_usd_derivation,
    credit_usd_outcome, median, recorded_credit_total, trimmed_mean,
};
pub use measurement::{
    ClassState, LaunchEvidence, TOKEN_CAPTURE_START_EPOCH_S, class_state, driver_provides_class, never_launched,
    pricing_gap_label, refine_model_cause,
};
pub use paging::UsagePageCache;
pub use record::{
    ChainExecutionRecord, RecordedDriver, UsageDurationExecutionRecord, UsageDurationRunRecord, UsageExecutionInterval,
    UsageExecutionRecord, UsageRunRecord, UsageSeriesRecords, UsageTaskRecord, UsageWindowRecords,
};
pub use rows::{
    DEFAULT_RUN_CAP, MAX_GROUP_LEVELS, UsageRowsQuery, build_usage_rows_report, build_usage_rows_report_with_coverage,
    note,
};
pub use series::{
    ALL_GROUP, DEFAULT_CELL_CAP, UsageSeriesQuery, bucket_start_epoch_s, bucket_start_epoch_s_in_zone,
    build_usage_series_report, choose_bucket_width,
};
pub use stage_breakdown::build_usage_stage_breakdown_report;
pub use tool_class::tool_class_breakdown;

#[cfg(test)]
mod duration_tests;
#[cfg(test)]
mod paging_tests;
#[cfg(test)]
mod scale_tests;
#[cfg(test)]
mod series_experiment_tests;
#[cfg(test)]
mod series_tests;
#[cfg(test)]
mod tests;
