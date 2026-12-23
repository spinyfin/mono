use crate::FeatureFlagSpec;

/// Kill switch for classified deferred-scope admission and routing.
pub const DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG: &str = "deferred_scope_classified_routing";

/// Debug-pane position: next to `candidate_tasks`.
pub const RANK: u32 = 182;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG,
    description: "Admit classified deferred-scope declarations and route them to later \
         candidates or blocked origin gaps (including owner-decision cards), with \
         acceptance gated on background review for deferral-origin candidates. \
         DEFAULT ON. Kill switch: set false to stop creating candidates, origin gaps, \
         owner-decision cards, and origin-chain acceptance gates. Declarations are \
         recorded as legacy gated follow-up tasks when off, including scope dispositions \
         presented to or accepted by the owner. The independent \
         major_deferred_scope_owner_gate remains active.",
    category: "attentions",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn deferred_scope_classified_routing_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(super::DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG));
        store.set(super::DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG, false).unwrap();
        assert!(!store.is_enabled(super::DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG));
    }
}
