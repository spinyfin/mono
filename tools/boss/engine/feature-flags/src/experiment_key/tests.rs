use super::*;
use crate::RetiredExperimentOutcome;

#[test]
fn every_registered_experiment_parses_to_a_key_carrying_its_entry() {
    for spec in EXPERIMENT_REGISTRY.iter() {
        let key = ExperimentKey::parse(spec.key).expect("registered key parses");
        assert_eq!(key.as_str(), spec.key);
        assert_eq!(key.spec(), spec);
        assert_eq!(
            KnownExperimentKey::parse(spec.key),
            Ok(KnownExperimentKey::Registered(key))
        );
        assert!(RetiredExperimentKey::parse(spec.key).is_err());
    }
}

#[test]
fn every_retired_experiment_parses_only_as_retired() {
    for entry in RETIRED_EXPERIMENTS {
        let key = RetiredExperimentKey::parse(entry.key).expect("retired key parses");
        assert_eq!(key.as_str(), entry.key);
        assert_eq!(key.record(), entry);
        assert_eq!(
            KnownExperimentKey::parse(entry.key),
            Ok(KnownExperimentKey::Retired(key))
        );
        assert_eq!(
            ExperimentKey::parse(entry.key),
            Err(UnknownExperimentKey::new(entry.key)),
            "a retired key must not parse as registered"
        );
    }
}

#[test]
fn unknown_text_is_a_typed_error_naming_the_text() {
    let error = KnownExperimentKey::parse("never_registered").unwrap_err();
    assert_eq!(error.key(), "never_registered");
    assert_eq!(error.to_string(), "unknown experiment key \"never_registered\"");
    assert!(ExperimentKey::parse("").is_err());
}

#[test]
fn generated_retired_key_reads_its_retirement_record() {
    let key = RetiredExperimentKey::REVISION_GATE_BAR;
    assert_eq!(key.as_str(), "revision_gate_bar");
    assert_eq!(key.record().outcome, RetiredExperimentOutcome::Adopted);
    assert_eq!(RetiredExperimentKey::parse("revision_gate_bar"), Ok(key));
    assert_eq!(format!("{key}"), "revision_gate_bar");
    assert_eq!(format!("{key:?}"), "RetiredExperimentKey(\"revision_gate_bar\")");
}

#[test]
fn keys_compare_by_text_not_by_entry_address() {
    let spec = EXPERIMENT_REGISTRY.first().expect("at least one registered experiment");
    let copy: &'static ExperimentSpec = Box::leak(Box::new(*spec));
    assert_eq!(ExperimentKey(copy), ExperimentKey::parse(spec.key).unwrap());
}

#[test]
fn const_str_eq_compares_whole_strings() {
    assert!(const_str_eq("ranged_reads", "ranged_reads"));
    assert!(!const_str_eq("ranged_reads", "ranged_read"));
    assert!(!const_str_eq("ranged_reads", "ranged_readz"));
    assert!(const_str_eq("", ""));
}

#[test]
#[should_panic(expected = "needs a treatment-versus-control description")]
fn an_experiment_with_a_blank_description_cannot_be_registered() {
    let mut spec = *EXPERIMENT_REGISTRY.first().expect("at least one registered experiment");
    spec.description = " \n";
    let _ = ExperimentKey::registered(Box::leak(Box::new(spec)), spec.key);
}
