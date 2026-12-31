//! Experiment timing and per-metric treatment-versus-control statistics for
//! `boss cost experiment`. The engine computes every value; clients only format.

use serde::{Deserialize, Serialize};

/// Which families a readout covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentReadoutPopulation {
    /// Only families that met the experiment's declared qualifying condition.
    QualifyingFamilies,
    /// Every enrolled family.
    AllFamilies,
}

/// How a metric's values are to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentMetricUnit {
    /// A share in `0.0..=1.0`; differences are in the same scale.
    Proportion,
    Tokens,
    Usd,
    Count,
    Seconds,
}

/// What the interval supports saying about treatment relative to control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentMetricVerdict {
    /// Below the per-arm gate, or the value is withheld; no verdict.
    NotEnoughData,
    /// The whole interval favours treatment.
    TreatmentBetter,
    /// The whole interval favours control.
    TreatmentWorse,
    /// The interval includes zero.
    NoClearDifference,
    /// A guard held the comparison back; the reason says which.
    CannotTell,
}

/// One metric's treatment and control values, their difference and its
/// 95% interval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentMetricEstimate {
    /// Stable id, for example `merge_rate`.
    pub metric: String,
    /// What is estimated, for example `median tokens per merged family`.
    pub estimand: String,
    pub unit: ExperimentMetricUnit,
    /// Observations behind each arm's value; the gate applies to these.
    pub treatment_n: u64,
    pub control_n: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub treatment: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<f64>,
    /// Treatment minus control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub difference: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_low: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_high: Option<f64>,
    pub verdict: ExperimentMetricVerdict,
    /// Why there is no verdict, why a clear one was held back, or how the
    /// values were compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Every metric's estimate over one population.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentReadout {
    pub population: ExperimentReadoutPopulation,
    pub treatment_families: u64,
    pub control_families: u64,
    /// Observations each arm needs before a metric gets a verdict.
    pub min_per_arm: u64,
    /// Families left out of a qualifying population only because no run
    /// recorded whether it qualified.
    #[serde(default)]
    #[builder(default)]
    pub unknown_qualification_families: u64,
    #[builder(default)]
    pub metrics: Vec<ExperimentMetricEstimate>,
}

/// When the current experiment key first launched and when its current
/// split/all state took effect. An absent value is unknown, never a guess.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct ExperimentTiming {
    /// First launch that recorded an arm for this key, over all time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_launch_epoch_s: Option<i64>,
    /// Whether the experiment currently resolves to split or all; the switch
    /// times below are only meaningful when it does.
    #[serde(default)]
    #[builder(default)]
    pub running: bool,
    /// Exact time of the latest switch to the current split/all state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switched_on_epoch_s: Option<i64>,
    /// When the exact time was not recorded: the state was in effect no later
    /// than this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switched_on_by_epoch_s: Option<i64>,
    /// The latest switch falls inside the requested window, so the window
    /// mixes states; `--since` at [`Self::switched_on_epoch_s`] avoids that.
    #[serde(default)]
    #[builder(default)]
    pub state_changed_in_window: bool,
}
