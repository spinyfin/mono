//! Engine-owned descriptive experiment signal. Lower token use is better.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentVerdictState {
    TooEarly,
    NoClearDifference,
    Promising,
    NotPromising,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentVerdict {
    pub state: ExperimentVerdictState,
    pub metric: String,
    pub treatment: Option<f64>,
    pub control: Option<f64>,
    /// Treatment minus control; withheld below the comparison/measurement gate.
    pub delta: Option<f64>,
    /// Approximate pointwise 95% normal interval with family-clustered variance.
    /// Descriptive only: not adjusted for repeated looks or multiple experiments.
    pub interval_low: Option<f64>,
    pub interval_high: Option<f64>,
    pub treatment_measured_families: u64,
    pub control_measured_families: u64,
    pub detail: String,
    /// Plain-language one-sentence summary of the verdict criteria and observed values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
}
