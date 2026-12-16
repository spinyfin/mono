use boss_protocol::{ConditionKind, ConditionScope, DriverQuotaEntry, DriverQuotaReading, EngineCondition};

/// Informational credit state is separate from hard provider refusals.
pub(super) fn collect(
    conditions: &mut Vec<EngineCondition>,
    entry: &DriverQuotaEntry,
    reading: &DriverQuotaReading,
    enabled: bool,
    fresh: bool,
    blocked: bool,
) -> bool {
    if !enabled || !matches!(entry.driver.as_str(), "agy" | "agy-3p") {
        return false;
    }
    let credits = reading.credits;
    let overages = match credits.and_then(|c| c.enabled) {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "unknown",
    };
    let balance = credits
        .and_then(|c| c.remaining_credits)
        .map_or_else(|| "unknown".to_owned(), |balance| balance.to_string());
    let available = enabled && fresh && credits.is_some_and(|c| c.available());
    let status = if !enabled {
        "Credit-aware dispatch disabled; quota-only policy applies."
    } else if !fresh {
        "Credit observation stale; quota-only policy applies."
    } else if blocked && available {
        "A provider refusal still holds dispatch."
    } else if available
        && reading
            .windows
            .iter()
            .any(|w| w.applies_to_dispatch && w.used_percent >= 100.0)
    {
        "Running on AI credits; subscription exhaustion does not hold dispatch."
    } else if available {
        "AI credits available after subscription quota; dispatch remains available."
    } else {
        "Quota-only policy applies."
    };
    conditions.push(EngineCondition::builder()
        .kind(ConditionKind::DriverCreditState)
        .scope(ConditionScope::Driver(entry.driver.clone()))
        .since_epoch_s(entry.observed_at_epoch_s)
        .last_seen_epoch_s(entry.observed_at_epoch_s)
        .evidence(format!("AI Credit Overages: {overages}; Available AI Credits: {balance}. {status}"))
        .recommended_handling("Informational credit observation. Actual provider refusals remain authoritative; do not force-retry held runs.")
        .build());
    available
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conditions_report_running_on_credits_without_an_exhaustion_hold() {
        for (enabled, balance, flag, expected) in [
            (true, 20000, true, true),
            (true, 0, true, false),
            (false, 20000, true, false),
            (true, 20000, false, false),
        ] {
            let mut reading = DriverQuotaReading::from_windows(
                vec![
                    boss_protocol::DriverQuotaLimit::builder()
                        .id("3p-weekly")
                        .label("weekly")
                        .applies_to_dispatch(true)
                        .used_percent(100.0)
                        .window(boss_protocol::DriverQuotaWindow::Weekly)
                        .source("fixture")
                        .build(),
                ],
                0,
            );
            reading.credits = Some(boss_protocol::DriverCreditState {
                enabled: Some(enabled),
                remaining_credits: Some(balance),
                claude: None,
            });
            let entry = DriverQuotaEntry {
                driver: "agy-3p".into(),
                observed_at_epoch_s: 100,
                outcome: boss_protocol::DriverQuotaOutcome::Reading(reading.clone()),
            };
            let mut conditions = Vec::new();
            assert_eq!(collect(&mut conditions, &entry, &reading, flag, true, false), expected);
            if !flag {
                assert!(conditions.is_empty());
                continue;
            }
            assert!(conditions[0].evidence.contains(&balance.to_string()));
            assert_eq!(conditions[0].evidence.contains("Running on AI credits"), expected);
            assert_eq!(conditions[0].kind, ConditionKind::DriverCreditState);
        }
    }
}
