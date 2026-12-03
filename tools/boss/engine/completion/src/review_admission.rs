//! Shared explicit and un-park review admission.
use boss_work_db::{PrStateChecker, ReviewBatchDispatch, WorkDb, WorkExecution};

/// The `gh pr view` fields admission reads: `state` for the open check, and the
/// rest as the input of `review_batch_input_from_metadata`. Every caller of
/// [`admit_review`] fetches exactly these.
const REVIEW_ADMISSION_FIELDS: &str = "state,baseRefOid,headRefOid,files,additions,deletions";

/// Fetch the PR metadata [`admit_review`] needs for `url`.
pub async fn fetch_review_admission_metadata(url: String) -> anyhow::Result<serde_json::Value> {
    boss_github::pr_files::fetch_pr_view_json(&url, REVIEW_ADMISSION_FIELDS).await
}

/// Admission preserves the batch outcome so each caller can report it in its
/// own interface. Database admission rechecks parking in its write transaction.
pub enum ReviewAdmission {
    Legacy(Box<WorkExecution>),
    Batch(Box<ReviewBatchDispatch>),
}

/// Start a review using the configured pipeline and a shared parking guard.
/// The metadata callback keeps GitHub access injectable for callers' tests.
pub async fn admit_review<F, Fut>(
    db: &WorkDb,
    work_item_id: &str,
    pr_url: Option<&str>,
    pool: Option<usize>,
    pr_checker: &dyn PrStateChecker,
    fetch_metadata: F,
) -> anyhow::Result<ReviewAdmission>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<serde_json::Value>>,
{
    admit_review_with_mode(
        db,
        work_item_id,
        pr_url,
        pool,
        boss_observation_contracts::DeltaRereviewDecision::default(),
        pr_checker,
        fetch_metadata,
    )
    .await
}

/// Start a review using the configured pipeline, carrying the admission-time
/// `delta_rereview` decision (batch shape + persisted arm).
pub async fn admit_review_with_mode<F, Fut>(
    db: &WorkDb,
    work_item_id: &str,
    pr_url: Option<&str>,
    pool: Option<usize>,
    decision: boss_observation_contracts::DeltaRereviewDecision,
    pr_checker: &dyn PrStateChecker,
    fetch_metadata: F,
) -> anyhow::Result<ReviewAdmission>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<serde_json::Value>>,
{
    db.refuse_if_parked(work_item_id)?;
    let Some(pool) = pool else {
        return db
            .request_explicit_pr_review(work_item_id, pr_checker)
            .map(|execution| ReviewAdmission::Legacy(Box::new(execution)));
    };
    let pr_url = pr_url.ok_or_else(|| anyhow::anyhow!("task has no PR URL"))?;
    let metadata = fetch_metadata(pr_url.to_owned())
        .await
        .map_err(|err| anyhow::anyhow!("cannot start review batch: PR metadata unavailable: {err}"))?;
    match metadata.get("state").and_then(serde_json::Value::as_str) {
        Some("OPEN") => {}
        Some(state) => anyhow::bail!("cannot start review batch: PR is {state}"),
        None => anyhow::bail!("cannot start review batch: PR metadata omitted open state"),
    }
    let mut input = crate::review_batch_input_from_metadata(db, work_item_id, pr_url, metadata)?;
    input.single_reviewer_light = decision.single_reviewer_light;
    input.delta_rereview_arm = decision.arm;
    db.request_pre_merge_review_batch_for_pool(input, pool)
        .map(|dispatch| ReviewAdmission::Batch(Box::new(dispatch)))
}
