//! Engine-owned descriptive experiment signal. Lower token use is better.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentVerdictState {
    TooEarly,
    /// A rule about the sample decided, not the interval. See
    /// [`ExperimentVerdict::cannot_tell_reason`].
    CannotTell,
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
    /// Why the state is [`ExperimentVerdictState::CannotTell`], short enough to
    /// follow "Cannot tell: " in a title. `None` for every other state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cannot_tell_reason: Option<String>,
    /// Limits on the comparison that did not stop it, such as units left out
    /// for missing token data.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub caveats: Vec<String>,
}

impl ExperimentVerdict {
    /// The headline, worded as the app words it.
    pub fn title(&self) -> String {
        match self.state {
            ExperimentVerdictState::TooEarly => "Too early".to_owned(),
            ExperimentVerdictState::CannotTell => match &self.cannot_tell_reason {
                Some(reason) => format!("Cannot tell: {reason}"),
                None => "Cannot tell".to_owned(),
            },
            ExperimentVerdictState::NoClearDifference => "No clear difference yet".to_owned(),
            ExperimentVerdictState::Promising => "Promising".to_owned(),
            ExperimentVerdictState::NotPromising => "Not promising".to_owned(),
        }
    }
}
