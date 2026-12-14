//! Flush Claude/Codex turn boundaries before destroying their worker pane.
//!
//! A completion proposal runs inside a tool call: immediate teardown prevents
//! the driver from writing its end-of-turn timing record. As with Grok, use
//! the driver's interrupt gesture, then ingest its final transcript directly;
//! the progress tailer may already have stopped when the execution completed.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use boss_engine_runtime::run_cost::TurnSettlement;

use super::*;

const INTERRUPT_SETTLE_TIMEOUT: Duration = Duration::from_secs(8);
const NATIVE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const STALE_OPEN_TURN_AGE_MS: i64 = 5 * 60 * 1_000;

struct TeardownInterrupt<'a> {
    tmux: &'a Tmux,
    session: &'a str,
}

#[async_trait::async_trait]
impl boss_engine_driver::InterruptKeySink for TeardownInterrupt<'_> {
    type Error = anyhow::Error;

    async fn send_interrupt_key(&mut self, key: &'static str) -> Result<(), Self::Error> {
        self.tmux.send_key(self.session, key).await
    }
}

impl ServerState {
    /// Called only after session-token verification, or with no transport when
    /// the worker is already dead. No clock is used to fabricate active time.
    pub(super) async fn capture_turn_time_before_reap(&self, execution_id: &str, transport: Option<(&Tmux, &str)>) {
        let db = self.work_db.clone();
        let cache = self.transcript_path_cache.clone();
        let id = execution_id.to_owned();
        let capture = async {
            let resolved = tokio::task::spawn_blocking(move || {
                let driver = boss_engine_completion::driver_transcript::driver_for_spawned_execution(&db, &id)?;
                if !matches!(
                    driver.descriptor().harness,
                    boss_engine_driver::HARNESS_CLAUDE
                        | boss_engine_driver::HARNESS_CODEX
                        | boss_engine_driver::HARNESS_AGY
                ) {
                    return None;
                }
                if let Some(path) = cache.get(&id) {
                    let root = driver.transcript_containment_root(&id).ok()?;
                    return Some((driver, PathBuf::from(path), root));
                }
                let (path, root) = boss_engine_runtime::run_cost::discover_execution_transcript_path(&db, &id)?;
                Some((driver, path, root))
            })
            .await?;
            let Some((driver, path, root)) = resolved else {
                return Ok::<(), anyhow::Error>(());
            };
            if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
                return Ok(());
            }
            let settlement = self.capture_turn_snapshot(execution_id, &path, root.as_deref()).await?;
            let Some((tmux, session)) = transport else {
                return Ok(());
            };
            match settlement {
                TurnSettlement::Settled => return Ok(()),
                TurnSettlement::AwaitingClaudeNative => {
                    return self.drain_claude_native(execution_id, &path, root.as_deref()).await;
                }
                TurnSettlement::Open { last_timestamp_ms } => {
                    if let Some(last_ms) = last_timestamp_ms
                        && now_epoch_ms().saturating_sub(last_ms) > STALE_OPEN_TURN_AGE_MS
                    {
                        tracing::debug!(execution_id, last_ms, "skipping teardown interrupt for stale open turn");
                        return Ok(());
                    }
                }
            }
            let Some(plan) = driver.interrupt_plan() else {
                return Ok(());
            };
            boss_engine_driver::send_interrupt_gesture(Some(&plan), &mut TeardownInterrupt { tmux, session }).await?;
            loop {
                tokio::time::sleep(POLL_INTERVAL).await;
                match self.capture_turn_snapshot(execution_id, &path, root.as_deref()).await? {
                    TurnSettlement::Settled => return Ok(()),
                    TurnSettlement::AwaitingClaudeNative => {
                        return self.drain_claude_native(execution_id, &path, root.as_deref()).await;
                    }
                    TurnSettlement::Open { .. } => {}
                }
            }
        };
        match tokio::time::timeout(INTERRUPT_SETTLE_TIMEOUT, capture).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(execution_id, %error, "final turn timing capture failed"),
            Err(_) => tracing::warn!(
                execution_id,
                "driver did not flush turn timing before teardown deadline"
            ),
        }
    }

    async fn drain_claude_native(
        &self,
        execution_id: &str,
        path: &std::path::Path,
        root: Option<&std::path::Path>,
    ) -> anyhow::Result<()> {
        let drain = async {
            loop {
                tokio::time::sleep(POLL_INTERVAL).await;
                if !matches!(
                    self.capture_turn_snapshot(execution_id, path, root).await?,
                    TurnSettlement::AwaitingClaudeNative
                ) {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        };
        match tokio::time::timeout(NATIVE_DRAIN_TIMEOUT, drain).await {
            Ok(result) => result,
            Err(_) => {
                tracing::debug!(
                    execution_id,
                    "claude native turn_duration did not arrive before drain deadline; keeping timestamp fallback"
                );
                Ok(())
            }
        }
    }

    /// Keep synchronous SQLite work off the runtime thread so the settlement
    /// deadline still bounds teardown under contention. A timed-out join keeps
    /// running, preserving any final timing already read from the transcript.
    async fn capture_turn_snapshot(
        &self,
        execution_id: &str,
        path: &std::path::Path,
        root: Option<&std::path::Path>,
    ) -> anyhow::Result<TurnSettlement> {
        let capture = self.run_cost_capture.clone();
        let db = self.work_db.clone();
        let id = execution_id.to_owned();
        let path = path.to_owned();
        let root = root.map(std::path::Path::to_owned);
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(async {
                capture.capture_and_persist(&db, &id, &path, root.as_deref()).await?;
                Ok(capture.turn_settlement(&id).await)
            })
        })
        .await?
    }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
