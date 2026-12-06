//! USD disclosures shared by cost summary and row formatting.

use super::*;

pub(super) fn format_measurement_usd_summary(m: &CostMeasurement) -> Option<String> {
    let usd = m.estimated_usd?;
    let mut amount = format!("${usd:.2}");
    if let Some(subscription) = m.subscription_estimated_usd {
        amount = format!("{amount} (of which ${subscription:.2} API-equivalent for subscription drivers)");
    }
    let mut notes = m.pricing_notes.clone();
    if m.estimated_usd_partial {
        notes.push("PARTIAL — see pricing gaps".to_owned());
    }
    if m.unsplit_cache_write_runs > 0 {
        notes.push(format!(
            "unsplit_cache_write ×{} — priced at short-retention cache-write rate (Claude 5m / OpenAI 30m)",
            m.unsplit_cache_write_runs
        ));
    }
    if notes.is_empty() {
        Some(format!("{amount} (ESTIMATE, not billing truth)"))
    } else {
        Some(format!("{amount}, {} (ESTIMATE, not billing truth)", notes.join("; ")))
    }
}

pub(super) fn format_top_row_usd(row: &boss_protocol::CostTopRow) -> String {
    let value = match row.estimated_usd {
        Some(value) if row.unsplit_cache_write => format!("${value:.2} (unsplit_cache_write)"),
        Some(value) => format!("${value:.2}"),
        None => "—".to_owned(),
    };
    with_pricing_caveats(value, &row.caveats)
}

pub(super) fn with_pricing_caveats(value: String, caveats: &[boss_protocol::UsageCaveat]) -> String {
    let notes: Vec<_> = caveats
        .iter()
        .filter(|c| {
            matches!(
                c.code.as_str(),
                "context_price_tier" | "model_price_proxy" | "subscription_estimate" | "unreported_cache_write"
            )
        })
        .filter_map(|c| c.detail.as_deref())
        .collect();
    if notes.is_empty() {
        value
    } else {
        format!("{value} ({})", notes.join("; "))
    }
}

pub(super) fn format_unpriced_share(unpriced: i64, total: i64) -> String {
    let share = if total > 0 {
        100.0 * unpriced as f64 / total as f64
    } else {
        0.0
    };
    format!(
        "Unpriced tokens: {} / {} ({share:.1}% of recorded tokens; unknown counts excluded)",
        format_tokens(unpriced),
        format_tokens(total)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_disclosures_and_unpriced_share_are_visible() {
        assert_eq!(
            format_unpriced_share(25, 100),
            "Unpriced tokens: 25 / 100 (25.0% of recorded tokens; unknown counts excluded)"
        );
        assert!(format_unpriced_share(0, 0).contains("0.0%"));
        assert!(format_unpriced_share(100, 100).contains("100.0%"));
        let caveats = vec![
            boss_protocol::UsageCaveat {
                code: "subscription_estimate".into(),
                detail: Some("API-equivalent estimate (subscription driver)".into()),
            },
            boss_protocol::UsageCaveat {
                code: "model_price_proxy".into(),
                detail: Some("grok-4.6 list-price proxy".into()),
            },
        ];
        let cell = with_pricing_caveats("$2.00".into(), &caveats);
        assert!(cell.contains("API-equivalent estimate (subscription driver)"));
        assert!(cell.contains("grok-4.6 list-price proxy"));

        let mut blended = CostMeasurement::builder()
            .estimated_usd_partial(false)
            .runs_measured(1)
            .runs_total(1)
            .runs_unmeasured(0)
            .runs_zero(0)
            .total_tokens(1)
            .build();
        blended.estimated_usd = Some(23.60);
        blended.subscription_estimated_usd = Some(10.00);
        assert_eq!(
            format_measurement_usd_summary(&blended).as_deref(),
            Some("$23.60 (of which $10.00 API-equivalent for subscription drivers) (ESTIMATE, not billing truth)")
        );
    }
}
