//! Engine-mediated CI job log reading (`ReadCiJobLog` / `bossctl ci log`) and
//! infrastructure-classified job retry (`RetryCiJob` / `bossctl ci retry`).
//!
//! Reuses `boss_ci_log_reader::failure_detail::parse_job` for bounded target
//! and error excerpt extraction and `boss_ci_log_reader::transient::classify_job`
//! (plus stored `ci_failure_classifications`) for infrastructure classification.

use std::collections::{BTreeSet, HashMap};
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
    FrontendEvent, FrontendRequest, GatekeeperRefusal,
};
use boss_work_db::gatekeeper_guard::{GatekeeperBinding, GatekeeperError};
use tokio::sync::Mutex;

use boss_ci_log_reader::{
    follow_retry_chain, is_in_flight_or_passed_state, is_terminal_failure_state, parse_retry_job_id,
};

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

struct DiscoveredPrCi {
    pr_url: String,
    head_sha: Option<String>,
    failures: Vec<RequiredCheckFailure>,
    currently_failing: bool,
}

async fn discover_pr_failures(server_state: &ServerState, work_db: &WorkDb, pr_url: &str) -> Result<DiscoveredPrCi> {
    let probe = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, server_state.merge_probe.probe(pr_url))
        .await
        .map_err(|_| anyhow!("timed out probing PR `{pr_url}`"))?
        .with_context(|| format!("failed to probe PR `{pr_url}`"))?;
    let head_sha = probe.head_ref_oid.clone().filter(|s| !s.trim().is_empty());
    let currently_failing = matches!(&probe.state,
        boss_engine_merge_poller::PrLifecycleState::Open(open)
            if matches!(open.ci, boss_engine_merge_poller::OpenPrCiStatus::Failing { .. }));
    let mut failures = match &probe.state {
        boss_engine_merge_poller::PrLifecycleState::Open(open) => match &open.ci {
            boss_engine_merge_poller::OpenPrCiStatus::Failing { failures } => failures.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    if failures.is_empty() {
        failures = fallback_stored_failures(work_db, pr_url, head_sha.as_deref());
    }
    Ok(DiscoveredPrCi {
        pr_url: pr_url.to_owned(),
        head_sha,
        failures,
        currently_failing,
    })
}

fn fallback_stored_failures(work_db: &WorkDb, pr_url: &str, head_sha: Option<&str>) -> Vec<RequiredCheckFailure> {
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
        Verdict::Indeterminate { reason } => CiJobFailureClassification::builder()
            .verdict("indeterminate")
            .source("live")
            .signal_label(reason.clone())
            .evidence(reason)
            .build(),
    }
}

pub(super) async fn handle_read_ci_job_log(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ReadCiJobLog { pr, job } = req else {
        unreachable!()
    };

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
    let cleaned_tail = resolved
        .read_log()
        .await
        .ok()
        .map(|raw| classifier_input(&server_state, &raw));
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

/// Authenticated background-coordinator CI job retry handler (dispatched via
/// `gatekeeper::handle` during an active evaluating gatekeeper event).
///
/// Enforces:
/// 1. Kill-switch feature flag (`bg_coordinator_ci_verbs`).
/// 2. Active event PR scope (the PR must belong to the active event's work item or revision chain).
/// 3. Per-PR/job rate limit (at most 1 background retry per job per hour).
/// 4. Infrastructure-only gate (reuses stored `ci_failure_classifications` and live `classify_job`;
///    refuses deterministic or indeterminate failures with `GatekeeperRefusal::NonInfraFailure`).
/// 5. Durable audit entry in `gatekeeper_actions` (`action_kind = 'retry_ci_job'`) with reason and evidence.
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
    let resolved = match resolve_retry_target(&ctx.server_state, &ci, &job).await {
        Ok(r) => r,
        Err(err) => {
            reject(GatekeeperRefusal::InvalidResolution, format!("{err:#}"));
            return;
        }
    };

    if resolved.incomplete_build.is_none()
        && resolved
            .job_record
            .as_ref()
            .and_then(|job| job.step_key.as_deref())
            .is_none_or(|key| key.trim().is_empty())
    {
        reject(
            GatekeeperRefusal::InvalidResolution,
            "Background retries require Buildkite metadata with a stable step key.".to_owned(),
        );
        return;
    }

    // Per-PR/job lock: PR probe and job resolution already ran without it,
    // and a slow provider on this job cannot block a retry of a different job.
    let retry_lock = ctx
        .server_state
        .background
        .bg_ci_retry_locks
        .lock_for(&pr_url, &resolved.job_key);
    let _guard = retry_lock.lock().await;

    let build_scope = resolved.build_scope();
    // Validate active-event PR scope and rate limit BEFORE touching Buildkite.
    if let Err(err) =
        ctx.work_db
            .check_bg_ci_retry_allowed(&binding, &pr_url, &resolved.job_key, build_scope.as_deref())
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

    if classification.verdict != "infra" {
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
        .unwrap_or_else(|| "infrastructure failure".to_owned());

    let detail = serde_json::json!({
        "pr_url": pr_url,
        "head_sha": ci.head_sha,
        "job_key": resolved.job_key,
        "job_name": resolved.job_name,
        "job_id": resolved.job_id,
        "build_id": resolved.build_id,
        "build_scope": build_scope.as_deref(),
        "verdict": classification.verdict,
        "classification_source": classification.source,
        "matched_signature": classification.matched_signature,
        "signal_label": classification.signal_label,
        "evidence": evidence,
        "reason": reason,
    });

    let action_id = match ctx.work_db.reserve_gatekeeper_ci_retry(
        &binding,
        &pr_url,
        &resolved.job_key,
        build_scope.as_deref(),
        detail.clone(),
    ) {
        Ok(id) => id,
        Err(err) => {
            send_gatekeeper_error(&ctx, &binding, err);
            return;
        }
    };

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
                serde_json::json!({"status": "failed", "error": format!("{err:#}")}),
            ) {
                send_work_error(&ctx.sink, &ctx.request_id, &audit_err);
                return;
            }
            send_work_error(&ctx.sink, &ctx.request_id, &err);
            return;
        }
    };

    let retry_job_id = parse_retry_job_id(&provider_output);
    if let Err(err) = ctx.work_db.complete_gatekeeper_ci_retry(
        &action_id,
        serde_json::json!({"status": "succeeded", "retry_job_id": retry_job_id,
            "retry_build_key": incomplete_build::rebuilt_key(&provider_output), "provider_output": provider_output}),
    ) {
        send_work_error(&ctx.sink, &ctx.request_id, &err);
        return;
    }

    boss_engine_runtime::audit::record_event(
        "bg_coordinator_ci_job_retried",
        &serde_json::json!({
            "event_id": binding.event_id,
            "action_id": action_id,
            "pr_url": pr_url,
            "job_name": resolved.job_name,
            "job_id": resolved.job_id,
            "retry_job_id": retry_job_id,
            "matched_signature": classification.matched_signature,
            "signal_label": classification.signal_label,
            "evidence": evidence,
            "reason": reason,
            "pid": ctx.peer_pid,
        }),
    );

    if let Ok(event_detail) = ctx.work_db.gatekeeper_event_detail(&binding.event_id) {
        let event = event_detail.event;
        publish_work_invalidation(
            &ctx.server_state,
            &ctx.session_id,
            &ctx.request_id,
            vec![work_product_topic(&event.product_id)],
            "gatekeeper_action",
            Some(event.product_id),
            vec![event.work_item_id],
        )
        .await;
    }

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
        .gatekeeper_action_id(action_id)
        .build();

    send_response(&ctx.sink, &ctx.request_id, FrontendEvent::CiJobRetried { receipt });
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
