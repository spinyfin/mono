//! Standing sample-ratio checks, independent of PR publication and stage reach.
use super::{CONTROL, Enrolment, ExperimentOutcomesOptions, FamilyOutcomeRecord, TREATMENT, enrolment};
use boss_protocol::ExperimentBalanceGroup;
use std::collections::BTreeMap;

pub(super) fn build_products(
    families: &[FamilyOutcomeRecord],
    options: &ExperimentOutcomesOptions<'_>,
) -> Vec<ExperimentBalanceGroup> {
    let mut products = BTreeMap::new();
    for family in families {
        let index = match enrolment(family, options.applicable_drivers) {
            Enrolment::Arm(TREATMENT) => 0,
            Enrolment::Arm(CONTROL) => 1,
            _ => continue,
        };
        let label = family
            .product_name
            .clone()
            .or_else(|| family.product_id.clone())
            .unwrap_or_else(|| "unknown".into());
        let (_, counts) = products.entry(family.product_id.clone()).or_insert((label, [0u64; 2]));
        counts[index] += 1;
    }
    let p = options
        .expected_treatment_share
        .unwrap_or(f64::from(boss_feature_flags::TREATMENT_BUCKET_LIMIT) / 100.0);
    products
        .into_iter()
        .map(|(key, (label, counts))| ExperimentBalanceGroup {
            key,
            label,
            sample_ratio: super::health::sample_ratio(counts[0], counts[1], p),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcomes::{RecordedLaunchArm, build_experiment_outcomes_with_options};

    fn family(driver: Option<&str>, product: Option<&str>, arm: &str) -> FamilyOutcomeRecord {
        FamilyOutcomeRecord::builder()
            .family_root("root")
            .maybe_first_driver(driver.map(str::to_owned))
            .maybe_product_id(product.map(str::to_owned))
            .launch_arms(vec![RecordedLaunchArm::Arm(arm.into())])
            .merged(true)
            .revisions(0)
            .review_batches(0)
            .findings(0)
            .followups(0)
            .runs(vec![])
            .build()
    }

    #[test]
    fn ci_as_build_driver_imbalance_is_visible_despite_balanced_pool_and_deltas_remain() {
        let mut families = Vec::new();
        for (driver, treatment, control) in [("codex", 26, 57), ("claude", 57, 26)] {
            for (arm, count) in [(TREATMENT, treatment), (CONTROL, control)] {
                for _ in 0..count {
                    let mut f = family(Some(driver), Some("boss"), arm);
                    f.revisions = if driver == "codex" && arm == TREATMENT { 2 } else { 1 };
                    families.push(f);
                }
            }
        }
        let options = ExperimentOutcomesOptions {
            experiment: Some("ci_as_build"),
            ..Default::default()
        };
        let report = build_experiment_outcomes_with_options(&families, &options);
        let health = report.health.unwrap();
        assert!(!health.overall.sample_ratio.warning);
        let balance = health.balance.unwrap();
        let codex = balance
            .by_first_driver
            .iter()
            .find(|g| g.key.as_deref() == Some("codex"))
            .unwrap();
        assert_eq!(codex.sample_ratio.treatment_families, 26);
        assert_eq!(codex.sample_ratio.control_families, 57);
        // Exact probability-ordering binomial test; the historical readout rounded p to 0.0009.
        assert!((codex.sample_ratio.two_sided_p_value.unwrap() - 0.0008775518).abs() < 1e-9);
        assert!(codex.sample_ratio.warning);
        assert_eq!(
            report
                .by_driver
                .iter()
                .find(|d| d.driver == "codex")
                .unwrap()
                .deltas
                .as_ref()
                .unwrap()
                .revisions_per_family,
            Some(1.0)
        );
        assert!(report.deltas.unwrap().revisions_per_family.unwrap() < 1.0);
    }

    #[test]
    fn products_include_one_sided_and_unknown_groups_without_merging_duplicate_names() {
        let mut families = vec![family(None, None, CONTROL)];
        for (id, arm, count) in [("one", TREATMENT, 11), ("one", CONTROL, 1), ("two", CONTROL, 12)] {
            for _ in 0..count {
                let mut f = family(Some("codex"), Some(id), arm);
                f.product_name = Some("same name".into());
                families.push(f);
            }
        }
        let result = build_products(&families, &ExperimentOutcomesOptions::default());
        let one = result.iter().find(|g| g.key.as_deref() == Some("one")).unwrap();
        assert!(one.sample_ratio.warning);
        let two = result.iter().find(|g| g.key.as_deref() == Some("two")).unwrap();
        assert_eq!(two.sample_ratio.treatment_families, 0);
        assert_eq!(two.sample_ratio.control_families, 12);
        assert!(two.sample_ratio.warning);
        assert_eq!(result.iter().find(|g| g.key.is_none()).unwrap().label, "unknown");
    }

    /// Each driver on its own is too small to warn; the product they share is
    /// 11 treatment to 1 control and must.
    #[test]
    fn product_skew_spread_over_drivers_warns_although_no_driver_does() {
        let mut families = Vec::new();
        for (driver, treatment, control) in [("claude", 3, 0), ("codex", 3, 0), ("grok", 3, 0), ("agy", 2, 1)] {
            for (arm, count) in [(TREATMENT, treatment), (CONTROL, control)] {
                families.extend((0..count).map(|_| family(Some(driver), Some("side-project"), arm)));
            }
        }
        // The rest of the population levels the pool and leans no driver far.
        families.extend((0..10).map(|_| family(Some("other"), Some("boss"), CONTROL)));
        families.extend((0..4).map(|_| family(Some("other"), Some("boss"), TREATMENT)));
        let options = ExperimentOutcomesOptions {
            experiment: Some("alpha"),
            ..Default::default()
        };
        let health = build_experiment_outcomes_with_options(&families, &options)
            .health
            .unwrap();
        assert!(!health.overall.sample_ratio.warning);
        let balance = health.balance.unwrap();
        assert_eq!(balance.by_first_driver.len(), 5);
        assert!(balance.by_first_driver.iter().all(|group| !group.sample_ratio.warning));
        let warned: Vec<_> = balance
            .by_product
            .iter()
            .filter(|group| group.sample_ratio.warning)
            .map(|group| group.key.as_deref())
            .collect();
        assert_eq!(warned, [Some("side-project")]);
    }

    #[test]
    fn balance_uses_enrolment_before_outcome_exclusions_and_respects_driver_scope() {
        let mut unpublished = family(Some("codex"), Some("boss"), TREATMENT);
        unpublished.exclusion = Some("no_pr".into());
        let mut mixed = unpublished.clone();
        mixed.launch_arms.push(RecordedLaunchArm::Arm(CONTROL.into()));
        let mut stopped = unpublished.clone();
        stopped.launch_arms = vec![RecordedLaunchArm::Arm("stopped".into())];
        let rows = vec![unpublished, mixed, stopped, family(Some("claude"), None, CONTROL)];
        let options = ExperimentOutcomesOptions {
            experiment: Some("alpha"),
            applicable_drivers: Some(&["codex"]),
            primary_stage: Some("pre_merge_review"),
            reached_stage: true,
            ..Default::default()
        };
        let report = build_experiment_outcomes_with_options(&rows, &options);
        assert_eq!(report.arms[0].outcomes.families, 0);
        let balance = report.health.unwrap().balance.unwrap();
        assert_eq!(balance.by_first_driver.len(), 1);
        assert_eq!(balance.by_first_driver[0].sample_ratio.treatment_families, 1);
        assert_eq!(balance.by_first_driver[0].sample_ratio.control_families, 0);
    }

    #[test]
    fn driver_balance_reuses_health_and_omits_unenrolled_cohorts() {
        let mut unenrolled = family(Some("claude"), None, CONTROL);
        unenrolled.launch_arms.clear();
        let rows = vec![
            family(None, None, CONTROL),
            family(Some("codex"), None, TREATMENT),
            unenrolled,
        ];
        let options = ExperimentOutcomesOptions {
            experiment: Some("example"),
            ..Default::default()
        };
        let report = build_experiment_outcomes_with_options(&rows, &options);
        let health = report.health.unwrap();
        let balance = health.balance.unwrap();
        assert!(
            !balance
                .by_first_driver
                .iter()
                .any(|g| g.key.as_deref() == Some("claude"))
        );
        for group in &balance.by_first_driver {
            let driver = group.key.as_deref().unwrap_or("unknown");
            let cohort = health
                .by_driver
                .iter()
                .find(|c| c.driver.as_deref() == Some(driver))
                .unwrap();
            assert_eq!(group.sample_ratio, cohort.sample_ratio);
        }
        assert_eq!(
            balance
                .by_first_driver
                .iter()
                .find(|g| g.key.is_none())
                .unwrap()
                .sample_ratio
                .control_families,
            1
        );
    }

    #[test]
    fn empty_and_declared_share_are_not_false_warnings() {
        let options = ExperimentOutcomesOptions {
            expected_treatment_share: Some(0.25),
            ..Default::default()
        };
        assert!(build_products(&[], &options).is_empty());
        let families: Vec<_> = (0..40)
            .map(|i| family(Some("codex"), None, if i < 10 { TREATMENT } else { CONTROL }))
            .collect();
        let ratio = &build_products(&families, &options)[0].sample_ratio;
        assert_eq!(ratio.two_sided_p_value, Some(1.0));
        assert!(!ratio.warning);
        assert!(
            super::super::health::sample_ratio(0, 0, 0.5)
                .two_sided_p_value
                .is_none()
        );
        assert!(
            super::super::health::sample_ratio(40, 0, 1.0)
                .two_sided_p_value
                .is_none()
        );
    }
}
