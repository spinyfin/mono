//! Nudging an adopted coordinator session to re-read its rendered
//! instructions when their content changed.

use std::path::Path;

use anyhow::{Context, Result};
use boss_engine_coordinator_chat::ChatService;
use boss_protocol::CoordinatorBackend;
use boss_tmux::Tmux;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::chat_delivery;
use crate::audit;
use crate::work::{CoordinatorTmuxRecord, WorkDb};

/// Filename of the coordinator's rendered instructions, written into
/// `working_directory` on every launch by `boss_engine_coordinator_prompt`
/// (or the Swift fallback in `CoordinatorInstructions.swift` when
/// `engine_coordinator_prompt_render` is off). The re-read nudge hashes this
/// file's *content* — never its mtime or size, since the renderer
/// unconditionally rewrites it on every launch regardless of whether the
/// content changed.
pub(super) const RENDERED_PROMPT_FILENAME: &str = "CLAUDE.md";

/// Metadata key for the content hash of the rendered prompt as of the last
/// successfully sent re-read nudge (or the baseline seeded at session
/// creation / first adoption with no recorded hash). Absent means this
/// coordinator predates the feature or seeding never persisted — an
/// adoption with no recorded baseline seeds the current hash and returns
/// without sending, because there is no evidence the prompt changed.
pub(super) const PROMPT_NUDGE_HASH_KEY: &str = "coordinator.prompt_nudge_hash";

fn prompt_nudge_hash_key(instance_id: &str) -> String {
    if instance_id == crate::work::MAIN_COORDINATOR_INSTANCE_ID {
        PROMPT_NUDGE_HASH_KEY.to_owned()
    } else {
        format!("coordinator.instance.{instance_id}.prompt_nudge_hash")
    }
}

/// Content hash of the rendered prompt the coordinator actually reads.
/// Deliberately not mtime/size-based — see [`RENDERED_PROMPT_FILENAME`].
///
/// The hash is only meaningful once the session directory has been
/// prepared for this launch (rewritten `CLAUDE.md` into
/// `working_directory`). Engine attach hashes this file after that
/// write; coordinator creation already depends on the same ordering.
pub(super) fn hash_rendered_prompt(working_directory: &Path) -> Result<String> {
    hash_prompt(working_directory, RENDERED_PROMPT_FILENAME)
}

fn hash_driver_prompt(working_directory: &Path, driver: crate::work::CoordinatorDriver) -> Result<String> {
    match driver {
        crate::work::CoordinatorDriver::Claude => hash_rendered_prompt(working_directory),
        crate::work::CoordinatorDriver::Codex => hash_prompt(working_directory, driver.instructions_filename()),
    }
}

fn hash_prompt(working_directory: &Path, filename: &str) -> Result<String> {
    let path = working_directory.join(filename);
    let contents =
        std::fs::read(&path).with_context(|| format!("reading rendered coordinator prompt at {}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&contents);
    Ok(format!("{:x}", hasher.finalize()))
}

/// A coordinator session just created by [`start_new`](super::start_new) already has the
/// current prompt, so its nudge baseline is seeded to match — otherwise
/// the very next adoption of this same session would spuriously nudge it
/// to re-read the instructions it just started with. Best-effort: a
/// failure here costs one avoidable nudge later, never a wrong or lost
/// one, so it must never fail session creation.
#[cfg(test)]
pub(super) fn seed_prompt_nudge_baseline(work_db: &WorkDb, working_directory: &Path) {
    seed_prompt_nudge_baseline_for_instance(work_db, crate::work::MAIN_COORDINATOR_INSTANCE_ID, working_directory);
}

#[cfg(test)]
pub(super) async fn maybe_nudge_prompt_change_with_chat(
    work_db: &WorkDb,
    tmux: &Tmux,
    record: &CoordinatorTmuxRecord,
    working_directory: &Path,
    service: Option<&ChatService>,
) {
    maybe_nudge_prompt_change_with_chat_for_instance(
        work_db,
        crate::work::MAIN_COORDINATOR_INSTANCE_ID,
        tmux,
        record,
        working_directory,
        service,
    )
    .await;
}

pub(super) fn seed_prompt_nudge_baseline_for_instance(work_db: &WorkDb, instance_id: &str, working_directory: &Path) {
    let key = prompt_nudge_hash_key(instance_id);
    let driver = work_db
        .coordinator_tmux_record_for_instance(instance_id)
        .ok()
        .flatten()
        .map(|r| r.driver)
        .unwrap_or_default();
    match hash_driver_prompt(working_directory, driver) {
        Ok(hash) => {
            if let Err(error) = work_db.set_metadata(&key, &hash) {
                tracing::warn!(
                    instance_id,
                    error = %format!("{error:#}"),
                    "coordinator prompt nudge: failed to seed baseline hash for freshly created session"
                );
            }
        }
        Err(error) => {
            tracing::warn!(
                instance_id,
                error = %format!("{error:#}"),
                "coordinator prompt nudge: failed to hash rendered prompt while seeding baseline"
            );
        }
    }
}

/// Nudge an *adopted* coordinator session to re-read its instructions when the
/// rendered prompt changed. Best-effort and non-fatal; failure before acceptance
/// leaves the stored hash unchanged so the next restart retries. Terminal `send_keys` only
/// proves pty acceptance (`"sent"`); chat acceptance proves a durable intent
/// (`"queued"`), with wire confirmation audited separately. The hash advances
/// at acceptance, so a later chat send failure does not trigger another nudge
/// on attach. Restart recovery replays still-pending durable intents instead.
pub(super) async fn maybe_nudge_prompt_change_with_chat_for_instance(
    work_db: &WorkDb,
    instance_id: &str,
    tmux: &Tmux,
    record: &CoordinatorTmuxRecord,
    working_directory: &Path,
    service: Option<&ChatService>,
) {
    let key = prompt_nudge_hash_key(instance_id);
    let current_hash = match hash_driver_prompt(working_directory, record.driver) {
        Ok(hash) => hash,
        Err(error) => {
            let error = format!("{error:#}");
            tracing::error!(%error, "coordinator prompt nudge: could not hash rendered prompt; skipping");
            audit::record_event(
                "coordinator_prompt_nudge",
                &json!({"outcome": "skipped", "reason": "hash_unavailable", "error": error}),
            );
            return;
        }
    };
    let last_nudged_hash = match work_db.get_metadata(&key) {
        Ok(value) => value,
        Err(error) => {
            let error = format!("{error:#}");
            tracing::warn!(%error, "coordinator prompt nudge: could not read last-nudged hash; skipping");
            audit::record_event(
                "coordinator_prompt_nudge",
                &json!({"outcome": "skipped", "reason": "metadata_unavailable", "error": error}),
            );
            return;
        }
    };
    let Some(last_nudged_hash) = last_nudged_hash else {
        // No recorded baseline: establish the current hash and do not send.
        if let Err(error) = work_db.set_metadata(&key, &current_hash) {
            tracing::warn!(error = %format!("{error:#}"), "coordinator prompt nudge: failed to seed baseline hash");
        }
        return;
    };
    if last_nudged_hash == current_hash {
        return;
    }

    let prompt_path = working_directory.join(record.driver.instructions_filename());
    let message = format!(
        "Your coordinator instructions changed since this session started. Re-read {} now and follow the updated instructions.",
        prompt_path.display()
    );
    let (sent, outcome_ok, outcome_unpersisted) = match record.backend {
        CoordinatorBackend::Chat => (
            chat_delivery::deliver_prompt_change_nudge(service, record, &message).await,
            "queued",
            "queued_unpersisted",
        ),
        CoordinatorBackend::Terminal => {
            let markers = crate::driver::DriverRegistry::default()
                .require("claude")
                .expect("the coordinator driver is registered")
                .blocking_dialog_markers();
            let tmux = tmux.clone().with_blocking_dialog_markers(markers);
            (
                tmux.send_keys(&record.session_name, &message).await,
                "sent",
                "sent_unpersisted",
            )
        }
    };
    match sent {
        Ok(()) => {
            if let Err(error) = work_db.set_metadata(&key, &current_hash) {
                let error = format!("{error:#}");
                tracing::error!(%error, "coordinator prompt nudge: accepted but failed to persist new hash");
                audit::record_event(
                    "coordinator_prompt_nudge",
                    &json!({"outcome": outcome_unpersisted, "session_name": record.session_name, "error": error}),
                );
                return;
            }
            audit::record_event(
                "coordinator_prompt_nudge",
                &json!({"outcome": outcome_ok, "session_name": record.session_name}),
            );
            tracing::info!(
                session_name = %record.session_name,
                outcome = outcome_ok,
                "coordinator prompt nudge accepted: instructions changed since session start"
            );
        }
        Err(error) => {
            audit::record_event(
                "coordinator_prompt_nudge",
                &json!({"outcome": "failed", "session_name": record.session_name, "error": format!("{error:#}")}),
            );
            tracing::error!(
                error = %format!("{error:#}"),
                session_name = %record.session_name,
                "coordinator prompt nudge: send failed; stored hash left unchanged so the next restart retries"
            );
        }
    }
}
