//! Kiro's `/usage` report, from the V2 headless command (retired with V2) or
//! the V3 interactive TUI panel. V3 headless `/usage` goes to the model and is
//! never a source.

use boss_protocol::{
    DriverQuotaFailureKind, DriverQuotaLimit, DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow,
};

use crate::parse::unavailable;

pub const SOURCE: &str = "kiro-cli chat --v3 /usage (private PTY)";

/// Keep the provider's plan percentage and date, without guessing a reset
/// timezone or combining separately expiring trial/add-on credits. This
/// reading deliberately cannot establish a dispatch hold or clear one: the CLI
/// does not report all credit pools as independent blocking quota windows.
pub fn parse_usage(report: &str) -> DriverQuotaOutcome {
    let malformed = || {
        unavailable(
            DriverQuotaFailureKind::Unparseable,
            "Kiro returned no recognized credit usage report",
        )
    };
    let lines: Vec<&str> = report.lines().map(str::trim).collect();
    let mut headers = lines
        .iter()
        .filter_map(|line| line.strip_prefix("Estimated Usage | resets on "));
    let Some(header) = headers.next() else {
        return malformed();
    };
    if headers.next().is_some() {
        return malformed();
    }
    let Some((reset, plan)) = header.split_once(" | ") else {
        return malformed();
    };
    if chrono::NaiveDate::parse_from_str(reset, "%Y-%m-%d").is_err() || !plan.starts_with("KIRO ") {
        return malformed();
    }
    let mut credits = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| line.strip_prefix("Credits (").map(|rest| (index, rest)));
    let Some((credits_index, credits_line)) = credits.next() else {
        return malformed();
    };
    if credits.next().is_some() {
        return malformed();
    }
    let Some((amounts, suffix)) = credits_line.split_once(" covered in plan)") else {
        return malformed();
    };
    let Some((used, total)) = amounts.split_once(" of ") else {
        return malformed();
    };
    // V2 put the percentage on the Credits line. V3's TUI renders it on the
    // bar line below, so take it from there only when no other section or
    // second percentage could be mistaken for it.
    let percent = if suffix.is_empty() {
        let mut candidates = lines
            .iter()
            .skip(credits_index + 1)
            .take_while(|line| !is_usage_section_boundary(line))
            .filter_map(|line| percentage_token(line));
        let Some(percent) = candidates.next() else {
            return malformed();
        };
        if candidates.next().is_some() {
            return malformed();
        }
        percent
    } else {
        let Some(percent) = suffix
            .strip_prefix(',')
            .and_then(|rest| rest.trim().strip_suffix('%'))
            .and_then(number)
        else {
            return malformed();
        };
        percent
    };
    let (Some(used), Some(total)) = (number(used), number(total)) else {
        return malformed();
    };
    if total <= 0.0 || used < 0.0 || percent < 0.0 {
        return malformed();
    }
    let mut reading = DriverQuotaReading::from_windows(
        vec![
            DriverQuotaLimit::builder()
                .id("plan-credits")
                .label(format!("Plan credits ({used} of {total})"))
                .applies_to_dispatch(false)
                .used_percent(percent)
                .window(DriverQuotaWindow::Other { minutes: 0 })
                .resets_at_text(reset)
                .source(SOURCE)
                .used_amount(used)
                .limit_amount(total)
                .build(),
        ],
        0,
    );
    reading.display_only_reason = Some("Plan credits only; trial and add-on credits may extend usage.".into());
    DriverQuotaOutcome::Reading(reading)
}

fn is_usage_section_boundary(line: &str) -> bool {
    [
        "Additional credits",
        "Bonus credits",
        "To manage",
        "Manage your plan",
        "esc to close",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn percentage_token(line: &str) -> Option<f64> {
    line.split_whitespace().find_map(|token| {
        let value = token.strip_suffix('%')?;
        let start = value.find(|c: char| c.is_ascii_digit() || c == '.' || c == '-')?;
        number(&value[start..])
    })
}

fn number(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|value| value.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DriverQuotaProbe, QuotaCache};
    use std::sync::Arc;

    // Captured from an isolated Kiro CLI 3.8.1 V2 /usage command. No account identifiers.
    const REPORT: &str = "Estimated Usage | resets on 2027-01-01 | KIRO POWER\nBonus credits\nTrial credits: 0.00/500 credits used, expires in 359 days\nCredits (20.07 of 9326 covered in plan), 0.2%\nAdditional credits:\n  Add-on credits available for purchase\n";

    // Captured from Kiro CLI 3.8.2's V3 interactive TUI /usage panel, after
    // terminal rendering. The percentage is on the bar line, not Credits.
    const V3_REPORT: &str = " Estimated Usage | resets on 2027-01-01 | KIRO POWER\n Credits (2597.52 of 9326 covered in plan)\n ██████████████░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░ 27.9%\n Additional credits\n Add-on credits available for purchase\n Bonus credits\n Trial credits: 0/500 credits used, expires in 356 days\n To manage your plan or purchase add-on credits navigate to app.kiro.dev/account/usage\n esc to close   Tab to switch to /context\n";

    #[test]
    fn captured_plan_usage_preserves_percentage_and_date_without_inventing_a_reset_instant() {
        let DriverQuotaOutcome::Reading(reading) = parse_usage(REPORT) else {
            panic!("expected reading")
        };
        assert_eq!(reading.used_percent, 0.2);
        assert_eq!(reading.resets_at_text.as_deref(), Some("2027-01-01"));
        assert_eq!(reading.resets_at_epoch_s, None);
        assert_eq!(reading.window, DriverQuotaWindow::Other { minutes: 0 });
        assert_eq!(reading.source, SOURCE);
        assert_eq!(reading.windows[0].label, "Plan credits (20.07 of 9326)");
        assert_eq!(reading.windows[0].used_amount, Some(20.07));
        assert_eq!(reading.windows[0].limit_amount, Some(9326.0));
        assert!(!reading.windows[0].applies_to_dispatch);
        assert!(reading.display_only_reason.is_some());
    }

    #[test]
    fn v3_tui_usage_reads_the_bar_percentage_and_the_same_plan_credits() {
        let DriverQuotaOutcome::Reading(reading) = parse_usage(V3_REPORT) else {
            panic!("expected reading")
        };
        assert_eq!(reading.used_percent, 27.9);
        assert_eq!(reading.resets_at_text.as_deref(), Some("2027-01-01"));
        assert_eq!(reading.windows[0].label, "Plan credits (2597.52 of 9326)");
        assert_eq!(reading.source, SOURCE);
    }

    #[test]
    fn missing_malformed_and_model_generated_output_never_become_zero() {
        for report in [
            String::new(),
            "I can't run `/usage`. It's a Kiro CLI slash command.".into(),
            REPORT.replace("0.2%", "NaN%"),
            REPORT.replace("20.07", "-1"),
            REPORT.replace("9326", "0"),
            REPORT.replace("2027-01-01", "tomorrow"),
            format!("{REPORT}{REPORT}"),
            V3_REPORT.replace(" 27.9%", ""),
            V3_REPORT.replace("27.9%", "NaN%"),
            V3_REPORT.replace("2597.52", "-1"),
            V3_REPORT.replace("9326", "0"),
            V3_REPORT.replace(" Additional credits", " 12.5% extra\n Additional credits"),
            format!("{V3_REPORT}{V3_REPORT}"),
        ] {
            assert!(matches!(
                parse_usage(&report),
                DriverQuotaOutcome::Unavailable {
                    kind: DriverQuotaFailureKind::Unparseable,
                    ..
                }
            ));
        }
        let DriverQuotaOutcome::Reading(zero) = parse_usage(&REPORT.replace("20.07", "0.00").replace("0.2%", "0%"))
        else {
            panic!("real zero")
        };
        assert_eq!(zero.used_percent, 0.0);
    }

    struct ReportProbe(&'static str);
    #[async_trait::async_trait]
    impl DriverQuotaProbe for ReportProbe {
        fn driver(&self) -> &'static str {
            "kiro"
        }
        async fn probe(&self) -> DriverQuotaOutcome {
            parse_usage(self.0)
        }
    }

    #[tokio::test]
    async fn kiro_success_and_failure_survive_the_snapshot_wire_path() {
        for report in [REPORT, "unexpected CLI output"] {
            let cache = QuotaCache::new(vec![Arc::new(ReportProbe(report))]);
            assert_eq!(cache.lookup(false).await.snapshot.pending_drivers, ["kiro"]);
            let snapshot = cache.snapshot(false).await;
            assert!(snapshot.pending_drivers.is_empty());
            assert_eq!(snapshot.entries.len(), 1);
            let entry = &snapshot.entries[0];
            assert_eq!(entry.driver, "kiro");
            assert!(entry.observed_at_epoch_s > 0);
            assert_eq!(entry.outcome, parse_usage(report));
            let wire = serde_json::to_value(&snapshot).unwrap();
            let decoded: boss_protocol::DriverQuotaSnapshot = serde_json::from_value(wire).unwrap();
            assert_eq!(decoded, snapshot);
        }
    }

    struct ColdProbe;
    #[async_trait::async_trait]
    impl DriverQuotaProbe for ColdProbe {
        fn driver(&self) -> &'static str {
            "kiro"
        }
        fn timeout(&self) -> Option<std::time::Duration> {
            Some(std::time::Duration::from_secs(2))
        }
        async fn probe(&self) -> DriverQuotaOutcome {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            parse_usage(REPORT)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn kiro_cold_start_can_use_its_own_deadline() {
        let cache = QuotaCache::new(vec![Arc::new(ColdProbe)]).with_policy(
            crate::DEFAULT_TTL,
            crate::DEFAULT_MIN_REFRESH_INTERVAL,
            std::time::Duration::from_millis(1),
        );
        assert_eq!(cache.snapshot(false).await.entries[0].outcome, parse_usage(REPORT));
    }
}
