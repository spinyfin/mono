//! Per-driver measurement and pricing coverage, shared by the Token Usage
//! rows report and the `boss cost window` report.

use serde::{Deserialize, Serialize};

use super::UnpricedCauseCount;
use crate::{DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK};

/// Whether `driver` reliably reports cache-creation tokens. Grok and
/// Antigravity never do, and only some Codex rollouts do, so a run of theirs
/// without the figure has reported everything its driver provides.
pub fn driver_reports_cache_writes(driver: &str) -> bool {
    !matches!(
        driver,
        DRIVER_SLUG_GROK | DRIVER_SLUG_AGY | DRIVER_SLUG_AGY_3P | DRIVER_SLUG_CODEX
    )
}

/// Whether a driver that reports no cache writes has already counted them in
/// its input tokens, because its provider bills a written prompt as ordinary
/// input. `false` for Antigravity's third-party models: their writes are billed
/// separately and recorded nowhere.
pub fn driver_counts_cache_writes_as_input(driver: &str) -> bool {
    matches!(driver, DRIVER_SLUG_GROK | DRIVER_SLUG_AGY | DRIVER_SLUG_CODEX)
}

/// How often one driver's runs reported one token class.
///
/// `not_provided` and `missing` are both absent values, for different
/// reasons: the driver never exposes the class, or this run should have
/// reported it and did not. Neither is ever counted as zero tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenClassCoverage {
    /// `input`, `output`, `cache_creation` or `cache_read`.
    pub class: String,
    pub measured: u32,
    pub not_provided: u32,
    pub missing: u32,
}

impl TokenClassCoverage {
    /// Share of the runs that could report this class and did; `None` when
    /// the driver provides it for no run counted here.
    pub fn measured_share(&self) -> Option<f64> {
        let expected = self.measured + self.missing;
        (expected > 0).then(|| f64::from(self.measured) / f64::from(expected))
    }
}

/// One recorded model's runs that have no price for one reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnpricedModelUsage {
    /// Why these runs have no price, as in `unpriced_causes`.
    pub cause: String,
    /// The model id the runs recorded; `None` when they recorded none. A run
    /// that used several models records [`MIXED_MODEL_SENTINEL`](crate::MIXED_MODEL_SENTINEL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub runs: u32,
    /// Recorded tokens of those runs, across every token class.
    pub tokens: i64,
    /// `tokens` as a share (0 to 1) of all the driver's recorded tokens;
    /// `None` when the driver recorded none.
    #[serde(default)]
    pub token_share: Option<f64>,
}

/// Coverage of one driver's runs in a window.
///
/// `runs_total == runs_measured + runs_unmeasured + runs_credit_billed +
/// runs_never_launched`, and `runs_measured == runs_priced + runs_unpriced`.
/// The class counts cover launched, token-billed runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverUsageCoverage {
    /// Driver slug, or `(none)` when no driver was recorded.
    pub driver: String,
    pub runs_total: u32,
    /// Runs with at least one recorded token class.
    #[serde(default)]
    #[builder(default)]
    pub runs_measured: u32,
    /// Measured runs the rate table priced.
    #[serde(default)]
    #[builder(default)]
    pub runs_priced: u32,
    /// Measured runs the rate table could not price. Never priced as zero.
    #[serde(default)]
    #[builder(default)]
    pub runs_unpriced: u32,
    /// Runs billed in provider credits: no token classes and no list price by
    /// design, so they are outside the priced share rather than unpriced.
    #[serde(default)]
    #[builder(default)]
    pub runs_credit_billed: u32,
    /// Launched runs that recorded no token class at all.
    #[serde(default)]
    #[builder(default)]
    pub runs_unmeasured: u32,
    /// Runs that ended before an agent launched, so no model was called.
    #[serde(default)]
    #[builder(default)]
    pub runs_never_launched: u32,
    #[serde(default)]
    #[builder(default)]
    pub classes: Vec<TokenClassCoverage>,
    /// Why the unpriced runs have no price, most frequent first.
    #[serde(default)]
    #[builder(default)]
    pub unpriced_causes: Vec<UnpricedCauseCount>,
    /// The unpriced runs by reason and recorded model, most tokens first.
    #[serde(default)]
    #[builder(default)]
    pub unpriced_models: Vec<UnpricedModelUsage>,
}

impl DriverUsageCoverage {
    /// Priced share of the measured runs; `None` when no run was measured.
    pub fn priced_share(&self) -> Option<f64> {
        let measured = self.runs_priced + self.runs_unpriced;
        (measured > 0).then(|| f64::from(self.runs_priced) / f64::from(measured))
    }
}
