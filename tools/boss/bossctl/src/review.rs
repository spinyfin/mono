//! `bossctl review` — operator control and inspection verbs for the
//! automated review pipeline.
//!
//! `review start --pr <n>` re-enqueues a `pr_review` execution for an
//! open PR on demand: the same dispatch path the engine's dead-review
//! auto-recovery sweep (`boss_engine::pr_review_recovery`) uses when a
//! reviewer dies mid-run. Useful for post-hoc review after an incident, or
//! a deliberate re-review after significant new commits.
//!
//! `review show <work-item>` is the read counterpart: it answers "was this
//! PR actually reviewed, and what did the reviewer conclude" from the
//! durable `pr_review_verdicts` row(s) the engine already writes, without a
//! direct database query. See its own doc comment below for why it lives
//! under `bossctl` rather than `boss` — the coordinator, not a worker, is
//! the caller who needs this.
//!
//! The inspection verbs ask the engine over its API ([`super::review_views`]).
//! While the `client_operator_api` flag is off the engine refuses, and they
//! read `state.db` directly as they did before.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use boss_engine::pr_review::{ReviewFindingConfidence, ReviewerReport, SupervisorVerdict};
use boss_engine::work::{ReviewScopeStatsFilter, ReviewVerdict, is_informative_gate_outcome};
use boss_protocol::{
    FrontendEvent, FrontendRequest, ProposalKind, ReviewBatch, ReviewBatchMember, ReviewDrivers,
    ReviewReportProposalPayload, ReviewScopeStatsReport, ReviewVerdictProposalPayload, WorkerProposal,
};
use boss_protocol_client_operator::v1 as proto;
use clap::Subcommand;

use super::connect;
use crate::api_client::{ApiClient, PermissionHint};
use crate::review_views::{
    self, BatchListing, BatchVerdict, LoadedMemberReport, MemberReport, PrStatusView, RenderedBatch,
    RenderedBatchMember, ReviewSummary, ReviewerReportView, VerdictView, finding_outcome_json, finding_outcomes_json,
    member_report_from_value, verdict_from_value,
};

#[derive(Subcommand, Debug)]
pub(crate) enum ReviewAction {
    /// Start or re-evaluate the automated review pipeline for a PR.
    ///
    /// Admits a batch for the current head, or re-evaluates the existing
    /// batch's pending members immediately after driver availability changes.
    /// Existing reports and running members are retained. Current quota,
    /// refusal, pool capacity, and unrelated retry holds still apply.
    /// For a merged PR, only re-evaluates an existing post-merge batch for
    /// that merge commit; never starts a new pre-merge review.
    Start {
        /// GitHub PR number (e.g. `1758` for `.../pull/1758`).
        #[arg(long = "pr")]
        pr_number: i64,
        /// Disambiguate when the same PR number exists in more than one
        /// repo. Matched as a substring against the bound PR URL.
        #[arg(long)]
        repo: Option<String>,
    },
    /// Show the review-verdict history for a work item: has it been
    /// reviewed, did it come back clean or with findings, and is the
    /// reviewed head still the PR's current head.
    ///
    /// Read-only — never mutates a verdict, re-enqueues a review, or
    /// resolves an attention item. Asks the engine over its API for the
    /// `pr_review_verdicts` rows (and the PR's last-polled head sha), so it
    /// needs an engine that answers. While the `client_operator_api` flag is
    /// off it reads `state.db` directly.
    Show {
        /// Work item id (task/chore). Accepts primary id or friendly
        /// short id; short ids resolve via the shared choke point.
        #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        work_item: String,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Show every review-batch/member row for a work item's review cycle:
    /// phase, status, resolved model/driver/effort per role, and timestamps.
    ///
    /// Read-only, over the same engine API as `review show`.
    /// Answers "what actually happened to this PR's automated review" at
    /// batch-member granularity — which role reported, which retried, which is
    /// still live — without a hand-rolled `state.db` query. Pass `--reports`
    /// to inline each reported member's findings, summary, and coverage (works
    /// for partial batches while other members are still pending).
    Batches {
        /// Work item id (task/chore). Accepts primary id or friendly
        /// short id; the friendly short-id forms accepted here are
        /// documented on `boss_protocol::work_item_id`.
        #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        work_item: String,
        /// Inline each reported member's structured review report under its
        /// member entry (and include each member's `report` object in `--json`).
        #[arg(long)]
        reports: bool,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Show the structured report submitted by a single review-batch member,
    /// addressed by its report proposal id (`prp_…`) or member id (`rvm_…`).
    ///
    /// Read-only, over the same engine API as `review show` and
    /// `review batches`. Works for partial batches (while sibling members
    /// are still pending) and completed batches. With `--json`, emits the
    /// stored report object verbatim.
    Report {
        /// Review-report proposal id (`prp_…`) or review-batch member id (`rvm_…`).
        #[arg(value_name = "PROPOSAL_OR_MEMBER_ID")]
        proposal_or_member_id: String,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// List every currently non-terminal (`collecting` / `supervising` /
    /// `applying`) review batch engine-wide, oldest first.
    ///
    /// Answers "is anything stuck right now" without knowing which work item
    /// to look at first — the read-only counterpart to
    /// `reap_inert_review_batches`, which acts on staleness rather than
    /// merely reporting it. Invoked as `bossctl review live-batches`.
    LiveBatches {
        /// Maximum number of batches to return.
        #[arg(long, default_value_t = 25)]
        limit: u32,
        /// Inline each reported member's structured review report under its
        /// member entry (and include each member's `report` object in `--json`).
        #[arg(long)]
        reports: bool,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Report durable scope-gate decision metrics per product and time window:
    /// trigger counts (A–D), decisions raised, answer breakdown (including
    /// unanswered), and median time to answer.
    Stats {
        /// Optional product id or slug filter.
        #[arg(long)]
        product: Option<String>,
        /// Inclusive start of the time window: relative duration (`7d`, `24h`,
        /// `30m`) or Unix epoch seconds.
        #[arg(long)]
        since: Option<String>,
        /// Inclusive end of the time window: relative duration or Unix epoch
        /// seconds.
        #[arg(long)]
        until: Option<String>,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Read or change the two-driver pre-merge code-review pair.
    ///
    /// Changes take effect for newly dispatched two-reviewer pre-merge batches;
    /// existing members keep their report slots. Unavailable unstarted reviewers,
    /// including light single-reviewer batches, can move to the current pair or
    /// eligible funded fallbacks with review_current_pair_fallback enabled.
    /// Disabling it restores the legacy light_review_agy_fallback routing.
    Drivers {
        #[command(subcommand)]
        action: Option<ReviewDriversAction>,
    },
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum ReviewDriversAction {
    /// Show the current pre-merge reviewer pair and eligible review drivers.
    Get,
    /// Persist two distinct eligible review drivers (e.g. `claude agy`).
    Set {
        /// First reviewer driver slug (e.g. `claude`, `codex`, `agy`).
        first: String,
        /// Second reviewer driver slug (must differ from `first`).
        second: String,
    },
}

/// `bossctl review show` — see [`ReviewAction::Show`].
///
/// Lives under `bossctl review` (a sibling of `review start`, which already
/// owns the review-pipeline verb namespace) rather than under `boss`: the
/// motivating case — "why was this task not reviewed" — is a coordinator
/// question, and `bossctl` is the Boss-only CLI the coordinator session
/// runs, not a worker-facing surface (see `bossctl`'s crate doc comment).
pub(crate) async fn review_show(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    work_item: String,
) -> Result<()> {
    let api = connect_api(socket_path, state_root.as_deref()).await?;
    let summary = match review_views::fetch_summary(&api, &work_item).await? {
        Some(summary) => summary,
        None => summary_from_db(state_root, &work_item)?,
    };
    print_summary(json, summary)
}

async fn connect_api(socket_path: &Option<String>, state_root: Option<&Path>) -> Result<ApiClient> {
    ApiClient::connect_for_state(socket_path, state_root, PermissionHint::CoordinatorAllowed).await
}

/// [`review_show`]'s reads from `state.db`, for while the engine has them off.
fn summary_from_db(state_root: Option<PathBuf>, work_item: &str) -> Result<ReviewSummary> {
    let db = super::open_state_db_read_only(state_root)?;
    // Shared choke point: short ids resolve (or hard-error) before the
    // PR-status lookup so a bare T-form never reports "unknown work item"
    // when the row exists under its primary id.
    // Strict: only work-item ids — a typo must not report "unknown work
    // item" after a quiet pass-through of the bogus literal.
    let work_item = db
        .resolve_work_item_ref_strict(work_item)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    // `get_pr_status_snapshot` returns `Ok(None)` ONLY when the `tasks` row
    // itself is absent or soft-deleted (see its doc comment) — never for a
    // work item that merely has no PR yet.
    let Some(pr_status) = db
        .get_pr_status_snapshot(&work_item)
        .context("reading PR status snapshot")?
    else {
        return Ok(ReviewSummary {
            work_item_id: work_item,
            pr_status: None,
            history: Vec::new(),
            batch_verdicts: Vec::new(),
            finding_outcomes: Vec::new(),
        });
    };
    let history = db
        .review_verdicts_for_work_item(&work_item)
        .context("reading review verdict history")?;
    let cycle_root_id = db
        .resolve_review_cycle_root(&work_item)
        .context("resolving review cycle root")?;
    let batches = db
        .review_batches_for_cycle_root(&cycle_root_id)
        .context("reading review batches")?;
    let batch_verdicts = batches
        .into_iter()
        .filter(|batch| batch.final_verdict_proposal_id.is_some())
        .map(|batch| {
            let verdict = batch_verdict(&db, &batch);
            (batch, verdict)
        })
        .collect();

    let finding_outcomes = history
        .iter()
        .map(|verdict| {
            let records = db
                .review_finding_outcomes(&verdict.id)?
                .iter()
                .map(finding_outcome_record_json)
                .collect::<Result<Vec<_>>>()?;
            let finding_ids = db.review_verdict_finding_ids(&verdict.id)?;
            Ok(finding_outcomes_json(&verdict.id, records, !finding_ids.is_empty()))
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(ReviewSummary {
        work_item_id: work_item,
        pr_status: Some(PrStatusView {
            pr_url: pr_status.pr_url,
            head_sha: pr_status.head_sha,
            observed_at: pr_status.observed_at,
        }),
        history: history.into_iter().map(verdict_view).collect(),
        batch_verdicts,
        finding_outcomes,
    })
}

fn verdict_view(v: ReviewVerdict) -> VerdictView {
    VerdictView {
        informative: is_informative_gate_outcome(&v.gate_outcome),
        id: v.id,
        execution_id: v.execution_id,
        work_item_id: v.work_item_id,
        head_sha: v.head_sha,
        findings_count: v.findings_count,
        held_back_finding_ids: v.held_back_finding_ids,
        revision_warranted: v.revision_warranted,
        gate_outcome: v.gate_outcome,
        revision_task_id: v.revision_task_id,
        created_at: v.created_at,
    }
}

fn print_summary(json: bool, summary: ReviewSummary) -> Result<()> {
    let ReviewSummary {
        work_item_id: work_item,
        pr_status,
        history,
        batch_verdicts,
        finding_outcomes,
    } = summary;
    // No status means the work item itself is unknown or deleted. Say so
    // rather than let a bare id typo come back looking like a valid negative
    // verdict.
    let Some(pr_status) = pr_status else {
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "work_item_id": work_item,
                    "work_item_exists": false,
                })
            );
            return Ok(());
        }
        bail!("unknown or deleted work item: {work_item}");
    };
    let latest_informative = history.iter().find(|v| v.informative);
    let current_head_sha = pr_status.head_sha.clone();
    // `None` means "can't tell" (no informative verdict yet, or the PR head
    // has never been polled) — deliberately distinct from `Some(false)`, so
    // a caller never confuses "unknown" with "confirmed current".
    let reviewed_head_is_stale = reviewed_head_staleness(
        latest_informative.and_then(|v| v.head_sha.as_deref()),
        current_head_sha.as_deref(),
    );

    if json {
        println!(
            "{}",
            serde_json::json!({
                "work_item_id": work_item,
                "pr_url": pr_status.pr_url,
                "current_head_sha": current_head_sha,
                "current_head_observed_at": pr_status.observed_at,
                "latest_informative_verdict": latest_informative.map(verdict_json),
                "reviewed_head_is_stale": reviewed_head_is_stale,
                "history": history.iter().map(verdict_json_with_informative_flag).collect::<Vec<_>>(),
                "finding_outcomes": finding_outcomes,
                "batch_verdicts": batch_verdicts.iter().map(|(batch, verdict)| serde_json::json!({
                    "batch_id": batch.id,
                    "target_sha": batch.target_sha,
                    "verdict": batch_verdict_json(verdict),
                })).collect::<Vec<_>>(),
            })
        );
        return Ok(());
    }

    println!("work item: {work_item}");
    match pr_status.pr_url.as_deref() {
        Some(pr_url) => {
            println!("  pr:           {pr_url}");
            println!(
                "  current head: {} (as of {})",
                current_head_sha.as_deref().unwrap_or("(not yet probed)"),
                pr_status.observed_at.as_deref().unwrap_or("(never observed)"),
            );
        }
        None => println!("  pr: (none bound to this work item yet)"),
    }
    println!();

    match latest_informative {
        None if history.is_empty() => {
            println!("never reviewed — no pr_review pass has completed for this work item");
        }
        None => {
            let mut outcomes: Vec<&str> = history.iter().map(|v| v.gate_outcome.as_str()).collect();
            outcomes.sort_unstable();
            outcomes.dedup();
            println!(
                "no informative verdict — {} pass(es) recorded ({})",
                history.len(),
                outcomes.join(", "),
            );
        }
        Some(v) => {
            println!("latest informative verdict:");
            println!("  outcome:            {}", v.gate_outcome);
            println!("  findings:           {}", v.findings_count);
            println!("  held back on re-raise: {}", v.held_back_finding_ids.join(", "));
            println!("  revision warranted: {}", v.revision_warranted);
            println!(
                "  revision task:      {}",
                v.revision_task_id.as_deref().unwrap_or("(none)")
            );
            println!("  reviewed head:      {}", v.head_sha.as_deref().unwrap_or("(unknown)"));
            println!("  recorded at:        {}", v.created_at);
            match reviewed_head_is_stale {
                Some(true) => println!(
                    "  ** STALE — the PR has moved since this review; current head is {} **",
                    current_head_sha.as_deref().unwrap_or("(unknown)")
                ),
                Some(false) => println!("  reviewed head matches the last-polled head"),
                None => {}
            }
        }
    }

    if history.len() > 1 || (latest_informative.is_none() && !history.is_empty()) {
        println!();
        println!("full history ({} pass(es), most recent first):", history.len());
        for v in &history {
            let tag = if v.informative { "informative" } else { "skipped    " };
            println!(
                "  [{tag}] {:<26} findings={:<3} head={:<10} {} held back on re-raise: {}",
                v.gate_outcome,
                v.findings_count,
                v.head_sha.as_deref().unwrap_or("-"),
                v.created_at,
                v.held_back_finding_ids.join(", "),
            );
        }
    }

    for entry in &finding_outcomes {
        let Some(verdict_id) = finding_outcome_history_heading(entry) else {
            continue;
        };
        println!("finding outcome history for {verdict_id}:");
        if entry["records"].as_array().is_some_and(Vec::is_empty) {
            println!("  no structured outcomes submitted");
        }
        for record in entry["records"].as_array().into_iter().flatten() {
            println!("  {} outcome set:", record["state"].as_str().unwrap_or("unknown"));
            for finding in record["outcomes"].as_array().into_iter().flatten() {
                println!(
                    "  {}: {} — {}{} (execution {})",
                    finding["finding_id"].as_str().unwrap_or("?"),
                    finding["outcome"].as_str().unwrap_or("?"),
                    finding["reason"].as_str().unwrap_or(""),
                    finding["commit_sha"]
                        .as_str()
                        .map(|sha| format!(" commit {sha}"))
                        .unwrap_or_default(),
                    record["execution_id"].as_str().unwrap_or("?")
                );
            }
        }
    }

    for (batch, verdict) in &batch_verdicts {
        println!("batch {} verdict (head {}):", batch.id, batch.target_sha);
        print_verdict(verdict);
    }

    Ok(())
}

fn finding_outcome_history_heading(entry: &serde_json::Value) -> Option<&str> {
    let records_empty = entry["records"].as_array().is_some_and(Vec::is_empty);
    if records_empty && !entry["needs_outcomes"].as_bool().unwrap_or(false) {
        return None;
    }
    Some(entry["verdict_id"].as_str().unwrap_or("unknown"))
}

fn finding_outcome_record_json(record: &WorkerProposal) -> Result<serde_json::Value> {
    finding_outcome_json(
        &record.execution_id,
        &record.id,
        record.state,
        &record.created_at,
        &record.payload_json,
    )
}

/// `bossctl review batches <work-item>` — see [`ReviewAction::Batches`].
pub(crate) async fn review_batches(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    work_item: String,
    include_reports: bool,
) -> Result<()> {
    let api = connect_api(socket_path, state_root.as_deref()).await?;
    let listing = match review_views::fetch_batches(&api, &work_item, include_reports).await? {
        Some(listing) => listing,
        None => batches_from_db(state_root, &work_item, include_reports)?,
    };
    print_batches(json, &listing);
    Ok(())
}

/// [`review_batches`]' reads from `state.db`, for while the engine has them off.
fn batches_from_db(state_root: Option<PathBuf>, work_item: &str, include_reports: bool) -> Result<BatchListing> {
    let db = super::open_state_db_read_only(state_root)?;
    let work_item = db
        .resolve_work_item_ref_strict(work_item)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    // A revision task is never its own review-cycle root — its batches are
    // filed under the chain root that owns the PR — so resolve to the root
    // before querying. Without this, handing the command a revision's own
    // id silently reads as "no batches exist" even when the chain root
    // holds the full history for that revision cycle.
    let cycle_root_id = db
        .resolve_review_cycle_root(&work_item)
        .context("resolving review cycle root")?;
    let batches = db
        .review_batches_for_cycle_root(&cycle_root_id)
        .context("reading review batches")?;
    Ok(BatchListing {
        work_item_id: work_item,
        cycle_root_id,
        batches: load_batches(&db, batches, include_reports)?,
    })
}

fn load_batches(
    db: &boss_engine::work::WorkDb,
    batches: Vec<ReviewBatch>,
    include_reports: bool,
) -> Result<Vec<RenderedBatch>> {
    batches
        .into_iter()
        .map(|batch| {
            let members = load_batch_members(db, &batch.id, include_reports)?;
            let verdict = batch_verdict(db, &batch);
            Ok(RenderedBatch {
                batch,
                members,
                verdict,
            })
        })
        .collect()
}

fn batches_json(batches: &[RenderedBatch]) -> Vec<serde_json::Value> {
    batches
        .iter()
        .map(|rendered| batch_json(&rendered.batch, &rendered.members, &rendered.verdict))
        .collect()
}

fn print_batches(json: bool, listing: &BatchListing) {
    let BatchListing {
        work_item_id: work_item,
        cycle_root_id,
        batches,
    } = listing;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "work_item_id": work_item,
                "cycle_root_id": cycle_root_id,
                "batches": batches_json(batches),
            })
        );
        return;
    }

    // Always name the resolved cycle root when it differs from the id the
    // caller passed in, so an empty result (a real "no batches" for that
    // root) never reads the same as a lookup that silently resolved to the
    // wrong row.
    let resolved_suffix = if cycle_root_id == work_item {
        String::new()
    } else {
        format!(" (resolved to chain root {cycle_root_id})")
    };

    if batches.is_empty() {
        println!("no review batches recorded for {work_item}{resolved_suffix}");
        return;
    }
    println!(
        "review batches for {work_item}{resolved_suffix} ({} total, newest first):",
        batches.len()
    );
    for rendered in batches {
        print_batch(&rendered.batch, &rendered.members, &rendered.verdict, None);
    }
}

/// `bossctl review report <proposal-id | member-id>` — see [`ReviewAction::Report`].
pub(crate) async fn review_report(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    id: String,
) -> Result<()> {
    let api = connect_api(socket_path, state_root.as_deref()).await?;
    let ReviewerReportView {
        proposal_id,
        member,
        report,
    } = match review_views::fetch_report(&api, &id).await? {
        Some(view) => view,
        None => resolve_review_report(&super::open_state_db_read_only(state_root)?, &id)?,
    };

    if json {
        println!("{}", serde_json::to_string(&report.raw)?);
        return Ok(());
    }

    print_standalone_report(&proposal_id, member.as_ref(), &report.parsed);
    Ok(())
}

/// `bossctl review live-batches` — see [`ReviewAction::LiveBatches`].
pub(crate) async fn review_live_batches(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    limit: u32,
    include_reports: bool,
) -> Result<()> {
    let api = connect_api(socket_path, state_root.as_deref()).await?;
    let batches = match review_views::fetch_live_batches(&api, limit, include_reports).await? {
        Some(batches) => batches,
        None => live_batches_from_db(state_root, limit, include_reports)?,
    };

    if json {
        println!("{}", serde_json::json!({ "batches": batches_json(&batches) }));
        return Ok(());
    }

    if batches.is_empty() {
        println!("no live (non-terminal) review batches");
        return Ok(());
    }
    println!("{} live review batch(es), oldest first:", batches.len());
    for rendered in &batches {
        let batch = &rendered.batch;
        print_batch(
            batch,
            &rendered.members,
            &rendered.verdict,
            Some(batch.cycle_root_id.as_str()),
        );
    }
    Ok(())
}

/// [`review_live_batches`]' reads from `state.db`, for while the engine has
/// them off.
fn live_batches_from_db(state_root: Option<PathBuf>, limit: u32, include_reports: bool) -> Result<Vec<RenderedBatch>> {
    let db = super::open_state_db_read_only(state_root)?;
    let batches = db
        .list_live_review_batches(i64::from(limit))
        .context("reading live review batches")?;
    load_batches(&db, batches, include_reports)
}

fn parse_window_bound(flag: &str, raw: &str, now_secs: i64) -> Result<i64> {
    let trimmed = raw.trim();
    if let Ok(epoch) = trimmed.parse::<i64>() {
        return Ok(epoch);
    }
    let duration_ms = bossctl_offline_args::parse_duration_ms(flag, trimmed)?;
    let duration_secs = i64::try_from(duration_ms / 1_000).context("duration out of range")?;
    Ok(now_secs.saturating_sub(duration_secs))
}

fn format_median(secs: Option<i64>) -> String {
    match secs {
        None => "-".to_owned(),
        Some(s) if s < 60 => format!("{s}s"),
        Some(s) if s < 3600 => format!("{}m{}s", s / 60, s % 60),
        Some(s) => format!("{}h{}m", s / 3600, (s % 3600) / 60),
    }
}

/// `bossctl review stats` — see [`ReviewAction::Stats`].
pub(crate) async fn review_stats(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    product: Option<String>,
    since: Option<String>,
    until: Option<String>,
) -> Result<()> {
    let now_secs = i64::try_from(super::now_epoch_ms() / 1_000).unwrap_or(i64::MAX);
    let since_epoch_s = since
        .as_deref()
        .map(|raw| parse_window_bound("--since", raw, now_secs))
        .transpose()?;
    let until_epoch_s = until
        .as_deref()
        .map(|raw| parse_window_bound("--until", raw, now_secs))
        .transpose()?;
    if let (Some(s), Some(u)) = (since_epoch_s, until_epoch_s)
        && s > u
    {
        bail!("--since ({s}) must not be after --until ({u})");
    }
    let api = connect_api(socket_path, state_root.as_deref()).await?;
    let body = proto::GetReviewScopeStatsRequest {
        product: product.clone(),
        since_epoch_s,
        until_epoch_s,
    };
    let report = match review_views::fetch_scope_stats(&api, body).await? {
        Some(report) => report,
        None => scope_stats_from_db(
            state_root,
            &ReviewScopeStatsFilter {
                product,
                since_epoch_s,
                until_epoch_s,
            },
        )?,
    };
    print_stats(json, &report)
}

/// [`review_stats`]' read from `state.db`, for while the engine has it off.
fn scope_stats_from_db(state_root: Option<PathBuf>, filter: &ReviewScopeStatsFilter) -> Result<ReviewScopeStatsReport> {
    let db = super::open_state_db_read_only(state_root)?;
    db.review_scope_stats(filter).context("reading review scope-gate stats")
}

fn print_stats(json: bool, report: &ReviewScopeStatsReport) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(report)?);
        return Ok(());
    }

    if report.products.is_empty() {
        println!("no review scope-gate decisions recorded in window");
        return Ok(());
    }
    println!(
        "{:<24} {:>9} {:>8} {:>3} {:>3} {:>3} {:>3} {:>8} {:>7} {:>9} {:>10} {:>10}",
        "product",
        "decisions",
        "findings",
        "A",
        "B",
        "C",
        "D",
        "in_scope",
        "dropped",
        "follow_up",
        "unanswered",
        "median_tta"
    );
    for row in &report.products {
        let s = &row.stats;
        println!(
            "{:<24} {:>9} {:>8} {:>3} {:>3} {:>3} {:>3} {:>8} {:>7} {:>9} {:>10} {:>10}",
            row.product_slug,
            s.decisions_raised,
            s.findings_held,
            s.by_trigger.a,
            s.by_trigger.b,
            s.by_trigger.c,
            s.by_trigger.d,
            s.by_answer.in_scope,
            s.by_answer.dropped,
            s.by_answer.follow_up,
            s.by_answer.unanswered,
            format_median(s.median_time_to_answer_secs),
        );
    }
    let t = &report.totals;
    println!(
        "{:<24} {:>9} {:>8} {:>3} {:>3} {:>3} {:>3} {:>8} {:>7} {:>9} {:>10} {:>10}",
        "TOTAL",
        t.decisions_raised,
        t.findings_held,
        t.by_trigger.a,
        t.by_trigger.b,
        t.by_trigger.c,
        t.by_trigger.d,
        t.by_answer.in_scope,
        t.by_answer.dropped,
        t.by_answer.follow_up,
        t.by_answer.unanswered,
        format_median(t.median_time_to_answer_secs),
    );
    println!("product trigger in_scope dropped follow_up unanswered");
    for (product, stats) in report
        .products
        .iter()
        .map(|row| (row.product_slug.as_str(), &row.stats))
        .chain(std::iter::once(("TOTAL", &report.totals)))
    {
        for (trigger, counts) in &stats.by_trigger_answer {
            println!(
                "{product} {} {} {} {} {}",
                trigger.to_uppercase(),
                counts.in_scope,
                counts.dropped,
                counts.follow_up,
                counts.unanswered
            );
        }
    }
    Ok(())
}

fn load_batch_members(
    db: &boss_engine::work::WorkDb,
    batch_id: &str,
    include_reports: bool,
) -> Result<Vec<RenderedBatchMember>> {
    let members = db
        .review_batch_members(batch_id)
        .with_context(|| format!("reading members for review batch {batch_id}"))?;
    Ok(members
        .into_iter()
        .map(|member| {
            let report = include_reports.then(|| member_report(db, &member));
            RenderedBatchMember { member, report }
        })
        .collect())
}

fn parse_member_report_proposal(proposal: &WorkerProposal) -> std::result::Result<LoadedMemberReport, String> {
    if proposal.kind != ProposalKind::ReviewReport {
        return Err(format!(
            "proposal {} has kind {}, expected {}",
            proposal.id,
            proposal.kind,
            ProposalKind::ReviewReport
        ));
    }
    let payload: ReviewReportProposalPayload = serde_json::from_str(&proposal.payload_json)
        .map_err(|err| format!("parsing report proposal {}: {err}", proposal.id))?;
    member_report_from_value(&proposal.id, payload.report)
}

fn load_member_report(
    db: &boss_engine::work::WorkDb,
    proposal_id: &str,
) -> std::result::Result<LoadedMemberReport, String> {
    let proposal = db
        .get_worker_proposal(proposal_id)
        .map_err(|err| format!("reading report proposal {proposal_id}: {err}"))?;
    parse_member_report_proposal(&proposal)
}

fn member_report(db: &boss_engine::work::WorkDb, member: &ReviewBatchMember) -> MemberReport {
    let Some(proposal_id) = member.report_proposal_id.as_deref() else {
        return Ok(None);
    };
    load_member_report(db, proposal_id).map(Some)
}

fn resolve_review_report(db: &boss_engine::work::WorkDb, id: &str) -> Result<ReviewerReportView> {
    if let Some(member) = db.review_batch_member(id).context("looking up review batch member")? {
        let Some(proposal_id) = member.report_proposal_id.clone() else {
            bail!(
                "review batch member {} ({}, status={}) has not submitted a report yet",
                member.id,
                member.role,
                member.status
            );
        };
        let report = load_member_report(db, &proposal_id).map_err(|err| anyhow::anyhow!("{err}"))?;
        return Ok(ReviewerReportView {
            proposal_id,
            member: Some(member),
            report,
        });
    }

    if let Some(proposal) = db.find_worker_proposal(id).context("looking up worker proposal")? {
        let report = parse_member_report_proposal(&proposal).map_err(|err| anyhow::anyhow!("{err}"))?;
        let member = db
            .review_batch_member_for_report_proposal(&proposal.id)
            .context("looking up review batch member for report proposal")?;
        return Ok(ReviewerReportView {
            proposal_id: proposal.id,
            member,
            report,
        });
    }

    bail!("no review batch member or proposal found for id {id}");
}

fn batch_verdict(db: &boss_engine::work::WorkDb, batch: &ReviewBatch) -> BatchVerdict {
    let Some(proposal_id) = batch.final_verdict_proposal_id.as_deref() else {
        return Ok(None);
    };
    let proposal = db
        .get_worker_proposal(proposal_id)
        .map_err(|err| format!("reading verdict proposal {proposal_id}: {err}"))?;
    let payload: ReviewVerdictProposalPayload = serde_json::from_str(&proposal.payload_json)
        .map_err(|err| format!("parsing verdict proposal {proposal_id}: {err}"))?;
    verdict_from_value(proposal_id, payload.verdict)
}

fn confidence_label(confidence: &ReviewFindingConfidence) -> &'static str {
    match confidence {
        ReviewFindingConfidence::High => "high",
        ReviewFindingConfidence::Medium => "medium",
        ReviewFindingConfidence::Low => "low",
    }
}

fn format_finding_location(file: &str, location: Option<&str>) -> String {
    match location.map(str::trim).filter(|loc| !loc.is_empty()) {
        Some(loc) => format!("{file}:{loc}"),
        None => file.to_owned(),
    }
}

fn format_string_list(items: &[String]) -> String {
    if items.is_empty() {
        "(none)".to_owned()
    } else {
        items.join(", ")
    }
}

fn push_labeled_text(lines: &mut Vec<String>, indent: &str, label: &str, value: &str) {
    let mut parts = value.lines();
    match parts.next() {
        Some(first) => {
            lines.push(format!("{indent}{label} {first}"));
            let pad = " ".repeat(label.len() + 1);
            for rest in parts {
                lines.push(format!("{indent}{pad}{rest}"));
            }
        }
        None => lines.push(format!("{indent}{label} (none)")),
    }
}

/// Human-readable lines for one member's [`ReviewerReport`]: summary, coverage
/// (files inspected/omitted and limitations), and every finding with severity,
/// file/location, title, and body fields.
fn report_lines(report: &ReviewerReport, indent: &str) -> Vec<String> {
    let mut lines = Vec::new();
    push_labeled_text(&mut lines, indent, "summary:", &report.summary);
    lines.push(format!("{indent}coverage:"));
    lines.push(format!(
        "{indent}  files inspected ({}): {}",
        report.coverage.files_inspected.len(),
        format_string_list(&report.coverage.files_inspected),
    ));
    lines.push(format!(
        "{indent}  files omitted ({}): {}",
        report.coverage.files_omitted.len(),
        format_string_list(&report.coverage.files_omitted),
    ));
    if report.coverage.limitations.is_empty() {
        lines.push(format!("{indent}  limitations (0): (none)"));
    } else {
        lines.push(format!(
            "{indent}  limitations ({}):",
            report.coverage.limitations.len()
        ));
        let item_indent = format!("{indent}    ");
        for limitation in &report.coverage.limitations {
            push_labeled_text(&mut lines, &item_indent, "-", limitation);
        }
    }
    if report.findings.is_empty() {
        lines.push(format!("{indent}findings (0): (none)"));
    } else {
        lines.push(format!("{indent}findings ({}):", report.findings.len()));
        let detail_indent = format!("{indent}    ");
        for finding in &report.findings {
            let id_prefix = finding.id.as_deref().map(|id| format!("{id} ")).unwrap_or_default();
            let loc = format_finding_location(&finding.file, finding.location.as_deref());
            lines.push(format!(
                "{indent}  - [{severity}/{category}, confidence={confidence}] {id_prefix}{loc} — {title}",
                severity = finding.severity.as_str(),
                category = finding.category.as_str(),
                confidence = confidence_label(&finding.confidence),
                title = finding.title,
            ));
            push_labeled_text(&mut lines, &detail_indent, "problem:      ", &finding.problem);
            push_labeled_text(&mut lines, &detail_indent, "impact:       ", &finding.impact);
            push_labeled_text(&mut lines, &detail_indent, "suggested fix:", &finding.suggested_fix);
            for (index, change) in finding.required_changes.iter().enumerate() {
                push_labeled_text(&mut lines, &detail_indent, &format!("{}.", index + 1), change);
            }
            push_labeled_text(&mut lines, &detail_indent, "evidence:     ", &finding.static_evidence);
            if finding.needs_runtime_verification {
                lines.push(format!("{detail_indent}runtime check: required"));
            }
        }
    }
    lines
}

fn print_standalone_report(proposal_id: &str, member: Option<&ReviewBatchMember>, report: &ReviewerReport) {
    println!(
        "report {proposal_id} (batch {}, {}, head {})",
        report.batch_id, report.phase, report.target_sha
    );
    println!("  pr:      {}", report.pr_url);
    if let Some(member) = member {
        println!(
            "  member:  {} [{}] attempt={} status={} model={}",
            member.id, member.role, member.attempt, member.status, member.resolved_model
        );
    }
    for line in report_lines(report, "  ") {
        println!("{line}");
    }
}

fn print_member_report(report: &MemberReport) {
    match report {
        Ok(Some(loaded)) => {
            for line in report_lines(&loaded.parsed, "      ") {
                println!("{line}");
            }
        }
        Ok(None) => {}
        Err(err) => println!("      (report unreadable: {err})"),
    }
}

/// Human-readable lines for a consolidated verdict: each finding with its id
/// and the leaf findings it merged, then every leaf finding the supervisor
/// dropped with its reason. A legacy verdict (no ids, no `rejected`) renders
/// its findings without ids and says so rather than implying nothing was
/// dropped.
fn verdict_lines(verdict: &SupervisorVerdict) -> Vec<String> {
    let mut lines = vec![format!(
        "    {} finding(s), {} rejected leaf finding(s), {} contradiction(s){}",
        verdict.findings.len(),
        verdict.rejected.len(),
        verdict.contradictions.len(),
        if verdict.is_legacy() {
            " [legacy verdict: no finding ids or rejected record]"
        } else {
            ""
        },
    )];
    for finding in &verdict.findings {
        lines.push(format!(
            "    finding {} [{}] {} (sources: {})",
            finding.id.as_deref().unwrap_or("(no id)"),
            finding.severity.as_str(),
            finding.title,
            finding.sources.join(", "),
        ));
    }
    for rejected in &verdict.rejected {
        lines.push(format!(
            "    rejected {}: {}",
            rejected.leaf_finding_id, rejected.reason
        ));
    }
    lines
}

fn print_verdict(verdict: &BatchVerdict) {
    match verdict {
        Ok(Some(verdict)) => verdict_lines(verdict).iter().for_each(|line| println!("{line}")),
        Ok(None) => {}
        Err(err) => println!("    (verdict unreadable: {err})"),
    }
}

fn print_batch(batch: &ReviewBatch, members: &[RenderedBatchMember], verdict: &BatchVerdict, cycle_root: Option<&str>) {
    println!("batch {} [{}/{}]", batch.id, batch.phase, batch.status);
    if let Some(cycle_root) = cycle_root {
        println!("  cycle root:  {cycle_root}");
    }
    println!("  pr:          {}", batch.pr_url);
    println!("  profile:     {}", batch.classification.profile);
    println!("  target sha:  {}", batch.target_sha);
    if let Some(merge_sha) = batch.merge_sha.as_deref() {
        println!("  merge sha:   {merge_sha}");
    }
    println!("  created at:  {}", batch.created_at);
    println!("  updated at:  {}", batch.updated_at);
    println!(
        "  completed:   {}",
        batch.completed_at.as_deref().unwrap_or("(not yet)")
    );
    println!(
        "  verdict:     {}",
        batch.final_verdict_proposal_id.as_deref().unwrap_or("(none staged)")
    );
    if let Some(reason) = batch.quota_parked_reason.as_deref() {
        println!("  parked:      {reason}");
        if let Some(at) = batch.quota_parked_until {
            println!(
                "  retry at:    {}",
                boss_engine_utils::format_local::format_local_ms(at.saturating_mul(1000))
            );
        }
    }
    print_verdict(verdict);
    println!("  members:");
    for entry in members {
        let member = &entry.member;
        println!(
            "    [{role}] id={id} attempt={attempt} status={status} driver={driver} model={model} effort={effort}",
            role = member.role,
            id = member.id,
            attempt = member.attempt,
            status = member.status,
            driver = member.requested_driver,
            model = member.resolved_model,
            effort = member.provider_effort,
        );
        println!(
            "      execution={exec} created={created} updated={updated} terminal={terminal} report={report}",
            exec = member.execution_id.as_deref().unwrap_or("(none)"),
            created = member.created_at,
            updated = member.updated_at,
            terminal = member.terminal_at.as_deref().unwrap_or("(not yet)"),
            report = member.report_proposal_id.as_deref().unwrap_or("(none)"),
        );
        if let Some(report) = &entry.report {
            print_member_report(report);
        }
    }
}

fn batch_verdict_json(verdict: &BatchVerdict) -> serde_json::Value {
    match verdict {
        Ok(Some(verdict)) => serde_json::to_value(verdict).unwrap_or(serde_json::Value::Null),
        Ok(None) => serde_json::Value::Null,
        Err(err) => serde_json::json!({ "unreadable": err }),
    }
}

fn member_report_json(report: &MemberReport) -> serde_json::Value {
    match report {
        Ok(Some(loaded)) => loaded.raw.clone(),
        Ok(None) => serde_json::Value::Null,
        Err(err) => serde_json::json!({ "unreadable": err }),
    }
}

fn batch_json(batch: &ReviewBatch, members: &[RenderedBatchMember], verdict: &BatchVerdict) -> serde_json::Value {
    serde_json::json!({
        "id": batch.id,
        "cycle_root_id": batch.cycle_root_id,
        "phase": batch.phase,
        "status": batch.status,
        "profile": batch.classification.profile,
        "pr_url": batch.pr_url,
        "pr_number": batch.pr_number,
        "target_sha": batch.target_sha,
        "merge_sha": batch.merge_sha,
        "created_at": batch.created_at,
        "updated_at": batch.updated_at,
        "completed_at": batch.completed_at,
        "final_verdict_proposal_id": batch.final_verdict_proposal_id,
        "quota_parked_reason": batch.quota_parked_reason,
        "quota_parked_until": batch.quota_parked_until,
        "verdict": batch_verdict_json(verdict),
        "members": members.iter().map(member_json).collect::<Vec<_>>(),
    })
}

fn member_json(entry: &RenderedBatchMember) -> serde_json::Value {
    let member = &entry.member;
    let mut value = serde_json::json!({
        "id": member.id,
        "role": member.role,
        "attempt": member.attempt,
        "status": member.status,
        "requested_driver": member.requested_driver,
        "resolved_model": member.resolved_model,
        "provider_effort": member.provider_effort,
        "execution_id": member.execution_id,
        "created_at": member.created_at,
        "updated_at": member.updated_at,
        "terminal_at": member.terminal_at,
        "report_proposal_id": member.report_proposal_id,
    });
    if let (Some(report), Some(obj)) = (&entry.report, value.as_object_mut()) {
        obj.insert("report".to_owned(), member_report_json(report));
    }
    value
}

/// Whether the head sha a review verdict was recorded against still matches
/// the PR's last-polled head. `None` means "can't tell" — either no
/// informative verdict has a recorded head, or the PR's current head has
/// never been observed — deliberately distinct from `Some(false)`, so a
/// caller never confuses "unknown" with "confirmed current".
fn reviewed_head_staleness(reviewed: Option<&str>, current: Option<&str>) -> Option<bool> {
    match (reviewed, current) {
        (Some(reviewed), Some(current)) => Some(reviewed != current),
        _ => None,
    }
}

fn verdict_json(v: &VerdictView) -> serde_json::Value {
    serde_json::json!({
        "id": v.id,
        "execution_id": v.execution_id,
        "work_item_id": v.work_item_id,
        "head_sha": v.head_sha,
        "findings_count": v.findings_count,
        "held_back_finding_ids": v.held_back_finding_ids,
        "revision_warranted": v.revision_warranted,
        "gate_outcome": v.gate_outcome,
        "revision_task_id": v.revision_task_id,
        "created_at": v.created_at,
    })
}

fn verdict_json_with_informative_flag(v: &VerdictView) -> serde_json::Value {
    let mut value = verdict_json(v);
    if let Some(obj) = value.as_object_mut() {
        obj.insert("informative".to_owned(), serde_json::Value::Bool(v.informative));
    }
    value
}

pub(crate) async fn review_start(
    socket_path: &Option<String>,
    json: bool,
    pr_number: i64,
    repo: Option<String>,
) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let response = client
        .send_request(&FrontendRequest::TriggerPrReview { pr_number, repo })
        .await
        .context("sending TriggerPrReview")?;
    match response {
        FrontendEvent::PrReviewTriggered {
            execution,
            work_item_id,
            pr_url,
            batch_id,
            batch_generation,
            batch_execution_ids,
            already_active,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&serde_json::json!({
                        "execution": &execution,
                        "work_item_id": &work_item_id,
                        "pr_url": &pr_url,
                        "batch_id": &batch_id,
                        "batch_generation": &batch_generation,
                        "batch_execution_ids": &batch_execution_ids,
                        "already_active": already_active,
                    }))
                    .expect("response serializes")
                );
            } else if let (Some(batch_id), Some(batch_generation)) = (batch_id, batch_generation) {
                if already_active {
                    println!(
                        "re-evaluated existing review batch {batch_id} (generation {batch_generation}); \
                         eligible pending members queued for dispatch"
                    );
                } else {
                    println!(
                        "admitted review batch {batch_id} (generation {batch_generation}) - {} reviewers",
                        batch_execution_ids.len()
                    );
                }
                println!("  work item: {work_item_id}");
                println!("  pr url:    {pr_url}");
                for execution_id in &batch_execution_ids {
                    println!("  execution: {execution_id}");
                }
            } else {
                println!("re-enqueued review for PR #{pr_number}");
                println!("  work item: {work_item_id}");
                println!("  pr url:    {pr_url}");
                println!("  execution: {}  [{}]", execution.id, execution.status);
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected review start: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ReviewDriversView {
    current: ReviewDrivers,
    eligible: Vec<String>,
}

fn validate_review_drivers_pair(first: &str, second: &str) -> Result<ReviewDrivers> {
    let first = first.trim();
    let second = second.trim();
    if first.is_empty() || second.is_empty() {
        bail!("review drivers requires two non-empty driver slugs (e.g. `claude codex`)");
    }
    if first == second {
        bail!("review drivers must be two distinct drivers, got `{first}` twice");
    }
    Ok(ReviewDrivers::new(first, second))
}

async fn request_review_drivers(socket_path: &Option<String>, request: FrontendRequest) -> Result<ReviewDriversView> {
    let mut client = connect(socket_path).await?;
    match client
        .send_request(&request)
        .await
        .context("sending review drivers request")?
    {
        FrontendEvent::ReviewDriversResult { current, eligible } => Ok(ReviewDriversView { current, eligible }),
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("review drivers request failed: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

fn render_review_drivers(view: &ReviewDriversView, json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string(&serde_json::json!({
            "drivers": view.current.drivers,
            "eligible": view.eligible,
        }))?);
    }
    Ok(format!(
        "Pre-merge review drivers: {}, {}\nEligible review drivers: {}",
        view.current.drivers[0],
        view.current.drivers[1],
        view.eligible.join(", "),
    ))
}

pub(crate) async fn review_drivers(
    socket_path: &Option<String>,
    json: bool,
    action: Option<ReviewDriversAction>,
) -> Result<()> {
    let request = match action.unwrap_or(ReviewDriversAction::Get) {
        ReviewDriversAction::Get => FrontendRequest::GetReviewDrivers,
        ReviewDriversAction::Set { first, second } => FrontendRequest::SetReviewDrivers {
            drivers: validate_review_drivers_pair(&first, &second)?,
        },
    };
    let view = request_review_drivers(socket_path, request).await?;
    println!("{}", render_review_drivers(&view, json)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use boss_engine::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN;
    use boss_engine::work::REVIEW_GATE_OUTCOME_GAVE_UP;

    use super::*;

    fn verdict_from(value: serde_json::Value) -> SupervisorVerdict {
        SupervisorVerdict::from_json(&value.to_string()).expect("valid verdict")
    }

    fn sample_verdict_value() -> serde_json::Value {
        serde_json::json!({
            "batch_id": "rvb_1",
            "pr_url": "https://github.com/org/repo/pull/7",
            "target_sha": "head_7",
            "phase": "pre_merge",
            "summary": "s",
            "revision_warranted": true,
            "findings": [{
                "id": "C1", "severity": "high", "category": "correctness", "confidence": "high",
                "file": "src/lib.rs", "title": "Unchecked index", "detail": "d",
                "sources": ["claude-1", "codex-1"]
            }],
            "rejected": [{"leaf_finding_id": "codex-2", "reason": "Re-read the file; not a defect."}]
        })
    }

    #[test]
    fn verdict_json_preserves_rejections_and_distinguishes_unreadable_from_absent() {
        let verdict = verdict_from(sample_verdict_value());
        let json = batch_verdict_json(&Ok(Some(verdict)));
        assert_eq!(json["findings"][0]["id"], "C1");
        assert_eq!(
            json["findings"][0]["sources"],
            serde_json::json!(["claude-1", "codex-1"])
        );
        assert_eq!(json["rejected"][0]["leaf_finding_id"], "codex-2");
        assert_eq!(json["rejected"][0]["reason"], "Re-read the file; not a defect.");
        assert!(batch_verdict_json(&Ok(None)).is_null());
        assert_eq!(
            batch_verdict_json(&Err("invalid stored verdict".into()))["unreadable"],
            "invalid stored verdict"
        );
    }

    #[test]
    fn empty_verdict_is_not_mislabeled_as_legacy() {
        let mut value = sample_verdict_value();
        value["findings"] = serde_json::json!([]);
        value["rejected"] = serde_json::json!([]);
        assert!(!verdict_lines(&verdict_from(value)).join("\n").contains("legacy"));
    }

    #[test]
    fn verdict_lines_show_ids_sources_and_rejected_leaf_findings() {
        let lines = verdict_lines(&verdict_from(sample_verdict_value())).join("\n");
        assert!(lines.contains("1 finding(s), 1 rejected leaf finding(s)"), "{lines}");
        assert!(
            lines.contains("finding C1 [high] Unchecked index (sources: claude-1, codex-1)"),
            "{lines}"
        );
        assert!(
            lines.contains("rejected codex-2: Re-read the file; not a defect."),
            "{lines}"
        );
        assert!(!lines.contains("legacy"), "{lines}");
    }

    #[test]
    fn verdict_lines_flag_a_legacy_verdict_instead_of_implying_nothing_was_dropped() {
        let mut value = sample_verdict_value();
        value["findings"][0].as_object_mut().unwrap().remove("id");
        value["findings"][0]["sources"] = serde_json::json!(["claude"]);
        value.as_object_mut().unwrap().remove("rejected");
        let lines = verdict_lines(&verdict_from(value)).join("\n");
        assert!(lines.contains("legacy verdict"), "{lines}");
        assert!(lines.contains("finding (no id) [high]"), "{lines}");
    }

    #[test]
    fn staleness_none_when_reviewed_head_unknown() {
        assert_eq!(reviewed_head_staleness(None, Some("abc")), None);
    }

    #[test]
    fn staleness_none_when_current_head_unknown() {
        assert_eq!(reviewed_head_staleness(Some("abc"), None), None);
    }

    #[test]
    fn staleness_false_when_heads_match() {
        assert_eq!(reviewed_head_staleness(Some("abc"), Some("abc")), Some(false));
    }

    #[test]
    fn staleness_true_when_heads_differ() {
        assert_eq!(reviewed_head_staleness(Some("abc"), Some("def")), Some(true));
    }

    fn verdict(gate_outcome: &str) -> VerdictView {
        verdict_view(ReviewVerdict {
            id: "verdict_1".to_owned(),
            execution_id: "exec_1".to_owned(),
            work_item_id: "task_1".to_owned(),
            head_sha: Some("abc123".to_owned()),
            findings_count: 0,
            revision_warranted: false,
            gate_outcome: gate_outcome.to_owned(),
            revision_task_id: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            held_back_finding_ids: vec!["C1".into()],
        })
    }

    #[test]
    fn verdict_json_marks_informative_outcome() {
        let json = verdict_json_with_informative_flag(&verdict(REVIEW_GATE_OUTCOME_COMPLETED_CLEAN));
        assert_eq!(json["informative"], serde_json::json!(true));
        assert_eq!(json["held_back_finding_ids"], serde_json::json!(["C1"]));
    }

    #[test]
    fn verdict_json_marks_non_informative_outcome() {
        let json = verdict_json_with_informative_flag(&verdict(REVIEW_GATE_OUTCOME_GAVE_UP));
        assert_eq!(json["informative"], serde_json::json!(false));
    }

    fn sample_report_value() -> serde_json::Value {
        serde_json::json!({
            "batch_id": "rvb_42",
            "pr_url": "https://github.com/org/repo/pull/42",
            "target_sha": "deadbeef",
            "phase": "pre_merge",
            "summary": "Found one bounds defect.\nSecond summary line.",
            "coverage": {
                "files_inspected": ["src/lib.rs", "src/review.rs"],
                "files_omitted": ["generated/schema.rs"],
                "limitations": ["Static inspection only; tests were not executed."]
            },
            "findings": [
                {
                    "id": "codex-1",
                    "severity": "high",
                    "category": "correctness",
                    "confidence": "high",
                    "file": "src/lib.rs",
                    "location": "42",
                    "title": "Off-by-one slice index",
                    "problem": "Indexes items[len] instead of items[len - 1].",
                    "impact": "Panics at runtime on non-empty input.",
                    "suggested_fix": "Use items.last().",
                    "static_evidence": "src/lib.rs line 42 calls items[items.len()].",
                    "needs_runtime_verification": true
                },
                {
                    "severity": "low",
                    "category": "readability",
                    "confidence": "medium",
                    "file": "src/review.rs",
                    "title": "Unused helper branch",
                    "problem": "Dead match arm.",
                    "impact": "Adds reader confusion.",
                    "suggested_fix": "Remove dead branch.",
                    "static_evidence": "src/review.rs match arm is unreachable.",
                    "needs_runtime_verification": false
                }
            ]
        })
    }

    #[test]
    fn report_lines_render_summary_coverage_and_findings() {
        let raw = sample_report_value();
        let parsed: ReviewerReport = serde_json::from_value(raw).expect("valid report");
        let rendered = report_lines(&parsed, "  ").join("\n");
        assert!(rendered.contains("  summary: Found one bounds defect."), "{rendered}");
        assert!(rendered.contains("           Second summary line."), "{rendered}");
        assert!(
            rendered.contains("    files inspected (2): src/lib.rs, src/review.rs"),
            "{rendered}"
        );
        assert!(
            rendered.contains("    files omitted (1): generated/schema.rs"),
            "{rendered}"
        );
        assert!(
            rendered.contains("      - Static inspection only; tests were not executed."),
            "{rendered}"
        );
        assert!(
            rendered
                .contains("    - [high/correctness, confidence=high] codex-1 src/lib.rs:42 — Off-by-one slice index"),
            "{rendered}"
        );
        assert!(
            rendered.contains("      problem:       Indexes items[len] instead of items[len - 1]."),
            "{rendered}"
        );
        assert!(
            rendered.contains("      impact:        Panics at runtime on non-empty input."),
            "{rendered}"
        );
        assert!(
            rendered.contains("      suggested fix: Use items.last()."),
            "{rendered}"
        );
        assert!(
            rendered.contains("      evidence:      src/lib.rs line 42 calls items[items.len()]."),
            "{rendered}"
        );
        assert!(rendered.contains("      runtime check: required"), "{rendered}");
        assert!(
            rendered.contains("    - [low/readability, confidence=medium] src/review.rs — Unused helper branch"),
            "{rendered}"
        );
    }

    #[test]
    fn report_lines_print_required_changes_that_are_absent_from_prose() {
        let mut raw = sample_report_value();
        raw["findings"][0]["required_changes"] = serde_json::json!([
            "Add a test for the first apply site",
            "Add a test for the second apply site"
        ]);
        let parsed: ReviewerReport = serde_json::from_value(raw).expect("valid report");
        let rendered = report_lines(&parsed, "  ").join("\n");
        assert!(
            rendered.contains("      1. Add a test for the first apply site"),
            "{rendered}"
        );
        assert!(
            rendered.contains("      2. Add a test for the second apply site"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("Add a test for the first apply site\n      impact:"),
            "required changes must print as numbered items, not inside problem prose:\n{rendered}"
        );
    }

    #[test]
    fn report_lines_render_empty_findings_and_empty_coverage() {
        let mut raw = sample_report_value();
        raw["coverage"]["files_inspected"] = serde_json::json!([]);
        raw["coverage"]["files_omitted"] = serde_json::json!([]);
        raw["coverage"]["limitations"] = serde_json::json!([]);
        raw["findings"] = serde_json::json!([]);
        let parsed: ReviewerReport = serde_json::from_value(raw).expect("valid empty report");
        let rendered = report_lines(&parsed, "  ").join("\n");
        assert!(rendered.contains("    files inspected (0): (none)"), "{rendered}");
        assert!(rendered.contains("    files omitted (0): (none)"), "{rendered}");
        assert!(rendered.contains("    limitations (0): (none)"), "{rendered}");
        assert!(rendered.contains("  findings (0): (none)"), "{rendered}");
    }

    #[test]
    fn member_report_json_emits_verbatim_report_null_or_unreadable() {
        let raw = sample_report_value();
        let parsed: ReviewerReport = serde_json::from_value(raw.clone()).expect("valid report");
        let loaded = LoadedMemberReport {
            raw: raw.clone(),
            parsed,
        };
        assert_eq!(member_report_json(&Ok(Some(loaded))), raw);
        assert!(member_report_json(&Ok(None)).is_null());
        assert_eq!(
            member_report_json(&Err("corrupt report".to_owned()))["unreadable"],
            "corrupt report"
        );
    }

    #[test]
    fn finding_outcome_heading_skips_clean_and_legacy_and_unquotes_ids() {
        let clean = serde_json::json!({"verdict_id":"verdict_1","records":[],"needs_outcomes":false});
        assert_eq!(finding_outcome_history_heading(&clean), None);
        let missing = serde_json::json!({"verdict_id":"verdict_2","records":[],"needs_outcomes":true});
        assert_eq!(finding_outcome_history_heading(&missing), Some("verdict_2"));
        let quoted_display = format!("{}", missing["verdict_id"]);
        assert_eq!(quoted_display, "\"verdict_2\"");
    }

    #[test]
    fn outcome_json_exposes_findings_and_execution_without_encoded_json() {
        let proposal = boss_protocol::WorkerProposal::builder()
            .id("outcome")
            .execution_id("revision-run")
            .created_at("now")
            .idempotency_key("outcomes")
            .kind(boss_protocol::ProposalKind::ReviewOutcomes)
            .payload_json(
                serde_json::json!({
                    "pr_url":"https://github.com/org/repo/pull/42",
                    "submission":{"outcomes":[{"finding_id":"C1","outcome":"not_fixed","reason":"Needs a decision"}]}
                })
                .to_string(),
            )
            .build();
        let json = finding_outcome_record_json(&proposal).unwrap();
        assert_eq!(json["execution_id"], "revision-run");
        assert_eq!(json["outcomes"][0]["finding_id"], "C1");
        assert_eq!(json["outcomes"][0]["outcome"], "not_fixed");
        assert_eq!(json["outcomes"][0]["reason"], "Needs a decision");
    }

    #[test]
    fn review_drivers_cli_parses_default_get_and_set() {
        use clap::Parser;

        let default_cli = crate::Cli::try_parse_from(["bossctl", "review", "drivers"]).unwrap();
        assert!(matches!(
            default_cli.command,
            crate::Command::Review {
                action: ReviewAction::Drivers { action: None }
            }
        ));

        let get_cli = crate::Cli::try_parse_from(["bossctl", "review", "drivers", "get"]).unwrap();
        assert!(matches!(
            get_cli.command,
            crate::Command::Review {
                action: ReviewAction::Drivers {
                    action: Some(ReviewDriversAction::Get)
                }
            }
        ));

        let set_cli = crate::Cli::try_parse_from(["bossctl", "review", "drivers", "set", "claude", "agy"]).unwrap();
        assert!(matches!(
            set_cli.command,
            crate::Command::Review {
                action: ReviewAction::Drivers {
                    action: Some(ReviewDriversAction::Set { ref first, ref second })
                }
            } if first == "claude" && second == "agy"
        ));
    }

    #[test]
    fn review_drivers_renders_text_and_json() {
        let view = ReviewDriversView {
            current: ReviewDrivers::new("claude", "agy"),
            eligible: vec!["agy".into(), "claude".into(), "codex".into()],
        };
        let text = render_review_drivers(&view, false).unwrap();
        assert_eq!(
            text,
            "Pre-merge review drivers: claude, agy\nEligible review drivers: agy, claude, codex"
        );
        let parsed: serde_json::Value = serde_json::from_str(&render_review_drivers(&view, true).unwrap()).unwrap();
        assert_eq!(parsed["drivers"], serde_json::json!(["claude", "agy"]));
        assert_eq!(parsed["eligible"], serde_json::json!(["agy", "claude", "codex"]));
    }

    #[tokio::test]
    async fn review_drivers_round_trips_over_socket_and_rejects_invalid_pairs() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        // Duplicate or empty slugs fail client-side before touching any socket.
        let dir = tempfile::tempdir().unwrap();
        let missing = Some(dir.path().join("never-connected.sock").to_string_lossy().into_owned());
        let dup_err = review_drivers(
            &missing,
            false,
            Some(ReviewDriversAction::Set {
                first: "claude".into(),
                second: "claude".into(),
            }),
        )
        .await
        .unwrap_err();
        assert!(dup_err.to_string().contains("distinct"), "{dup_err}");

        let empty_err = review_drivers(
            &missing,
            false,
            Some(ReviewDriversAction::Set {
                first: " ".into(),
                second: "agy".into(),
            }),
        )
        .await
        .unwrap_err();
        assert!(empty_err.to_string().contains("non-empty"), "{empty_err}");

        // Get, Set, and WorkError round-trip over a fixture Unix socket.
        let socket = dir.path().join("review-drivers.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let responses = [
                (
                    "get",
                    FrontendEvent::ReviewDriversResult {
                        current: ReviewDrivers::default(),
                        eligible: vec!["agy".into(), "claude".into(), "codex".into()],
                    },
                ),
                (
                    "set-ok",
                    FrontendEvent::ReviewDriversResult {
                        current: ReviewDrivers::new("codex", "agy"),
                        eligible: vec!["agy".into(), "claude".into(), "codex".into()],
                    },
                ),
                (
                    "set-err",
                    FrontendEvent::WorkError {
                        message: "review_drivers: \"grok\" is not an eligible review driver".into(),
                    },
                ),
            ];
            for (expected_kind, response) in responses {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (reader, mut writer) = stream.into_split();
                    let Some(line) = BufReader::new(reader).lines().next_line().await.unwrap() else {
                        continue;
                    };
                    let request: boss_protocol::FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
                    match (expected_kind, request.payload) {
                        ("get", FrontendRequest::GetReviewDrivers) => {}
                        ("set-ok", FrontendRequest::SetReviewDrivers { drivers }) => {
                            assert_eq!(drivers, ReviewDrivers::new("codex", "agy"));
                        }
                        ("set-err", FrontendRequest::SetReviewDrivers { drivers }) => {
                            assert_eq!(drivers, ReviewDrivers::new("claude", "grok"));
                        }
                        (kind, other) => panic!("unexpected payload for {kind}: {other:?}"),
                    }
                    let event = boss_protocol::FrontendEventEnvelope::response(request.request_id, response);
                    let mut bytes = serde_json::to_vec(&event).unwrap();
                    bytes.push(b'\n');
                    writer.write_all(&bytes).await.unwrap();
                    break;
                }
            }
        });

        let sock = Some(socket.to_string_lossy().into_owned());
        let got = request_review_drivers(&sock, FrontendRequest::GetReviewDrivers)
            .await
            .unwrap();
        assert_eq!(got.current, ReviewDrivers::default());
        assert_eq!(got.eligible, vec!["agy", "claude", "codex"]);

        review_drivers(
            &sock,
            true,
            Some(ReviewDriversAction::Set {
                first: "codex".into(),
                second: "agy".into(),
            }),
        )
        .await
        .unwrap();

        let err = review_drivers(
            &sock,
            false,
            Some(ReviewDriversAction::Set {
                first: "claude".into(),
                second: "grok".into(),
            }),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not an eligible review driver"), "{err}");

        server.await.unwrap();
    }
}
