//! Finite merge-poller passes shared by its scheduler and fixture driver.
use super::*;

#[derive(Clone)]
pub(super) enum PollRequest {
    Full,
    Adaptive(Vec<String>),
    Requested(Option<Event>, Vec<String>),
    Trunk,
}

pub(super) enum PollResult {
    Full(Instant, Option<Vec<PollObservation>>),
    Adaptive(Option<(SweepOutcome, Vec<PollObservation>)>),
    Requested(bool, Option<Vec<PollObservation>>),
    Trunk,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct PollCallbacks<C> {
    pub work_db: Arc<WorkDb>,
    pub probe: Arc<dyn MergeProbe>,
    pub publisher: Arc<dyn ExecutionPublisher>,
    pub services: LoopServices<C>,
    pub interval: Duration,
    pub metrics: Arc<Registry>,
    pub pass_state: PassState,
    pub trunk_probe: tokio::sync::Mutex<crate::trunk_queue_poller::TrunkQueueProbe>,
}

impl<C: CompletionRequests> PollCallbacks<C> {
    // Box the large reconciliation operations below so constructing a registered
    // pass does not copy their state machines through the callback stack.
    pub async fn run(&self, request: PollRequest) -> PollResult {
        crate::merge_queue::DEQUEUE_RUNNER
            .scope(self.services.dequeue_runner.clone(), self.run_scoped(request))
            .await
    }

    async fn run_scoped(&self, request: PollRequest) -> PollResult {
        let work_db = &self.work_db;
        let probe = &self.probe;
        let publisher = &self.publisher;
        let metrics = &self.metrics;
        let pass_state = &self.pass_state;
        let interval = self.interval;
        let budget = pass_budget(interval);
        let LoopServices {
            cube_client,
            completion_handler,
            host,
            active_products,
            detection_stall,
            trunk_queue_api,
            rate_limit_budget,
            pr_state_checker,
            ..
        } = &self.services;
        match request {
            PollRequest::Full => {
                gh_scope(callers::MERGE_POLLER_BUDGET_REFRESH, rate_limit_budget.refresh()).await;
                pass_state.set_active_products(active_products.active_product_ids().await);
                // Ahead of the pass so its stranded-attempt rescue never hands a
                // granted attempt to a worker without the coordinator's focus.
                crate::resume_reserved_coordinator_attempts(
                    work_db.as_ref(),
                    publisher.as_ref(),
                    pr_state_checker.as_ref(),
                )
                .await;
                // Scoped so every GitHub call this pass makes — including the
                // ones inside helpers the adaptive path also uses — is
                // attributed to the batched full sweep rather than blended
                // with the per-PR path below. The two have very different
                // per-point efficiency, and a single "merge_poller" bucket
                // would confirm whichever culprit you already suspected.
                let completed = run_pass_within_budget(
                    "full_sweep",
                    budget,
                    interval,
                    metrics,
                    pass_state.trace(),
                    gh_scope(
                        callers::MERGE_POLLER_SWEEP,
                        Box::pin(run_one_pass_tracked(
                            work_db.as_ref(),
                            probe.as_ref(),
                            publisher.as_ref(),
                            SweepHandlers {
                                cube_client: Some(cube_client.as_ref()),
                                completion_handler: Some(completion_handler.as_ref()),
                                host: Some(host.as_ref()),
                                parked_ids: None,
                            },
                            pass_state,
                            budget,
                        )),
                    ),
                )
                .await;
                let last_run_at = Instant::now();
                // An abandoned pass, or a pass that yielded at the open-walk
                // reserve with open PRs still unwalked, is a health signal: it
                // stays on the engine health report until a pass walks every
                // open candidate.
                record_pass_result(
                    detection_stall,
                    completed.is_some(),
                    &pass_state.trace().timings(),
                    budget,
                    boss_engine_utils::epoch_time::now_epoch_secs(),
                );
                let (outcome, observations) = match completed {
                    Some((outcome, observations)) => (outcome, Some(observations)),
                    None => (SweepOutcome::default(), None),
                };
                record_sweep_metrics(metrics, &outcome);
                if outcome.total_transitions() > 0 || outcome.pr_recheck_unresolved > 0 {
                    tracing::info!(
                        merged = outcome.merged,
                        conflict_flagged = outcome.conflict_flagged,
                        conflict_cleared = outcome.conflict_cleared,
                        ci_flagged = outcome.ci_flagged,
                        ci_cleared = outcome.ci_cleared,
                        pr_recheck_recovered = outcome.pr_recheck_recovered,
                        pr_recheck_unresolved = outcome.pr_recheck_unresolved,
                        merge_queue_rebounced = outcome.merge_queue_rebounced,
                        late_pr_recovered = outcome.late_pr_recovered,
                        revision_invalidated = outcome.revision_invalidated,
                        worker_stopped_on_review = outcome.worker_stopped_on_review,
                        comments_reopened = outcome.comments_reopened,
                        closed_unmerged = outcome.closed_unmerged,
                        orphaned_revisions_settled = outcome.orphaned_revisions_settled,
                        trunk_episodes_adopted = outcome.trunk_episodes_adopted,
                        "merge poller: sweep transitions",
                    );
                }

                PollResult::Full(last_run_at, observations)
            }
            PollRequest::Adaptive(due) => {
                let result = reconcile_batch_within_budget(
                    metrics,
                    gh_scope(
                        callers::MERGE_POLLER_ADAPTIVE,
                        Box::pin(crate::sweep::reconcile_batch_with_state(
                            work_db.as_ref(),
                            probe.as_ref(),
                            publisher.as_ref(),
                            SweepHandlers {
                                cube_client: Some(cube_client.as_ref()),
                                completion_handler: Some(completion_handler.as_ref()),
                                host: Some(host.as_ref()),
                                parked_ids: None,
                            },
                            Some(pass_state),
                            &due,
                        )),
                    ),
                    &due,
                )
                .await;
                PollResult::Adaptive(result)
            }
            PollRequest::Requested(event, due) => {
                let mut closed = false;
                let services = PrReconcileServices::builder()
                    .work_db(work_db.as_ref())
                    .probe(probe.as_ref())
                    .publisher(publisher.as_ref())
                    .cube_client(cube_client.as_ref())
                    .completion_handler(completion_handler.as_ref())
                    .host(host.as_ref())
                    .due(due)
                    .pr_state_checker(pr_state_checker.as_ref())
                    .build();
                let observations = Box::pin(handle_pr_reconcile_request(event, &mut closed, services, metrics)).await;
                PollResult::Requested(closed, observations)
            }
            PollRequest::Trunk => {
                let mut trunk_probe = self.trunk_probe.lock().await;
                let outcome = gh_scope(
                    callers::TRUNK_QUEUE_POLLER,
                    Box::pin(trunk_probe.run_pass(
                        &crate::trunk_queue_poller::TrunkSweepContext {
                            contract_fetcher: &crate::queue_ci_contract::ProviderFetcher,
                            work_db: work_db.as_ref(),
                            publisher: publisher.as_ref(),
                            api: trunk_queue_api.as_ref(),
                        },
                        Instant::now(),
                    )),
                )
                .await;
                crate::trunk_queue_poller::record_pass_metrics(metrics, &outcome);
                if outcome.is_noteworthy() {
                    tracing::info!(
                        queues_probed = outcome.queues_probed,
                        entry_lookups = outcome.entry_lookups,
                        state_writes = outcome.state_writes,
                        intents_retired = outcome.intents_retired,
                        probe_failures = outcome.probe_failures,
                        attentions_filed = outcome.attentions_filed,
                        "merge poller: trunk queue pass",
                    );
                }
                PollResult::Trunk
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    #[test]
    fn poll_callback_does_not_embed_large_reconciliation_futures() {
        fn future_size<A, B, F: Future>(_: impl FnOnce(A, B) -> F) -> usize {
            std::mem::size_of::<F>()
        }

        let size = future_size(
            |callbacks: &'static PollCallbacks<Arc<dyn CompletionRequests>>, request| callbacks.run(request),
        );
        // Leave room for callback and runtime frames on the normal worker stack.
        // Embedding a reconciliation future previously made this exceed 128 KiB.
        assert!(size <= 16 * 1024, "merge-poller callback future is {size} bytes");
    }
}
