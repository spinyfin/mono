use super::*;
use serde_json::json;

#[test]
fn handoff_json_preserves_fields_and_legacy_write_id_default() {
    let legacy = json!({
        "body": "Keep the operator's decisions.\nNext step: verify.",
        "written_at": 1785144180_i64,
        "writer_spawn_token": "session-a"
    });
    let mut handoff: CoordinatorHandoff = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(handoff.write_id, "");
    let mut expected = legacy;
    expected["write_id"] = json!("");
    assert_eq!(serde_json::to_value(&handoff).unwrap(), expected);

    handoff.write_id = "write-a".into();
    expected["write_id"] = json!("write-a");
    assert_eq!(serde_json::to_value(&handoff).unwrap(), expected);
    assert_eq!(serde_json::from_value::<CoordinatorHandoff>(expected).unwrap(), handoff);
    assert_eq!(HandoffState::Present(handoff).audit_outcome(), "present");
    assert_eq!(HandoffState::Missing.audit_outcome(), "missing");
    assert_eq!(
        HandoffState::Unreadable("invalid JSON".into()).audit_outcome(),
        "unreadable"
    );
}

#[test]
fn handoff_missing_required_fields_remains_unreadable() {
    let complete = json!({"body": "handoff", "written_at": 42, "writer_spawn_token": ""});
    for key in ["body", "written_at", "writer_spawn_token"] {
        let mut incomplete = complete.clone();
        incomplete.as_object_mut().unwrap().remove(key);
        assert!(
            serde_json::from_value::<CoordinatorHandoff>(incomplete).is_err(),
            "{key}"
        );
    }
}

#[test]
fn semantic_storage_labels_and_unknown_fallbacks_are_stable() {
    for (condition, label) in [
        (SemanticToolCondition::InFlight, "in_flight"),
        (SemanticToolCondition::Yielded, "yielded"),
        (SemanticToolCondition::Idle, "idle"),
        (SemanticToolCondition::Unknown, "unknown"),
    ] {
        assert_eq!(condition.as_str(), label);
        assert_eq!(SemanticToolCondition::parse(Some(label)), condition);
    }
    for (condition, label) in [
        (SemanticTurnCondition::InTurn, "in_turn"),
        (SemanticTurnCondition::Ended, "ended"),
        (SemanticTurnCondition::Unknown, "unknown"),
    ] {
        assert_eq!(condition.as_str(), label);
        assert_eq!(SemanticTurnCondition::parse(Some(label)), condition);
    }
    for value in [None, Some(""), Some("future-state")] {
        assert_eq!(SemanticToolCondition::parse(value), SemanticToolCondition::Unknown);
        assert_eq!(SemanticTurnCondition::parse(value), SemanticTurnCondition::Unknown);
    }
}

#[test]
fn cost_snapshot_defaults_preserve_absence_and_zero_distinction() {
    let absent = RunCostSnapshot::builder().build();
    assert_eq!(absent, RunCostSnapshot::default());
    assert!(!absent.full_replacement);
    assert_eq!(absent.input_tokens, None);
    assert_eq!(absent.cache_creation_ttl_split_known, None);
    let zero = RunCostSnapshot::builder()
        .input_tokens(0)
        .cache_creation_ttl_split_known(false)
        .build();
    assert_eq!(zero.input_tokens, Some(0));
    assert_eq!(zero.cache_creation_ttl_split_known, Some(false));
    assert_ne!(absent, zero);
}

mod provider_credit_values {
    use crate::provider_credits::*;

    fn amount(portion: ProviderCreditPortion, value: f64) -> ProviderCreditAmount {
        ProviderCreditAmount {
            portion,
            amount: value,
            source: ProviderCreditSource::TurnCompletion,
        }
    }

    fn record(turn: Option<&str>, amounts: Vec<ProviderCreditAmount>) -> ProviderCreditRecord {
        ProviderCreditRecord {
            unit: ProviderCreditUnit::KiroCredit,
            session_id: "session-a".into(),
            turn_id: turn.map(str::to_owned),
            cli_version: Some("3.8.1".into()),
            amounts,
        }
    }

    #[test]
    fn storage_labels_round_trip_and_unknown_labels_are_not_defaulted() {
        assert_eq!(
            ProviderCreditUnit::parse(ProviderCreditUnit::KiroCredit.as_str()),
            Some(ProviderCreditUnit::KiroCredit)
        );
        for portion in ProviderCreditPortion::ALL {
            assert_eq!(ProviderCreditPortion::parse(portion.as_str()), Some(portion));
        }
        for source in [
            ProviderCreditSource::TurnCompletion,
            ProviderCreditSource::MeteringUsage,
            ProviderCreditSource::SessionUsage,
            ProviderCreditSource::UsageSummary,
            ProviderCreditSource::CreditSplit,
        ] {
            assert_eq!(ProviderCreditSource::parse(source.as_str()), Some(source));
        }
        for basis in [
            ProviderCreditBasis::SessionCumulative,
            ProviderCreditBasis::TurnSum,
            ProviderCreditBasis::Mixed,
        ] {
            assert_eq!(ProviderCreditBasis::parse(basis.as_str()), Some(basis));
        }
        assert_eq!(ProviderCreditUnit::parse("usd"), None);
        assert_eq!(ProviderCreditUnit::parse("tokens"), None);
        assert_eq!(ProviderCreditPortion::parse(""), None);
        assert_eq!(ProviderCreditSource::parse("future"), None);
        assert_eq!(ProviderCreditBasis::parse("future"), None);
    }

    #[test]
    fn validation_accepts_zero_and_rejects_unusable_records() {
        let main = |value| amount(ProviderCreditPortion::Main, value);
        assert_eq!(record(Some("turn-1"), vec![main(0.0)]).validate(), Ok(()));
        assert_eq!(record(None, vec![main(0.05240020187396351)]).validate(), Ok(()));
        let mut blank = record(None, vec![main(1.0)]);
        blank.session_id = "  ".into();
        assert_eq!(blank.validate(), Err(ProviderCreditError::EmptySessionId));
        assert_eq!(
            record(Some(""), vec![main(1.0)]).validate(),
            Err(ProviderCreditError::EmptyTurnId)
        );
        assert_eq!(record(None, vec![]).validate(), Err(ProviderCreditError::NoAmounts));
        for bad in [f64::NAN, f64::INFINITY, -0.1] {
            assert_eq!(
                record(None, vec![main(bad)]).validate(),
                Err(ProviderCreditError::InvalidAmount(ProviderCreditPortion::Main))
            );
        }
        assert_eq!(
            record(None, vec![main(1.0), main(2.0)]).validate(),
            Err(ProviderCreditError::DuplicatePortion(ProviderCreditPortion::Main))
        );
    }
}
