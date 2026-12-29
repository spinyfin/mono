//! On-demand reclaim of recorded Boss-owned per-run driver homes.
//!
//! `bossctl {codex,grok,agy}-homes sweep` — never scans any interactive
//! provider home. A running engine already sweeps on a schedule; these verbs
//! are for cleanup between sweeps or while the engine is stopped.

use std::path::PathBuf;

use anyhow::Result;
use clap::Subcommand;

use boss_engine::home_retention_sweep::{DEFAULT_MAX_AGE_DAYS, DEFAULT_MAX_TOTAL_BYTES};

use crate::open_state_db;

#[derive(Subcommand, Debug)]
pub enum HomesAction {
    /// Reclaim recorded Boss-owned per-run home trees past the retention
    /// policy (age, with a total-bytes backstop). Only roots stored on
    /// execution rows are candidates; live executions are never touched.
    Sweep {
        /// Only reclaim homes whose execution age anchor (`finished_at`,
        /// else `created_at`) is older than this many days.
        #[arg(long, default_value_t = DEFAULT_MAX_AGE_DAYS)]
        older_than_days: u64,
        /// Total-bytes backstop across retained terminal homes: once
        /// exceeded, the oldest are reclaimed first regardless of age.
        #[arg(long, default_value_t = DEFAULT_MAX_TOTAL_BYTES)]
        max_total_bytes: u64,
        /// Preview what would be deleted without deleting anything.
        #[arg(long)]
        dry_run: bool,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

/// Shared handler for `bossctl {codex,grok,agy}-homes sweep`.
pub async fn homes_sweep(
    harness: &str,
    json: bool,
    state_root: Option<PathBuf>,
    older_than_days: u64,
    max_total_bytes: u64,
    dry_run: bool,
) -> Result<()> {
    let spec = boss_engine::home_retention_sweep::spec_for_harness(harness)
        .ok_or_else(|| anyhow::anyhow!("unknown home retention harness: {harness}"))?;
    let db = open_state_db(state_root)?;
    let policy = boss_engine::driver_home_retention::RetentionPolicy::new(
        std::time::Duration::from_secs(older_than_days.saturating_mul(24 * 60 * 60)),
        max_total_bytes,
    );
    let outcome = boss_engine::home_retention_sweep::run_harness_pass_with_policy(&db, spec, &policy, dry_run).await;
    if json {
        let mut output = serde_json::to_value(&outcome).expect("sweep counts serialize");
        output["dry_run"] = dry_run.into();
        output["older_than_days"] = older_than_days.into();
        output["max_total_bytes"] = max_total_bytes.into();
        println!("{output}");
    } else {
        let action = if dry_run { "would reclaim" } else { "reclaimed" };
        println!(
            "{action} {} recorded {} home(s) ({} bytes); scanned={}, skipped_live={}, kept_in_policy={}, already_absent={}, errors={}, kept_for_transcripts={}, kept_for_transcripts_bytes={}",
            outcome.deleted,
            spec.display_label,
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
    Ok(())
}
