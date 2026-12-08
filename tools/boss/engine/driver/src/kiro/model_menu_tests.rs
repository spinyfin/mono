use boss_protocol::{EffortLevel, ReasoningMode, ReviewModelTier};

use super::KiroDriver;
use super::model_menu::{
    KIRO_EFFORT_VALUES, KIRO_ERGO_MODEL, KIRO_OPUS_MODEL, KIRO_SONNET_MODEL, default_model_for_level,
    design_investigation_model, effort_value_for_level, is_auto_model, model_belongs_to_driver, model_for_reasoning,
    model_offers_effort, resolve_model_effort, review_model_for_tier,
};
use crate::AgentDriver;

#[test]
fn auto_is_never_a_qualified_model() {
    for auto in ["auto", "Auto", "AUTO"] {
        assert!(is_auto_model(auto), "{auto}");
        assert!(!model_belongs_to_driver(auto), "{auto}");
        assert!(!model_offers_effort(auto), "{auto}");
    }
}

#[test]
fn qualified_ids_are_accepted_case_insensitively() {
    for model in [KIRO_ERGO_MODEL, KIRO_SONNET_MODEL, KIRO_OPUS_MODEL] {
        assert!(model_belongs_to_driver(model), "{model}");
        assert!(model_belongs_to_driver(&model.to_ascii_uppercase()), "{model}");
    }
    assert!(!model_belongs_to_driver("claude-sonnet-4.5"));
    assert!(!model_belongs_to_driver("opus"));
    assert!(!model_belongs_to_driver("amazon-nova"));
}

#[test]
fn ergo_is_primary_standard_and_engine_default() {
    let menu = KiroDriver::default().descriptor().model_menu;
    assert_eq!(menu.engine_default, KIRO_ERGO_MODEL);
    assert_eq!(model_for_reasoning(ReasoningMode::Standard), KIRO_ERGO_MODEL);
    assert_eq!(model_for_reasoning(ReasoningMode::Investigation), KIRO_OPUS_MODEL);
    assert_eq!(design_investigation_model(), KIRO_OPUS_MODEL);
    for level in [
        EffortLevel::Trivial,
        EffortLevel::Small,
        EffortLevel::Medium,
        EffortLevel::Large,
        EffortLevel::Max,
    ] {
        assert_eq!(default_model_for_level(level), KIRO_ERGO_MODEL, "{level:?}");
    }
    for tier in [
        ReviewModelTier::Fast,
        ReviewModelTier::Balanced,
        ReviewModelTier::Strong,
    ] {
        assert_eq!(review_model_for_tier(tier), KIRO_OPUS_MODEL, "{tier:?}");
    }
}

#[test]
fn claude_maps_all_five_boss_levels_and_ergo_records_effort_as_unsupported() {
    let expected = [
        (EffortLevel::Trivial, "low"),
        (EffortLevel::Small, "medium"),
        (EffortLevel::Medium, "high"),
        (EffortLevel::Large, "xhigh"),
        (EffortLevel::Max, "max"),
    ];
    assert_eq!(
        expected.map(|(_, rung)| rung),
        KIRO_EFFORT_VALUES,
        "Claude ladder must stay aligned with KIRO_EFFORT_VALUES"
    );
    for (level, rung) in expected {
        assert_eq!(effort_value_for_level(level), Some(rung), "{level:?}");
        assert!(model_offers_effort(KIRO_SONNET_MODEL));
        assert!(model_offers_effort(KIRO_OPUS_MODEL));
        assert!(!model_offers_effort(KIRO_ERGO_MODEL));

        let (sonnet, sonnet_effort) = resolve_model_effort(KIRO_SONNET_MODEL, Some(rung));
        assert_eq!(sonnet, KIRO_SONNET_MODEL);
        assert_eq!(sonnet_effort, Some(rung));

        let (opus, opus_effort) = resolve_model_effort(KIRO_OPUS_MODEL, Some(rung));
        assert_eq!(opus, KIRO_OPUS_MODEL);
        assert_eq!(opus_effort, Some(rung));

        let (ergo, ergo_effort) = resolve_model_effort(KIRO_ERGO_MODEL, Some(rung));
        assert_eq!(ergo, KIRO_ERGO_MODEL);
        assert_eq!(
            ergo_effort, None,
            "Ergo must not fabricate {rung} from a mapped Boss level"
        );
    }
}

#[test]
fn resolve_does_not_lower_an_unknown_claude_rung_onto_a_known_one() {
    let (model, effort) = resolve_model_effort(KIRO_SONNET_MODEL, Some("ultra"));
    assert_eq!(model, KIRO_SONNET_MODEL);
    assert_eq!(effort, None);
}

#[test]
fn descriptor_wires_resolve_model_effort() {
    let menu = KiroDriver::default().descriptor().model_menu;
    let resolve = menu.resolve_model_effort.expect("Kiro must resolve model+effort");
    assert_eq!(
        resolve(KIRO_ERGO_MODEL, Some("high")),
        (KIRO_ERGO_MODEL.to_owned(), None)
    );
    assert_eq!(
        resolve(KIRO_OPUS_MODEL, Some("max")),
        (KIRO_OPUS_MODEL.to_owned(), Some("max"))
    );
    assert_eq!(menu.engine_default, KIRO_ERGO_MODEL);
    assert!(!(menu.model_belongs_to_driver)("AUTO"));
}
