//! Reconcile definitions by stable ids, never by Markdown position or ticks.
use super::*;
use crate::runbooks::{event, require_enabled, steps};
use sha2::{Digest, Sha256};

#[work_db_boundary::instrument]
impl WorkDb {
    /// Repository callers supply the merged document; inline callers supply the
    /// task description. v1 accepts single-target definitions only.
    pub fn reconcile_runbook(&self, task_id: &str, markdown: &str, source_path: Option<&str>) -> Result<String> {
        self.require_runbook_surface()?;
        let definition =
            boss_runbook_format::parse(markdown).map_err(|errors| anyhow::anyhow!("invalid runbook: {errors:?}"))?;
        let errors = boss_runbook_format::lint(&definition);
        anyhow::ensure!(
            definition.is_runbook && errors.is_empty(),
            "invalid runbook: {errors:?}"
        );
        anyhow::ensure!(
            definition.steps.iter().all(|s| s.hosts.is_empty()),
            "multi-host runbooks are not supported yet"
        );
        let digest = format!("{:x}", Sha256::digest(markdown.as_bytes()));
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_enabled(&tx)?;
        let task = query_task(&tx, task_id)?.context("runbook task not found")?;
        anyhow::ensure!(
            task.human_driven && task.deleted_at.is_none() && task.status != TaskStatus::Archived,
            "runbooks require a live human-driven task"
        );
        let source_kind = if source_path.is_some() {
            "repo_doc"
        } else {
            "inline_description"
        };
        let prior_run: Option<(String, String, Option<String>, String)> = tx
            .query_row(
                "SELECT id, source_kind, source_path, definition_sha256
                 FROM runbook_runs WHERE work_item_id = ?1 AND target_key = ''",
                [task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        if let Some((ref run_id, ref prior_source_kind, ref prior_source_path, ref prior_digest)) = prior_run
            && prior_source_kind == source_kind
            && prior_source_path.as_deref() == source_path
            && prior_digest == &digest
        {
            let previous = steps(&tx, run_id)?;
            let metadata_complete = previous
                .iter()
                .filter(|s| s.active)
                .all(|s| !s.title.is_empty() && !s.actor.is_empty());
            if metadata_complete {
                return Ok(run_id.clone());
            }
        }
        let now = now_string();
        let definition_changed = prior_run
            .as_ref()
            .is_none_or(|(_, _, _, prior_digest)| prior_digest != &digest);
        let run: String = tx.query_row(
            "INSERT INTO runbook_runs
            (id, work_item_id, source_kind, source_path, definition_sha256, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
            ON CONFLICT(work_item_id, target_key) DO UPDATE SET source_kind = excluded.source_kind,
                source_path = excluded.source_path, definition_sha256 = excluded.definition_sha256,
                updated_at = excluded.updated_at
            RETURNING id",
            params![next_id("rbr"), task_id, source_kind, source_path, digest, now],
            |r| r.get(0),
        )?;
        let previous = steps(&tx, &run)?;
        for old in &previous {
            if old.active && !definition.steps.iter().any(|s| s.id == old.step_id) {
                tx.execute(
                    "UPDATE runbook_step_states SET active = 0, pending_proposal_json = NULL,
                    state = CASE WHEN state IN ('AWAITING_APPROVAL', 'AGENT_RUNNING', 'CHECKING')
                        THEN 'READY' ELSE state END,
                    updated_at = ?3 WHERE run_id = ?1 AND step_id = ?2",
                    params![run, old.step_id, now],
                )?;
                event(
                    &tx,
                    &run,
                    &old.step_id,
                    "retired",
                    "engine",
                    "Step removed from active definition",
                )?;
            }
        }
        for (ordinal, step) in definition.steps.iter().enumerate() {
            let check = step.check.as_ref().context("missing runbook check")?;
            let fingerprint = step
                .check_fingerprint_sha256
                .as_ref()
                .context("missing check fingerprint")?;
            let kind = serde_json::to_value(check.kind)?
                .as_str()
                .context("invalid check kind")?
                .to_owned();
            let actor = match step.actor {
                boss_runbook_format::ActorKind::Person { .. } => "person",
                boss_runbook_format::ActorKind::Agent => "agent",
                boss_runbook_format::ActorKind::Either => "either",
            };
            let old = previous.iter().find(|old| old.step_id == step.id);
            let changed = old.is_some_and(|old| old.check_fingerprint_sha256 != *fingerprint);
            tx.execute(
                "INSERT INTO runbook_step_states(run_id, step_id, title, actor, state, check_kind,
                check_fingerprint_sha256, ordinal, after_json, act_fingerprint_sha256, updated_at)
                VALUES (?1, ?2, ?3, ?4, 'READY', ?5, ?6, ?7, ?8, ?9, ?10)
                ON CONFLICT(run_id, step_id) DO UPDATE SET active = 1, title = excluded.title,
                    actor = excluded.actor, ordinal = excluded.ordinal,
                    after_json = excluded.after_json, check_kind = excluded.check_kind,
                    check_stale = CASE WHEN check_fingerprint_sha256 != excluded.check_fingerprint_sha256
                        THEN 1 ELSE check_stale END,
                    state = CASE WHEN check_fingerprint_sha256 != excluded.check_fingerprint_sha256
                        AND (state = 'UNVERIFIABLE_DONE' OR excluded.check_kind = 'none') THEN 'READY'
                        WHEN state IN ('AWAITING_APPROVAL', 'AGENT_RUNNING', 'CHECKING')
                            AND (check_fingerprint_sha256 != excluded.check_fingerprint_sha256
                                OR act_fingerprint_sha256 IS NOT excluded.act_fingerprint_sha256)
                        THEN 'READY' ELSE state END,
                    pending_proposal_json = CASE
                        WHEN check_fingerprint_sha256 != excluded.check_fingerprint_sha256
                            OR act_fingerprint_sha256 IS NOT excluded.act_fingerprint_sha256
                        THEN NULL ELSE pending_proposal_json END,
                    check_fingerprint_sha256 = excluded.check_fingerprint_sha256,
                    act_fingerprint_sha256 = excluded.act_fingerprint_sha256, updated_at = excluded.updated_at",
                params![
                    run,
                    step.id,
                    step.title,
                    actor,
                    kind,
                    fingerprint,
                    ordinal as i64,
                    serde_json::to_string(&step.after)?,
                    step.act_fingerprint_sha256,
                    now
                ],
            )?;
            if definition_changed {
                event(
                    &tx,
                    &run,
                    &step.id,
                    "definition_reconciled",
                    "engine",
                    if changed {
                        "Check contract changed; recheck required"
                    } else if old.is_some_and(|s| s.active) {
                        "Definition updated; check contract unchanged"
                    } else {
                        "Step activated"
                    },
                )?;
            }
        }
        self.finish_runbook_write(&tx, &run)?;
        let mut pending = PendingEvents::new();
        self.complete_verified_runbook(&tx, &mut pending, &run, &task, false)?;
        stage_task_board_change(&mut pending, &tx, task_id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(run)
    }
}
