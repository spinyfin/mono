//! Flush Claude/Codex turn boundaries before destroying their worker pane.
//!
//! A completion proposal runs inside a tool call: immediate teardown prevents
//! the driver from writing its end-of-turn timing record. As with Grok, use
//! the driver's interrupt gesture, then ingest its final transcript directly;
//! the progress tailer may already have stopped when the execution completed.

use std::path::PathBuf;
use std::time::Duration;

use super::*;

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
                if !matches!(driver.descriptor().name, "claude" | "codex") {
                    return None;
                }
                let path = cache
                    .get(&id)
                    .or_else(|| db.transcript_path_for_execution(&id).ok().flatten())?;
                // Refuse a contained driver's read if its root cannot be resolved.
                let root = driver.transcript_containment_root(&id).ok()?;
                Some((driver, PathBuf::from(path), root))
            })
            .await?;
            let Some((driver, path, root)) = resolved else {
                return Ok::<(), anyhow::Error>(());
            };
            if !self.capture_turn_snapshot(execution_id, &path, root.as_deref()).await? {
                return Ok(());
            }
            let Some((tmux, session)) = transport else {
                return Ok(());
            };
            let Some(plan) = driver.interrupt_plan() else {
                return Ok(());
            };
            boss_engine_driver::send_interrupt_gesture(Some(&plan), &mut TeardownInterrupt { tmux, session }).await?;
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if !self.capture_turn_snapshot(execution_id, &path, root.as_deref()).await? {
                    return Ok(());
                }
            }
        };
        match tokio::time::timeout(Duration::from_secs(8), capture).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(execution_id, %error, "final turn timing capture failed"),
            Err(_) => tracing::warn!(
                execution_id,
                "driver did not flush turn timing before teardown deadline"
            ),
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
    ) -> anyhow::Result<bool> {
        let capture = self.run_cost_capture.clone();
        let db = self.work_db.clone();
        let id = execution_id.to_owned();
        let path = path.to_owned();
        let root = root.map(std::path::Path::to_owned);
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(async {
                capture.capture_and_persist(&db, &id, &path, root.as_deref()).await?;
                Ok(capture.has_open_turn(&id).await)
            })
        })
        .await?
    }
}
