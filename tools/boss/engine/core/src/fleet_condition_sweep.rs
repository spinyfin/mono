//! Fleet episodes consume the condition registry; detection belongs to its producers.
use boss_protocol::{ConditionKind, EngineCondition, FleetConditionEvidence};

/// Initial reviewer thresholds from the human-attention design, in seconds.
#[derive(Debug, Clone, Copy)]
pub struct FleetReviewThresholds {
    pub infrastructure: i64,
    pub ci: i64,
    pub merge_detection: i64,
}

impl Default for FleetReviewThresholds {
    fn default() -> Self {
        Self {
            infrastructure: 10 * 60,
            ci: 30 * 60,
            merge_detection: 15 * 60,
        }
    }
}

impl FleetReviewThresholds {
    pub fn eligible(&self, condition: &EngineCondition, ci_enabled: bool, now: i64) -> bool {
        let threshold = match (condition.kind, &condition.fleet_evidence) {
            (
                ConditionKind::InfrastructureUnreachable,
                Some(FleetConditionEvidence::InfrastructureUnreachable { waiting_items, .. }),
            ) if *waiting_items > 0 => self.infrastructure,
            (ConditionKind::CiStalled, Some(FleetConditionEvidence::CiStalled { waiting_pr_urls, .. }))
                if ci_enabled && waiting_pr_urls.len() >= 3 =>
            {
                self.ci
            }
            (
                ConditionKind::MergeDetectionStalled,
                Some(FleetConditionEvidence::MergeDetectionStalled {
                    consecutive_abandoned, ..
                }),
            ) if *consecutive_abandoned > 0 => self.merge_detection,
            _ => return false,
        };
        now.saturating_sub(condition.since_epoch_s) >= threshold
    }
}

pub fn run_pass(
    db: &boss_work_db::WorkDb,
    conditions: &[EngineCondition],
    flags: &boss_feature_flags::FeatureFlagsStore,
    now: i64,
) -> anyhow::Result<()> {
    let thresholds = FleetReviewThresholds::default();
    let eligible: Vec<_> = conditions
        .iter()
        .filter(|condition| {
            thresholds.eligible(
                condition,
                flags.is_enabled(boss_feature_flags::CI_STALL_DETECTION_FLAG),
                now,
            )
        })
        .cloned()
        .collect();
    db.reconcile_fleet_episodes(
        &eligible,
        flags.is_enabled(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG),
        now,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::ConditionScope;

    fn condition(kind: ConditionKind, evidence: FleetConditionEvidence) -> EngineCondition {
        EngineCondition::builder()
            .kind(kind)
            .scope(ConditionScope::Queue("test".into()))
            .since_epoch_s(100)
            .last_seen_epoch_s(2000)
            .evidence("Engine observation")
            .recommended_handling("Inspect current conditions")
            .fleet_evidence(evidence)
            .build()
    }

    fn check_threshold(condition: EngineCondition, threshold: i64) {
        let limits = FleetReviewThresholds::default();
        assert!(!limits.eligible(&condition, true, 100 + threshold - 1));
        assert!(limits.eligible(&condition, true, 100 + threshold));
        let (_dir, db) = crate::test_support::open_db();
        let eligible = limits
            .eligible(&condition, true, 100 + threshold)
            .then_some(condition)
            .into_iter()
            .collect::<Vec<_>>();
        db.reconcile_fleet_episodes(&eligible, false, 100 + threshold).unwrap();
        assert_eq!(db.list_fleet_episodes(true).unwrap().len(), 1);
        assert!(db.active_fleet_review_events().unwrap().is_empty());
        db.reconcile_fleet_episodes(&[], false, 20000).unwrap();
        assert!(db.list_fleet_episodes(true).unwrap().is_empty());
        assert_eq!(db.list_fleet_episodes(false).unwrap()[0].closed_at, Some(20000));
    }

    #[test]
    fn infrastructure_requires_waiting_work_and_ten_minutes() {
        let evidence = |waiting_items| FleetConditionEvidence::InfrastructureUnreachable {
            host_id: "host".into(),
            endpoint: "https://executor.example".into(),
            waiting_items,
        };
        check_threshold(condition(ConditionKind::InfrastructureUnreachable, evidence(1)), 600);
        assert!(!FleetReviewThresholds::default().eligible(
            &condition(ConditionKind::InfrastructureUnreachable, evidence(0)),
            true,
            10000
        ));
    }

    #[test]
    fn ci_requires_three_prs_thirty_minutes_and_detector_enabled() {
        let mut stalled = condition(
            ConditionKind::CiStalled,
            FleetConditionEvidence::CiStalled {
                waiting_pr_urls: (1..=3)
                    .map(|n| format!("https://github.com/example/repo/pull/{n}"))
                    .collect(),
                auto_retried_prs: 1,
            },
        );
        check_threshold(stalled.clone(), 1800);
        assert!(!FleetReviewThresholds::default().eligible(&stalled, false, 10000));
        if let Some(FleetConditionEvidence::CiStalled { waiting_pr_urls, .. }) = &mut stalled.fleet_evidence {
            waiting_pr_urls.pop();
        }
        assert!(!FleetReviewThresholds::default().eligible(&stalled, true, 10000));
    }

    #[test]
    fn merge_detection_requires_active_signal_and_fifteen_minutes() {
        check_threshold(
            condition(
                ConditionKind::MergeDetectionStalled,
                FleetConditionEvidence::MergeDetectionStalled {
                    consecutive_abandoned: 2,
                    unfinished_items: 3,
                },
            ),
            900,
        );
    }

    #[test]
    fn sweep_flag_off_records_and_enable_only_queues_still_active() {
        let (dir, db) = crate::test_support::open_db();
        let flags = boss_feature_flags::FeatureFlagsStore::new(dir.path().join("flags.toml"));
        flags.load().unwrap();
        assert!(!flags.is_enabled(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG));
        let merge = condition(
            ConditionKind::MergeDetectionStalled,
            FleetConditionEvidence::MergeDetectionStalled {
                consecutive_abandoned: 2,
                unfinished_items: 3,
            },
        );
        run_pass(&db, std::slice::from_ref(&merge), &flags, 1000).unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());
        run_pass(&db, &[], &flags, 1100).unwrap();
        flags.set(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG, true).unwrap();
        run_pass(&db, &[], &flags, 1200).unwrap();
        assert!(db.active_fleet_review_events().unwrap().is_empty());
        run_pass(&db, &[merge], &flags, 1300).unwrap();
        assert_eq!(db.active_fleet_review_events().unwrap().len(), 1);
        assert_eq!(db.list_fleet_episodes(false).unwrap().len(), 2);
    }
}
