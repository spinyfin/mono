use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{AllowanceId, WorkClass};

/// Full-window basis points (`100.00%`).
pub const FULL_WINDOW_BPS: u32 = 10_000;

/// Bounded unknown-reading admission weight, in milli-workers (one worker).
pub const BOUNDED_ADMISSION_WEIGHT_MILLI: u32 = 1_000;

/// Floor on the activity-weighted horizon used for sustainable workers.
pub const DEFAULT_MIN_SUSTAINABLE_HORIZON_SECS: i64 = 3_600;

/// Hours in a week for the hour-of-week activity profile (`0` = Mon 00:00 UTC).
pub const HOURS_PER_WEEK: usize = 168;

fn default_activity_profile() -> Vec<u32> {
    vec![FULL_WINDOW_BPS; HOURS_PER_WEEK]
}

/// Starting hypothesis from the short-window prior (mono#4214): `8.15%/worker-h`
/// on a five-hour window, scaled inversely by window length for percentage burn.
pub const PRIOR_FIVE_HOUR_BURN_BPS: u32 = 815;

/// Qualification roster, deliberately narrower than the driver registry.
pub const DRIVERS: &[&str] = &["claude", "codex", "grok", "agy", "agy-3p", "kiro", "bedrock"];
const REVIEW_DRIVERS: &[&str] = &["claude", "codex", "agy"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TierRule {
    Row,
    Standard,
    Strong,
    ReviewProfile,
    ReviewSolo,
    ReviewSupervisor,
    ReviewPostMerge,
    ReviewGuide,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fit {
    pub tier: TierRule,
    /// Ordered preference groups; drivers within a group have equal weight.
    pub groups: Vec<Vec<String>>,
}

/// Capacity parameters. Starting hypotheses stay uncalibrated: they participate
/// in the digest and in shadow math, and they do not claim measured values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CapacityParams {
    /// Enforce `paced` / `reserved` band admission. Off: known non-held
    /// allowances admit every work band; unknown bounds and budget stops remain.
    #[builder(default)]
    pub pacing: bool,
    /// Drivers whose metered-use switch is on. Empty until those switches land.
    #[builder(default)]
    pub metered: BTreeSet<String>,
    #[builder(default = PRIOR_FIVE_HOUR_BURN_BPS)]
    pub prior_five_hour_burn_bps: u32,
    /// Minimum worker-seconds before a burn sample is trusted.
    #[builder(default = 360)]
    pub min_burn_worker_seconds: u64,
    /// Minimum used-bps rise spanning several whole-percent steps.
    #[builder(default = 300)]
    pub min_burn_rise_bps: u32,
    #[builder(default = 15 * 60)]
    pub sample_fresh_secs: u64,
    /// Default forecast no-alternative finish demand (high percentile) in
    /// milli-worker-hours per active hour (`1_000` = 1.0 worker-h / active-h).
    #[builder(default)]
    pub reserve_finish_demand_milli_wh_per_active_hour: u32,
    /// Per-allowance override for forecast no-alternative finish demand, in
    /// milli-worker-hours per active hour.
    #[builder(default)]
    pub reserve_finish_demand_by_allowance: BTreeMap<AllowanceId, u32>,
    /// Margin on forecast finish demand, in bps (`2500` = 25%).
    #[builder(default = 2_500)]
    pub reserve_margin_bps: u32,
    /// Hour-of-week activity weights in bps (`0..=10_000`), length 168
    /// (`0` = Mon 00:00 UTC). Uncalibrated default: every hour equally active.
    #[builder(default = default_activity_profile())]
    pub activity_profile_bps: Vec<u32>,
    #[builder(default = 30 * 60)]
    pub finish_hold_secs: i64,
    /// Probe-lag interval that must show consumption before a ledger renews.
    #[builder(default = 15 * 60)]
    pub admission_observe_secs: i64,
    /// Minimum activity-weighted seconds used when converting spendable budget
    /// into sustainable workers. Prevents a reset inside an idle stretch from
    /// treating a one-second remainder as unlimited capacity.
    #[builder(default = DEFAULT_MIN_SUSTAINABLE_HORIZON_SECS)]
    pub min_sustainable_horizon_secs: i64,
    /// `0` means Kiro burn is unknown (bounded admission until measured).
    #[builder(default)]
    pub kiro_upper_burn_milli_per_wh: u32,
    /// Charge third-party worker-hours on Gemini at the native Gemini burn.
    #[builder(default = true)]
    pub auxiliary_gemini_unmeasured: bool,
}

impl CapacityParams {
    pub fn uncalibrated() -> Self {
        Self {
            pacing: false,
            metered: BTreeSet::new(),
            prior_five_hour_burn_bps: PRIOR_FIVE_HOUR_BURN_BPS,
            min_burn_worker_seconds: 360,
            min_burn_rise_bps: 300,
            sample_fresh_secs: 15 * 60,
            reserve_finish_demand_milli_wh_per_active_hour: 0,
            reserve_finish_demand_by_allowance: BTreeMap::new(),
            reserve_margin_bps: 2_500,
            activity_profile_bps: default_activity_profile(),
            finish_hold_secs: 30 * 60,
            admission_observe_secs: 15 * 60,
            min_sustainable_horizon_secs: DEFAULT_MIN_SUSTAINABLE_HORIZON_SECS,
            kiro_upper_burn_milli_per_wh: 0,
            auxiliary_gemini_unmeasured: true,
        }
    }

    pub fn finish_demand_milli_wh_per_active_hour(&self, allowance: AllowanceId) -> u32 {
        self.reserve_finish_demand_by_allowance
            .get(&allowance)
            .copied()
            .unwrap_or(self.reserve_finish_demand_milli_wh_per_active_hour)
    }

    /// Per-window percentage reserve: forecast no-alternative finish worker-hours
    /// over `active_secs` until reset, times burn, plus margin. Shrinks to 0 at reset.
    pub fn reserve_bps(&self, allowance: AllowanceId, burn_bps_per_wh: u32, active_secs: i64) -> u32 {
        if active_secs <= 0 || burn_bps_per_wh == 0 {
            return 0;
        }
        let demand = self.finish_demand_milli_wh_per_active_hour(allowance);
        if demand == 0 {
            return 0;
        }
        let num = u128::from(demand)
            .saturating_mul(active_secs as u128)
            .saturating_mul(u128::from(burn_bps_per_wh))
            .saturating_mul(u128::from(FULL_WINDOW_BPS.saturating_add(self.reserve_margin_bps)));
        let den = 3_600u128 * 1_000 * u128::from(FULL_WINDOW_BPS);
        u32::try_from(num / den).unwrap_or(FULL_WINDOW_BPS).min(FULL_WINDOW_BPS)
    }

    /// Per-window credit reserve in milli-credits. Shrinks to 0 at reset.
    pub fn reserve_credits_milli(
        &self,
        allowance: AllowanceId,
        credit_burn_milli_per_wh: u32,
        active_secs: i64,
    ) -> u64 {
        if active_secs <= 0 || credit_burn_milli_per_wh == 0 {
            return 0;
        }
        let demand = self.finish_demand_milli_wh_per_active_hour(allowance);
        if demand == 0 {
            return 0;
        }
        let num = u128::from(demand)
            .saturating_mul(active_secs as u128)
            .saturating_mul(u128::from(credit_burn_milli_per_wh))
            .saturating_mul(u128::from(FULL_WINDOW_BPS.saturating_add(self.reserve_margin_bps)));
        let den = 3_600u128 * 1_000 * u128::from(FULL_WINDOW_BPS);
        u64::try_from(num / den).unwrap_or(u64::MAX)
    }

    pub fn metered_for(&self, driver: &str) -> bool {
        self.metered.iter().any(|name| name == driver)
    }
}

impl Default for CapacityParams {
    fn default() -> Self {
        Self::uncalibrated()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub version: String,
    pub fit: BTreeMap<WorkClass, Fit>,
    pub capacity: CapacityParams,
}

impl Default for Policy {
    fn default() -> Self {
        Self::initial(["claude", "codex"], boss_engine_effort::ENGINE_DEFAULT_DRIVER)
    }
}

impl Policy {
    pub fn initial(review_pair: [&str; 2], answer_driver: &str) -> Self {
        let ordinary = vec![DRIVERS.iter().map(|s| (*s).to_owned()).collect()];
        let fixed = |driver: &str| vec![vec![driver.to_owned()]];
        let mut preferred: Vec<String> = review_pair
            .into_iter()
            .filter(|driver| REVIEW_DRIVERS.contains(driver))
            .map(str::to_owned)
            .collect();
        preferred.sort();
        preferred.dedup();
        let remaining = REVIEW_DRIVERS
            .iter()
            .filter(|driver| !preferred.iter().any(|p| p == **driver))
            .map(|driver| (*driver).to_owned())
            .collect();
        let review_groups = vec![preferred, remaining];
        let fit = WorkClass::ALL
            .iter()
            .map(|&class| {
                use TierRule as T;
                use WorkClass as W;
                let (tier, groups) = match class {
                    W::Implementation
                    | W::Investigation
                    | W::Design
                    | W::RevisionConflict
                    | W::RevisionCi
                    | W::RevisionReview
                    | W::RevisionOther => (T::Row, ordinary.clone()),
                    W::Progression => (T::Standard, ordinary.clone()),
                    W::ReviewMember => (T::ReviewProfile, review_groups.clone()),
                    W::ReviewSolo => (T::ReviewSolo, fixed("claude")),
                    W::ReviewSupervisor => (T::ReviewSupervisor, fixed("claude")),
                    W::ReviewPostMerge => (T::ReviewPostMerge, fixed("claude")),
                    W::ReviewGuide => (T::ReviewGuide, fixed("codex")),
                    // Triage is not a pinned pool role: the traffic split
                    // places it among ordinary drivers, and spawn applies
                    // `automation_triage_model_defaults` (small / standard)
                    // so auto-model selection picks the cheap tier.
                    W::AutomationTriage => (T::Row, ordinary.clone()),
                    W::AnswerAgent => (T::Row, fixed(answer_driver)),
                };
                (class, Fit { tier, groups })
            })
            .collect();
        Self {
            version: "v1".to_owned(),
            fit,
            capacity: CapacityParams::uncalibrated(),
        }
    }

    /// Includes the complete fit table and every capacity parameter so a
    /// change to qualification, ordering, or pacing cannot keep the same
    /// identity. No floats or fallible map keys.
    pub fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("policy contains JSON-safe values");
        format!("{}:{:x}", self.version, Sha256::digest(bytes))
    }
}
