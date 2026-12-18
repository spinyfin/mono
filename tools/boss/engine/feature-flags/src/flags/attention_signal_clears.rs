use crate::FeatureFlagSpec;

pub const RANK: u32 = 50;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "attention_signal_clears",
    description: "Clear cycle-limit and exhausted-CI signals when their condition ends, and record reaped review batches as resolved facts. DEFAULT OFF; enable after operator review.",
    category: "attentions",
    default_enabled: false,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    #[test]
    fn signal_clears_ship_off_and_toggle_live() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(!store.is_enabled("attention_signal_clears"));
        store.set("attention_signal_clears", true).unwrap();
        assert!(store.is_enabled("attention_signal_clears"));
        store.unset("attention_signal_clears").unwrap();
        assert!(!store.is_enabled("attention_signal_clears"));
    }
}
