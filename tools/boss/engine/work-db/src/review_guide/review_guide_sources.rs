//! Durable source-packet capture for automatic PR review guides.
//!
//! Core owns series identity and observation ordering. The lower
//! `boss_pr_review_sources` crate owns packet construction and reference
//! validation, so database reconciliation never grows a second GitHub client.

use sha2::{Digest, Sha256};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::query_ensure::RequireRow;
use crate::*;
use boss_pr_review_sources::SourcePacket;

#[path = "review_guide_doc_only.rs"]
pub(crate) mod doc_only;

const PACKET_ARTIFACT_DIR: &str = "review-guide-sources";
const MAX_CAPTURE_ATTEMPTS: i64 = 3;
#[path = "review_guide_source_retention.rs"]
mod retention;
pub(crate) use retention::SourceRetentionPolicy;
use retention::packet_store_lock;
pub(crate) use retention::{RETENTION_INDEXES_MIGRATION_ID, migrate_retention_indexes};

/// The lifecycle seam that requested a source capture. Kept with the durable
/// comparison row so diagnostics can tell an initial create observation from a
/// completion recovery or a later poller refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrSourceCaptureTrigger {
    Creation,
    Completion,
    Poller,
    Manual,
}

impl PrSourceCaptureTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Creation => "creation",
            Self::Completion => "completion",
            Self::Poller => "poller",
            Self::Manual => "manual",
        }
    }
}

/// A persisted immutable packet plus the durable ordering and provenance that
/// selected it. This is the diagnostic read surface; it is intentionally not
/// a board projection and retains the full packet for source inspection.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PrReviewGuideSourceCapture {
    pub comparison_id: String,
    pub series_id: String,
    pub root_task_id: String,
    pub observation_sequence: i64,
    pub trigger: String,
    pub packet_hash: String,
    /// Settled packet: every requested side was read or omitted for a
    /// reason that is a property of the immutable revision. `true` does
    /// not mean every side has `content`.
    pub complete: bool,
    pub omission_count: i64,
    #[builder(default = 1)]
    pub attempt_count: i64,
    pub captured_at: String,
    pub packet_path: Option<String>,
    pub omission_summary: Option<String>,
    pub packet: SourcePacket,
}

/// Result of an idempotent packet persistence attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrSourceCapturePersistOutcome {
    Stored(PrReviewGuideSourceCapture),
    Existing(PrReviewGuideSourceCapture),
    IgnoredStaleObservation,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Allocate the global observation order before starting an asynchronous
    /// source read. The returned sequence, rather than a response timestamp,
    /// fences delayed GitHub responses from replacing a newer observation.
    pub fn allocate_pr_review_guide_source_observation_sequence(&self) -> Result<i64> {
        self.allocate_pr_review_guide_source_observation_sequences(1)?
            .into_iter()
            .next()
            .context("block allocator returned no sequence for a unit allocation")
    }

    /// [`Self::allocate_pr_review_guide_source_observation_sequence`] for
    /// `count` reads about to start together: one contiguous, ascending
    /// block of sequences, allocated in a single statement.
    ///
    /// One statement for the whole batch, so the connection lock is taken
    /// once per probe rather than once per PR.
    pub fn allocate_pr_review_guide_source_observation_sequences(&self, count: usize) -> Result<Vec<i64>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let count = i64::try_from(count).context("review-guide source observation sequence block is too large")?;
        let conn = self.connect()?;
        // Seed the singleton on first use. Subsequent allocations preserve
        // the sequence persisted by earlier engine versions.
        conn.execute(
            "INSERT OR IGNORE INTO pr_review_guide_source_observation_sequence (id, last_sequence)
             VALUES (1, 0)",
            [],
        )?;
        let last: i64 = conn
            .query_row(
                "UPDATE pr_review_guide_source_observation_sequence
                 SET last_sequence = last_sequence + ?1
                 WHERE id = 1
                 RETURNING last_sequence",
                [count],
                |row| row.get(0),
            )
            .context("allocate PR review-guide source observation sequence block")?;
        Ok((last - count + 1..=last).collect())
    }

    /// Resolve an execution to the canonical task that owns its PR series.
    /// Revision rows deliberately collapse to their first non-revision parent;
    /// the revision task itself must never create a second comparison series.
    pub fn review_guide_source_root_for_execution(&self, execution_id: &str) -> Result<String> {
        let conn = self.connect()?;
        let execution = query_execution(&conn, execution_id).require("execution", execution_id)?;
        let task = query_task(&conn, &execution.work_item_id).require("task", &execution.work_item_id)?;
        if task.kind == TaskKind::Revision {
            return chain_root(&conn, &task.id);
        }
        Ok(task.id)
    }

    /// Whether the current PR comparison is documentation-only under the
    /// runtime rule. A revision resolves to the PR's chain root.
    pub fn review_guide_root_is_doc_only(&self, root_task_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let root = chain_root(&conn, root_task_id)?;
        let task = query_task(&conn, &root).require("task", &root)?;
        if !doc_only::files_rule_enabled(&conn)? {
            return Ok(doc_only::is_doc_only(&task.kind, false, None));
        }
        let comparison: Option<String> = conn
            .query_row(
                "SELECT selected_comparison_id FROM pr_review_guide_source_series
             WHERE root_task_id = ?1 AND canonical_pr_url = ?2",
                params![root, task.pr_url],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        drop(conn);
        match comparison {
            Some(comparison) => self.review_guide_comparison_is_doc_only(&root, &comparison),
            None => Ok(false),
        }
    }

    /// Map comparison and comment ids to their owning board task for
    /// attention/audit purposes. Unresolved ids and ordinary board ids are
    /// returned unchanged.
    pub fn owning_work_item_id(&self, work_item_id: &str) -> String {
        self.try_owning_work_item_id(work_item_id)
            .unwrap_or_else(|_| work_item_id.to_owned())
    }

    /// Resolve an owner while preserving database failures for retrying callers.
    pub fn try_owning_work_item_id(&self, work_item_id: &str) -> Result<String> {
        let owner = match classify_id(work_item_id) {
            Ok(ItemKind::Comparison) => {
                let conn = self.connect()?;
                comparison_root_and_head_on(&conn, work_item_id)?.map(|root| root.root_task_id)
            }
            Ok(ItemKind::Comment) => {
                let conn = self.connect()?;
                crate::dispatch_focus::comment_owner_on(&conn, work_item_id)?
            }
            _ => None,
        };
        Ok(owner.unwrap_or_else(|| work_item_id.to_owned()))
    }

    /// Persist a packet only when its observation is at least as new as the
    /// series's latest observation. A delayed older poll receives an explicit
    /// no-op outcome; it cannot roll the desired comparison backwards.
    pub fn persist_pr_review_guide_source_capture(
        &self,
        root_task_id: &str,
        observation_sequence: i64,
        trigger: PrSourceCaptureTrigger,
        packet: &SourcePacket,
    ) -> Result<PrSourceCapturePersistOutcome> {
        self.persist_source_capture_with_publisher(
            root_task_id,
            observation_sequence,
            trigger,
            packet,
            publish_packet_artifact,
        )
    }

    fn persist_source_capture_with_publisher(
        &self,
        root_task_id: &str,
        observation_sequence: i64,
        trigger: PrSourceCaptureTrigger,
        packet: &SourcePacket,
        publish: impl FnOnce(&Path, &str, &[u8]) -> Result<String>,
    ) -> Result<PrSourceCapturePersistOutcome> {
        let mut publish = Some(publish);
        let conn = self.connect()?;
        let latest: Option<i64> = conn
            .query_row(
                "SELECT latest_observation_sequence FROM pr_review_guide_source_series
             WHERE canonical_pr_url = ?1 AND root_task_id = ?2",
                params![packet.canonical_pr_url, root_task_id],
                |row| row.get(0),
            )
            .optional()?;
        if latest.is_some_and(|latest| observation_sequence < latest) {
            return Ok(PrSourceCapturePersistOutcome::IgnoredStaleObservation);
        }
        drop(conn);
        let packet_bytes = serde_json::to_vec(packet).context("serialize captured PR source packet")?;
        let packet_hash = packet.content_hash()?;
        let complete = packet.is_complete();
        let omission_count = packet.omissions.len() as i64;
        let omission_summary =
            serde_json::to_string(&packet.omissions).context("serialize captured PR source omission summary")?;
        let artifact_root = self.artifact_root()?;
        let now = now_string();
        // Protect published-but-not-yet-referenced blobs across processes.
        // This store lock never serializes database-only operations.
        let _publication = packet_store_lock(&artifact_root, false)?;
        let mut published: Option<String> = None;
        loop {
            let (series_id, existing_meta) = {
                let mut conn = self.connect()?;
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let (series_id, latest_sequence) =
                    source_series_for_write(&tx, &packet.canonical_pr_url, root_task_id, &now)?;
                if observation_sequence < latest_sequence {
                    tx.commit()?;
                    drop(conn);
                    drop(_publication);
                    if let Some(path) = published.as_ref() {
                        gc_packet_blob(self, &artifact_root, path);
                    }
                    return Ok(PrSourceCapturePersistOutcome::IgnoredStaleObservation);
                }
                let existing_meta =
                    capture_metadata_by_endpoints(&tx, &series_id, &packet.observed_base_sha, &packet.head_sha)?;
                tx.commit()?;
                (series_id, existing_meta)
            };

            let existing = match existing_meta {
                None => None,
                Some(meta) => match load_packet(&artifact_root, meta.packet_path.as_deref(), &meta.packet_hash) {
                    Ok(loaded) => Some(meta.with_packet(loaded)),
                    Err(LoadPacketError::Io { path, source }) => {
                        return Err(LoadPacketError::Io { path, source }.into());
                    }
                    Err(error) => {
                        discard_unreadable_capture(self, &artifact_root, &series_id, &meta, &error)?;
                        None
                    }
                },
            };
            let needs_blob = existing
                .as_ref()
                .is_none_or(|existing| !existing.complete && (complete || omission_count < existing.omission_count));
            if needs_blob && published.is_none() {
                published = Some(publish.take().expect("publish once")(
                    &artifact_root,
                    &packet_hash,
                    &packet_bytes,
                )?);
                // Recheck both sequence and endpoint guards after publication.
                continue;
            }

            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let latest_sequence: i64 = tx.query_row(
                "SELECT latest_observation_sequence FROM pr_review_guide_source_series WHERE id = ?1",
                [&series_id],
                |row| row.get(0),
            )?;
            if observation_sequence < latest_sequence {
                tx.commit()?;
                drop(conn);
                drop(_publication);
                if let Some(path) = published.as_ref() {
                    gc_packet_blob(self, &artifact_root, path);
                }
                return Ok(PrSourceCapturePersistOutcome::IgnoredStaleObservation);
            }
            let current_meta =
                capture_metadata_by_endpoints(&tx, &series_id, &packet.observed_base_sha, &packet.head_sha)?;
            if capture_version_changed(existing.as_ref(), current_meta.as_ref()) {
                tx.commit()?;
                drop(conn);
                continue;
            }
            if let Some(mut existing) = existing {
                doc_only::record(&tx, &existing.comparison_id, &existing.packet)?;
                tx.execute(
                "UPDATE pr_review_guide_source_comparisons SET attempt_count = attempt_count + 1, probe_base_sha = ?2 WHERE id = ?1",
                params![existing.comparison_id, packet.probe_base_sha],
            )?;
                existing.attempt_count += 1;
                let should_upgrade = !existing.complete && (complete || omission_count < existing.omission_count);
                if should_upgrade {
                    let superseded_path = existing.packet_path.clone();
                    let packet_path = published.take().expect("packet published outside transaction");
                    tx.execute(
                    "UPDATE pr_review_guide_source_comparisons
                     SET packet_hash = ?2, complete = ?3, omission_count = ?4, packet_path = ?5, omission_summary_json = ?6
                     WHERE id = ?1",
                    params![
                        existing.comparison_id,
                        packet_hash,
                        if complete { 1 } else { 0 },
                        omission_count,
                        packet_path.clone(),
                        omission_summary.clone(),
                    ],
                )?;
                    select_comparison(&tx, &series_id, &existing.comparison_id, observation_sequence, &now)?;
                    tx.commit()?;
                    drop(conn);
                    drop(_publication);
                    if let Some(old_path) = superseded_path
                        && old_path != packet_path
                    {
                        gc_packet_blob(self, &artifact_root, &old_path);
                    }
                    let mut upgraded = existing;
                    upgraded.packet_hash = packet_hash;
                    upgraded.complete = complete;
                    upgraded.omission_count = omission_count;
                    upgraded.packet_path = Some(packet_path);
                    upgraded.omission_summary = Some(omission_summary);
                    upgraded.packet = packet.clone();
                    return Ok(PrSourceCapturePersistOutcome::Stored(upgraded));
                }
                select_comparison(&tx, &series_id, &existing.comparison_id, observation_sequence, &now)?;
                tx.commit()?;
                drop(conn);
                drop(_publication);
                if let Some(path) = published.as_ref() {
                    gc_packet_blob(self, &artifact_root, path);
                }
                return Ok(PrSourceCapturePersistOutcome::Existing(existing));
            }

            let packet_path = published.take().expect("packet published outside transaction");
            let comparison_id = next_id("prgc");
            let capture = PrReviewGuideSourceCapture {
                comparison_id: comparison_id.clone(),
                series_id: series_id.clone(),
                root_task_id: root_task_id.to_owned(),
                observation_sequence,
                trigger: trigger.as_str().to_owned(),
                packet_hash: packet_hash.clone(),
                complete,
                omission_count,
                attempt_count: 1,
                captured_at: now.clone(),
                packet_path: Some(packet_path.clone()),
                omission_summary: Some(omission_summary.clone()),
                packet: packet.clone(),
            };
            tx.execute(
            "INSERT INTO pr_review_guide_source_comparisons
             (id, series_id, observation_sequence, observed_base_sha, merge_base_sha, head_sha,
              trigger, packet_hash, complete, omission_count, packet_path, omission_summary_json, captured_at, probe_base_sha)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                comparison_id,
                series_id,
                observation_sequence,
                packet.observed_base_sha,
                packet.merge_base_sha,
                packet.head_sha,
                trigger.as_str(),
                packet_hash,
                if complete { 1 } else { 0 },
                omission_count,
                packet_path,
                omission_summary,
                now,
                packet.probe_base_sha,
            ],
        )?;
            doc_only::record(&tx, &capture.comparison_id, packet)?;
            select_comparison(
                &tx,
                &capture.series_id,
                &capture.comparison_id,
                observation_sequence,
                &capture.captured_at,
            )?;
            tx.commit()?;
            return Ok(PrSourceCapturePersistOutcome::Stored(capture));
        }
    }

    /// Record a collection error even when metadata could not yield a packet.
    /// This is monotonic like successful persistence and supplies the precise
    /// omission/failure diagnostic rather than silently dropping a wake-up.
    pub fn record_pr_review_guide_source_capture_failure(
        &self,
        root_task_id: &str,
        canonical_pr_url: &str,
        observation_sequence: i64,
        error: &str,
    ) -> Result<bool> {
        let now = now_string();
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT id, root_task_id, latest_observation_sequence
                 FROM pr_review_guide_source_series WHERE canonical_pr_url = ?1",
                [canonical_pr_url],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (series_id, latest_sequence) = match existing {
            Some((series_id, existing_root, latest_sequence)) => {
                if existing_root != root_task_id {
                    bail!(
                        "canonical PR `{canonical_pr_url}` is already associated with root task `{existing_root}`, not `{root_task_id}`"
                    );
                }
                (series_id, latest_sequence)
            }
            None => {
                let series_id = next_id("prgs");
                tx.execute(
                    "INSERT OR IGNORE INTO pr_review_guide_source_series
                     (id, root_task_id, canonical_pr_url, latest_observation_sequence, last_capture_error, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 0, NULL, ?4, ?4)",
                    params![series_id, root_task_id, canonical_pr_url, now],
                )?;
                let (series_id, existing_root, latest_sequence): (String, String, i64) = tx.query_row(
                    "SELECT id, root_task_id, latest_observation_sequence
                     FROM pr_review_guide_source_series WHERE canonical_pr_url = ?1",
                    [canonical_pr_url],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                if existing_root != root_task_id {
                    bail!(
                        "canonical PR `{canonical_pr_url}` is already associated with root task `{existing_root}`, not `{root_task_id}`"
                    );
                }
                (series_id, latest_sequence)
            }
        };
        if observation_sequence < latest_sequence {
            tx.commit()?;
            return Ok(false);
        }
        // A readable guide is failed (and its in-flight generation fenced) only
        // when the failed observation concerns a head the guide does not cover:
        // a revision-attributed head that differs from the comparison being
        // generated or published. A transient failure on an unchanged head
        // only records the error; the next capture clears it.
        let concerns_other_head = "readable_version_id IS NOT NULL AND EXISTS (
                 SELECT 1 FROM pr_review_guide_revision_heads r
                 WHERE r.root_task_id = pr_review_guide_source_series.root_task_id
                   AND r.pr_url = pr_review_guide_source_series.canonical_pr_url
                   AND r.observation_sequence = ?2
                   AND r.head_sha != COALESCE(
                       (SELECT c.head_sha FROM pr_review_guide_source_comparisons c
                        WHERE c.id = pr_review_guide_source_series.selected_comparison_id),
                       (SELECT c.head_sha FROM pr_review_guide_versions v
                        JOIN pr_review_guide_source_comparisons c ON c.id = v.comparison_id
                        WHERE v.id = pr_review_guide_source_series.readable_version_id)))";
        tx.execute(
            &format!(
                "UPDATE pr_review_guide_source_series
                 SET latest_observation_sequence = ?2, last_capture_error = ?3, updated_at = ?4,
                     guide_lifecycle = CASE WHEN {concerns_other_head} THEN 'failed' ELSE guide_lifecycle END,
                     request_epoch = request_epoch + CASE WHEN {concerns_other_head} THEN 1 ELSE 0 END
                 WHERE id = ?1"
            ),
            params![series_id, observation_sequence, error, now],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Diagnostic read path for an immutable packet. Returns the currently
    /// selected comparison for the requested canonical root; packet content
    /// remains in engine storage and is never re-fetched from a moving ref.
    pub fn get_latest_pr_review_guide_source_capture(
        &self,
        root_task_id: &str,
    ) -> Result<Option<PrReviewGuideSourceCapture>> {
        let conn = self.connect()?;
        let artifact_root = self.artifact_root()?;
        conn.query_row(
            "SELECT s.id, s.root_task_id, c.observation_sequence, c.trigger, c.packet_hash,
                    c.complete, c.captured_at, c.id, c.packet_path, c.omission_count, c.omission_summary_json, c.attempt_count
             FROM pr_review_guide_source_series s
             JOIN pr_review_guide_source_comparisons c ON c.id = s.selected_comparison_id
             WHERE s.root_task_id = ?1 ORDER BY s.latest_observation_sequence DESC, s.id DESC LIMIT 1",
            [root_task_id],
            |row| map_capture(row, &artifact_root),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Look up a persisted immutable source packet for `(root_task_id, head_sha)`,
    /// even if the series later moved `selected_comparison_id` to a newer head.
    pub fn get_pr_review_guide_source_capture_for_head(
        &self,
        root_task_id: &str,
        head_sha: &str,
    ) -> Result<Option<PrReviewGuideSourceCapture>> {
        let conn = self.connect()?;
        let artifact_root = self.artifact_root()?;
        conn.query_row(
            "SELECT s.id, s.root_task_id, c.observation_sequence, c.trigger, c.packet_hash,
                    c.complete, c.captured_at, c.id, c.packet_path, c.omission_count, c.omission_summary_json, c.attempt_count
             FROM pr_review_guide_source_series s
             JOIN pr_review_guide_source_comparisons c ON c.series_id = s.id
             WHERE s.root_task_id = ?1
               AND c.head_sha = ?2
             ORDER BY c.complete DESC, c.observation_sequence DESC, c.id DESC
             LIMIT 1",
            params![root_task_id, head_sha],
            |row| map_capture(row, &artifact_root),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Look up one immutable comparison by its own id — the review-guide job
    /// path's entry point (synthetic work-item resolution, spawn-time packet
    /// load). Unlike [`Self::get_latest_pr_review_guide_source_capture`],
    /// this does not require the comparison to be the series' currently
    /// selected one: a bound attempt always reads its own exact comparison,
    /// even after the series has moved on to a newer one (publication
    /// fencing happens separately, at publish time).
    pub fn get_pr_review_guide_comparison_by_id(
        &self,
        comparison_id: &str,
    ) -> Result<Option<PrReviewGuideSourceCapture>> {
        let conn = self.connect()?;
        self.pr_review_guide_comparison_on(&conn, comparison_id)
    }

    /// [`Self::get_pr_review_guide_comparison_by_id`] for a caller that already
    /// holds the connection.
    pub(super) fn pr_review_guide_comparison_on(
        &self,
        conn: &Connection,
        comparison_id: &str,
    ) -> Result<Option<PrReviewGuideSourceCapture>> {
        let artifact_root = self.artifact_root()?;
        let Some(root) = comparison_root_and_head_on(conn, comparison_id)? else {
            return Ok(None);
        };
        conn.query_row(
            "SELECT c.series_id, ?2, c.observation_sequence, c.trigger, c.packet_hash,
                    c.complete, c.captured_at, c.id, c.packet_path, c.omission_count, c.omission_summary_json, c.attempt_count
             FROM pr_review_guide_source_comparisons c
             WHERE c.id = ?1",
            rusqlite::params![comparison_id, root.root_task_id],
            |row| map_capture(row, &artifact_root),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Select a settled or retry-exhausted REST comparison.
    pub fn select_complete_pr_review_guide_source_capture(
        &self,
        root_task_id: &str,
        pr_url: &str,
        base_sha: &str,
        head_sha: &str,
        sequence: i64,
    ) -> Result<bool> {
        self.select_pr_review_guide_source_capture(
            root_task_id,
            pr_url,
            base_sha,
            head_sha,
            sequence,
            SourceCaptureSelectMode::Complete,
        )
    }

    /// Probe lookup avoids a metadata subprocess for unchanged observations.
    pub fn select_probe_pr_review_guide_source_capture(
        &self,
        root_task_id: &str,
        pr_url: &str,
        base_sha: &str,
        head_sha: &str,
        sequence: i64,
    ) -> Result<bool> {
        self.select_pr_review_guide_source_capture(
            root_task_id,
            pr_url,
            base_sha,
            head_sha,
            sequence,
            SourceCaptureSelectMode::Probe,
        )
    }

    /// Like [`Self::select_probe_pr_review_guide_source_capture`] without
    /// reading the packet blob. A poller sweep uses this to skip GitHub work
    /// for an already-recorded comparison without hashing artifacts on the
    /// async worker. The capture task still validates the blob.
    pub fn select_probe_pr_review_guide_source_row(
        &self,
        root_task_id: &str,
        pr_url: &str,
        base_sha: &str,
        head_sha: &str,
        sequence: i64,
    ) -> Result<bool> {
        self.select_pr_review_guide_source_capture(
            root_task_id,
            pr_url,
            base_sha,
            head_sha,
            sequence,
            SourceCaptureSelectMode::ProbeRow,
        )
    }

    fn select_pr_review_guide_source_capture(
        &self,
        root_task_id: &str,
        pr_url: &str,
        base_sha: &str,
        head_sha: &str,
        sequence: i64,
        mode: SourceCaptureSelectMode,
    ) -> Result<bool> {
        let probe = mode.probe();
        let validate_artifact = mode.validate_artifact();
        let conn = self.connect()?;
        let existing: Option<(String, String, String, i64, String, Option<String>)> = conn
            .query_row(
                "SELECT s.id, c.id, s.root_task_id, s.latest_observation_sequence, c.packet_hash, c.packet_path
             FROM pr_review_guide_source_series s
             JOIN pr_review_guide_source_comparisons c ON c.series_id = s.id
             WHERE s.canonical_pr_url = ?1 AND c.head_sha = ?3
             AND (CASE WHEN ?4 THEN COALESCE(c.probe_base_sha, c.observed_base_sha) ELSE c.observed_base_sha END) = ?2
             AND (c.complete = 1 OR c.attempt_count >= ?5)
             ORDER BY c.observation_sequence DESC LIMIT 1",
                params![pr_url, base_sha, head_sha, probe, MAX_CAPTURE_ATTEMPTS],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((series, comparison, root, _, hash, path)) = existing else {
            return Ok(false);
        };
        anyhow::ensure!(
            root == root_task_id,
            "canonical PR is already associated with another root task"
        );
        drop(conn);
        let artifact_root = self.artifact_root()?;
        let validation = if validate_artifact {
            Some(load_packet(&artifact_root, path.as_deref(), &hash))
        } else {
            None
        };
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let latest: Option<i64> = tx
            .query_row(
                "SELECT s.latest_observation_sequence FROM pr_review_guide_source_series s
             JOIN pr_review_guide_source_comparisons c ON c.series_id = s.id
             WHERE s.id = ?1 AND c.id = ?2 AND c.packet_hash = ?3 AND c.packet_path IS ?4 AND (c.complete = 1 OR c.attempt_count >= ?5)",
                params![series, comparison, hash, path, MAX_CAPTURE_ATTEMPTS],
                |row| row.get(0),
            )
            .optional()?;
        let Some(latest) = latest else {
            return Ok(false);
        };
        if let Some(Ok(packet)) = &validation {
            doc_only::record(&tx, &comparison, packet)?;
        }
        if let Some(Err(error)) = validation {
            match &error {
                LoadPacketError::Io { .. } => {
                    tx.execute(
                        "UPDATE pr_review_guide_source_series
                         SET last_capture_error = CASE WHEN selected_comparison_id = ?2 OR latest_observation_sequence <= ?4
                             THEN ?3 ELSE last_capture_error END
                         WHERE id = ?1",
                        params![series, comparison, error.to_string(), sequence],
                    )?;
                    tx.commit()?;
                    tracing::warn!(%error, pr_url, "transient source artifact read failure; retrying comparison");
                    return Ok(false);
                }
                LoadPacketError::Missing { .. } | LoadPacketError::Corrupt { .. } => {
                    if let Some(path) = &path {
                        match fs::remove_file(artifact_root.join(path)) {
                            Ok(()) => {}
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => return Err(error.into()),
                        }
                    }
                    // Forget the unusable comparison so the next collection can replace it.
                    tx.execute(
                        "DELETE FROM pr_review_guide_source_comparisons WHERE id = ?1",
                        [&comparison],
                    )?;
                    tx.execute(
                        "UPDATE pr_review_guide_source_series
                         SET selected_comparison_id = CASE WHEN selected_comparison_id = ?2 THEN NULL ELSE selected_comparison_id END,
                             last_capture_error = CASE WHEN selected_comparison_id = ?2 OR latest_observation_sequence <= ?4
                                 THEN ?3 ELSE last_capture_error END
                         WHERE id = ?1",
                        params![series, comparison, error.to_string(), sequence],
                    )?;
                    tx.commit()?;
                    tracing::warn!(%error, pr_url, "invalid source artifact; recollecting comparison");
                    return Ok(false);
                }
            }
        }
        if sequence >= latest {
            select_comparison(&tx, &series, &comparison, sequence, &now_string())?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// A collector error still consumes a retry of existing incomplete evidence.
    pub fn record_pr_review_guide_source_retry_error(
        &self,
        pr_url: &str,
        endpoints: &boss_pr_review_sources::PinnedComparison,
    ) -> Result<()> {
        self.connect()?.execute(
            "UPDATE pr_review_guide_source_comparisons SET attempt_count = attempt_count + 1
             WHERE observed_base_sha = ?2 AND head_sha = ?3 AND complete = 0
             AND series_id IN (SELECT id FROM pr_review_guide_source_series WHERE canonical_pr_url = ?1)",
            params![pr_url, endpoints.base_sha, endpoints.head_sha],
        )?;
        Ok(())
    }

    pub fn remember_pr_review_guide_probe(
        &self,
        pr_url: &str,
        endpoints: &boss_pr_review_sources::PinnedComparison,
        probe_base: &str,
        sequence: i64,
    ) -> Result<()> {
        self.connect()?.execute(
            "UPDATE pr_review_guide_source_comparisons SET probe_base_sha = ?4
             WHERE observed_base_sha = ?2 AND head_sha = ?3 AND series_id IN
             (SELECT id FROM pr_review_guide_source_series WHERE canonical_pr_url = ?1 AND latest_observation_sequence = ?5)",
            params![pr_url, endpoints.base_sha, endpoints.head_sha, probe_base, sequence],
        )?;
        Ok(())
    }

    pub(crate) fn artifact_root(&self) -> Result<PathBuf> {
        self.path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .with_context(|| {
                format!(
                    "work db `{}` has no parent directory for source-packet artifacts",
                    self.path.display()
                )
            })
    }

    /// Belt-and-braces sweep for packet blobs orphaned by a crash between
    /// publish and commit. Collects the live path set under `connect()`,
    /// then walks the store after dropping that guard so the process-wide
    /// connection mutex is not held for a directory walk.
    ///
    /// `staging_owner_is_dead` is the host's process observation: it must
    /// return `true` only when the pid is proven gone. A staging file named
    /// for a pid it does not report dead is left alone. Storage never probes
    /// processes itself.
    pub fn gc_unreferenced_pr_review_guide_source_artifacts_with(
        &self,
        staging_owner_is_dead: &dyn Fn(i32) -> bool,
    ) -> Result<()> {
        let artifact_root = self.artifact_root()?;
        // connect() is process-local. The store lock also excludes publishers
        // in other processes; skip this pass if a publisher is active.
        let Some(_gc) = packet_store_lock(&artifact_root, true)? else {
            return Ok(());
        };
        self.prune_pr_review_guide_sources(SourceRetentionPolicy::default())?;
        delete_orphan_tmp_packet_artifacts(&artifact_root, staging_owner_is_dead)?;
        let live = {
            let conn = self.connect()?;
            live_packet_paths(&conn)?
        };
        let mut candidates = unreferenced_packet_blob_paths(&artifact_root, &live);
        candidates.sort_unstable();
        let conn = self.connect()?;
        for relative in candidates {
            if let Err(err) = delete_unreferenced_packet_artifact(&conn, &artifact_root, &relative) {
                tracing::warn!(path = %relative, ?err, "source packet GC could not delete orphan; continuing sweep");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum SourceCaptureSelectMode {
    Complete,
    Probe,
    ProbeRow,
}

impl SourceCaptureSelectMode {
    fn probe(self) -> bool {
        matches!(self, Self::Probe | Self::ProbeRow)
    }

    fn validate_artifact(self) -> bool {
        matches!(self, Self::Complete | Self::Probe)
    }
}

fn select_comparison(
    tx: &rusqlite::Transaction<'_>,
    series_id: &str,
    comparison_id: &str,
    observation_sequence: i64,
    now: &str,
) -> Result<()> {
    tx.execute(
        "UPDATE pr_review_guide_source_series
         SET latest_observation_sequence = MAX(latest_observation_sequence, ?2),
             -- A capture failure that failed a readable guide is undone once the
             -- recapture re-selects the comparison that guide already covers; a
             -- different head is re-admitted as a fresh update by the enqueue.
             guide_lifecycle = CASE WHEN guide_lifecycle = 'failed' AND last_capture_error IS NOT NULL
                 AND ?3 = (SELECT v.comparison_id FROM pr_review_guide_versions v
                           WHERE v.id = pr_review_guide_source_series.readable_version_id)
                 THEN 'ready' ELSE guide_lifecycle END,
             last_capture_error = NULL,
             selected_comparison_id = ?3,
             updated_at = ?4
         WHERE id = ?1",
        params![series_id, observation_sequence, comparison_id, now],
    )?;
    Ok(())
}

fn source_series_for_write(
    tx: &rusqlite::Transaction<'_>,
    canonical_pr_url: &str,
    root_task_id: &str,
    now: &str,
) -> Result<(String, i64)> {
    let existing_series: Option<(String, String, i64)> = tx
        .query_row(
            "SELECT id, root_task_id, latest_observation_sequence
                 FROM pr_review_guide_source_series WHERE canonical_pr_url = ?1",
            [canonical_pr_url],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    match existing_series {
        Some((series_id, existing_root, latest_sequence)) => {
            if existing_root != root_task_id {
                bail!(
                    "canonical PR `{canonical_pr_url}` is already associated with root task `{existing_root}`, not `{root_task_id}`"
                );
            }
            Ok((series_id, latest_sequence))
        }
        None => {
            let series_id = next_id("prgs");
            tx.execute(
                "INSERT OR IGNORE INTO pr_review_guide_source_series
                     (id, root_task_id, canonical_pr_url, latest_observation_sequence, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 0, ?4, ?4)",
                params![series_id, root_task_id, canonical_pr_url, now],
            )?;
            let (series_id, existing_root, latest_sequence): (String, String, i64) = tx.query_row(
                "SELECT id, root_task_id, latest_observation_sequence
                     FROM pr_review_guide_source_series WHERE canonical_pr_url = ?1",
                [canonical_pr_url],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            if existing_root != root_task_id {
                bail!(
                    "canonical PR `{canonical_pr_url}` is already associated with root task `{existing_root}`, not `{root_task_id}`"
                );
            }
            Ok((series_id, latest_sequence))
        }
    }
}

fn capture_metadata_by_endpoints(
    conn: &Connection,
    series_id: &str,
    base_sha: &str,
    head_sha: &str,
) -> Result<Option<CaptureMetadata>> {
    conn.query_row(
        "SELECT s.id, s.root_task_id, c.observation_sequence, c.trigger, c.packet_hash,
                c.complete, c.captured_at, c.id, c.packet_path, c.omission_count, c.omission_summary_json, c.attempt_count
         FROM pr_review_guide_source_series s
         JOIN pr_review_guide_source_comparisons c ON c.series_id = s.id
         WHERE c.series_id = ?1 AND c.observed_base_sha = ?2 AND c.head_sha = ?3",
        params![series_id, base_sha, head_sha],
        CaptureMetadata::from_row,
    )
    .optional()
    .map_err(Into::into)
}

fn discard_unreadable_capture(
    db: &WorkDb,
    artifact_root: &Path,
    series_id: &str,
    meta: &CaptureMetadata,
    error: &LoadPacketError,
) -> Result<()> {
    let mut conn = db.connect()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE pr_review_guide_source_series SET selected_comparison_id = NULL
         WHERE id = ?1 AND selected_comparison_id = ?2
           AND EXISTS (
               SELECT 1 FROM pr_review_guide_source_comparisons c
               WHERE c.id = ?2 AND c.packet_hash = ?3 AND c.packet_path IS ?4
           )",
        params![series_id, meta.comparison_id, meta.packet_hash, meta.packet_path],
    )?;
    let deleted = tx.execute(
        "DELETE FROM pr_review_guide_source_comparisons
         WHERE id = ?1 AND packet_hash = ?2 AND packet_path IS ?3",
        params![meta.comparison_id, meta.packet_hash, meta.packet_path],
    )?;
    tx.commit()?;
    drop(conn);
    if deleted > 0 {
        if let Some(path) = &meta.packet_path {
            gc_packet_blob(db, artifact_root, path);
        }
        tracing::warn!(%error, comparison_id = meta.comparison_id, "invalid source artifact; replacing comparison");
    }
    Ok(())
}

fn capture_version_changed(existing: Option<&PrReviewGuideSourceCapture>, current: Option<&CaptureMetadata>) -> bool {
    match (existing, current) {
        (None, None) => false,
        (Some(existing), Some(current)) => {
            existing.comparison_id != current.comparison_id
                || existing.packet_hash != current.packet_hash
                || existing.packet_path != current.packet_path
                || existing.complete != current.complete
                || existing.omission_count != current.omission_count
        }
        _ => true,
    }
}

fn gc_packet_blob(db: &WorkDb, artifact_root: &Path, relative: &str) {
    let cleanup = (|| -> Result<()> {
        if let Some(_gc) = packet_store_lock(artifact_root, true)? {
            let conn = db.connect()?;
            delete_unreferenced_packet_artifact(&conn, artifact_root, relative)?;
        }
        Ok(())
    })();
    if let Err(err) = cleanup {
        tracing::warn!(path = %relative, ?err, "source packet blob cleanup failed");
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct CaptureMetadata {
    series_id: String,
    root_task_id: String,
    observation_sequence: i64,
    trigger: String,
    packet_hash: String,
    complete: bool,
    captured_at: String,
    comparison_id: String,
    packet_path: Option<String>,
    omission_count: i64,
    attempt_count: i64,
    omission_summary: Option<String>,
}

impl CaptureMetadata {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            series_id: row.get(0)?,
            root_task_id: row.get(1)?,
            observation_sequence: row.get(2)?,
            trigger: row.get(3)?,
            packet_hash: row.get(4)?,
            complete: row.get::<_, i64>(5)? != 0,
            captured_at: row.get(6)?,
            comparison_id: row.get(7)?,
            packet_path: row.get(8)?,
            omission_count: row.get(9)?,
            attempt_count: row.get(11)?,
            omission_summary: row.get(10)?,
        })
    }

    fn with_packet(self, packet: SourcePacket) -> PrReviewGuideSourceCapture {
        PrReviewGuideSourceCapture {
            series_id: self.series_id,
            root_task_id: self.root_task_id,
            observation_sequence: self.observation_sequence,
            trigger: self.trigger,
            packet_hash: self.packet_hash,
            complete: self.complete,
            captured_at: self.captured_at,
            comparison_id: self.comparison_id,
            packet_path: self.packet_path,
            omission_count: self.omission_count,
            attempt_count: self.attempt_count,
            omission_summary: self.omission_summary,
            packet,
        }
    }
}

fn map_capture(row: &Row<'_>, artifact_root: &Path) -> rusqlite::Result<PrReviewGuideSourceCapture> {
    let metadata = CaptureMetadata::from_row(row)?;
    let packet =
        load_packet(artifact_root, metadata.packet_path.as_deref(), &metadata.packet_hash).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::other(error.to_string())),
            )
        })?;
    Ok(metadata.with_packet(packet))
}

#[doc(hidden)]
pub(crate) use test_support::set_before_packet_read_hook;
#[doc(hidden)]
mod test_support {
    use super::*;

    thread_local! {
        pub(crate) static BEFORE_PACKET_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    }

    /// Install a one-shot hook on this thread. Production never installs one.
    pub(crate) fn set_before_packet_read_hook(hook: Box<dyn FnOnce()>) {
        BEFORE_PACKET_READ.with(|slot| *slot.borrow_mut() = Some(hook));
    }

    pub(super) fn run_before_packet_read_hook() {
        if let Some(hook) = BEFORE_PACKET_READ.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    #[work_db_boundary::instrument]
    impl WorkDb {
        #[doc(hidden)]
        /// [`Self::gc_unreferenced_pr_review_guide_source_artifacts_with`] with no
        /// process observation: no other process's staging file is provably
        /// orphaned, so none is removed. Production sweeps supply an observer.
        pub fn gc_unreferenced_pr_review_guide_source_artifacts(&self) -> Result<()> {
            self.gc_unreferenced_pr_review_guide_source_artifacts_with(&|_| false)
        }
    }
}

#[cfg(test)]
pub(crate) use test_support::BEFORE_PACKET_READ;

#[derive(Debug)]
pub(crate) enum LoadPacketError {
    Missing { path: Option<String> },
    Corrupt { path: String, detail: String },
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for LoadPacketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { path: None } => {
                write!(f, "missing referenced source packet blob: no artifact path")
            }
            Self::Missing { path: Some(path) } => {
                write!(f, "missing referenced source packet blob at {path}")
            }
            Self::Corrupt { path, detail } => {
                write!(f, "source packet integrity failure at {path}: {detail}")
            }
            Self::Io { path, source } => {
                write!(f, "could not read source packet blob at {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for LoadPacketError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Missing { .. } | Self::Corrupt { .. } => None,
        }
    }
}

pub(crate) fn load_packet(
    artifact_root: &Path,
    packet_path: Option<&str>,
    expected_hash: &str,
) -> std::result::Result<SourcePacket, LoadPacketError> {
    test_support::run_before_packet_read_hook();
    let Some(packet_path) = packet_path.filter(|path| !path.is_empty()) else {
        return Err(LoadPacketError::Missing { path: None });
    };
    let path = artifact_root.join(packet_path);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(LoadPacketError::Missing {
                path: Some(path.display().to_string()),
            });
        }
        Err(error) => {
            return Err(LoadPacketError::Io { path, source: error });
        }
    };
    if format!("{:x}", Sha256::digest(&bytes)) != expected_hash {
        return Err(LoadPacketError::Corrupt {
            path: path.display().to_string(),
            detail: "digest mismatch".to_owned(),
        });
    }
    serde_json::from_slice(&bytes).map_err(|error| LoadPacketError::Corrupt {
        path: path.display().to_string(),
        detail: error.to_string(),
    })
}

fn publish_packet_artifact(state_root: &Path, packet_hash: &str, bytes: &[u8]) -> Result<String> {
    anyhow::ensure!(packet_hash.len() >= 2, "source packet hash is too short to address");
    let relative = format!("{PACKET_ARTIFACT_DIR}/{}/{}", &packet_hash[..2], packet_hash);
    let dest = state_root.join(&relative);
    if !dest.exists() || load_packet(state_root, Some(&relative), packet_hash).is_err() {
        boss_engine_utils::atomic_blob::write_blob_atomic(&dest, bytes)?;
    }
    Ok(relative)
}

fn live_packet_paths(conn: &Connection) -> Result<std::collections::HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT packet_path FROM pr_review_guide_source_comparisons
         WHERE packet_path IS NOT NULL AND packet_path != ''",
    )?;
    Ok(stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn delete_unreferenced_packet_artifact(conn: &Connection, artifact_root: &Path, relative: &str) -> Result<()> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pr_review_guide_source_comparisons WHERE packet_path = ?1",
        [relative],
        |row| row.get(0),
    )?;
    if count == 0 {
        let path = artifact_root.join(relative);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to delete unreferenced source packet blob at {}", path.display())
                });
            }
        }
        if let Some(shard) = path.parent()
            && fs::read_dir(shard)
                .ok()
                .is_some_and(|mut entries| entries.next().is_none())
        {
            let _ = fs::remove_dir(shard);
        }
    }
    Ok(())
}

fn delete_orphan_tmp_packet_artifacts(artifact_root: &Path, owner_is_dead: &dyn Fn(i32) -> bool) -> Result<()> {
    let root = artifact_root.join(PACKET_ARTIFACT_DIR);
    let Ok(shards) = fs::read_dir(&root) else {
        return Ok(());
    };
    for shard in shards.flatten() {
        let shard_path = shard.path();
        if !shard_path.is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(&shard_path) else {
            continue;
        };
        for file in files.flatten() {
            let name = file.file_name();
            let name = name.to_string_lossy();
            let pid = name
                .strip_suffix(".tmp")
                .and_then(|stem| stem.rsplit_once('.'))
                .and_then(|(stem, _)| stem.rsplit_once('.'))
                .and_then(|(_, pid)| pid.parse::<i32>().ok());
            if let Some(pid) = pid
                && pid > 0
                && pid != std::process::id() as i32
                && owner_is_dead(pid)
            {
                let _ = fs::remove_file(file.path());
            }
        }
    }
    Ok(())
}

fn unreferenced_packet_blob_paths(artifact_root: &Path, live: &std::collections::HashSet<String>) -> Vec<String> {
    let root = artifact_root.join(PACKET_ARTIFACT_DIR);
    let Ok(shards) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for shard in shards.flatten() {
        let shard_path = shard.path();
        if !shard_path.is_dir() {
            continue;
        }
        let Some(shard_name) = shard.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(files) = fs::read_dir(&shard_path) else {
            continue;
        };
        for file in files.flatten() {
            let Some(name) = file.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.ends_with(".tmp") {
                // Staging files require the separate PID-aware sweep.
                continue;
            }
            // The DB stores packet_path as <directory>/<shard>/<name> with
            // '/' separators, so build that representation from entry names.
            let relative = format!("{PACKET_ARTIFACT_DIR}/{shard_name}/{name}");
            if !live.contains(&relative) {
                candidates.push(relative);
            }
        }
    }
    candidates
}

/// The series root task and head SHA of one comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComparisonRoot {
    pub(crate) root_task_id: String,
    pub(crate) head_sha: String,
    /// The root task is soft-deleted. Dispatch focus treats such a comparison
    /// as unattributable, like a guide comment on the same root; the
    /// coordinator still needs the capture of an execution already bound to
    /// it, so it ignores this flag.
    pub(crate) root_deleted: bool,
}

/// The single comparison-to-root authority, against an open connection.
/// Shared by [`WorkDb::get_pr_review_guide_comparison_by_id`] and dispatch
/// focus scope resolution so a comparison is attributed to the same root
/// task everywhere.
pub(crate) fn comparison_root_and_head_on(conn: &Connection, comparison_id: &str) -> Result<Option<ComparisonRoot>> {
    conn.query_row(
        "SELECT s.root_task_id, c.head_sha, COALESCE(t.deleted_at IS NOT NULL, 0)
         FROM pr_review_guide_source_comparisons c
         JOIN pr_review_guide_source_series s ON s.id = c.series_id
         LEFT JOIN tasks t ON t.id = s.root_task_id
         WHERE c.id = ?1",
        [comparison_id],
        |row| {
            Ok(ComparisonRoot {
                root_task_id: row.get(0)?,
                head_sha: row.get(1)?,
                root_deleted: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod artifact_tests;

#[cfg(test)]
#[path = "review_guide_sources_tests.rs"]
mod upstream_tests;
