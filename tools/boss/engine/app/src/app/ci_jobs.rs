//! Engine-mediated CI job log reading (`ReadCiJobLog`, behind `bossctl ci log`
//! and `boss ci log`) and infrastructure-classified job retry (`RetryCiJob` /
//! `bossctl ci retry`).
//!
//! Reuses `boss_ci_log_reader::failure_detail::parse_job` for bounded target
//! and error excerpt extraction and `boss_ci_log_reader::transient::classify_job`
//! (plus stored `ci_failure_classifications`) for infrastructure classification.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Mutex as StdMutex;

use anyhow::{Context, Result, anyhow, bail};
use boss_ci_log_reader::classifier_window::classifier_log;
use boss_ci_log_reader::failure_detail::parse_job;
use boss_ci_log_reader::incomplete_build;
use boss_ci_log_reader::transient::{JobEvidence, LOG_TAIL_LINES, Verdict, classify_job, clean_buildkite_log};
use boss_ci_log_reader::{
    BuildkiteBuild, BuildkiteJob, CiLogReader, PROVIDER_CALL_TIMEOUT, parse_buildkite_build_id, tail_lines,
};
use boss_github::{CiProvider, RequiredCheckFailure, pr_url};
use boss_protocol::{
    CiFailureClassification, CiJobFailureClassification, CiJobLogExcerpt, CiJobRetryReceipt, CiJobTargetDetail,
    FrontendEvent, FrontendRequest, GatekeeperActionKind, GatekeeperRefusal, GatekeeperResolution,
};
use boss_work_db::gatekeeper_guard::{GatekeeperBinding, GatekeeperError};
use tokio::sync::Mutex;

use boss_ci_log_reader::{
    follow_retry_chain, is_in_flight_or_passed_state, is_terminal_failure_state, parse_retry_job_id,
};

use super::ci_log_scope::authorize_ci_log_pr;
use super::*;

/// Per-PR/job async mutexes so two retries of the same job serialize around
/// reserve-then-retry without blocking retries of a different job behind a
/// slow provider call. The map lock is never held across an `.await`.
type BgCiRetryLock = Arc<Mutex<()>>;
type BgCiRetryLockMap = HashMap<(String, String), BgCiRetryLock>;

#[derive(Default)]
pub(super) struct BgCiRetryLocks {
    inner: StdMutex<BgCiRetryLockMap>,
}

impl BgCiRetryLocks {
    fn lock_for(&self, pr_url: &str, job_key: &str) -> BgCiRetryLock {
        let canonical_pr = pr_url::canonical_pr_url(pr_url).unwrap_or_else(|| pr_url.to_ascii_lowercase());
        let key = (canonical_pr, job_key.trim().to_ascii_lowercase());
        let mut map = self.inner.lock().expect("bg_ci_retry_locks map poisoned");
        Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
    }
}

/// Injectable provider-reader factory stored on [`ServerState`].
pub(super) type DynamicCiLogReaderFactory = Arc<dyn Fn(CiProvider, &str) -> Box<dyn CiLogReader> + Send + Sync>;

pub(super) fn default_ci_log_reader_factory() -> DynamicCiLogReaderFactory {
    Arc::new(boss_ci_log_reader::reader_for)
}

/// Resolve `<repo#n>`, `<owner/repo#n>`, or a full GitHub PR URL to a canonical
/// `https://github.com/<owner>/<repo>/pull/<n>` URL.
pub(super) fn resolve_pr_url(work_db: &WorkDb, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("PR reference cannot be empty");
    }
    if let Some(url) = pr_url::canonical_pr_url(trimmed) {
        return Ok(url);
    }
    if let Some((slug, number)) = pr_url::parse_slug_pr(trimmed)
        && let Some(url) = pr_url::canonical_slug_pr(slug, number)
    {
        return Ok(url);
    }
    if let Some((repo, num_str)) = trimmed.split_once('#')
        && !repo.is_empty()
        && !repo.contains('/')
        && !num_str.is_empty()
        && num_str != "0"
        && num_str.bytes().all(|b| b.is_ascii_digit())
    {
        let number: u64 = num_str.parse().context("invalid PR number")?;
        let mut candidates = BTreeSet::new();
        if let Ok(products) = work_db.list_products() {
            for product in products {
                if let Some(remote) = product.repo_remote_url.as_deref()
                    && let Some(slug) = pr_url::parse_product_slug(remote)
                    && let Some((_, prod_repo)) = slug.split_once('/')
                    && prod_repo.eq_ignore_ascii_case(repo)
                    && let Some(url) = pr_url::canonical_slug_pr(&slug, number)
                {
                    candidates.insert(url);
                }
            }
        }
        if let Ok(matches) = work_db.find_work_items_by_pr(number as i64) {
            for item in matches {
                if let Some(stored) = item.owner.pr_url.as_deref()
                    && let Some(url) = pr_url::canonical_pr_url(stored)
                    && pr_url::repo_pr_label(&url)
                        .is_some_and(|label| label.eq_ignore_ascii_case(&format!("{repo}#{number}")))
                {
                    candidates.insert(url);
                }
            }
        }
        return match candidates.len() {
            1 => Ok(candidates.into_iter().next().expect("single candidate")),
            0 => bail!(
                "unknown repository `{repo}` in PR reference `{trimmed}`; specify `owner/repo#n` or a full GitHub PR URL"
            ),
            _ => bail!(
                "PR reference `{trimmed}` matches multiple repositories ({}); specify `owner/repo#n` or a full PR URL",
                candidates.into_iter().collect::<Vec<_>>().join(", ")
            ),
        };
    }
    bail!(
        "invalid PR reference `{trimmed}`; expected `<repo#n>`, `<owner/repo#n>`, or `https://github.com/<owner>/<repo>/pull/<n>`"
    )
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct DiscoveredPrCi {
    pr_url: String,
    head_sha: Option<String>,
    failures: Vec<RequiredCheckFailure>,
    currently_failing: bool,
    pr_open: bool,
    pr_checks: Vec<boss_observation_contracts::PrHeadCheck>,
}

async fn discover_pr_failures(server_state: &ServerState, work_db: &WorkDb, pr_url: &str) -> Result<DiscoveredPrCi> {
    let include_in_flight_failures = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::BG_COORDINATOR_INFRA_CI_RERUN_FLAG);
    discover_pr_failures_with_options(server_state, work_db, pr_url, include_in_flight_failures).await
}

async fn discover_pr_failures_with_options(
    server_state: &ServerState,
    work_db: &WorkDb,
    pr_url: &str,
    include_in_flight_failures: bool,
) -> Result<DiscoveredPrCi> {
    let probe = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, server_state.merge_probe.probe(pr_url))
        .await
        .map_err(|_| anyhow!("timed out probing PR `{pr_url}`"))?
        .with_context(|| format!("failed to probe PR `{pr_url}`"))?;
    let head_sha = probe.head_ref_oid.clone().filter(|s| !s.trim().is_empty());
    let pr_open = matches!(&probe.state, boss_engine_merge_poller::PrLifecycleState::Open(_));
    let mut currently_failing = matches!(&probe.state,
        boss_engine_merge_poller::PrLifecycleState::Open(open)
            if matches!(open.ci, boss_engine_merge_poller::OpenPrCiStatus::Failing { .. }));
    let mut failures = match &probe.state {
        boss_engine_merge_poller::PrLifecycleState::Open(open) => match &open.ci {
            boss_engine_merge_poller::OpenPrCiStatus::Failing { failures } => failures.clone(),
            _ if include_in_flight_failures => live_failed_required_checks_from_probe(&probe),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    if !failures.is_empty() && pr_open {
        currently_failing = true;
    }
    if failures.is_empty() {
        failures = fallback_stored_failures(work_db, pr_url, head_sha.as_deref(), include_in_flight_failures);
    }
    Ok(DiscoveredPrCi::builder()
        .pr_url(pr_url)
        .maybe_head_sha(head_sha)
        .failures(failures)
        .currently_failing(currently_failing)
        .pr_open(pr_open)
        .pr_checks(probe.pr_checks)
        .build())
}

/// Extract live failed required checks from `probe.pr_checks` when sibling
/// required checks are still queued/running (`OpenPrCiStatus::InFlight`).
fn live_failed_required_checks_from_probe(
    probe: &boss_engine_merge_poller::PrLifecycleProbe,
) -> Vec<RequiredCheckFailure> {
    let mut out = Vec::new();
    for check in &probe.pr_checks {
        if !check.is_required || check.state != "failed" || check.name.starts_with("Trunk Merge Queue (") {
            continue;
        }
        let Some(url) = check.target_url.as_deref().map(str::trim).filter(|u| !u.is_empty()) else {
            continue;
        };
        let provider = boss_github::provider_for_url(url);
        let job_id = boss_github::parse_provider_job_id(provider, url);
        out.push(
            RequiredCheckFailure::builder()
                .name(&check.name)
                .conclusion(check.conclusion.as_deref().unwrap_or("FAILURE"))
                .target_url(url)
                .provider(provider)
                .maybe_provider_job_id(job_id)
                .build(),
        );
    }
    out
}

fn fallback_stored_failures(
    work_db: &WorkDb,
    pr_url: &str,
    head_sha: Option<&str>,
    include_classifications: bool,
) -> Vec<RequiredCheckFailure> {
    let Some(pr_number) = pr_url::pr_number_from_url(pr_url) else {
        return Vec::new();
    };
    let Ok(matches) = work_db.find_work_items_by_pr(pr_number as i64) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in matches {
        if !item
            .owner
            .pr_url
            .as_deref()
            .is_some_and(|stored| pr_url::same_pr(stored, pr_url))
        {
            continue;
        }
        if let Ok(rems) = work_db.list_ci_remediations(None, &[], Some(&item.owner.id), Some(5)) {
            for rem in rems {
                if let Some(sha) = head_sha
                    && rem.head_sha_at_trigger != sha
                {
                    continue;
                }
                if !rem.failed_checks.trim().is_empty()
                    && let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(&rem.failed_checks)
                {
                    for v in entries {
                        let url = v["target_url"].as_str().unwrap_or_default();
                        if url.is_empty() {
                            continue;
                        }
                        let provider = boss_github::provider_for_url(url);
                        let job_id = v["provider_job_id"]
                            .as_str()
                            .map(str::to_owned)
                            .or_else(|| boss_github::parse_provider_job_id(provider, url));
                        out.push(
                            RequiredCheckFailure::builder()
                                .name(v["name"].as_str().unwrap_or_default())
                                .conclusion(v["conclusion"].as_str().unwrap_or("FAILURE"))
                                .target_url(url)
                                .provider(provider)
                                .maybe_provider_job_id(job_id)
                                .build(),
                        );
                    }
                    if !out.is_empty() {
                        return out;
                    }
                }
            }
        }
        if include_classifications
            && let Ok(stored) = work_db.stored_classification_failures_for_head(&item.owner.id, head_sha)
        {
            for (check_name, job_id, url) in stored {
                if out.iter().any(|existing| existing.name == check_name) {
                    continue;
                }
                let provider = boss_github::provider_for_url(&url);
                let resolved_job_id = (!job_id.starts_with("build:") && !job_id.contains(':'))
                    .then_some(job_id)
                    .or_else(|| boss_github::parse_provider_job_id(provider, &url));
                out.push(
                    RequiredCheckFailure::builder()
                        .name(check_name)
                        .conclusion("FAILURE")
                        .target_url(url)
                        .provider(provider)
                        .maybe_provider_job_id(resolved_job_id)
                        .build(),
                );
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    out
}

fn selector_matches_check(failure: &RequiredCheckFailure, selector: &str) -> bool {
    let sel = selector.trim();
    if sel.is_empty() {
        return false;
    }
    if failure.name.eq_ignore_ascii_case(sel) {
        return true;
    }
    if failure.job_key.as_deref().is_some_and(|k| k.eq_ignore_ascii_case(sel)) {
        return true;
    }
    if failure
        .provider_job_id
        .as_deref()
        .is_some_and(|id| id.eq_ignore_ascii_case(sel))
    {
        return true;
    }
    if let Some((_, suffix)) = failure.name.rsplit_once('/')
        && suffix.eq_ignore_ascii_case(sel)
    {
        return true;
    }
    false
}

fn selector_matches_bk_job(job: &BuildkiteJob, selector: &str) -> bool {
    let sel = selector.trim();
    if sel.is_empty() {
        return false;
    }
    if job.id.eq_ignore_ascii_case(sel) {
        return true;
    }
    if job.step_key.as_deref().is_some_and(|k| k.eq_ignore_ascii_case(sel)) {
        return true;
    }
    if job.name.as_deref().is_some_and(|name| {
        name.eq_ignore_ascii_case(sel)
            || name.trim().eq_ignore_ascii_case(sel)
            || name
                .split_whitespace()
                .last()
                .is_some_and(|tail| tail.eq_ignore_ascii_case(sel))
    }) {
        return true;
    }
    false
}

fn provider_name(provider: CiProvider) -> &'static str {
    match provider {
        CiProvider::Buildkite => "buildkite",
        CiProvider::GithubActions => "github_actions",
        CiProvider::Other => "other",
    }
}

fn find_stored_classification(
    work_db: &WorkDb,
    pr_url: &str,
    head_sha: Option<&str>,
    job_id: &str,
) -> Option<CiFailureClassification> {
    let pr_number = pr_url::pr_number_from_url(pr_url)?;
    let matches = work_db.find_work_items_by_pr(pr_number as i64).ok()?;
    for item in matches {
        if !item
            .owner
            .pr_url
            .as_deref()
            .is_some_and(|stored| pr_url::same_pr(stored, pr_url))
        {
            continue;
        }
        if let Some(sha) = head_sha
            && let Ok(Some(row)) = work_db.find_ci_failure_classification_by_job(&item.owner.id, sha, job_id)
        {
            return Some(row);
        }
        if let Ok(rows) = work_db.list_ci_failure_classifications_for_work_item(&item.owner.id, 20)
            && let Some(row) = rows
                .into_iter()
                .find(|r| r.job_id == job_id && head_sha.is_none_or(|sha| r.head_sha == sha))
        {
            return Some(row);
        }
    }
    None
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ResolvedCiJob {
    failure: RequiredCheckFailure,
    reader: Box<dyn CiLogReader>,
    job_id: String,
    job_name: String,
    job_key: String,
    build_id: Option<String>,
    job_record: Option<BuildkiteJob>,
    available_jobs: Vec<String>,
    incomplete_build: Option<BuildkiteBuild>,
}

async fn resolve_target_job(
    server_state: &ServerState,
    ci: &DiscoveredPrCi,
    job_selector: Option<&str>,
) -> Result<ResolvedCiJob> {
    if ci.failures.is_empty() {
        bail!("no failing CI checks found on `{}`", ci.pr_url);
    }
    let available_jobs: Vec<String> = ci
        .failures
        .iter()
        .map(|f| f.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    // First try selecting directly from the GitHub required check failures.
    let direct_match = match job_selector {
        None => Some(ci.failures[0].clone()),
        Some(sel) => {
            let matches: Vec<_> = ci
                .failures
                .iter()
                .filter(|f| selector_matches_check(f, sel))
                .cloned()
                .collect();
            match matches.len() {
                1 => Some(matches.into_iter().next().expect("one match")),
                n if n > 1 => {
                    bail!(
                        "job selector `{sel}` matched multiple failing checks ({}); pass the full check name or job id",
                        matches.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ")
                    )
                }
                _ => None,
            }
        }
    };

    // If direct check matching missed, inspect Buildkite build records for a matching step key / job id / label.
    let (failure, preloaded_build, matched_bk_job) = if let Some(failure) = direct_match {
        let reader = (server_state.ci_log_reader)(failure.provider, &failure.target_url);
        let build = if failure.provider == CiProvider::Buildkite {
            tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_build_record())
                .await
                .ok()
                .and_then(|res| res.ok())
                .flatten()
        } else {
            None
        };
        (failure, build, None)
    } else {
        let sel = job_selector.expect("selector present when direct_match is None");
        let mut found = None;
        for candidate in &ci.failures {
            if candidate.provider != CiProvider::Buildkite {
                continue;
            }
            let reader = (server_state.ci_log_reader)(candidate.provider, &candidate.target_url);
            let Some(build) = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_build_record())
                .await
                .ok()
                .and_then(|res| res.ok())
                .flatten()
            else {
                continue;
            };
            let matches: Vec<_> = build
                .script_jobs()
                .filter(|j| !j.retry.superseded && selector_matches_bk_job(j, sel))
                .cloned()
                .collect();
            if matches.len() > 1 {
                bail!("job selector `{sel}` matched multiple Buildkite jobs; specify a unique job id");
            }
            if let Some(job) = matches.into_iter().next() {
                if found.as_ref().is_some_and(
                    |(_, _, prior): &(RequiredCheckFailure, Option<BuildkiteBuild>, Option<BuildkiteJob>)| {
                        prior.as_ref().is_some_and(|prior| prior.id != job.id)
                    },
                ) {
                    bail!("job selector `{sel}` matched multiple Buildkite jobs");
                }
                found = Some((candidate.clone(), Some(build), Some(job)));
            }
        }
        match found {
            Some(hit) => hit,
            None => bail!(
                "no failing CI job matching `{sel}` on `{}`; failing checks: {}",
                ci.pr_url,
                available_jobs.join(", ")
            ),
        }
    };

    let reader = (server_state.ci_log_reader)(failure.provider, &failure.target_url);
    let build_id = preloaded_build
        .as_ref()
        .map(|b| b.number.to_string())
        .or_else(|| parse_buildkite_build_id(&failure.target_url));

    if let Some(build) = preloaded_build.as_ref()
        && incomplete_build::evidence(build).is_some()
    {
        let key = incomplete_build::key(build);
        return Ok(ResolvedCiJob {
            job_name: failure.name.clone(),
            failure,
            reader,
            job_id: key.clone(),
            job_key: key,
            build_id,
            job_record: None,
            available_jobs,
            incomplete_build: Some(build.clone()),
        });
    }

    let (job_id, job_record) = if let Some(bk_job) = matched_bk_job {
        let tip = preloaded_build
            .as_ref()
            .and_then(|b| follow_retry_chain(b, &bk_job.id))
            .cloned()
            .unwrap_or(bk_job);
        (tip.id.clone(), Some(tip))
    } else if let Some(raw_id) = failure.provider_job_id.as_deref().filter(|s| !s.is_empty()) {
        if let Some(ref b) = preloaded_build
            && let Some(tip) = follow_retry_chain(b, raw_id)
        {
            (tip.id.clone(), Some(tip.clone()))
        } else {
            (raw_id.to_owned(), None)
        }
    } else if let Some(ref b) = preloaded_build {
        let selectors = [
            job_selector,
            failure.job_key.as_deref(),
            Some(failure.name.as_str()),
            failure.name.rsplit_once('/').map(|(_, suffix)| suffix),
        ];
        let matches: Vec<_> = b
            .script_jobs()
            .filter(|j| {
                !j.retry.superseded
                    && is_terminal_failure_state(&j.outcome.state)
                    && selectors.iter().flatten().any(|sel| selector_matches_bk_job(j, sel))
            })
            .collect();
        if matches.len() != 1 {
            bail!(
                "check `{}` matched {} failed Buildkite jobs; specify a unique job id or step key",
                failure.name,
                matches.len()
            );
        }
        let picked = matches[0].clone();
        (picked.id.clone(), Some(picked))
    } else {
        bail!(
            "failing check `{}` on `{}` has no provider job id and build metadata is unavailable",
            failure.name,
            ci.pr_url
        );
    };

    let job_name = failure.name.clone();
    let job_key = job_record
        .as_ref()
        .and_then(|j| j.step_key.clone())
        .or_else(|| failure.job_key.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| job_name.clone());

    Ok(ResolvedCiJob {
        failure,
        reader,
        job_id,
        job_name,
        job_key,
        build_id,
        job_record,
        available_jobs,
        incomplete_build: None,
    })
}

impl ResolvedCiJob {
    async fn read_log(&self) -> Result<String> {
        if let Some(evidence) = self.incomplete_build.as_ref().and_then(incomplete_build::evidence) {
            return Ok(evidence);
        }
        read_job_log_raw(self.reader.as_ref(), &self.job_id).await
    }

    async fn retry(&self) -> Result<String> {
        if let Some(build) = &self.incomplete_build {
            return incomplete_build::retry(self.reader.as_ref(), build).await;
        }
        match tokio::time::timeout(PROVIDER_CALL_TIMEOUT, self.reader.retry_job(&self.job_id)).await {
            Ok(result) => result,
            Err(_) => Err(anyhow!("{}", incomplete_build::PROVIDER_TIMEOUT_HINT)),
        }
    }

    fn build_scope(&self) -> Option<String> {
        self.incomplete_build.as_ref().map(incomplete_build::scope_key)
    }
}

/// Buildkite commonly reports a build-level check and per-step checks for the
/// same build. A no-`--job` recovery is unambiguous when every failure points
/// at one Buildkite build (pipeline + number).
fn failures_share_one_buildkite_build(failures: &[RequiredCheckFailure]) -> bool {
    let mut unique: Option<&str> = None;
    for failure in failures {
        let url = failure
            .target_url
            .split('#')
            .next()
            .unwrap_or(failure.target_url.as_str());
        if parse_buildkite_build_id(url).is_none() {
            return false;
        }
        match unique {
            None => unique = Some(url),
            Some(existing) if existing == url => {}
            Some(_) => return false,
        }
    }
    unique.is_some()
}

async fn resolve_retry_target(server: &ServerState, ci: &DiscoveredPrCi, job: &str) -> Result<ResolvedCiJob> {
    let selector = (!job.trim().is_empty()).then_some(job);
    if selector.is_none() && !ci.currently_failing {
        bail!("PR is not currently failing CI; stored failure history does not authorize a retry");
    }
    if selector.is_none() && ci.failures.len() != 1 && !failures_share_one_buildkite_build(&ci.failures) {
        bail!("specify --job to select a unique failing check");
    }
    let resolved = resolve_target_job(server, ci, selector).await?;
    if resolved.incomplete_build.is_some() && !ci.currently_failing {
        bail!("PR is not currently failing CI; stored failure history does not authorize a retry");
    }
    if selector.is_none() && resolved.incomplete_build.is_none() {
        bail!("--job is required when a build has a failed command");
    }
    Ok(resolved)
}

fn record_incomplete_build(work_db: &WorkDb, ci: &DiscoveredPrCi, resolved: &ResolvedCiJob) -> Result<()> {
    if !ci.currently_failing {
        return Ok(());
    }
    let Some(build) = resolved.incomplete_build.as_ref() else {
        return Ok(());
    };
    let Some(evidence) = incomplete_build::evidence(build) else {
        return Ok(());
    };
    let (Some(head), Some(number)) = (ci.head_sha.as_deref(), pr_url::pr_number_from_url(&ci.pr_url)) else {
        return Ok(());
    };
    for item in work_db.find_work_items_by_pr(number as i64)? {
        if item
            .owner
            .pr_url
            .as_deref()
            .is_some_and(|url| pr_url::same_pr(url, &ci.pr_url))
        {
            work_db.record_ci_failure_classification(
                boss_engine_merge_poller::incomplete_build_classification_input(
                    &item.owner.product_id,
                    &item.owner.id,
                    &ci.pr_url,
                    head,
                    &resolved.job_name,
                    build,
                    &evidence,
                ),
            )?;
        }
    }
    Ok(())
}

async fn read_job_log_raw(reader: &dyn CiLogReader, job_id: &str) -> Result<String> {
    match tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_log_full(job_id)).await {
        Ok(Ok(log)) => Ok(log),
        Ok(Err(full_err)) => {
            match tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_log_tail(job_id, LOG_TAIL_LINES)).await {
                Ok(Ok(tail)) => Ok(tail),
                Ok(Err(tail_err)) => Err(anyhow!(
                    "reading CI job log failed: {full_err:#}; tail fallback: {tail_err:#}"
                )),
                Err(_) => Err(anyhow!("timed out reading CI job log for `{job_id}`")),
            }
        }
        Err(_) => Err(anyhow!("timed out reading CI job log for `{job_id}`")),
    }
}

/// The cleaned log text `classify_job` reads for one job: the trailing
/// window plus, behind `ci_classifier_early_failure_lines`, the Bazel failure
/// blocks printed before it (see `boss_ci_log_reader::classifier_window`).
fn classifier_input(server_state: &ServerState, raw_log: &str) -> String {
    let cleaned = clean_buildkite_log(raw_log);
    if server_state
        .feature_flags
        .is_enabled(boss_feature_flags::CI_CLASSIFIER_EARLY_FAILURE_LINES_FLAG)
    {
        classifier_log(&cleaned)
    } else {
        tail_lines(&cleaned, LOG_TAIL_LINES)
    }
}

fn classify_resolved_job(
    work_db: &WorkDb,
    pr_url: &str,
    head_sha: Option<&str>,
    job_id: &str,
    job_record: Option<&BuildkiteJob>,
    cleaned_tail: Option<&str>,
    build: Option<&BuildkiteBuild>,
) -> CiJobFailureClassification {
    if let Some(evidence) = build.and_then(incomplete_build::evidence) {
        return CiJobFailureClassification::builder()
            .verdict("infra")
            .source("live")
            .matched_signature(incomplete_build::SIGNATURE)
            .signal_label(incomplete_build::SIGNAL_LABEL)
            .evidence(evidence)
            .build();
    }
    if let Some(stored) = find_stored_classification(work_db, pr_url, head_sha, job_id)
        && stored.verdict == "infra"
    {
        return CiJobFailureClassification::builder()
            .verdict("infra")
            .source("stored")
            .maybe_matched_signature(stored.matched_signature)
            .maybe_signal_label(stored.signal_label.clone())
            .maybe_evidence(stored.log_excerpt.or(stored.signal_label))
            .build();
    }

    let evidence = JobEvidence {
        state: job_record
            .map(|j| j.outcome.state.clone())
            .unwrap_or_else(|| "failed".to_owned()),
        exit_status: job_record.and_then(|j| j.outcome.exit_status),
        signal_reason: job_record.and_then(|j| j.outcome.signal_reason.clone()),
        log_tail: cleaned_tail.map(str::to_owned),
    };
    match classify_job(&evidence) {
        Verdict::Transient {
            signal,
            summary,
            evidence,
        } => CiJobFailureClassification::builder()
            .verdict("infra")
            .source("live")
            .matched_signature(signal.as_str())
            .signal_label(summary)
            .evidence(evidence)
            .build(),
        Verdict::Deterministic { summary, evidence } => CiJobFailureClassification::builder()
            .verdict("deterministic")
            .source("live")
            .signal_label(summary)
            .evidence(evidence)
            .build(),
        Verdict::Flaky { summary, evidence } => CiJobFailureClassification::builder()
            .verdict("flaky")
            .source("live")
            .signal_label(summary)
            .evidence(evidence)
            .build(),
        Verdict::Indeterminate { reason } => CiJobFailureClassification::builder()
            .verdict("indeterminate")
            .source("live")
            .signal_label(reason.clone())
            .evidence(reason)
            .build(),
    }
}

async fn refine_classification(
    server: &ServerState,
    resolved: &ResolvedCiJob,
    log: &str,
    mut classification: CiJobFailureClassification,
) -> CiJobFailureClassification {
    if classification.verdict == "deterministic"
        && server
            .feature_flags
            .is_enabled(boss_feature_flags::CI_FLAKY_TEST_HISTORY_FLAG)
    {
        let verdict = Verdict::Deterministic {
            summary: classification.signal_label.clone().unwrap_or_default(),
            evidence: classification.evidence.clone().unwrap_or_default(),
        };
        match boss_ci_log_reader::flaky::refine_test_failure(verdict, resolved.reader.as_ref(), &resolved.job_id, log)
            .await
        {
            Verdict::Flaky { summary, evidence } => {
                classification.verdict = "flaky".into();
                classification.signal_label = Some(summary);
                classification.evidence = Some(evidence);
            }
            Verdict::Deterministic { evidence, .. } => {
                classification.evidence = Some(evidence);
            }
            _ => {}
        }
    }
    classification
}

pub(super) async fn handle_read_ci_job_log(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::ReadCiJobLog { run_id, pr, job } = req else {
        unreachable!()
    };

    let pr_url = match authorize_ci_log_pr(&server_state, &work_db, peer_pid, run_id.as_deref(), &pr).await {
        Ok(url) => url,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    let ci = match discover_pr_failures(&server_state, &work_db, &pr_url).await {
        Ok(ci) => ci,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    let resolved = match resolve_target_job(&server_state, &ci, job.as_deref()).await {
        Ok(r) => r,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    if let Err(err) = record_incomplete_build(&work_db, &ci, &resolved) {
        send_work_error(&sink, &request_id, &err);
        return;
    }
    let raw_log = match resolved.read_log().await {
        Ok(log) => log,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };

    let mut effective_failure = resolved.failure.clone();
    effective_failure.provider_job_id = Some(resolved.job_id.clone());
    // Reuse the CI-fix brief's exact bounded target/error extraction logic.
    let mut parsed = parse_job(&effective_failure, &raw_log);
    if parsed.agent.is_none() {
        parsed.agent = resolved
            .job_record
            .as_ref()
            .and_then(|j| j.agent_name.clone())
            .filter(|s| !s.is_empty());
    }
    if resolved.incomplete_build.is_none()
        && (parsed.agent.is_none() || parsed.os.is_none())
        && let Ok(Ok((agent, os))) =
            tokio::time::timeout(PROVIDER_CALL_TIMEOUT, resolved.reader.read_host(&resolved.job_id)).await
    {
        parsed.agent = parsed.agent.or(agent);
        parsed.os = parsed.os.or(os);
    }

    let cleaned_tail = classifier_input(&server_state, &raw_log);
    let classification = classify_resolved_job(
        &work_db,
        &pr_url,
        ci.head_sha.as_deref(),
        &resolved.job_id,
        resolved.job_record.as_ref(),
        (!cleaned_tail.is_empty()).then_some(cleaned_tail.as_str()),
        resolved.incomplete_build.as_ref(),
    );

    let classification =
        refine_classification(&server_state, &resolved, &clean_buildkite_log(&raw_log), classification).await;

    let targets = parsed
        .targets
        .into_iter()
        .map(|t| CiJobTargetDetail {
            label: t.label,
            status: t.status,
            error: t.error,
        })
        .collect();

    let excerpt = CiJobLogExcerpt::builder()
        .pr_url(pr_url)
        .maybe_head_sha(ci.head_sha)
        .job_name(resolved.job_name)
        .job_id(resolved.job_id)
        .maybe_build_id(resolved.build_id)
        .provider(provider_name(resolved.failure.provider))
        .conclusion(parsed.conclusion)
        .url(parsed.url)
        .maybe_agent(parsed.agent)
        .maybe_os(parsed.os)
        .targets(targets)
        .maybe_log_tail(parsed.log_tail)
        .classification(classification)
        .available_jobs(resolved.available_jobs)
        .build();

    send_response(&sink, &request_id, FrontendEvent::CiJobLog { log: excerpt });
}

/// Non-background (human / interactive coordinator) CI job retry handler.
pub(super) async fn handle_retry_ci_job(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::RetryCiJob { pr, job, reason } = req else {
        unreachable!()
    };

    if reason.trim().is_empty() {
        send_work_error(&sink, &request_id, anyhow!("--reason is required"));
        return;
    }

    let pr_url = match resolve_pr_url(&work_db, &pr) {
        Ok(url) => url,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    let ci = match discover_pr_failures(&server_state, &work_db, &pr_url).await {
        Ok(ci) => ci,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    let resolved = match resolve_retry_target(&server_state, &ci, &job).await {
        Ok(r) => r,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    if let Some(record) = resolved.job_record.as_ref()
        && is_in_flight_or_passed_state(&record.outcome.state)
    {
        send_work_error(
            &sink,
            &request_id,
            anyhow!(
                "job `{}` (`{}`) is already `{}`; no retry needed",
                resolved.job_name,
                resolved.job_id,
                record.outcome.state
            ),
        );
        return;
    }

    if let Err(err) = record_incomplete_build(&work_db, &ci, &resolved) {
        send_work_error(&sink, &request_id, &err);
        return;
    }
    let raw_log = resolved.read_log().await.ok();
    let cleaned_tail = raw_log.as_deref().map(|raw| classifier_input(&server_state, raw));
    let classification = classify_resolved_job(
        &work_db,
        &pr_url,
        ci.head_sha.as_deref(),
        &resolved.job_id,
        resolved.job_record.as_ref(),
        cleaned_tail.as_deref().filter(|s| !s.is_empty()),
        resolved.incomplete_build.as_ref(),
    );

    let provider_output = match resolved.retry().await {
        Ok(out) => out,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    let classification = refine_classification(
        &server_state,
        &resolved,
        &clean_buildkite_log(raw_log.as_deref().unwrap_or_default()),
        classification,
    )
    .await;

    let retry_job_id = parse_retry_job_id(&provider_output);
    let evidence = classification
        .evidence
        .clone()
        .or_else(|| classification.signal_label.clone())
        .unwrap_or_else(|| classification.verdict.clone());

    boss_engine_runtime::audit::record_event(
        "ci_job_retried",
        &serde_json::json!({
            "actor": "operator",
            "pr_url": pr_url,
            "job_name": resolved.job_name,
            "job_id": resolved.job_id,
            "retry_job_id": retry_job_id,
            "verdict": classification.verdict,
            "matched_signature": classification.matched_signature,
            "reason": reason,
        }),
    );

    let receipt = CiJobRetryReceipt::builder()
        .pr_url(pr_url)
        .maybe_head_sha(ci.head_sha)
        .job_name(resolved.job_name)
        .job_id(resolved.job_id)
        .maybe_build_id(resolved.build_id)
        .maybe_retry_job_id(retry_job_id)
        .provider_output(provider_output)
        .classification_verdict(classification.verdict)
        .maybe_matched_signature(classification.matched_signature)
        .maybe_signal_label(classification.signal_label)
        .evidence(evidence)
        .reason(reason)
        .build();

    send_response(&sink, &request_id, FrontendEvent::CiJobRetried { receipt });
}

fn push_unique_retry_target(
    targets: &mut Vec<ResolvedCiJob>,
    saw_in_flight_or_passed: &mut bool,
    candidate: ResolvedCiJob,
) {
    if let Some(record) = candidate.job_record.as_ref()
        && is_in_flight_or_passed_state(&record.outcome.state)
    {
        *saw_in_flight_or_passed = true;
        return;
    }
    if !targets.iter().any(|existing| existing.job_id == candidate.job_id) {
        targets.push(candidate);
    }
}

/// Collect every still-failed CI check target on the current PR head, deduped
/// by provider `job_id`, skipping sibling checks whose Buildkite retry tip is
/// already in-flight or passed.
async fn collect_still_failed_bg_targets(
    server: &ServerState,
    ci: &DiscoveredPrCi,
) -> Result<(Vec<ResolvedCiJob>, bool)> {
    let available_jobs: Vec<String> = ci
        .failures
        .iter()
        .map(|f| f.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut build_cache: HashMap<String, Option<BuildkiteBuild>> = HashMap::new();
    let mut targets: Vec<ResolvedCiJob> = Vec::new();
    let mut saw_in_flight_or_passed = false;

    for failure in &ci.failures {
        if failure.provider != CiProvider::Buildkite {
            push_unique_retry_target(
                &mut targets,
                &mut saw_in_flight_or_passed,
                resolve_target_job(server, ci, Some(&failure.name)).await?,
            );
            continue;
        }
        let build_url = failure
            .target_url
            .split('#')
            .next()
            .unwrap_or(failure.target_url.as_str())
            .to_owned();
        let preloaded_build = if let Some(cached) = build_cache.get(&build_url) {
            cached.clone()
        } else {
            let reader = (server.ci_log_reader)(failure.provider, &failure.target_url);
            let loaded = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_build_record())
                .await
                .ok()
                .and_then(|res| res.ok())
                .flatten();
            build_cache.insert(build_url, loaded.clone());
            loaded
        };
        let build_id = preloaded_build
            .as_ref()
            .map(|b| b.number.to_string())
            .or_else(|| parse_buildkite_build_id(&failure.target_url));

        if let Some(build) = preloaded_build.as_ref()
            && incomplete_build::evidence(build).is_some()
        {
            let key = incomplete_build::key(build);
            push_unique_retry_target(
                &mut targets,
                &mut saw_in_flight_or_passed,
                ResolvedCiJob {
                    job_name: failure.name.clone(),
                    failure: failure.clone(),
                    reader: (server.ci_log_reader)(failure.provider, &failure.target_url),
                    job_id: key.clone(),
                    job_key: key,
                    build_id,
                    job_record: None,
                    available_jobs: available_jobs.clone(),
                    incomplete_build: Some(build.clone()),
                },
            );
            continue;
        }

        if let Some(raw_id) = failure.provider_job_id.as_deref().filter(|s| !s.is_empty()) {
            let (job_id, job_record) = if let Some(ref b) = preloaded_build
                && let Some(tip) = follow_retry_chain(b, raw_id)
            {
                (tip.id.clone(), Some(tip.clone()))
            } else {
                (raw_id.to_owned(), None)
            };
            let job_key = job_record
                .as_ref()
                .and_then(|j| j.step_key.clone())
                .or_else(|| failure.job_key.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| failure.name.clone());
            push_unique_retry_target(
                &mut targets,
                &mut saw_in_flight_or_passed,
                ResolvedCiJob {
                    job_name: failure.name.clone(),
                    failure: failure.clone(),
                    reader: (server.ci_log_reader)(failure.provider, &failure.target_url),
                    job_id,
                    job_key,
                    build_id,
                    job_record,
                    available_jobs: available_jobs.clone(),
                    incomplete_build: None,
                },
            );
            continue;
        }

        let Some(ref b) = preloaded_build else {
            bail!(
                "failing check `{}` on `{}` has no provider job id and build metadata is unavailable",
                failure.name,
                ci.pr_url
            );
        };
        let selectors = [
            failure.job_key.as_deref(),
            Some(failure.name.as_str()),
            failure.name.rsplit_once('/').map(|(_, suffix)| suffix),
        ];
        let mut matched: Vec<BuildkiteJob> = b
            .script_jobs()
            .filter(|j| {
                !j.retry.superseded
                    && is_terminal_failure_state(&j.outcome.state)
                    && selectors.iter().flatten().any(|sel| selector_matches_bk_job(j, sel))
            })
            .cloned()
            .collect();
        if matched.is_empty() {
            let any_named_in_flight = b.script_jobs().any(|j| {
                !j.retry.superseded
                    && is_in_flight_or_passed_state(&j.outcome.state)
                    && selectors.iter().flatten().any(|sel| selector_matches_bk_job(j, sel))
            });
            if any_named_in_flight {
                saw_in_flight_or_passed = true;
                continue;
            }
            // Build-level check (`buildkite/mono`) covering all failed script steps in `b`.
            matched = b
                .script_jobs()
                .filter(|j| !j.retry.superseded && is_terminal_failure_state(&j.outcome.state))
                .cloned()
                .collect();
        }
        if matched.is_empty() {
            bail!(
                "check `{}` matched 0 failed Buildkite jobs; specify a unique job id or step key",
                failure.name
            );
        }
        for picked in matched {
            let job_key = picked
                .step_key
                .clone()
                .or_else(|| failure.job_key.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| failure.name.clone());
            let job_name = picked
                .step_key
                .as_deref()
                .filter(|k| !k.trim().is_empty() && !failure.name.ends_with(k))
                .map(|k| format!("{}/{k}", failure.name))
                .unwrap_or_else(|| failure.name.clone());
            push_unique_retry_target(
                &mut targets,
                &mut saw_in_flight_or_passed,
                ResolvedCiJob {
                    failure: failure.clone(),
                    reader: (server.ci_log_reader)(failure.provider, &failure.target_url),
                    job_id: picked.id.clone(),
                    job_name,
                    job_key,
                    build_id: build_id.clone(),
                    job_record: Some(picked),
                    available_jobs: available_jobs.clone(),
                    incomplete_build: None,
                },
            );
        }
    }

    targets.sort_by(|a, b| {
        a.job_key
            .trim()
            .to_ascii_lowercase()
            .cmp(&b.job_key.trim().to_ascii_lowercase())
            .then_with(|| a.job_id.cmp(&b.job_id))
    });
    Ok((targets, saw_in_flight_or_passed))
}

/// Resolve every currently failing CI check target on the current PR head when
/// the background coordinator omits `--job`, skipping sibling checks whose
/// Buildkite retry tip is already in-flight or passed.
async fn resolve_bg_retry_targets(
    server: &ServerState,
    ci: &DiscoveredPrCi,
    job: &str,
    rerun_flag: bool,
) -> Result<Vec<ResolvedCiJob>> {
    if !rerun_flag || !job.trim().is_empty() {
        return Ok(vec![resolve_retry_target(server, ci, job).await?]);
    }
    if !ci.currently_failing {
        bail!("PR is not currently failing CI; stored failure history does not authorize a retry");
    }
    if ci.failures.is_empty() {
        bail!("no failing CI checks found on `{}`", ci.pr_url);
    }
    let (targets, saw_in_flight_or_passed) = collect_still_failed_bg_targets(server, ci).await?;
    if targets.is_empty() {
        if saw_in_flight_or_passed {
            bail!(
                "all failing checks on `{}` are already running or passed; no retry needed",
                ci.pr_url
            );
        }
        bail!("no failing CI checks found on `{}`", ci.pr_url);
    }
    Ok(targets)
}

/// How a retried-check classification row is projected onto the owning work
/// items: the verdict/signature recorded and where to look for owners when no
/// work item is bound to the PR.
struct RetryClassificationProjection<'a> {
    evidence: &'a str,
    verdict: &'a str,
    matched_signature: Option<String>,
    /// Work item to record against when no item is bound to the PR.
    fallback_owner: Option<(String, String)>,
    /// Use `fallback_owner` only when no work item is bound to the PR.
    fallback_only_when_unbound: bool,
}

fn write_retry_classification(
    work_db: &WorkDb,
    ci: &DiscoveredPrCi,
    resolved: &ResolvedCiJob,
    classification: &CiJobFailureClassification,
    retry_job_id: Option<&str>,
    projection: RetryClassificationProjection<'_>,
) -> Vec<String> {
    let Some(head_sha) = ci.head_sha.as_deref().filter(|s| !s.trim().is_empty()) else {
        return Vec::new();
    };
    if resolved.incomplete_build.is_some() {
        return Vec::new();
    }
    let pr_url = ci.pr_url.as_str();
    let mut owners: Vec<(String, String)> = Vec::new();
    if let Some(number) = pr_url::pr_number_from_url(pr_url)
        && let Ok(items) = work_db.find_work_items_by_pr(number as i64)
    {
        for item in items {
            if item
                .owner
                .pr_url
                .as_deref()
                .is_some_and(|url| pr_url::same_pr(url, pr_url))
                && !owners.iter().any(|(id, _)| id == &item.owner.id)
            {
                owners.push((item.owner.id, item.owner.product_id));
            }
        }
    }
    if let Some((id, product_id)) = projection.fallback_owner
        && (!projection.fallback_only_when_unbound || owners.is_empty())
        && !owners.iter().any(|(owner_id, _)| owner_id == &id)
    {
        owners.push((id, product_id));
    }
    let host = resolved
        .job_record
        .as_ref()
        .and_then(|j| j.agent_name.clone())
        .filter(|s| !s.is_empty());
    let mut excerpt = projection.evidence.trim().to_owned();
    if excerpt.chars().count() > 1_000 {
        excerpt = excerpt.chars().take(1_000).collect();
        excerpt.push('…');
    }
    let mut touched = Vec::new();
    for (work_item_id, product_id) in owners {
        let input = boss_work_db::CiFailureClassificationInsertInput::builder()
            .product_id(product_id)
            .work_item_id(work_item_id.clone())
            .pr_url(pr_url)
            .head_sha(head_sha)
            .check_name(&resolved.job_name)
            .maybe_build_id(resolved.build_id.clone())
            .job_id(&resolved.job_id)
            .maybe_host(host.clone())
            .verdict(projection.verdict)
            .decision("retried")
            .maybe_matched_signature(projection.matched_signature.clone())
            .maybe_signal_label(classification.signal_label.clone())
            .maybe_log_excerpt((!excerpt.is_empty()).then(|| excerpt.clone()))
            .maybe_retry_job_id(retry_job_id.map(str::to_owned))
            .retry_requested(true)
            .provider_url(&resolved.failure.target_url)
            .build();
        if let Err(err) = work_db.upsert_bg_coordinator_ci_retry_classification(input) {
            tracing::warn!(?err, work_item_id, "failed to record retried CI check classification");
        } else {
            touched.push(work_item_id);
        }
    }
    touched
}

fn record_bg_retry_classification(
    work_db: &WorkDb,
    binding: &GatekeeperBinding,
    ci: &DiscoveredPrCi,
    resolved: &ResolvedCiJob,
    classification: &CiJobFailureClassification,
    retry_job_id: Option<&str>,
) -> Vec<String> {
    let evidence = classification.evidence.as_deref().unwrap_or("infrastructure failure");
    // The coordinator's event owner is only a fallback when no item is bound
    // to the PR.
    let fallback_owner = work_db
        .gatekeeper_event_detail(&binding.event_id)
        .ok()
        .filter(|detail| !detail.event.work_item_id.is_empty())
        .map(|detail| (detail.event.work_item_id, detail.event.product_id));
    write_retry_classification(
        work_db,
        ci,
        resolved,
        classification,
        retry_job_id,
        RetryClassificationProjection {
            evidence,
            verdict: "infra",
            matched_signature: classification
                .matched_signature
                .clone()
                .or_else(|| Some(boss_protocol::BG_COORDINATOR_CI_SIGNATURE.to_owned())),
            fallback_owner,
            fallback_only_when_unbound: true,
        },
    )
}

fn record_owner_approved_retry_classification(
    work_db: &WorkDb,
    question_work_item_id: &str,
    ci: &DiscoveredPrCi,
    resolved: &ResolvedCiJob,
    classification: &CiJobFailureClassification,
    retry_job_id: Option<&str>,
) -> Vec<String> {
    let evidence = classification
        .evidence
        .as_deref()
        .or(classification.signal_label.as_deref())
        .unwrap_or("owner-approved CI re-run");
    let fallback_owner = work_db
        .get_work_item(question_work_item_id)
        .ok()
        .map(|item| (work_item_id(&item), item.product_id().to_owned()));
    write_retry_classification(
        work_db,
        ci,
        resolved,
        classification,
        retry_job_id,
        RetryClassificationProjection {
            evidence,
            verdict: &classification.verdict,
            matched_signature: Some(boss_protocol::OWNER_APPROVED_CI_RETRY_SIGNATURE.to_owned()),
            fallback_owner,
            fallback_only_when_unbound: false,
        },
    )
}

pub(super) enum OwnerCiRerunOutcome {
    Executed { touched_work_item_ids: Vec<String> },
    AlreadyAnswered,
}

pub(super) enum OwnerCiRerunError {
    Validation(String),
    Provider(anyhow::Error),
}

fn selector_matches_pr_check(check: &boss_observation_contracts::PrHeadCheck, selector: &str) -> bool {
    let sel = selector.trim();
    if sel.is_empty() {
        return false;
    }
    if check.name.eq_ignore_ascii_case(sel) {
        return true;
    }
    if let Some((_, suffix)) = check.name.rsplit_once('/')
        && suffix.eq_ignore_ascii_case(sel)
    {
        return true;
    }
    if let Some(url) = check.target_url.as_deref() {
        let provider = boss_github::provider_for_url(url);
        if boss_github::parse_provider_job_id(provider, url).is_some_and(|id| id.eq_ignore_ascii_case(sel)) {
            return true;
        }
    }
    false
}

fn pr_check_is_in_flight_or_passed(check: &boss_observation_contracts::PrHeadCheck) -> bool {
    check.state.eq_ignore_ascii_case("passed")
        || check.state.eq_ignore_ascii_case("pending")
        || is_in_flight_or_passed_state(&check.state)
}

fn record_owner_ci_rerun_timeline_note(
    work_db: &WorkDb,
    question: &boss_protocol::OperatorQuestionRecord,
    spec: &boss_protocol::CiRerunOnYes,
    note: &str,
) {
    if let Some(event_id) = question
        .gatekeeper_event_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let detail = serde_json::json!({
            "scope": "event",
            "body": note,
            "summary": note,
            "owner_question_id": question.question.id,
            "pr_url": spec.pr_url,
            "head_sha": spec.head_sha,
            "job": spec.job,
        });
        if let Err(err) = work_db.record_gatekeeper_action(
            event_id,
            GatekeeperActionKind::WriteNotes,
            &question.work_item_id,
            &detail.to_string(),
        ) {
            tracing::warn!(?err, event_id, "failed to record owner CI rerun timeline note");
        }
    }
}

fn retire_stale_owner_ci_rerun(
    work_db: &WorkDb,
    question: &boss_protocol::OperatorQuestionRecord,
    spec: &boss_protocol::CiRerunOnYes,
    provenance: Option<&str>,
    reason: String,
) -> OwnerCiRerunError {
    if let Err(err) = work_db.retire_stale_owner_ci_rerun_question(
        &question.question.id,
        &spec.pr_url,
        &reason,
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        provenance,
    ) {
        tracing::warn!(
            ?err,
            question_id = %question.question.id,
            "failed to retire stale owner CI rerun question"
        );
        return OwnerCiRerunError::Provider(err);
    }
    OwnerCiRerunError::Validation(format!("{reason} Withdrew the stale card so CI can be re-evaluated."))
}

/// Execute an explicit owner-approved CI check re-run when the repo owner
/// answers Yes to a gatekeeper card carrying `ci_rerun_on_yes`.
///
/// Reuses the same CI discovery, target resolution, classification, provider
/// retry, audit timeline, and card classification paths as `bossctl ci retry`,
/// strictly bounded to `spec.pr_url`, `spec.head_sha`, and `spec.job`.
pub(super) async fn execute_owner_approved_ci_rerun(
    server_state: &ServerState,
    work_db: &WorkDb,
    question: &boss_protocol::OperatorQuestionRecord,
    spec: &boss_protocol::CiRerunOnYes,
    provenance: Option<&str>,
) -> std::result::Result<OwnerCiRerunOutcome, OwnerCiRerunError> {
    let question_lock_key = format!("owner_q:{}", question.question.id);
    let question_lock = server_state
        .background
        .bg_ci_retry_locks
        .lock_for(&spec.pr_url, &question_lock_key);
    let _question_guard = question_lock.lock().await;

    // Re-check inside the per-question lock so concurrent owner clicks never
    // trigger a duplicate provider retry.
    match work_db.find_open_operator_question_for_answer(&question.question.id) {
        Ok(Some((current, _))) if current.question.id == question.question.id => {}
        Ok(_) => return Ok(OwnerCiRerunOutcome::AlreadyAnswered),
        Err(err) => return Err(OwnerCiRerunError::Provider(err)),
    }

    // Resume idempotently from an earlier attempt for this card, before any
    // eligibility check that the earlier attempt's own side effects could trip
    // (for example the failing check no longer failing after a successful
    // retry).
    match work_db
        .owner_question_ci_retry_action(&question.question.id)
        .map_err(OwnerCiRerunError::Provider)?
    {
        Some(prior) if prior.succeeded => {
            // The provider retry already happened; only the answer and review
            // transition are left, so skip the provider call.
            return Ok(OwnerCiRerunOutcome::Executed {
                touched_work_item_ids: vec![question.work_item_id.clone()],
            });
        }
        Some(prior) => {
            // A reservation left `pending` by a timed-out or interrupted call:
            // close it as failed so this attempt may reserve afresh. We hold
            // the per-question lock, so no other call is mid-flight.
            work_db
                .complete_gatekeeper_ci_retry(
                    &prior.action_id,
                    serde_json::json!({
                        "status": "failed",
                        "error": "earlier attempt did not complete (provider timeout or interruption); outcome unknown",
                        "succeeded_job_ids": [],
                    }),
                )
                .map_err(OwnerCiRerunError::Provider)?;
        }
        None => {}
    }

    let ci = discover_pr_failures_with_options(server_state, work_db, &spec.pr_url, true)
        .await
        .map_err(OwnerCiRerunError::Provider)?;
    let expected_head = spec.head_sha.trim();
    match ci.head_sha.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(head) if head.eq_ignore_ascii_case(expected_head) => {}
        Some(head) => {
            return Err(retire_stale_owner_ci_rerun(
                work_db,
                question,
                spec,
                provenance,
                format!(
                    "Cannot re-run CI: PR head moved from `{expected_head}` to `{head}` \
                     (owner approval is bounded to commit `{expected_head}`)."
                ),
            ));
        }
        None => {
            return Err(retire_stale_owner_ci_rerun(
                work_db,
                question,
                spec,
                provenance,
                format!(
                    "Cannot re-run CI: current PR head SHA is unavailable to verify against approved commit `{expected_head}`."
                ),
            ));
        }
    }
    if !ci.pr_open {
        return Err(retire_stale_owner_ci_rerun(
            work_db,
            question,
            spec,
            provenance,
            format!("Cannot re-run CI: PR `{}` is no longer open.", spec.pr_url),
        ));
    }
    if !ci.currently_failing {
        let note = format!(
            "Owner approved re-running `{}` on `{expected_head}`, and PR `{}` is no longer failing CI; \
             returning to review without calling the CI provider.",
            spec.job, spec.pr_url
        );
        record_owner_ci_rerun_timeline_note(work_db, question, spec, &note);
        return Ok(OwnerCiRerunOutcome::Executed {
            touched_work_item_ids: vec![question.work_item_id.clone()],
        });
    }
    let resolved = match resolve_retry_target(server_state, &ci, &spec.job).await {
        Ok(resolved) => resolved,
        Err(err) => {
            if let Some(check) = ci
                .pr_checks
                .iter()
                .find(|c| selector_matches_pr_check(c, &spec.job) && pr_check_is_in_flight_or_passed(c))
            {
                let note = format!(
                    "Owner approved re-running `{}` on `{expected_head}`, and check `{}` is already `{}`; \
                     returning to review without calling the CI provider.",
                    spec.job, check.name, check.state
                );
                record_owner_ci_rerun_timeline_note(work_db, question, spec, &note);
                return Ok(OwnerCiRerunOutcome::Executed {
                    touched_work_item_ids: vec![question.work_item_id.clone()],
                });
            }
            return Err(retire_stale_owner_ci_rerun(
                work_db,
                question,
                spec,
                provenance,
                format!("Cannot re-run CI: {err:#}"),
            ));
        }
    };
    if let Some(record) = resolved.job_record.as_ref()
        && is_in_flight_or_passed_state(&record.outcome.state)
    {
        let note = format!(
            "Owner approved re-running `{}` (`{}`) on `{expected_head}`, and the job is already `{}`; \
             returning to review without calling the CI provider.",
            resolved.job_name, resolved.job_id, record.outcome.state
        );
        record_owner_ci_rerun_timeline_note(work_db, question, spec, &note);
        return Ok(OwnerCiRerunOutcome::Executed {
            touched_work_item_ids: vec![question.work_item_id.clone()],
        });
    }

    let job_lock = server_state
        .background
        .bg_ci_retry_locks
        .lock_for(&spec.pr_url, &resolved.job_key);
    let _job_guard = job_lock.lock().await;

    if let Err(err) = record_incomplete_build(work_db, &ci, &resolved) {
        return Err(OwnerCiRerunError::Provider(err));
    }
    let raw_log = resolved.read_log().await.ok();
    let cleaned_tail = raw_log.as_deref().map(|raw| classifier_input(server_state, raw));
    let classification = classify_resolved_job(
        work_db,
        &spec.pr_url,
        ci.head_sha.as_deref(),
        &resolved.job_id,
        resolved.job_record.as_ref(),
        cleaned_tail.as_deref().filter(|s| !s.is_empty()),
        resolved.incomplete_build.as_ref(),
    );
    let evidence = classification
        .evidence
        .clone()
        .or_else(|| classification.signal_label.clone())
        .unwrap_or_else(|| classification.verdict.clone());
    let reason = spec
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(question.question.text.as_str())
        .to_owned();
    let build_scope = resolved.build_scope();
    let detail = serde_json::json!({
        "pr_url": spec.pr_url,
        "head_sha": expected_head,
        "job_key": resolved.job_key,
        "job_name": resolved.job_name,
        "job_id": resolved.job_id,
        "job_ids": [resolved.job_id],
        "job_names": [resolved.job_name],
        "build_id": resolved.build_id,
        "build_scope": build_scope.as_deref(),
        "verdict": classification.verdict,
        "classification_source": classification.source,
        "matched_signature": classification.matched_signature,
        "signal_label": classification.signal_label,
        "evidence": evidence,
        "reason": reason,
    });
    let action_id = work_db
        .reserve_owner_approved_ci_retry(
            question.gatekeeper_event_id.as_deref(),
            &question.work_item_id,
            &question.question.id,
            &boss_work_db::OwnerCiRetryTarget {
                pr_url: &spec.pr_url,
                head_sha: expected_head,
                job_key: &resolved.job_key,
                build_scope: build_scope.as_deref(),
            },
            detail,
        )
        .map_err(|err| OwnerCiRerunError::Validation(format!("{err:#}")))?;

    let provider_output = match resolved.retry().await {
        Ok(out) => out,
        Err(err) => {
            // Close the reservation on every provider failure, a timeout
            // included, so the owner can answer Yes again.
            if let Some(ref action_id) = action_id
                && let Err(audit_err) = work_db.complete_gatekeeper_ci_retry(
                    action_id,
                    serde_json::json!({
                        "status": "failed",
                        "error": format!("{err:#}"),
                        "failed_job_id": resolved.job_id,
                        "succeeded_job_ids": [],
                    }),
                )
            {
                tracing::warn!(
                    ?audit_err,
                    action_id,
                    "failed to record failed owner-approved CI retry audit"
                );
            }
            if incomplete_build::is_provider_timeout(&err) {
                return Err(OwnerCiRerunError::Provider(anyhow!(
                    "timed out retrying CI job `{}`",
                    resolved.job_id
                )));
            }
            return Err(OwnerCiRerunError::Provider(err));
        }
    };
    let retry_job_id = parse_retry_job_id(&provider_output);
    let rebuilt_key = incomplete_build::rebuilt_key(&provider_output);
    if let Some(ref action_id) = action_id {
        work_db
            .complete_gatekeeper_ci_retry(
                action_id,
                serde_json::json!({
                    "status": "succeeded",
                    "retry_job_id": retry_job_id,
                    "retry_job_ids": [retry_job_id],
                    "retry_build_key": rebuilt_key,
                    "provider_output": provider_output,
                }),
            )
            .map_err(OwnerCiRerunError::Provider)?;
    }

    let touched_work_item_ids = record_owner_approved_retry_classification(
        work_db,
        &question.work_item_id,
        &ci,
        &resolved,
        &classification,
        retry_job_id.as_deref(),
    );

    boss_engine_runtime::audit::record_event(
        "owner_approved_ci_job_retried",
        &serde_json::json!({
            "actor": boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            "question_id": question.question.id,
            "gatekeeper_event_id": question.gatekeeper_event_id,
            "action_id": action_id,
            "work_item_id": question.work_item_id,
            "pr_url": spec.pr_url,
            "head_sha": expected_head,
            "job_name": resolved.job_name,
            "job_id": resolved.job_id,
            "retry_job_id": retry_job_id,
            "verdict": classification.verdict,
            "signal_label": classification.signal_label,
            "evidence": evidence,
            "reason": reason,
        }),
    );

    Ok(OwnerCiRerunOutcome::Executed { touched_work_item_ids })
}

struct VerifiedCiRetryTarget {
    resolved: ResolvedCiJob,
    classification: CiJobFailureClassification,
    evidence: String,
    owner_approval: Option<boss_work_db::OwnerCiRerunApproval>,
}

/// Authenticated background-coordinator CI job retry handler (dispatched via
/// `gatekeeper::handle` during an active evaluating gatekeeper event).
///
/// Enforces:
/// 1. Kill-switch feature flags (`bg_coordinator_ci_verbs`, `bg_coordinator_infra_ci_rerun`).
/// 2. Active event PR scope (the PR must belong to the active event's work item or revision chain).
/// 3. Per-head-SHA retry limit (at most 1 automatic background retry per check per head commit,
///    falling back to 1 per hour when `head_sha` is unknown or `bg_coordinator_infra_ci_rerun` is off).
/// 4. Infrastructure-only gate (reuses stored `ci_failure_classifications` and live `classify_job`;
///    refuses deterministic or indeterminate failures with `GatekeeperRefusal::NonInfraFailure`).
/// 5. Durable audit entry in `gatekeeper_actions` (`action_kind = 'retry_ci_job'`) plus card-visible
///    `ci_failure_classifications` projection.
pub(super) async fn handle_bg_retry_ci_job(
    ctx: Dispatch,
    binding: GatekeeperBinding,
    pr: String,
    job: String,
    reason: String,
) {
    let reject = |reason_code: GatekeeperRefusal, message: String| {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::GatekeeperRejected {
                event_id: Some(binding.event_id.clone()),
                reason: reason_code,
                message,
            },
        );
    };

    if !ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::BG_COORDINATOR_CI_VERBS_FLAG)
    {
        reject(
            GatekeeperRefusal::HumanOnly,
            "Background coordinator CI verbs are disabled (`bg_coordinator_ci_verbs` is off).".to_owned(),
        );
        return;
    }
    if reason.trim().is_empty() {
        reject(GatekeeperRefusal::InvalidResolution, "--reason is required.".to_owned());
        return;
    }

    let rerun_flag = ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::BG_COORDINATOR_INFRA_CI_RERUN_FLAG);

    let pr_url = match resolve_pr_url(&ctx.work_db, &pr) {
        Ok(url) => url,
        Err(err) => {
            reject(GatekeeperRefusal::InvalidResolution, format!("{err:#}"));
            return;
        }
    };
    let ci = match discover_pr_failures(&ctx.server_state, &ctx.work_db, &pr_url).await {
        Ok(ci) => ci,
        Err(err) => {
            send_work_error(&ctx.sink, &ctx.request_id, &err);
            return;
        }
    };
    let targets = match resolve_bg_retry_targets(&ctx.server_state, &ci, &job, rerun_flag).await {
        Ok(list) => list,
        Err(err) => {
            reject(GatekeeperRefusal::InvalidResolution, format!("{err:#}"));
            return;
        }
    };

    for resolved in &targets {
        if resolved.incomplete_build.is_none()
            && resolved
                .job_record
                .as_ref()
                .and_then(|j| j.step_key.as_deref())
                .is_none_or(|key| key.trim().is_empty())
        {
            reject(
                GatekeeperRefusal::InvalidResolution,
                "Background retries require Buildkite metadata with a stable step key.".to_owned(),
            );
            return;
        }
    }

    // Acquire each unique per-PR/job_key lock once in deterministic sorted
    // order so parallel jobs or same-named steps in different pipelines never
    // deadlock by locking the same tokio mutex twice.
    let unique_lock_keys: BTreeSet<String> = targets
        .iter()
        .map(|resolved| resolved.job_key.trim().to_ascii_lowercase())
        .collect();
    let retry_locks: Vec<BgCiRetryLock> = unique_lock_keys
        .iter()
        .map(|key| ctx.server_state.background.bg_ci_retry_locks.lock_for(&pr_url, key))
        .collect();
    let mut lock_guards = Vec::with_capacity(retry_locks.len());
    for lock in &retry_locks {
        lock_guards.push(lock.lock().await);
    }

    // Pre-flight EVERY target (scope, per-head bound, in-flight check, and
    // infrastructure classification or explicit structured owner approval)
    // BEFORE mutating Buildkite on any target.
    let owner_approval_enabled = ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::OWNER_APPROVED_CI_RERUN_FLAG);
    let effective_head_for_limit = rerun_flag.then_some(ci.head_sha.as_deref()).flatten();
    let mut verified: Vec<VerifiedCiRetryTarget> = Vec::with_capacity(targets.len());
    for resolved in targets {
        let build_scope = resolved.build_scope();
        let owner_approval = if owner_approval_enabled
            && let Some(head) = ci.head_sha.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            match ctx.work_db.find_unused_owner_ci_rerun_approval(
                &binding,
                &pr_url,
                head,
                &[&resolved.job_name, &resolved.job_key, &resolved.job_id],
            ) {
                Ok(found) => found,
                Err(err) => {
                    send_gatekeeper_error(&ctx, &binding, err);
                    return;
                }
            }
        } else {
            None
        };
        if owner_approval.is_none()
            && let Err(err) = ctx.work_db.check_bg_ci_retry_allowed_for_head(
                &binding,
                &pr_url,
                effective_head_for_limit,
                &resolved.job_key,
                build_scope.as_deref(),
            )
        {
            send_gatekeeper_error(&ctx, &binding, err);
            return;
        }
        if let Some(record) = resolved.job_record.as_ref()
            && is_in_flight_or_passed_state(&record.outcome.state)
        {
            reject(
                GatekeeperRefusal::InvalidResolution,
                format!(
                    "Job `{}` (`{}`) is already `{}`; no retry needed.",
                    resolved.job_name, resolved.job_id, record.outcome.state
                ),
            );
            return;
        }
        if let Err(err) = record_incomplete_build(&ctx.work_db, &ci, &resolved) {
            send_work_error(&ctx.sink, &ctx.request_id, &err);
            return;
        }
        let raw_log = resolved.read_log().await.ok();
        let cleaned_tail = raw_log.as_deref().map(|raw| classifier_input(&ctx.server_state, raw));
        let classification = classify_resolved_job(
            &ctx.work_db,
            &pr_url,
            ci.head_sha.as_deref(),
            &resolved.job_id,
            resolved.job_record.as_ref(),
            cleaned_tail.as_deref().filter(|s| !s.is_empty()),
            resolved.incomplete_build.as_ref(),
        );
        if classification.verdict != "infra" && owner_approval.is_none() {
            let label = classification
                .signal_label
                .as_deref()
                .unwrap_or(&classification.verdict);
            let ev = classification.evidence.as_deref().unwrap_or("no infrastructure signal");
            boss_engine_runtime::audit::record_event(
                "bg_coordinator_ci_retry_refused",
                &serde_json::json!({
                    "event_id": binding.event_id,
                    "pr_url": pr_url,
                    "head_sha": ci.head_sha,
                    "job_name": resolved.job_name,
                    "job_id": resolved.job_id,
                    "verdict": classification.verdict,
                    "signal_label": label,
                    "evidence": ev,
                    "reason": reason,
                }),
            );
            reject(
                GatekeeperRefusal::NonInfraFailure,
                format!(
                    "Refused: background coordinator may only retry infrastructure-classified CI failures. \
                     Job `{}` on `{}` is classified as `{}` ({label}: {ev}). Escalate to the human instead.",
                    resolved.job_name, pr_url, classification.verdict
                ),
            );
            return;
        }
        let evidence = classification
            .evidence
            .clone()
            .or_else(|| classification.signal_label.clone())
            .unwrap_or_else(|| {
                if owner_approval.is_some() {
                    classification.verdict.clone()
                } else {
                    "infrastructure failure".to_owned()
                }
            });
        verified.push(VerifiedCiRetryTarget {
            resolved,
            classification,
            evidence,
            owner_approval,
        });
    }

    // Group verified targets by normalized `(job_key, owner_question_id)` so
    // parallel jobs or same-named steps across pipelines reserve once per key
    // without mixing owner-approved and automatic infrastructure reservations.
    struct RetryBucket {
        job_key: String,
        owner_question_id: Option<String>,
        targets: Vec<VerifiedCiRetryTarget>,
    }
    let mut grouped: Vec<RetryBucket> = Vec::new();
    for entry in verified {
        let job_key = entry.resolved.job_key.trim().to_ascii_lowercase();
        let owner_question_id = entry.owner_approval.as_ref().map(|a| a.question_id.clone());
        if let Some(last) = grouped.last_mut()
            && last.job_key == job_key
            && last.owner_question_id == owner_question_id
        {
            last.targets.push(entry);
        } else {
            grouped.push(RetryBucket {
                job_key,
                owner_question_id,
                targets: vec![entry],
            });
        }
    }

    let mut receipts: Vec<CiJobRetryReceipt> = Vec::new();
    let mut touched_owners: Vec<String> = Vec::new();
    for RetryBucket { targets: group, .. } in grouped {
        let first = &group[0];
        let build_scope = group.iter().find_map(|entry| entry.resolved.build_scope());
        let job_ids: Vec<&str> = group.iter().map(|entry| entry.resolved.job_id.as_str()).collect();
        let job_names: Vec<&str> = group.iter().map(|entry| entry.resolved.job_name.as_str()).collect();
        let detail = serde_json::json!({
            "pr_url": pr_url,
            "head_sha": ci.head_sha,
            "job_key": first.resolved.job_key,
            "job_name": first.resolved.job_name,
            "job_id": first.resolved.job_id,
            "job_ids": job_ids,
            "job_names": job_names,
            "build_id": first.resolved.build_id,
            "build_scope": build_scope.as_deref(),
            "verdict": first.classification.verdict,
            "classification_source": first.classification.source,
            "matched_signature": first.classification.matched_signature,
            "signal_label": first.classification.signal_label,
            "evidence": first.evidence,
            "reason": reason,
        });

        let action_id = if let Some(ref approval) = first.owner_approval {
            let head = ci.head_sha.as_deref().unwrap_or_default();
            match ctx.work_db.reserve_gatekeeper_ci_retry_for_owner_approval(
                &binding,
                &approval.question_id,
                &boss_work_db::OwnerCiRetryTarget {
                    pr_url: &pr_url,
                    head_sha: head,
                    job_key: &first.resolved.job_key,
                    build_scope: build_scope.as_deref(),
                },
                &[
                    &first.resolved.job_name,
                    &first.resolved.job_key,
                    &first.resolved.job_id,
                ],
                detail,
            ) {
                Ok(id) => id,
                Err(err) => {
                    send_gatekeeper_error(&ctx, &binding, err);
                    return;
                }
            }
        } else {
            match ctx.work_db.reserve_gatekeeper_ci_retry(
                &binding,
                &pr_url,
                &first.resolved.job_key,
                build_scope.as_deref(),
                detail,
            ) {
                Ok(id) => id,
                Err(err) => {
                    send_gatekeeper_error(&ctx, &binding, err);
                    return;
                }
            }
        };

        let mut completed_in_group = Vec::with_capacity(group.len());
        let mut succeeded_job_ids: Vec<String> = Vec::with_capacity(group.len());
        let mut retry_job_ids: Vec<Option<String>> = Vec::with_capacity(group.len());
        let mut provider_outputs: Vec<String> = Vec::with_capacity(group.len());
        let mut rebuilt_key: Option<String> = None;

        for VerifiedCiRetryTarget {
            resolved,
            classification,
            evidence,
            owner_approval,
        } in group
        {
            let provider_output = match resolved.retry().await {
                Ok(out) => out,
                Err(err) if incomplete_build::is_provider_timeout(&err) => {
                    send_work_error(
                        &ctx.sink,
                        &ctx.request_id,
                        anyhow!("timed out retrying CI job `{}`", resolved.job_id),
                    );
                    return;
                }
                Err(err) => {
                    if let Err(audit_err) = ctx.work_db.complete_gatekeeper_ci_retry(
                        &action_id,
                        serde_json::json!({
                            "status": "failed",
                            "error": format!("{err:#}"),
                            "failed_job_id": resolved.job_id,
                            "succeeded_job_ids": succeeded_job_ids,
                        }),
                    ) {
                        send_work_error(&ctx.sink, &ctx.request_id, &audit_err);
                        return;
                    }
                    send_work_error(&ctx.sink, &ctx.request_id, &err);
                    return;
                }
            };
            let retry_job_id = parse_retry_job_id(&provider_output);
            if rebuilt_key.is_none() {
                rebuilt_key = incomplete_build::rebuilt_key(&provider_output);
            }
            succeeded_job_ids.push(resolved.job_id.clone());
            retry_job_ids.push(retry_job_id.clone());
            provider_outputs.push(provider_output.clone());
            completed_in_group.push((
                resolved,
                classification,
                evidence,
                owner_approval,
                retry_job_id,
                provider_output,
            ));
        }

        let first_retry_job_id = retry_job_ids.first().and_then(|id| id.as_deref());
        if let Err(err) = ctx.work_db.complete_gatekeeper_ci_retry(
            &action_id,
            serde_json::json!({
                "status": "succeeded",
                "retry_job_id": first_retry_job_id,
                "retry_job_ids": retry_job_ids,
                "retry_build_key": rebuilt_key,
                "provider_output": provider_outputs.join("\n"),
            }),
        ) {
            send_work_error(&ctx.sink, &ctx.request_id, &err);
            return;
        }

        for (resolved, classification, evidence, owner_approval, retry_job_id, provider_output) in completed_in_group {
            if owner_approval.is_some() {
                let fallback_item = ctx
                    .work_db
                    .gatekeeper_event_detail(&binding.event_id)
                    .map(|d| d.event.work_item_id)
                    .unwrap_or_default();
                touched_owners.extend(record_owner_approved_retry_classification(
                    &ctx.work_db,
                    &fallback_item,
                    &ci,
                    &resolved,
                    &classification,
                    retry_job_id.as_deref(),
                ));
            } else if rerun_flag {
                touched_owners.extend(record_bg_retry_classification(
                    &ctx.work_db,
                    &binding,
                    &ci,
                    &resolved,
                    &classification,
                    retry_job_id.as_deref(),
                ));
            }

            boss_engine_runtime::audit::record_event(
                "bg_coordinator_ci_job_retried",
                &serde_json::json!({
                    "event_id": binding.event_id,
                    "action_id": action_id,
                    "pr_url": pr_url,
                    "head_sha": ci.head_sha,
                    "job_name": resolved.job_name,
                    "job_id": resolved.job_id,
                    "retry_job_id": retry_job_id,
                    "matched_signature": classification.matched_signature,
                    "signal_label": classification.signal_label,
                    "evidence": evidence,
                    "reason": reason,
                    "approved_by": owner_approval.as_ref().map(|_| boss_protocol::LAST_STATUS_ACTOR_HUMAN),
                    "owner_question_id": owner_approval.as_ref().map(|a| a.question_id.as_str()),
                    "pid": ctx.peer_pid,
                }),
            );

            receipts.push(
                CiJobRetryReceipt::builder()
                    .pr_url(pr_url.clone())
                    .maybe_head_sha(ci.head_sha.clone())
                    .job_name(resolved.job_name)
                    .job_id(resolved.job_id)
                    .maybe_build_id(resolved.build_id)
                    .maybe_retry_job_id(retry_job_id)
                    .provider_output(provider_output)
                    .classification_verdict(classification.verdict)
                    .maybe_matched_signature(classification.matched_signature)
                    .maybe_signal_label(classification.signal_label)
                    .evidence(evidence)
                    .reason(reason.clone())
                    .gatekeeper_action_id(action_id.clone())
                    .build(),
            );
        }
    }

    drop(lock_guards);

    if let Ok(event_detail) = ctx.work_db.gatekeeper_event_detail(&binding.event_id) {
        let event = event_detail.event;
        let mut touched: Vec<_> = (!event.work_item_id.is_empty())
            .then_some(event.work_item_id)
            .into_iter()
            .collect();
        touched.extend(touched_owners);
        touched.sort();
        touched.dedup();
        let mut products: Vec<_> = (!event.product_id.is_empty())
            .then_some(event.product_id.clone())
            .into_iter()
            .collect();
        if products.is_empty() {
            for id in &touched {
                if let Ok(item) = ctx.work_db.get_work_item(id) {
                    products.push(item.product_id().to_owned());
                }
            }
            products.sort();
            products.dedup();
        }
        if !products.is_empty() {
            publish_work_invalidation(
                &ctx.server_state,
                &ctx.session_id,
                &ctx.request_id,
                products.iter().map(|id| work_product_topic(id)).collect(),
                "gatekeeper_action",
                (!event.product_id.is_empty()).then_some(event.product_id),
                touched,
            )
            .await;
        }
    }

    let receipt = if receipts.len() == 1 {
        receipts.remove(0)
    } else {
        let joined_names = receipts
            .iter()
            .map(|r| r.job_name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let joined_output = receipts
            .iter()
            .map(|r| r.provider_output.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let mut first = receipts.remove(0);
        first.job_name = joined_names;
        first.provider_output = joined_output;
        first
    };

    send_response(&ctx.sink, &ctx.request_id, FrontendEvent::CiJobRetried { receipt });
}

/// Before withdrawing a pending question via the CI-retry path, verify that
/// every currently failed required check on the PR is covered by a succeeded
/// `retry_ci_job` action in this gatekeeper event (or is already running/passed).
pub(super) async fn verify_all_failed_checks_retried_if_applicable(
    ctx: &Dispatch,
    binding: &GatekeeperBinding,
    resolution: &GatekeeperResolution,
) -> Result<()> {
    if !ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::BG_COORDINATOR_INFRA_CI_RERUN_FLAG)
    {
        return Ok(());
    }
    if !ctx.work_db.is_ci_retry_withdrawal_candidate(binding, resolution)? {
        return Ok(());
    }
    let actions = ctx.work_db.list_gatekeeper_actions_for_event(&binding.event_id)?;
    let mut pr_url: Option<String> = None;
    let mut retried_job_ids: HashSet<String> = HashSet::new();
    let mut retried_incomplete_keys: HashSet<String> = HashSet::new();
    for action in &actions {
        if action.action_kind != GatekeeperActionKind::RetryCiJob {
            continue;
        }
        let Ok(detail) = serde_json::from_str::<serde_json::Value>(&action.detail_json) else {
            continue;
        };
        if detail.get("status").and_then(serde_json::Value::as_str) != Some("succeeded") {
            continue;
        }
        if pr_url.is_none() {
            pr_url = detail
                .get("pr_url")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        if let Some(id) = detail.get("job_id").and_then(serde_json::Value::as_str) {
            retried_job_ids.insert(id.to_owned());
        }
        if let Some(ids) = detail.get("job_ids").and_then(serde_json::Value::as_array) {
            for id in ids.iter().filter_map(serde_json::Value::as_str) {
                retried_job_ids.insert(id.to_owned());
            }
        }
        if detail
            .get("build_scope")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            && let Some(key) = detail.get("job_key").and_then(serde_json::Value::as_str)
        {
            retried_incomplete_keys.insert(key.trim().to_ascii_lowercase());
        }
    }
    let Some(pr_url) = pr_url else {
        return Ok(());
    };
    let ci = discover_pr_failures(&ctx.server_state, &ctx.work_db, &pr_url).await?;
    if !ci.currently_failing || ci.failures.is_empty() {
        return Ok(());
    }
    let (still_failed, _) = collect_still_failed_bg_targets(&ctx.server_state, &ci).await?;
    let unretried: Vec<String> = still_failed
        .into_iter()
        .filter(|target| {
            let covered_by_id = retried_job_ids.contains(&target.job_id);
            let covered_by_incomplete = target.incomplete_build.is_some()
                && retried_incomplete_keys.contains(&target.job_key.trim().to_ascii_lowercase());
            !covered_by_id && !covered_by_incomplete
        })
        .map(|target| format!("{} ({})", target.job_name, target.job_id))
        .collect();
    if !unretried.is_empty() {
        return Err(anyhow::Error::new(GatekeeperError {
            reason: GatekeeperRefusal::InvalidResolution,
            message: format!(
                "Cannot withdraw the pending question while required CI check(s) {} are still failed without a succeeded retry in this event.",
                unretried.join(", ")
            ),
        }));
    }
    Ok(())
}

fn send_gatekeeper_error(ctx: &Dispatch, binding: &GatekeeperBinding, error: anyhow::Error) {
    if let Some(error) = error.downcast_ref::<GatekeeperError>() {
        let response = if error.reason == GatekeeperRefusal::SupersededByOperator {
            FrontendEvent::GatekeeperSupersededByOperator {
                event_id: binding.event_id.clone(),
            }
        } else {
            FrontendEvent::GatekeeperRejected {
                event_id: Some(binding.event_id.clone()),
                reason: error.reason,
                message: error.message.clone(),
            }
        };
        send_response(&ctx.sink, &ctx.request_id, response);
    } else {
        send_work_error(&ctx.sink, &ctx.request_id, &error);
    }
}
