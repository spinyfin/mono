//! Feature-flag and experiment-listing conversions shared by `bossctl` and
//! the engine's operator handlers.

use boss_protocol::{ExperimentListEntry, FeatureFlagSnapshot};
use boss_protocol_client_operator::v1 as proto;

pub fn feature_flag_snapshot_to_proto(flag: &FeatureFlagSnapshot) -> proto::FeatureFlagSnapshot {
    proto::FeatureFlagSnapshot {
        name: flag.name.clone(),
        description: flag.description.clone(),
        category: flag.category.clone(),
        default_enabled: flag.default_enabled,
        enabled: flag.enabled,
        capability_present: flag.capability_present,
        overridden: flag.overridden,
        state_since_epoch_s: flag.state_since_epoch_s,
        state_since_exact: flag.state_since_exact,
    }
}

pub fn feature_flag_snapshot_from_proto(flag: proto::FeatureFlagSnapshot) -> FeatureFlagSnapshot {
    FeatureFlagSnapshot {
        name: flag.name,
        description: flag.description,
        category: flag.category,
        default_enabled: flag.default_enabled,
        enabled: flag.enabled,
        capability_present: flag.capability_present,
        overridden: flag.overridden,
        state_since_epoch_s: flag.state_since_epoch_s,
        state_since_exact: flag.state_since_exact,
    }
}

pub fn experiment_list_entry_to_proto(entry: &ExperimentListEntry) -> proto::ExperimentListEntry {
    proto::ExperimentListEntry {
        key: entry.key.clone(),
        description: entry.description.clone(),
        state: entry.state.clone(),
        lane: entry.lane.clone(),
        splits: entry.splits,
        requires: entry.requires.clone(),
        waiting_on: entry.waiting_on.clone(),
        held_by: entry.held_by.clone(),
        applicable_drivers: entry.applicable_drivers.clone(),
        primary_stage: entry.primary_stage.clone(),
        run_predicate_label: entry.run_predicate_label.clone(),
    }
}

pub fn experiment_list_entry_from_proto(entry: proto::ExperimentListEntry) -> ExperimentListEntry {
    ExperimentListEntry {
        key: entry.key,
        description: entry.description,
        state: entry.state,
        lane: entry.lane,
        splits: entry.splits,
        requires: entry.requires,
        waiting_on: entry.waiting_on,
        held_by: entry.held_by,
        applicable_drivers: entry.applicable_drivers,
        primary_stage: entry.primary_stage,
        run_predicate_label: entry.run_predicate_label,
    }
}

pub fn feature_flags_list_to_proto(
    flags: &[FeatureFlagSnapshot],
    experiments: &[ExperimentListEntry],
) -> proto::ListFeatureFlagsResponse {
    proto::ListFeatureFlagsResponse {
        flags: flags.iter().map(feature_flag_snapshot_to_proto).collect(),
        experiments: experiments.iter().map(experiment_list_entry_to_proto).collect(),
    }
}

pub fn feature_flags_list_from_proto(
    response: proto::ListFeatureFlagsResponse,
) -> (Vec<FeatureFlagSnapshot>, Vec<ExperimentListEntry>) {
    (
        response
            .flags
            .into_iter()
            .map(feature_flag_snapshot_from_proto)
            .collect(),
        response
            .experiments
            .into_iter()
            .map(experiment_list_entry_from_proto)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_flag() -> FeatureFlagSnapshot {
        FeatureFlagSnapshot::builder()
            .name("client_operator_api")
            .description("Serve operator RPCs.")
            .category("network")
            .default_enabled(true)
            .enabled(false)
            .capability_present(true)
            .overridden(true)
            .state_since_epoch_s(1_700_000_000)
            .state_since_exact(true)
            .build()
    }

    fn sample_experiment() -> ExperimentListEntry {
        ExperimentListEntry::builder()
            .key("ci_as_checkleft")
            .description("Treat CI as checkleft.")
            .state("waiting")
            .lane("ci")
            .splits(true)
            .requires(vec!["token_experiments".into()])
            .waiting_on(vec!["token_experiments".into()])
            .held_by("other_experiment")
            .applicable_drivers(vec!["claude".into(), "codex".into()])
            .primary_stage("implementation")
            .run_predicate_label("small chores")
            .build()
    }

    #[test]
    fn feature_flag_snapshot_round_trips_all_fields() {
        let original = sample_flag();
        let decoded = feature_flag_snapshot_from_proto(feature_flag_snapshot_to_proto(&original));
        assert_eq!(decoded, original);
    }

    #[test]
    fn feature_flag_snapshot_round_trips_absent_optionals() {
        let original = FeatureFlagSnapshot::builder()
            .name("example")
            .description("desc")
            .category("misc")
            .default_enabled(false)
            .enabled(false)
            .build();
        let decoded = feature_flag_snapshot_from_proto(feature_flag_snapshot_to_proto(&original));
        assert_eq!(decoded, original);
        assert!(decoded.capability_present.is_none());
        assert!(decoded.state_since_epoch_s.is_none());
        assert!(!decoded.overridden);
        assert!(!decoded.state_since_exact);
    }

    #[test]
    fn experiment_list_entry_round_trips_all_fields() {
        let original = sample_experiment();
        let decoded = experiment_list_entry_from_proto(experiment_list_entry_to_proto(&original));
        assert_eq!(decoded, original);
    }

    #[test]
    fn experiment_list_entry_round_trips_minimal_optionals() {
        let original = ExperimentListEntry::builder()
            .key("plain")
            .state("off")
            .splits(false)
            .build();
        let decoded = experiment_list_entry_from_proto(experiment_list_entry_to_proto(&original));
        assert_eq!(decoded, original);
    }

    #[test]
    fn feature_flags_list_round_trips_flags_and_experiments() {
        let flags = vec![sample_flag()];
        let experiments = vec![sample_experiment()];
        let (decoded_flags, decoded_experiments) =
            feature_flags_list_from_proto(feature_flags_list_to_proto(&flags, &experiments));
        assert_eq!(decoded_flags, flags);
        assert_eq!(decoded_experiments, experiments);
    }
}
