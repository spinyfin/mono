//! Failure conditions share the health banner's engine-owned evidence.

use super::*;

pub(super) fn post_start_conditions(streaks: &[SpawnFailureStreak], now: i64) -> Vec<EngineCondition> {
    let mut by_driver: BTreeMap<&str, Vec<&SpawnFailureStreak>> = BTreeMap::new();
    for streak in streaks
        .iter()
        .filter(|s| s.phase == boss_protocol::FailureStreakPhase::PostStart)
    {
        by_driver.entry(&streak.driver).or_default().push(streak);
    }
    by_driver.into_iter().map(|(driver, streaks)| {
        let evidence = streaks.iter().map(|streak| {
            let issue = boss_engine_runtime::pre_start_streak::health_issue_for(streak, now);
            format!("{}\n{}", issue.title, issue.body)
        }).collect::<Vec<_>>().join("\n\n");
        EngineCondition::builder()
            .kind(ConditionKind::DriverRunFailureStreak)
            .scope(ConditionScope::Driver(driver.into()))
            .since_epoch_s(streaks.iter().map(|s| s.first_failure_epoch_s).min().unwrap_or(now))
            .last_seen_epoch_s(streaks.iter().map(|s| s.latest_failure_epoch_s).max().unwrap_or(now))
            .evidence(evidence)
            .recommended_handling("Inspect the latest run failure and recovery diagnostics. The alert clears on the next successful run of the affected driver and worker kind; it does not pause dispatch or change driver allocation.")
            .build()
    }).collect()
}

pub(super) fn kiro_rate_condition(entries: &BTreeMap<String, DriverExhaustion>, now: i64) -> Option<EngineCondition> {
    let entry = entries.get(DRIVER_SLUG_KIRO)?;
    let until = entry.active_refusal_until()?;
    let evidence = entry.effective_refusal_message();
    if until <= now || !boss_engine_driver::kiro::credit_rate_limit::is_credit_rate_limit(evidence) {
        return None;
    }
    Some(EngineCondition::builder()
        .kind(ConditionKind::DriverRateLimited)
        .scope(ConditionScope::Driver(DRIVER_SLUG_KIRO.into()))
        .since_epoch_s(entry.first_seen_epoch_s.unwrap_or(now))
        .last_seen_epoch_s(entry.last_seen_epoch_s.unwrap_or(now))
        .evidence(format!("Kiro credit/request rate limit: {evidence}. Retry {}.", boss_engine_utils::epoch_time::due_phrase(until, now)))
        .recommended_handling("The affected worker waits for the provider retry window and resumes the same session automatically. Do not manually retry during the wait. Inspect recovery diagnostics if bounded retries raise an attention item.")
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus, FinishExecutionRunInput};

    fn capture_fixture(name: &str, conditions: &[EngineCondition]) {
        if let Ok(output) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
            std::fs::write(
                std::path::Path::new(&output).join(format!("kiro-conditions-{name}.json")),
                serde_json::to_vec_pretty(&serde_json::json!({"conditions": conditions, "enabled": true})).unwrap(),
            )
            .unwrap();
        }
    }

    #[tokio::test]
    async fn kiro_credit_wait_is_visible_without_an_adaptive_cap() {
        let (state, _dir) = crate::app::tests::test_server_state();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        state
            .work_db
            .record_live_provider_refusal(
                "kiro",
                "waiting-worker",
                "refused [kiro-throttle errorType=ClientThrottleError retryErrorType=THROTTLING]",
                now + 300,
                now,
                false,
            )
            .unwrap();
        let conditions = build_current_conditions(&state);
        let rate = conditions
            .iter()
            .find(|c| c.kind == ConditionKind::DriverRateLimited)
            .unwrap();
        assert!(rate.evidence.contains("ClientThrottleError"));
        assert!(
            !conditions
                .iter()
                .any(|c| c.kind == ConditionKind::KiroConcurrencyLimited)
        );
        capture_fixture("rate", &conditions);
        state.feature_flags.set("current_conditions_feed", false).unwrap();
        assert!(build_current_conditions(&state).is_empty());
    }

    #[tokio::test]
    async fn kiro_streak_and_rate_share_health_evidence_and_clear_with_their_sources() {
        let (state, dir) = crate::app::tests::test_server_state();
        let db = &state.work_db;
        let product = boss_engine_runtime::test_support::create_test_product(db).id;
        let item_a = boss_engine_runtime::test_support::create_test_chore_manual(db, &product, "Item A").id;
        let item_b = boss_engine_runtime::test_support::create_test_chore_manual(db, &product, "Item B").id;
        capture_fixture("empty", &build_current_conditions(&state));
        for n in 0..6 {
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(if n % 2 == 0 { &item_a } else { &item_b })
                        .kind(ExecutionKind::TaskImplementation)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            let (_, run) = db
                .start_execution_run(
                    &execution.id,
                    &format!("worker-{n}"),
                    "repo",
                    "lease",
                    "workspace",
                    dir.path().to_str().unwrap(),
                )
                .unwrap();
            db.record_execution_launch_config(&execution.id, "kiro", "test-model", None)
                .unwrap();
            db.finish_execution_run(
                FinishExecutionRunInput::builder()
                    .execution_id(&execution.id)
                    .run_id(&run.id)
                    .execution_status(if n == 5 {
                        ExecutionStatus::Completed
                    } else {
                        ExecutionStatus::Failed
                    })
                    .run_status(if n == 5 { "completed" } else { "failed" })
                    .error_text("ClientNetworkError: retry delivery failed")
                    .record_last_error(true)
                    .build(),
            )
            .unwrap();
            if n != 4 {
                continue;
            }
            let conditions = build_current_conditions(&state);
            let streak = conditions
                .iter()
                .find(|c| c.kind == ConditionKind::DriverRunFailureStreak)
                .unwrap();
            assert!(streak.evidence.contains("5 consecutive failures across 2 work items"));
            assert!(streak.evidence.contains("failing after start"));
            let report = crate::app::handler_helpers::build_engine_health_report(&state);
            let issue = report
                .issues
                .iter()
                .find(|i| i.kind == "post_start_failure_streak")
                .unwrap();
            assert!(streak.evidence.contains(&issue.title));
            assert!(streak.evidence.contains(&issue.body));
            assert_eq!(report.conditions, conditions);
            capture_fixture("streak", &conditions);

            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            db.record_live_provider_refusal(
                "kiro",
                "waiting-worker",
                "refused [kiro-throttle errorType=ClientThrottleError retryErrorType=THROTTLING]",
                now + 300,
                now,
                true,
            )
            .unwrap();
            let combined = build_current_conditions(&state);
            assert!(combined.iter().any(|c| c.kind == ConditionKind::DriverRateLimited));
            capture_fixture("combined", &combined);
            let entries = db.list_driver_exhaustion().unwrap();
            assert!(kiro_rate_condition(&entries, now + 300).is_none());
            db.clear_live_provider_refusal("kiro", "waiting-worker").unwrap();
            assert!(
                !build_current_conditions(&state)
                    .iter()
                    .any(|c| c.kind == ConditionKind::DriverRateLimited)
            );
        }
        assert!(
            !build_current_conditions(&state)
                .iter()
                .any(|c| c.kind == ConditionKind::DriverRunFailureStreak)
        );
    }
}
