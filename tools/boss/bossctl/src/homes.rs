//! On-demand reclaim of recorded Boss-owned per-run driver homes.
//!
//! `bossctl {codex,grok,agy}-homes sweep` — never scans any interactive
//! provider home. A running engine already sweeps on a schedule; these verbs
//! run a pass on demand through the running engine's client API.

use std::path::PathBuf;

use anyhow::Result;
use clap::Subcommand;
use serde::Serialize;

use crate::retention_api;

#[derive(Subcommand, Debug)]
pub enum HomesAction {
    /// Reclaim recorded Boss-owned per-run home trees past the retention
    /// policy (age, with a total-bytes backstop). Only roots stored on
    /// execution rows are candidates; live executions are never touched.
    Sweep {
        /// Only reclaim homes whose execution age anchor (`finished_at`,
        /// else `created_at`) is older than this many days.
        #[arg(long, default_value_t = boss_engine_storage_values::retention_defaults::home::DEFAULT_MAX_AGE_DAYS)]
        older_than_days: u64,
        /// Total-bytes backstop across retained terminal homes: once
        /// exceeded, the oldest are reclaimed first regardless of age.
        #[arg(long, default_value_t = boss_engine_storage_values::retention_defaults::home::DEFAULT_MAX_TOTAL_BYTES)]
        max_total_bytes: u64,
        /// Preview what would be deleted without deleting anything.
        #[arg(long)]
        dry_run: bool,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

fn api_target(harness: &str) -> Option<retention_api::RetentionTarget> {
    match harness {
        boss_protocol::DRIVER_SLUG_CODEX => Some(retention_api::RetentionTarget::CodexHomes),
        boss_protocol::DRIVER_SLUG_GROK => Some(retention_api::RetentionTarget::GrokHomes),
        boss_protocol::DRIVER_SLUG_AGY => Some(retention_api::RetentionTarget::AgyHomes),
        _ => None,
    }
}

fn display_label(harness: &str) -> Option<&'static str> {
    match harness {
        boss_protocol::DRIVER_SLUG_CODEX => Some("Codex"),
        boss_protocol::DRIVER_SLUG_GROK => Some("Grok"),
        boss_protocol::DRIVER_SLUG_AGY => Some(boss_protocol::DRIVER_SLUG_AGY),
        _ => None,
    }
}

/// The subset of the engine's retention report printed by the home sweeps.
#[derive(Debug, Default, PartialEq, Eq, Serialize, bon::Builder)]
struct HomeSweepOutcome {
    scanned: u64,
    deleted: u64,
    deleted_bytes: u64,
    skipped_live: u64,
    kept_in_policy: u64,
    errors: u64,
    already_absent: u64,
    kept_for_transcripts: u64,
    kept_for_transcripts_bytes: u64,
}

impl From<boss_protocol_client_operator::v1::RetentionReport> for HomeSweepOutcome {
    fn from(report: boss_protocol_client_operator::v1::RetentionReport) -> Self {
        Self {
            scanned: report.scanned,
            deleted: report.deleted,
            deleted_bytes: report.deleted_bytes,
            skipped_live: report.skipped_live,
            kept_in_policy: report.kept_in_policy,
            errors: report.errors,
            already_absent: report.already_absent,
            kept_for_transcripts: report.kept_for_transcripts,
            kept_for_transcripts_bytes: report.kept_for_transcripts_bytes,
        }
    }
}

/// Shared handler for `bossctl {codex,grok,agy}-homes sweep`.
pub async fn homes_sweep(
    harness: &str,
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    older_than_days: u64,
    max_total_bytes: u64,
    dry_run: bool,
) -> Result<()> {
    let label = display_label(harness).ok_or_else(|| anyhow::anyhow!("unknown home retention harness: {harness}"))?;
    let target =
        api_target(harness).ok_or_else(|| anyhow::anyhow!("no typed retention operation for harness: {harness}"))?;
    let policy = retention_api::RetentionPolicy {
        max_age_secs: older_than_days.saturating_mul(24 * 60 * 60).min(i64::MAX as u64) as i64,
        max_total_bytes,
        keep_per_work_item: 0,
    };
    let report = retention_api::run_retention_pass(socket_path, state_root.as_deref(), target, policy, dry_run).await?;
    let outcome = HomeSweepOutcome::from(report);
    print_home_sweep(label, json, dry_run, older_than_days, max_total_bytes, &outcome);
    Ok(())
}

fn print_home_sweep(
    display_label: &str,
    json: bool,
    dry_run: bool,
    older_than_days: u64,
    max_total_bytes: u64,
    outcome: &HomeSweepOutcome,
) {
    if json {
        let mut output = serde_json::to_value(outcome).expect("sweep counts serialize");
        output["dry_run"] = dry_run.into();
        output["older_than_days"] = older_than_days.into();
        output["max_total_bytes"] = max_total_bytes.into();
        println!("{output}");
    } else {
        let action = if dry_run { "would reclaim" } else { "reclaimed" };
        println!(
            "{action} {} recorded {} home(s) ({} bytes); scanned={}, skipped_live={}, kept_in_policy={}, already_absent={}, errors={}, kept_for_transcripts={}, kept_for_transcripts_bytes={}",
            outcome.deleted,
            display_label,
            outcome.deleted_bytes,
            outcome.scanned,
            outcome.skipped_live,
            outcome.kept_in_policy,
            outcome.already_absent,
            outcome.errors,
            outcome.kept_for_transcripts,
            outcome.kept_for_transcripts_bytes
        );
    }
}
