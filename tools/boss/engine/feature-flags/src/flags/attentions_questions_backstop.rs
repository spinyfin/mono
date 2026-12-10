// Feature flag `attentions_questions_backstop`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 50;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "attentions_questions_backstop",
    description: "Extraction backstop for the attentions questions pipeline (design: attentions.md). \
         When a design-doc PR ships no `<slug>.attentions.json` manifest, scan the doc's \
         'Risks / open questions' section and synthesise `prompt`-type attentions flagged \
         `confidence_source = extracted`. DEFAULT OFF — lower-trust path, enable once the \
         primary manifest path is proven stable.",
    category: "attentions",
    default_enabled: false,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn attentions_questions_backstop_defaults_off_and_can_be_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("attentions_questions_backstop"),
            "attentions_questions_backstop must default disabled"
        );
        let snap = store.snapshot_all(None);
        let qs = snap
            .iter()
            .find(|s| s.name == "attentions_questions_backstop")
            .expect("attentions_questions_backstop must be in registry");
        assert!(!qs.default_enabled);
        assert_eq!(qs.category, "attentions");

        store.set("attentions_questions_backstop", true).unwrap();
        assert!(store.is_enabled("attentions_questions_backstop"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("attentions_questions_backstop"));
    }
}
