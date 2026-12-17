//! Wire form of the per-path conflict rules Boss reads from its own
//! `conflict-recipes.toml`, served to workers by `GetConflictRules`.
//!
//! The rules are Boss-side configuration, never part of a product repository.
//! A worker that needs them (to decide which conflicted paths a configured
//! recipe or keep-both rule already covers) asks the engine; it never reads
//! the Boss state directory itself. These types mirror the engine's rule
//! types field for field, so the protocol crate does not depend on the
//! resolver crate.

use serde::{Deserialize, Serialize};

/// A declarative resolution recipe: discard the conflicted file, run
/// `resolve_command`, then verify.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictRecipeView {
    pub name: String,
    pub glob: String,
    pub resolve_command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
}

/// A per-path keep-both rule: both sides' insertions at the same spot are
/// kept, the base branch's first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeepBothRuleView {
    pub name: String,
    pub glob: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_command: Option<Vec<String>>,
}

/// Everything the conflict rules file configures. Empty when the file is
/// absent or invalid; the engine logs the latter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictRulesView {
    #[serde(default)]
    pub recipes: Vec<ConflictRecipeView>,
    #[serde(default)]
    pub keep_both: Vec<KeepBothRuleView>,
    /// The engine's `expired_bookmark_cleanup` flag: the caller may forget
    /// temporary rebase bookmarks that interrupted runs left behind. An
    /// engine that predates the field sends nothing, which means no.
    #[serde(default)]
    pub forget_leftover_bookmarks: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_round_trip_through_json() {
        let rules = ConflictRulesView {
            recipes: vec![ConflictRecipeView {
                name: "cargo_lock".into(),
                glob: "**/Cargo.lock".into(),
                resolve_command: vec!["cargo".into(), "generate-lockfile".into()],
                verify_command: None,
                workdir: Some("tools".into()),
            }],
            keep_both: vec![KeepBothRuleView {
                name: "migration_registry".into(),
                glob: "**/schema_migration_registry.rs".into(),
                format_command: Some(vec!["rustfmt".into(), "{file}".into()]),
            }],
            ..Default::default()
        };
        let json = serde_json::to_value(&rules).unwrap();
        assert_eq!(json["recipes"][0]["workdir"], "tools");
        assert!(json["recipes"][0].get("verify_command").is_none());
        assert_eq!(json["keep_both"][0]["format_command"][1], "{file}");
        assert_eq!(serde_json::from_value::<ConflictRulesView>(json).unwrap(), rules);
    }

    #[test]
    fn missing_lists_default_to_empty() {
        let rules: ConflictRulesView = serde_json::from_str("{}").unwrap();
        assert_eq!(rules, ConflictRulesView::default());
    }
}
