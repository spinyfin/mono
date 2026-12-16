//! Snapshot query behind `boss cost review-yield`.
//!
//! Two set-based reads over the review batches created in a window, handed to
//! the pure builder in `boss_pr_review` as [`YieldBatch`]es:
//!
//! 1. the batches, each with its applied verdict row and the remediation task
//!    that row points at (its kind, status, whether it changed code, whether
//!    the PR it belongs to is recorded as merged);
//! 2. the batches' members, each with the experiment arm set recorded on its
//!    execution and the findings in its accepted report or verdict.
//!
//! Every join is on a primary key or an indexed column, and no statement walks
//! a table that is not already limited to the window. Stored payloads are
//! reduced to their findings as they are read, so a window's reports are never
//! held in memory at once. Findings are the only part of a payload read.

use std::collections::HashMap;

use crate::*;
use boss_pr_review::{
    RemediationKind, YieldBatch, YieldMember, YieldRemediation, YieldVerdict, findings_from_report_payload,
    findings_from_verdict_payload,
};
use boss_protocol::{
    ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewClassification, ReviewYieldReport,
    ReviewYieldRequest,
};

/// The window predicate. `created_at` is stored as epoch-second text.
const IN_WINDOW: &str = "CAST(b.created_at AS INTEGER) >= ?1 AND CAST(b.created_at AS INTEGER) < ?2";

/// The batches in a window, in creation order.
///
/// `prior_verdicts` is how many earlier pre-merge verdicts, other than
/// stale-head ones, the same PR has: the number of review rounds already
/// decided, which is what the review-cycle cap counts. It looks back past the
/// window, so a batch's round does not depend on where the window starts.
///
/// `CROSS JOIN` fixes the loop order: the PR's own batches by `cycle_root_id`,
/// then their verdicts by `batch_id`. Left to choose, the planner walks every
/// verdict once per batch.
///
/// A remediation is a revision when its task is still a `revision`, otherwise
/// a follow-up. A revision converted to a follow-up when its PR merged first
/// is read as a follow-up. A revision changed code when one of its executions
/// recorded a different PR head after than before; a follow-up when it opened
/// a PR. A revision is merged when the PR it was pushed to is; a follow-up
/// when its own PR is. Merge evidence is the confirmed-merge journal, so a
/// merge from before that journal existed reads as not merged.
fn batches_sql() -> String {
    let prior = crate::cost_report_db::attribution::prior_verdicts_sql();
    let revision = TaskKind::Revision.as_str();
    format!(
        "SELECT b.id, b.phase, b.classification_json,
                {prior},
                v.gate_outcome, v.revision_warranted, v.revision_task_id,
                t.kind, t.status, t.pr_url,
                (SELECT json_group_array(e.canonical_pr_url) FROM pr_merge_evidence e
                         WHERE e.root_task_id = CASE WHEN t.kind = '{revision}' THEN b.cycle_root_id ELSE t.id END),
                EXISTS (SELECT 1 FROM work_executions x
                         WHERE x.work_item_id = t.id
                           AND x.pr_head_before IS NOT NULL AND x.pr_head_after IS NOT NULL
                           AND x.pr_head_before <> x.pr_head_after), b.pr_url, b.single_reviewer
           FROM pr_review_batches b
           LEFT JOIN pr_review_verdicts v ON v.batch_id = b.id
           LEFT JOIN tasks t ON t.id = v.revision_task_id
          WHERE {IN_WINDOW}
          ORDER BY CAST(b.created_at AS INTEGER), b.id"
    )
}

fn members_sql() -> String {
    format!(
        "SELECT m.batch_id, m.role, m.status, we.experiment_arms, p.payload_json
           FROM pr_review_batches b
           CROSS JOIN pr_review_batch_members m ON m.batch_id = b.id
           LEFT JOIN work_executions we ON we.id = m.execution_id
           LEFT JOIN worker_proposals p ON p.id = m.report_proposal_id
          WHERE {IN_WINDOW}
          ORDER BY m.batch_id, m.role, m.attempt"
    )
}

fn parse_stored<T: std::str::FromStr<Err = String>>(text: &str) -> Result<T> {
    text.parse().map_err(anyhow::Error::msg)
}

pub(crate) fn review_yield_batches_in(
    conn: &Connection,
    since_epoch_s: i64,
    until_epoch_s: i64,
) -> Result<Vec<YieldBatch>> {
    let mut batches: Vec<YieldBatch> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    let mut statement = conn.prepare(&batches_sql())?;
    let mut rows = statement.query(params![since_epoch_s, until_epoch_s])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let phase: ReviewBatchPhase = parse_stored(&row.get::<_, String>(1)?)?;
        let classification: Option<ReviewClassification> = serde_json::from_str(&row.get::<_, String>(2)?).ok();
        let prior_verdicts: i64 = row.get(3)?;
        let gate_outcome: Option<String> = row.get(4)?;
        let warranted: Option<i64> = row.get(5)?;
        let remediation_task: Option<String> = row.get(6)?;
        let task_kind: Option<String> = row.get(7)?;
        let task_status: Option<String> = row.get(8)?;
        let task_pr_url: Option<String> = row.get(9)?;
        let evidence_urls: String = row.get(10)?;
        let evidence_urls: Vec<String> = serde_json::from_str(&evidence_urls)?;
        let reviewed_pr_url: String = row.get(12)?;
        let single_reviewer: bool = row.get(13)?;
        let remediation_pr = if task_kind.as_deref() == Some(TaskKind::Revision.as_str()) {
            Some(reviewed_pr_url.as_str())
        } else {
            task_pr_url.as_deref()
        };
        let merged = remediation_pr
            .and_then(boss_github::pr_url::canonical_pr_url)
            .is_some_and(|url| evidence_urls.contains(&url));
        let heads_changed: bool = row.get(11)?;

        let remediation = remediation_task.as_ref().and(task_kind.as_deref()).map(|kind| {
            let revision = kind == TaskKind::Revision.as_str();
            YieldRemediation {
                kind: if revision {
                    RemediationKind::Revision
                } else {
                    RemediationKind::FollowUp
                },
                open: task_status
                    .as_deref()
                    .and_then(|status| status.parse::<TaskStatus>().ok())
                    .is_none_or(|status| !status.is_terminal()),
                changed_code: if revision {
                    heads_changed
                } else {
                    task_pr_url.as_deref().is_some_and(|url| !url.is_empty())
                },
                merged,
            }
        });
        let verdict = gate_outcome.map(|gate_outcome| YieldVerdict {
            gate_outcome,
            engine_revision_warranted: warranted.unwrap_or(0) != 0,
            remediation,
        });
        positions.insert(id.clone(), batches.len());
        batches.push(
            YieldBatch::builder()
                .id(id)
                .phase(phase)
                .round(u32::try_from(prior_verdicts).unwrap_or(0).saturating_add(1))
                .maybe_classification(classification)
                .maybe_verdict(verdict)
                .single_reviewer(single_reviewer)
                .build(),
        );
    }
    drop(rows);
    drop(statement);

    let mut statement = conn.prepare(&members_sql())?;
    let mut rows = statement.query(params![since_epoch_s, until_epoch_s])?;
    while let Some(row) = rows.next()? {
        let batch_id: String = row.get(0)?;
        let Some(&position) = positions.get(&batch_id) else {
            continue;
        };
        let role: ReviewBatchMemberRole = parse_stored(&row.get::<_, String>(1)?)?;
        let status: ReviewBatchMemberStatus = parse_stored(&row.get::<_, String>(2)?)?;
        let experiment_arms: Option<String> = row.get(3)?;
        let payload: Option<String> = row.get(4)?;
        // A deciding member's accepted submission is a verdict; a leaf's is a
        // report. Either is unreadable when its payload is missing or does not
        // parse, which the builder counts rather than reading as no findings.
        let findings = match (status, payload.as_deref()) {
            (ReviewBatchMemberStatus::Reported, Some(payload)) => {
                if batches[position].submits_verdict(role) {
                    findings_from_verdict_payload(payload)
                } else {
                    findings_from_report_payload(payload)
                }
            }
            _ => None,
        };
        batches[position].members.push(YieldMember {
            role,
            status,
            experiment_arms,
            findings,
        });
    }
    Ok(batches)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The review batches created in `[since_epoch_s, until_epoch_s)` with
    /// what the yield report reads from them. See the module docs for what is
    /// read and how.
    pub fn review_yield_batches(&self, since_epoch_s: i64, until_epoch_s: i64) -> Result<Vec<YieldBatch>> {
        let conn = self.connect()?;
        review_yield_batches_in(&conn, since_epoch_s, until_epoch_s)
    }

    /// The yield report for `request`: the window's batches read once, then
    /// handed to the pure builder.
    pub fn review_yield_report(
        &self,
        request: &ReviewYieldRequest,
        generated_at_epoch_s: i64,
    ) -> Result<ReviewYieldReport> {
        self.review_yield_report_with_pricing(request, generated_at_epoch_s, None)
    }

    pub fn review_yield_report_with_pricing(
        &self,
        request: &ReviewYieldRequest,
        generated_at_epoch_s: i64,
        pricer: Option<&dyn boss_usage_report::UsdEstimator>,
    ) -> Result<ReviewYieldReport> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
        let batches = review_yield_batches_in(&tx, request.since_epoch_s, request.until_epoch_s)?;
        let attribution_enabled = crate::cost_report_db::attribution::enabled(&tx)?;
        let mut runs = if attribution_enabled {
            crate::cost_report_db::attribution::review_runs(&tx, &batches)?
        } else {
            HashMap::new()
        };
        tx.commit()?;
        drop(conn);
        let mut resolved = HashMap::new();
        crate::cost_report_db::fill_resolved_drivers_with_cache(
            self,
            runs.values_mut()
                .flatten()
                .map(|r| (r.execution_id.as_str(), &mut r.driver)),
            &mut resolved,
        );
        let mut report = boss_pr_review::build_review_yield_report(request, generated_at_epoch_s, &batches);
        if attribution_enabled {
            crate::cost_report_db::attribution::add_review_measurements(&mut report, &batches, &runs, pricer);
        } else {
            report
                .notes
                .push("Review cost attribution is disabled by cost_review_attribution.".to_owned());
        }
        report.scope_decisions = Some(self.review_scope_stats(&ReviewScopeStatsFilter {
            product: None,
            since_epoch_s: Some(request.since_epoch_s),
            // The administrative report uses an inclusive end; usage uses an exclusive end.
            until_epoch_s: Some(request.until_epoch_s.saturating_sub(1)),
        })?);
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use boss_pr_review::{PrReviewMetadata, classify_pr_review_metadata};

    use super::*;
    use crate::test_support::{create_test_chore_manual, create_test_product, open_db};

    const REPORT: &str = r#"{"batch_id":"b","target_sha":"s","report":{"findings":[
        {"severity":"high","category":"correctness"},{"severity":"low","category":"readability"}]}}"#;
    const VERDICT: &str = r#"{"batch_id":"b","verdict":{"findings":[
        {"severity":"low","category":"regression","sources":["claude-2"]}]}}"#;

    fn classification(additions: i64) -> String {
        serde_json::to_string(&classify_pr_review_metadata(&PrReviewMetadata {
            additions: Some(additions),
            changed_files: Some(vec!["src/lib.rs".to_owned()]),
            deletions: Some(0),
        }))
        .unwrap()
    }

    struct Fixture {
        db: WorkDb,
        _dir: tempfile::TempDir,
        root: String,
    }

    impl Fixture {
        fn new() -> Self {
            let (dir, db) = open_db();
            let product = create_test_product(&db);
            let root = create_test_chore_manual(&db, product.id, "reviewed").id;
            Self { db, _dir: dir, root }
        }

        fn sql(&self, sql: &str, params: impl rusqlite::Params) {
            self.db.connect().unwrap().execute(sql, params).unwrap();
        }

        fn execution(&self, id: &str, work_item: &str, arms: Option<&str>) {
            self.sql(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, experiment_arms)
                 VALUES (?1, ?2, 'pr_review', 'completed', 'u', '1', ?3)",
                params![id, work_item, arms],
            );
        }

        fn proposal(&self, id: &str, execution: &str, kind: &str, payload: &str) {
            self.sql(
                "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json,
                                               idempotency_key, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?1, 'applied', '1')",
                params![id, execution, self.root, kind, payload],
            );
        }

        fn single_reviewer(&self, batch: &str) {
            self.sql(
                "UPDATE pr_review_batches SET single_reviewer = 1 WHERE id = ?1",
                [batch],
            );
        }

        fn batch(&self, id: &str, phase: &str, created_at: i64, classification: &str) {
            self.sql(
                "INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase,
                                                pr_number, pr_url, status, target_sha, updated_at)
                 VALUES (?1, ?2, 'base', ?3, ?4, ?5, 7, 'https://github.com/o/r/pull/7', 'completed', ?1, ?4)",
                params![id, self.root, classification, created_at.to_string(), phase],
            );
        }

        fn member(
            &self,
            id: &str,
            batch: &str,
            role: &str,
            status: &str,
            execution: Option<&str>,
            proposal: Option<&str>,
        ) {
            self.sql(
                "INSERT INTO pr_review_batch_members (id, batch_id, attempt, created_at, provider_effort,
                        requested_driver, resolved_model, role, status, updated_at, execution_id, report_proposal_id)
                 VALUES (?1, ?2, 1, '1', 'high', 'claude', 'm', ?3, ?4, '1', ?5, ?6)",
                params![id, batch, role, status, execution, proposal],
            );
        }

        fn verdict(
            &self,
            id: &str,
            execution: &str,
            batch: &str,
            outcome: &str,
            warranted: bool,
            remediation: Option<&str>,
        ) {
            self.sql(
                "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, findings_count, revision_warranted,
                                                 gate_outcome, revision_task_id, created_at, batch_id)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, '1', ?7)",
                params![
                    id,
                    execution,
                    self.root,
                    i64::from(warranted),
                    outcome,
                    remediation,
                    batch
                ],
            );
        }

        fn task(&self, id: &str, kind: &str, status: &str, pr_url: Option<&str>) {
            self.sql(
                "INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at, pr_url, parent_task_id)
                 SELECT ?1, product_id, ?2, ?1, ?3, '1', '1', ?4, CASE WHEN ?2 = 'revision' THEN ?5 END
                   FROM tasks WHERE id = ?5",
                params![id, kind, status, pr_url, self.root],
            );
        }

        fn batches(&self, since: i64, until: i64) -> Vec<YieldBatch> {
            self.db.review_yield_batches(since, until).unwrap()
        }
    }

    fn measured(f: &Fixture, execution: &str, tokens: Option<i64>) {
        f.sql(
            "UPDATE work_executions SET driver='claude', model='claude-sonnet-4-5' WHERE id=?1",
            [execution],
        );
        let run =
            f.db.create_run(
                boss_protocol::CreateRunInput::builder()
                    .execution_id(execution)
                    .agent_id("worker")
                    .status("completed")
                    .build(),
            )
            .unwrap();
        f.sql(
            "UPDATE work_runs SET created_at='9000', model='claude-sonnet-4-5', input_tokens=?2,
            output_tokens=CASE WHEN ?2 IS NULL THEN NULL ELSE 0 END,
            cache_creation_tokens=CASE WHEN ?2 IS NULL THEN NULL ELSE 0 END,
            cache_read_tokens=CASE WHEN ?2 IS NULL THEN NULL ELSE 0 END WHERE id=?1",
            params![run.id, tokens],
        );
    }

    #[test]
    fn review_cost_assigns_retries_and_minted_revisions_once_to_their_producing_round() {
        use boss_protocol::ReviewYieldPhase::*;
        let f = Fixture::new();
        for (i, phase) in [(1, "pre_merge"), (2, "pre_merge"), (3, "pre_merge"), (4, "post_merge")] {
            let batch = format!("batch-{i}");
            let review = format!("review-{i}");
            let revision = format!("revision-{i}");
            let fix = format!("fix-{i}");
            f.batch(&batch, phase, i * 100, &classification(10));
            f.execution(&review, &f.root, None);
            f.member(
                &format!("member-{i}"),
                &batch,
                "supervisor",
                "reported",
                Some(&review),
                None,
            );
            f.task(&revision, "revision", "done", None);
            f.execution(&fix, &revision, None);
            f.sql(
                "UPDATE work_executions SET kind='revision_implementation' WHERE id=?1",
                [&fix],
            );
            f.verdict(
                &format!("verdict-{i}"),
                &review,
                &batch,
                "completed_with_findings",
                true,
                Some(&revision),
            );
            measured(&f, &review, Some(i * 10));
            measured(&f, &fix, Some(i * 100));
        }
        // A second run of round one's implementation is charged there, not
        // to the later review that happens to be current at retry time.
        measured(&f, "fix-1", Some(1));
        measured(&f, "review-2", None);
        // Reviewing a revision belongs to the new batch, not its producer.
        f.sql(
            "UPDATE work_executions SET work_item_id='revision-1' WHERE id='review-2'",
            [],
        );
        // A duplicate link cannot multiply the original remediation's spend.
        f.batch("duplicate", "pre_merge", 500, &classification(10));
        f.verdict(
            "duplicate-verdict",
            "review-3",
            "duplicate",
            "dropped_duplicate_head",
            true,
            Some("revision-1"),
        );
        // Unrelated CI work on that task is not a review-finding implementation.
        f.execution("ci", "revision-1", None);
        f.sql("UPDATE work_executions SET kind='ci_remediation' WHERE id='ci'", []);
        measured(&f, "ci", Some(999));
        let request = ReviewYieldRequest {
            since_epoch_s: 0,
            until_epoch_s: 600,
            experiment: None,
        };
        let pricer = |_: &str, tokens: boss_usage_report::PricedTokens| Some(tokens.input as f64);
        let report =
            f.db.review_yield_report_with_pricing(&request, 10000, Some(&pricer))
                .unwrap();
        for (phase, expected) in [
            (PreMergeRound1, 111),
            (PreMergeRound2, 220),
            (PreMergeRound3Plus, 330),
            (PostMerge, 440),
        ] {
            let row = report.arms[0].phases.iter().find(|p| p.phase == phase).unwrap();
            assert_eq!(row.measurement.as_ref().unwrap().total_tokens, expected);
            assert_eq!(row.measurement.as_ref().unwrap().estimated_usd, Some(expected as f64));
        }
        assert_eq!(
            report.arms[0].phases[1].measurement.as_ref().unwrap().runs_unmeasured,
            1
        );
        let window = f.db.usage_records_for_window(9000, 9001).unwrap();
        let find = |id: &str| {
            &window
                .runs
                .iter()
                .find(|r| r.execution_id == id)
                .unwrap()
                .cost_attribution
        };
        assert_eq!(find("fix-1").review_round, Some(PreMergeRound1));
        assert_eq!(find("review-2").review_round, Some(PreMergeRound2));
        assert_eq!(find("fix-4").review_round, Some(PostMerge));
        assert_eq!(find("fix-1").review_batch_outcome.as_deref(), Some("passed_gate"));
        assert_eq!(find("ci").review_round, None);
        let later =
            f.db.review_yield_report(
                &ReviewYieldRequest {
                    since_epoch_s: 200,
                    ..request
                },
                10000,
            )
            .unwrap();
        assert_eq!(later.arms[0].phases[0].measurement.as_ref().unwrap().runs_total, 0);
        assert_eq!(later.arms[0].phases[2].measurement.as_ref().unwrap().total_tokens, 330);
    }

    #[test]
    fn disabling_cost_attribution_keeps_usage_and_yield_counts_without_inventing_zero_cost() {
        let f = Fixture::new();
        f.batch("batch", "pre_merge", 100, &classification(10));
        f.execution("review", &f.root, None);
        f.member("member", "batch", "supervisor", "reported", Some("review"), None);
        measured(&f, "review", Some(12));
        f.db.set_cost_review_attribution_enabled(false).unwrap();
        let report =
            f.db.review_yield_report(
                &ReviewYieldRequest {
                    since_epoch_s: 0,
                    until_epoch_s: 200,
                    experiment: None,
                },
                10000,
            )
            .unwrap();
        assert_eq!(report.arms[0].batches, 1);
        assert!(report.arms[0].phases.iter().all(|p| p.measurement.is_none()));
        let rows = f.db.usage_records_for_window(9000, 9001).unwrap();
        assert_eq!(rows.runs[0].input_tokens, Some(12));
        assert_eq!(rows.runs[0].cost_attribution, Default::default());
        f.db.set_cost_review_attribution_enabled(true).unwrap();
        let rows = f.db.usage_records_for_window(9000, 9001).unwrap();
        assert_eq!(
            rows.runs[0].cost_attribution.review_round,
            Some(boss_protocol::ReviewYieldPhase::PreMergeRound1)
        );
    }

    #[test]
    fn pr_outcomes_follow_the_revision_family_and_recorded_terminal_evidence() {
        let f = Fixture::new();
        f.task("revision", "revision", "done", None);
        f.execution("run", "revision", None);
        measured(&f, "run", Some(10));
        let outcome = || {
            f.db.usage_records_for_window(9000, 9001).unwrap().runs[0]
                .cost_attribution
                .pr_outcome
                .clone()
        };
        assert_eq!(outcome().as_deref(), Some("none"));
        let url = "https://github.com/o/r/pull/7";
        f.sql("UPDATE tasks SET pr_url=?2 WHERE id=?1", params![f.root, url]);
        assert_eq!(outcome().as_deref(), Some("open"));
        let observe = |disposition| {
            f.db.cancel_live_pr_review_guides_on_first_terminal_observation(&f.root, url, disposition, "test")
                .unwrap();
        };
        // An observation recorded before dispositions were stored.
        f.sql("INSERT INTO pr_review_guide_terminal_observations(root_task_id,canonical_pr_url,observed_at) VALUES (?1,?2,'1')", params![f.root,url]);
        assert_eq!(outcome().as_deref(), Some("unknown"));
        observe(PrTerminalDisposition::ClosedUnmerged);
        assert_eq!(outcome().as_deref(), Some("closed_unmerged"));
        observe(PrTerminalDisposition::MergedUnlanded);
        assert_eq!(outcome().as_deref(), Some("merged_unlanded"));
        f.db.clear_pr_review_guide_terminal_observation(&f.root, url).unwrap();
        assert_eq!(outcome().as_deref(), Some("open"));
        f.db.observe_chore_pr_merged(&f.root, url).unwrap();
        assert_eq!(outcome().as_deref(), Some("merged"));
        assert_eq!(
            f.db.cost_records_for_window(9000, 9001).unwrap()[0]
                .pr_outcome
                .as_deref(),
            Some("merged")
        );
    }

    #[test]
    fn a_finished_task_without_pr_evidence_has_an_unknown_outcome() {
        let f = Fixture::new();
        f.execution("run", &f.root, None);
        measured(&f, "run", Some(10));
        f.sql(
            "UPDATE tasks SET pr_url='https://github.com/o/r/pull/7' WHERE id=?1",
            [&f.root],
        );
        for status in ["done", "archived"] {
            f.sql("UPDATE tasks SET status=?2 WHERE id=?1", params![f.root, status]);
            assert_eq!(
                f.db.cost_records_for_window(9000, 9001).unwrap()[0]
                    .pr_outcome
                    .as_deref(),
                Some("unknown"),
                "{status}"
            );
        }
    }

    #[test]
    fn accepted_scope_findings_are_charged_to_the_round_that_held_them() {
        use boss_protocol::ReviewYieldPhase::PreMergeRound1;
        let f = Fixture::new();
        f.batch("batch", "pre_merge", 100, &classification(10));
        f.execution("review", &f.root, None);
        f.member("member", "batch", "supervisor", "reported", Some("review"), None);
        f.verdict("verdict", "review", "batch", "completed_with_findings", false, None);
        f.sql(
            "UPDATE pr_review_verdicts SET proposal_id='wp_1' WHERE id='verdict'",
            [],
        );
        for (task, kind, execution_kind, marker, tokens) in [
            (
                "accepted",
                "revision",
                "revision_implementation",
                "pr_review:scope-accepted:wp_1",
                20,
            ),
            (
                "followup",
                "chore",
                "chore_implementation",
                "pr_review:scope-followup:wp_1",
                300,
            ),
        ] {
            let execution = format!("run-{task}");
            f.task(task, kind, "done", None);
            f.sql("UPDATE tasks SET created_via=?2 WHERE id=?1", params![task, marker]);
            f.execution(&execution, task, None);
            f.sql(
                "UPDATE work_executions SET kind=?2 WHERE id=?1",
                params![execution, execution_kind],
            );
            measured(&f, &execution, Some(tokens));
        }
        let report =
            f.db.review_yield_report(
                &ReviewYieldRequest {
                    since_epoch_s: 0,
                    until_epoch_s: 200,
                    experiment: None,
                },
                10000,
            )
            .unwrap();
        let round = report.arms[0]
            .phases
            .iter()
            .find(|p| p.phase == PreMergeRound1)
            .unwrap();
        assert_eq!(round.measurement.as_ref().unwrap().total_tokens, 320);
        for run in f.db.usage_records_for_window(9000, 9001).unwrap().runs {
            assert_eq!(run.cost_attribution.review_round, Some(PreMergeRound1));
        }
    }

    #[test]
    fn batch_outcomes_follow_the_stored_verdict() {
        let f = Fixture::new();
        f.batch("batch", "pre_merge", 100, &classification(10));
        f.execution("review", &f.root, None);
        f.member("member", "batch", "supervisor", "reported", Some("review"), None);
        measured(&f, "review", Some(10));
        f.verdict("verdict", "review", "batch", "completed_clean", false, None);
        for (findings, gate, expected) in [
            (0, "completed_clean", Some("clean")),
            (2, "completed_with_findings", Some("findings")),
            (0, "gave_up", None),
        ] {
            f.sql(
                "UPDATE pr_review_verdicts SET findings_count=?1, gate_outcome=?2",
                params![findings, gate],
            );
            let rows = f.db.usage_records_for_window(9000, 9001).unwrap();
            assert_eq!(
                rows.runs[0].cost_attribution.review_batch_outcome.as_deref(),
                expected,
                "{gate}"
            );
        }
    }

    #[test]
    fn a_window_reads_its_batches_in_order_with_rounds_counted_past_its_start() {
        let f = Fixture::new();
        f.execution("exec_sup", &f.root, None);
        for (id, at, outcome) in [
            ("b1", 1_000, "completed_with_findings"),
            ("b2", 2_000, "stale_head"),
            ("b3", 3_000, "completed_clean"),
        ] {
            f.batch(id, "pre_merge", at, &classification(10));
            f.verdict(&format!("v_{id}"), "exec_sup", id, outcome, false, None);
        }
        f.batch("b_out", "pre_merge", 9_000, &classification(10));

        let all = f.batches(0, 5_000);
        assert_eq!(all.len(), 3, "b_out is past the window");
        // b2's round counts b1; b3's round counts b1 but not the stale-head b2.
        assert_eq!(all.iter().map(|b| b.round).collect::<Vec<_>>(), [1, 2, 2]);

        // The window starts after b1; rounds still count it.
        let later = f.batches(1_500, 5_000);
        assert_eq!(later.iter().map(|b| b.round).collect::<Vec<_>>(), [2, 2]);
        assert_eq!(
            later[0].verdict.as_ref().map(|v| v.gate_outcome.as_str()),
            Some("stale_head")
        );
        assert!(f.batches(5_000, 6_000).is_empty());
        assert_eq!(f.batches(0, 1_000).len(), 0, "the window is half-open at its end");
        assert_eq!(f.batches(1_000, 1_001).len(), 1, "and closed at its start");
    }

    #[test]
    fn members_carry_their_arms_and_the_findings_of_what_they_submitted() {
        let f = Fixture::new();
        f.execution("exec_claude", &f.root, Some(r#"{"exp":"treatment"}"#));
        f.execution("exec_sup", &f.root, Some(r#"{"exp":"treatment"}"#));
        f.execution("exec_codex", &f.root, None);
        f.proposal("p_claude", "exec_claude", "review_report", REPORT);
        f.proposal("p_sup", "exec_sup", "review_verdict", VERDICT);
        f.batch("b1", "pre_merge", 1_000, &classification(10));
        f.member(
            "m_claude",
            "b1",
            "claude_reviewer",
            "reported",
            Some("exec_claude"),
            Some("p_claude"),
        );
        f.member("m_codex", "b1", "codex_reviewer", "failed", Some("exec_codex"), None);
        f.member("m_sup", "b1", "supervisor", "reported", Some("exec_sup"), Some("p_sup"));
        // Reported, but its proposal row is gone: unreadable, not empty.
        f.member("m_grok", "b1", "grok_reviewer", "reported", None, Some("p_missing"));

        let batches = f.batches(0, 2_000);
        let members = &batches[0].members;
        let by_role = |role| members.iter().find(|m| m.role == role).unwrap();

        let claude = by_role(ReviewBatchMemberRole::ClaudeReviewer);
        assert_eq!(claude.experiment_arms.as_deref(), Some(r#"{"exp":"treatment"}"#));
        let found: Vec<_> = claude
            .findings
            .as_ref()
            .unwrap()
            .iter()
            .map(|x| format!("{:?}", x.severity))
            .collect();
        assert_eq!(found, ["High", "Low"], "a leaf's findings come from its report");

        let codex = by_role(ReviewBatchMemberRole::CodexReviewer);
        assert_eq!(
            (codex.status, codex.experiment_arms.as_deref(), codex.findings.is_none()),
            (ReviewBatchMemberStatus::Failed, None, true)
        );

        let supervisor = by_role(ReviewBatchMemberRole::Supervisor);
        assert_eq!(
            supervisor.findings.as_ref().unwrap().len(),
            1,
            "a supervisor's come from its verdict"
        );

        let grok = by_role(ReviewBatchMemberRole::GrokReviewer);
        assert!(grok.findings.is_none() && grok.experiment_arms.is_none());
    }

    /// A single-reviewer batch has no supervisor: the lone Claude reviewer
    /// submits the verdict, which is the batch's deciding member.
    fn single_reviewer_report(verdict: &str) -> ReviewYieldReport {
        let f = Fixture::new();
        f.execution("exec_claude", &f.root, Some(r#"{"exp":"treatment"}"#));
        f.proposal("p_claude", "exec_claude", "review_verdict", verdict);
        f.task("rev", "revision", "done", None);
        f.batch("b1", "pre_merge", 1_000, &classification(10));
        f.single_reviewer("b1");
        f.member(
            "m_claude",
            "b1",
            "claude_reviewer",
            "reported",
            Some("exec_claude"),
            Some("p_claude"),
        );
        f.verdict("v1", "exec_claude", "b1", "completed_with_findings", true, Some("rev"));

        let batches = f.batches(0, 2_000);
        assert!(batches[0].single_reviewer);
        assert_eq!(
            batches[0].members[0].findings.as_ref().map(Vec::len),
            Some(1),
            "the solo reviewer's findings are read from its verdict"
        );
        let request = ReviewYieldRequest {
            since_epoch_s: 0,
            until_epoch_s: 2_000,
            experiment: Some("exp".to_owned()),
        };
        f.db.review_yield_report(&request, 5_000).unwrap()
    }

    #[test]
    fn a_single_reviewer_batch_is_decided_by_its_sole_reviewers_verdict() {
        let report = single_reviewer_report(
            r#"{"batch_id":"b","verdict":{"findings":[
                {"severity":"high","category":"correctness","sources":["claude-1"]}]}}"#,
        );
        assert!(
            report.notes.iter().all(|n| !n.contains("could not be read")),
            "{:?}",
            report.notes
        );
        let arm = &report.arms[0];
        assert_eq!(arm.arm, Some(boss_protocol::ReviewYieldArm::Treatment));
        let round1 = &arm.phases[0];
        let claude = &round1.roles[0];
        assert_eq!((claude.findings, claude.unreadable_reports), (1, 0));
        assert_eq!(
            claude.revisions.minted, 1,
            "remediation is attributed to the deciding reviewer"
        );
        assert_eq!(round1.decisions.revisions.minted, 1);
        assert_eq!(round1.decisions.remediations_without_source_attribution, 0);
        assert_eq!(round1.decisions.passed_on_always_on_category_only, 0);
    }

    #[test]
    fn a_single_reviewer_verdict_passing_only_on_an_always_on_category_is_attributed() {
        let report = single_reviewer_report(
            r#"{"batch_id":"b","verdict":{"findings":[
                {"severity":"low","category":"regression","sources":["claude-1"]}]}}"#,
        );
        assert!(
            report.notes.iter().all(|n| !n.contains("could not be read")),
            "{:?}",
            report.notes
        );
        let round1 = &report.arms[0].phases[0];
        assert_eq!(round1.decisions.passed_on_always_on_category_only, 1);
        assert_eq!(round1.roles[0].passing_on_always_on_category_only, 1);
        assert_eq!(round1.roles[0].revisions.minted, 1);
    }

    #[test]
    fn a_revision_changed_code_when_its_pr_head_moved_and_merged_when_its_parent_pr_did() {
        let f = Fixture::new();
        f.execution("exec_sup", &f.root, None);
        f.task("rev_pushed", "revision", "done", None);
        f.task("rev_noop", "revision", "done", None);
        f.task("rev_open", "revision", "active", None);
        for (id, before, after) in [("x1", "aaa", "bbb"), ("x2", "aaa", "aaa"), ("x3", "aaa", "")] {
            let work_item = match id {
                "x1" => "rev_pushed",
                "x2" => "rev_noop",
                _ => "rev_open",
            };
            f.sql(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, pr_head_before, pr_head_after)
                 VALUES (?1, ?2, 'chore_implementation', 'completed', 'u', '1', ?3, NULLIF(?4, ''))",
                params![id, work_item, before, after],
            );
        }
        f.sql(
            "INSERT INTO pr_merge_evidence (root_task_id, canonical_pr_url, observed_at) VALUES (?1, 'https://github.com/o/r/pull/7', '1')",
            [&f.root],
        );
        f.sql(
            "INSERT INTO pr_merge_evidence (root_task_id, canonical_pr_url, observed_at) VALUES (?1, 'https://github.com/o/r/pull/99', '1')",
            [&f.root],
        );
        for (batch, at, revision) in [
            ("b1", 1_000, "rev_pushed"),
            ("b2", 2_000, "rev_noop"),
            ("b3", 3_000, "rev_open"),
        ] {
            f.batch(batch, "pre_merge", at, &classification(10));
            f.verdict(
                &format!("v_{batch}"),
                "exec_sup",
                batch,
                "completed_with_findings",
                true,
                Some(revision),
            );
        }

        let remediations: Vec<_> = f
            .batches(0, 5_000)
            .into_iter()
            .map(|b| b.verdict.unwrap().remediation.unwrap())
            .collect();
        assert!(remediations.iter().all(|r| r.kind == RemediationKind::Revision));
        // Pushed: head moved. No-op: head unchanged. Open: after-head never recorded.
        assert_eq!(
            remediations.iter().map(|r| r.changed_code).collect::<Vec<_>>(),
            [true, false, false]
        );
        assert_eq!(
            remediations.iter().map(|r| r.open).collect::<Vec<_>>(),
            [false, false, true]
        );
        // Every revision belongs to the one PR, which merged.
        assert!(remediations.iter().all(|r| r.merged));
    }

    #[test]
    fn a_follow_up_changed_code_when_it_opened_a_pr_and_merged_when_that_pr_did() {
        let f = Fixture::new();
        f.execution("exec_post", &f.root, None);
        f.task("fu_merged", "followup", "done", Some("https://github.com/o/r/pull/20"));
        f.task(
            "fu_open_pr",
            "followup",
            "in_review",
            Some("https://github.com/o/r/pull/21"),
        );
        f.task("fu_nothing", "chore", "done", None);
        f.sql(
            "INSERT INTO pr_merge_evidence (root_task_id, canonical_pr_url, observed_at) VALUES ('fu_merged', 'https://github.com/o/r/pull/20', '1')",
            [],
        );
        for (batch, at, followup) in [
            ("b1", 1_000, "fu_merged"),
            ("b2", 2_000, "fu_open_pr"),
            ("b3", 3_000, "fu_nothing"),
        ] {
            f.batch(batch, "post_merge", at, &classification(2_000));
            f.verdict(
                &format!("v_{batch}"),
                "exec_post",
                batch,
                "completed_with_findings",
                true,
                Some(followup),
            );
        }
        // A verdict that minted nothing has no remediation.
        f.batch("b4", "post_merge", 4_000, &classification(2_000));
        f.verdict("v_b4", "exec_post", "b4", "completed_clean", false, None);

        let found = f.batches(0, 9_000);
        let rem = |i: usize| found[i].verdict.as_ref().unwrap().remediation;
        let facts = |r: YieldRemediation| (r.kind, r.open, r.changed_code, r.merged);
        assert_eq!(facts(rem(0).unwrap()), (RemediationKind::FollowUp, false, true, true));
        assert_eq!(facts(rem(1).unwrap()), (RemediationKind::FollowUp, true, true, false));
        assert_eq!(facts(rem(2).unwrap()), (RemediationKind::FollowUp, false, false, false));
        assert!(rem(3).is_none());
        assert!(found.iter().all(|b| b.phase == ReviewBatchPhase::PostMerge));
        assert!(found[3].verdict.as_ref().is_some_and(|v| !v.engine_revision_warranted));
    }

    #[test]
    fn merge_evidence_must_match_the_remediations_canonical_pr() {
        let f = Fixture::new();
        f.execution("exec_sup", &f.root, None);
        f.task("rev", "revision", "done", None);
        f.task("followup", "followup", "done", Some("https://github.com/O/R/pull/21/"));
        f.sql(
            "INSERT INTO pr_merge_evidence (root_task_id, canonical_pr_url, observed_at)
             VALUES (?1, 'https://github.com/o/r/pull/99', '1'),
                    ('followup', 'https://github.com/o/r/pull/20', '1')",
            [&f.root],
        );
        for (id, kind, task) in [
            ("revision_batch", "pre_merge", "rev"),
            ("followup_batch", "post_merge", "followup"),
        ] {
            f.batch(id, kind, 1000, &classification(10));
            f.verdict(id, "exec_sup", id, "completed_with_findings", true, Some(task));
        }
        assert!(
            f.batches(0, 2000)
                .iter()
                .all(|b| !b.verdict.as_ref().unwrap().remediation.unwrap().merged)
        );
        f.sql(
            "INSERT INTO pr_merge_evidence (root_task_id, canonical_pr_url, observed_at)
             VALUES ('followup', 'https://github.com/o/r/pull/21', '1')",
            [],
        );
        let batches = f.batches(0, 2000);
        assert!(
            batches
                .iter()
                .find(|b| b.phase == ReviewBatchPhase::PostMerge)
                .unwrap()
                .verdict
                .as_ref()
                .unwrap()
                .remediation
                .unwrap()
                .merged
        );
    }

    #[test]
    fn an_unreadable_classification_is_kept_as_none_and_a_batch_with_no_verdict_has_none() {
        let f = Fixture::new();
        f.batch("b1", "pre_merge", 1_000, "{ not a classification");
        let batches = f.batches(0, 2_000);
        assert_eq!(batches.len(), 1);
        assert!(batches[0].classification.is_none());
        assert!(batches[0].verdict.is_none());
        assert!(batches[0].members.is_empty());
    }

    #[test]
    fn the_report_is_built_from_what_the_window_stored() {
        let f = Fixture::new();
        f.execution("exec_claude", &f.root, Some(r#"{"exp":"control"}"#));
        f.execution("exec_sup", &f.root, Some(r#"{"exp":"control"}"#));
        f.proposal("p_claude", "exec_claude", "review_report", REPORT);
        f.proposal("p_sup", "exec_sup", "review_verdict", VERDICT);
        f.task("rev", "revision", "done", None);
        f.sql(
            "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, pr_head_before, pr_head_after)
             VALUES ('x_rev', 'rev', 'chore_implementation', 'completed', 'u', '1', 'aaa', 'bbb')",
            [],
        );
        f.sql(
            "INSERT INTO pr_merge_evidence (root_task_id, canonical_pr_url, observed_at) VALUES (?1, 'https://github.com/o/r/pull/7', '1')",
            [&f.root],
        );
        f.batch("b1", "pre_merge", 1_000, &classification(10));
        f.member(
            "m_claude",
            "b1",
            "claude_reviewer",
            "reported",
            Some("exec_claude"),
            Some("p_claude"),
        );
        f.member("m_sup", "b1", "supervisor", "reported", Some("exec_sup"), Some("p_sup"));
        f.verdict("v1", "exec_sup", "b1", "completed_with_findings", true, Some("rev"));

        let request = ReviewYieldRequest {
            since_epoch_s: 0,
            until_epoch_s: 2_000,
            experiment: Some("exp".to_owned()),
        };
        let report = f.db.review_yield_report(&request, 5_000).unwrap();

        assert_eq!(report.generated_at_epoch_s, 5_000);
        assert_eq!(report.arms.len(), 1);
        let arm = &report.arms[0];
        assert_eq!(arm.arm, Some(boss_protocol::ReviewYieldArm::Control));
        let round1 = &arm.phases[0];
        assert_eq!(round1.batches, 1);
        let claude = &round1.roles[0];
        assert_eq!(
            (claude.findings, claude.by_severity.high, claude.by_severity.low),
            (2, 1, 1)
        );
        // The verdict passed only on a low regression, and its revision merged.
        assert_eq!(round1.decisions.passed_on_always_on_category_only, 1);
        assert_eq!(round1.decisions.revisions.changed_code_and_merged, 1);
        assert_eq!(round1.decisions.from_always_on_category_only.merged, 1);
        assert_eq!(claude.revisions.changed_code_and_merged, 1);
        assert_eq!(round1.decisions.remediations_without_source_attribution, 0);
        assert!(report.notes.is_empty(), "{:?}", report.notes);
    }

    /// The window filter cannot use an index (it is on an expression), so the
    /// batches themselves are scanned; everything joined to them must be found
    /// by key, or a long history would be read once per batch.
    #[test]
    fn the_only_table_either_read_scans_is_the_batches_it_filters() {
        let f = Fixture::new();
        let conn = f.db.connect().unwrap();
        for sql in [batches_sql(), members_sql()] {
            let plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(params![0, 1], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            let scans: Vec<_> = plan.iter().filter(|line| line.starts_with("SCAN")).collect();
            assert_eq!(scans.len(), 1, "expected one scan, got:\n{}", plan.join("\n"));
            assert!(
                scans[0].starts_with("SCAN b"),
                "the scan is not of the batches:\n{}",
                plan.join("\n")
            );
            assert!(
                !plan.iter().any(|line| line.contains("BLOOM FILTER")),
                "a bloom filter reads a whole table:\n{}",
                plan.join("\n")
            );
        }
    }
}
