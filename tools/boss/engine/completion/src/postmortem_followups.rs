//! Records follow-up work a
//! `design_postmortem` review surfaces (project-postmortem scope addition,
//! 2026-07-20).
//!
//! Distinct from `attentions_detector::reconcile_task_followups`:
//! that path is best-effort and optional — an absent or malformed artifact
//! is a silent, expected no-op, and a hit creates a human-gated `followup`
//! attention item a person must promote into a task. This path is
//! mandatory and stronger. The operator's brief for this feature cited a
//! prior finding that free-text "filed as a follow-up" claims in worker PR
//! bodies had a 100% miss rate, because no engine write path ever actually
//! existed for them — the claim was always false. So here:
//!
//! - the postmortem worker's prompt (see
//!   `runner::compose_design_postmortem_directive`) requires writing a
//!   strict-schema JSON array to the engine-owned structured-output
//!   artifact, **even when empty** — omitting the file entirely is treated
//!   as an error, not as "no findings" (unlike the generic followups path,
//!   where an absent artifact is the normal case).
//! - a missing or malformed artifact is a real, operator-visible error
//!   (appended to the postmortem task's own description, the same
//!   mechanism `design_detector` uses for its own detector-miss notes) —
//!   never a silently dropped result.
//! - with `candidate_tasks` enabled, entries go through candidate intake and
//!   optionally background review; otherwise a hit creates real `project_task`
//!   rows directly in the same project,
//!   with normal (non-design-family) effort classification, rather than
//!   proposing them for a human to promote.
//!
//! Idempotency is a plain description marker on the postmortem task rather
//! than the create-time duplicate-name guard `CreateTaskInput` normally
//! relies on: a completion recheck / retry re-running this reconcile must
//! never double-file the same entries, and unlike the 60-second duplicate
//! window, a marker holds regardless of how much time passes between runs.

use boss_work_db::WorkDbTestCreators;
use std::path::Path;

use serde::Deserialize;

use boss_work_db::candidate_tasks::{CandidateIntake, CandidateIntakeOutcome};

use crate::work::{CREATED_VIA_ENGINE_AUTO, CreateTaskInput, WorkDb, WorkItem};

/// Prefix marker appended to a postmortem task's `description` once this
/// reconcile has run for it (successfully or with an error) — the
/// idempotency guard against re-processing the same postmortem twice.
pub use boss_engine_storage_values::audit_text::PROCESSED_MARKER;

/// One entry of the postmortem-followups JSON array. All three fields are
/// required (no `#[serde(default)]`): a genuinely strict schema is the
/// point — see the module doc's "100% miss rate" note on why a lenient,
/// easy-to-get-wrong format is exactly what this replaces.
#[derive(Debug, Clone, Deserialize)]
struct PostmortemFollowupEntry {
    name: String,
    description: String,
    evidence: String,
}

/// Outcome of one reconcile call, for logging and tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PostmortemFollowupsOutcome {
    /// Number of follow-up tasks created this call.
    pub tasks_created: usize,
    /// Number of entries stored as new or merged candidates.
    pub candidates_stored: usize,
    /// Artifact or candidate-intake failure, also recorded on the postmortem.
    pub error: Option<String>,
    /// `true` when a prior call already processed this postmortem and this
    /// call was skipped entirely (the idempotency guard fired).
    pub already_processed: bool,
}

/// Fired from `completion::finalize_pr_transition` when a
/// `design_postmortem` task's PR merges. See the module doc for the full
/// rationale.
pub async fn reconcile_postmortem_followups(
    work_db: &WorkDb,
    postmortem_task_id: &str,
    product_id: &str,
    project_id: &str,
    execution_id: &str,
    structured_output_dir: Option<&Path>,
    flags: &crate::feature_flags::FeatureFlagsStore,
) -> PostmortemFollowupsOutcome {
    let mut outcome = PostmortemFollowupsOutcome::default();

    let current_description = match work_db.get_work_item(postmortem_task_id) {
        Ok(WorkItem::Task(t)) | Ok(WorkItem::Chore(t)) => t.description,
        Ok(other) => {
            tracing::warn!(
                postmortem_task_id,
                work_item = ?other,
                "postmortem-followups: work item is not a task; skipping"
            );
            return outcome;
        }
        Err(err) => {
            tracing::warn!(
                postmortem_task_id,
                ?err,
                "postmortem-followups: failed to look up task; skipping"
            );
            return outcome;
        }
    };
    if current_description.contains(PROCESSED_MARKER) {
        outcome.already_processed = true;
        return outcome;
    }

    let entries = match read_artifact(structured_output_dir, execution_id) {
        Ok(entries) => entries,
        Err(reason) => {
            tracing::error!(
                postmortem_task_id,
                execution_id,
                reason,
                "postmortem-followups: failed to read/parse the required structured-output artifact",
            );
            let note = format!(
                "\n{PROCESSED_MARKER} ERROR: {reason} — uncompleted-work follow-up tasks were NOT \
                 auto-created for this postmortem. A human should re-check the review and file them \
                 manually.",
            );
            if let Err(err) = crate::reconcile_audit::append_description_line(work_db, postmortem_task_id, &note) {
                tracing::warn!(
                    postmortem_task_id,
                    ?err,
                    "postmortem-followups: failed to append error note"
                );
            }
            outcome.error = Some(reason);
            return outcome;
        }
    };

    let mut created_labels = Vec::new();
    let candidate_tasks = flags.is_enabled("candidate_tasks");
    for (index, entry) in entries.iter().enumerate() {
        let name = entry.name.trim();
        if name.is_empty() {
            tracing::warn!(
                postmortem_task_id,
                "postmortem-followups: skipping entry with empty name"
            );
            continue;
        }
        if candidate_tasks {
            let input = CandidateIntake::builder()
                .source_key(format!("postmortem:{postmortem_task_id}:{index}"))
                .work_item_id(postmortem_task_id)
                .name(name)
                .description(entry.description.trim())
                .rationale(entry.evidence.trim())
                .build();
            match work_db.intake_candidate_with_review(
                &input,
                flags.is_enabled("background_coordinator"),
                (!execution_id.is_empty()).then_some(execution_id),
            ) {
                Ok(CandidateIntakeOutcome::Created(id) | CandidateIntakeOutcome::Merged(id)) => {
                    outcome.candidates_stored += 1;
                    created_labels.push(id);
                }
                Ok(CandidateIntakeOutcome::DuplicateTask(id) | CandidateIntakeOutcome::PreviouslyRejected(id)) => {
                    tracing::info!(
                        postmortem_task_id,
                        name,
                        matched_id = id,
                        "postmortem-followups: duplicate skipped"
                    );
                }
                Err(err) => {
                    outcome.error = Some(format!("candidate intake failed: {err}"));
                    tracing::warn!(
                        postmortem_task_id,
                        name,
                        ?err,
                        "postmortem-followups: candidate intake failed"
                    );
                }
            }
            continue;
        }
        let description = format!(
            "{}\n\nEvidence: {}\n\nSurfaced by a design postmortem review; this task was auto-created by the \
             engine, not filed by the reviewing worker directly.",
            entry.description.trim(),
            entry.evidence.trim(),
        );
        match work_db.create_task_for_trigger(
            CreateTaskInput::builder()
                .product_id(product_id)
                .project_id(project_id)
                .name(name)
                .description(description)
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
            boss_protocol::CreationTrigger::PostmortemFollowup {
                postmortem_task_id: postmortem_task_id.to_owned(),
                project_id: project_id.to_owned(),
            },
        ) {
            Ok(task) => {
                outcome.tasks_created += 1;
                created_labels.push(task.short_label());
            }
            Err(err) => {
                tracing::warn!(
                    postmortem_task_id,
                    name,
                    ?err,
                    "postmortem-followups: failed to create follow-up task"
                );
            }
        }
    }

    let summary = if entries.is_empty() {
        format!("\n{PROCESSED_MARKER} review surfaced no uncompleted work.")
    } else if candidate_tasks {
        format!(
            "\n{PROCESSED_MARKER} stored {} follow-up candidate(s): {}{}",
            outcome.candidates_stored,
            created_labels.join(", "),
            outcome
                .error
                .as_ref()
                .map(|error| format!("; ERROR: {error}"))
                .unwrap_or_default(),
        )
    } else {
        format!(
            "\n{PROCESSED_MARKER} created {} follow-up task(s): {}",
            outcome.tasks_created,
            created_labels.join(", "),
        )
    };
    if let Err(err) = crate::reconcile_audit::append_description_line(work_db, postmortem_task_id, &summary) {
        tracing::warn!(
            postmortem_task_id,
            ?err,
            "postmortem-followups: failed to append summary note"
        );
    }

    tracing::info!(
        postmortem_task_id,
        execution_id,
        tasks_created = outcome.tasks_created,
        "postmortem-followups: reconcile complete",
    );
    outcome
}

/// Read + strictly validate the structured-output artifact as a
/// `Vec<PostmortemFollowupEntry>`. Every failure mode returns `Err` with an
/// operator-readable reason — there is no "absent means no findings"
/// fallback here, unlike the generic followups artifact reader.
fn read_artifact(dir: Option<&Path>, execution_id: &str) -> Result<Vec<PostmortemFollowupEntry>, String> {
    let dir = dir.ok_or_else(|| "no structured-output directory configured on this engine".to_owned())?;
    let raw = crate::structured_output::read(
        dir,
        execution_id,
        crate::structured_output::StructuredOutputKind::PostmortemFollowups,
    )
    .ok_or_else(|| {
        "no structured-output artifact was written — the postmortem worker must always write one, \
         an empty array `[]` if it found no uncompleted work"
            .to_owned()
    })?;
    serde_json::from_str::<Vec<PostmortemFollowupEntry>>(&raw).map_err(|e| {
        format!("structured-output artifact is not a valid JSON array of {{name, description, evidence}} objects: {e}")
    })
}

#[cfg(test)]
#[path = "tests/postmortem_followups.rs"]
mod tests;
