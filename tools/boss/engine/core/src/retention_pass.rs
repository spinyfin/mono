//! Serialization and on-demand dispatch for retention passes.
//!
//! Each pass touches the same rows, blobs, and home directories, so an
//! operator-requested pass must not overlap any hourly pass. One
//! process-wide lock covers all five targets; the passes are short and
//! hourly, so serializing them is cheaper than reasoning about every pair.

use std::future::Future;
use std::time::Duration;

use boss_engine_attachments::{AttachmentRetentionPolicy, AttachmentStore};
use boss_engine_driver_home_retention::RetentionPolicy as HomeRetentionPolicy;
use boss_engine_storage_values::retention_pass::{RetentionPassPolicy, RetentionPassReport, RetentionPassTarget};
use tokio::sync::Mutex;

use crate::work::{
    DEFAULT_RETENTION_KEEP_PER_WORK_ITEM, DEFAULT_RETENTION_MAX_AGE_SECS, ExecutionRetentionPolicy, WorkDb,
};

static RETENTION_PASS_LOCK: Mutex<()> = Mutex::const_new(());

/// Run `pass` while holding the engine's retention lock.
pub async fn run_serialized<T>(pass: impl Future<Output = T>) -> T {
    let _guard = RETENTION_PASS_LOCK.lock().await;
    pass.await
}

/// Run one on-demand pass under the retention lock. `policy` absent means the
/// policy the hourly pass for `target` uses.
pub async fn dispatch(
    work_db: &WorkDb,
    attachment_store: &AttachmentStore,
    target: RetentionPassTarget,
    policy: Option<RetentionPassPolicy>,
    dry_run: bool,
) -> anyhow::Result<RetentionPassReport> {
    run_serialized(async {
        match target {
            RetentionPassTarget::Executions => run_executions(work_db, policy, dry_run),
            RetentionPassTarget::Attachments => Ok(run_attachments(work_db, attachment_store, policy, dry_run).await),
            RetentionPassTarget::CodexHomes => {
                run_harness(work_db, crate::driver::HARNESS_CODEX, policy, dry_run).await
            }
            RetentionPassTarget::GrokHomes => run_harness(work_db, crate::driver::HARNESS_GROK, policy, dry_run).await,
            RetentionPassTarget::AgyHomes => run_harness(work_db, crate::driver::HARNESS_AGY, policy, dry_run).await,
        }
    })
    .await
}

fn run_executions(
    work_db: &WorkDb,
    policy: Option<RetentionPassPolicy>,
    dry_run: bool,
) -> anyhow::Result<RetentionPassReport> {
    let policy = match policy {
        Some(policy) => ExecutionRetentionPolicy {
            max_age_secs: policy.max_age_secs,
            keep_per_work_item: policy.keep_per_work_item,
        },
        None => ExecutionRetentionPolicy {
            max_age_secs: DEFAULT_RETENTION_MAX_AGE_SECS,
            keep_per_work_item: DEFAULT_RETENTION_KEEP_PER_WORK_ITEM,
        },
    };
    let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
    let outcome = work_db.prune_terminal_executions(policy, now_epoch, dry_run)?;
    Ok(RetentionPassReport {
        deleted: outcome.deleted,
        driver_homes_reclaimed: outcome.driver_homes_reclaimed,
        ..RetentionPassReport::default()
    })
}

async fn run_attachments(
    work_db: &WorkDb,
    store: &AttachmentStore,
    policy: Option<RetentionPassPolicy>,
    dry_run: bool,
) -> RetentionPassReport {
    let policy = match policy {
        Some(policy) => AttachmentRetentionPolicy::new(duration_from_secs(policy.max_age_secs), policy.max_total_bytes),
        None => AttachmentRetentionPolicy::default(),
    };
    let outcome = crate::attachment_retention_sweep::run_one_pass_with_policy(work_db, store, &policy, dry_run).await;
    RetentionPassReport {
        scanned: outcome.scanned,
        reclaimed_rows: outcome.reclaimed_rows,
        deleted_blobs: outcome.deleted_blobs,
        reclaimed_bytes: outcome.reclaimed_bytes,
        skipped_live: outcome.skipped_live,
        kept_in_policy: outcome.kept_in_policy,
        orphans_deleted: outcome.orphans_deleted,
        errors: outcome.errors,
        ..RetentionPassReport::default()
    }
}

async fn run_harness(
    work_db: &WorkDb,
    harness: &str,
    policy: Option<RetentionPassPolicy>,
    dry_run: bool,
) -> anyhow::Result<RetentionPassReport> {
    let spec = crate::home_retention_sweep::spec_for_harness(harness)
        .ok_or_else(|| anyhow::anyhow!("unknown home retention harness: {harness}"))?;
    let policy = match policy {
        Some(policy) => HomeRetentionPolicy::new(duration_from_secs(policy.max_age_secs), policy.max_total_bytes),
        None => spec.policy_from_env(),
    };
    let outcome = crate::home_retention_sweep::run_harness_pass_with_policy(work_db, spec, &policy, dry_run).await;
    Ok(RetentionPassReport {
        scanned: outcome.scanned,
        deleted: outcome.deleted,
        already_absent: outcome.already_absent,
        deleted_bytes: outcome.deleted_bytes,
        skipped_live: outcome.skipped_live,
        kept_in_policy: outcome.kept_in_policy,
        errors: outcome.errors,
        kept_for_transcripts: outcome.kept_for_transcripts,
        kept_for_transcripts_bytes: outcome.kept_for_transcripts_bytes,
        ..RetentionPassReport::default()
    })
}

fn duration_from_secs(secs: i64) -> Duration {
    Duration::from_secs(u64::try_from(secs).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    static MAX_ACTIVE: AtomicUsize = AtomicUsize::new(0);

    async fn pass() {
        let active = ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
        MAX_ACTIVE.fetch_max(active, Ordering::SeqCst);
        tokio::task::yield_now().await;
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn concurrent_passes_never_overlap() {
        ACTIVE.store(0, Ordering::SeqCst);
        MAX_ACTIVE.store(0, Ordering::SeqCst);
        let mut tasks = Vec::new();
        for _ in 0..8 {
            tasks.push(tokio::spawn(run_serialized(pass())));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(MAX_ACTIVE.load(Ordering::SeqCst), 1);
    }
}
