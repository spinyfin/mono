use boss_protocol::{ReviewClassification, ReviewProfile};
use rusqlite::params;

use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use crate::{ExecutionLaunchRecord, WorkDb};

const DAY: i64 = 24 * 60 * 60;

fn sql(db: &WorkDb, statement: &str, params: impl rusqlite::Params) {
    db.connect().unwrap().execute(statement, params).unwrap();
}

fn launch(db: &WorkDb, execution_id: &str) {
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(execution_id)
            .driver("claude")
            .model("model")
            .build(),
    )
    .unwrap();
}

/// A launched family named `name` that merged at `merged_at`, with a review
/// batch recording `files` (no batch when `files` is empty). Returns its root
/// and first execution.
fn family(db: &WorkDb, product: &str, name: &str, merged_at: i64, files: &[&str]) -> (String, String) {
    let root = create_test_chore(db, product, name).id;
    let execution = create_ready_chore_execution(db, &root).id;
    launch(db, &execution);
    sql(db, "UPDATE tasks SET pr_url='https://x/pull/1' WHERE id=?1", [&root]);
    sql(
        db,
        "UPDATE pr_family_outcomes SET merged_at=?2 WHERE work_item_id=?1",
        params![root, merged_at.to_string()],
    );
    if !files.is_empty() {
        batch(db, &format!("pre-{root}"), &root, "pre_merge", files);
    }
    (root, execution)
}

fn batch(db: &WorkDb, id: &str, root: &str, phase: &str, files: &[&str]) {
    let classification = ReviewClassification::builder()
        .changed_files(files.iter().map(|file| (*file).to_owned()).collect())
        .complexity_flags(Vec::new())
        .has_production_code(true)
        .metadata_missing(Vec::new())
        .production_languages(Vec::new())
        .profile(ReviewProfile::Standard)
        .subsystem_buckets(Vec::new())
        .build();
    sql(
        db,
        "INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase,
                                        pr_number, pr_url, status, target_sha, updated_at)
         VALUES (?1, ?2, 'base', ?3, '1', ?4, 1, 'https://x/pull/1', 'completed', 'head', '1')",
        params![id, root, serde_json::to_string(&classification).unwrap(), phase],
    );
}

/// An accepted post-merge verdict with one finding per entry of `severities`.
fn post_merge_verdict(db: &WorkDb, root: &str, execution: &str, severities: &[&str]) {
    let id = format!("post-{root}");
    batch(db, &id, root, "post_merge", &["a.rs"]);
    let findings: Vec<_> = severities
        .iter()
        .enumerate()
        .map(|(index, severity)| {
            serde_json::json!({
                "id": format!("C{index}"), "severity": severity, "category": "correctness",
                "confidence": "high", "file": "a.rs", "title": "t", "detail": "d", "sources": ["claude"],
            })
        })
        .collect();
    let payload = serde_json::json!({
        "batch_id": id,
        "verdict": {
            "batch_id": id, "pr_url": "https://x/pull/1", "target_sha": "head", "phase": "post_merge",
            "summary": "s", "revision_warranted": true, "findings": findings, "contradictions": [],
        },
    });
    sql(
        db,
        "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, created_at)
         VALUES (?1, ?2, ?3, 'review_verdict', ?4, ?1, '1')",
        params![id, execution, root, payload.to_string()],
    );
    sql(
        db,
        "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, findings_count, gate_outcome, created_at,
                                         batch_id, proposal_id)
         VALUES (?1, ?2, ?3, ?4, ?5, '1', ?1, ?1)",
        params![
            id,
            execution,
            root,
            severities.len() as i64,
            crate::review_verdicts::INFORMATIVE_GATE_OUTCOMES[0],
        ],
    );
}

/// Give the family a CI-fix revision launched at `at`.
fn ci_fix(db: &WorkDb, product: &str, root: &str, at: i64) {
    let revision = create_test_chore(db, product, format!("fix ci of {root}")).id;
    sql(
        db,
        "UPDATE tasks SET kind='revision', parent_task_id=?2, created_via='ci-fix:1' WHERE id=?1",
        params![revision, root],
    );
    let execution = create_ready_chore_execution(db, &revision).id;
    launch(db, &execution);
    sql(
        db,
        "UPDATE work_executions SET created_at=?2, started_at=?2 WHERE id=?1",
        params![execution, at.to_string()],
    );
}

fn signals(db: &WorkDb, root: &str) -> (Option<u64>, Option<bool>) {
    let (records, _) = db.experiment_comparison_records("any", None, None).unwrap();
    let record = records.iter().find(|record| record.family_root == root).unwrap();
    (record.post_merge_high_findings, record.followup_fix)
}

#[test]
fn a_revert_or_later_ci_fix_on_the_same_files_within_the_window_is_an_escape() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let at = 100 * DAY;
    let (reverted, _) = family(&db, &product, "one", at, &["a.rs"]);
    family(&db, &product, "Revert \"one\"", at + DAY, &["a.rs"]);
    let (repaired, _) = family(&db, &product, "two", at, &["b.rs"]);
    let (repair, _) = family(&db, &product, "repair two", at + 2 * DAY, &["b.rs"]);
    ci_fix(&db, &product, &repair, at + DAY);
    // Same files but an ordinary change, a revert of other files, and a revert
    // past the window: none of these is an escape.
    let (kept, _) = family(&db, &product, "three", at, &["c.rs"]);
    family(&db, &product, "extend three", at + DAY, &["c.rs"]);
    family(&db, &product, "revert other", at + DAY, &["other.rs"]);
    family(&db, &product, "revert three", at + 8 * DAY, &["c.rs"]);
    let (no_files, _) = family(&db, &product, "no files", at, &[]);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let (open_window, _) = family(&db, &product, "fresh", now, &["d.rs"]);

    assert_eq!(signals(&db, &reverted).1, Some(true));
    assert_eq!(signals(&db, &repaired).1, Some(true));
    assert_eq!(signals(&db, &kept).1, Some(false));
    assert_eq!(signals(&db, &no_files).1, None);
    assert_eq!(signals(&db, &open_window).1, None);
}

#[test]
fn post_merge_high_findings_are_counted_only_where_a_verdict_is_readable() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let (high, execution) = family(&db, &product, "high", DAY, &["a.rs"]);
    post_merge_verdict(&db, &high, &execution, &["critical", "high", "medium"]);
    let (low, execution) = family(&db, &product, "low", DAY, &["b.rs"]);
    post_merge_verdict(&db, &low, &execution, &["low"]);
    let (unreviewed, _) = family(&db, &product, "unreviewed", DAY, &["c.rs"]);

    assert_eq!(signals(&db, &high).0, Some(2));
    assert_eq!(signals(&db, &low).0, Some(0));
    assert_eq!(signals(&db, &unreviewed).0, None);
}
