use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::WorkClass;

/// Qualification roster, deliberately narrower than the driver registry.
pub const DRIVERS: &[&str] = &["claude", "codex", "grok", "agy", "agy-3p", "kiro"];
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub version: String,
    pub fit: BTreeMap<WorkClass, Fit>,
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
        }
    }

    /// Includes the complete fit table so changes to qualification or ordering
    /// cannot retain the same policy identity. No floats or fallible map keys.
    pub fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("policy contains JSON-safe values");
        format!("{}:{:x}", self.version, Sha256::digest(bytes))
    }
}
