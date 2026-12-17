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
    if !matches!(entry.driver.as_str(), "agy" | "agy-3p" | "claude" | "codex") {
        return false;
    }
    let claude = entry.driver == "claude";
    let codex = entry.driver == "codex";
    if !claude && !enabled {
        return false;
    }
    let credits = reading.credits;
    // No Claude credit read happened (the switch was off when it was probed),
    // so there is no observation to report.
    if (claude || codex) && credits.is_none() {
        return false;
    }
    let overages = match credits.and_then(|c| c.enabled) {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "unknown",
    };
    let balance = credits
        .and_then(|c| c.remaining_credits)
        .map_or_else(|| "unknown".to_owned(), |balance| balance.to_string());
    let available = enabled
        && fresh
        && credits.is_some_and(|c| match entry.driver.as_str() {
            "claude" => c.claude_available(),
            "codex" => c.codex_available(),
            _ => c.available(),
        });
    let evidence = match credits {
        Some(credits) if claude => credits.claude_evidence(),
        Some(credits) if codex => credits.codex_evidence(),
        _ => format!("AI Credit Overages: {overages}; Available AI Credits: {balance}"),
    };
    let (credit_name, sentence_start) = match entry.driver.as_str() {
        "claude" => ("usage credits", "Usage credits"),
        "codex" => ("ChatGPT credits", "ChatGPT credits"),
        _ => ("AI credits", "AI credits"),
    };
    let status = if !enabled {
        "Credit-aware dispatch disabled; quota-only policy applies."
    } else if !fresh {
        "Credit observation stale; quota-only policy applies."
    } else if blocked && available {
        "A provider refusal still holds dispatch."
    } else if available
        && (if claude || codex {
            reading.display_only_reason.is_some()
        } else {
            reading
                .windows
                .iter()
                .any(|w| w.applies_to_dispatch && w.used_percent >= 100.0)
        })
    {
        &format!("Running on {credit_name}; subscription exhaustion does not hold dispatch.")
    } else if available {
        &format!("{sentence_start} available after subscription quota; dispatch remains available.")
    } else {
        "Quota-only policy applies."
    };
    conditions.push(EngineCondition::builder()
        .kind(ConditionKind::DriverCreditState)
        .scope(ConditionScope::Driver(entry.driver.clone()))
        .since_epoch_s(entry.observed_at_epoch_s)
        .last_seen_epoch_s(entry.observed_at_epoch_s)
        .evidence(format!("{evidence}. {status}"))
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
                codex: None,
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
    #[test]
    fn codex_conditions_name_the_balance_and_report_nothing_with_the_switch_off() {
        for (balance, flag, expected) in [(30091, true, true), (0, true, false), (30091, false, false)] {
            let mut reading = DriverQuotaReading::builder()
                .used_percent(100.0)
                .window(boss_protocol::DriverQuotaWindow::Weekly)
                .source("fixture")
                .build();
            reading.credits = Some(boss_protocol::DriverCreditState {
                claude: None,
                codex: Some(boss_protocol::CodexCredits {
                    unlimited: false,
                    payable: balance > 0,
                }),
                enabled: None,
                remaining_credits: Some(balance),
            });
            reading.display_only_reason = expected.then(|| "Running on ChatGPT credits".into());
            let entry = DriverQuotaEntry {
                driver: "codex".into(),
                observed_at_epoch_s: 100,
                outcome: boss_protocol::DriverQuotaOutcome::Reading(reading.clone()),
            };
            let mut conditions = Vec::new();
            assert_eq!(collect(&mut conditions, &entry, &reading, flag, true, false), expected);
            if !flag {
                assert!(conditions.is_empty());
                continue;
            }
            assert!(
                conditions[0]
                    .evidence
                    .contains(&format!("ChatGPT credits: {balance} remaining"))
            );
            assert_eq!(conditions[0].evidence.contains("Running on ChatGPT credits"), expected);
        }
    }
    #[test]
    fn claude_without_a_credit_read_reports_nothing_in_either_switch_position() {
        let reading = DriverQuotaReading::builder()
            .used_percent(20.0)
            .window(boss_protocol::DriverQuotaWindow::Weekly)
            .source("fixture")
            .build();
        let entry = DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: 100,
            outcome: boss_protocol::DriverQuotaOutcome::Reading(reading.clone()),
        };
        for enabled in [true, false] {
            let mut conditions = Vec::new();
            assert!(!collect(&mut conditions, &entry, &reading, enabled, true, false));
            assert!(conditions.is_empty());
        }
    }
    #[test]
    fn claude_reports_healthy_exhausted_disabled_unknown_stale_and_held_credit_states() {
        for (enabled, cents, flag, fresh, blocked, covering, expected) in [
            (
                Some(true),
                Some(221005),
                true,
                true,
                false,
                false,
                "Usage credits available after subscription quota",
            ),
            (
                Some(true),
                Some(221005),
                true,
                true,
                false,
                true,
                "Running on usage credits",
            ),
            (Some(true), Some(0), true, true, false, false, "Quota-only policy"),
            (
                Some(false),
                Some(221005),
                true,
                true,
                false,
                false,
                "Usage credits disabled",
            ),
            (None, None, true, true, false, false, "credit availability unreadable"),
            (
                Some(true),
                Some(221005),
                false,
                true,
                false,
                true,
                "Credit-aware dispatch disabled",
            ),
            (
                Some(true),
                Some(221005),
                true,
                false,
                false,
                true,
                "Credit observation stale",
            ),
            (
                Some(true),
                Some(221005),
                true,
                true,
                true,
                true,
                "provider refusal still holds",
            ),
        ] {
            let mut reading = DriverQuotaReading::builder()
                .used_percent(20.0)
                .window(boss_protocol::DriverQuotaWindow::Weekly)
                .source("fixture")
                .build();
            reading.credits = Some(boss_protocol::DriverCreditState {
                codex: None,
                enabled,
                remaining_credits: None,
                claude: Some(boss_protocol::ClaudeUsageCredits {
                    remaining_usd_cents: cents,
                    payable: cents.map(|n| n > 0),
                }),
            });
            reading.display_only_reason = covering.then(|| "Running on usage credits".into());
            let entry = DriverQuotaEntry {
                driver: "claude".into(),
                observed_at_epoch_s: 100,
                outcome: boss_protocol::DriverQuotaOutcome::Reading(reading.clone()),
            };
            let mut conditions = Vec::new();
            collect(&mut conditions, &entry, &reading, flag, fresh, blocked);
            let credit = conditions
                .iter()
                .find(|c| c.kind == ConditionKind::DriverCreditState)
                .unwrap();
            assert!(credit.evidence.contains(expected), "{}: {expected}", credit.evidence);
            assert!(!credit.evidence.contains("Available AI Credits"));
            if cents == Some(221005) {
                assert!(credit.evidence.contains("$2210.05 USD monthly headroom remaining"));
            }
        }
    }
}
