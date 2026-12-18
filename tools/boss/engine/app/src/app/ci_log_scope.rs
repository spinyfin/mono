//! Which PR a `ReadCiJobLog` caller may read.
//!
//! A worker is confined to the PR its own execution is working on: the one it
//! fixes, revises, reviews, or has just opened. Other callers (`bossctl ci log`) are not
//! scoped here. The confinement applies whether or not `worker_rpc_tier` is
//! on, because it is per-row scoping rather than verb policy.

use anyhow::{Context, Result, anyhow, bail};
use boss_github::pr_url;

use super::ci_jobs::resolve_pr_url;
use super::proposals::attribute_caller;
use super::*;

/// Resolve `raw` to the canonical URL of a PR this caller may read.
pub(super) async fn authorize_ci_log_pr(
    server_state: &ServerState,
    work_db: &WorkDb,
    peer_pid: Option<libc::pid_t>,
    claimed_run_id: Option<&str>,
    raw: &str,
) -> Result<String> {
    let run_id = match (claimed_run_id, server_state.classify_peer(peer_pid)) {
        (Some(run_id), _) => run_id.to_owned(),
        (None, PeerClass::Worker { run_id }) => run_id,
        (None, _) => return resolve_pr_url(work_db, raw),
    };
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::WORKER_CI_LOG_FLAG)
    {
        bail!(
            "`boss ci log` is disabled (`worker_ci_log` is off); read the log with `bk job log` \
             or `gh run view --log-failed` instead"
        );
    }
    let caller = attribute_caller(server_state, work_db, peer_pid, &run_id).map_err(|err| anyhow!(err.message))?;

    let execution = work_db.get_execution(&caller.execution_id)?;
    let item = work_db.get_work_item(&caller.work_item_id)?;
    // The execution's PR covers a revision's parent; the work item's covers
    // the PR under review or repair.
    let own: Vec<String> = [execution.pr_url, work_db.pr_url_for_review(&item)]
        .into_iter()
        .flatten()
        .filter_map(|url| pr_url::canonical_pr_url(&url))
        .collect();

    let raw = raw.trim();
    let number = if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        raw.parse::<u64>().ok()
    } else {
        None
    };
    if let Some(bound) = own.first() {
        let requested = match number {
            Some(_) => own.iter().find(|url| pr_url::pr_number_from_url(url) == number),
            None => {
                let url = resolve_pr_url(work_db, raw)?;
                own.iter().find(|candidate| pr_url::same_pr(candidate, &url))
            }
        };
        return requested
            .cloned()
            .ok_or_else(|| anyhow!("workers may read CI only for their own PR ({bound}), not `{raw}`"));
    }

    // A PR this worker has just opened is not bound until later, so prove it
    // is the work item's by its head branch, without binding it.
    let url = match number {
        Some(number) => pr_url::parse_product_slug(&execution.repo_remote_url)
            .and_then(|slug| pr_url::canonical_slug_pr(&slug, number))
            .with_context(|| format!("cannot tell which repository PR {number} is in; pass the PR URL"))?,
        None => resolve_pr_url(work_db, raw)?,
    };
    work_db
        .verify_published_pr(&caller.work_item_id, &url, false, server_state.pr_state_checker.clone())
        .await
        .map_err(|err| {
            anyhow!("workers may read CI only for their own PR, and `{raw}` is not verifiably yours: {err:#}")
        })?;
    Ok(url)
}
