use super::*;
use boss_engine_storage_values::attention_kinds::{
    CANDIDATE_REVIEW_STALLED_ATTENTION_KIND, CHURN_GUARD_PARKED_ATTENTION_KIND, PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND,
};
use boss_protocol::{
    AttentionReport, AttentionReportMetric, AttentionReportSection, AttentionReportValue, CREATED_VIA_BG_COORDINATOR,
    CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX, CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX, CREATED_VIA_BOOTHBY_PREFIX,
    CREATED_VIA_CLI, CREATED_VIA_DEFERRED_SCOPE_PREFIX, CREATED_VIA_ENGINE_AUTO, CREATED_VIA_EXTERNAL_TRACKER_SYNC,
    CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX, GatekeeperDisposition, GatekeeperTriggerKind,
};

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn section<'a>(report: &'a AttentionReport, id: &str) -> &'a AttentionReportSection {
    report
        .sections
        .iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("missing section `{id}`"))
}

fn value<'a>(sec: &'a AttentionReportSection, key: &str) -> &'a AttentionReportValue {
    sec.values
        .iter()
        .find(|v| v.key == key)
        .unwrap_or_else(|| panic!("missing value `{key}` in section `{}`", sec.id))
}

fn count(sec: &AttentionReportSection, key: &str) -> u64 {
    match &value(sec, key).value {
        AttentionReportMetric::Count { count } => *count,
        other => panic!("expected Count for `{key}`, got {other:?}"),
    }
}

fn share(sec: &AttentionReportSection, key: &str) -> (u64, u64, Option<f64>) {
    match &value(sec, key).value {
        AttentionReportMetric::Share {
            numerator,
            denominator,
            ratio,
        } => (*numerator, *denominator, *ratio),
        other => panic!("expected Share for `{key}`, got {other:?}"),
    }
}

fn duration(sec: &AttentionReportSection, key: &str) -> Option<i64> {
    match &value(sec, key).value {
        AttentionReportMetric::DurationSecs { seconds } => *seconds,
        other => panic!("expected DurationSecs for `{key}`, got {other:?}"),
    }
}

fn text<'a>(sec: &'a AttentionReportSection, key: &str) -> &'a str {
    match &value(sec, key).value {
        AttentionReportMetric::Text { text } => text.as_str(),
        other => panic!("expected Text for `{key}`, got {other:?}"),
    }
}

fn sample_question_json() -> &'static str {
    r#"{"text":"Proceed?","answer_type":{"kind":"yes_no"},"explanation":"Context:\nYes or no."}"#
}

fn seed_gatekeeper_event(
    conn: &Connection,
    id: &str,
    task: &Task,
    trigger: GatekeeperTriggerKind,
    outcome: (&str, Option<GatekeeperDisposition>),
    timestamps: (i64, Option<i64>),
) {
    let (state, disposition) = outcome;
    let (created_at, resolved_at) = timestamps;
    conn.execute(
        "INSERT INTO gatekeeper_events (
             id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
             task_snapshot_updated_at, task_description_sha256, state, disposition,
             created_at, resolved_at
         ) VALUES (?1, ?2, ?3, 'exec_seed', ?4, '{}', '1', 'sha', ?5, ?6, ?7, ?8)",
        params![
            id,
            task.id,
            task.product_id,
            trigger.as_str(),
            state,
            disposition.map(GatekeeperDisposition::as_str),
            created_at.to_string(),
            resolved_at.map(|ts| ts.to_string()),
        ],
    )
    .unwrap();
}

fn seed_proposal(conn: &Connection, id: &str, execution_id: &str, work_item_id: &str, created_at: i64) {
    conn.execute(
        "INSERT OR IGNORE INTO work_executions (
             id, work_item_id, kind, status, repo_remote_url, created_at
         ) VALUES (?1, ?2, 'chore_implementation', 'running', 'git@example.com:test/repo.git', ?3)",
        params![execution_id, work_item_id, created_at.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worker_proposals (
             id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at
         ) VALUES (?1, ?2, ?3, 'run_done', '{}', ?4, 'applied', ?5)",
        params![
            id,
            execution_id,
            work_item_id,
            format!("idem:{id}"),
            created_at.to_string()
        ],
    )
    .unwrap();
}

#[test]
fn empty_db_returns_all_five_sections_with_zero_counts_and_none_quantiles() {
    let db = WorkDb::open(temp_db_path("attn-report-empty")).unwrap();
    let report = db.attention_report_at(None, NOW).unwrap();
    assert_eq!(report.generated_at_epoch_s, NOW);
    assert_eq!(report.since_epoch_s, None);
    let ids: Vec<&str> = report.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "card_questions",
            "attention_groups",
            "engine_signals",
            "automation_tasks",
            "background_reviewer_filter",
            "escalations",
        ]
    );

    let cq = section(&report, "card_questions");
    assert_eq!(count(cq, "opened"), 0);
    assert_eq!(count(cq, "answered"), 0);
    assert_eq!(count(cq, "withdrawn"), 0);
    assert_eq!(count(cq, "dismissed"), 0);
    assert_eq!(duration(cq, "median_time_to_answer_secs"), None);
    assert_eq!(duration(cq, "p90_time_to_answer_secs"), None);
    assert_eq!(count(cq, "open_over_3d"), 0);
    assert_eq!(count(cq, "open_over_7d"), 0);

    let ag = section(&report, "attention_groups");
    assert_eq!(count(ag, "open_total"), 0);
    assert_eq!(duration(ag, "oldest_open_age_secs"), None);
    assert_eq!(share(ag, "acted_on_share"), (0, 0, None));

    let es = section(&report, "engine_signals");
    assert_eq!(count(es, "open_total"), 0);
    assert_eq!(count(es, "open_over_7d"), 0);
    assert_eq!(text(es, "unregistered_open_kinds"), "none");
    assert_eq!(text(es, "stale_kinds"), "none");

    let at = section(&report, "automation_tasks");
    assert_eq!(count(at, "not_started_over_14d"), 0);
    assert_eq!(count(at, "open_automation_tasks"), 0);

    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(count(bg, "terminal_events"), 0);
    assert_eq!(count(bg, "active_events"), 0);
    assert_eq!(share(bg, "forward_raise_rate"), (0, 0, None));
    assert_eq!(share(bg, "fail_open_rate"), (0, 0, None));
    assert_eq!(count(bg, "owner_overrides.total"), 0);

    let esc = section(&report, "escalations");
    assert_eq!(count(esc, "requested"), 0);
    assert_eq!(count(esc, "would_have_fired"), 0);
    assert_eq!(count(esc, "delivered"), 0);
    assert_eq!(count(esc, "withdrawn"), 0);
    assert_eq!(count(esc, "refused"), 0);
    for &reason in boss_protocol::EscalationRefusalReason::ALL {
        assert_eq!(count(esc, &format!("refused.{}", reason.as_str())), 0);
    }
}

#[test]
fn card_questions_reproduces_counts_quantiles_open_age_and_window_filtering() {
    let db = WorkDb::open(temp_db_path("attn-report-card-questions")).unwrap();
    let product = create_test_product_named(&db, "Metrics");
    let tasks: Vec<_> = (0..10)
        .map(|i| create_test_chore_manual(&db, &product.id, format!("Task {i}")))
        .collect();
    let conn = db.connect().unwrap();

    // 4 answered questions in window with latencies 100s, 300s, 700s, 1000s.
    // Median = (300 + 700) / 2 = 500s; p90 = ceil(0.9 * 4) = 4th => 1000s.
    for (idx, (created_offset, latency)) in [(5000, 100), (4000, 300), (3000, 700), (2000, 1000)]
        .into_iter()
        .enumerate()
    {
        let qid = format!("oq_ans_{idx}");
        let pid = format!("prp_ans_{idx}");
        let created = NOW - created_offset;
        seed_proposal(&conn, &pid, &format!("exec_{idx}"), &tasks[idx].id, created);
        conn.execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, status, answered_by, answered_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'answered', 'human', ?6, ?7)",
            params![
                qid,
                tasks[idx].id,
                format!("exec_{idx}"),
                pid,
                sample_question_json(),
                (created + latency).to_string(),
                created.to_string(),
            ],
        )
        .unwrap();
    }

    // 1 withdrawn (non-dismissed) in window.
    seed_proposal(&conn, "prp_wd", "exec_wd", &tasks[4].id, NOW - 1000);
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at)
         VALUES ('oq_wd', ?1, 'exec_wd', 'prp_wd', ?2, 'withdrawn', 'task_deleted', ?3)",
        params![tasks[4].id, sample_question_json(), (NOW - 1000).to_string()],
    )
    .unwrap();

    // 1 dismissed (status='withdrawn' with dismissal_json) in window.
    seed_proposal(&conn, "prp_dis", "exec_dis", &tasks[5].id, NOW - 900);
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, dismissal_json, created_at)
         VALUES ('oq_dis', ?1, 'exec_dis', 'prp_dis', ?2, 'withdrawn', 'dismissed', '{\"by\":\"human\",\"at\":\"1\"}', ?3)",
        params![tasks[5].id, sample_question_json(), (NOW - 900).to_string()],
    )
    .unwrap();

    // 2 open questions: one 4 days old (>3d, <=7d), one 9 days old (>3d and >7d).
    seed_proposal(&conn, "prp_open4", "exec_open4", &tasks[6].id, NOW - 4 * DAY);
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
         VALUES ('oq_open4', ?1, 'exec_open4', 'prp_open4', ?2, 'open', ?3)",
        params![tasks[6].id, sample_question_json(), (NOW - 4 * DAY).to_string()],
    )
    .unwrap();
    seed_proposal(&conn, "prp_open9", "exec_open9", &tasks[7].id, NOW - 9 * DAY);
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
         VALUES ('oq_open9', ?1, 'exec_open9', 'prp_open9', ?2, 'open', ?3)",
        params![tasks[7].id, sample_question_json(), (NOW - 9 * DAY).to_string()],
    )
    .unwrap();

    // 1 pending_gatekeeper and 1 autonomously answered by bg_coordinator — both
    // must be excluded from owner-facing Card questions.
    seed_gatekeeper_event(
        &conn,
        "gk_pend",
        &tasks[8],
        GatekeeperTriggerKind::OperatorQuestion,
        ("evaluating", None),
        (NOW - 5 * DAY, None),
    );
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id)
         VALUES ('oq_pend', ?1, 'exec_p', 'prp_p', ?2, 'pending_gatekeeper', ?3, 'gk_pend')",
        params![tasks[8].id, sample_question_json(), (NOW - 5 * DAY).to_string()],
    )
    .unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_auto_ans",
        &tasks[9],
        GatekeeperTriggerKind::OperatorQuestion,
        ("resolved", Some(GatekeeperDisposition::Answered)),
        (NOW - 500, Some(NOW - 490)),
    );
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, answered_by, answered_at, created_at, gatekeeper_event_id)
         VALUES ('oq_auto_ans', ?1, 'exec_a', 'prp_a', ?2, 'answered', 'bg_coordinator', ?3, ?4, 'gk_auto_ans')",
        params![
            tasks[9].id,
            sample_question_json(),
            (NOW - 490).to_string(),
            (NOW - 500).to_string(),
        ],
    )
    .unwrap();
    drop(conn);

    // All-time report: 4 answered + 1 withdrawn + 1 dismissed + 2 open = 8 opened.
    let all_time = db.attention_report_at(None, NOW).unwrap();
    let cq = section(&all_time, "card_questions");
    assert_eq!(count(cq, "opened"), 8);
    assert_eq!(count(cq, "answered"), 4);
    assert_eq!(count(cq, "withdrawn"), 1);
    assert_eq!(count(cq, "dismissed"), 1);
    assert_eq!(duration(cq, "median_time_to_answer_secs"), Some(500));
    assert_eq!(duration(cq, "p90_time_to_answer_secs"), Some(1000));
    assert_eq!(count(cq, "open_now"), 2);
    assert_eq!(count(cq, "open_over_3d"), 2);
    assert_eq!(count(cq, "open_over_7d"), 1);

    // 7-day window: flow excludes the 9-day-old open question (opened = 7), but
    // point-in-time open backlog STILL sees both open questions (open_over_7d = 1).
    let seven_day = db.attention_report_at(Some(NOW - 7 * DAY), NOW).unwrap();
    let cq_7d = section(&seven_day, "card_questions");
    assert_eq!(count(cq_7d, "opened"), 7);
    assert_eq!(count(cq_7d, "answered"), 4);
    assert_eq!(count(cq_7d, "open_now"), 2);
    assert_eq!(count(cq_7d, "open_over_3d"), 2);
    assert_eq!(count(cq_7d, "open_over_7d"), 1);
}

#[test]
fn card_questions_producer_worker() {
    let db = WorkDb::open(temp_db_path("attn-report-prod-worker")).unwrap();
    let product = create_test_product_named(&db, "Prod");
    let t1 = create_test_chore_manual(&db, &product.id, "Direct worker");
    let t2 = create_test_chore_manual(&db, &product.id, "Origin gap");
    let conn = db.connect().unwrap();
    seed_proposal(&conn, "prp_w1", "exec_w1", &t1.id, NOW - 600);
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, answered_by, answered_at, created_at, question_kind)
         VALUES ('oq_w1', ?1, 'exec_w1', 'prp_w1', ?2, 'answered', 'human', ?3, ?4, 'worker')",
        params![t1.id, sample_question_json(), (NOW - 300).to_string(), (NOW - 600).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, question_kind)
         VALUES ('oq_og1', ?1, NULL, NULL, ?2, 'open', ?3, 'origin_gap')",
        params![t2.id, sample_question_json(), (NOW - 4 * DAY).to_string()],
    )
    .unwrap();
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let cq = section(&report, "card_questions");
    assert_eq!(count(cq, "by_producer.worker.opened"), 2);
    assert_eq!(count(cq, "by_producer.worker.answered"), 1);
    assert_eq!(count(cq, "by_producer.worker.open_over_3d"), 1);
    assert_eq!(duration(cq, "by_producer.worker.median_time_to_answer_secs"), Some(300));
    assert_eq!(count(cq, "by_producer.engine.opened"), 0);
}

#[test]
fn card_questions_producer_reviewer_rewritten() {
    let db = WorkDb::open(temp_db_path("attn-report-prod-rewritten")).unwrap();
    let product = create_test_product_named(&db, "Prod");
    let t1 = create_test_chore_manual(&db, &product.id, "Forwarded card");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_fwd",
        &t1,
        GatekeeperTriggerKind::OperatorQuestion,
        ("resolved", Some(GatekeeperDisposition::Forwarded)),
        (NOW - 1000, Some(NOW - 950)),
    );
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, answered_by, answered_at, created_at, gatekeeper_event_id)
         VALUES ('oq_fwd', ?1, 'exec_1', 'prp_1', ?2, 'answered', 'human', ?3, ?4, 'gk_fwd')",
        params![t1.id, sample_question_json(), (NOW - 400).to_string(), (NOW - 1000).to_string()],
    )
    .unwrap();
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let cq = section(&report, "card_questions");
    assert_eq!(count(cq, "by_producer.reviewer_rewritten.opened"), 1);
    assert_eq!(count(cq, "by_producer.reviewer_rewritten.answered"), 1);
    assert_eq!(
        duration(cq, "by_producer.reviewer_rewritten.median_time_to_answer_secs"),
        Some(600)
    );
    assert_eq!(count(cq, "by_producer.worker.opened"), 0);
}

#[test]
fn card_questions_producer_reviewer_raised() {
    let db = WorkDb::open(temp_db_path("attn-report-prod-raised")).unwrap();
    let product = create_test_product_named(&db, "Prod");
    let t1 = create_test_chore_manual(&db, &product.id, "RaiseCard item");
    let t2 = create_test_chore_manual(&db, &product.id, "Candidate raise item");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_raise_1",
        &t1,
        GatekeeperTriggerKind::DeclaredBlocked,
        ("resolved", Some(GatekeeperDisposition::RaisedCard)),
        (NOW - 8 * DAY, Some(NOW - 8 * DAY + 10)),
    );
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id, question_kind)
         VALUES ('oq_r1', ?1, NULL, NULL, ?2, 'open', ?3, 'gk_raise_1', 'worker')",
        params![t1.id, sample_question_json(), (NOW - 8 * DAY).to_string()],
    )
    .unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_raise_2",
        &t2,
        GatekeeperTriggerKind::CandidateReview,
        ("resolved", Some(GatekeeperDisposition::RaisedCard)),
        (NOW - 1000, Some(NOW - 990)),
    );
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, answered_by, answered_at, created_at, gatekeeper_event_id, question_kind)
         VALUES ('oq_r2', ?1, NULL, NULL, ?2, 'answered', 'human', ?3, ?4, 'gk_raise_2', 'candidate_review')",
        params![t2.id, sample_question_json(), (NOW - 500).to_string(), (NOW - 1000).to_string()],
    )
    .unwrap();
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let cq = section(&report, "card_questions");
    assert_eq!(count(cq, "by_producer.reviewer_raised.opened"), 2);
    assert_eq!(count(cq, "by_producer.reviewer_raised.answered"), 1);
    assert_eq!(count(cq, "by_producer.reviewer_raised.open_over_7d"), 1);
}

#[test]
fn card_questions_producer_fail_open_passthrough() {
    let db = WorkDb::open(temp_db_path("attn-report-prod-passthrough")).unwrap();
    let product = create_test_product_named(&db, "Prod");
    let tasks: Vec<_> = (0..4)
        .map(|idx| create_test_chore_manual(&db, &product.id, format!("Passthrough {idx}")))
        .collect();
    let conn = db.connect().unwrap();
    for (idx, disp) in [
        GatekeeperDisposition::PassthroughUnavailable,
        GatekeeperDisposition::PassthroughTimeout,
        GatekeeperDisposition::PassthroughLoopCap,
        GatekeeperDisposition::PassthroughRateLimit,
    ]
    .into_iter()
    .enumerate()
    {
        let gid = format!("gk_pt_{idx}");
        seed_gatekeeper_event(
            &conn,
            &gid,
            &tasks[idx],
            GatekeeperTriggerKind::OperatorQuestion,
            ("passthrough", Some(disp)),
            (NOW - 1000, Some(NOW - 900)),
        );
        conn.execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id)
             VALUES (?1, ?2, 'exec_pt', 'prp_pt', ?3, 'open', ?4, ?5)",
            params![
                format!("oq_pt_{idx}"),
                tasks[idx].id,
                sample_question_json(),
                (NOW - 4 * DAY).to_string(),
                gid,
            ],
        )
        .unwrap();
    }
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let cq = section(&report, "card_questions");
    assert_eq!(count(cq, "by_producer.fail_open_passthrough.opened"), 4);
    assert_eq!(count(cq, "by_producer.fail_open_passthrough.open_over_3d"), 4);
    assert_eq!(count(cq, "by_producer.worker.opened"), 0);
}

#[test]
fn card_questions_producer_engine() {
    let db = WorkDb::open(temp_db_path("attn-report-prod-engine")).unwrap();
    let product = create_test_product_named(&db, "Prod");
    let t_ladder = create_test_chore_manual(&db, &product.id, "Ladder");
    let t_conflict = create_test_chore_manual(&db, &product.id, "Conflict");
    let t_sweep = create_test_chore_manual(&db, &product.id, "Plan sweep");
    let t_def_gate = create_test_chore_manual(&db, &product.id, "Deferred gate");
    let t_finding_conf = create_test_chore_manual(&db, &product.id, "Finding confirmation");
    let t_scope_gate = create_test_chore_manual(&db, &product.id, "Review scope gate");
    let conn = db.connect().unwrap();

    // 1. Progression ladder (`proposal_id LIKE 'ladder:%'`).
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
         VALUES ('oq_ladder', ?1, 'exec_prog', 'ladder:oq_ladder', ?2, 'open', ?3)",
        params![t_ladder.id, sample_question_json(), (NOW - 1000).to_string()],
    )
    .unwrap();

    // 2. Conflict mismatch (`conflict_resolution_id IS NOT NULL`).
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, conflict_resolution_id, created_at)
         VALUES ('oq_conflict', ?1, 'exec_conf', 'prp_conf', ?2, 'open', 'cr_1', ?3)",
        params![t_conflict.id, sample_question_json(), (NOW - 1000).to_string()],
    )
    .unwrap();

    // 3. Engine sweep escalation (NULL execution_id, NULL proposal_id, question_kind='worker').
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, question_kind)
         VALUES ('oq_sweep', ?1, NULL, NULL, ?2, 'open', ?3, 'worker')",
        params![t_sweep.id, sample_question_json(), (NOW - 1000).to_string()],
    )
    .unwrap();

    // 4. Deferred-scope owner gate (`deferred_scope_owner_decisions` link).
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, question_kind)
         VALUES ('oq_def_gate', ?1, 'exec_dg', 'prp_dg', ?2, 'open', ?3, 'worker')",
        params![t_def_gate.id, sample_question_json(), (NOW - 1000).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO deferred_scope_owner_decisions
         (question_id, proposal_id, execution_id, source_task_id, origin_task_id, marker_line,
          summary, reason, requirement_revised, extra_scopes_json, created_at)
         VALUES ('oq_def_gate', 'prp_dg', 'exec_dg', ?1, ?1, 'line', 'sum', 'why', 0, '[]', ?2)",
        params![t_def_gate.id, (NOW - 1000).to_string()],
    )
    .unwrap();

    // 5. Finding confirmation (`pr_review_finding_dispositions.confirmation_question_id`).
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, question_kind)
         VALUES ('oq_fconf', ?1, 'exec_fc', 'prp_fc', ?2, 'open', ?3, 'worker')",
        params![t_finding_conf.id, sample_question_json(), (NOW - 1000).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pr_review_finding_dispositions
         (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence,
          triggered_confirmation, confirmation_question_id, created_at, updated_at)
         VALUES ('fd_1', 'prp_fc', ?1, 'f_1', 'high', 'rejected_premise', 'ev', 1, 'oq_fconf', ?2, ?2)",
        params![t_finding_conf.id, (NOW - 1000).to_string()],
    )
    .unwrap();

    // 6. Review scope gate (`finding_decision_explanations`).
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, question_kind)
         VALUES ('oq_sgate', ?1, 'exec_sg', 'prp_sg', ?2, 'open', ?3, 'worker')",
        params![t_scope_gate.id, sample_question_json(), (NOW - 1000).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO finding_decision_explanations (question_id, finished, enqueued_at)
         VALUES ('oq_sgate', 1, ?1)",
        params![NOW - 1000],
    )
    .unwrap();
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let cq = section(&report, "card_questions");
    assert_eq!(count(cq, "by_producer.engine.opened"), 6);
    assert_eq!(count(cq, "by_producer.worker.opened"), 0);
}

#[test]
fn card_questions_producer_unsplit_coarser_parent_bucket() {
    let db = WorkDb::open(temp_db_path("attn-report-prod-unsplit")).unwrap();
    let product = create_test_product_named(&db, "Prod");
    let task = create_test_chore_manual(&db, &product.id, "Legacy ambiguous");
    let conn = db.connect().unwrap();
    // Has execution_id/proposal_id with no worker_proposals row, no gatekeeper
    // event, and no engine side-table: cannot be split without guessing.
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, question_kind)
         VALUES ('oq_legacy', ?1, 'exec_legacy', 'synthetic_legacy', ?2, 'open', ?3, 'worker')",
        params![task.id, sample_question_json(), (NOW - 1000).to_string()],
    )
    .unwrap();
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let cq = section(&report, "card_questions");
    assert_eq!(count(cq, "by_producer.worker_or_engine.opened"), 1);
    assert_eq!(count(cq, "by_producer.worker.opened"), 0);
    assert_eq!(count(cq, "by_producer.engine.opened"), 0);
    let item = value(cq, "by_producer.worker_or_engine.opened");
    assert!(
        item.note
            .as_deref()
            .is_some_and(|n| n.contains("Coarser parent bucket")),
        "expected coarse parent bucket note, got {:?}",
        item.note
    );
}

#[test]
fn card_questions_excludes_dependency_edge_auto_answers_from_owner_answered_and_latencies() {
    let db = WorkDb::open(temp_db_path("attn-report-dep-edge")).unwrap();
    let product = create_test_product_named(&db, "Prod");
    let t_owner = create_test_chore_manual(&db, &product.id, "Owner answered");
    let t_pre = create_test_chore_manual(&db, &product.id, "Pre-answered by existing edge");
    let t_closed = create_test_chore_manual(&db, &product.id, "Open question closed by edge");
    let conn = db.connect().unwrap();

    // 1. Owner-answered question with 400s latency.
    seed_proposal(&conn, "prp_owner", "exec_owner", &t_owner.id, NOW - 1000);
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, answered_by, answered_at, created_at)
         VALUES ('oq_owner', ?1, 'exec_owner', 'prp_owner', ?2, 'answered', 'human', ?3, ?4)",
        params![
            t_owner.id,
            sample_question_json(),
            (NOW - 600).to_string(),
            (NOW - 1000).to_string(),
        ],
    )
    .unwrap();

    // 2. Pre-answered by `answer_existing_link` (answered_at == created_at): never opened on a card.
    seed_proposal(&conn, "prp_pre", "exec_pre", &t_pre.id, NOW - 800);
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, answered_by, answered_at, created_at)
         VALUES ('oq_pre', ?1, 'exec_pre', 'prp_pre', ?2, 'answered', ?3, ?4, ?4)",
        params![
            t_pre.id,
            sample_question_json(),
            crate::prerequisite_edge_resolution::ANSWERED_BY_DEPENDENCY_EDGE,
            (NOW - 800).to_string(),
        ],
    )
    .unwrap();

    // 3. Opened on a card, then closed later by `close_matching_link_question` (answered_at > created_at).
    seed_proposal(&conn, "prp_closed", "exec_closed", &t_closed.id, NOW - 700);
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, answered_by, answered_at, created_at)
         VALUES ('oq_closed', ?1, 'exec_closed', 'prp_closed', ?2, 'answered', ?3, ?4, ?5)",
        params![
            t_closed.id,
            sample_question_json(),
            crate::prerequisite_edge_resolution::ANSWERED_BY_DEPENDENCY_EDGE,
            (NOW - 690).to_string(),
            (NOW - 700).to_string(),
        ],
    )
    .unwrap();
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let cq = section(&report, "card_questions");
    // Pre-answered row is excluded completely; edge-closed row counts toward `opened`
    // but not toward owner `answered` or owner time-to-answer quantiles.
    assert_eq!(count(cq, "opened"), 2);
    assert_eq!(count(cq, "answered"), 1);
    assert_eq!(count(cq, "open_now"), 0);
    assert_eq!(duration(cq, "median_time_to_answer_secs"), Some(400));
    assert_eq!(duration(cq, "p90_time_to_answer_secs"), Some(400));
    assert_eq!(count(cq, "by_producer.worker.opened"), 2);
    assert_eq!(count(cq, "by_producer.worker.answered"), 1);
    assert_eq!(duration(cq, "by_producer.worker.median_time_to_answer_secs"), Some(400));
}

#[test]
fn attention_groups_reproduces_open_by_kind_source_age_bands_and_acted_on_share() {
    let db = WorkDb::open(temp_db_path("attn-report-groups")).unwrap();
    let product = create_test_product_named(&db, "Groups");
    let task = create_test_chore_manual(&db, &product.id, "Source task");
    let conn = db.connect().unwrap();

    let insert_group = |id: &str,
                        kind: &str,
                        source_kind: &str,
                        state: &str,
                        created_at: i64,
                        actioned_at: Option<i64>,
                        dismissed_at: Option<i64>| {
        conn.execute(
            "INSERT INTO attention_groups (
                 id, product_id, kind, association_task_id, source_kind,
                 grouping_key, state, created_at, actioned_at, dismissed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                id,
                product.id,
                kind,
                task.id,
                source_kind,
                format!("key:{id}"),
                state,
                created_at.to_string(),
                actioned_at.map(|ts| ts.to_string()),
                dismissed_at.map(|ts| ts.to_string()),
            ],
        )
        .unwrap();
    };

    // 4 open groups spanning every age band (<3d, 3-7d, 7-30d, >30d).
    insert_group("atg_1", "followup", "task_transcript", "open", NOW - DAY, None, None);
    insert_group(
        "atg_2",
        "followup",
        "task_transcript",
        "partially_answered",
        NOW - 5 * DAY,
        None,
        None,
    );
    insert_group("atg_3", "question", "design_doc", "open", NOW - 15 * DAY, None, None);
    insert_group("atg_4", "followup", "manual", "open", NOW - 45 * DAY, None, None);

    // Closed groups: 1 actioned in window, 3 dismissed in window, 1 old dismissed outside 7d window.
    insert_group(
        "atg_c1",
        "question",
        "design_doc",
        "actioned",
        NOW - 10 * DAY,
        Some(NOW - 2 * DAY),
        None,
    );
    insert_group(
        "atg_c2",
        "followup",
        "manual",
        "dismissed",
        NOW - 10 * DAY,
        None,
        Some(NOW - DAY),
    );
    insert_group(
        "atg_c3",
        "followup",
        "manual",
        "dismissed",
        NOW - 10 * DAY,
        None,
        Some(NOW - 3 * DAY),
    );
    insert_group(
        "atg_c4",
        "followup",
        "manual",
        "dismissed",
        NOW - 10 * DAY,
        None,
        Some(NOW - 4 * DAY),
    );
    insert_group(
        "atg_c_old",
        "followup",
        "manual",
        "dismissed",
        NOW - 30 * DAY,
        None,
        Some(NOW - 20 * DAY),
    );
    drop(conn);

    // All-time: 1 actioned / 5 closed = 0.2.
    let all_time = db.attention_report_at(None, NOW).unwrap();
    let ag = section(&all_time, "attention_groups");
    assert_eq!(count(ag, "open_total"), 4);
    assert_eq!(duration(ag, "oldest_open_age_secs"), Some(45 * DAY));
    assert_eq!(count(ag, "age_under_3d"), 1);
    assert_eq!(count(ag, "age_3d_to_7d"), 1);
    assert_eq!(count(ag, "age_7d_to_30d"), 1);
    assert_eq!(count(ag, "age_over_30d"), 1);
    assert_eq!(count(ag, "open_by_kind_source.followup.task_transcript"), 2);
    assert_eq!(count(ag, "open_by_kind_source.question.design_doc"), 1);
    assert_eq!(count(ag, "open_by_kind_source.followup.manual"), 1);
    assert_eq!(count(ag, "closed_total"), 5);
    assert_eq!(count(ag, "closed_actioned"), 1);
    assert_eq!(count(ag, "closed_dismissed"), 4);
    assert_eq!(share(ag, "acted_on_share"), (1, 5, Some(0.2)));

    // 7-day window: 1 actioned / 4 closed = 0.25, while open backlog stays 4.
    let seven_day = db.attention_report_at(Some(NOW - 7 * DAY), NOW).unwrap();
    let ag_7d = section(&seven_day, "attention_groups");
    assert_eq!(count(ag_7d, "open_total"), 4);
    assert_eq!(share(ag_7d, "acted_on_share"), (1, 4, Some(0.25)));
}

#[test]
fn engine_signals_reproduces_open_by_kind_older_than_7d_unregistered_and_stale_kinds() {
    let db = WorkDb::open(temp_db_path("attn-report-signals")).unwrap();
    let product = create_test_product_named(&db, "Signals");
    let task = create_test_chore_manual(&db, &product.id, "Signal target");
    let conn = db.connect().unwrap();

    let insert_sig = |id: &str, kind: &str, status: &str, created_at: i64, resolved_at: Option<i64>| {
        conn.execute(
            "INSERT INTO work_attention_items (
                 id, work_item_id, kind, status, title, body_markdown, created_at, resolved_at
             ) VALUES (?1, ?2, ?3, ?4, 'title', 'body', ?5, ?6)",
            params![
                id,
                task.id,
                kind,
                status,
                created_at.to_string(),
                resolved_at.map(|ts| ts.to_string()),
            ],
        )
        .unwrap();
    };

    // Unregistered kind open 10 days with no resolution -> both unregistered AND stale.
    insert_sig("sig_unreg_1", "legacy_unregistered_hold", "open", NOW - 10 * DAY, None);
    insert_sig("sig_unreg_2", "legacy_unregistered_hold", "open", NOW - 2 * DAY, None);

    // Registered HumanDecision kind open 12 days, last resolution was 40 days ago (>30d) -> stale!
    insert_sig(
        "sig_stale",
        CANDIDATE_REVIEW_STALLED_ATTENTION_KIND,
        "open",
        NOW - 12 * DAY,
        None,
    );
    insert_sig(
        "sig_stale_old_res",
        CANDIDATE_REVIEW_STALLED_ATTENTION_KIND,
        "resolved",
        NOW - 50 * DAY,
        Some(NOW - 40 * DAY),
    );

    // Registered kind open 9 days, BUT another row of that kind resolved 5 days ago -> NOT stale.
    insert_sig(
        "sig_active_clear",
        CHURN_GUARD_PARKED_ATTENTION_KIND,
        "open",
        NOW - 9 * DAY,
        None,
    );
    insert_sig(
        "sig_active_res",
        CHURN_GUARD_PARKED_ATTENTION_KIND,
        "resolved",
        NOW - 10 * DAY,
        Some(NOW - 5 * DAY),
    );

    // Registered kind open 2 days (not >7d) -> NOT stale.
    insert_sig(
        "sig_fresh",
        PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND,
        "open",
        NOW - 2 * DAY,
        None,
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let es = section(&report, "engine_signals");
    assert_eq!(count(es, "open_total"), 5);
    assert_eq!(count(es, "open_over_7d"), 3);
    assert_eq!(count(es, "unregistered_open_kinds_count"), 1);
    assert_eq!(text(es, "unregistered_open_kinds"), "legacy_unregistered_hold");
    assert_eq!(count(es, "stale_kinds_count"), 2);
    assert_eq!(
        text(es, "stale_kinds"),
        format!("{CANDIDATE_REVIEW_STALLED_ATTENTION_KIND}, legacy_unregistered_hold")
    );
    assert_eq!(count(es, "open_by_kind.legacy_unregistered_hold"), 2);
    assert!(
        value(es, "open_by_kind.legacy_unregistered_hold")
            .note
            .as_deref()
            .is_some_and(|n| n.contains("unregistered"))
    );
    assert_eq!(
        count(es, &format!("open_by_kind.{CANDIDATE_REVIEW_STALLED_ATTENTION_KIND}")),
        1
    );
    assert_eq!(
        count(es, &format!("open_by_kind.{CHURN_GUARD_PARKED_ATTENTION_KIND}")),
        1
    );
    assert_eq!(
        count(es, &format!("open_by_kind.{PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND}")),
        1
    );
}

#[test]
fn engine_signals_treats_accepted_attention_items_as_recently_resolved() {
    let db = WorkDb::open(temp_db_path("attn-report-signals-accepted")).unwrap();
    let product = create_test_product_named(&db, "Signals");
    let task = create_test_chore_manual(&db, &product.id, "Accepted signal target");
    let conn = db.connect().unwrap();

    // Open signal older than 7 days, paired with an accepted row of the same kind
    // whose `resolved_at` is inside the 30-day window -> must NOT be flagged stale.
    conn.execute(
        "INSERT INTO work_attention_items (
             id, work_item_id, kind, status, title, body_markdown, created_at, resolved_at
         ) VALUES ('sig_open_acc', ?1, ?2, 'open', 'title', 'body', ?3, NULL)",
        params![
            task.id,
            CANDIDATE_REVIEW_STALLED_ATTENTION_KIND,
            (NOW - 12 * DAY).to_string()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO work_attention_items (
             id, work_item_id, kind, status, title, body_markdown, created_at, resolved_at
         ) VALUES ('sig_accepted', ?1, ?2, 'accepted', 'title', 'body', ?3, ?4)",
        params![
            task.id,
            CANDIDATE_REVIEW_STALLED_ATTENTION_KIND,
            (NOW - 14 * DAY).to_string(),
            (NOW - 3 * DAY).to_string(),
        ],
    )
    .unwrap();
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let es = section(&report, "engine_signals");
    assert_eq!(count(es, "open_total"), 1);
    assert_eq!(count(es, "open_over_7d"), 1);
    assert_eq!(count(es, "stale_kinds_count"), 0);
    assert_eq!(text(es, "stale_kinds"), "none");
}

#[test]
fn automation_tasks_counts_unstarted_tasks_older_than_14d_across_automated_sources() {
    let db = WorkDb::open(temp_db_path("attn-report-auto-tasks")).unwrap();
    let product = create_test_product_named(&db, "Auto");
    let conn = db.connect().unwrap();

    let insert_task = |id: &str,
                       kind: &str,
                       status: &str,
                       created_at: i64,
                       created_via: &str,
                       source_automation_id: Option<&str>,
                       deleted_at: Option<i64>| {
        conn.execute(
            "INSERT INTO tasks (
                 id, product_id, kind, name, status, created_at, updated_at,
                 created_via, source_automation_id, deleted_at
             ) VALUES (?1, ?2, ?3, ?1, ?4, ?5, ?5, ?6, ?7, ?8)",
            params![
                id,
                product.id,
                kind,
                status,
                created_at.to_string(),
                created_via,
                source_automation_id,
                deleted_at.map(|ts| ts.to_string()),
            ],
        )
        .unwrap();
    };

    // Included (>= 14d, todo, unstarted, automated sources): 7 tasks across every automated source.
    insert_task(
        "t_auto",
        "chore",
        "todo",
        NOW - 15 * DAY,
        CREATED_VIA_ENGINE_AUTO,
        Some("auto_1"),
        None,
    );
    insert_task(
        "t_bg_prop",
        "chore",
        "todo",
        NOW - 20 * DAY,
        &format!("{CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX}prp_1"),
        None,
        None,
    );
    insert_task(
        "t_bg_bare",
        "chore",
        "todo",
        NOW - 14 * DAY,
        CREATED_VIA_BG_COORDINATOR,
        None,
        None,
    );
    insert_task(
        "t_engine_auto",
        "task",
        "todo",
        NOW - 16 * DAY,
        CREATED_VIA_ENGINE_AUTO,
        None,
        None,
    );
    insert_task(
        "t_deferred",
        "chore",
        "todo",
        NOW - 17 * DAY,
        &format!("{CREATED_VIA_DEFERRED_SCOPE_PREFIX}root:src:exec:p"),
        None,
        None,
    );
    insert_task(
        "t_boothby",
        "chore",
        "todo",
        NOW - 18 * DAY,
        &format!("{CREATED_VIA_BOOTHBY_PREFIX}pass_1"),
        None,
        None,
    );
    insert_task(
        "t_post_merge",
        "chore",
        "todo",
        NOW - 19 * DAY,
        &format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}prp_2"),
        None,
        None,
    );
    insert_task(
        "t_ext",
        "chore",
        "todo",
        NOW - 21 * DAY,
        CREATED_VIA_EXTERNAL_TRACKER_SYNC,
        None,
        None,
    );

    // Excluded cases:
    // 1. Human-created task old in todo.
    insert_task("t_human", "chore", "todo", NOW - 30 * DAY, CREATED_VIA_CLI, None, None);
    // 2. Automation task younger than 14d (counts in open_automation_tasks, not over 14d).
    insert_task(
        "t_fresh",
        "chore",
        "todo",
        NOW - 13 * DAY,
        CREATED_VIA_ENGINE_AUTO,
        Some("auto_1"),
        None,
    );
    // 3. Automation task that already started (has started_at on work_executions) and bounced back to todo.
    insert_task(
        "t_started",
        "chore",
        "todo",
        NOW - 20 * DAY,
        CREATED_VIA_ENGINE_AUTO,
        Some("auto_1"),
        None,
    );
    conn.execute(
        "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, started_at)
         VALUES ('exec_started', 't_started', 'chore_implementation', 'failed', 'git@example.com:test/repo.git', ?1, ?2)",
        params![(NOW - 19 * DAY).to_string(), (NOW - 19 * DAY + 10).to_string()],
    )
    .unwrap();
    // 4. Decision card item (bg_coordinator:followup_card:*) — not a task waiting to start.
    insert_task(
        "t_card",
        "chore",
        "todo",
        NOW - 20 * DAY,
        &format!("{CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX}prp_3"),
        None,
        None,
    );
    // 5. Revision item.
    insert_task(
        "t_rev",
        "revision",
        "todo",
        NOW - 20 * DAY,
        CREATED_VIA_ENGINE_AUTO,
        None,
        None,
    );
    // 6. Terminal / deleted automation tasks.
    insert_task(
        "t_done",
        "chore",
        "done",
        NOW - 20 * DAY,
        CREATED_VIA_ENGINE_AUTO,
        Some("auto_1"),
        None,
    );
    insert_task(
        "t_arch",
        "chore",
        "archived",
        NOW - 20 * DAY,
        CREATED_VIA_ENGINE_AUTO,
        Some("auto_1"),
        None,
    );
    insert_task(
        "t_del",
        "chore",
        "todo",
        NOW - 20 * DAY,
        CREATED_VIA_ENGINE_AUTO,
        Some("auto_1"),
        Some(NOW - DAY),
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let at = section(&report, "automation_tasks");
    assert_eq!(count(at, "not_started_over_14d"), 8);
    assert_eq!(count(at, "open_automation_tasks"), 10); // 8 + t_fresh + t_started
    assert_eq!(count(at, "not_started_over_14d_by_source.automation"), 1);
    assert_eq!(count(at, "not_started_over_14d_by_source.bg_coordinator"), 2);
    assert_eq!(count(at, "not_started_over_14d_by_source.engine_auto"), 1);
    assert_eq!(count(at, "not_started_over_14d_by_source.deferred_scope"), 1);
    assert_eq!(count(at, "not_started_over_14d_by_source.boothby"), 1);
    assert_eq!(count(at, "not_started_over_14d_by_source.pr_review_post_merge"), 1);
    assert_eq!(count(at, "not_started_over_14d_by_source.external_tracker_sync"), 1);
}

#[test]
fn reviewer_filter_disposition_bucket_autonomous_resolutions() {
    let db = WorkDb::open(temp_db_path("attn-report-gk-autonomous")).unwrap();
    let product = create_test_product_named(&db, "GK");
    let task = create_test_chore_manual(&db, &product.id, "Item");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_1",
        &task,
        GatekeeperTriggerKind::OperatorQuestion,
        ("resolved", Some(GatekeeperDisposition::Answered)),
        (NOW - 300, Some(NOW - 200)),
    );
    seed_gatekeeper_event(
        &conn,
        "gk_2",
        &task,
        GatekeeperTriggerKind::DeclaredBlocked,
        ("resolved", Some(GatekeeperDisposition::PushedBack)),
        (NOW - 300, Some(NOW - 200)),
    );
    seed_gatekeeper_event(
        &conn,
        "gk_3",
        &task,
        GatekeeperTriggerKind::LiveBlocked,
        ("resolved", Some(GatekeeperDisposition::ReBriefed)),
        (NOW - 300, Some(NOW - 200)),
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(count(bg, "terminal_events"), 3);
    assert_eq!(share(bg, "forward_raise_rate"), (0, 3, Some(0.0)));
    assert_eq!(share(bg, "fail_open_rate"), (0, 3, Some(0.0)));
    assert_eq!(count(bg, "trigger.operator_question.disposition.answered"), 1);
    assert_eq!(count(bg, "trigger.declared_blocked.disposition.pushed_back"), 1);
    assert_eq!(count(bg, "trigger.live_blocked.disposition.re_briefed"), 1);
}

#[test]
fn reviewer_filter_disposition_bucket_forwarded_and_raised_card() {
    let db = WorkDb::open(temp_db_path("attn-report-gk-fwd-raise")).unwrap();
    let product = create_test_product_named(&db, "GK");
    let task = create_test_chore_manual(&db, &product.id, "Item");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_1",
        &task,
        GatekeeperTriggerKind::OperatorQuestion,
        ("resolved", Some(GatekeeperDisposition::Forwarded)),
        (NOW - 300, Some(NOW - 200)),
    );
    seed_gatekeeper_event(
        &conn,
        "gk_2",
        &task,
        GatekeeperTriggerKind::OperatorQuestion,
        ("resolved", Some(GatekeeperDisposition::Answered)),
        (NOW - 300, Some(NOW - 200)),
    );
    seed_gatekeeper_event(
        &conn,
        "gk_3",
        &task,
        GatekeeperTriggerKind::CandidateReview,
        ("resolved", Some(GatekeeperDisposition::RaisedCard)),
        (NOW - 300, Some(NOW - 200)),
    );
    seed_gatekeeper_event(
        &conn,
        "gk_4",
        &task,
        GatekeeperTriggerKind::CandidateReview,
        ("resolved", Some(GatekeeperDisposition::Answered)),
        (NOW - 300, Some(NOW - 200)),
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(count(bg, "terminal_events"), 4);
    assert_eq!(share(bg, "forward_raise_rate"), (2, 4, Some(0.5)));
    assert_eq!(
        share(bg, "trigger.operator_question.forward_raise_rate"),
        (1, 2, Some(0.5))
    );
    assert_eq!(count(bg, "trigger.operator_question.disposition.forwarded"), 1);
    assert_eq!(
        share(bg, "trigger.candidate_review.forward_raise_rate"),
        (1, 2, Some(0.5))
    );
    assert_eq!(count(bg, "trigger.candidate_review.disposition.raised_card"), 1);
}

#[test]
fn reviewer_filter_disposition_bucket_judged() {
    let db = WorkDb::open(temp_db_path("attn-report-gk-judged")).unwrap();
    let product = create_test_product_named(&db, "GK");
    let task = create_test_chore_manual(&db, &product.id, "CI item");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_ci",
        &task,
        GatekeeperTriggerKind::CiAmbiguousClassification,
        ("resolved", Some(GatekeeperDisposition::Judged)),
        (NOW - 300, Some(NOW - 200)),
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(count(bg, "terminal_events"), 1);
    assert_eq!(count(bg, "trigger.ci_ambiguous_classification.disposition.judged"), 1);
    assert_eq!(
        share(bg, "trigger.ci_ambiguous_classification.forward_raise_rate"),
        (0, 1, Some(0.0))
    );
}

#[test]
fn reviewer_filter_disposition_bucket_superseded_by_operator() {
    let db = WorkDb::open(temp_db_path("attn-report-gk-superseded-op")).unwrap();
    let product = create_test_product_named(&db, "GK");
    let task = create_test_chore_manual(&db, &product.id, "Edited item");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_sup_op",
        &task,
        GatekeeperTriggerKind::OperatorQuestion,
        ("resolved", Some(GatekeeperDisposition::SupersededByOperator)),
        (NOW - 300, Some(NOW - 200)),
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(count(bg, "terminal_events"), 1);
    assert_eq!(
        count(bg, "trigger.operator_question.disposition.superseded_by_operator"),
        1
    );
    assert_eq!(count(bg, "owner_overrides.superseded_by_operator"), 1);
    assert_eq!(count(bg, "owner_overrides.total"), 1);
}

#[test]
fn reviewer_filter_disposition_bucket_superseded_by_newer_and_question_withdrawn() {
    let db = WorkDb::open(temp_db_path("attn-report-gk-superseded-newer")).unwrap();
    let product = create_test_product_named(&db, "GK");
    let task = create_test_chore_manual(&db, &product.id, "Withdrawn item");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_sup_new",
        &task,
        GatekeeperTriggerKind::OperatorQuestion,
        ("resolved", Some(GatekeeperDisposition::SupersededByNewerEvent)),
        (NOW - 300, Some(NOW - 200)),
    );
    seed_gatekeeper_event(
        &conn,
        "gk_qw",
        &task,
        GatekeeperTriggerKind::UnparkableQuestion,
        ("resolved", Some(GatekeeperDisposition::QuestionWithdrawn)),
        (NOW - 300, Some(NOW - 200)),
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(count(bg, "terminal_events"), 2);
    assert_eq!(
        count(bg, "trigger.operator_question.disposition.superseded_by_newer_event"),
        1
    );
    assert_eq!(
        count(bg, "trigger.unparkable_question.disposition.question_withdrawn"),
        1
    );
    assert_eq!(count(bg, "owner_overrides.total"), 0);
    assert_eq!(share(bg, "fail_open_rate"), (0, 2, Some(0.0)));
}

#[test]
fn reviewer_filter_disposition_bucket_passthrough_unavailable() {
    let db = WorkDb::open(temp_db_path("attn-report-gk-pt-unavail")).unwrap();
    let product = create_test_product_named(&db, "GK");
    let task = create_test_chore_manual(&db, &product.id, "Item");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_pt",
        &task,
        GatekeeperTriggerKind::OperatorQuestion,
        ("passthrough", Some(GatekeeperDisposition::PassthroughUnavailable)),
        (NOW - 300, Some(NOW - 200)),
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(share(bg, "fail_open_rate"), (1, 1, Some(1.0)));
    assert_eq!(count(bg, "passthrough.passthrough_unavailable"), 1);
    assert_eq!(
        count(bg, "trigger.operator_question.disposition.passthrough_unavailable"),
        1
    );
}

#[test]
fn reviewer_filter_disposition_bucket_passthrough_timeout() {
    let db = WorkDb::open(temp_db_path("attn-report-gk-pt-timeout")).unwrap();
    let product = create_test_product_named(&db, "GK");
    let task = create_test_chore_manual(&db, &product.id, "Item");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_pt",
        &task,
        GatekeeperTriggerKind::EffortEscalation,
        ("passthrough", Some(GatekeeperDisposition::PassthroughTimeout)),
        (NOW - 300, Some(NOW - 200)),
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(share(bg, "fail_open_rate"), (1, 1, Some(1.0)));
    assert_eq!(count(bg, "passthrough.passthrough_timeout"), 1);
    assert_eq!(
        count(bg, "trigger.effort_escalation.disposition.passthrough_timeout"),
        1
    );
}

#[test]
fn reviewer_filter_disposition_bucket_passthrough_loop_cap() {
    let db = WorkDb::open(temp_db_path("attn-report-gk-pt-loop")).unwrap();
    let product = create_test_product_named(&db, "GK");
    let task = create_test_chore_manual(&db, &product.id, "Item");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_pt",
        &task,
        GatekeeperTriggerKind::OperatorQuestion,
        ("passthrough", Some(GatekeeperDisposition::PassthroughLoopCap)),
        (NOW - 300, Some(NOW - 200)),
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(share(bg, "fail_open_rate"), (1, 1, Some(1.0)));
    assert_eq!(count(bg, "passthrough.passthrough_loop_cap"), 1);
    assert_eq!(
        count(bg, "trigger.operator_question.disposition.passthrough_loop_cap"),
        1
    );
}

#[test]
fn reviewer_filter_disposition_bucket_passthrough_rate_limit() {
    let db = WorkDb::open(temp_db_path("attn-report-gk-pt-rate")).unwrap();
    let product = create_test_product_named(&db, "GK");
    let task = create_test_chore_manual(&db, &product.id, "Item");
    let conn = db.connect().unwrap();
    seed_gatekeeper_event(
        &conn,
        "gk_pt",
        &task,
        GatekeeperTriggerKind::DeferredScope,
        ("passthrough", Some(GatekeeperDisposition::PassthroughRateLimit)),
        (NOW - 300, Some(NOW - 200)),
    );
    drop(conn);

    let report = db.attention_report_at(None, NOW).unwrap();
    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(share(bg, "fail_open_rate"), (1, 1, Some(1.0)));
    assert_eq!(count(bg, "passthrough.passthrough_rate_limit"), 1);
    assert_eq!(
        count(bg, "trigger.deferred_scope.disposition.passthrough_rate_limit"),
        1
    );
}

#[test]
fn reviewer_filter_candidate_owner_overrides_and_window_scoping() {
    let db = WorkDb::open(temp_db_path("attn-report-gk-cand-overrides")).unwrap();
    let product = create_test_product_named(&db, "Candidates");
    let accepted_task_1 = create_test_chore_manual(&db, &product.id, "Accepted override");
    let accepted_task_2 = create_test_chore_manual(&db, &product.id, "Accepted kept");
    let dup_task = create_test_chore_manual(&db, &product.id, "Duplicate task");
    let conn = db.connect().unwrap();

    let seed_cand = |id: &str,
                     state: &str,
                     verdict: &str,
                     accepted_task_id: Option<&str>,
                     closure_reason: Option<&str>,
                     owner_final: i64,
                     updated_at: i64| {
        conn.execute(
            "INSERT INTO candidate_tasks (
                 id, product_id, name, description, rationale, state,
                 accepted_task_id, closure_reason, owner_final, created_at, updated_at
             ) VALUES (?1, ?2, ?1, 'desc', 'rationale', ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                id,
                product.id,
                state,
                accepted_task_id,
                closure_reason,
                owner_final,
                updated_at.to_string(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO candidate_reviews (candidate_id, verdict, decided_at)
             VALUES (?1, ?2, ?3)",
            params![id, verdict, (updated_at - 100).to_string()],
        )
        .unwrap();
    };

    // 1. Owner accepted after reviewer REJECT (override, in window).
    seed_cand(
        "cand_acc_rej",
        "accepted",
        "REJECT",
        Some(&accepted_task_1.id),
        None,
        1,
        NOW - DAY,
    );
    // 2. Owner rejected after reviewer KEEP (override, in window).
    seed_cand("cand_rej_keep", "rejected", "KEEP", None, None, 1, NOW - 2 * DAY);
    // 3. Owner restored after reviewer REJECT (override, in window).
    seed_cand("cand_res_rej", "unreviewed", "REJECT", None, None, 1, NOW - 3 * DAY);
    // 4. Older override outside 7d window.
    seed_cand("cand_old_override", "rejected", "KEEP", None, None, 1, NOW - 20 * DAY);

    // Non-overrides (must NOT count):
    // 5. Owner accepted after reviewer KEEP (agrees with KEEP).
    seed_cand(
        "cand_acc_keep",
        "accepted",
        "KEEP",
        Some(&accepted_task_2.id),
        None,
        1,
        NOW - DAY,
    );
    // 6. Automatic duplicate closure on a KEEP candidate (not an owner override).
    seed_cand(
        "cand_auto_dup",
        "rejected",
        "KEEP",
        None,
        Some("duplicate_task"),
        0,
        NOW - DAY,
    );
    conn.execute(
        "UPDATE candidate_tasks SET duplicate_task_id = ?2 WHERE id = ?1",
        params!["cand_auto_dup", dup_task.id],
    )
    .unwrap();
    // 7. Non-owner scope retirement on a KEEP candidate (`owner_final = 0`).
    seed_cand("cand_scope_retired", "rejected", "KEEP", None, None, 0, NOW - DAY);
    // 8. Reviewer RAISE answered by owner (reviewer deferred to owner, did not decide).
    seed_cand("cand_raise", "rejected", "RAISE", None, None, 1, NOW - DAY);

    // Also add 1 SupersededByOperator event in window + 1 active queued event (must not count in terminal).
    seed_gatekeeper_event(
        &conn,
        "gk_sup",
        &accepted_task_1,
        GatekeeperTriggerKind::OperatorQuestion,
        ("resolved", Some(GatekeeperDisposition::SupersededByOperator)),
        (NOW - 2 * DAY, Some(NOW - 2 * DAY + 10)),
    );
    seed_gatekeeper_event(
        &conn,
        "gk_active",
        &accepted_task_2,
        GatekeeperTriggerKind::OperatorQuestion,
        ("queued", None),
        (NOW - 60, None),
    );
    drop(conn);

    // All-time: 1 superseded_by_operator + 4 candidate overrides = 5 total.
    let all_time = db.attention_report_at(None, NOW).unwrap();
    let bg = section(&all_time, "background_reviewer_filter");
    assert_eq!(count(bg, "terminal_events"), 1);
    assert_eq!(count(bg, "active_events"), 1);
    assert_eq!(count(bg, "owner_overrides.superseded_by_operator"), 1);
    assert_eq!(count(bg, "owner_overrides.candidate_accepted_after_reject"), 1);
    assert_eq!(count(bg, "owner_overrides.candidate_rejected_after_keep"), 2);
    assert_eq!(count(bg, "owner_overrides.candidate_restored_after_reject"), 1);
    assert_eq!(count(bg, "owner_overrides.candidate_overrides"), 4);
    assert_eq!(count(bg, "owner_overrides.total"), 5);

    // 7-day window: excludes cand_old_override -> 3 candidate overrides + 1 superseded = 4 total.
    let seven_day = db.attention_report_at(Some(NOW - 7 * DAY), NOW).unwrap();
    let bg_7d = section(&seven_day, "background_reviewer_filter");
    assert_eq!(count(bg_7d, "owner_overrides.candidate_overrides"), 3);
    assert_eq!(count(bg_7d, "owner_overrides.total"), 4);
    assert_eq!(count(bg_7d, "active_events"), 1);
}

#[test]
fn reviewer_filter_candidate_overrides_survive_restore_clearing_candidate_reviews() {
    use boss_protocol::{CandidateRejectReason, CandidateReviewVerdict, GatekeeperResolution};

    let db = WorkDb::open(temp_db_path("attn-report-gk-cand-e2e")).unwrap();
    let product = create_test_product_named(&db, "CandidateE2E");
    let origin_restore = create_test_chore_manual(&db, &product.id, "Origin restore");
    let origin_accept = create_test_chore_manual(&db, &product.id, "Origin accept");
    let origin_reject_keep = create_test_chore_manual(&db, &product.id, "Origin reject keep");
    let origin_accept_keep = create_test_chore_manual(&db, &product.id, "Origin accept keep");
    db.set_bg_coordinator_available(true).unwrap();

    let intake = |source_key: &str, origin_id: &str, name: &str| match db
        .intake_candidate(
            &crate::CandidateIntake::builder()
                .source_key(source_key)
                .work_item_id(origin_id)
                .name(name)
                .description(format!("Description for {name}"))
                .rationale("Found during work")
                .build(),
        )
        .unwrap()
    {
        crate::CandidateIntakeOutcome::Created(id) => id,
        other => panic!("expected created candidate, got {other:?}"),
    };

    let cand_restored = intake("deferred-scope:e2e-restore", &origin_restore.id, "Restore after reject");
    let cand_accepted = intake("deferred-scope:e2e-accept", &origin_accept.id, "Accept after reject");
    let cand_rej_keep = intake(
        "deferred-scope:e2e-rej-keep",
        &origin_reject_keep.id,
        "Reject after keep",
    );
    let cand_acc_keep = intake(
        "deferred-scope:e2e-acc-keep",
        &origin_accept_keep.id,
        "Accept after keep",
    );

    db.enqueue_candidate_reviews().unwrap();

    let resolve_review = |origin_id: &str, verdict: CandidateReviewVerdict, reason: Option<CandidateRejectReason>| {
        let event = db.get_active_gatekeeper_event_for_item(origin_id).unwrap().unwrap();
        db.mark_gatekeeper_event_evaluating(&event.id, Some("reviewer"))
            .unwrap()
            .unwrap();
        let binding = crate::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "reviewer".into(),
        };
        db.resolve_gatekeeper_event(
            &binding,
            "Reviewer decision",
            GatekeeperResolution::CandidateReview {
                verdict,
                reason,
                question: None,
            },
        )
        .unwrap();
    };

    resolve_review(
        &origin_restore.id,
        CandidateReviewVerdict::Reject,
        Some(CandidateRejectReason::TooSmall),
    );
    resolve_review(
        &origin_accept.id,
        CandidateReviewVerdict::Reject,
        Some(CandidateRejectReason::NotActionable),
    );
    resolve_review(&origin_reject_keep.id, CandidateReviewVerdict::Keep, None);
    resolve_review(&origin_accept_keep.id, CandidateReviewVerdict::Keep, None);

    // Owner restores cand_restored (deletes candidate_reviews row, sets owner_final = 1).
    db.restore_candidate(&cand_restored).unwrap();
    // Owner restores and accepts cand_accepted (candidate_reviews stays absent).
    db.restore_candidate(&cand_accepted).unwrap();
    db.accept_candidate(&cand_accepted, "human", true).unwrap();
    // Owner rejects reviewer-KEEP cand_rej_keep.
    db.reject_candidate(&cand_rej_keep, Some(CandidateRejectReason::TooSmall))
        .unwrap();
    // Owner agrees with reviewer-KEEP cand_acc_keep (must NOT count as override).
    db.accept_candidate(&cand_acc_keep, "human", true).unwrap();

    let report = db.attention_report(None).unwrap();
    let bg = section(&report, "background_reviewer_filter");
    assert_eq!(count(bg, "terminal_events"), 4);
    assert_eq!(count(bg, "owner_overrides.candidate_restored_after_reject"), 1);
    assert_eq!(count(bg, "owner_overrides.candidate_accepted_after_reject"), 1);
    assert_eq!(count(bg, "owner_overrides.candidate_rejected_after_keep"), 1);
    assert_eq!(count(bg, "owner_overrides.candidate_overrides"), 3);
    assert_eq!(count(bg, "owner_overrides.total"), 3);
}

#[test]
fn escalations_section_counts_outcomes_refusal_reasons_weekly_buckets_and_windowing() {
    let db = WorkDb::open(temp_db_path("attn-report-escalations")).unwrap();
    // 2026-12-14T00:00:00Z is Monday (week 2026-12-14); 7 days earlier is 2026-12-07.
    let week_curr_mon: i64 = 1_797_206_400;
    assert_eq!(
        &boss_engine_utils::iso8601::format_epoch_iso8601(week_curr_mon)[..10],
        "2026-12-14"
    );
    let week_prev_mon = week_curr_mon - 7 * DAY;
    assert_eq!(
        &boss_engine_utils::iso8601::format_epoch_iso8601(week_prev_mon)[..10],
        "2026-12-07"
    );

    let infra = boss_protocol::EngineCondition::builder()
        .kind(boss_protocol::ConditionKind::InfrastructureUnreachable)
        .scope(boss_protocol::ConditionScope::Queue(
            "infrastructure:host-a:https://exec.test".into(),
        ))
        .since_epoch_s(week_prev_mon)
        .last_seen_epoch_s(week_prev_mon + 3600)
        .evidence("2 work items waiting on host-a")
        .recommended_handling("Inspect network probes")
        .fleet_evidence(boss_protocol::FleetConditionEvidence::InfrastructureUnreachable {
            host_id: "host-a".into(),
            endpoint: "https://exec.test".into(),
            waiting_items: 2,
        })
        .build();
    db.reconcile_fleet_episodes(std::slice::from_ref(&infra), true, week_prev_mon + 600)
        .unwrap();
    let ep_id = db.list_fleet_episodes(true).unwrap()[0].id.clone();
    db.claim_fleet_review(&ep_id, "tok_report").unwrap().unwrap();
    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: ep_id.clone(),
        spawn_token: "tok_report".into(),
    };
    let missing_binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: "fleet_missing".into(),
        spawn_token: "tok_report".into(),
    };

    // Week 2026-12-07: 1 would-have-fired + 1 persistence refusal + 1 delivered row.
    db.request_fleet_escalation(
        &binding,
        &ep_id,
        "Too early",
        std::slice::from_ref(&infra),
        true,
        week_prev_mon + 1_000,
    )
    .unwrap();
    db.request_fleet_escalation(
        &binding,
        &ep_id,
        "Persisted 30m",
        std::slice::from_ref(&infra),
        true,
        week_prev_mon + 2_000,
    )
    .unwrap();
    let cond_json = serde_json::to_string(&infra).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO fleet_escalations
             (id, episode_id, condition_kind, scope_json, condition_json, reviewer_note, source, status, requested_at, delivered_at)
             VALUES ('esc_deliv', ?1, 'infrastructure_unreachable', '{}', ?2, 'Delivered', 'reviewer', 'delivered', ?3, ?3)",
            params![ep_id, cond_json, week_prev_mon + 30_000],
        )
        .unwrap();

    // Week 2026-12-14: 1 would-have-fired + 1 dedup refusal + 1 unknown-episode refusal.
    db.request_fleet_escalation(
        &binding,
        &ep_id,
        "Still active next week",
        std::slice::from_ref(&infra),
        true,
        week_curr_mon + 3_600,
    )
    .unwrap();
    db.request_fleet_escalation(
        &binding,
        &ep_id,
        "Duplicate within 6h",
        std::slice::from_ref(&infra),
        true,
        week_curr_mon + 4_000,
    )
    .unwrap();
    db.request_fleet_escalation(
        &missing_binding,
        "fleet_missing",
        "Bad id",
        &[infra],
        true,
        week_curr_mon + 4_100,
    )
    .unwrap();

    // All-time report checks totals, refusal breakdown, and both UTC week buckets.
    let report = db.attention_report_at(None, week_curr_mon + 86_400).unwrap();
    let esc = section(&report, "escalations");
    assert_eq!(count(esc, "requested"), 6);
    assert_eq!(count(esc, "would_have_fired"), 2);
    assert_eq!(count(esc, "delivered"), 1);
    assert_eq!(count(esc, "withdrawn"), 0);
    assert_eq!(count(esc, "refused"), 3);
    assert_eq!(count(esc, "refused.persistence_floor_unmet"), 1);
    assert_eq!(count(esc, "refused.episode_already_escalated"), 1);
    assert_eq!(count(esc, "refused.episode_not_found"), 1);
    assert_eq!(count(esc, "refused.rate_cap_24h"), 0);

    assert_eq!(count(esc, "week.2026-12-14.requested"), 3);
    assert_eq!(count(esc, "week.2026-12-14.would_have_fired"), 1);
    assert_eq!(count(esc, "week.2026-12-14.delivered"), 0);
    assert_eq!(count(esc, "week.2026-12-14.refused"), 2);
    assert_eq!(count(esc, "week.2026-12-14.refused.episode_already_escalated"), 1);
    assert_eq!(count(esc, "week.2026-12-14.refused.episode_not_found"), 1);

    assert_eq!(count(esc, "week.2026-12-07.requested"), 3);
    assert_eq!(count(esc, "week.2026-12-07.would_have_fired"), 1);
    assert_eq!(count(esc, "week.2026-12-07.delivered"), 1);
    assert_eq!(count(esc, "week.2026-12-07.refused"), 1);
    assert_eq!(count(esc, "week.2026-12-07.refused.persistence_floor_unmet"), 1);

    // Windowed report starting at 2026-12-14 excludes the prior week cleanly.
    let windowed = db
        .attention_report_at(Some(week_curr_mon), week_curr_mon + 86_400)
        .unwrap();
    let w_esc = section(&windowed, "escalations");
    assert_eq!(count(w_esc, "requested"), 3);
    assert_eq!(count(w_esc, "would_have_fired"), 1);
    assert_eq!(count(w_esc, "delivered"), 0);
    assert_eq!(count(w_esc, "refused"), 2);
    assert!(
        !w_esc.values.iter().any(|v| v.key.starts_with("week.2026-12-07.")),
        "prior week must be excluded by since_epoch_s"
    );
}
