//! A required, finite setup that needs a person rather than another worker.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct RequiredHumanSetup {
    pub action: String,
    /// What remains broken, incomplete, or switched off without this action.
    pub nonfunctional_without: String,
    pub human_only_reason: String,
    pub steps: Vec<String>,
    pub before_merge: String,
    pub completion: String,
    /// Existing work that cannot succeed until this setup is complete.
    #[serde(default)]
    #[builder(default)]
    pub waiting_work_items: Vec<String>,
}

impl RequiredHumanSetup {
    pub fn validate(&self) -> Result<(), String> {
        for (field, text) in [
            ("action", &self.action),
            ("nonfunctional_without", &self.nonfunctional_without),
            ("human_only_reason", &self.human_only_reason),
            ("before_merge", &self.before_merge),
            ("completion", &self.completion),
        ] {
            if text.trim().is_empty() || text.len() > 8192 {
                return Err(format!("human setup {field} must contain 1–8192 bytes"));
            }
        }
        if self.action.contains(['\n', '\r']) || self.action.len() > 200 {
            return Err("human setup action must be a one-line name of at most 200 bytes".into());
        }
        if self.steps.is_empty()
            || self.steps.len() > 40
            || self.steps.iter().any(|s| s.trim().is_empty() || s.len() > 8192)
        {
            return Err("human setup requires 1–40 nonempty checklist steps of at most 8192 bytes each".into());
        }
        if self.waiting_work_items.len() > 40 || self.waiting_work_items.iter().any(|s| s.trim().is_empty()) {
            return Err("human setup waiting work must contain at most 40 nonempty selectors".into());
        }
        Ok(())
    }
}
