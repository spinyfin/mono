//! Finding drill-down for the same scope-decision cohort as the aggregate CLI report.
use crate::*;
use boss_protocol::{ReviewScopeFindingRow, ReviewScopeStatsFilter};

#[work_db_boundary::instrument]
impl WorkDb {
    pub(crate) fn review_scope_finding_rows(
        &self,
        filter: &ReviewScopeStatsFilter,
    ) -> Result<Vec<ReviewScopeFindingRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT d.id, d.product_id, d.work_item_id, COALESCE(t.name, d.work_item_id),
                    COALESCE(d.pr_url, t.pr_url), d.finding_id, d.finding_title, d.scope_reason,
                    d.answer, d.raised_at, d.answered_at
             FROM pr_review_scope_decisions d
             LEFT JOIN products p ON p.id = d.product_id
             LEFT JOIN tasks t ON t.id = d.work_item_id
             WHERE (?1 IS NULL OR d.product_id = ?1 OR p.slug = ?1)
               AND (?2 IS NULL OR d.raised_at >= ?2)
               AND (?3 IS NULL OR d.raised_at <= ?3)
             ORDER BY d.raised_at, d.id",
        )?;
        let rows = stmt.query_map(
            params![filter.product, filter.since_epoch_s, filter.until_epoch_s],
            |row| {
                let raised_at: i64 = row.get(9)?;
                let answered_at: Option<i64> = row.get(10)?;
                let answer: String = row.get(8)?;
                let time_to_answer_secs = if answer == "unanswered" {
                    None
                } else {
                    answered_at.map(|value| value.saturating_sub(raised_at).max(0))
                };
                Ok(ReviewScopeFindingRow {
                    id: row.get(0)?,
                    product_id: row.get(1)?,
                    work_item_id: row.get(2)?,
                    work_item_name: row.get(3)?,
                    pr_url: row.get(4)?,
                    finding_id: row.get(5)?,
                    finding_title: row.get(6)?,
                    scope_reason: row.get(7)?,
                    answer,
                    raised_at,
                    time_to_answer_secs,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_test_chore_manual, create_test_product, open_db};

    #[test]
    fn review_window_scope_rates_and_drilldown_keep_pending_answers_unknown() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore_manual(&db, product.id.clone(), "Review scope fixture");
        let conn = db.connect().unwrap();
        for (id, raised, answer, answered) in [
            ("one", 100, "in_scope", Some(160)),
            ("two", 101, "unanswered", None),
            ("outside", 200, "dropped", Some(220)),
        ] {
            conn.execute(
                "INSERT INTO pr_review_scope_decisions (id, product_id, work_item_id, decision_task_id, proposal_id, pr_number, review_round, finding_id, finding_file, finding_title, finding_key, severity, scope_reason, trigger_a, trigger_c, answer, raised_at, answered_at, pr_url)
                 VALUES (?1, ?2, ?3, 'decision', ?1, 1, 1, ?1, 'store.rs', 'Reconcile existing rows', ?1, 'high', 'A+C', 1, 1, ?4, ?5, ?6, 'https://github.com/example/repo/pull/1')",
                params![id, product.id, task.id, answer, raised, answered],
            ).unwrap();
        }
        let report = db
            .review_yield_report(
                &boss_protocol::ReviewYieldRequest {
                    since_epoch_s: 100,
                    until_epoch_s: 200,
                    experiment: None,
                },
                300,
            )
            .unwrap();
        let scope = report.scope_decisions.unwrap();
        assert_eq!(scope.totals.findings_held, 2);
        assert_eq!(scope.totals.decisions_raised, 1);
        assert_eq!(scope.totals.answer_rates["unanswered"], Some(0.5));
        assert_eq!(scope.totals.trigger_rates["c"], Some(1.0));
        assert_eq!(scope.totals.by_trigger_answer["a"].unanswered, 1);
        assert_eq!(scope.totals.median_time_to_answer_secs, Some(60));
        let pending = scope.rows.iter().find(|row| row.id == "two").unwrap();
        assert_eq!(pending.work_item_name, task.name);
        assert_eq!(pending.time_to_answer_secs, None);
        assert_eq!(pending.answer, "unanswered");
        assert_eq!(
            pending.pr_url.as_deref(),
            Some("https://github.com/example/repo/pull/1")
        );
        assert!(!scope.rows.iter().any(|row| row.id == "outside"));
        let empty = db
            .review_scope_stats(&ReviewScopeStatsFilter {
                product: Some("absent".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(empty.rows.is_empty());
        assert_eq!(empty.totals.answer_rates["in_scope"], None);
        assert_eq!(empty.totals.median_time_to_answer_secs, None);
    }
}
