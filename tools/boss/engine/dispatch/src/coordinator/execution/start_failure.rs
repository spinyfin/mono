//! Pre-start failure recording, ended-PR review positioning checks, and
//! requested-host pre-start cancellation.

use super::*;

/// Cube's structured `pr_state` on a positioning refusal, mapped to the
/// work-db open-state enum. `None` when the error is not a Cube refusal or
/// the envelope omitted / did not name a non-open PR.
pub(crate) fn ended_pr_state_from_error(error: &anyhow::Error) -> Option<boss_work_db::PrOpenState> {
    error
        .downcast_ref::<boss_host_execution::cube::CubeCliError>()
        .and_then(|cube_err| cube_err.refused_non_open_pr_state())
        .map(|state| match state {
            boss_host_execution::cube::RefusedPrState::Merged => boss_work_db::PrOpenState::Merged,
            boss_host_execution::cube::RefusedPrState::Closed => boss_work_db::PrOpenState::ClosedUnmerged,
        })
}

impl ExecutionCoordinator {
    /// Kill switch for quiet retirement of pre-merge reviews whose PR has
    /// already merged or closed. Matches `ended_pr_review_recovery` in
    /// `boss-feature-flags`. Test publishers report false unless they enable it.
    pub(crate) fn ended_pr_review_recovery_enabled(&self) -> bool {
        self.publisher
            .feature_flag_enabled(boss_feature_flags::ENDED_PR_REVIEW_RECOVERY_FLAG)
    }

    pub(super) async fn ended_pr_for_refused_review(
        &self,
        execution: &WorkExecution,
        work_item: &WorkItem,
        error: &anyhow::Error,
    ) -> Option<(String, boss_work_db::PrOpenState)> {
        if execution.kind != ExecutionKind::PrReview {
            return None;
        }
        let cube_error = error.downcast_ref::<boss_host_execution::cube::CubeCliError>()?;
        if !cube_error.positioning_refused() {
            return None;
        }
        let pr_url = self
            .work_db
            .pr_url_for_review(work_item)
            .or_else(|| execution.pr_url.clone().filter(|url| !url.trim().is_empty()))?;
        if let Some(open_state) = ended_pr_state_from_error(error) {
            return Some((pr_url, open_state));
        }
        match self.work_db.inspect_review_pr_open_state(&pr_url).await {
            Ok(state @ (boss_work_db::PrOpenState::Merged | boss_work_db::PrOpenState::ClosedUnmerged)) => {
                Some((pr_url, state))
            }
            Ok(boss_work_db::PrOpenState::Open) | Err(_) => None,
        }
    }

    /// Record a pre-start failure and either schedule an automatic retry
    /// or surface a permanent failure to the operator.
    ///
    /// Safe-to-retry stages (no worker side effects yet):
    /// `cube_repo_ensure`, `workspace_lease`, `change_create`,
    /// `run_start` (DB-only failure, transaction rolled back).
    ///
    /// Do NOT call this for post-`run_started` failures — those require
    /// `finish_execution_run`.
    pub(crate) async fn record_start_failure(
        &self,
        coordinator: Arc<ExecutionCoordinator>,
        execution: &WorkExecution,
        worker_id: &str,
        cube_repo_id: Option<&str>,
        // (attention_kind, attention_title) — bundled to keep the
        // parameter count under clippy::too_many_arguments.
        attention: (&str, &str),
        error: &anyhow::Error,
    ) -> Result<()> {
        let positioning_refused = attention.0 == "cube_workspace_positioning_failed"
            && error
                .downcast_ref::<boss_host_execution::cube::CubeCliError>()
                .is_some_and(|error| error.positioning_refused());
        let (attention_kind, attention_title) = if positioning_refused {
            (
                crate::work::WORKSPACE_POSITIONING_REFUSED,
                "Workspace blocked: positioning refused",
            )
        } else {
            attention
        };
        let error_text = format!("{error:#}");
        // Cube's own message, without its JSON envelope, for the label and the attention body.
        let refusal_message = error
            .downcast_ref::<boss_host_execution::cube::CubeCliError>()
            .and_then(|error| error.refusal_message())
            .unwrap_or_else(|| error_text.clone());
        // A typed Cube failure during preparation cannot be repaired by
        // replacing the conflict revision. Preserve it on the owning attempt.
        let conflict_workspace = if matches!(
            attention.0,
            "cube_workspace_positioning_failed" | "cube_workspace_lease_failed"
        ) && error.is::<crate::cube_commands::CubeCliError>()
        {
            self.work_db
                .conflict_resolution_for_revision(&execution.work_item_id)?
                .filter(|attempt| {
                    matches!(attempt.status.as_str(), "pending" | "running")
                        || boss_work_db::conflict_workspace_failed(attempt)
                })
        } else {
            None
        };
        // A non-retryable positioning failure fails the attempt
        // at once. A lease-stage Cube error can be transient (unreachable
        // remote, clone or fetch failure), so it follows the ordinary retry
        // schedule and fails the attempt only on the final failure. Either way
        // the attempt fails before the execution failure commits, so no
        // detection pass can observe the dead revision while its attempt still
        // looks live.
        let positioning = attention.0 == "cube_workspace_positioning_failed"
            && error
                .downcast_ref::<crate::cube_commands::CubeCliError>()
                .is_some_and(|error| !error.retryable());
        let final_failure = execution.pre_start_failure_count >= self.pre_start_retry_delays.len() as i64;
        if let Some(attempt) = &conflict_workspace
            && (positioning || final_failure)
        {
            let host = self.work_db.execution_host_id(&execution.id).ok().flatten();
            self.work_db.fail_conflict_workspace_on_host(
                &attempt.id,
                if positioning_refused {
                    &refusal_message
                } else {
                    &error_text
                },
                host.as_deref(),
            )?;
        }
        // A structured refusal never retries: its hold has its own recheck sweep.
        let retry_delays: &[std::time::Duration] =
            if positioning_refused || (conflict_workspace.is_some() && positioning) {
                &[]
            } else {
                &self.pre_start_retry_delays
            };
        let transition = if positioning_refused {
            self.work_db.record_workspace_positioning_refusal(
                &execution.id,
                worker_id,
                cube_repo_id,
                &error_text,
                &refusal_message,
            )
        } else {
            self.work_db.record_pre_start_failure_on_workspace(
                &execution.id,
                worker_id,
                cube_repo_id,
                execution.cube_workspace_id.as_deref(),
                &error_text,
                retry_delays,
            )
        };
        let (execution, run, outcome) = match transition {
            Ok(recorded) => recorded,
            Err(bookkeeping_error) => {
                let mut event = DispatchEvent::new(Stage::PreStartFailure, DispatchOutcome::Error, &execution.id)
                    .with_work_item(&execution.work_item_id)
                    .with_worker(worker_id)
                    .with_error(error)
                    .with_details(serde_json::json!({
                        "reason": attention_kind,
                        "will_retry": false,
                        "bookkeeping_error": format!("{bookkeeping_error:#}"),
                    }));
                if let Some(repo_id) = cube_repo_id {
                    event = event.with_cube_repo(repo_id);
                }
                self.dispatch_events.emit(event).await;
                return Err(bookkeeping_error.context(PreStartFailureReported));
            }
        };

        // The tracing log alone is not enough: `bossctl dispatch diagnose`
        // and the stage-stalled detector read the dispatch event stream, and
        // without an `error` record here a failed pre-start stage looks like
        // a timeline that simply stopped (and then trips `stage_stalled`).
        // Emitted for every failure, retried or not; the error outcome is
        // what makes the stage terminal on the timeline.
        let will_retry = matches!(outcome, PreStartFailureOutcome::Retry { .. });
        let mut failure_event = DispatchEvent::new(Stage::PreStartFailure, DispatchOutcome::Error, &execution.id)
            .with_work_item(&execution.work_item_id)
            .with_worker(worker_id)
            .with_error(error);
        if let Some(repo_id) = cube_repo_id {
            failure_event = failure_event.with_cube_repo(repo_id);
        }
        let retry_delay_secs = match &outcome {
            PreStartFailureOutcome::Retry { delay } => Some(delay.as_secs()),
            PreStartFailureOutcome::PermanentFail => None,
        };
        self.dispatch_events
            .emit(failure_event.with_details(serde_json::json!({
                "reason": attention_kind,
                "pre_start_failure_count": execution.pre_start_failure_count,
                "will_retry": will_retry,
                "decision": if positioning_refused { "blocked" } else if will_retry { "retry" } else { "permanent" },
                "attempt": execution.pre_start_failure_count,
                "max_attempts": retry_delays.len() + 1,
                "attention_kind": attention_kind,
                "retry_delay_secs": retry_delay_secs,
            })))
            .await;

        match outcome {
            PreStartFailureOutcome::Retry { delay } => {
                // Intermediate retries do not insert a work_runs row — retry
                // state lives on the execution (`pre_start_failure_count` /
                // `dispatch_not_before`). See `record_pre_start_failure`.
                tracing::info!(
                    execution_id = %execution.id,
                    worker_id,
                    pre_start_failure_count = execution.pre_start_failure_count,
                    max_retries = self.pre_start_retry_delays.len(),
                    delay_secs = delay.as_secs(),
                    "pre-start failure will retry after backoff"
                );
                // After the backoff window expires, promote the execution
                // back into the ready queue and wake the scheduler. Until
                // then `dispatch_not_before` keeps it invisible to
                // `list_ready_executions`.
                boss_task_scope::spawn(async move {
                    tokio::time::sleep(delay).await;
                    coordinator.kick();
                });
            }
            PreStartFailureOutcome::PermanentFail => {
                if let Some(attempt) = &conflict_workspace {
                    for item in [&attempt.work_item_id, &execution.work_item_id] {
                        self.publisher
                            .publish_work_item_changed(&attempt.product_id, item, "conflict_workspace_failed")
                            .await;
                    }
                }
                self.surface_permanent_start_failure(PermanentStartFailure {
                    execution: &execution,
                    run: run.as_ref(),
                    worker_id,
                    failure: StartFailureDetail {
                        error,
                        error_text: &error_text,
                        refusal_message: &refusal_message,
                        positioning_refused,
                    },
                    attention: StartFailureAttention {
                        kind: attention_kind,
                        suppress: conflict_workspace.is_some(),
                        title: attention_title,
                        body: None,
                    },
                })
                .await;
            }
        }
        Ok(())
    }

    /// A recoverable pre-start failure (host adapter build, `cube repo
    /// ensure`, workspace lease, cube change create, ...) on an execution
    /// with a request-scoped `--host` constraint must not fall through to
    /// [`Self::record_start_failure`]'s ordinary retry: a retry re-enters
    /// host selection, and by then this constraint may already be the
    /// last thing standing between "runs on the explicitly requested host"
    /// and "runs on any eligible host with no notice" — exactly the
    /// silent-misplacement class `--host` exists to eliminate. Cancel the
    /// execution instead (leaving no residue queued behind an unpinned
    /// retry) and drop the constraint, matching how the ineligible-host
    /// case in [`Self::schedule_execution`] already behaves.
    pub(super) async fn cancel_requested_host_pre_start_failure(
        &self,
        execution: &WorkExecution,
        stage: &str,
        err: &anyhow::Error,
    ) {
        // Not retried, but must still be reported: a `--host` pre-start
        // failure never reaches `record_start_failure`'s permanent-failure
        // path, so without this a requested-host dispatch can
        // silently disappear as a `cancelled` row with no attention item —
        // exactly the case an SSH-unreachable remote host hits. The dispatch
        // event stream gets the same record as an ordinary pre-start failure,
        // so the failed stage is terminal on the timeline.
        self.dispatch_events
            .emit(
                DispatchEvent::new(Stage::PreStartFailure, DispatchOutcome::Error, &execution.id)
                    .with_work_item(&execution.work_item_id)
                    .with_error(err)
                    .with_details(serde_json::json!({
                        "reason": "requested_host_dispatch_failed",
                        "failed_step": stage,
                        "will_retry": false,
                    })),
            )
            .await;
        let attention_body = format!(
            "Execution `{execution_id}` (requested host) failed during `{stage}` and was \
             cancelled rather than retried, so the `--host` constraint is not silently \
             dropped.\n\n\
             **Error:** {err:#}\n\n\
             Inspect `dispatch-events/executions/{execution_id}/dispatch.jsonl` \
             for the full stage timeline.",
            execution_id = execution.id,
        );
        if let Err(attention_err) = self.work_db.create_attention_item(CreateAttentionItemInput {
            execution_id: Some(execution.id.clone()),
            work_item_id: None,
            kind: "requested_host_dispatch_failed".to_owned(),
            status: None,
            title: "Requested-host dispatch failed".to_owned(),
            body_markdown: attention_body,
            resolved_at: None,
        }) {
            tracing::error!(
                ?attention_err,
                execution_id = %execution.id,
                "failed to record attention item for requested-host pre-start failure",
            );
        }

        match self.work_db.cancel_execution_with(
            &execution.id,
            CancelExecutionOpts {
                reason: Some(format!("requested host dispatch failed during {stage}: {err:#}")),
                queued_only: true,
                record_failure_reason: true,
                ..CancelExecutionOpts::default()
            },
        ) {
            Ok(cancelled) => {
                self.take_requested_host(&execution.id);
                self.notify_review_guide_pre_start_failure(&cancelled);
            }
            Err(cancel_err) => {
                // The cancel is what makes this row terminal. If it failed,
                // the row is still `ready` and will be drained again — keep
                // the constraint in place so the retry is refused for the
                // same requested host instead of landing unpinned.
                tracing::warn!(
                    execution_id = %execution.id,
                    stage,
                    error = %format!("{cancel_err:#}"),
                    "failed to cancel requested-host execution after a pre-start failure; \
                     leaving the --host constraint in place so a retry cannot land unpinned",
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ended_pr_state_from_error;

    fn cube_error(stderr: &str) -> anyhow::Error {
        crate::cube_commands::CubeCliError {
            host: "local".into(),
            exit_code: Some(2),
            stderr: stderr.into(),
            stdout: String::new(),
        }
        .into()
    }

    #[test]
    fn ended_pr_state_from_error_maps_merged_and_closed() {
        let merged = r#"{"error":"PR 7 is MERGED","error_kind":"workspace_positioning_refused","retryable":false,"pr_state":"MERGED"}"#;
        assert_eq!(
            ended_pr_state_from_error(&cube_error(merged)),
            Some(boss_work_db::PrOpenState::Merged)
        );
        let closed = r#"{"error":"PR 7 is CLOSED","error_kind":"workspace_positioning_refused","retryable":false,"pr_state":"CLOSED"}"#;
        assert_eq!(
            ended_pr_state_from_error(&cube_error(closed)),
            Some(boss_work_db::PrOpenState::ClosedUnmerged)
        );
        let open_refusal =
            r#"{"error":"unpublished content","error_kind":"workspace_positioning_refused","retryable":false}"#;
        assert_eq!(ended_pr_state_from_error(&cube_error(open_refusal)), None);
        assert_eq!(ended_pr_state_from_error(&anyhow::anyhow!("not a cube error")), None);
    }
}
