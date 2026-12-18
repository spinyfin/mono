//! Read-only attention health report (`boss report attention`).
//!
//! Returns a list of titled [`AttentionReportSection`]s so later entries can
//! add new measurement sections here without touching the wire contract or
//! frontend decoders.
//!
//! Windowing rule:
//! - When `since_epoch_s` is `Some(since)`:
//!   - Card-question flow counts (`opened`, `answered`, `withdrawn`,
//!     `dismissed`) and owner answer latencies use a **creation cohort**:
//!     they include card questions whose `created_at >= since` (questions
//!     created before `since` are excluded even if answered inside the window,
//!     and questions created inside the window carry their outcome into the
//!     cohort).
//!   - Closed attention-group outcomes, terminal background-reviewer events,
//!     and owner overrides include rows whose closure/event timestamp
//!     (`actioned_at`/`dismissed_at`, `resolved_at`, `updated_at`/`rejected_at`,
//!     falling back to `created_at` where applicable) is `>= since`.
//! - Point-in-time open-backlog measurements (open card questions beyond 3 and
//!   7 days, open attention groups and their age bands, open engine signals
//!   and stale kinds, automation-created tasks not started after 14 days, and
//!   active background-reviewer events) always reflect current state at
//!   `generated_at_epoch_s` regardless of `since_epoch_s`.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use boss_engine_storage_values::attention_lifecycle::{ClearedBy, lifecycle_for};
use boss_protocol::{
    AttentionReport, AttentionReportSection, AttentionReportValue, CREATED_VIA_BG_COORDINATOR,
    CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX, CREATED_VIA_BOOTHBY_PREFIX, CREATED_VIA_DEFERRED_SCOPE_PREFIX,
    CREATED_VIA_ENGINE_AUTO, CREATED_VIA_EXTERNAL_TRACKER_SYNC, CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
    EscalationRefusalReason, EscalationStatus, GatekeeperDisposition, GatekeeperEventState, GatekeeperTriggerKind,
};
use rusqlite::{Connection, TransactionBehavior};

use crate::query_ensure::parse_epoch_opt;
use crate::schema_init::{table_exists, table_has_column};
use crate::{Result, WorkDb};

const DAY_SECS: i64 = 86_400;
const THREE_DAYS_SECS: i64 = 3 * DAY_SECS;
const SEVEN_DAYS_SECS: i64 = 7 * DAY_SECS;
const FOURTEEN_DAYS_SECS: i64 = 14 * DAY_SECS;
const THIRTY_DAYS_SECS: i64 = 30 * DAY_SECS;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Compute the read-only attention health report as of now.
    pub fn attention_report(&self, since_epoch_s: Option<i64>) -> Result<AttentionReport> {
        let now_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
        self.attention_report_at(since_epoch_s, now_epoch_s)
    }

    /// Compute the read-only attention health report at an explicit reference
    /// timestamp `now_epoch_s` (Unix epoch seconds). Used directly by tests.
    pub fn attention_report_at(&self, since_epoch_s: Option<i64>, now_epoch_s: i64) -> Result<AttentionReport> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let sections = vec![
            build_card_questions_section(&tx, since_epoch_s, now_epoch_s)?,
            build_attention_groups_section(&tx, since_epoch_s, now_epoch_s)?,
            build_engine_signals_section(&tx, now_epoch_s)?,
            build_automation_tasks_section(&tx, now_epoch_s)?,
            build_background_reviewer_filter_section(&tx, since_epoch_s)?,
            build_escalations_section(&tx, since_epoch_s)?,
        ];
        Ok(AttentionReport {
            generated_at_epoch_s: now_epoch_s,
            sections,
            since_epoch_s,
        })
    }
}

// ---------------------------------------------------------------------------
// Section 1: Card questions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum QuestionProducer {
    Worker,
    ReviewerRewritten,
    ReviewerRaised,
    FailOpenPassthrough,
    Engine,
    /// Coarser parent bucket when stored columns cannot distinguish worker vs
    /// engine without an explicit producer field. Reported explicitly, never
    /// guessed.
    WorkerOrEngine,
}

impl QuestionProducer {
    const NAMED: &'static [Self] = &[
        Self::Worker,
        Self::ReviewerRewritten,
        Self::ReviewerRaised,
        Self::FailOpenPassthrough,
        Self::Engine,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::ReviewerRewritten => "reviewer_rewritten",
            Self::ReviewerRaised => "reviewer_raised",
            Self::FailOpenPassthrough => "fail_open_passthrough",
            Self::Engine => "engine",
            Self::WorkerOrEngine => "worker_or_engine",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Worker => "Worker",
            Self::ReviewerRewritten => "Reviewer-rewritten",
            Self::ReviewerRaised => "Reviewer-raised",
            Self::FailOpenPassthrough => "Fail-open passthrough",
            Self::Engine => "Engine",
            Self::WorkerOrEngine => "Worker or engine (unsplit)",
        }
    }

    fn group_heading(self) -> String {
        format!("Producer: {}", self.label())
    }

    fn note(self) -> Option<&'static str> {
        match self {
            Self::WorkerOrEngine => {
                Some("Coarser parent bucket: stored columns lack an explicit producer field to split worker vs engine")
            }
            _ => None,
        }
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct CardQuestionRow {
    status: String,
    execution_id: Option<String>,
    proposal_id: Option<String>,
    answered_by: Option<String>,
    answered_at: Option<i64>,
    withdrawn_reason: Option<String>,
    has_dismissal_json: bool,
    created_at: Option<i64>,
    conflict_resolution_id: Option<String>,
    gatekeeper_event_id: Option<String>,
    gatekeeper_disposition: Option<GatekeeperDisposition>,
    question_kind: String,
    has_worker_proposal: bool,
    is_deferred_scope_gate: bool,
    is_finding_confirmation: bool,
    is_finding_explanation: bool,
}

impl CardQuestionRow {
    fn is_dismissed(&self) -> bool {
        self.has_dismissal_json || self.withdrawn_reason.as_deref() == Some("dismissed")
    }

    fn is_dependency_edge_answered(&self) -> bool {
        self.answered_by.as_deref() == Some(crate::prerequisite_edge_resolution::ANSWERED_BY_DEPENDENCY_EDGE)
    }

    fn is_explicit_engine(&self) -> bool {
        self.proposal_id.as_deref().is_some_and(|id| id.starts_with("ladder:"))
            || self.conflict_resolution_id.is_some()
            || self.is_deferred_scope_gate
            || self.is_finding_confirmation
            || self.is_finding_explanation
            || (self.question_kind == "worker" && self.execution_id.is_none() && self.proposal_id.is_none())
    }
}

/// Derive a card question's producer strictly from stored data (gatekeeper
/// event disposition, `question_kind`, and structural links). Returns `None`
/// for rows that never opened on an owner card (held in `pending_gatekeeper`,
/// settled autonomously by the background reviewer before reaching a card, or
/// pre-answered immediately by an existing dependency edge with
/// `answered_at == created_at`).
fn classify_question_producer(row: &CardQuestionRow) -> Option<QuestionProducer> {
    if row.status == "pending_gatekeeper" {
        return None;
    }

    if row.gatekeeper_event_id.is_some() {
        return match row.gatekeeper_disposition {
            Some(GatekeeperDisposition::Forwarded) => Some(QuestionProducer::ReviewerRewritten),
            Some(GatekeeperDisposition::RaisedCard) => Some(QuestionProducer::ReviewerRaised),
            Some(disp) if disp.is_passthrough() => Some(QuestionProducer::FailOpenPassthrough),
            _ if row.question_kind == "candidate_review" || row.execution_id.is_none() => {
                Some(QuestionProducer::ReviewerRaised)
            }
            // Worker question intercepted and settled/superseded by the
            // background reviewer before opening on a card; counted under the
            // Background reviewer filter section instead.
            _ => None,
        };
    }

    if row.answered_by.as_deref() == Some(crate::gatekeeper_guard::ACTOR) {
        return None;
    }

    if row.is_dependency_edge_answered() && row.answered_at.is_some() && row.answered_at == row.created_at {
        return None;
    }

    if row.question_kind == "candidate_review" {
        return Some(QuestionProducer::ReviewerRaised);
    }
    if row.question_kind == "origin_gap" {
        return Some(QuestionProducer::Worker);
    }
    if row.is_explicit_engine() {
        return Some(QuestionProducer::Engine);
    }
    if row.question_kind == "worker" && row.has_worker_proposal {
        return Some(QuestionProducer::Worker);
    }

    // Stored columns do not carry an explicit producer field and no
    // unambiguous structural link exists: report in the coarser parent bucket
    // rather than guessing between worker and engine.
    Some(QuestionProducer::WorkerOrEngine)
}

#[derive(Default)]
struct CardQuestionOutcomes {
    opened: u64,
    answered: u64,
    withdrawn: u64,
    dismissed: u64,
}

#[derive(Default)]
struct CardQuestionOpenBacklog {
    now: u64,
    over_3d: u64,
    over_7d: u64,
}

#[derive(Default)]
struct CardQuestionStats {
    outcomes: CardQuestionOutcomes,
    answer_latencies_secs: Vec<i64>,
    open: CardQuestionOpenBacklog,
}

impl CardQuestionStats {
    fn record(&mut self, row: &CardQuestionRow, since_epoch_s: Option<i64>, now_epoch_s: i64) {
        let in_window = match (since_epoch_s, row.created_at) {
            (None, _) => true,
            (Some(since), Some(created)) => created >= since,
            (Some(_), None) => false,
        };

        if in_window {
            self.outcomes.opened += 1;
            if row.is_dismissed() {
                self.outcomes.dismissed += 1;
            } else if row.status == "answered" {
                // Open link questions auto-closed when a matching dependency
                // edge appeared were not answered by the owner: keep them out
                // of owner-answered counts and answer-latency quantiles.
                if !row.is_dependency_edge_answered() {
                    self.outcomes.answered += 1;
                    if let (Some(created), Some(answered)) = (row.created_at, row.answered_at)
                        && answered >= created
                    {
                        self.answer_latencies_secs.push(answered - created);
                    }
                }
            } else if row.status == "withdrawn" {
                self.outcomes.withdrawn += 1;
            }
        }

        if row.status == "open" && !row.is_dismissed() {
            self.open.now += 1;
            if let Some(created) = row.created_at {
                let age = now_epoch_s.saturating_sub(created);
                if age >= THREE_DAYS_SECS {
                    self.open.over_3d += 1;
                }
                if age >= SEVEN_DAYS_SECS {
                    self.open.over_7d += 1;
                }
            }
        }
    }

    fn quantiles(&mut self) -> (Option<i64>, Option<i64>) {
        if self.answer_latencies_secs.is_empty() {
            return (None, None);
        }
        self.answer_latencies_secs.sort_unstable();
        let n = self.answer_latencies_secs.len();
        let median = if n % 2 == 1 {
            self.answer_latencies_secs[n / 2]
        } else {
            let lo = self.answer_latencies_secs[n / 2 - 1];
            let hi = self.answer_latencies_secs[n / 2];
            lo + (hi - lo) / 2
        };
        let p90_rank = (n * 90).div_ceil(100);
        let p90 = self.answer_latencies_secs[p90_rank.saturating_sub(1)];
        (Some(median), Some(p90))
    }

    fn push_values(
        &mut self,
        values: &mut Vec<AttentionReportValue>,
        prefix: &str,
        group: Option<&str>,
        note: Option<&str>,
    ) {
        let (median, p90) = self.quantiles();
        let mut add = |suffix: &str, mut item: AttentionReportValue, attach_note: bool| {
            item.key = if prefix.is_empty() {
                suffix.to_owned()
            } else {
                format!("{prefix}.{suffix}")
            };
            if let Some(g) = group {
                item = item.with_group(g);
            }
            if attach_note && let Some(n) = note {
                item = item.with_note(n);
            }
            values.push(item);
        };

        add(
            "opened",
            AttentionReportValue::count("", "Opened", self.outcomes.opened),
            true,
        );
        add(
            "answered",
            AttentionReportValue::count("", "Answered", self.outcomes.answered),
            false,
        );
        add(
            "withdrawn",
            AttentionReportValue::count("", "Withdrawn", self.outcomes.withdrawn),
            false,
        );
        add(
            "dismissed",
            AttentionReportValue::count("", "Dismissed", self.outcomes.dismissed),
            false,
        );
        add(
            "median_time_to_answer_secs",
            AttentionReportValue::duration_secs("", "Median time to answer", median),
            false,
        );
        add(
            "p90_time_to_answer_secs",
            AttentionReportValue::duration_secs("", "90th-percentile time to answer", p90),
            false,
        );
        add(
            "open_now",
            AttentionReportValue::count("", "Open now", self.open.now),
            false,
        );
        add(
            "open_over_3d",
            AttentionReportValue::count("", "Open beyond 3 days", self.open.over_3d),
            false,
        );
        add(
            "open_over_7d",
            AttentionReportValue::count("", "Open beyond 7 days", self.open.over_7d),
            false,
        );
    }
}

fn build_card_questions_section(
    conn: &Connection,
    since_epoch_s: Option<i64>,
    now_epoch_s: i64,
) -> Result<AttentionReportSection> {
    let mut totals = CardQuestionStats::default();
    let mut by_producer: BTreeMap<QuestionProducer, CardQuestionStats> = BTreeMap::new();

    if table_exists(conn, "operator_questions")? {
        let has_gk_events = table_exists(conn, "gatekeeper_events")?;
        let has_gk_col = table_has_column(conn, "operator_questions", "gatekeeper_event_id")?;
        let has_kind_col = table_has_column(conn, "operator_questions", "question_kind")?;
        let has_dismissal_col = table_has_column(conn, "operator_questions", "dismissal_json")?;
        let has_conflict_col = table_has_column(conn, "operator_questions", "conflict_resolution_id")?;
        let has_proposals = table_exists(conn, "worker_proposals")?;
        let has_deferred_gate = table_exists(conn, "deferred_scope_owner_decisions")?;
        let has_finding_disp = table_exists(conn, "pr_review_finding_dispositions")?;
        let has_finding_expl = table_exists(conn, "finding_decision_explanations")?;

        let gk_event_expr = if has_gk_col { "oq.gatekeeper_event_id" } else { "NULL" };
        let gk_join = if has_gk_col && has_gk_events {
            "LEFT JOIN gatekeeper_events ge ON ge.id = oq.gatekeeper_event_id"
        } else {
            ""
        };
        let gk_disp_expr = if has_gk_col && has_gk_events {
            "ge.disposition"
        } else {
            "NULL"
        };
        let kind_expr = if has_kind_col {
            "COALESCE(oq.question_kind, 'worker')"
        } else {
            "'worker'"
        };
        let dismissal_expr = if has_dismissal_col {
            "oq.dismissal_json IS NOT NULL"
        } else {
            "0"
        };
        let conflict_expr = if has_conflict_col {
            "oq.conflict_resolution_id"
        } else {
            "NULL"
        };
        let proposal_exists_expr = if has_proposals {
            "EXISTS(SELECT 1 FROM worker_proposals wp WHERE wp.id = oq.proposal_id)"
        } else {
            "0"
        };
        let deferred_gate_expr = if has_deferred_gate {
            "EXISTS(SELECT 1 FROM deferred_scope_owner_decisions d WHERE d.question_id = oq.id)"
        } else {
            "0"
        };
        let finding_disp_expr = if has_finding_disp {
            "EXISTS(SELECT 1 FROM pr_review_finding_dispositions fd WHERE fd.confirmation_question_id = oq.id)"
        } else {
            "0"
        };
        let finding_expl_expr = if has_finding_expl {
            "EXISTS(SELECT 1 FROM finding_decision_explanations fe WHERE fe.question_id = oq.id)"
        } else {
            "0"
        };

        let sql = format!(
            "SELECT oq.status,
                    oq.execution_id,
                    oq.proposal_id,
                    oq.answered_by,
                    oq.answered_at,
                    oq.withdrawn_reason,
                    {dismissal_expr},
                    oq.created_at,
                    {conflict_expr},
                    {gk_event_expr},
                    {gk_disp_expr},
                    {kind_expr},
                    {proposal_exists_expr},
                    {deferred_gate_expr},
                    {finding_disp_expr},
                    {finding_expl_expr}
             FROM operator_questions oq
             {gk_join}"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            let answered_at_raw: Option<String> = row.get(4)?;
            let created_at_raw: Option<String> = row.get(7)?;
            let disp_raw: Option<String> = row.get(10)?;
            let gatekeeper_disposition = disp_raw
                .as_deref()
                .and_then(|s| GatekeeperDisposition::from_str(s).ok());
            Ok(CardQuestionRow::builder()
                .status(row.get::<_, String>(0)?)
                .maybe_execution_id(row.get::<_, Option<String>>(1)?)
                .maybe_proposal_id(row.get::<_, Option<String>>(2)?)
                .maybe_answered_by(row.get::<_, Option<String>>(3)?)
                .maybe_answered_at(parse_epoch_opt(answered_at_raw.as_deref()))
                .maybe_withdrawn_reason(row.get::<_, Option<String>>(5)?)
                .has_dismissal_json(row.get::<_, i64>(6)? != 0)
                .maybe_created_at(parse_epoch_opt(created_at_raw.as_deref()))
                .maybe_conflict_resolution_id(row.get::<_, Option<String>>(8)?)
                .maybe_gatekeeper_event_id(row.get::<_, Option<String>>(9)?)
                .maybe_gatekeeper_disposition(gatekeeper_disposition)
                .question_kind(row.get::<_, String>(11)?)
                .has_worker_proposal(row.get::<_, i64>(12)? != 0)
                .is_deferred_scope_gate(row.get::<_, i64>(13)? != 0)
                .is_finding_confirmation(row.get::<_, i64>(14)? != 0)
                .is_finding_explanation(row.get::<_, i64>(15)? != 0)
                .build())
        })?;

        for row in rows {
            let row = row?;
            let Some(producer) = classify_question_producer(&row) else {
                continue;
            };
            totals.record(&row, since_epoch_s, now_epoch_s);
            by_producer
                .entry(producer)
                .or_default()
                .record(&row, since_epoch_s, now_epoch_s);
        }
    }

    let mut values = Vec::new();
    totals.push_values(&mut values, "", None, None);

    for &producer in QuestionProducer::NAMED {
        let mut stats = by_producer.remove(&producer).unwrap_or_default();
        let group = producer.group_heading();
        stats.push_values(
            &mut values,
            &format!("by_producer.{}", producer.key()),
            Some(&group),
            producer.note(),
        );
    }

    if let Some(mut unsplit) = by_producer.remove(&QuestionProducer::WorkerOrEngine)
        && (unsplit.outcomes.opened > 0 || unsplit.open.now > 0)
    {
        let group = QuestionProducer::WorkerOrEngine.group_heading();
        unsplit.push_values(
            &mut values,
            &format!("by_producer.{}", QuestionProducer::WorkerOrEngine.key()),
            Some(&group),
            QuestionProducer::WorkerOrEngine.note(),
        );
    }

    Ok(AttentionReportSection {
        id: "card_questions".into(),
        title: "Card questions".into(),
        values,
        description: Some(
            "Owner-facing card questions: windowed outcomes and owner time-to-answer, \
             current open backlog, and breakdown by derived producer."
                .into(),
        ),
    })
}

// ---------------------------------------------------------------------------
// Section 2: Attention groups
// ---------------------------------------------------------------------------

fn build_attention_groups_section(
    conn: &Connection,
    since_epoch_s: Option<i64>,
    now_epoch_s: i64,
) -> Result<AttentionReportSection> {
    let mut open_total: u64 = 0;
    let mut open_by_kind_source: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut age_under_3d: u64 = 0;
    let mut age_3d_to_7d: u64 = 0;
    let mut age_7d_to_30d: u64 = 0;
    let mut age_over_30d: u64 = 0;
    let mut oldest_open_age: Option<i64> = None;

    let mut closed_actioned: u64 = 0;
    let mut closed_dismissed: u64 = 0;

    if table_exists(conn, "attention_groups")? {
        let mut stmt = conn.prepare(
            "SELECT kind, source_kind, state, created_at, actioned_at, dismissed_at
             FROM attention_groups",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?;

        for row in rows {
            let (kind, source_kind, state, created_raw, actioned_raw, dismissed_raw) = row?;
            let created_at = parse_epoch_opt(created_raw.as_deref());
            match state.as_str() {
                "actioned" | "dismissed" => {
                    let closed_at = if state == "actioned" {
                        parse_epoch_opt(actioned_raw.as_deref()).or(created_at)
                    } else {
                        parse_epoch_opt(dismissed_raw.as_deref()).or(created_at)
                    };
                    let in_window = match (since_epoch_s, closed_at) {
                        (None, _) => true,
                        (Some(since), Some(ts)) => ts >= since,
                        (Some(_), None) => false,
                    };
                    if in_window {
                        if state == "actioned" {
                            closed_actioned += 1;
                        } else {
                            closed_dismissed += 1;
                        }
                    }
                }
                _ => {
                    // `open` and `partially_answered` are open groups.
                    open_total += 1;
                    *open_by_kind_source.entry((kind, source_kind)).or_insert(0) += 1;
                    if let Some(created) = created_at {
                        let age = now_epoch_s.saturating_sub(created);
                        oldest_open_age = Some(oldest_open_age.map_or(age, |prev| prev.max(age)));
                        if age < THREE_DAYS_SECS {
                            age_under_3d += 1;
                        } else if age < SEVEN_DAYS_SECS {
                            age_3d_to_7d += 1;
                        } else if age < THIRTY_DAYS_SECS {
                            age_7d_to_30d += 1;
                        } else {
                            age_over_30d += 1;
                        }
                    }
                }
            }
        }
    }

    let closed_total = closed_actioned + closed_dismissed;
    let mut values = vec![
        AttentionReportValue::count("open_total", "Open groups", open_total),
        AttentionReportValue::duration_secs("oldest_open_age_secs", "Oldest open group age", oldest_open_age),
        AttentionReportValue::count("age_under_3d", "< 3 days", age_under_3d).with_group("Open age bands"),
        AttentionReportValue::count("age_3d_to_7d", "3 to 7 days", age_3d_to_7d).with_group("Open age bands"),
        AttentionReportValue::count("age_7d_to_30d", "7 to 30 days", age_7d_to_30d).with_group("Open age bands"),
        AttentionReportValue::count("age_over_30d", "> 30 days", age_over_30d).with_group("Open age bands"),
    ];

    for ((kind, source_kind), count) in open_by_kind_source {
        values.push(
            AttentionReportValue::count(
                format!("open_by_kind_source.{kind}.{source_kind}"),
                format!("{kind} / {source_kind}"),
                count,
            )
            .with_group("Open by kind and source"),
        );
    }

    values
        .push(AttentionReportValue::count("closed_total", "Closed groups", closed_total).with_group("Closed outcomes"));
    values.push(
        AttentionReportValue::count("closed_actioned", "Acted on", closed_actioned).with_group("Closed outcomes"),
    );
    values.push(
        AttentionReportValue::count("closed_dismissed", "Dismissed", closed_dismissed).with_group("Closed outcomes"),
    );
    values.push(
        AttentionReportValue::share(
            "acted_on_share",
            "Acted-on share of closed groups",
            closed_actioned,
            closed_total,
        )
        .with_group("Closed outcomes"),
    );

    Ok(AttentionReportSection {
        id: "attention_groups".into(),
        title: "Attention groups".into(),
        values,
        description: Some(
            "Current open attention groups by kind/source and age band, plus acted-on share of closed groups.".into(),
        ),
    })
}

// ---------------------------------------------------------------------------
// Section 3: Engine signals
// ---------------------------------------------------------------------------

fn cleared_by_label(kind: &str) -> String {
    match lifecycle_for(kind) {
        None => "unregistered (no clearing owner)".to_owned(),
        Some(entry) => match &entry.cleared_by {
            ClearedBy::WorkResumed => "work_resumed".to_owned(),
            ClearedBy::ExecutionKindCompleted(exec_kind) => {
                format!("execution_kind_completed({})", exec_kind.as_str())
            }
            ClearedBy::OwningExecutionTerminal => "owning_execution_terminal".to_owned(),
            ClearedBy::WorkItemPrBound => "work_item_pr_bound".to_owned(),
            ClearedBy::ProducerReconciles => "producer_reconciles".to_owned(),
            ClearedBy::HumanDecision => "human_decision".to_owned(),
        },
    }
}

fn build_engine_signals_section(conn: &Connection, now_epoch_s: i64) -> Result<AttentionReportSection> {
    let mut open_total: u64 = 0;
    let mut open_over_7d: u64 = 0;
    let mut open_by_kind: BTreeMap<String, u64> = BTreeMap::new();
    let mut open_over_7d_kinds: BTreeSet<String> = BTreeSet::new();
    let mut recently_resolved_kinds: BTreeSet<String> = BTreeSet::new();

    if table_exists(conn, "work_attention_items")? {
        let mut stmt = conn.prepare(
            "SELECT kind, status, created_at, resolved_at
             FROM work_attention_items",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;

        let thirty_days_ago = now_epoch_s.saturating_sub(THIRTY_DAYS_SECS);
        for row in rows {
            let (kind, status, created_raw, resolved_raw) = row?;
            if status == "open" {
                open_total += 1;
                *open_by_kind.entry(kind.clone()).or_insert(0) += 1;
                if let Some(created) = parse_epoch_opt(created_raw.as_deref())
                    && now_epoch_s.saturating_sub(created) >= SEVEN_DAYS_SECS
                {
                    open_over_7d += 1;
                    open_over_7d_kinds.insert(kind);
                }
            } else if let Some(resolved) = parse_epoch_opt(resolved_raw.as_deref())
                && resolved >= thirty_days_ago
            {
                // Any terminal status (e.g. `resolved` or `accepted`) with a
                // resolution timestamp in the last 30 days counts as cleared.
                recently_resolved_kinds.insert(kind);
            }
        }
    }

    let unregistered_open_kinds: Vec<String> = open_by_kind
        .keys()
        .filter(|kind| lifecycle_for(kind).is_none())
        .cloned()
        .collect();
    let stale_kinds: Vec<String> = open_over_7d_kinds
        .iter()
        .filter(|kind| !recently_resolved_kinds.contains(*kind))
        .cloned()
        .collect();
    let stale_set: BTreeSet<&str> = stale_kinds.iter().map(String::as_str).collect();

    let format_kind_list = |kinds: &[String]| {
        if kinds.is_empty() {
            "none".to_owned()
        } else {
            kinds.join(", ")
        }
    };

    let mut values = vec![
        AttentionReportValue::count("open_total", "Open signals", open_total),
        AttentionReportValue::count("open_over_7d", "Open older than 7 days", open_over_7d),
        AttentionReportValue::count(
            "unregistered_open_kinds_count",
            "Open kinds with no registered clearing owner",
            unregistered_open_kinds.len() as u64,
        ),
        AttentionReportValue::text(
            "unregistered_open_kinds",
            "Unregistered open kinds",
            format_kind_list(&unregistered_open_kinds),
        )
        .with_note("Kinds absent from ATTENTION_LIFECYCLES"),
        AttentionReportValue::count(
            "stale_kinds_count",
            "Stale kinds (open > 7d, 0 resolved in 30d)",
            stale_kinds.len() as u64,
        ),
        AttentionReportValue::text("stale_kinds", "Stale kinds", format_kind_list(&stale_kinds))
            .with_note("Open items older than 7 days with no resolution of that kind in the last 30 days"),
    ];

    let mut sorted_open: Vec<(String, u64)> = open_by_kind.into_iter().collect();
    sorted_open.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for (kind, count) in sorted_open {
        let mut note = format!("cleared_by={}", cleared_by_label(&kind));
        if stale_set.contains(kind.as_str()) {
            note.push_str("; stale (>7d, 0 resolved in 30d)");
        }
        values.push(
            AttentionReportValue::count(format!("open_by_kind.{kind}"), kind, count)
                .with_group("Open by kind")
                .with_note(note),
        );
    }

    Ok(AttentionReportSection {
        id: "engine_signals".into(),
        title: "Engine signals".into(),
        values,
        description: Some(
            "Open work_attention_items by kind, age beyond 7 days, unregistered kinds without a \
             clearing owner, and stale kinds with no resolution in 30 days."
                .into(),
        ),
    })
}

// ---------------------------------------------------------------------------
// Section 4: Automation-created tasks
// ---------------------------------------------------------------------------

fn automation_task_source(source_automation_id: Option<&str>, created_via: &str) -> Option<&'static str> {
    if source_automation_id.is_some_and(|id| !id.trim().is_empty()) {
        return Some("automation");
    }
    if created_via.starts_with(CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX) {
        // Decision cards parked for owner questions are not tasks waiting to start.
        return None;
    }
    if created_via == CREATED_VIA_BG_COORDINATOR || created_via.starts_with("bg_coordinator:") {
        return Some("bg_coordinator");
    }
    if created_via == CREATED_VIA_ENGINE_AUTO {
        return Some("engine_auto");
    }
    if created_via.starts_with(CREATED_VIA_DEFERRED_SCOPE_PREFIX) {
        return Some("deferred_scope");
    }
    if created_via.starts_with(CREATED_VIA_BOOTHBY_PREFIX) {
        return Some("boothby");
    }
    if created_via.starts_with(CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX) {
        return Some("pr_review_post_merge");
    }
    if created_via == CREATED_VIA_EXTERNAL_TRACKER_SYNC {
        return Some("external_tracker_sync");
    }
    None
}

fn build_automation_tasks_section(conn: &Connection, now_epoch_s: i64) -> Result<AttentionReportSection> {
    let mut open_automation_tasks: u64 = 0;
    let mut not_started_over_14d: u64 = 0;
    let mut not_started_by_source: BTreeMap<&'static str, u64> = BTreeMap::new();

    if table_exists(conn, "tasks")? {
        let has_source_auto = table_has_column(conn, "tasks", "source_automation_id")?;
        let has_executions = table_exists(conn, "work_executions")?;
        let source_auto_expr = if has_source_auto {
            "t.source_automation_id"
        } else {
            "NULL"
        };
        let started_exec_expr = if has_executions {
            "EXISTS(SELECT 1 FROM work_executions e WHERE e.work_item_id = t.id AND e.started_at IS NOT NULL)"
        } else {
            "0"
        };

        let sql = format!(
            "SELECT t.status, t.created_at, t.created_via, {source_auto_expr}, {started_exec_expr}
             FROM tasks t
             WHERE t.deleted_at IS NULL
               AND t.kind != 'revision'
               AND t.status NOT IN ('done', 'archived')"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)? != 0,
            ))
        })?;

        for row in rows {
            let (status, created_raw, created_via, source_automation_id, has_started_exec) = row?;
            let Some(source) = automation_task_source(source_automation_id.as_deref(), &created_via) else {
                continue;
            };
            open_automation_tasks += 1;
            if status == "todo"
                && !has_started_exec
                && let Some(created) = parse_epoch_opt(created_raw.as_deref())
                && now_epoch_s.saturating_sub(created) >= FOURTEEN_DAYS_SECS
            {
                not_started_over_14d += 1;
                *not_started_by_source.entry(source).or_insert(0) += 1;
            }
        }
    }

    let mut values = vec![
        AttentionReportValue::count(
            "not_started_over_14d",
            "Not started after 14 days",
            not_started_over_14d,
        ),
        AttentionReportValue::count(
            "open_automation_tasks",
            "Open automation-created tasks",
            open_automation_tasks,
        ),
    ];

    for (source, count) in not_started_by_source {
        values.push(
            AttentionReportValue::count(format!("not_started_over_14d_by_source.{source}"), source, count)
                .with_group("Not started after 14 days by source"),
        );
    }

    Ok(AttentionReportSection {
        id: "automation_tasks".into(),
        title: "Automation-created tasks".into(),
        values,
        description: Some(
            "Open non-revision tasks created by automations, the background reviewer, postmortems, \
             or engine maintenance that remain unstarted after 14 days."
                .into(),
        ),
    })
}

// ---------------------------------------------------------------------------
// Section 5: Background reviewer filter
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TriggerTotals {
    terminal: u64,
    forwarded_or_raised: u64,
    passthrough: u64,
    dispositions: BTreeMap<&'static str, u64>,
}

#[derive(Default)]
struct CandidateOverrideCounts {
    accepted_after_reject: u64,
    rejected_after_keep: u64,
    restored_after_reject: u64,
}

impl CandidateOverrideCounts {
    fn total(&self) -> u64 {
        self.accepted_after_reject + self.rejected_after_keep + self.restored_after_reject
    }
}

fn query_candidate_overrides(conn: &Connection, since_epoch_s: Option<i64>) -> Result<CandidateOverrideCounts> {
    let mut counts = CandidateOverrideCounts::default();
    if !table_exists(conn, "candidate_tasks")? {
        return Ok(counts);
    }
    let has_reviews = table_exists(conn, "candidate_reviews")?;
    let has_action_audit = table_exists(conn, "gatekeeper_actions")? && table_exists(conn, "gatekeeper_events")?;
    if !has_reviews && !has_action_audit {
        return Ok(counts);
    }
    let has_closure_reason = table_has_column(conn, "candidate_tasks", "closure_reason")?;
    let has_owner_final = table_has_column(conn, "candidate_tasks", "owner_final")?;
    let closure_expr = if has_closure_reason { "c.closure_reason" } else { "NULL" };
    let owner_final_expr = if has_owner_final { "c.owner_final" } else { "1" };
    // `WorkDb::restore_candidate` deletes the `candidate_reviews` row when
    // reopening a rejected candidate (setting `owner_final = 1`), so recover
    // the reviewer's latest verdict from the immutable `gatekeeper_actions`
    // audit log whenever `candidate_reviews` has no verdict row.
    let action_verdict_subquery = "(SELECT UPPER(json_extract(a.detail_json, '$.verdict'))
         FROM gatekeeper_actions a
         JOIN gatekeeper_events e ON e.id = a.gatekeeper_event_id
         WHERE a.target_id = c.id
           AND e.trigger_kind = 'candidate_review'
           AND a.action_kind IN ('resolve_event', 'raise_card')
           AND json_extract(a.detail_json, '$.verdict') IS NOT NULL
         ORDER BY CAST(a.created_at AS INTEGER) DESC, a.rowid DESC
         LIMIT 1)";
    let (verdict_expr, review_join) = match (has_reviews, has_action_audit) {
        (true, true) => (
            format!("COALESCE(UPPER(r.verdict), {action_verdict_subquery})"),
            "LEFT JOIN candidate_reviews r ON r.candidate_id = c.id",
        ),
        (true, false) => (
            "UPPER(r.verdict)".to_owned(),
            "LEFT JOIN candidate_reviews r ON r.candidate_id = c.id",
        ),
        (false, true) => (action_verdict_subquery.to_owned(), ""),
        (false, false) => unreachable!(),
    };
    let sql = format!(
        "SELECT {verdict_expr}, c.state, {closure_expr}, {owner_final_expr}, c.updated_at, c.rejected_at
         FROM candidate_tasks c
         {review_join}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)? != 0,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;

    for row in rows {
        let (verdict_opt, state, closure_reason, owner_final, updated_raw, rejected_raw) = row?;
        let Some(verdict) = verdict_opt else {
            continue;
        };
        // Automatic closures (for example `duplicate_task`) and non-owner
        // scope retirements (`owner_final = 0`) are never owner overrides.
        if closure_reason.is_some() || !owner_final {
            continue;
        }
        let override_ts = parse_epoch_opt(updated_raw.as_deref()).or_else(|| parse_epoch_opt(rejected_raw.as_deref()));
        let in_window = match (since_epoch_s, override_ts) {
            (None, _) => true,
            (Some(since), Some(ts)) => ts >= since,
            (Some(_), None) => false,
        };
        if !in_window {
            continue;
        }
        match (verdict.as_str(), state.as_str()) {
            ("REJECT", "accepted") => counts.accepted_after_reject += 1,
            ("REJECT", "kept" | "unreviewed") => counts.restored_after_reject += 1,
            ("KEEP", "rejected") => counts.rejected_after_keep += 1,
            _ => {}
        }
    }
    Ok(counts)
}

fn build_background_reviewer_filter_section(
    conn: &Connection,
    since_epoch_s: Option<i64>,
) -> Result<AttentionReportSection> {
    let mut active_events: u64 = 0;
    let mut total_terminal: u64 = 0;
    let mut total_forwarded_or_raised: u64 = 0;
    let mut total_passthrough: u64 = 0;
    let mut passthrough_by_disposition: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut superseded_by_operator: u64 = 0;
    let mut by_trigger: BTreeMap<&'static str, TriggerTotals> = BTreeMap::new();

    if table_exists(conn, "gatekeeper_events")? {
        let mut stmt = conn.prepare(
            "SELECT trigger_kind, state, disposition, created_at, resolved_at
             FROM gatekeeper_events",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;

        for row in rows {
            let (trigger_raw, state_raw, disp_raw, created_raw, resolved_raw) = row?;
            let Ok(state) = GatekeeperEventState::from_str(&state_raw) else {
                tracing::warn!(state = %state_raw, "attention_report: skipping unknown gatekeeper event state");
                continue;
            };
            if state.is_active() {
                active_events += 1;
                continue;
            }
            let Ok(trigger) = GatekeeperTriggerKind::from_str(&trigger_raw) else {
                tracing::warn!(
                    trigger_kind = %trigger_raw,
                    "attention_report: skipping unknown gatekeeper trigger_kind"
                );
                continue;
            };
            let Some(disp_str) = disp_raw.as_deref() else {
                continue;
            };
            let Ok(disposition) = GatekeeperDisposition::from_str(disp_str) else {
                tracing::warn!(
                    disposition = %disp_str,
                    "attention_report: skipping unknown gatekeeper disposition"
                );
                continue;
            };
            let event_ts = parse_epoch_opt(resolved_raw.as_deref()).or_else(|| parse_epoch_opt(created_raw.as_deref()));
            let in_window = match (since_epoch_s, event_ts) {
                (None, _) => true,
                (Some(since), Some(ts)) => ts >= since,
                (Some(_), None) => false,
            };
            if !in_window {
                continue;
            }

            total_terminal += 1;
            let entry = by_trigger.entry(trigger.as_str()).or_default();
            entry.terminal += 1;
            *entry.dispositions.entry(disposition.as_str()).or_insert(0) += 1;

            if matches!(
                disposition,
                GatekeeperDisposition::Forwarded | GatekeeperDisposition::RaisedCard
            ) {
                total_forwarded_or_raised += 1;
                entry.forwarded_or_raised += 1;
            }
            if disposition.is_passthrough() {
                total_passthrough += 1;
                entry.passthrough += 1;
                *passthrough_by_disposition.entry(disposition.as_str()).or_insert(0) += 1;
            }
            if disposition == GatekeeperDisposition::SupersededByOperator {
                superseded_by_operator += 1;
            }
        }
    }

    let candidate_overrides = query_candidate_overrides(conn, since_epoch_s)?;
    let total_owner_overrides = superseded_by_operator + candidate_overrides.total();

    let mut values = vec![
        AttentionReportValue::count("terminal_events", "Terminal reviewer events", total_terminal),
        AttentionReportValue::count(
            "active_events",
            "Active reviewer events (queued/evaluating)",
            active_events,
        ),
        AttentionReportValue::share(
            "forward_raise_rate",
            "Forward/raise rate",
            total_forwarded_or_raised,
            total_terminal,
        )
        .with_note("Forwarded + raised_card over terminal events"),
        AttentionReportValue::share("fail_open_rate", "Fail-open rate", total_passthrough, total_terminal)
            .with_note("Passthrough dispositions over terminal events"),
    ];

    for &disp in GatekeeperDisposition::ALL {
        if disp.is_passthrough() {
            let count = passthrough_by_disposition.get(disp.as_str()).copied().unwrap_or(0);
            values.push(
                AttentionReportValue::count(format!("passthrough.{}", disp.as_str()), disp.as_str(), count)
                    .with_group("Fail-open passthrough"),
            );
        }
    }

    values.push(
        AttentionReportValue::count(
            "owner_overrides.total",
            "Total owner overrides of reviewer verdicts",
            total_owner_overrides,
        )
        .with_group("Owner overrides")
        .with_note("Owner override is final by policy; measured signal, not an error"),
    );
    values.push(
        AttentionReportValue::count(
            "owner_overrides.superseded_by_operator",
            "Reviewer events superseded by operator",
            superseded_by_operator,
        )
        .with_group("Owner overrides"),
    );
    values.push(
        AttentionReportValue::count(
            "owner_overrides.candidate_overrides",
            "Candidate verdict overrides",
            candidate_overrides.total(),
        )
        .with_group("Owner overrides"),
    );
    values.push(
        AttentionReportValue::count(
            "owner_overrides.candidate_accepted_after_reject",
            "Candidate accepted after reviewer reject",
            candidate_overrides.accepted_after_reject,
        )
        .with_group("Owner overrides"),
    );
    values.push(
        AttentionReportValue::count(
            "owner_overrides.candidate_rejected_after_keep",
            "Candidate rejected after reviewer keep",
            candidate_overrides.rejected_after_keep,
        )
        .with_group("Owner overrides"),
    );
    values.push(
        AttentionReportValue::count(
            "owner_overrides.candidate_restored_after_reject",
            "Candidate restored after reviewer reject",
            candidate_overrides.restored_after_reject,
        )
        .with_group("Owner overrides"),
    );

    for &trigger in GatekeeperTriggerKind::ALL {
        let Some(stats) = by_trigger.get(trigger.as_str()) else {
            continue;
        };
        if stats.terminal == 0 {
            continue;
        }
        let kind = trigger.as_str();
        let group = format!("Trigger: {kind}");
        values.push(
            AttentionReportValue::count(format!("trigger.{kind}.terminal"), "Terminal events", stats.terminal)
                .with_group(&group),
        );
        values.push(
            AttentionReportValue::share(
                format!("trigger.{kind}.forward_raise_rate"),
                "Forward/raise rate",
                stats.forwarded_or_raised,
                stats.terminal,
            )
            .with_group(&group),
        );
        values.push(
            AttentionReportValue::share(
                format!("trigger.{kind}.fail_open_rate"),
                "Fail-open rate",
                stats.passthrough,
                stats.terminal,
            )
            .with_group(&group),
        );
        for &disp in GatekeeperDisposition::ALL {
            if let Some(&count) = stats.dispositions.get(disp.as_str())
                && count > 0
            {
                values.push(
                    AttentionReportValue::count(
                        format!("trigger.{kind}.disposition.{}", disp.as_str()),
                        disp.as_str(),
                        count,
                    )
                    .with_group(&group),
                );
            }
        }
    }

    Ok(AttentionReportSection {
        id: "background_reviewer_filter".into(),
        title: "Background reviewer filter".into(),
        values,
        description: Some(
            "Terminal gatekeeper dispositions per trigger kind, forward/raise and fail-open rates, \
             and owner overrides of reviewer verdicts."
                .into(),
        ),
    })
}

// ---------------------------------------------------------------------------
// Section 6: Escalations
// ---------------------------------------------------------------------------

#[derive(Default)]
struct EscalationCounts {
    would_have_fired: u64,
    delivered: u64,
    withdrawn: u64,
    refused: u64,
    refused_by_reason: BTreeMap<EscalationRefusalReason, u64>,
}

impl EscalationCounts {
    fn requested(&self) -> u64 {
        self.would_have_fired + self.delivered + self.withdrawn + self.refused
    }
}

/// UTC Monday 00:00:00 epoch second for the week containing `epoch_s`.
/// Unix epoch (1970-01-01) was Thursday (offset 3 from Monday).
fn utc_week_start_epoch_s(epoch_s: i64) -> i64 {
    let day = epoch_s.div_euclid(DAY_SECS);
    let monday_day = day - (day + 3).rem_euclid(7);
    monday_day * DAY_SECS
}

fn utc_week_label(week_start_epoch_s: i64) -> String {
    let iso = boss_engine_utils::iso8601::format_epoch_iso8601(week_start_epoch_s);
    iso.get(..10).unwrap_or(&iso).to_owned()
}

fn build_escalations_section(conn: &Connection, since_epoch_s: Option<i64>) -> Result<AttentionReportSection> {
    let mut totals = EscalationCounts::default();
    let mut by_week: BTreeMap<i64, EscalationCounts> = BTreeMap::new();

    if table_exists(conn, "fleet_escalations")? {
        let mut stmt = conn.prepare("SELECT status, requested_at FROM fleet_escalations")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
        for row in rows {
            let (status_raw, requested_at) = row?;
            if let Some(since) = since_epoch_s
                && requested_at < since
            {
                continue;
            }
            let Ok(status) = EscalationStatus::from_str(&status_raw) else {
                tracing::warn!(status = %status_raw, "attention_report: skipping unknown escalation status");
                continue;
            };
            let week = by_week.entry(utc_week_start_epoch_s(requested_at)).or_default();
            match status {
                EscalationStatus::WouldHaveFired => {
                    totals.would_have_fired += 1;
                    week.would_have_fired += 1;
                }
                EscalationStatus::Delivered => {
                    totals.delivered += 1;
                    week.delivered += 1;
                }
                EscalationStatus::Withdrawn => {
                    totals.withdrawn += 1;
                    week.withdrawn += 1;
                }
            }
        }
    }

    if table_exists(conn, "fleet_escalation_refusals")? {
        let mut stmt = conn.prepare("SELECT reason, refused_at FROM fleet_escalation_refusals")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
        for row in rows {
            let (reason_raw, refused_at) = row?;
            if let Some(since) = since_epoch_s
                && refused_at < since
            {
                continue;
            }
            let week = by_week.entry(utc_week_start_epoch_s(refused_at)).or_default();
            totals.refused += 1;
            week.refused += 1;
            match EscalationRefusalReason::from_str(&reason_raw) {
                Ok(reason) => {
                    *totals.refused_by_reason.entry(reason).or_insert(0) += 1;
                    *week.refused_by_reason.entry(reason).or_insert(0) += 1;
                }
                Err(_) => {
                    tracing::warn!(reason = %reason_raw, "attention_report: unknown escalation refusal reason");
                }
            }
        }
    }

    let mut values = vec![
        AttentionReportValue::count("requested", "Requested", totals.requested()),
        AttentionReportValue::count("would_have_fired", "Would-have-fired", totals.would_have_fired),
        AttentionReportValue::count("delivered", "Delivered", totals.delivered),
        AttentionReportValue::count("withdrawn", "Withdrawn", totals.withdrawn),
        AttentionReportValue::count("refused", "Refused", totals.refused),
    ];

    for &reason in EscalationRefusalReason::ALL {
        let count = totals.refused_by_reason.get(&reason).copied().unwrap_or(0);
        values.push(
            AttentionReportValue::count(format!("refused.{}", reason.as_str()), reason.as_str(), count)
                .with_group("Refused by reason"),
        );
    }

    for (&week_start, stats) in by_week.iter().rev() {
        let label = utc_week_label(week_start);
        let group = format!("Week of {label} (UTC)");
        values.push(
            AttentionReportValue::count(format!("week.{label}.requested"), "Requested", stats.requested())
                .with_group(&group),
        );
        values.push(
            AttentionReportValue::count(
                format!("week.{label}.would_have_fired"),
                "Would-have-fired",
                stats.would_have_fired,
            )
            .with_group(&group),
        );
        values.push(
            AttentionReportValue::count(format!("week.{label}.delivered"), "Delivered", stats.delivered)
                .with_group(&group),
        );
        values.push(
            AttentionReportValue::count(format!("week.{label}.withdrawn"), "Withdrawn", stats.withdrawn)
                .with_group(&group),
        );
        values.push(
            AttentionReportValue::count(format!("week.{label}.refused"), "Refused", stats.refused).with_group(&group),
        );
        for &reason in EscalationRefusalReason::ALL {
            if let Some(&count) = stats.refused_by_reason.get(&reason)
                && count > 0
            {
                let key = reason.as_str();
                values.push(
                    AttentionReportValue::count(
                        format!("week.{label}.refused.{key}"),
                        format!("Refused ({key})"),
                        count,
                    )
                    .with_group(&group),
                );
            }
        }
    }

    Ok(AttentionReportSection {
        id: "escalations".into(),
        title: "Escalations".into(),
        values,
        description: Some(
            "Urgent fleet escalation requests, refusals by reason, outcomes, and UTC weekly breakdown.".into(),
        ),
    })
}
