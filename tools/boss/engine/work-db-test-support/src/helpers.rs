//! Wrappers over production [`WorkDb`] APIs used by storage tests.

use boss_protocol::QueueCiEvidence;
use boss_work_db::{
    CiRemediation, DriverCredentialsUnavailable, PrStateChecker, ReviewVerdictObservation, WorkDb, drop_views,
    migrate_views, queue_ci_evidence,
};

/// Record a host credential hold without an owning execution.
pub fn record_driver_credential_failure(db: &WorkDb, failure: &DriverCredentialsUnavailable) -> anyhow::Result<()> {
    db.record_driver_credential_failure(failure)
}

/// Change a fixture's schema with the same dependent-view lifecycle as startup
/// migrations. This also supports deliberately hiding a table to test read
/// failures, then restoring it without leaving invalid view definitions.
pub fn execute_schema_change(db: &WorkDb, sql: &str) -> anyhow::Result<()> {
    let conn = db.connect()?;
    drop_views(&conn)?;
    conn.execute_batch(sql)?;
    migrate_views(&conn)
}

/// Run a synchronization callback while holding the database connection.
/// The callback must not call another operation on this database.
pub fn with_connection_held(db: &WorkDb, callback: impl FnOnce()) {
    let _connection = db.connect().expect("hold fixture connection");
    callback();
}

/// Exercise the same queue evidence gate used by proposal submission.
pub fn validate_queue_ci_evidence(attempt: &CiRemediation, evidence: Option<&QueueCiEvidence>) -> anyhow::Result<()> {
    queue_ci_evidence::validate(attempt, evidence)
}

/// Inspect the classification used by queue evidence validation.
pub fn is_lint_check(name: &str) -> bool {
    queue_ci_evidence::is_lint_check(name)
}

/// Count all versions, including unpublished or orphaned rows, for rollback assertions.
pub fn review_guide_version_count(db: &WorkDb) -> i64 {
    db.connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM pr_review_guide_versions", [], |row| row.get(0))
        .unwrap()
}

/// Read the lease bit that has no public run projection.
pub fn persona_lease_active(db: &WorkDb, run_id: &str) -> bool {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT persona_lease_active FROM work_runs WHERE id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .unwrap()
}

/// Read the capture failure retained until an artifact has been recovered.
pub fn source_capture_error(db: &WorkDb, pr_url: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT last_capture_error FROM pr_review_guide_source_series WHERE canonical_pr_url = ?1",
            [pr_url],
            |row| row.get(0),
        )
        .unwrap()
}

/// Submit an intentionally incomplete observation to exercise the publication fence.
pub fn apply_review_verdict_without_freshness(
    db: &WorkDb,
    proposal_id: &str,
    checker: &dyn PrStateChecker,
) -> anyhow::Result<Option<String>> {
    db.apply_observed_review_verdict_proposal(
        proposal_id,
        checker,
        ReviewVerdictObservation {
            inputs: db.review_verdict_comparison(proposal_id)?,
            head_observation_generation: 0,
            freshness: None,
            deletions: Some(vec![]),
            severity_gate_bar: Default::default(),
            post_merge_pr_metadata_followup_completion: true,
        },
    )
}

/// Inspect whether an automatic guide update is held by a writing revision.
pub fn guide_update_has_active_writer(db: &WorkDb, attempt: &str) -> bool {
    boss_work_db::chain_has_active_writer(&db.connect().unwrap(), attempt).unwrap()
}

/// Exercise the orphan-remediation transaction without the service observation.
pub fn tombstone_orphaned_remediation(db: &WorkDb, task: &str) {
    db.test_tombstone_orphaned_remediation(task).unwrap();
}
