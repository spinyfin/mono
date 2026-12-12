use crate::FeatureFlagSpec;

pub const RANK: u32 = 181;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "candidate_tasks",
    description: "Store ordinary follow-up proposals as unreviewed candidates instead of attention group members.",
    category: "attentions",
    default_enabled: false,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    #[test]
    fn candidate_tasks_is_opt_in() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(!store.is_enabled("candidate_tasks"));
        store.set("candidate_tasks", true).unwrap();
        assert!(store.is_enabled("candidate_tasks"));
    }
}
