use super::*;

/// Migration id for [`migrate_run_context_shape`].
pub(super) const RUN_CONTEXT_SHAPE_MIGRATION_ID: &str = "20261127_2052_run_context_shape";

/// Migration id for [`migrate_run_tool_classes`].
pub(super) const RUN_TOOL_CLASSES_MIGRATION_ID: &str = "20261128_2019_run_tool_classes";

/// Migration id for [`migrate_run_readable_text_arrived`].
pub(super) const RUN_READABLE_TEXT_ARRIVED_MIGRATION_ID: &str = "20261226_1232_run_readable_text_arrived";

/// Adds the nullable per-run context-shape columns. NULL means the driver's
/// transcript did not expose the figure, so existing rows stay NULL: nothing
/// is backfilled, and an old run is never presented as having zero compactions.
pub(super) fn migrate_run_context_shape(conn: &Connection) -> Result<()> {
    for column in [
        "first_call_context_tokens",
        "first_call_cache_write_tokens",
        "peak_context_tokens",
        "compactions",
    ] {
        if !crate::schema_init::table_has_column(conn, "work_runs", column)? {
            conn.execute_batch(&format!("ALTER TABLE work_runs ADD COLUMN {column} INTEGER"))?;
        }
    }
    Ok(())
}

/// Adds the nullable `work_runs.tool_calls_json` column storing per-run
/// tool-call class counts, first-written result byte lengths, and poll timing
/// sums. Existing rows stay NULL (never backfilled or coalesced to zero).
pub(super) fn migrate_run_tool_classes(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "work_runs", "tool_calls_json")? {
        conn.execute_batch("ALTER TABLE work_runs ADD COLUMN tool_calls_json TEXT")?;
    }
    Ok(())
}

/// Adds the nullable `work_runs.readable_text_arrived` column (`0` when a run's
/// primary transcript or ACP journal contained assistant activity with only
/// blank messages and tool calls, `1` when non-whitespace assistant message
/// text arrived, `NULL` when unmeasured or pre-migration).
pub(super) fn migrate_run_readable_text_arrived(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "work_runs", "readable_text_arrived")? {
        conn.execute_batch("ALTER TABLE work_runs ADD COLUMN readable_text_arrived INTEGER")?;
    }
    Ok(())
}

/// Maximum age of local PID records used to prevent duplicate dispatch.
/// Older records may refer to recycled process IDs.
pub const REDISPATCH_PID_TRUST_SECS: i64 = 3600;

/// Shared column list for the tmux run handle queries below. Joined against
/// `work_executions` so the adoptability predicate can filter on execution
/// status.
const TMUX_RUN_SELECT: &str = "SELECT r.id, r.execution_id, r.agent_id, r.transcript_path,
                    r.tmux_server_label, r.tmux_session_name, r.tmux_spawn_token,
                    r.tmux_spawn_state, r.tmux_pane_pid
             FROM work_runs r
             JOIN work_executions e ON e.id = r.execution_id";

/// Shared adoptability predicate: a local run with durable tmux identity
/// recorded, backing a non-terminal execution. Liveness belongs to the
/// execution, not the short-lived dispatch run row: successful tmux spawns
/// complete their `work_runs` row while their worker remains alive. Kept as a
/// single constant so a new [`super::ExecutionStatus`] terminal variant only
/// needs updating in one place.
const TMUX_RUN_ADOPTABLE_PREDICATE: &str = "r.host_id = 'local'
               AND r.tmux_spawn_token IS NOT NULL
               AND r.tmux_server_label IS NOT NULL
               AND r.tmux_session_name IS NOT NULL
               AND r.tmux_spawn_state IS NOT NULL
               AND e.status NOT IN
                   ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')";

fn map_tmux_run_handle(row: &Row) -> rusqlite::Result<TmuxRunHandle> {
    Ok(TmuxRunHandle {
        run_id: row.get(0)?,
        execution_id: row.get(1)?,
        agent_id: row.get(2)?,
        transcript_path: row.get(3)?,
        tmux_server_label: row.get(4)?,
        tmux_session_name: row.get(5)?,
        tmux_spawn_token: row.get(6)?,
        tmux_spawn_state: row.get(7)?,
        tmux_pane_pid: row.get(8)?,
    })
}

/// Result of [`WorkDb::backfill_durable_transcript_paths`]: how many rows
/// were rewritten onto the durable store, and how many were left alone
/// because the reconstructed durable path does not exist on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackfillDurableTranscriptPathsOutcome {
    pub updated: u64,
    pub skipped: u64,
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn create_run(&self, input: CreateRunInput) -> Result<WorkRun> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_execution_exists(&tx, &input.execution_id)?;

        let id = next_id("run");
        let now = now_string();
        let status = input.status.unwrap_or_else(|| "starting".to_owned());
        let error_text = normalize_optional_text(input.error_text);
        let result_summary = normalize_optional_text(input.result_summary);
        let transcript_path = normalize_optional_text(input.transcript_path);
        let artifacts_path = normalize_optional_text(input.artifacts_path);
        // This API records a new run now; callers importing an older run can
        // supply its actual timestamps. Do not leave live-created runs undated.
        let started_at = normalize_optional_text(input.started_at).or_else(|| Some(now.clone()));
        let finished_at = normalize_optional_text(input.finished_at).or_else(|| {
            matches!(
                status.as_str(),
                "completed" | "succeeded" | "failed" | "cancelled" | "abandoned" | "orphaned" | "timed_out" | "error"
            )
            .then(|| now.clone())
        });

        tx.execute(
            "INSERT INTO work_runs (
                id, execution_id, agent_id, status, error_text, result_summary, transcript_path,
                artifacts_path, created_at, started_at, finished_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                id,
                input.execution_id,
                input.agent_id,
                status,
                error_text,
                result_summary,
                transcript_path,
                artifacts_path,
                now,
                started_at,
                finished_at,
            ],
        )?;

        let run = query_run(&tx, &id)?.with_context(|| format!("missing run after insert: {id}"))?;
        tx.commit()?;
        Ok(run)
    }

    /// Every `work_runs` row for `execution_id`. The query does not
    /// filter on parent-execution status or `work_runs.model` — a completed
    /// run under a still-`running` execution, or a row whose `model` is
    /// NULL, is still returned. Callers that want a subset must filter
    /// after the fact.
    pub fn list_runs(&self, execution_id: &str) -> Result<Vec<WorkRun>> {
        let conn = self.connect()?;
        ensure_execution_exists(&conn, execution_id)?;

        let mut stmt = conn.prepare(
            "SELECT id, execution_id, agent_id, status, error_text, result_summary, transcript_path,
                    artifacts_path, created_at, started_at, finished_at, persona
             FROM work_runs
             WHERE execution_id = ?1
             ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([execution_id], map_run)?;
        collect_rows(rows)
    }

    pub fn get_run(&self, id: &str) -> Result<WorkRun> {
        let conn = self.connect()?;
        query_run(&conn, id).require("run", id)
    }

    /// Persist the verbatim `transcript_path` we learned from a hook
    /// event payload.
    ///
    /// **Namespace warning.** The dispatcher's `_boss_run_id` carries
    /// the `work_executions.id` (`exec_*`), not a `work_runs.id`
    /// (`run_*`) — `runner.rs::run_execution` plumbs `execution.id`
    /// through to `BOSS_RUN_ID` for the worker shim, and the engine's
    /// `WorkerRegistry` keys its slot map on the same identifier. The
    /// pre-2026-05-12 version of this function joined `WHERE id = ?1`
    /// on `work_runs.id`, which never matched — every hook quietly
    /// returned "0 rows updated" and the `transcript_path` column
    /// stayed NULL forever. PR #366 and PR #372 both shipped trying
    /// to fix the symptom without spotting the cross-namespace join.
    /// This implementation resolves a target `work_runs` row for the
    /// execution and writes against its `id`, so the caller can keep
    /// handing us an execution id without worrying about the
    /// run/execution split.
    ///
    /// **Target selection.** An execution can have multiple `work_runs`
    /// rows: pre-start failure bookkeeping (`record_pre_start_failure` /
    /// `fail_execution_start`) inserts `status='failed'` rows that never
    /// host a worker, then a later `start_execution_run` inserts the
    /// real agent-session row. Pure `(created_at DESC, id DESC)` always
    /// picks the most recent insert, which is correct while that row is
    /// the live agent session — but after a re-queue / re-dispatch the
    /// newest row can be a pre-start failure sibling that will never
    /// receive hooks, while the real session row (still the one the
    /// worker's BOSS_RUN_ID belongs to) sits one row back with
    /// `transcript_path` still NULL. Hooks arriving for that execution
    /// then either stamp the path onto the bookkeeping row or, once
    /// that row is terminal-failed and a newer session starts, leave
    /// the prior session row unfilled forever.
    ///
    /// Order of preference (see [`resolve_run_id_for_execution_hooks`]):
    /// 1. unfinished rows (`finished_at IS NULL`) — the live session;
    /// 2. non-`failed` rows — pane-spawn parks the dispatch/spawn run as
    ///    `completed` within ~1s while the worker keeps running;
    /// 3. rows with a non-NULL `transcript_path` — so a failed agent session
    ///    beats a newer path-less permanent pre-start bookkeeping sibling;
    /// 4. newest by `(created_at DESC, id DESC)` as a last resort.
    ///
    /// Idempotent for the first writer per run (the
    /// `WHERE transcript_path IS NULL` clause keeps every subsequent
    /// hook event from rewriting the same value, and also keeps a
    /// later SessionStart/resume from clobbering the path the
    /// summarizer's tail watcher has already opened).
    ///
    /// Returns:
    /// - `Updated` — the row's `transcript_path` was just written.
    /// - `AlreadySet` — the selected run for this execution already
    ///   has a non-NULL `transcript_path`; legitimate steady-state
    ///   no-op.
    /// - `RowMissing` — no `work_runs` row exists yet for this
    ///   execution. Split out from `AlreadySet` because that
    ///   conflation is precisely what hid the wrong-namespace bug:
    ///   on the wire, "0 rows updated" looked identical between
    ///   "run already populated" and "the join never matched in the
    ///   first place".
    pub fn set_run_transcript_path_if_unset(
        &self,
        execution_id: &str,
        transcript_path: &str,
    ) -> Result<SetRunTranscriptPathOutcome> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(SetRunTranscriptPathOutcome::RowMissing);
        };
        let mut stmt = conn.prepare_cached(
            "UPDATE work_runs
             SET transcript_path = ?2
             WHERE id = ?1 AND transcript_path IS NULL",
        )?;
        let updated = stmt.execute(params![run_id, transcript_path])?;
        if updated > 0 {
            Ok(SetRunTranscriptPathOutcome::Updated)
        } else {
            Ok(SetRunTranscriptPathOutcome::AlreadySet)
        }
    }

    /// Point the run at `transcript_path`, replacing a path already stored.
    /// Used when a newer transcript generation of a spoke run attaches; the
    /// first-writer-wins setter would leave readers on the closed file.
    pub fn set_run_transcript_path(
        &self,
        execution_id: &str,
        transcript_path: &str,
    ) -> Result<SetRunTranscriptPathOutcome> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(SetRunTranscriptPathOutcome::RowMissing);
        };
        let mut stmt = conn.prepare_cached("UPDATE work_runs SET transcript_path = ?2 WHERE id = ?1")?;
        let updated = stmt.execute(params![run_id, transcript_path])?;
        if updated > 0 {
            Ok(SetRunTranscriptPathOutcome::Updated)
        } else {
            Ok(SetRunTranscriptPathOutcome::RowMissing)
        }
    }

    /// Best-effort rewrite of `work_runs.transcript_path` values that still
    /// point into a per-run Grok or Codex home (`boss-grok-homes` /
    /// `boss-codex-homes`). Those homes are reclaimed; the
    /// transcript bytes live under the durable store when one was
    /// provisioned. Returns the number of rows updated.
    ///
    /// Idempotent: a second pass is a no-op. Does not invent a path when the
    /// stamped location cannot be rewritten — those rows stay as they are so
    /// a missing transcript remains visible. Also skips (and warns on) a
    /// reconstructed durable path that does not actually exist on disk
    /// (e.g. the durable sessions dir was never provisioned for that run):
    /// writing that path would replace a dead-but-still-diagnosable pointer
    /// with a dead one that no longer matches this backfill's query, making
    /// the missing transcript permanently invisible.
    pub fn backfill_durable_transcript_paths(&self) -> Result<BackfillDurableTranscriptPathsOutcome> {
        // Only select layouts that were once recorded un-rewritten. Agy paths
        // are rewritten onto the durable store when first recorded, so a row
        // that still points into an agy home belongs to a legacy home (a real
        // `brain/`), which agy retention protects; rewriting it would only
        // produce a path that does not exist.
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, transcript_path FROM work_runs
             WHERE transcript_path IS NOT NULL
               AND (instr(transcript_path, '/boss-grok-homes/') > 0
                 OR instr(transcript_path, '/boss-codex-homes/') > 0)",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        let mut updated = 0u64;
        let mut skipped = 0u64;
        for (id, path) in rows {
            let rewritten = boss_engine_driver::transcript_store::persistable_transcript_path(Path::new(&path));
            let new_path = rewritten.to_string_lossy();
            if new_path == path {
                continue;
            }
            if !rewritten.exists() {
                skipped += 1;
                tracing::warn!(
                    run_id = %id,
                    old = %path,
                    candidate = %new_path,
                    "backfill found a reconstructed durable transcript path that does not exist on disk; \
                     leaving the stamped value in place so the missing transcript stays visible"
                );
                continue;
            }
            let n = conn.execute(
                "UPDATE work_runs SET transcript_path = ?2 WHERE id = ?1 AND transcript_path = ?3",
                params![id, new_path.as_ref(), path],
            )?;
            updated += n as u64;
        }
        Ok(BackfillDurableTranscriptPathsOutcome { updated, skipped })
    }

    /// [`Self::backfill_durable_transcript_paths`] with the log line the
    /// home-retention sweeps emit. Failures are warned, never fatal: reclaim
    /// must still run.
    pub fn apply_durable_transcript_path_backfill(&self) {
        match self.backfill_durable_transcript_paths() {
            Ok(BackfillDurableTranscriptPathsOutcome { updated: 0, skipped: 0 }) => {}
            Ok(BackfillDurableTranscriptPathsOutcome { updated, skipped }) => tracing::info!(
                updated,
                skipped,
                "rewrote work_runs.transcript_path values onto the durable transcript store"
            ),
            Err(err) => tracing::warn!(
                error = %format!("{err:#}"),
                "failed to rewrite ephemeral work_runs.transcript_path values; \
                 grok/codex/agy diagnosis may still see dead pointers"
            ),
        }
    }

    /// Persist the cumulative raw-usage snapshot for the latest run of an
    /// execution.
    ///
    /// The dispatcher derives this snapshot by incrementally tailing the
    /// transcript on every hook. Values are assignments, not SQL increments:
    /// retrying a hook or rebuilding the in-memory tail after an engine
    /// restart is therefore idempotent. Incremental snapshots use `COALESCE`
    /// so a transcript that has not yet emitted (for example) a turn-duration
    /// record cannot erase a value captured by an earlier hook. A snapshot
    /// rebuilt after transcript replacement assigns every field verbatim,
    /// including NULL, so values removed from the new generation cannot
    /// survive. The one exception is `model`: it is set to the mixed sentinel
    /// when the snapshot is `model_mixed` so mixed-model runs are never priced
    /// at one rate. Otherwise a full replacement stores the transcript-observed
    /// name, or `NULL` when none was observed (including when the snapshot
    /// carried Claude Code's `<synthetic>` placeholder); readers then fall back
    /// to the execution's launch model and flag `model_from_launch_tuple`, so an
    /// inferred model stays distinguishable from an observed one. Incremental
    /// snapshots still coalesce an observed name onto the stored value. Cache-write TTL splits
    /// additionally carry an observed/known signal because NULL also means
    /// "usage observed but the provider omitted its TTL breakdown". The
    /// context-shape columns (first-call context and cache write, peak
    /// context, compactions) are assigned verbatim whenever the snapshot
    /// observed any of them, because NULL there means "not exposed" and a
    /// figure may revert to NULL; they are never coalesced.
    pub fn set_run_cost_snapshot(
        &self,
        execution_id: &str,
        snapshot: boss_engine_storage_values::RunCostSnapshot,
    ) -> Result<bool> {
        // One Immediate transaction: the run snapshot and the Bedrock monthly
        // ledger commit together or not at all, and concurrent writers cannot
        // interleave between the previous-snapshot read and the ledger write.
        let mut conn = self.connect()?;
        let conn = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run_id = resolve_run_id_for_execution_hooks(&conn, execution_id)?;
        let before = crate::usage_generation::run_usage_fingerprint(&conn, execution_id, run_id.as_deref())?;
        let is_bedrock = match run_id.as_deref() {
            Some(id) => crate::bedrock_budget::is_bedrock_run(&conn, id)?,
            None => false,
        };
        let prev_bedrock = match (is_bedrock, run_id.as_deref()) {
            (true, Some(id)) => crate::bedrock_budget::read_run_snapshot(&conn, id)?,
            _ => None,
        };
        // Attempts retain usage even if they fail, are cancelled, or have no
        // work-run row yet. The execution binding keeps retries independent.
        let attempt_updated = {
            let mut stmt = conn.prepare_cached(
                "UPDATE pr_review_guide_attempts
                 SET provider_usage_json = CASE WHEN ?3 THEN ?2 ELSE COALESCE(?2, provider_usage_json) END
                 WHERE execution_id = ?1",
            )?;
            stmt.execute(params![
                execution_id,
                snapshot.provider_usage_json,
                snapshot.full_replacement
            ])?
        };
        // Same target selection as `set_run_transcript_path_if_unset`: cost
        // and path ride the same hook seam, so they must land on the same
        // run row (the agent-session run, not a pre-start failure sibling).
        let Some(run_id) = run_id else {
            let changed = before != crate::usage_generation::run_usage_fingerprint(&conn, execution_id, None)?;
            conn.commit()?;
            if changed {
                self.note_usage_changed();
            }
            return Ok(attempt_updated > 0);
        };
        // The context-shape columns are cumulative facts about the whole
        // transcript, not increments, and a figure can legitimately become
        // unknown (a later response with an unreadable count makes the peak
        // unknowable). So they are assigned verbatim whenever the snapshot
        // observed any of them, which lets NULL replace a stale lower bound,
        // and left alone otherwise, so a snapshot that carries only a usage
        // reason or turn duration cannot erase them.
        let assign_context_shape = snapshot.full_replacement
            || snapshot.first_call_context_tokens.is_some()
            || snapshot.first_call_cache_write_tokens.is_some()
            || snapshot.peak_context_tokens.is_some()
            || snapshot.compactions.is_some();
        let assign_tool_calls = snapshot.full_replacement || snapshot.tool_calls_json.is_some();
        let assign_readable_text = snapshot.full_replacement || snapshot.readable_text_arrived.is_some();
        let readable_text_arrived = snapshot.readable_text_arrived.map(i64::from);
        let mut stmt = conn.prepare_cached(
            "UPDATE work_runs
             SET usage_unavailable = CASE
                     WHEN ?12 = 1 AND ?4 IS NULL THEN COALESCE(?13, ?23)
                     WHEN ?4 IS NOT NULL THEN ?13
                     WHEN ?13 IS NOT NULL AND input_tokens IS NULL THEN ?13
                     ELSE usage_unavailable
                 END,
                 model = CASE
                     WHEN ?14 = 1 THEN ?15
                     WHEN ?12 = 1 THEN NULLIF(?2, '<synthetic>')
                     ELSE COALESCE(NULLIF(?2, '<synthetic>'), NULLIF(model, '<synthetic>'))
                 END,
                 output_tokens = CASE WHEN ?12 = 1 THEN ?3 ELSE COALESCE(?3, output_tokens) END,
                 input_tokens = CASE WHEN ?12 = 1 THEN ?4 ELSE COALESCE(?4, input_tokens) END,
                 cache_creation_tokens = CASE
                     WHEN ?12 = 1 THEN ?5
                     ELSE COALESCE(?5, cache_creation_tokens)
                 END,
                 cache_read_tokens = CASE
                     WHEN ?12 = 1 THEN ?6
                     ELSE COALESCE(?6, cache_read_tokens)
                 END,
                 cache_creation_5m_tokens = CASE
                     WHEN ?12 = 1 THEN ?7
                     WHEN ?9 IS NULL THEN cache_creation_5m_tokens
                     WHEN ?9 = 0 THEN NULL
                     ELSE ?7
                 END,
                 cache_creation_1h_tokens = CASE
                     WHEN ?12 = 1 THEN ?8
                     WHEN ?9 IS NULL THEN cache_creation_1h_tokens
                     WHEN ?9 = 0 THEN NULL
                     ELSE ?8
                 END,
                 rounds = CASE WHEN ?12 = 1 THEN ?10 ELSE COALESCE(?10, rounds) END,
                 agent_active_ms = CASE
                     WHEN ?12 = 1 THEN ?11
                     ELSE COALESCE(?11, agent_active_ms)
                 END,
                 first_call_context_tokens = CASE WHEN ?20 = 1 THEN ?16 ELSE first_call_context_tokens END,
                 first_call_cache_write_tokens = CASE WHEN ?20 = 1 THEN ?17 ELSE first_call_cache_write_tokens END,
                 peak_context_tokens = CASE WHEN ?20 = 1 THEN ?18 ELSE peak_context_tokens END,
                 compactions = CASE WHEN ?20 = 1 THEN ?19 ELSE compactions END,
                 tool_calls_json = CASE WHEN ?22 = 1 THEN ?21 ELSE tool_calls_json END,
                 readable_text_arrived = CASE WHEN ?26 = 1 THEN ?25 ELSE readable_text_arrived END,
                 usage_updated_at = ?24
             WHERE id = ?1",
        )?;
        let usage_updated_at = boss_engine_utils::epoch_time::now_epoch_secs();
        let updated = stmt.execute(params![
            run_id,
            snapshot.model,
            snapshot.output_tokens,
            snapshot.input_tokens,
            snapshot.cache_creation_tokens,
            snapshot.cache_read_tokens,
            snapshot.cache_creation_5m_tokens,
            snapshot.cache_creation_1h_tokens,
            snapshot.cache_creation_ttl_split_known,
            snapshot.rounds,
            snapshot.agent_active_ms,
            snapshot.full_replacement,
            snapshot.usage_unavailable,
            snapshot.model_mixed,
            boss_protocol::MIXED_MODEL_SENTINEL,
            snapshot.first_call_context_tokens,
            snapshot.first_call_cache_write_tokens,
            snapshot.peak_context_tokens,
            snapshot.compactions,
            assign_context_shape,
            snapshot.tool_calls_json,
            assign_tool_calls,
            boss_protocol::DEFAULT_NO_TOKEN_USAGE_REASON,
            usage_updated_at,
            readable_text_arrived,
            assign_readable_text,
        ])?;
        if is_bedrock && let Some(next_bedrock) = crate::bedrock_budget::read_run_snapshot(&conn, &run_id)? {
            crate::bedrock_budget::record_snapshot_delta(
                &conn,
                prev_bedrock.as_ref(),
                &next_bedrock,
                usage_updated_at,
            )?;
        }
        let changed = before != crate::usage_generation::run_usage_fingerprint(&conn, execution_id, Some(&run_id))?;
        drop(stmt);
        conn.commit()?;
        if changed {
            self.note_usage_changed();
        }
        Ok(updated > 0 || attempt_updated > 0)
    }

    /// Whether the execution's agent-session run recorded any non-whitespace
    /// assistant message text in its primary transcript or ACP journal.
    /// Returns `Ok(None)` when the execution has no run row or the run has no
    /// primary-transcript assistant observation yet.
    pub fn run_readable_text_arrived(&self, execution_id: &str) -> Result<Option<bool>> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(None);
        };
        let mut stmt = conn.prepare_cached("SELECT readable_text_arrived FROM work_runs WHERE id = ?1")?;
        let stored: Option<i64> = stmt.query_row(params![run_id], |row| row.get(0)).optional()?.flatten();
        Ok(stored.map(|value| value != 0))
    }

    /// Read-side companion to [`set_run_transcript_path_if_unset`].
    ///
    /// **Namespace warning — same trap as the write side.** Every
    /// caller in the engine that previously did
    /// `work_db.get_run(run_id).transcript_path` was actually handing
    /// in an `exec_*` (`work_executions.id`) and joining it against
    /// `work_runs.id`, so the lookup never matched and the path
    /// stayed NULL on the wire. The write-side path was fixed in PR
    /// #384; the read side kept the same shape, which is why
    /// `bossctl live-status debug --json` reported `transcript_path:
    /// null` for live slots even when the underlying `work_runs` row
    /// had the column populated. This helper closes that gap by
    /// keying on `execution_id` and resolving the target `work_runs`
    /// row the same way the write side does (see
    /// [`Self::set_run_transcript_path_if_unset`]).
    ///
    /// Returns `Ok(None)` when either the execution has no
    /// `work_runs` row yet, or the selected row's `transcript_path`
    /// column is still NULL — both are legitimate steady states
    /// while a worker is still booting. Returns `Err` only on a real
    /// SQL failure; callers should log-and-default rather than abort.
    pub fn transcript_path_for_execution(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(None);
        };
        let mut stmt = conn.prepare_cached("SELECT transcript_path FROM work_runs WHERE id = ?1")?;
        let path: Option<String> = stmt.query_row(params![run_id], |row| row.get(0)).optional()?.flatten();
        Ok(path)
    }

    /// Look up transcript metadata for one specific `work_runs` row belonging
    /// to `execution_id`: `(transcript_path, finished_at)`.
    pub fn run_transcript_info(
        &self,
        execution_id: &str,
        run_id: &str,
    ) -> Result<Option<(Option<String>, Option<String>)>> {
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare_cached("SELECT transcript_path, finished_at FROM work_runs WHERE id = ?1 AND execution_id = ?2")?;
        stmt.query_row(params![run_id, execution_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .map_err(Into::into)
    }

    /// Atomically claim the one current provider session id for an execution.
    ///
    /// Returns `true` when the selected agent-session run already held
    /// `session_id` (resume) and `false` when this call installed a new
    /// identity (startup). The value lives in engine-owned SQLite, not the
    /// agent-writable provider home, and is bounded to one string on the
    /// agent-session run row (same target selection as hook-driven path/cost
    /// writes — see [`resolve_run_id_for_execution_hooks`]).
    pub fn claim_run_progress_session_identity(&self, execution_id: &str, session_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&tx, execution_id)? else {
            bail!("no work_runs row for execution {execution_id}");
        };
        let prior: Option<String> = tx
            .query_row(
                "SELECT progress_session_id FROM work_runs WHERE id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let resumed = prior.as_deref() == Some(session_id);
        if !resumed {
            tx.execute(
                "UPDATE work_runs SET progress_session_id = ?2 WHERE id = ?1",
                params![run_id, session_id],
            )?;
        }
        tx.commit()?;
        Ok(resumed)
    }

    /// Install the first provider identity without replacing a concurrent claim.
    pub fn claim_run_progress_session_identity_if_absent(
        &self,
        execution_id: &str,
        session_id: &str,
    ) -> Result<(String, bool)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&tx, execution_id)? else {
            bail!("no work_runs row for execution {execution_id}");
        };
        let installed = tx.execute(
            "UPDATE work_runs SET progress_session_id = ?2 WHERE id = ?1 AND progress_session_id IS NULL",
            params![run_id, session_id],
        )?;
        let stored: String = tx.query_row(
            "SELECT progress_session_id FROM work_runs WHERE id = ?1",
            params![run_id],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok((stored, installed == 0))
    }

    /// Read the currently claimed provider session id for an execution.
    ///
    /// `Ok(None)` means this run never recorded one — a legitimate answer
    /// for a run that has not yet emitted a SessionStart, and a distinct
    /// one from a read failure, which surfaces as `Err`. Targets the same
    /// agent-session row as [`Self::claim_run_progress_session_identity`].
    pub fn get_run_progress_session_identity(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                "SELECT progress_session_id FROM work_runs WHERE id = ?1",
                params![run_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Persist the run's file-progress ingress resume point.
    ///
    /// Targets the same agent-session row as
    /// [`Self::claim_run_progress_session_identity`], so the resume point and
    /// the session identity can never end up describing different runs.
    /// Errors when the execution has no run row: a checkpoint nobody can read
    /// back is indistinguishable from no ingress at all, and the caller has to
    /// know which of those it is.
    pub fn set_run_progress_ingress_checkpoint(&self, execution_id: &str, checkpoint_json: &str) -> Result<()> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            bail!("no work_runs row for execution {execution_id}");
        };
        conn.execute(
            "UPDATE work_runs SET progress_ingress_checkpoint = ?2 WHERE id = ?1",
            params![run_id, checkpoint_json],
        )?;
        Ok(())
    }

    /// Resolve the `work_runs` row an execution's agent-session state lives
    /// on, for a caller that is about to write to it repeatedly.
    ///
    /// Same row [`Self::set_run_progress_ingress_checkpoint`] picks, exposed
    /// separately so the file-progress ingress — which writes after every
    /// dispatched event — resolves it once at attach time instead of on each
    /// write. The derivation is an ordered scan over `work_runs` under the
    /// shared connection lock, and its answer is fixed for the life of a run.
    pub fn resolve_run_row_for_execution(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        resolve_run_id_for_execution_hooks(&conn, execution_id)
    }

    /// [`Self::set_run_progress_ingress_checkpoint`] against an already
    /// resolved [`Self::resolve_run_row_for_execution`] row: one keyed UPDATE,
    /// one acquisition of the shared connection.
    ///
    /// Errors when the row has gone (an execution whose run rows were pruned
    /// mid-flight), for the same reason the run-id keyed form does: a resume
    /// point that silently went nowhere reads back exactly like a run that
    /// never had an ingress.
    pub fn set_run_progress_ingress_checkpoint_by_row(&self, run_row_id: &str, checkpoint_json: &str) -> Result<()> {
        let conn = self.connect()?;
        let updated = conn.execute(
            "UPDATE work_runs SET progress_ingress_checkpoint = ?2 WHERE id = ?1",
            params![run_row_id, checkpoint_json],
        )?;
        if updated == 0 {
            bail!("no work_runs row {run_row_id}");
        }
        Ok(())
    }

    /// Read back the run's file-progress ingress resume point.
    ///
    /// `Ok(None)` means "this run never recorded one" — a legitimate answer
    /// for a run dispatched by an engine that predates the column, and a
    /// distinct one from a read failure, which surfaces as `Err`.
    pub fn get_run_progress_ingress_checkpoint(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                "SELECT progress_ingress_checkpoint FROM work_runs WHERE id = ?1",
                params![run_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Drop the ingress resume point during normal execution teardown.
    /// Returns `false` when no run row exists.
    pub fn clear_run_progress_ingress_checkpoint(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(false);
        };
        let updated = conn.execute(
            "UPDATE work_runs SET progress_ingress_checkpoint = NULL WHERE id = ?1",
            params![run_id],
        )?;
        Ok(updated > 0)
    }

    /// Clear the engine-owned provider session identity during normal
    /// execution teardown. Returns `false` when no run row exists.
    ///
    /// Targets the same agent-session row as
    /// [`Self::claim_run_progress_session_identity`] so a newer pre-start
    /// failure bookkeeping sibling cannot capture the clear.
    pub fn clear_run_progress_session_identity(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(false);
        };
        let updated = conn.execute(
            "UPDATE work_runs SET progress_session_id = NULL WHERE id = ?1",
            params![run_id],
        )?;
        Ok(updated > 0)
    }

    /// `true` when at least one `work_runs` row exists for `execution_id`,
    /// regardless of its `transcript_path` or `status`.
    ///
    /// Used by the `TailRunTranscript` handler to distinguish between
    /// "execution was abandoned before dispatch (no work_runs row)" and
    /// "worker ran but transcript_path was not recorded (row exists, column
    /// is NULL)". The two cases warrant different diagnostic messages.
    pub fn has_run_row_for_execution(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM work_runs WHERE execution_id = ?1",
            params![execution_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Host id of the agent-session `work_runs` row for `execution_id`,
    /// or `None` when the execution has no run yet.
    ///
    /// The distributed-execution dispatch path stamps `host_id` on the
    /// run at start (`'local'` for local runs, the scheduler-selected
    /// id for remote ones). The transcript-tail RPC reads this to decide
    /// whether the recorded `transcript_path` lives on the local
    /// filesystem (`host_id = 'local'`) or must be pulled over SSH, and
    /// the live-status dispatcher reads it to decide whether a slotless
    /// run is a remote worker that warrants a virtual slot.
    ///
    /// Resolves the target run with the same preference order as
    /// [`Self::transcript_path_for_execution`] /
    /// [`resolve_run_id_for_execution_hooks`] so host and path stay
    /// paired when a newer pre-start failure bookkeeping sibling exists.
    pub fn latest_run_host_for_execution(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(None);
        };
        let host: Option<String> = conn
            .query_row("SELECT host_id FROM work_runs WHERE id = ?1", params![run_id], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(host)
    }

    /// Worker id (`work_runs.agent_id`, e.g. `worker-3`, `review-1`,
    /// `auto-worker-2`) of the agent-session `work_runs` row for
    /// `execution_id`, or `None` when the execution has no run yet.
    ///
    /// This is the *spawned worker's* id, not the reviewed/automated row's
    /// own `driver` column — `boss_engine::driver_transcript::driver_for_execution`
    /// uses it to detect a pool-dispatched run (review-pool workers always
    /// run [`boss_engine_storage_values::pool_policy::pool_dispatch_policy_for_worker_id`]'s
    /// fixed driver, overriding whatever `tasks.driver` the row carries,
    /// exactly as `SpawnResolutionInput::pool_policy_driver` does at
    /// spawn time). Automation-pool slots have no such pin.
    ///
    /// Resolves the target run with the same preference order as
    /// [`Self::transcript_path_for_execution`] /
    /// [`resolve_run_id_for_execution_hooks`] so the worker id and the
    /// transcript it produced stay paired.
    pub fn latest_run_agent_id_for_execution(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        latest_run_agent_id_for_execution_in(&conn, execution_id)
    }

    /// Newest local `work_runs` row whose `agent_id` is `agent_id`, or
    /// `None` when no such row exists. Inverse of
    /// [`Self::latest_local_agent_id_for_execution`] for occupancy lookups
    /// keyed by pool slot (`worker-N` / `auto-worker-N` / `review-N`).
    ///
    /// Remote rows are excluded: a remote `agent_id` is never authoritative
    /// for a local pane slot. When the same slot has been reused, the newest
    /// local row is the current occupant.
    pub fn latest_local_execution_id_for_agent_id(&self, agent_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT execution_id FROM work_runs
             WHERE host_id = 'local' AND agent_id = ?1
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
        )?;
        stmt.query_row(params![agent_id], |row| row.get(0))
            .optional()
            .map_err(Into::into)
    }

    /// `agent_id` of the newest local `work_runs` row for `execution_id`,
    /// ordered by `created_at DESC, id DESC` — the same row
    /// [`Self::latest_local_pane_pid_snapshot_for_execution`] reads.
    ///
    /// Occupancy's "is the newest run still on this slot?" check must use
    /// this, not [`Self::latest_run_agent_id_for_execution`]: that helper
    /// goes through [`resolve_run_id_for_execution_hooks`], which ranks
    /// unfinished / non-failed / `transcript_path IS NOT NULL` above
    /// recency, and can return an older worker id while the pid probe
    /// follows the newer row.
    pub fn latest_local_agent_id_for_execution(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT agent_id FROM work_runs
             WHERE id = (
                 SELECT id FROM work_runs
                 WHERE execution_id = ?1
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1
             ) AND host_id = 'local'",
            params![execution_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Persist the remote worker pid onto the agent-session `work_runs` row
    /// for `execution_id`. The SSH spawn path captures the pid from the
    /// wrapper handshake (`parse_remote_pid`) and stamps it here so the
    /// design's "Storage Additions" `work_runs.remote_pid` — the
    /// addressing key for control-channel signal delivery — is durable.
    ///
    /// Mirrors [`Self::set_run_transcript_path_if_unset`]'s namespace and
    /// target selection: `execution_id` is the `exec_*` id the spawn path
    /// holds, resolved to the agent-session `work_runs.id` via
    /// [`resolve_run_id_for_execution_hooks`]. Returns `true` when a row
    /// was updated, `false` when no run exists yet (benign — the caller
    /// logs and moves on; the pid is informational, not a spawn
    /// precondition).
    pub fn set_run_remote_pid_for_execution(&self, execution_id: &str, remote_pid: i64) -> Result<bool> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(false);
        };
        let updated = conn.execute(
            "UPDATE work_runs SET remote_pid = ?2 WHERE id = ?1",
            params![run_id, remote_pid],
        )?;
        Ok(updated > 0)
    }

    /// Persist the real OS shell pid of a *local* worker pane onto the
    /// agent-session `work_runs` row for `execution_id`, so the pid is
    /// durable across an engine restart (the in-memory
    /// `boss_engine::live_worker_state::LiveWorkerStateRegistry` is empty on
    /// boot). `boss_engine::dead_pane_sweep` then probes this pid with
    /// `kill(pid, 0)` to detect a pane that died with its host app while the
    /// execution row is still `waiting_human`.
    ///
    /// The tmux-hosted spawn path writes this column directly via
    /// [`Self::persist_tmux_identity_after_observation`] instead of this
    /// method — this setter remains a standalone primitive for tests that
    /// need to seed `shell_pid` without driving the full tmux spawn flow.
    ///
    /// Keyed by `execution_id` (the app's `run_id`), which the `work_runs` row
    /// always exists for by the time the pid arrives (the run row is inserted
    /// synchronously at dispatch, before the pane is spawned). This makes the
    /// write **race-free** with respect to in-memory slot registration — the
    /// concurrent-spawn race that could drop the pid from the live registry
    /// ("no live slot found for run_id") cannot drop it from the DB. Mirrors
    /// [`Self::set_run_remote_pid_for_execution`] (same
    /// [`resolve_run_id_for_execution_hooks`] target). Returns `true` when a
    /// row was updated, `false` when no run exists yet (benign).
    pub fn set_run_shell_pid_for_execution(&self, execution_id: &str, shell_pid: i64) -> Result<bool> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(false);
        };
        let updated = conn.execute(
            "UPDATE work_runs SET shell_pid = ?2 WHERE id = ?1",
            params![run_id, shell_pid],
        )?;
        Ok(updated > 0)
    }

    /// Record the durable intent to create a tmux session for this execution's
    /// current run. The tmux spawn path will call this before it invokes tmux,
    /// making a session whose token is absent from the DB unambiguously leaked.
    ///
    /// Returns `false` when the execution has already reached a terminal
    /// status, so a spawn delayed past the pane-attach deadline cannot stamp
    /// identity onto an orphaned or failed row and then create a session.
    /// A finished run on a still-live execution still accepts the stamp: the
    /// fence is the execution, not `work_runs.finished_at`.
    pub fn record_tmux_spawn_intent_for_execution(
        &self,
        execution_id: &str,
        server_label: &str,
        session_name: &str,
        spawn_token: &str,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(false);
        };
        let updated = conn.execute(
            "UPDATE work_runs
             SET tmux_server_label = ?2,
                 tmux_session_name = ?3,
                 tmux_spawn_token = ?4,
                 tmux_spawn_state = 'intended',
                 tmux_pane_pid = NULL
             WHERE id = ?1
               AND EXISTS (
                   SELECT 1 FROM work_executions e
                   WHERE e.id = work_runs.execution_id
                     AND e.status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
               )",
            params![run_id, server_label, session_name, spawn_token],
        )?;
        Ok(updated > 0)
    }

    /// Persist the live tmux session as durable identity for this execution.
    ///
    /// Adoption used to write only `shell_pid` (via the spawn-token row's
    /// created-state update) and leave `tmux_session_name` / `tmux_spawn_state`
    /// / `tmux_pane_pid` / `host_id` untouched. Probe delivery then failed
    /// for every tmux-hosted worker with `DriverLivenessUnavailable("no
    /// durable tmux identity recorded for run")`, because
    /// [`Self::tmux_run_for_execution`] and [`Self::tmux_identity_for_execution`]
    /// both require those columns. This write is the load-bearing repair:
    /// session name, server label, spawn-state, pane pid, shell pid, and
    /// `host_id = 'local'` land together so the next probe can find the row.
    pub fn persist_tmux_identity_after_observation(
        &self,
        execution_id: &str,
        spawn_token: &str,
        pane_pid: i64,
        session_name: Option<&str>,
        server_label: Option<&str>,
    ) -> Result<bool> {
        if pane_pid <= 0 {
            bail!("refusing to record tmux session {spawn_token} with non-positive pane pid {pane_pid}");
        }
        let conn = self.connect()?;
        let updated = conn.execute(
            "UPDATE work_runs
             SET tmux_spawn_state = 'created',
                 tmux_pane_pid = ?3,
                 shell_pid = ?3,
                 tmux_session_name = COALESCE(?4, tmux_session_name),
                 tmux_server_label = COALESCE(?5, tmux_server_label),
                 host_id = 'local'
             WHERE execution_id = ?1 AND tmux_spawn_token = ?2",
            params![execution_id, spawn_token, pane_pid, session_name, server_label],
        )?;
        Ok(updated > 0)
    }

    /// Stamp `at` (ISO-8601 UTC) as the moment this execution's current run
    /// delivered a turn boundary — the durable "the worker produced a terminal
    /// result" record.
    ///
    /// Last-write-wins on purpose: for a driver that serves several turns from
    /// one process the newest boundary is the interesting one, and for a
    /// one-turn-per-process driver there is only ever one. Targets the same
    /// [`resolve_run_id_for_execution_hooks`] row every other hook-driven write
    /// uses, so the record is scoped to the process currently attached to the
    /// run and a resumed execution starts from NULL again.
    ///
    /// Returns `true` when a row was updated, `false` when no run exists yet
    /// (benign — a boundary cannot precede the run row, which is inserted
    /// synchronously at dispatch).
    pub fn record_run_turn_boundary_for_execution(&self, execution_id: &str, at: &str) -> Result<bool> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(false);
        };
        let updated = conn.execute(
            "UPDATE work_runs SET turn_boundary_at = ?2 WHERE id = ?1",
            params![run_id, at],
        )?;
        Ok(updated > 0)
    }

    /// The turn boundary this execution's current run delivered, if any.
    ///
    /// `None` means no terminal result has ever been observed for the process
    /// currently attached to the run. Keyed on the same row
    /// [`Self::record_run_turn_boundary_for_execution`] writes, so a prior
    /// run's boundary can never vouch for a later process.
    pub fn latest_run_turn_boundary_for_execution(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(None);
        };
        conn.query_row(
            "SELECT turn_boundary_at FROM work_runs WHERE id = ?1",
            params![run_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map(Option::flatten)
        .map_err(Into::into)
    }

    /// The durable shell pid and latest tmux-observed pane pid of the newest
    /// LOCAL `work_runs` row for `execution_id`.
    ///
    /// The pair is the diagnostic seam for the durable liveness reconcilers:
    /// `shell_pid` is the field they act on, while `tmux_pane_pid` records what
    /// the most recent tmux create/adoption observation saw. A mismatch makes
    /// a propagation failure attributable in one trace line. Both values are
    /// `None` when the latest run was remote, no run exists, or neither pid has
    /// been observed.
    pub fn latest_local_pane_pid_snapshot_for_execution(
        &self,
        execution_id: &str,
    ) -> Result<(Option<i64>, Option<i64>)> {
        let conn = self.connect()?;
        let snapshot = conn
            .query_row(
                "SELECT shell_pid, tmux_pane_pid FROM work_runs
                 WHERE id = (
                     SELECT id FROM work_runs
                     WHERE execution_id = ?1
                     ORDER BY created_at DESC, id DESC
                     LIMIT 1
                 ) AND host_id = 'local'",
                params![execution_id],
                |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?)),
            )
            .optional()?;
        Ok(snapshot.unwrap_or((None, None)))
    }

    /// The shell pid of the **latest** `work_runs` row for `execution_id`,
    /// returned only when that latest run ran locally and recorded a pid;
    /// `None` when the latest run ran on a remote host, has no pid yet, or no
    /// run exists. Used by `boss_engine::dead_pane_sweep` to probe pane liveness
    /// after a restart.
    ///
    /// Deliberately keys on the *latest* run's id (via subquery), NOT "the
    /// latest run that happens to have a pid": on a resumed execution the
    /// current run is what matters, and falling back to a prior run's stale
    /// (now-dead) pid while the current pane is merely still reporting would
    /// risk reaping a live worker. The `host_id = 'local'` gate is a hard
    /// safety rail — a `kill(pid, 0)` probe on the engine host is meaningless
    /// for a remote worker whose pid lives on another machine.
    pub fn latest_local_shell_pid_for_execution(&self, execution_id: &str) -> Result<Option<i64>> {
        self.latest_local_pane_pid_snapshot_for_execution(execution_id)
            .map(|(shell_pid, _tmux_pane_pid)| shell_pid)
    }

    /// The durably-observed tmux pane pid of the **latest** `work_runs` row
    /// for `execution_id` — the number `persist_tmux_identity_after_observation`
    /// stamps into `tmux_pane_pid`, which is a stored observation, not a live
    /// handle: callers that need to know whether the process behind it is
    /// still alive must obtain a process observation from the host,
    /// never trust the stored value on its own.
    pub fn latest_local_tmux_pane_pid_for_execution(&self, execution_id: &str) -> Result<Option<i64>> {
        self.latest_local_pane_pid_snapshot_for_execution(execution_id)
            .map(|(_shell_pid, tmux_pane_pid)| tmux_pane_pid)
    }

    /// `COALESCE(started_at, created_at)` of the **latest** `work_runs` row
    /// for `execution_id`, parsed as Unix epoch seconds. `None` when no run
    /// exists or the column is unparseable.
    ///
    /// Unlike [`WorkExecution::started_epoch`], which reflects only the
    /// *first* run (`start_execution_run` stamps `started_at =
    /// COALESCE(started_at, now)`, so a resumed execution's `started_at`
    /// never advances), this ages off the current run's own start —
    /// exactly what a pane-attach-deadline check on a *resumed* execution
    /// needs, so a fresh run's not-yet-attached pane is never judged
    /// against an ancient first-run timestamp.
    ///
    /// `liveness_anchor_at` takes priority over `started_at` / `created_at`
    /// deliberately: [`WorkDb::readopt_inferred_terminal_execution`] resets
    /// a readopted run's `liveness_anchor_at` to the readoption moment and
    /// leaves `started_at` as the immutable pane-spawn time (and
    /// `created_at` as the reporting window
    /// [`crate::cost_report_db`] keys off). A run row inserted by
    /// `start_execution_run` has `liveness_anchor_at` NULL until a
    /// readoption writes it, so the COALESCE falls through to `started_at`
    /// for every row that has not been the target of a readoption.
    pub fn latest_run_started_epoch_for_execution(&self, execution_id: &str) -> Result<Option<i64>> {
        let conn = self.connect()?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
            return Ok(None);
        };
        let anchor: Option<String> = conn
            .query_row(
                "SELECT COALESCE(liveness_anchor_at, started_at, created_at) FROM work_runs WHERE id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(anchor.and_then(|s| s.parse::<i64>().ok()))
    }

    /// [`Self::latest_local_shell_pid_for_execution`], restricted to a run row
    /// whose most recent timestamp falls within `max_age_secs` of
    /// `now_epoch_secs`.
    ///
    /// Same row selection and same `host_id = 'local'` rail; the only addition
    /// is the pid-reuse bound that
    /// [`Self::latest_local_worker_process_for_work_item`] already applies, so
    /// the destructive caller
    /// (`boss_engine::app::ServerState::release_worker_pane`'s durable-pid reap)
    /// cannot act on a pid this table can no longer vouch for.
    ///
    /// The bound is on `COALESCE(finished_at, created_at)` rather than
    /// `created_at`: it exists to bound how long ago the engine last had
    /// first-hand knowledge of the process, not how long the run has been
    /// going. A six-hour worker whose run was terminalized a minute ago is
    /// precisely what the reap path is for, and a `created_at` anchor would
    /// exempt it.
    pub fn latest_local_shell_pid_for_execution_within(
        &self,
        execution_id: &str,
        max_age_secs: i64,
        now_epoch_secs: i64,
    ) -> Result<Option<i64>> {
        let conn = self.connect()?;
        let cutoff = now_epoch_secs - max_age_secs;
        conn.query_row(
            "SELECT shell_pid FROM work_runs
             WHERE id = (
                 SELECT id FROM work_runs
                 WHERE execution_id = ?1
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1
             ) AND host_id = 'local'
               AND CAST(COALESCE(finished_at, created_at) AS INTEGER) >= ?2",
            params![execution_id, cutoff],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()
        .map(Option::flatten)
        .map_err(Into::into)
    }

    /// The newest LOCAL worker process this work item ever recorded: the
    /// `(execution_id, shell_pid)` of the most recently created `work_runs`
    /// row across ALL of the item's executions — terminal ones included —
    /// that ran locally and reported a pid, restricted to rows created within
    /// `max_age_secs`.
    ///
    /// This is the work-item-scoped sibling of
    /// [`Self::latest_local_shell_pid_for_execution`], and it exists for the
    /// one question that helper cannot answer: *before I dispatch a second
    /// worker onto this row, is the previous one still running?* The
    /// re-dispatchers (`boss_engine::orphan_sweep`) reach that decision point
    /// holding only a `work_item_id` — the execution they would be duplicating
    /// is already terminal, so no "live execution" lookup finds it, and the
    /// in-memory `LiveWorkerStateRegistry` entry that used to hold its pid was
    /// dropped by `release_worker_pane`. The durable `work_runs.shell_pid` is
    /// the only surviving handle on that process.
    ///
    /// **Terminal executions are deliberately included.** Excluding them would
    /// make this blind to the exact failure it guards: an execution the engine
    /// wrongly terminalized while its worker kept running.
    ///
    /// `max_age_secs` bounds pid reuse. A recorded pid is only meaningful while
    /// the OS has not recycled it, so a caller must state how far back it is
    /// willing to trust the number; see
    /// [`super::REDISPATCH_PID_TRUST_SECS`] for the value the
    /// re-dispatch guard uses and why. Rows older than that are not returned at
    /// all, so a caller can never act on a pid this table can no longer vouch
    /// for.
    ///
    /// The `host_id = 'local'` gate is the same hard safety rail
    /// [`Self::latest_local_shell_pid_for_execution`] applies: `kill(pid, 0)`
    /// on the engine host says nothing about a pid on another machine.
    pub fn latest_local_worker_process_for_work_item(
        &self,
        work_item_id: &str,
        max_age_secs: i64,
        now_epoch_secs: i64,
    ) -> Result<Option<(String, i64)>> {
        let conn = self.connect()?;
        latest_local_worker_process_for_work_item(&conn, work_item_id, max_age_secs, now_epoch_secs)
    }

    /// The latest run of every non-terminal execution dispatched to a
    /// non-local host — the set of detached remote workers the engine is
    /// still responsible for.
    ///
    /// A remote worker is launched detached (`nohup`) and survives the
    /// engine restarting, but the reverse events-socket forward that
    /// carries its hook stream rides the engine's `ControlMaster` and
    /// dies with the old engine process. On startup the engine queries
    /// this set and re-establishes each forward (see
    /// `boss_engine::remote_reattach`) so the still-running worker's events
    /// — and its eventual `Stop` / PR-URL completion — reach the engine
    /// again. The same set is the candidate list for
    /// `boss_engine::remote_lease_reconcile`, which probes each worker pid
    /// over SSH and reaps the ones that are provably gone.
    ///
    /// **Liveness is judged on the EXECUTION, never on `work_runs.status`.**
    /// Detached workers keep their run open until they end. Execution liveness
    /// also covers legacy runs closed at spawn and launches made with the
    /// worker-run-lifetime kill switch off.
    ///
    /// Local runs are excluded (`host_id != 'local'`): a local worker is a
    /// child of the previous engine and is already gone, and the local
    /// sweeps own it. Terminal executions are excluded so a settled run is
    /// never re-attached or re-probed. Exactly one row per execution is
    /// returned — the run an in-flight worker actually belongs to, chosen
    /// with the same "unfinished first, then newest" preference
    /// [`resolve_run_id_for_execution_hooks`] uses, so a resumed execution
    /// yields its current run rather than an ancient one.
    pub fn list_live_remote_runs(&self) -> Result<Vec<RemoteRunHandle>> {
        let conn = self.connect()?;
        // Driven from unfinished executions through the status index, then
        // the preferred run of each. Starting from `host_id != 'local'`
        // would visit every historical remote run, settled or live.
        let unfinished = super::recurring_read_indexes::unfinished_execution_statuses_sql();
        let mut stmt = conn.prepare(&format!(
            "SELECT r.id, r.execution_id, r.host_id, r.remote_pid
             FROM work_executions e INDEXED BY work_executions_ready_idx
             CROSS JOIN work_runs r ON r.id = (
                   SELECT r2.id FROM work_runs r2
                   WHERE r2.execution_id = e.id
                   ORDER BY
                     CASE WHEN r2.finished_at IS NULL THEN 0 ELSE 1 END,
                     r2.created_at DESC,
                     r2.id DESC
                   LIMIT 1
               )
             WHERE e.status IN ({unfinished})
               AND r.host_id != 'local'
             ORDER BY r.created_at ASC, r.id ASC",
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok(RemoteRunHandle {
                run_id: row.get(0)?,
                execution_id: row.get(1)?,
                host_id: row.get(2)?,
                remote_pid: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The latest run of `execution_id` when it was dispatched to a remote
    /// host, with the remote pid captured at spawn. `None` for a local or
    /// run-less execution. Same latest-run preference as
    /// [`Self::list_live_remote_runs`], but without the liveness filter, so
    /// teardown can ask whether a (possibly already terminal) remote worker
    /// is provably gone.
    pub fn latest_remote_run_for_execution(&self, execution_id: &str) -> Result<Option<RemoteRunHandle>> {
        let conn = self.connect()?;
        let handle = conn
            .query_row(
                "SELECT id, execution_id, host_id, remote_pid FROM work_runs
                 WHERE execution_id = ?1
                 ORDER BY CASE WHEN finished_at IS NULL THEN 0 ELSE 1 END, created_at DESC, id DESC
                 LIMIT 1",
                [execution_id],
                |row| {
                    Ok(RemoteRunHandle {
                        run_id: row.get(0)?,
                        execution_id: row.get(1)?,
                        host_id: row.get(2)?,
                        remote_pid: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(handle.filter(|handle| handle.host_id != "local"))
    }

    /// Latest remote run of every terminal execution that still holds remote
    /// resources — an active persona lease or a cube lease with a recorded
    /// pid. Slot and cube cleanup require positive death evidence; persona
    /// cleanup also has a bounded fallback. No-pid rows stop matching after
    /// persona release. Tmux-owned executions are excluded.
    pub fn terminal_remote_cleanup_runs(&self) -> Result<Vec<RemoteRunHandle>> {
        let conn = self.connect()?;
        // Driven from the rows that still hold a resource: finished
        // executions with a cube lease, and runs with an active persona.
        // Starting from every remote run would visit settled history that
        // holds neither.
        let mut stmt = conn.prepare(
            "SELECT DISTINCT r.execution_id FROM (
                   SELECT id FROM work_executions INDEXED BY work_executions_terminal_lease_idx
                   WHERE status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
                     AND cube_lease_id IS NOT NULL
                   UNION
                   SELECT execution_id FROM work_runs INDEXED BY work_runs_execution_persona_lease
                   WHERE persona_lease_active = 1
               ) candidates
             CROSS JOIN work_executions e ON e.id = candidates.id
             CROSS JOIN work_runs r ON r.id = (
                   SELECT latest.id FROM work_runs latest
                   WHERE latest.execution_id = e.id
                   ORDER BY CASE WHEN latest.finished_at IS NULL THEN 0 ELSE 1 END,
                       latest.created_at DESC, latest.id DESC LIMIT 1)
             WHERE r.host_id != 'local'
               AND e.status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
               AND (r.persona_lease_active = 1 OR (e.cube_lease_id IS NOT NULL AND r.remote_pid IS NOT NULL))
               AND NOT EXISTS (SELECT 1 FROM work_runs t
                   WHERE t.execution_id = r.execution_id AND t.tmux_spawn_token IS NOT NULL)
             ORDER BY r.created_at ASC, r.id ASC",
        )?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        drop(conn);
        let mut out = Vec::new();
        for id in ids {
            if let Some(handle) = self.latest_remote_run_for_execution(&id)? {
                out.push(handle);
            }
        }
        Ok(out)
    }

    /// Local, non-terminal worker runs whose tmux identity was durably
    /// recorded. The startup adoption pass enumerates tmux separately and
    /// performs an exact token match against this set; neither a session name
    /// nor a pane pid is sufficient to adopt a process safely.
    ///
    /// A run remains eligible while its spawn state is `intended`, because a
    /// crash after `tmux new-session` but before its confirmation write leaves
    /// precisely that recoverable signature.
    pub fn list_adoptable_tmux_runs(&self) -> Result<Vec<TmuxRunHandle>> {
        let conn = self.connect()?;
        let sql = format!("{TMUX_RUN_SELECT} WHERE {TMUX_RUN_ADOPTABLE_PREDICATE} ORDER BY r.created_at ASC, r.id ASC");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], map_tmux_run_handle)?;
        collect_rows(rows)
    }

    /// Find the durable tmux handle for one exact spawn token, regardless of
    /// whether the run is currently eligible for the normal adoption query.
    ///
    /// A session is direct evidence that its local process exists, so the
    /// periodic tmux sweep uses this after a token misses
    /// [`Self::list_adoptable_tmux_runs`]: a non-terminal row must be sent
    /// back through adoption rather than being mistaken for a leaked session.
    /// Terminal rows are deliberately returned too; their live-process
    /// contradiction is owned by `worker_readoption`.
    pub fn tmux_run_handle_for_spawn_token(&self, spawn_token: &str) -> Result<Option<TmuxRunHandle>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT r.id, r.execution_id, r.agent_id, r.transcript_path,
                    r.tmux_server_label, r.tmux_session_name, r.tmux_spawn_token,
                    r.tmux_spawn_state, r.tmux_pane_pid
             FROM work_runs r
             WHERE r.tmux_spawn_token = ?1
               AND r.tmux_server_label IS NOT NULL
               AND r.tmux_session_name IS NOT NULL
               AND r.tmux_spawn_state IS NOT NULL",
            params![spawn_token],
            map_tmux_run_handle,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Return the unfinished local tmux run, then the newest, for one live execution.
    pub fn tmux_run_for_execution(&self, execution_id: &str) -> Result<Option<TmuxRunHandle>> {
        let conn = self.connect()?;
        let sql = format!(
            "{TMUX_RUN_SELECT} WHERE r.execution_id = ?1 AND {TMUX_RUN_ADOPTABLE_PREDICATE} \
             ORDER BY
               CASE WHEN r.finished_at IS NULL THEN 0 ELSE 1 END,
               r.created_at DESC,
               r.id DESC
             LIMIT 1"
        );
        conn.query_row(&sql, params![execution_id], map_tmux_run_handle)
            .optional()
            .map_err(Into::into)
    }

    /// Whether the newest run for `execution_id` was intended for tmux.
    ///
    /// This deliberately selects the newest row before reading the stamp: a
    /// run missing identity must not inherit a prior run's tmux identity.
    /// `None` means no run row exists.
    pub fn latest_run_tmux_hosting_for_execution(&self, execution_id: &str) -> Result<Option<bool>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT tmux_hosted FROM work_runs
             WHERE execution_id = ?1
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
            params![execution_id],
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Resolve the execution id behind a tmux spawn token, independent of the
    /// execution's terminal status — unlike [`Self::list_adoptable_tmux_runs`],
    /// which only ever returns non-terminal candidates.
    ///
    /// The boot-time tmux adoption pass uses this for a live session whose
    /// token matched none of those candidates: the token is durable and
    /// unique (`work_runs_tmux_spawn_token_idx`), so a miss there means either
    /// the execution behind it has since gone terminal — in which case the
    /// caller hands the session off to `boss_engine::worker_readoption` instead of
    /// leaving a live worker untracked — or the token is unknown to this DB
    /// at all, which the caller treats as out of scope (a leaked session for
    /// a separate sweep to reap).
    pub fn execution_id_for_tmux_spawn_token(&self, spawn_token: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT execution_id FROM work_runs WHERE tmux_spawn_token = ?1",
            params![spawn_token],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// The tmux session identity durably recorded for `execution_id` — the
    /// read `boss_engine::app::ServerState::reap_tmux_worker` starts every tmux
    /// teardown from. Targets the same row
    /// [`Self::record_tmux_spawn_intent_for_execution`] /
    /// [`Self::persist_tmux_identity_after_observation`] wrote.
    ///
    /// Deliberately does NOT go through [`resolve_run_id_for_execution_hooks`]:
    /// that resolver's tie-breaks (prefer unfinished, deprioritize `failed`,
    /// prefer a row with a transcript) exist for routing a *live hook write*
    /// to the run it's about, and can pick an older sibling run over the
    /// execution's newest one — e.g. after a resume/re-dispatch left two rows
    /// behind and the newer one is `failed` or has no transcript yet. That
    /// older row's identity columns are normally already NULL, so the query
    /// would then report "no identity" and silently leave the newer run's
    /// live session untorn-down. Teardown does not need those tie-breaks; it
    /// needs the newest row that actually still carries an identity, so this
    /// queries `work_runs` directly and orders by recency.
    ///
    /// Unlike [`Self::list_adoptable_tmux_runs`], this applies no status
    /// filtering at all: teardown must find a run's tmux identity even
    /// after its execution has already gone terminal, which is precisely
    /// when most teardown calls happen. `None` covers both "never
    /// tmux-hosted" and "an earlier teardown already cleared the columns" —
    /// callers must treat both as nothing left to do.
    pub fn tmux_identity_for_execution(&self, execution_id: &str) -> Result<Option<TmuxIdentity>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT tmux_server_label, tmux_session_name, tmux_spawn_token, tmux_pane_pid
             FROM work_runs
             WHERE execution_id = ?1 AND tmux_session_name IS NOT NULL AND tmux_spawn_token IS NOT NULL
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
            params![execution_id],
            |row| {
                Ok(TmuxIdentity {
                    // Written atomically with session_name/spawn_token by
                    // `record_tmux_spawn_intent_for_execution` — the row
                    // invariant this query's WHERE clause relies on for
                    // session_name/spawn_token holds for this column too, but
                    // an old row from before this column existed could still
                    // read NULL, so fall back to the durable socket rather
                    // than failing the row read.
                    server_label: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    session_name: row.get(1)?,
                    spawn_token: row.get(2)?,
                    pane_pid: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    /// Clear the tmux identity columns once teardown has verified and
    /// destroyed the session — the durable counterpart of
    /// [`Self::persist_tmux_identity_after_observation`]'s write. Scoped
    /// to `(execution_id, spawn_token)`, matching that write's own scoping:
    /// an execution that resumed onto a new run (and therefore a new
    /// token) between a teardown starting and finishing must not have the
    /// new run's identity wiped out from under it.
    ///
    /// Returns `false` when no row matched — an earlier teardown call
    /// already cleared it, or the run resumed onto a new token in the
    /// meantime; both are benign and callers must treat this as a no-op,
    /// not an error.
    pub fn clear_tmux_identity_for_execution(&self, execution_id: &str, spawn_token: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE work_runs
             SET tmux_server_label = NULL,
                 tmux_session_name = NULL,
                 tmux_spawn_token = NULL,
                 tmux_spawn_state = NULL,
                 tmux_pane_pid = NULL
             WHERE execution_id = ?1 AND tmux_spawn_token = ?2",
            params![execution_id, spawn_token],
        )?;
        if updated > 0 {
            // Teardown has confirmed the token-owned processes are gone. Keep
            // that proof atomic with clearing identity so a restart cannot
            // mistake a completed stop for an unconfirmed, retryable failure.
            tx.execute(
                "UPDATE execution_worker_stops SET completed = 1 WHERE execution_id = ?1",
                [execution_id],
            )?;
        }
        tx.commit()?;
        Ok(updated > 0)
    }

    /// Persist a token-verified `#{pane_dead}` observation onto the run
    /// identified by `(execution_id, spawn_token)`.
    ///
    /// Scoped like [`Self::persist_tmux_identity_after_observation`]: a
    /// resume that minted a new token between probe and write must not
    /// stamp the new run. Does **not** touch the live identity columns, so
    /// [`Self::clear_tmux_identity_for_execution`] leaves this record in
    /// place after teardown.
    ///
    /// A previously-recorded [`TmuxPaneObservationKind::Dead`] is never
    /// overwritten by a weaker kind (`Alive`/`Unreadable`/`SessionMissing`):
    /// once a probe has proven the pane exited, a later routine poll taken
    /// before teardown clears identity must not clobber that evidence.
    /// Returns [`TmuxPaneObservationWrite::written`] `false` when the guard
    /// refused the write; the caller still gets the matched `run_id` and the
    /// previously-recorded kind either way.
    ///
    /// Returns `None` when no row matched.
    pub fn record_tmux_pane_observation(
        &self,
        execution_id: &str,
        spawn_token: &str,
        record: &TmuxPaneObservationRecord,
    ) -> Result<Option<TmuxPaneObservationWrite>> {
        let conn = self.connect()?;
        let row: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT id, tmux_pane_observation FROM work_runs
                 WHERE execution_id = ?1 AND tmux_spawn_token = ?2",
                params![execution_id, spawn_token],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((run_id, previous_kind_raw)) = row else {
            return Ok(None);
        };
        let previous_kind = previous_kind_raw.as_deref().and_then(TmuxPaneObservationKind::parse);
        if previous_kind == Some(TmuxPaneObservationKind::Dead) && record.kind != TmuxPaneObservationKind::Dead {
            return Ok(Some(TmuxPaneObservationWrite {
                run_id,
                previous_kind,
                written: false,
            }));
        }
        let pane_dead = record.pane_dead.map(|dead| if dead { 1i64 } else { 0 });
        conn.execute(
            "UPDATE work_runs
             SET tmux_observed_pane_dead = ?2,
                 tmux_observed_pane_dead_status = ?3,
                 tmux_observed_session_name = ?4,
                 tmux_pane_observation = ?5,
                 tmux_pane_observation_at = ?6
             WHERE id = ?1",
            params![
                run_id,
                pane_dead,
                record.pane_dead_status.as_deref(),
                record.session_name,
                record.kind.as_str(),
                now_string(),
            ],
        )?;
        Ok(Some(TmuxPaneObservationWrite {
            run_id,
            previous_kind,
            written: true,
        }))
    }

    /// Preserve dead-pane diagnostics on the token-matched run after orphaning.
    /// Decided terminal executions must retain their original diagnostics.
    pub fn record_tmux_run_failure_reason(&self, execution_id: &str, spawn_token: &str, reason: &str) -> Result<bool> {
        let conn = self.connect()?;
        let updated = conn.execute(
            "UPDATE work_runs SET error_text = ?3
             WHERE execution_id = ?1 AND tmux_spawn_token = ?2
               AND EXISTS (SELECT 1 FROM work_executions
                           WHERE id = ?1 AND status = 'orphaned')",
            params![execution_id, spawn_token, reason],
        )?;
        Ok(updated > 0)
    }

    /// Token-verified pane observation for the latest run of `execution_id`,
    /// if its probe has written one. Does not require live identity columns —
    /// the point of this record is to remain queryable after reap. Never
    /// falls back to an older run's observation: a resumed run with no probe
    /// result must remain distinguishable from a prior run's clean exit.
    pub fn tmux_pane_observation_for_execution(&self, execution_id: &str) -> Result<Option<TmuxPaneObservationRecord>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT tmux_pane_observation, tmux_observed_pane_dead,
                    tmux_observed_pane_dead_status, tmux_observed_session_name,
                    id, tmux_pane_observation_at
             FROM work_runs
             WHERE execution_id = ?1
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
            params![execution_id],
            |row| {
                let Some(kind_raw) = row.get::<_, Option<String>>(0)? else {
                    return Ok(None);
                };
                let Some(kind) = TmuxPaneObservationKind::parse(&kind_raw) else {
                    return Err(rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        format!("unknown tmux_pane_observation {kind_raw:?}").into(),
                    ));
                };
                Ok(Some(TmuxPaneObservationRecord {
                    kind,
                    pane_dead: row.get::<_, Option<i64>>(1)?.map(|value| value != 0),
                    pane_dead_status: row.get(2)?,
                    session_name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    run_id: row.get(4)?,
                    observed_at: row.get(5)?,
                }))
            },
        )
        .optional()
        .map(|observation| observation.flatten())
        .map_err(Into::into)
    }

    /// Stamp the actual pane-slot identity onto an existing run record.
    /// The coordinator inserts the run with the worker-pool placeholder
    /// (`worker-N` from capacity tracking), then calls this once the
    /// spawn runner has allocated the real pane slot. After this point
    /// `agent_id` is treated as immutable for the run's lifetime —
    /// re-spawning into a different slot would create a new run rather
    /// than mutate this one.
    pub fn set_run_agent_id(&self, run_id: &str, agent_id: &str) -> Result<WorkRun> {
        let conn = self.connect()?;
        let updated = conn.execute(
            "UPDATE work_runs SET agent_id = ?2 WHERE id = ?1",
            params![run_id, agent_id],
        )?;
        if updated == 0 {
            bail!("unknown run: {run_id}");
        }
        query_run(&conn, run_id).require("run", run_id)
    }

    /// Batched cost-snapshot lookup for live (non-terminal) executions, keyed
    /// by `execution_id`. Uses [`HOOK_RUN_ORDER_BY`] precedence so pre-start
    /// failure siblings never mask the live agent-session run, and filters
    /// `work_executions` to non-terminal statuses so a completion racing the
    /// sweep is excluded.
    ///
    /// Queries by `execution_id IN (...)` (chunked at 500) so SQLite seeks via
    /// `work_runs_execution_idx` and `work_executions`'s primary key instead of
    /// scanning either table.
    pub fn live_run_cost_snapshots(&self, execution_ids: &[String]) -> Result<Vec<LiveRunCostSnapshot>> {
        if execution_ids.is_empty() {
            return Ok(Vec::new());
        }
        const IN_CHUNK: usize = 500;
        let conn = self.connect()?;
        let mut out = Vec::with_capacity(execution_ids.len());
        for chunk in execution_ids.chunks(IN_CHUNK) {
            let placeholders = (1..=chunk.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT r.execution_id,
                        e.work_item_id,
                        r.input_tokens,
                        r.output_tokens,
                        r.cache_creation_tokens,
                        r.cache_read_tokens,
                        r.rounds,
                        e.driver
                 FROM (
                     SELECT execution_id,
                            input_tokens,
                            output_tokens,
                            cache_creation_tokens,
                            cache_read_tokens,
                            rounds,
                            ROW_NUMBER() OVER (
                                PARTITION BY execution_id
                                ORDER BY {HOOK_RUN_ORDER_BY}
                            ) AS rn
                     FROM work_runs
                     WHERE execution_id IN ({placeholders})
                 ) r
                 JOIN work_executions e ON e.id = r.execution_id
                 WHERE r.rn = 1
                   AND e.status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk), |row| {
                let execution_id: String = row.get(0)?;
                let work_item_id: String = row.get(1)?;
                let input_tokens: Option<i64> = row.get(2)?;
                let output_tokens: Option<i64> = row.get(3)?;
                let cache_creation_tokens: Option<i64> = row.get(4)?;
                let cache_read_tokens: Option<i64> = row.get(5)?;
                let rounds: Option<i64> = row.get(6)?;
                let driver: Option<String> = row.get(7)?;
                let tokens = boss_usage_report::normalise_run_tokens(
                    driver.as_deref(),
                    boss_usage_report::RunTokens {
                        input: input_tokens,
                        output: output_tokens,
                        cache_creation: cache_creation_tokens,
                        cache_read: cache_read_tokens,
                    },
                );
                let total_tokens = tokens.is_measured().then(|| tokens.known_total());
                Ok(LiveRunCostSnapshot {
                    execution_id,
                    work_item_id,
                    total_tokens,
                    rounds,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }
}

/// Pick the `work_runs` row that hook-driven writes (transcript path,
/// cost snapshot), progress-session claim/clear, remote/shell pid stamps,
/// and the live-status path/host read path should target for an execution.
///
/// Preference order (see `WorkDb::set_run_transcript_path_if_unset`):
/// 1. unfinished (`finished_at IS NULL`) — the live agent session;
/// 2. non-`failed` — pane-spawn parks the dispatch run as `completed`
///    almost immediately while the worker keeps emitting hooks;
/// 3. rows with a non-NULL `transcript_path` — when both candidates are
///    terminal-failed (agent-session fail vs a newer permanent pre-start
///    bookkeeping sibling), prefer the row that actually hosted a worker
///    and already has path/cost; pure newest would otherwise hand residual
///    hooks and host reads to the path-less bookkeeping row;
/// 4. newest by `(created_at DESC, id DESC)`.
///
/// Pre-start failure bookkeeping rows (`status='failed'`, never hosted a
/// worker) sort last so a later re-queue's failed sibling cannot capture
/// path/cost writes that belong to the real session row, and so the
/// live-status resolver does not report NULL/wrong-host when only a failed
/// sibling is newer than a path-bearing session.
///
/// This precedence is encoded in [`HOOK_RUN_ORDER_BY`], which the batched
/// driver lookup's window function reuses.
pub(crate) const HOOK_RUN_ORDER_BY: &str = "CASE WHEN finished_at IS NULL THEN 0 ELSE 1 END,
           CASE WHEN status = 'failed' THEN 1 ELSE 0 END,
           CASE WHEN transcript_path IS NOT NULL THEN 0 ELSE 1 END,
           created_at DESC,
           id DESC";

/// Picks the first of an execution's runs by [`HOOK_RUN_ORDER_BY`].
pub(crate) fn resolve_run_id_for_execution_hooks(conn: &Connection, execution_id: &str) -> Result<Option<String>> {
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "SELECT id FROM work_runs
             WHERE execution_id = ?1
             ORDER BY {HOOK_RUN_ORDER_BY}
             LIMIT 1"
        )
    });
    let mut stmt = conn.prepare_cached(&SQL)?;
    stmt.query_row(params![execution_id], |row| row.get(0))
        .optional()
        .map_err(Into::into)
}

/// Connection-level companion to [`WorkDb::latest_run_agent_id_for_execution`]
/// that resolves `agent_id` in one cached statement.
pub(crate) fn latest_run_agent_id_for_execution_in(conn: &Connection, execution_id: &str) -> Result<Option<String>> {
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "SELECT agent_id FROM work_runs
             WHERE execution_id = ?1
             ORDER BY {HOOK_RUN_ORDER_BY}
             LIMIT 1"
        )
    });
    let mut stmt = conn.prepare_cached(&SQL)?;
    let agent_id: Option<String> = stmt
        .query_row(params![execution_id], |row| row.get::<_, Option<String>>(0))
        .optional()?
        .flatten();
    Ok(agent_id)
}

/// Connection-level PID lookup shared by recovery and the stuck report.
pub(super) fn latest_local_worker_process_for_work_item(
    conn: &Connection,
    work_item_id: &str,
    max_age_secs: i64,
    now_epoch_secs: i64,
) -> Result<Option<(String, i64)>> {
    let cutoff = now_epoch_secs - max_age_secs;
    conn.query_row(
        "SELECT r.execution_id, r.shell_pid
             FROM work_runs r
             JOIN work_executions e ON e.id = r.execution_id
             WHERE e.work_item_id = ?1
               AND r.host_id = 'local'
               AND r.shell_pid IS NOT NULL
               AND r.shell_pid > 0
               AND CAST(r.created_at AS INTEGER) >= ?2
             ORDER BY r.created_at DESC, r.id DESC
             LIMIT 1",
        params![work_item_id, cutoff],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

impl boss_engine_driver::ProgressIdentityStore for WorkDb {
    fn claim_progress_identity_if_absent(&self, run_id: &str, session_id: &str) -> Result<(String, bool), String> {
        self.claim_run_progress_session_identity_if_absent(run_id, session_id)
            .map_err(|err| format!("{err:#}"))
    }

    fn claim_progress_identity(&self, run_id: &str, session_id: &str) -> Result<bool, String> {
        self.claim_run_progress_session_identity(run_id, session_id)
            .map_err(|err| format!("{err:#}"))
    }

    fn claimed_progress_identity(&self, run_id: &str) -> Result<Option<String>, String> {
        self.get_run_progress_session_identity(run_id)
            .map_err(|err| format!("{err:#}"))
    }

    fn progress_run_is_non_terminal(&self, run_id: &str) -> Result<bool, String> {
        let conn = self.connect().map_err(|err| format!("{err:#}"))?;
        let mut stmt = conn
            .prepare_cached("SELECT status FROM work_executions WHERE id = ?1")
            .map_err(|err| format!("{err:#}"))?;
        stmt.query_row([run_id], |row| {
            let raw: String = row.get(0)?;
            parse_text_column::<ExecutionStatus>(0, &raw)
        })
        .optional()
        .map(|status| status.is_some_and(|status| !status.is_terminal()))
        .map_err(|err| format!("{err:#}"))
    }
}

#[doc(hidden)]
mod test_support {
    use super::*;

    #[work_db_boundary::instrument]
    impl WorkDb {
        /// Confirm that tmux created the session identified by `spawn_token`, or
        /// refresh an existing session during adoption, and persist the pane pid as
        /// both tmux identity and durable shell-liveness evidence. The token,
        /// rather than a fresh resolution of `execution_id`, identifies the row
        /// that received the intent write; an execution can acquire sibling run
        /// rows between the two writes.
        ///
        /// Writing `shell_pid` here is essential: tmux owns the worker shell, so
        /// app viewer pids are not authoritative worker-liveness evidence.
        /// The liveness reconcilers read `shell_pid`, while
        /// `tmux_pane_pid` retains the most recent tmux observation for comparison
        /// and token-verified teardown diagnostics.
        ///
        /// Test-only convenience wrapper over
        /// [`Self::persist_tmux_identity_after_observation`] that omits
        /// `session_name` / `server_label` (the `None, None` shape). Every
        /// production caller now knows both values by the time it confirms
        /// session creation (`spawn_flow::start_tmux_worker` already recorded
        /// them in the preceding intent write) and passes them straight through
        /// `persist_tmux_identity_after_observation` instead — see
        /// `boss_engine::spawn_flow::TmuxSpawnStore::record_tmux_session_created`.
        /// Hidden test support because a broad set of tests
        /// across this crate legitimately don't care about the session name/
        /// label and would otherwise have to invent placeholder values just to
        /// call the five-argument form.
        #[doc(hidden)]
        pub fn record_tmux_session_created_for_execution(
            &self,
            execution_id: &str,
            spawn_token: &str,
            pane_pid: i64,
        ) -> Result<bool> {
            self.persist_tmux_identity_after_observation(execution_id, spawn_token, pane_pid, None, None)
        }

        #[doc(hidden)]
        /// Set a task's `updated_at` to the supplied epoch seconds for
        /// deterministic test timing.
        pub fn force_updated_at_for_test(&self, work_item_id: &str, epoch_secs: i64) -> Result<()> {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE tasks SET updated_at = ?2 WHERE id = ?1",
                params![work_item_id, epoch_secs.to_string()],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        /// Force `completed_at` to an exact epoch-seconds value on an existing
        /// row, bypassing the normal `COALESCE(completed_at, now)` write-once
        /// semantics. `completed_at`'s one-second resolution makes tests that
        /// depend on strict before/after ordering between two rows racy against
        /// real wall-clock time (two DB writes in the same in-process test can
        /// easily land in the same second); this lets a test establish a
        /// deterministic ordering directly instead.
        pub fn force_completed_at_for_test(&self, work_item_id: &str, epoch_secs: i64) -> Result<()> {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE tasks SET completed_at = ?2 WHERE id = ?1",
                params![work_item_id, epoch_secs.to_string()],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        /// Inserts a terminal `work_executions` row with the given `kind` and
        /// `status` — used to build up churn-guard fixtures. Callers testing
        /// the kind-scoped guard (e.g. `boss_engine::pr_review_recovery`) pass
        /// `kind = "pr_review"`; callers testing the unscoped guard pass
        /// whatever kind, typically `"chore_implementation"`.
        pub fn insert_terminal_execution_for_test(
            &self,
            work_item_id: &str,
            kind: &str,
            status: &str,
            created_at_epoch: i64,
        ) -> Result<()> {
            let conn = self.connect()?;
            let id = format!("exec-test-{}-{}-{}", kind, work_item_id, created_at_epoch);
            conn.execute(
                "INSERT INTO work_executions
                   (id, work_item_id, kind, status, repo_remote_url,
                    priority, created_at)
                 VALUES (?1, ?2, ?3, ?4,
                         'https://github.com/test/repo', 0, ?5)",
                params![id, work_item_id, kind, status, created_at_epoch.to_string()],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        /// Rewrite `created_at` on every terminal execution for a work item to
        /// the given epoch. Lets a test simulate the churn guard's trailing
        /// window draining (a real re-check would just wait for wall-clock time
        /// to pass) by moving previously-recent terminal executions outside the
        /// window deterministically.
        pub fn backdate_terminal_executions_for_test(&self, work_item_id: &str, created_at_epoch: i64) -> Result<()> {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE work_executions
                    SET created_at = ?2
                  WHERE work_item_id = ?1
                    AND status IN ('orphaned', 'abandoned', 'failed')",
                params![work_item_id, created_at_epoch.to_string()],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        /// Mark a task `done` without running `cascade_dependents_after_prereq_status_change`.
        /// Used in tests that need to simulate the engine being offline when a
        /// prereq transitions, so the sweeper can be exercised as the recovery path.
        pub fn mark_task_done_for_test_no_cascade(&self, task_id: &str) -> Result<()> {
            let conn = self.connect()?;
            let now = now_string();
            conn.execute(
                "UPDATE tasks
                 SET status = 'done', last_status_actor = 'engine', updated_at = ?2
                 WHERE id = ?1 AND deleted_at IS NULL",
                params![task_id, now],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        /// Overwrite `last_status_actor` for a task without touching any other
        /// column. Used in tests to simulate a concurrent update that reset the
        /// actor (the scenario that previously caused the cascade to skip an item).
        pub fn force_last_status_actor_for_test(&self, task_id: &str, actor: &str) -> Result<()> {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE tasks SET last_status_actor = ?2 WHERE id = ?1",
                params![task_id, actor],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        pub fn force_execution_status_for_test(&self, work_item_id: &str, status: ExecutionStatus) -> Result<()> {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE work_executions SET status = ?2 WHERE work_item_id = ?1",
                params![work_item_id, status.as_str()],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        pub fn force_task_status_for_test(&self, task_id: &str, status: &str) -> Result<()> {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE tasks SET status = ?2 WHERE id = ?1 AND deleted_at IS NULL",
                params![task_id, status],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        pub fn force_started_at_for_test(&self, execution_id: &str, epoch_secs: i64) -> Result<()> {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE work_executions SET started_at = ?2 WHERE id = ?1",
                params![execution_id, epoch_secs.to_string()],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        /// Backdate the *latest run's* `created_at`/`started_at`, as distinct
        /// from [`Self::force_started_at_for_test`] which backdates
        /// `work_executions.started_at` (frozen at the first run by
        /// `start_execution_run`'s `COALESCE`). Lets a test model a resumed
        /// execution whose first-ever `started_at` is ancient while its current
        /// run is fresh, or vice versa.
        pub fn force_latest_run_started_at_for_test(&self, execution_id: &str, epoch_secs: i64) -> Result<()> {
            let conn = self.connect()?;
            let Some(run_id) = resolve_run_id_for_execution_hooks(&conn, execution_id)? else {
                bail!("no run exists for execution {execution_id}");
            };
            conn.execute(
                "UPDATE work_runs SET created_at = ?2, started_at = ?2 WHERE id = ?1",
                params![run_id, epoch_secs.to_string()],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        pub fn force_transient_failure_count_for_test(&self, execution_id: &str, count: i64) -> Result<()> {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE work_executions SET transient_failure_count = ?2 WHERE id = ?1",
                params![execution_id, count],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        /// Overwrite `branch_naming` for an execution row. Used in tests to
        /// verify that the detector reconstructs the correct branch name from
        /// the snapshotted strategy without needing to re-create the full
        /// product/editorial-rules fixture.
        pub fn force_branch_naming_for_test(&self, execution_id: &str, naming: &BranchNaming) -> Result<()> {
            let json = serde_json::to_string(naming)
                .with_context(|| format!("failed to serialise BranchNaming for {execution_id}"))?;
            let conn = self.connect()?;
            conn.execute(
                "UPDATE work_executions SET branch_naming = ?2 WHERE id = ?1",
                params![execution_id, json],
            )?;
            Ok(())
        }

        #[doc(hidden)]
        pub fn clear_run_transcript_path_for_test(&self, run_id: &str) -> Result<()> {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE work_runs SET transcript_path = NULL WHERE id = ?1",
                params![run_id],
            )?;
            Ok(())
        }
    }
}
