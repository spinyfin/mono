//! `GetReviewGuideSummary` / `GetReviewGuideContent` / `RetryReviewGuide` RPC
//! handlers. Modeled on `app::projects::handle_resolve_project_design_doc`
//! (summary/content query shape) and `app::proposals::handle_submit_proposal`
//! (idempotent retry shape). See
//! `tools/boss/docs/designs/automatic-pr-review-guides.md`.

use super::*;

impl ServerState {
    /// Summary of the startup review-guide re-enqueue pass for the health
    /// and `bossctl live-status debug` reports; `None` when it re-enqueued
    /// nothing.
    pub(super) fn review_guide_reenqueue_summary(&self) -> Option<boss_protocol::ReviewGuideReenqueueSummary> {
        let report = self.review_guide_reenqueue.read().ok()?;
        let report = report.as_ref().filter(|report| !report.reenqueued.is_empty())?;
        Some(boss_protocol::ReviewGuideReenqueueSummary {
            build: report.build.clone(),
            count: report.reenqueued.len(),
            pr_urls: report.reenqueued.iter().map(|g| g.pr_url.clone()).collect(),
        })
    }

    /// Startup: re-enqueue review guides that failed before start on an
    /// earlier build (see
    /// [`boss_work_db::WorkDb::reenqueue_pre_start_failed_review_guides`]),
    /// and report what was done in one log line, one audit record and the
    /// health reports. Failures are logged, never fatal.
    pub(super) fn reenqueue_pre_start_failed_review_guides(&self, pr_checker: &dyn boss_work_db::PrStateChecker) {
        let build = boss_engine_runtime::build_info::build_identity();
        let report = match self.work_db.reenqueue_pre_start_failed_review_guides(build, pr_checker) {
            Ok(report) => report,
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "engine startup: review-guide re-enqueue after a build change failed"
                );
                return;
            }
        };
        if !report.reenqueued.is_empty() {
            let pr_urls: Vec<&str> = report.reenqueued.iter().map(|g| g.pr_url.as_str()).collect();
            tracing::info!(
                build,
                count = pr_urls.len(),
                prs = ?pr_urls,
                "engine startup: re-enqueued review guides that failed before start on an earlier build",
            );
            boss_engine_runtime::audit::record_event(
                "review_guide_reenqueue",
                &serde_json::json!({ "build": build, "count": pr_urls.len(), "prs": pr_urls }),
            );
        }
        if let Ok(mut slot) = self.review_guide_reenqueue.write() {
            *slot = Some(report);
        }
    }
}

pub(super) async fn handle_generate_review_guide(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::GenerateReviewGuide {
        root_task_id,
        idempotency_token,
        on_open,
    } = req
    else {
        unreachable!()
    };
    let result = generate_review_guide(&ctx, &root_task_id, idempotency_token.as_deref(), on_open).await;
    match result {
        Ok((resolved_root_id, outcome)) => {
            boss_engine_completion::execution_publisher::notify_review_guide_changed(
                &ctx.work_db,
                &ctx.server_state.publisher,
                &resolved_root_id,
                "review_guide_generation_queued",
            )
            .await;
            // Persist queue intent before notifying the scheduler.
            ctx.server_state.publisher.kick_scheduler();
            let (attempt, already_requested) = match outcome {
                boss_work_db::RetryReviewGuideOutcome::Created(attempt) => (attempt, false),
                boss_work_db::RetryReviewGuideOutcome::AlreadyRequested(attempt) => (attempt, true),
                boss_work_db::RetryReviewGuideOutcome::NoComparison => unreachable!(),
            };
            send_response(
                &ctx.sink,
                &ctx.request_id,
                FrontendEvent::ReviewGuideRetryQueued {
                    // Echo the requested card so its in-flight guard clears even
                    // when it was a revision resolved to a different chain root.
                    root_task_id,
                    attempt: wire_attempt(attempt),
                    already_requested,
                },
            );
        }
        Err(error) => match error.downcast_ref::<ReviewGuideIneligible>() {
            Some(ineligible) => send_response(
                &ctx.sink,
                &ctx.request_id,
                FrontendEvent::ReviewGuideGenerationRefused {
                    root_task_id: ineligible.root_task_id.clone(),
                    reason: boss_protocol::ReviewGuideIneligibleReason::DocOnly,
                    message: ineligible.to_string(),
                },
            ),
            None => send_work_error(&ctx.sink, &ctx.request_id, &error),
        },
    }
}

/// A document PR whose automatic skip has not been explicitly overridden.
/// The typed refusal keeps opening a skipped guide from scheduling work.
#[derive(Debug)]
struct ReviewGuideIneligible {
    root_task_id: String,
}

impl std::fmt::Display for ReviewGuideIneligible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(boss_work_db::DOC_ONLY_GUIDE_SKIP_REASON)
    }
}

impl std::error::Error for ReviewGuideIneligible {}

async fn recapture_review_guide_source(
    db: &boss_work_db::WorkDb,
    server_state: &ServerState,
    task_id: &str,
) -> anyhow::Result<()> {
    let root_id = {
        let conn = db.connect()?;
        boss_work_db::chain_root(&conn, task_id)?
    };
    let task = match db.get_work_item(&root_id)? {
        boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task,
        _ => anyhow::bail!("review guides require a task with a PR"),
    };
    let pr_url = task
        .pr_url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("work item has no PR URL; cannot recapture review guide sources"))?;
    server_state
        .completion_handler
        .capture_review_guide_source_manually(&root_id, pr_url)
        .await
}

/// How a requested attempt runs: one model call when the family is treated in
/// `review_guide_single_call` (`model` is then the resolved model), otherwise
/// an agent session.
fn guide_runner<'a>(
    model: Option<&'a str>,
    flags: &boss_feature_flags::FeatureFlagsStore,
) -> boss_work_db::GuideRunner<'a> {
    match model {
        Some(model) => boss_work_db::GuideRunner::SingleCall {
            model,
            prompt_version: boss_review_guide::GuideFormat::from_flag(
                flags.is_enabled(boss_feature_flags::REVIEW_GUIDE_CONCISE_FORMAT_FLAG),
            )
            .single_call_prompt_version(),
        },
        None => boss_work_db::GuideRunner::AgentSession,
    }
}

async fn generate_review_guide(
    ctx: &Dispatch,
    task_id: &str,
    idempotency_token: Option<&str>,
    on_open: bool,
) -> anyhow::Result<(String, boss_work_db::RetryReviewGuideOutcome)> {
    let opened_at = ctx.server_state.completion_handler.review_guide_wait_now();
    let db = &ctx.work_db;
    let root_id = {
        let conn = db.connect()?;
        boss_work_db::chain_root(&conn, task_id)?
    };
    let task = match db.get_work_item(&root_id)? {
        boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task,
        _ => anyhow::bail!("review guides require a task with a PR"),
    };
    let pr_url = task
        .pr_url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("work item has no PR URL; cannot generate a review guide"))?;
    anyhow::ensure!(
        db.resolve_repo_for_task(&root_id)?
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty()),
        "work item has no repository remote; cannot generate a review guide"
    );
    // A person opening a guide counts as a review-guide open. The comparison
    // selected by capture decides currentness.
    if on_open
        && db
            .get_pr_review_guide_summary_for_root(&root_id)?
            .is_some_and(|s| s.lifecycle == "failed")
    {
        record_review_guide_open(&ctx.server_state, db.review_guide_is_current(&root_id)?);
        anyhow::bail!("review guide failed; use Retry to request another attempt");
    }
    let capture = ctx
        .server_state
        .completion_handler
        .capture_review_guide_source_manually(&root_id, pr_url)
        .await;
    if on_open {
        let current = capture.is_ok() && db.review_guide_is_current(&root_id)?;
        record_review_guide_open(&ctx.server_state, current);
    }
    capture?;
    // Opening a skipped guide never overrides the automatic rule. Only an
    // explicit Generate action may do so, with a runtime emergency off switch.
    if db.review_guide_root_is_doc_only(task_id)?
        && (on_open
            || !ctx
                .server_state
                .feature_flags
                .is_enabled("review_guide_manual_skip_override"))
    {
        return Err(ReviewGuideIneligible {
            // Echo the requested card so a caller that asked through a
            // revision id can still clear that card's in-flight state.
            root_task_id: task_id.to_owned(),
        }
        .into());
    }
    if on_open && db.review_guide_is_current(&root_id)? {
        let summary = db
            .get_pr_review_guide_summary_for_root(&root_id)?
            .ok_or_else(|| anyhow::anyhow!("current review guide series disappeared"))?;
        let version = db
            .get_pr_review_guide_version(
                summary
                    .readable_version_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("current review guide has no readable version"))?,
            )?
            .ok_or_else(|| anyhow::anyhow!("current review guide version disappeared"))?;
        let attempt = db
            .get_pr_review_guide_attempt(&version.attempt_id)?
            .ok_or_else(|| anyhow::anyhow!("current review guide attempt disappeared"))?;
        return Ok((
            root_id,
            boss_work_db::RetryReviewGuideOutcome::AlreadyRequested(attempt),
        ));
    }
    // A family treated in `review_guide_single_call` gets a direct model call
    // in place of an agent session; the runner picks the attempt up below.
    let single_call_model = boss_engine_completion::review_guide_single_call::single_call_model(
        db,
        &ctx.server_state.feature_flags,
        &root_id,
    );
    let outcome = db.generate_pr_review_guide_on(
        &root_id,
        pr_url,
        idempotency_token,
        guide_runner(single_call_model.as_deref(), &ctx.server_state.feature_flags),
    )?;
    if single_call_model.is_some() {
        ctx.server_state.completion_handler.run_pending_single_call_guides();
    }
    anyhow::ensure!(
        !matches!(outcome, boss_work_db::RetryReviewGuideOutcome::NoComparison),
        "source capture did not select a comparison; cannot generate a review guide"
    );
    if on_open
        && let boss_work_db::RetryReviewGuideOutcome::Created(attempt)
        | boss_work_db::RetryReviewGuideOutcome::AlreadyRequested(attempt) = &outcome
    {
        ctx.server_state
            .completion_handler
            .record_review_guide_wait(attempt, opened_at);
    }
    Ok((root_id, outcome))
}

pub(super) async fn handle_get_review_guide_summary(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetReviewGuideSummary {
        root_task_id,
        series_id,
    } = req
    else {
        unreachable!()
    };
    match work_db.lookup_review_guide_summary(&root_task_id, series_id.as_deref()) {
        Ok(snapshot) => {
            let summary = snapshot.summary.map(|summary| {
                let mut wire = boss_work_db::to_wire_review_guide_summary(summary);
                wire.findings = snapshot.findings;
                wire
            });
            send_response(&sink, &request_id, FrontendEvent::ReviewGuideSummary { summary });
        }
        Err(boss_work_db::ReviewGuideLookupError::NotFound) => {
            send_response(&sink, &request_id, FrontendEvent::ReviewGuideSummary { summary: None });
        }
        Err(boss_work_db::ReviewGuideLookupError::Storage(err)) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub(super) async fn handle_get_review_guide_content(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetReviewGuideContent { version_id, on_open } = req else {
        unreachable!()
    };
    match work_db.get_pr_review_guide_version(&version_id) {
        Ok(version) => {
            if on_open
                && let Some(version) = &version
                && let Ok(Some(root_task_id)) = work_db.root_task_id_for_review_guide_series(&version.series_id)
            {
                let current = work_db.review_guide_is_current(&root_task_id).unwrap_or(false);
                let pr_url = work_db
                    .get_pr_review_guide_summary_for_root(&root_task_id)
                    .ok()
                    .flatten()
                    .map(|s| s.canonical_pr_url);
                record_review_guide_opened(
                    &server_state,
                    &ReviewGuideOpenObservation::for_version(&work_db, root_task_id, version, current, pr_url),
                );
            }
            send_response(
                &sink,
                &request_id,
                FrontendEvent::ReviewGuideContent {
                    version_id,
                    content: version.map(wire_version),
                },
            )
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

/// Counter of every person-opened review guide.
pub(crate) const REVIEW_GUIDE_OPENS_METRIC: &str = "review_guide.opens";
/// Counter of opens that found no current guide for the PR's comparison.
pub(crate) const REVIEW_GUIDE_OPENS_WITHOUT_GUIDE_METRIC: &str = "review_guide.opens_without_current_guide";

/// Identities the open metric and viewed-audit row need.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct ReviewGuideOpenObservation {
    pub found_current_guide: bool,
    pub root_task_id: String,
    pub version_id: String,
    pub series_id: String,
    pub comparison_id: String,
    pub pr_url: Option<String>,
    pub head_sha: Option<String>,
}

impl ReviewGuideOpenObservation {
    /// Observation for one opened `version`. The head commit comes from the
    /// version's comparison row, which both the Mac content handler and the
    /// phone `GetReviewGuide` path read the same way.
    pub(crate) fn for_version(
        work_db: &boss_work_db::WorkDb,
        root_task_id: String,
        version: &boss_work_db::PrReviewGuideVersion,
        found_current_guide: bool,
        pr_url: Option<String>,
    ) -> Self {
        let head_sha = work_db
            .review_guide_comparison_head_sha(&version.comparison_id)
            .ok()
            .flatten();
        Self {
            found_current_guide,
            root_task_id,
            version_id: version.id.clone(),
            series_id: version.series_id.clone(),
            comparison_id: version.comparison_id.clone(),
            pr_url: pr_url.filter(|url| !url.is_empty()),
            head_sha,
        }
    }
}

/// Count one person-opened review guide, and one that found no current guide
/// when `found_current_guide` is false.
pub(crate) fn record_review_guide_open(server_state: &ServerState, found_current_guide: bool) {
    count_review_guide_open(&server_state.metrics, found_current_guide);
}

/// Metric plus viewed audit (gated on `work_item_history_rpc`) for one open.
/// Used by the Mac content handler and the phone `GetReviewGuide` path.
pub(crate) fn record_review_guide_opened(server_state: &ServerState, observation: &ReviewGuideOpenObservation) {
    record_review_guide_open(server_state, observation.found_current_guide);
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::WORK_ITEM_HISTORY_RPC_FLAG)
    {
        return;
    }
    if let Err(err) = server_state.work_db.record_review_guide_viewed(
        &boss_work_db::ReviewGuideViewedObservation::builder()
            .root_task_id(&observation.root_task_id)
            .version_id(&observation.version_id)
            .series_id(&observation.series_id)
            .comparison_id(&observation.comparison_id)
            .maybe_pr_url(observation.pr_url.as_deref())
            .maybe_head_sha(observation.head_sha.as_deref())
            .actor("human")
            .build(),
    ) {
        tracing::warn!(
            ?err,
            root_task_id = %observation.root_task_id,
            version_id = %observation.version_id,
            "failed to record review_guide_viewed audit row"
        );
    }
}

fn count_review_guide_open(metrics: &boss_metrics::Registry, found_current_guide: bool) {
    metrics.counter_inc_by_dynamic(REVIEW_GUIDE_OPENS_METRIC, "Review guides a person opened.", 1);
    if !found_current_guide {
        metrics.counter_inc_by_dynamic(
            REVIEW_GUIDE_OPENS_WITHOUT_GUIDE_METRIC,
            "Review-guide opens that found no current guide for the PR's comparison.",
            1,
        );
    }
}

pub(super) async fn handle_retry_review_guide(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::RetryReviewGuide {
        root_task_id,
        idempotency_token,
    } = req
    else {
        unreachable!()
    };
    // A failed source capture left the series on the old head. Retry first runs
    // the same fresh pinned-source capture as Generate, then re-admits the
    // update from the published version (the revision head is already recorded).
    let recapture = match work_db.pr_review_guide_capture_error_for_root(&root_task_id) {
        Ok(Some(_)) => recapture_review_guide_source(&work_db, &server_state, &root_task_id).await,
        Ok(None) => Ok(()),
        Err(err) => Err(err),
    };
    if let Err(err) = recapture {
        send_work_error(&sink, &request_id, &err);
        return;
    }
    let single_call_model = boss_engine_completion::review_guide_single_call::single_call_model(
        &work_db,
        &server_state.feature_flags,
        &root_task_id,
    );
    let retried = work_db.retry_pr_review_guide_on(
        &root_task_id,
        idempotency_token.as_deref(),
        boss_review_guide::PROMPT_VERSION,
        guide_runner(single_call_model.as_deref(), &server_state.feature_flags),
    );
    if single_call_model.is_some() {
        server_state.completion_handler.run_pending_single_call_guides();
    }
    match retried {
        Ok(boss_work_db::RetryReviewGuideOutcome::Created(attempt)) => {
            boss_engine_completion::execution_publisher::notify_review_guide_changed(
                &work_db,
                &server_state.publisher,
                &root_task_id,
                "review_guide_retry_queued",
            )
            .await;
            // Persist queue intent before notifying the scheduler.
            server_state.publisher.kick_scheduler();
            send_response(
                &sink,
                &request_id,
                FrontendEvent::ReviewGuideRetryQueued {
                    root_task_id: root_task_id.clone(),
                    attempt: wire_attempt(attempt),
                    already_requested: false,
                },
            )
        }
        Ok(boss_work_db::RetryReviewGuideOutcome::AlreadyRequested(attempt)) => {
            server_state.publisher.kick_scheduler();
            send_response(
                &sink,
                &request_id,
                FrontendEvent::ReviewGuideRetryQueued {
                    root_task_id: root_task_id.clone(),
                    attempt: wire_attempt(attempt),
                    already_requested: true,
                },
            )
        }
        Ok(boss_work_db::RetryReviewGuideOutcome::NoComparison) => send_work_error(
            &sink,
            &request_id,
            "no source comparison has been captured for this PR yet; nothing to regenerate from",
        ),
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

fn wire_version(version: boss_work_db::PrReviewGuideVersion) -> boss_protocol::ReviewGuideVersion {
    boss_protocol::ReviewGuideVersion::builder()
        .id(version.id)
        .series_id(version.series_id)
        .comparison_id(version.comparison_id)
        .attempt_id(version.attempt_id)
        .markdown(version.markdown)
        .content_hash(version.content_hash)
        .prompt_version(version.prompt_version)
        .generated_at(version.generated_at)
        .build()
}

fn wire_attempt(attempt: boss_work_db::PrReviewGuideAttempt) -> boss_protocol::ReviewGuideAttempt {
    boss_protocol::ReviewGuideAttempt::builder()
        .id(attempt.id)
        .series_id(attempt.series_id)
        .comparison_id(attempt.comparison_id)
        .request_epoch(attempt.request_epoch)
        .status(attempt.status)
        .maybe_error(attempt.error)
        .maybe_provider_usage_json(attempt.provider_usage_json)
        .build()
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn startup_reenqueue_reports_only_admitted_guides() {
        use boss_engine_runtime::test_support::{seed_published_guide, seed_review_guide_series_for_pr};
        use boss_work_db::{FakePrStateChecker, PrOpenState};

        let (state, _dir) = crate::app::tests::test_server_state();
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        assert!(state.review_guide_reenqueue_summary().is_none());
        state.reenqueue_pre_start_failed_review_guides(&checker);
        assert!(state.review_guide_reenqueue_summary().is_none());

        let urls: Vec<String> = [9, 10]
            .map(|n| format!("https://github.com/acme/widget/pull/{n}"))
            .into();
        for (number, url) in [9, 10].into_iter().zip(&urls) {
            let (root, _) = seed_published_guide(&state.work_db, number);
            state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget.git' WHERE id = ?1",
                    [&root],
                )
                .unwrap();
            let (series, comparison) = seed_review_guide_series_for_pr(&state.work_db, &root, url, "base", "new-head");
            let attempt = state
                .work_db
                .create_pr_review_guide_attempt(&series, &comparison, "test")
                .unwrap();
            state
                .work_db
                .fail_pr_review_guide_attempt_pre_start(&attempt.id, "spawn refused")
                .unwrap();
            state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE pr_review_guide_attempts SET failed_by_build = 'older-build' WHERE id = ?1",
                    [&attempt.id],
                )
                .unwrap();
        }
        state.reenqueue_pre_start_failed_review_guides(&checker);
        let summary = state.review_guide_reenqueue_summary().unwrap();
        assert_eq!(summary.build, boss_engine_runtime::build_info::build_identity());
        assert_eq!(summary.count, 2);
        let mut actual_urls = summary.pr_urls;
        actual_urls.sort();
        let mut expected_urls = urls;
        expected_urls.sort();
        assert_eq!(actual_urls, expected_urls);
        state.reenqueue_pre_start_failed_review_guides(&checker);
        assert!(state.review_guide_reenqueue_summary().is_none());
    }

    #[test]
    fn attempt_diagnostics_preserve_native_usage() {
        let usage = r#"{"codex:rollout":{"total_token_usage":{"cached_input_tokens":8}}}"#;
        let attempt = boss_work_db::PrReviewGuideAttempt::builder()
            .id("attempt")
            .series_id("series")
            .comparison_id("comparison")
            .request_epoch(1)
            .ordinal(1)
            .status("succeeded")
            .prompt_version("test")
            .retries(0)
            .created_at("now")
            .provider_usage_json(usage)
            .build();
        let wire = super::wire_attempt(attempt);
        let encoded = serde_json::to_value(wire).unwrap();
        assert_eq!(encoded["provider_usage_json"], usage);
    }
}
