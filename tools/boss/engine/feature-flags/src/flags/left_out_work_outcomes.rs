use crate::FeatureFlagSpec;

/// Kill switch for requiring a file-or-drop outcome for work left out of a PR.
pub const LEFT_OUT_WORK_OUTCOMES_FLAG: &str = "left_out_work_outcomes";

/// Debug-pane position: within the "attentions" section, ordered by name.
pub const RANK: u32 = 2018;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: LEFT_OUT_WORK_OUTCOMES_FLAG,
    description: "Require every item of work left out of a PR to be filed or dropped. \
         Suggestions carry a proposed outcome, decision cards offer file, drop, or fix, \
         and suggestions with no card get one before the PR is ready to merge. DEFAULT ON. \
         Kill switch: set false to restore the two-choice card, on which accepting leaves \
         the suggestion saved with no scheduled work.",
    category: "attentions",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn left_out_work_outcomes_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(super::LEFT_OUT_WORK_OUTCOMES_FLAG));
        store.set(super::LEFT_OUT_WORK_OUTCOMES_FLAG, false).unwrap();
        assert!(!store.is_enabled(super::LEFT_OUT_WORK_OUTCOMES_FLAG));
    }
}
