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

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use boss_engine::pr_review::SupervisorVerdict;
use boss_engine::work::{ReviewScopeStatsFilter, ReviewVerdict, is_informative_gate_outcome};
use boss_protocol::{FrontendEvent, FrontendRequest, ReviewBatch, ReviewBatchMember, ReviewVerdictProposalPayload};
use clap::Subcommand;

use super::connect;

#[derive(Subcommand, Debug)]
pub(crate) enum ReviewAction {
    /// Re-enqueue the automated review pipeline for an open PR.
    ///
    /// Enqueues a fresh `pr_review` execution against the work item bound
    /// to `--pr`, the same dispatch path the engine's dead-review
    /// auto-recovery sweep uses. Useful for post-hoc review after an
    /// incident (a prior reviewer died without producing findings, e.g.
    /// dispatched to a broken host) or a deliberate re-review after
    /// significant new commits. Refuses if the PR is merged/closed, the
    /// work item is terminal, or an execution is already live on it.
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
    /// resolves an attention item. Reads `pr_review_verdicts` (and the PR's
    /// last-polled head sha) directly out of `state.db`, the same
    /// direct-DB pattern `bossctl work executions` already uses, so it
    /// still answers even when the engine itself is wedged.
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
    /// Read-only, direct-DB (same pattern as `review show`). Answers "what
    /// actually happened to this PR's automated review" at batch-member
    /// granularity — which role reported, which retried, which is still
    /// live — without a hand-rolled `state.db` query.
    Batches {
        /// Work item id (task/chore). Accepts primary id or friendly
        /// short id; the friendly short-id forms accepted here are
        /// documented on `boss_protocol::work_item_id`.
        #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        work_item: String,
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
}

/// `bossctl review show` — see [`ReviewAction::Show`].
///
/// Lives under `bossctl review` (a sibling of `review start`, which already
/// owns the review-pipeline verb namespace) rather than under `boss`: the
/// motivating case — "why was this task not reviewed" — is a coordinator
/// question, and `bossctl` is the Boss-only CLI the coordinator session
/// runs, not a worker-facing surface (see `bossctl`'s crate doc comment).
pub(crate) fn review_show(json: bool, state_root: Option<PathBuf>, work_item: String) -> Result<()> {
    let db = super::open_state_db_read_only(state_root)?;
    // Shared choke point: short ids resolve (or hard-error) before the
    // PR-status lookup so a bare T-form never reports "unknown work item"
    // when the row exists under its primary id.
    // Strict: only work-item ids — a typo must not report "unknown work
    // item" after a quiet pass-through of the bogus literal.
    let work_item = db
        .resolve_work_item_ref_strict(&work_item)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    // `get_pr_status_snapshot` returns `Ok(None)` ONLY when the `tasks` row
    // itself is absent or soft-deleted (see its doc comment) — never for a
    // work item that merely has no PR yet. Treat `None` as "unknown work
    // item", not as evidence the item was never reviewed, so a bare id typo
    // doesn't come back looking like a valid negative verdict.
    let Some(pr_status) = db
        .get_pr_status_snapshot(&work_item)
        .context("reading PR status snapshot")?
    else {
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
    let history = db
        .review_verdicts_for_work_item(&work_item)
        .context("reading review verdict history")?;
    let latest_informative = history.iter().find(|v| is_informative_gate_outcome(&v.gate_outcome));
    let current_head_sha = pr_status.head_sha.clone();
    // `None` means "can't tell" (no informative verdict yet, or the PR head
    // has never been polled) — deliberately distinct from `Some(false)`, so
    // a caller never confuses "unknown" with "confirmed current".
    let reviewed_head_is_stale = reviewed_head_staleness(
        latest_informative.and_then(|v| v.head_sha.as_deref()),
        current_head_sha.as_deref(),
    );
    let cycle_root_id = db
        .resolve_review_cycle_root(&work_item)
        .context("resolving review cycle root")?;
    let batches = db
        .review_batches_for_cycle_root(&cycle_root_id)
        .context("reading review batches")?;
    let batch_verdicts: Vec<_> = batches
        .iter()
        .filter(|batch| batch.final_verdict_proposal_id.is_some())
        .map(|batch| (batch, batch_verdict(&db, batch)))
        .collect();
    let batch_members: Vec<_> = batches
        .iter()
        .map(|batch| db.review_batch_members(&batch.id))
        .collect::<Result<_>>()?;
    let batch_reports: Vec<_> = batches
        .iter()
        .map(|batch| db.review_batch_reports(&batch.id))
        .collect::<Result<_>>()?;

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
                "batches": batches.iter().zip(&batch_members).zip(&batch_reports)
                    .map(|((batch, members), reports)| serde_json::json!({
                        "batch": batch_json(batch, members, &batch_verdict(&db, batch)),
                        "reports": reports.iter().map(|read| match &read.report {
                            Ok(report) => serde_json::json!({
                                "member_id": read.member.id, "execution_id": read.member.execution_id,
                                "role": read.member.role, "report": report,
                            }),
                            Err(error) => serde_json::json!({
                                "member_id": read.member.id, "execution_id": read.member.execution_id,
                                "role": read.member.role, "error": error,
                            }),
                        }).collect::<Vec<_>>(),
                    })).collect::<Vec<_>>(),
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
        None if history.is_empty() && batches.is_empty() => {
            println!("never reviewed — no pr_review pass has completed for this work item");
        }
        None if history.is_empty() => {
            let readable_report_count = batch_reports
                .iter()
                .flat_map(|reports| reports.iter())
                .filter(|read| read.report.is_ok())
                .count();
            println!("no consolidated verdict — {readable_report_count} completed member report(s)");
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
            let tag = if is_informative_gate_outcome(&v.gate_outcome) {
                "informative"
            } else {
                "skipped    "
            };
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

    for (batch, verdict) in &batch_verdicts {
        println!("batch {} verdict (head {}):", batch.id, batch.target_sha);
        print_verdict(verdict);
    }
    for ((batch, members), reports) in batches.iter().zip(&batch_members).zip(&batch_reports) {
        print_batch(batch, members, &Ok(None), None);
        if batch.status == boss_protocol::ReviewBatchStatus::Failed {
            println!("  failed quorum — no successful consolidated review");
        }
        for read in reports {
            match &read.report {
                Ok(report) => {
                    println!("  completed member report [{}]:", read.member.role);
                    // Keep all static evidence, coverage limitations, and proposed fixes
                    // reachable even when no supervisor verdict was ever written.
                    println!("{}", serde_json::to_string_pretty(report)?);
                }
                Err(error) => {
                    println!("  report unreadable: {error}");
                }
            }
        }
    }

    Ok(())
}

/// `bossctl review batches <work-item>` — see [`ReviewAction::Batches`].
pub(crate) fn review_batches(json: bool, state_root: Option<PathBuf>, work_item: String) -> Result<()> {
    let db = super::open_state_db_read_only(state_root)?;
    let work_item = db
        .resolve_work_item_ref_strict(&work_item)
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
    let mut rendered = Vec::with_capacity(batches.len());
    for batch in &batches {
        let members = db
            .review_batch_members(&batch.id)
            .with_context(|| format!("reading members for review batch {}", batch.id))?;
        let verdict = batch_verdict(&db, batch);
        rendered.push((batch, members, verdict));
    }

    if json {
        println!(
            "{}",
            serde_json::json!({
                "work_item_id": work_item,
                "cycle_root_id": cycle_root_id,
                "batches": rendered
                    .iter()
                    .map(|(batch, members, verdict)| batch_json(batch, members, verdict))
                    .collect::<Vec<_>>(),
            })
        );
        return Ok(());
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

    if rendered.is_empty() {
        println!("no review batches recorded for {work_item}{resolved_suffix}");
        return Ok(());
    }
    println!(
        "review batches for {work_item}{resolved_suffix} ({} total, newest first):",
        rendered.len()
    );
    for (batch, members, verdict) in &rendered {
        print_batch(batch, members, verdict, None);
    }
    Ok(())
}

/// `bossctl review live-batches` — see [`ReviewAction::LiveBatches`].
pub(crate) fn review_live_batches(json: bool, state_root: Option<PathBuf>, limit: u32) -> Result<()> {
    let db = super::open_state_db_read_only(state_root)?;
    let batches = db
        .list_live_review_batches(i64::from(limit))
        .context("reading live review batches")?;
    let mut rendered = Vec::with_capacity(batches.len());
    for batch in &batches {
        let members = db
            .review_batch_members(&batch.id)
            .with_context(|| format!("reading members for review batch {}", batch.id))?;
        let verdict = batch_verdict(&db, batch);
        rendered.push((batch, members, verdict));
    }

    if json {
        println!(
            "{}",
            serde_json::json!({
                "batches": rendered
                    .iter()
                    .map(|(batch, members, verdict)| batch_json(batch, members, verdict))
                    .collect::<Vec<_>>(),
            })
        );
        return Ok(());
    }

    if rendered.is_empty() {
        println!("no live (non-terminal) review batches");
        return Ok(());
    }
    println!("{} live review batch(es), oldest first:", rendered.len());
    for (batch, members, verdict) in &rendered {
        print_batch(batch, members, verdict, Some(batch.cycle_root_id.as_str()));
    }
    Ok(())
}

fn parse_window_bound(flag: &str, raw: &str, now_secs: i64) -> Result<i64> {
    let trimmed = raw.trim();
    if let Ok(epoch) = trimmed.parse::<i64>() {
        return Ok(epoch);
    }
    let duration_ms = crate::dispatch_stats::parse_duration_ms(flag, trimmed)?;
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
pub(crate) fn review_stats(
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
    let db = super::open_state_db_read_only(state_root)?;
    let report = db
        .review_scope_stats(&ReviewScopeStatsFilter {
            product,
            since_epoch_s,
            until_epoch_s,
        })
        .context("reading review scope-gate stats")?;

    if json {
        println!("{}", serde_json::to_string(&report)?);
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

/// The consolidated verdict a batch staged, if any. `Ok(None)` means none was
/// staged; `Err` carries why a staged one could not be read, so an unreadable
/// verdict never looks like an absent one.
type BatchVerdict = Result<Option<SupervisorVerdict>, String>;

fn batch_verdict(db: &boss_engine::work::WorkDb, batch: &ReviewBatch) -> BatchVerdict {
    let Some(proposal_id) = batch.final_verdict_proposal_id.as_deref() else {
        return Ok(None);
    };
    let proposal = db
        .get_worker_proposal(proposal_id)
        .map_err(|err| format!("reading verdict proposal {proposal_id}: {err}"))?;
    let payload: ReviewVerdictProposalPayload = serde_json::from_str(&proposal.payload_json)
        .map_err(|err| format!("parsing verdict proposal {proposal_id}: {err}"))?;
    serde_json::from_value(payload.verdict)
        .map(Some)
        .map_err(|err| format!("parsing verdict proposal {proposal_id}: {err}"))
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

fn print_batch(batch: &ReviewBatch, members: &[ReviewBatchMember], verdict: &BatchVerdict, cycle_root: Option<&str>) {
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
    print_verdict(verdict);
    println!("  members:");
    for member in members {
        println!(
            "    [{role}] attempt={attempt} status={status} driver={driver} model={model} effort={effort}",
            role = member.role,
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
    }
}

fn batch_verdict_json(verdict: &BatchVerdict) -> serde_json::Value {
    match verdict {
        Ok(Some(verdict)) => serde_json::to_value(verdict).unwrap_or(serde_json::Value::Null),
        Ok(None) => serde_json::Value::Null,
        Err(err) => serde_json::json!({ "unreadable": err }),
    }
}

fn batch_json(batch: &ReviewBatch, members: &[ReviewBatchMember], verdict: &BatchVerdict) -> serde_json::Value {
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
        "verdict": batch_verdict_json(verdict),
        "members": members.iter().map(member_json).collect::<Vec<_>>(),
    })
}

fn member_json(member: &ReviewBatchMember) -> serde_json::Value {
    serde_json::json!({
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
    })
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

fn verdict_json(v: &ReviewVerdict) -> serde_json::Value {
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

fn verdict_json_with_informative_flag(v: &ReviewVerdict) -> serde_json::Value {
    let mut value = verdict_json(v);
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "informative".to_owned(),
            serde_json::Value::Bool(is_informative_gate_outcome(&v.gate_outcome)),
        );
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
                        "an active review batch already covers this head (batch {batch_id}, generation \
                         {batch_generation}); nothing started"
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

    fn verdict(gate_outcome: &str) -> ReviewVerdict {
        ReviewVerdict {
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
        }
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
}
