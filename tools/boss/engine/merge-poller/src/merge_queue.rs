use super::*;

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_DEQUEUE_RUNNER: crate::probe::TestProbeRunner;
    pub(crate) static TEST_QUEUE_FAILURES: Vec<RequiredCheckFailure>;
    pub(crate) static TEST_QUEUE_FAILURE_FETCHES: std::sync::Arc<std::sync::atomic::AtomicUsize>;
    pub(crate) static TEST_DEQUEUE_EVENTS: HashMap<String, Vec<MergeQueueDequeueEvent>>;
    /// Lifecycle evidence returned alongside a test's dequeue events, so the
    /// queue-exit path can resolve a merge exactly as the production dequeue
    /// query does.
    pub(crate) static TEST_DEQUEUE_PROBES: HashMap<String, PrLifecycleProbe>;
    pub(crate) static TEST_REBOUNCE_CONFIRMATIONS: Mutex<Vec<String>>;
}

/// Timeline-events selection set for [`build_batch_query`]'s `fields`
/// parameter, used by [`fetch_merge_queue_dequeue_events_batch`]. Requests
/// the last 20 PR-head / dequeue timeline entries. Including PR commits and
/// force-pushes is what ties a failed queue run to the exact PR head it
/// tested; the synthetic squash-mode queue commit is not a descendant of
/// the PR head and therefore cannot establish that relationship through
/// Git ancestry.
///
/// The same PR node also carries the merge evidence that can resolve a
/// successful queue exit in this very pass: lifecycle state, merge commit,
/// and the base/default-branch metadata the canonical merge path needs.
/// Fetching it here avoids a second round trip and lets the queue-exit
/// handler use the same on-merged cascade as the lifecycle poller.
pub(crate) const DEQUEUE_EVENTS_FIELDS: &str = concat!(
    "repository { defaultBranchRef { name } } ",
    "state mergedAt closedAt mergeable mergeStateStatus ",
    "baseRefOid headRefOid headRefName baseRefName mergeCommit { oid } ",
    "timelineItems(itemTypes: [PULL_REQUEST_COMMIT, HEAD_REF_FORCE_PUSHED_EVENT, ",
    "REMOVED_FROM_MERGE_QUEUE_EVENT], last: 20) { nodes { __typename ",
    "... on PullRequestCommit { commit { oid } } ",
    "... on HeadRefForcePushedEvent { beforeCommit { oid } afterCommit { oid } } ",
    "... on RemovedFromMergeQueueEvent { reason createdAt beforeCommit { oid parents(first: 1) { nodes { oid } } } } } }",
);

/// The dequeue events observed for one PR plus the lifecycle evidence read
/// from the same GraphQL PR node.
#[derive(Debug, Clone)]
pub(crate) struct MergeQueueDequeueObservation {
    pub(crate) events: Vec<MergeQueueDequeueEvent>,
    pub(crate) probe: Option<PrLifecycleProbe>,
}

/// Keep timeline queries small: GitHub can silently omit dequeue nodes in
/// large batches even when it returns HTTP success and no GraphQL errors.
/// For mono#4181, a 94-PR query returned 12 dequeue events; the same PRs in
/// chunks of 25 returned 19, including the missing failed-checks departure.
pub(crate) const DEQUEUE_CHUNK_SIZE: usize = 25;

/// `RemovedFromMergeQueueEvent.reason` values that mean the PR left the
/// merge queue because it merged. These are successes, not rejections: they
/// never raise a removal alarm. When the same observation also carries PR
/// merged state or a merge commit, queue-exit handling runs the canonical
/// on-merged transition immediately. Until that evidence arrives, the card
/// stays in Merging. GitHub's `reason` is a free-form string; `already_merged`
/// is accepted as the same outcome so a success under that spelling never
/// raises a removal alarm.
///
/// Every other reason is a genuine departure. WorkDb's
/// `note_merge_intent_left_queue_at_head` keeps the standing request only for
/// `MERGE_QUEUE_ENGINE_FIXABLE_REASONS` (`failed_checks` and
/// `merge_conflict`), which the engine remediates itself, and ends it for
/// every other reason, including one GitHub adds later. Skipping anything
/// outside this list would strand such a removal in Merging with no alarm.
pub(crate) const MERGE_QUEUE_SUCCESS_REASONS: &[&str] = &["merged", "already_merged"];

/// Whether a dequeue reason reports a successful merge rather than a
/// genuine removal. GitHub has emitted both `merged` and `MERGED` for the
/// same event, so compare case-insensitively.
pub(crate) fn is_successful_merge_queue_exit(reason: &str) -> bool {
    MERGE_QUEUE_SUCCESS_REASONS
        .iter()
        .any(|success| reason.eq_ignore_ascii_case(success))
}

/// Fetch each unique PR in bounded batches, sharing the lifecycle probe
/// query builder and error scoping. A failed chunk does not discard earlier
/// observations or prevent later chunks from being read. Rate-limit rejection
/// stops the remaining requests; no per-PR fallback amplifies failures.
pub(crate) async fn fetch_merge_queue_dequeue_events_batch(
    pr_urls: &[String],
) -> HashMap<String, Vec<MergeQueueDequeueEvent>> {
    fetch_merge_queue_dequeue_observations_batch(pr_urls)
        .await
        .into_iter()
        .map(|(url, observation)| (url, observation.events))
        .collect()
}

/// Like [`fetch_merge_queue_dequeue_events_batch`], but retains the lifecycle
/// evidence carried by the same PR node. Queue-exit handling needs both: the
/// timeline says why the PR left, and the PR state/merge commit says whether
/// that exit can complete the merged transition immediately.
pub(crate) async fn fetch_merge_queue_dequeue_observations_batch(
    pr_urls: &[String],
) -> HashMap<String, MergeQueueDequeueObservation> {
    #[cfg(test)]
    {
        let events = TEST_DEQUEUE_EVENTS.try_with(Clone::clone).ok();
        let probes = TEST_DEQUEUE_PROBES.try_with(Clone::clone).ok();
        if events.is_some() || probes.is_some() {
            let events = events.unwrap_or_default();
            let probes = probes.unwrap_or_default();
            let urls: std::collections::HashSet<String> = events.keys().chain(probes.keys()).cloned().collect();
            return urls
                .into_iter()
                .map(|url| {
                    let observation = MergeQueueDequeueObservation {
                        events: events.get(&url).cloned().unwrap_or_default(),
                        probe: probes.get(&url).cloned(),
                    };
                    (url, observation)
                })
                .collect();
        }
    }
    let mut out = HashMap::new();
    let mut parsed: HashMap<String, (String, String, u64)> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for url in pr_urls {
        if parsed.contains_key(url) {
            continue;
        }
        if let Some((owner, repo, number)) = parse_pr_url_parts(url) {
            parsed.insert(url.clone(), (owner.to_owned(), repo.to_owned(), number));
            order.push(url.clone());
        }
    }
    if order.is_empty() {
        return out;
    }

    for chunk in order.chunks(DEQUEUE_CHUNK_SIZE) {
        let (query, alias_map) = build_batch_query(chunk, &parsed, DEQUEUE_EVENTS_FIELDS);
        let output = gh_scope(callers::MERGE_POLLER_MERGE_QUEUE, dequeue_output(&query)).await;
        match parse_dequeue_output(output, &alias_map) {
            Ok(observations) => out.extend(observations),
            Err(()) => break,
        }
    }
    out
}

/// Transport used by all dequeue queries within a poller pass.
#[async_trait]
pub trait DequeueRunner: Send + Sync {
    async fn output(&self, query: &str) -> std::io::Result<std::process::Output>;
}

pub struct GithubDequeueRunner;

#[async_trait]
impl DequeueRunner for GithubDequeueRunner {
    async fn output(&self, query: &str) -> std::io::Result<std::process::Output> {
        let query_arg = format!("query={query}");
        gh_output(&["api", "graphql", "-f", &query_arg]).await
    }
}

tokio::task_local! {
    // Scoped to the awaited pass so nested queue reads use its transport too.
    pub(crate) static DEQUEUE_RUNNER: Arc<dyn DequeueRunner>;
}

async fn dequeue_output(query: &str) -> std::io::Result<std::process::Output> {
    #[cfg(test)]
    if let Ok(runner) = TEST_DEQUEUE_RUNNER.try_with(Clone::clone) {
        return runner(vec![
            "api".into(),
            "graphql".into(),
            "-f".into(),
            format!("query={query}"),
        ])
        .await;
    }
    if let Ok(runner) = DEQUEUE_RUNNER.try_with(Clone::clone) {
        return runner.output(query).await;
    }
    GithubDequeueRunner.output(query).await
}

/// Parse the lifecycle evidence carried beside the timeline. The dequeue
/// query requests the same scalar fields as the shallow lifecycle probe, so
/// the canonical parser supplies the merge/base semantics without a second
/// implementation here.
fn parse_dequeue_probe(url: &str, pr_node: &serde_json::Value) -> Option<PrLifecycleProbe> {
    let flattened = crate::probe::flatten_batched_pr_node(pr_node);
    let body = serde_json::to_string(&flattened).ok()?;
    crate::probe::parse_probe_json(url, &body, None).ok()
}

/// A rate-limit rejection stops the batch walk. Other failures leave only
/// their affected URLs unobserved, for the next pass to retry.
fn parse_dequeue_output(
    output: std::io::Result<std::process::Output>,
    alias_map: &BatchAliasMap,
) -> std::result::Result<HashMap<String, MergeQueueDequeueObservation>, ()> {
    let mut out = HashMap::new();
    let output = match output {
        Ok(output) => output,
        Err(err) => {
            if boss_github::is_github_paused_io(&err) {
                tracing::debug!("merge poller: dequeue-events skipped while GitHub traffic is paused");
                return Err(());
            }
            tracing::warn!(
                ?err,
                "merge poller: failed to spawn dequeue-events query; retrying next pass"
            );
            return Ok(out);
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed_body = serde_json::from_slice::<serde_json::Value>(&output.stdout);
    if let Ok(ref body) = parsed_body {
        record_rate_limit(body);
    }
    if (!output.status.success() && is_rate_limit_error(&stderr))
        || parsed_body
            .as_ref()
            .ok()
            .is_some_and(crate::probe::body_has_rate_limit_error)
    {
        tracing::warn!(stderr = %stderr.trim(), "merge poller: dequeue-events rate limited; stopping batch walk");
        record_rate_limit_remaining(0, "dequeue_rate_limit_rejection");
        return Err(());
    }
    let body: serde_json::Value = match parsed_body {
        Ok(body) => body,
        Err(err) => {
            tracing::warn!(?err, stderr = %stderr.trim(), "merge poller: invalid dequeue-events response; retrying next pass");
            return Ok(out);
        }
    };
    let scope = crate::probe::batch_error_scope(&body, alias_map);
    if scope == crate::probe::BatchErrorScope::Whole
        || (!output.status.success() && scope == crate::probe::BatchErrorScope::Clean)
    {
        tracing::warn!(errors = %body["errors"], stderr = %stderr.trim(),
            "merge poller: dequeue-events chunk failed; retrying next pass");
        return Ok(out);
    }
    if let crate::probe::BatchErrorScope::Urls(urls) = &scope {
        tracing::warn!(errors = %body["errors"], affected_pr_count = urls.len(),
            "merge poller: dequeue-events errors isolated to affected PRs; retaining sibling events");
    }
    for (url, pr_node) in walk_batch_response(&body, alias_map) {
        if matches!(&scope, crate::probe::BatchErrorScope::Urls(urls) if urls.contains(&url)) {
            continue;
        }
        let Some(pr_node) = pr_node else {
            continue;
        };
        let events = pr_node["timelineItems"]["nodes"]
            .as_array()
            .map(|nodes| parse_dequeue_event_nodes(nodes))
            .unwrap_or_default();
        let probe = parse_dequeue_probe(&url, pr_node);
        out.insert(url, MergeQueueDequeueObservation { events, probe });
    }
    Ok(out)
}

async fn queue_commit_failures(owner_repo: &str, commit_sha: &str) -> Vec<RequiredCheckFailure> {
    #[cfg(test)]
    {
        let _ = TEST_QUEUE_FAILURE_FETCHES.try_with(|count| count.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
        if let Ok(failures) = TEST_QUEUE_FAILURES.try_with(Clone::clone) {
            return failures;
        }
    }
    fetch_failing_checks_for_commit(owner_repo, commit_sha).await
}

/// Shared node-level parser for an ordered `timelineItems.nodes` array.
/// Tracks PR-commit / force-push nodes as the head provenance for every
/// subsequent dequeue node. CI remediation filters to `FAILED_CHECKS`, while
/// a GitHub-native merge intent must see every reason because a manual or
/// conflict dequeue is still authoritative evidence that its card left
/// Merging. A `merged` exit is successful, not a rejection.
pub(crate) fn parse_dequeue_event_nodes(nodes: &[serde_json::Value]) -> Vec<MergeQueueDequeueEvent> {
    let mut events = Vec::new();
    // `(oid, from_pull_request_commit)`: `PullRequestCommit` nodes sort by
    // commit date whereas dequeue and force-push events sort by GitHub
    // `createdAt`. When a rebase/CI-fix force-push prunes the pre-rebase
    // `PullRequestCommit` from `timelineItems` (or its locally-committed replacement
    // sorts ahead of the dequeue), the next `HeadRefForcePushedEvent.beforeCommit`
    // records the PR head that was actually on GitHub when the dequeue occurred.
    let mut pr_head_oid: Option<(String, bool)> = None;
    for (idx, node) in nodes.iter().enumerate() {
        match node["__typename"].as_str() {
            Some("PullRequestCommit") => {
                if let Some(oid) = node["commit"]["oid"].as_str() {
                    pr_head_oid = Some((oid.to_owned(), true));
                }
                continue;
            }
            Some("HeadRefForcePushedEvent") => {
                if let Some(oid) = node["afterCommit"]["oid"].as_str() {
                    pr_head_oid = Some((oid.to_owned(), false));
                }
                continue;
            }
            _ => {}
        }
        let reason = match node["reason"].as_str() {
            Some(r) => r.to_owned(),
            None => continue,
        };
        let next_force_push = nodes[idx + 1..]
            .iter()
            .find(|later| later["__typename"].as_str() == Some("HeadRefForcePushedEvent"));
        let next_before = next_force_push.and_then(|fp| fp["beforeCommit"]["oid"].as_str());
        let next_after = next_force_push.and_then(|fp| fp["afterCommit"]["oid"].as_str());
        let attributed_head = match &pr_head_oid {
            None => next_before.map(str::to_owned),
            Some((oid, true))
                if next_after == Some(oid.as_str()) && next_before.is_some_and(|before| before != oid.as_str()) =>
            {
                next_before.map(str::to_owned)
            }
            Some((oid, _)) => Some(oid.clone()),
        };
        let before_commit_oid = node["beforeCommit"]["oid"].as_str().map(str::to_owned);
        events.push(MergeQueueDequeueEvent {
            reason,
            created_at: node["createdAt"].as_str().map(str::to_owned),
            pr_head_oid: attributed_head,
            before_commit_oid,
            queue_base_oid: node["beforeCommit"]["parents"]["nodes"][0]["oid"]
                .as_str()
                .map(str::to_owned),
        });
    }
    events
}

/// Shared by [`run_one_pass`] and [`reconcile_one`]: dedup `in_review` and
/// `blocked_ci` by `work_item_id`, drop `trunk_queue` products (see
/// [`is_trunk_queue_product`]), batch-fetch merge-queue dequeue events for
/// the remaining candidates, resolve successful exits whose PR evidence is
/// already merged, and run [`check_merge_queue_rebounce`] for the rest.
#[derive(Clone, Copy, Default)]
pub(crate) struct QueueExitContext<'a> {
    pub(crate) completion_handler: Option<&'a dyn CompletionRequests>,
    pub(crate) host: Option<&'a dyn SweepHost>,
    pub(crate) probe_results: Option<&'a HashMap<String, std::result::Result<PrLifecycleProbe, String>>>,
    pub(crate) merge_in_flight: Option<&'a std::collections::HashSet<String>>,
    /// The standing-merge-request submit path for this pass. Kept separate
    /// from `host` so an on-demand recheck can supply the requeuer without
    /// enabling the host's other side effects.
    pub(crate) requeuer: Option<&'a dyn crate::queue_ci_contract::QueueRequeuer>,
}

/// Whether a candidate warrants a GitHub merge-queue timeline query given its
/// current lifecycle probe and active merge state.
pub(crate) fn candidate_needs_dequeue_probe(
    candidate: &PendingMergeCheck,
    probe_results: Option<&HashMap<String, std::result::Result<PrLifecycleProbe, String>>>,
    merge_in_flight: Option<&std::collections::HashSet<String>>,
) -> bool {
    let Some(results) = probe_results else {
        return true;
    };
    let Some(result) = results.get(&candidate.pr_url) else {
        return true;
    };
    let Ok(probe) = result else {
        return false;
    };
    if !matches!(probe.state, PrLifecycleState::Open(_)) {
        return false;
    }
    let merging = merge_in_flight.is_none_or(|ids| ids.contains(&candidate.work_item_id)) || probe.in_merge_queue;
    if probe.github_merge_queue_available == Some(false) && !merging {
        return false;
    }
    true
}

/// Compatibility entry point for callers that only need the queue-side
/// bookkeeping and no post-merge host/completion services.
#[cfg(test)]
pub(crate) async fn run_merge_queue_rebounce_pass(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    in_review: &[PendingMergeCheck],
    blocked_ci: &[PendingMergeCheck],
    parked_ids: Option<&std::collections::HashSet<String>>,
    outcome: &mut SweepOutcome,
) {
    run_merge_queue_rebounce_pass_with_context(
        work_db,
        publisher,
        in_review,
        blocked_ci,
        parked_ids,
        QueueExitContext::default(),
        outcome,
    )
    .await;
}

pub(crate) async fn run_merge_queue_rebounce_pass_with_context(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    in_review: &[PendingMergeCheck],
    blocked_ci: &[PendingMergeCheck],
    parked_ids: Option<&std::collections::HashSet<String>>,
    queue_context: QueueExitContext<'_>,
    outcome: &mut SweepOutcome,
) -> std::collections::HashSet<String> {
    let mut rebounce_seen = std::collections::HashSet::new();
    let rebounce_candidates: Vec<&PendingMergeCheck> = in_review
        .iter()
        .chain(blocked_ci.iter())
        .filter(|candidate| rebounce_seen.insert(candidate.work_item_id.clone()))
        // Rebounce detection mints a CI-fix attempt and clearing an intent is
        // merge-queue upkeep: neither runs for a parked row.
        .filter(|candidate| !match parked_ids {
            Some(ids) => ids.contains(&candidate.work_item_id),
            None => work_db.is_parked_or_assume_not(&candidate.work_item_id, "merge_queue rebounce"),
        })
        .filter(|candidate| !is_trunk_queue_product(work_db, &candidate.product_id))
        .filter(|candidate| {
            candidate_needs_dequeue_probe(candidate, queue_context.probe_results, queue_context.merge_in_flight)
        })
        .collect();
    let rebounce_urls: Vec<String> = rebounce_candidates.iter().map(|c| c.pr_url.clone()).collect();
    let observations = fetch_merge_queue_dequeue_observations_batch(&rebounce_urls).await;
    let observed_urls: std::collections::HashSet<String> = observations.keys().cloned().collect();
    // The CI-rebounce path only needs timeline events; keep its map shape.
    let dequeue_events: HashMap<String, Vec<MergeQueueDequeueEvent>> = observations
        .iter()
        .map(|(url, observation)| (url.clone(), observation.events.clone()))
        .collect();
    for candidate in &rebounce_candidates {
        let Some(observation) = observations.get(&candidate.pr_url) else {
            continue;
        };
        let resolved_merge = resolved_queue_exit_merge_probe(observation);
        // Both steps below are no-ops without a dequeue event, so the
        // per-row parked confirmation (the batched set can be a walk stale)
        // is only paid for candidates that have one. A resolved merge is the
        // exception: it must complete even when the timeline window no longer
        // carries the event that proves the queue exit.
        if !has_dequeue_events(&dequeue_events, &candidate.pr_url) && resolved_merge.is_none() {
            continue;
        }
        #[cfg(test)]
        let _ = TEST_REBOUNCE_CONFIRMATIONS.try_with(|ids| ids.lock().unwrap().push(candidate.work_item_id.clone()));
        if work_db.is_parked_or_assume_not(&candidate.work_item_id, "merge_queue rebounce") {
            continue;
        }
        if let Some(mut probe) = resolved_merge {
            // The queue exit is definitive; make the lifecycle state agree so
            // the shared cascade sees exactly what the merge poller sees.
            probe.state = PrLifecycleState::Merged;
            probe.in_merge_queue = false;
            probe.auto_merge_enabled = false;
            complete_merged_transition(
                work_db,
                publisher,
                queue_context.completion_handler,
                queue_context.host,
                candidate,
                &probe,
                outcome,
            )
            .await;
            continue;
        }
        clear_github_merge_intent_on_observed_dequeue(work_db, publisher, candidate, &dequeue_events).await;
        let requeue = crate::queue_ci_contract::QueueRequeueContext {
            requeuer: queue_context.requeuer,
            current_probe: queue_context
                .probe_results
                .and_then(|probes| probes.get(&candidate.pr_url))
                .and_then(|probe| probe.as_ref().ok()),
            event_created_at: None,
        };
        check_merge_queue_rebounce_with_context(
            work_db,
            crate::queue_ci_contract::DetectionContext {
                publisher,
                fetcher: &crate::queue_ci_contract::ProviderFetcher,
            },
            candidate,
            &dequeue_events,
            outcome,
            requeue,
        )
        .await;
    }
    observed_urls
}

/// A queue exit resolves as merged when the lifecycle evidence fetched with
/// the dequeue event says the PR is merged or carries a merge commit. The
/// dequeue reason alone is not enough: #4626 intentionally leaves the card
/// neutral while the PR's merge state is still unknown, and the next
/// lifecycle poll completes it.
///
/// Only evidence from this dequeue observation is used. An earlier sweep's
/// probe may be stale, and if it had already shown the merge the canonical
/// lifecycle walk would have completed the transition.
fn resolved_queue_exit_merge_probe(observation: &MergeQueueDequeueObservation) -> Option<PrLifecycleProbe> {
    let probe = observation.probe.as_ref()?;
    let merged = matches!(probe.state, PrLifecycleState::Merged)
        || probe.merge_commit_oid.as_deref().is_some_and(|oid| !oid.is_empty());
    merged.then(|| probe.clone())
}

/// Clear a GitHub-native merge intent only on timeline evidence that its
/// exact submitted head left the merge queue. An empty lifecycle probe is not
/// evidence: it is the expected transient immediately after `gh pr merge`.
pub(crate) async fn clear_github_merge_intent_on_observed_dequeue(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    dequeue_events: &HashMap<String, Vec<MergeQueueDequeueEvent>>,
) {
    let Some(events) = dequeue_events.get(&candidate.pr_url) else {
        return;
    };
    apply_observed_dequeue_events(work_db, publisher, candidate, events).await;
}

async fn apply_observed_dequeue_events(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    events: &[MergeQueueDequeueEvent],
) {
    // A withdrawal must be applied before a later same-head rebounce.
    let mut ordered_events: Vec<_> = events.iter().collect();
    ordered_events.sort_by_key(|event| {
        event
            .created_at
            .as_deref()
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
            .map(|time| time.timestamp())
    });
    for event in ordered_events {
        // GitHub also emits RemovedFromMergeQueueEvent with reason `merged`
        // before the lifecycle probe observes the merge (mono#4620). A
        // successful exit must not retire the submission as a rejection:
        // leave it in Merging until the lifecycle evidence resolves. Every
        // other reason is a genuine removal — including one this engine does
        // not know — so retire the intent and persist the removal state now
        // rather than leaving the card in Merging with no alarm.
        if is_successful_merge_queue_exit(&event.reason) {
            continue;
        }
        let Some(head_sha) = event.pr_head_oid.as_deref() else {
            continue;
        };
        let Some(event_created_at) = event
            .created_at
            .as_deref()
            .and_then(|created_at| chrono::DateTime::parse_from_rfc3339(created_at).ok())
            .map(|created_at| created_at.timestamp())
        else {
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                head_sha,
                "merge poller: dequeue event has no creation time; skipping intent retirement",
            );
            continue;
        };
        let prior = match work_db.retire_github_merge_intent_on_dequeue(
            &candidate.work_item_id,
            &candidate.pr_url,
            head_sha,
            event_created_at,
        ) {
            Ok(prior) => prior,
            Err(err) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    head_sha,
                    ?err,
                    "merge poller: failed to retire GitHub merge intent after observed dequeue",
                );
                return;
            }
        };
        let head_reconciled = match work_db.reconcile_github_dequeue_head(
            &candidate.work_item_id,
            &candidate.pr_url,
            event_created_at,
            head_sha,
        ) {
            Ok(changed) => changed,
            Err(err) => {
                tracing::warn!(?err, "merge poller: failed to reconcile dequeue head identity");
                false
            }
        };
        let current_head = work_db.get_pr_status_snapshot(&candidate.work_item_id);
        let current_head_matches =
            matches!(current_head, Ok(Some(snapshot)) if snapshot.head_sha.as_deref() == Some(head_sha));
        // The submission is gone; the person's request behind it may not
        // be. Failed checks and a conflict are the engine's to fix, so the
        // request stands through them. Any other departure ends it.
        let request_ended = match if prior.is_some() || current_head_matches {
            work_db.note_merge_intent_left_queue_at_head(
                &candidate.work_item_id,
                &candidate.pr_url,
                &event.reason,
                event_created_at,
                Some(head_sha),
            )
        } else {
            Ok(boss_work_db::MergeQueueDeparture::NoIntent)
        } {
            Ok(departure) => departure == boss_work_db::MergeQueueDeparture::Ended,
            Err(err) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    ?err,
                    "merge poller: failed to update the standing merge request after observed dequeue",
                );
                false
            }
        };
        if prior.is_none() && !request_ended {
            if head_reconciled {
                publisher
                    .publish_work_item_changed(
                        &candidate.product_id,
                        &candidate.work_item_id,
                        "github_dequeue_head_reconciled",
                    )
                    .await;
            }
            continue;
        }
        let resolving = !request_ended && show_owed_resolution(work_db, candidate);
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            prior_merge_queue_state = prior.as_ref().and_then(|state| state.as_deref()),
            new_merge_queue_state = resolving.then_some("resolving_conflicts"),
            in_merge_queue = false,
            auto_merge_enabled = false,
            dequeue_reason = %event.reason,
            "merge poller: card Merging lane state changed",
        );
        publisher
            .publish_work_item_changed(
                &candidate.product_id,
                &candidate.work_item_id,
                if resolving {
                    "merge_conflict_resolution_requested"
                } else {
                    "github_merge_intent_dequeued"
                },
            )
            .await;
        if prior.as_ref().and_then(|state| state.as_deref()) == Some("queued") {
            renumber_merge_queue(work_db, publisher, &candidate.product_id).await;
        }
    }
}

/// Keep the card in Merging when the queue rejected the PR for a conflict and
/// the merge request behind it stands. The resolution itself is started by the
/// conflict watcher later in the same sweep; without this the card would read
/// as handed back to the person until then. Returns whether the card moved.
pub(crate) fn show_owed_resolution(work_db: &WorkDb, candidate: &PendingMergeCheck) -> bool {
    match work_db.owed_merge_conflict_fix(&candidate.work_item_id) {
        Ok(Some(_)) => boss_work_db::merge_conflict_handoff::start_resolution_for_standing_request(
            work_db,
            &candidate.work_item_id,
            &candidate.pr_url,
            None,
        ),
        Ok(None) => false,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                ?err,
                "merge poller: could not read the conflict fix owed after a queue rejection",
            );
            false
        }
    }
}

/// Reconcile historical `github_dequeue_head_sha` without mutating intents or
/// spawning CI-fix attempts (used for on-demand refreshes on parked or
/// non-rebounce rows).
pub(crate) async fn reconcile_observed_dequeue_heads_only(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    dequeue_events: &HashMap<String, Vec<MergeQueueDequeueEvent>>,
) {
    let Some(events) = dequeue_events.get(&candidate.pr_url) else {
        return;
    };
    let mut any_reconciled = false;
    for event in events {
        let Some(head_sha) = event.pr_head_oid.as_deref() else {
            continue;
        };
        let Some(event_created_at) = event
            .created_at
            .as_deref()
            .and_then(|created_at| chrono::DateTime::parse_from_rfc3339(created_at).ok())
            .map(|created_at| created_at.timestamp())
        else {
            continue;
        };
        match work_db.reconcile_github_dequeue_head(
            &candidate.work_item_id,
            &candidate.pr_url,
            event_created_at,
            head_sha,
        ) {
            Ok(true) => any_reconciled = true,
            Ok(false) => {}
            Err(err) => tracing::warn!(?err, "merge poller: failed to reconcile dequeue head identity"),
        }
    }
    if any_reconciled {
        publisher
            .publish_work_item_changed(
                &candidate.product_id,
                &candidate.work_item_id,
                "github_dequeue_head_reconciled",
            )
            .await;
    }
}

/// Poll the PR's merge-queue timeline for `FAILED_CHECKS` dequeue
/// events and fire [`ci_watch::on_merge_queue_rebounce_detected`] for
/// any event whose attributed PR head is not yet recorded in
/// `ci_remediations` (with a transition-safe match against the synthetic
/// `beforeCommit` for pre-head-key rows). Failed query chunks are logged at
/// warning level and retried next sweep.
#[cfg(test)]
pub(crate) async fn check_merge_queue_rebounce(
    work_db: &WorkDb,
    context: crate::queue_ci_contract::DetectionContext<'_>,
    candidate: &PendingMergeCheck,
    dequeue_events: &HashMap<String, Vec<MergeQueueDequeueEvent>>,
    outcome: &mut SweepOutcome,
) {
    check_merge_queue_rebounce_with_context(
        work_db,
        context,
        candidate,
        dequeue_events,
        outcome,
        crate::queue_ci_contract::QueueRequeueContext::default(),
    )
    .await;
}

pub(crate) async fn check_merge_queue_rebounce_with_context(
    work_db: &WorkDb,
    context: crate::queue_ci_contract::DetectionContext<'_>,
    candidate: &PendingMergeCheck,
    dequeue_events: &HashMap<String, Vec<MergeQueueDequeueEvent>>,
    outcome: &mut SweepOutcome,
    requeue: crate::queue_ci_contract::QueueRequeueContext<'_>,
) {
    let Some(events) = dequeue_events.get(&candidate.pr_url) else {
        return;
    };
    if events.is_empty() {
        return;
    }
    // Current PR head from the last poll-state write (updated earlier in
    // this sweep's `sweep_one` → `update_pr_poll_state`). A historical
    // dequeue attributed to a superseded head must not mint a fresh
    // remediation after the key migration — only the live head is actionable.
    let current_pr_head = work_db
        .get_pr_status_snapshot(&candidate.work_item_id)
        .ok()
        .flatten()
        .and_then(|snap| snap.head_sha);
    // Newest first: repeated enqueue attempts of the same unchanged PR head
    // share one remediation budget, and the freshest synthetic run is the
    // most useful CI evidence to retain on that row.
    for event in events.iter().rev() {
        // Other dequeue reasons are still consumed above as evidence to
        // retire a GitHub merge intent, but only failed checks mint a CI
        // remediation attempt. GitHub returns the lowercase form
        // `failed_checks` even though the schema declares `FAILED_CHECKS`,
        // so compare case-insensitively to accept both.
        if !event.reason.eq_ignore_ascii_case("failed_checks") {
            continue;
        }
        let Some(pr_head_sha) = event.pr_head_oid.as_deref() else {
            // Unattributable forever when the bounded timeline window is
            // crowded out by dequeue events (no PR-head provenance left).
            // Debug only — a warn per event per candidate per sweep is
            // operator-visible noise that can never clear.
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                "merge poller: FAILED_CHECKS dequeue event has no attributable PR head; skipping",
            );
            continue;
        };
        let Some(before_commit_sha) = event.before_commit_oid.as_deref() else {
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                "merge poller: FAILED_CHECKS dequeue event has no beforeCommit.oid; skipping",
            );
            continue;
        };
        if !dequeue_event_is_for_current_pr_head(event, current_pr_head.as_deref()) {
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                pr_head_sha,
                current_pr_head = current_pr_head.as_deref(),
                before_commit_sha,
                "merge poller: rebounce event attributed to superseded PR head; skipping",
            );
            continue;
        }
        // A verified requeue archives only the newest queue construction's
        // dedup key, so older coalesced failures at this head no longer match
        // any row. Ignore every dequeue at or before the requeue itself: the
        // receipt's `enqueuedAt`, falling back to the retired attempt's
        // creation when none was recorded. A failure of the requeued
        // construction follows `enqueuedAt`, so it still mints even if it
        // lands before the proposal is applied.
        match work_db.verified_requeue_boundary(&candidate.work_item_id, pr_head_sha) {
            Ok(Some(boundary)) => {
                let created = event
                    .created_at
                    .as_deref()
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.timestamp());
                if created.is_some_and(|created| created <= boundary) {
                    tracing::debug!(
                        work_item_id = %candidate.work_item_id,
                        pr_head_sha,
                        before_commit_sha,
                        "merge poller: rebounce event predates verified requeue; skipping",
                    );
                    continue;
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::debug!(work_item_id = %candidate.work_item_id, ?err, "merge poller: failed to read requeue boundary; continuing");
            }
        }
        // Per-episode dedup *before* the check-runs/status round trip.
        // The timeline keeps historical `RemovedFromMergeQueueEvent`s
        // forever (including on PRs that have since re-queued and
        // merged), so without this short-circuit every full sweep would
        // re-fetch CI evidence for already-handled discriminators —
        // log noise and wasted GitHub quota on rows that are no longer
        // live (historically 1000+ re-fetches for a single PR episode).
        // Match PR head *or* synthetic before_commit so pre-transition
        // rows (synthetic stored in `head_sha_at_trigger`) still hit.
        // `on_merge_queue_rebounce_detected` repeats this same episode
        // check as its own guard (the insert alone cannot dedup archived
        // `mq:<head>@<queue>` rows), so this just avoids the surrounding work.
        match work_db.ci_remediation_exists_for_merge_queue_episode(
            &candidate.work_item_id,
            pr_head_sha,
            before_commit_sha,
        ) {
            Ok(true) => {
                tracing::debug!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    pr_head_sha,
                    before_commit_sha,
                    "merge poller: rebounce episode already recorded; skipping re-fetch",
                );
                ci_watch::end_merge_intent_if_ci_fix_declined(
                    work_db,
                    candidate,
                    crate::work::MergeIntentCiFixDecline::EpisodeAlreadyHandled,
                );
                continue;
            }
            Ok(false) => {}
            Err(err) => {
                tracing::debug!(
                    work_item_id = %candidate.work_item_id,
                    ?err,
                    "merge poller: failed to check rebounce dedup; continuing",
                );
            }
        }
        // A first-failure requeue writes no `ci_remediations` row, so the
        // episode check above does not cover it. The timeline keeps the
        // dequeue forever and open PRs stay in the probe set, so without
        // this skip every sweep would re-fetch CI evidence until the PR
        // closed. Pending recovery, failed-requeue repairs, and a later
        // second failure still go through.
        match work_db.merge_queue_requeue_for_head(&candidate.work_item_id, pr_head_sha) {
            Ok(Some(row)) => {
                let event_key = event.created_at.as_deref().unwrap_or(before_commit_sha);
                if crate::ci_watch_requeue::requeue_row_answers_event(&row, event.created_at.as_deref(), event_key) {
                    tracing::debug!(
                        work_item_id = %candidate.work_item_id,
                        pr_url = %candidate.pr_url,
                        pr_head_sha,
                        before_commit_sha,
                        requeue_status = %row.status,
                        "merge poller: requeue already answers this dequeue; skipping re-fetch",
                    );
                    continue;
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::debug!(
                    work_item_id = %candidate.work_item_id,
                    ?err,
                    "merge poller: failed to read merge-queue requeue; continuing",
                );
            }
        }
        // Fetch the failing CI checks for the synthetic merge commit so the
        // worker revision directive can show the exact build URL, job id,
        // and a log excerpt — without the worker having to rediscover them.
        // Best-effort: an empty result falls back to generic instructions.
        // Reads both check-runs and legacy commit statuses (Buildkite on
        // mono posts only the latter — see `fetch_failing_checks_for_commit`).
        let failures = match repo_from_pr_url(&candidate.pr_url) {
            Some(owner_repo) => queue_commit_failures(owner_repo, before_commit_sha).await,
            None => Vec::new(),
        };
        tracing::debug!(
            work_item_id = %candidate.work_item_id,
            before_commit_sha,
            failing_checks = failures.len(),
            "merge poller: fetched failing checks for merge-queue commit",
        );
        if ci_watch::on_merge_queue_rebounce_detected_with_context(
            work_db,
            context,
            candidate,
            ci_watch::MergeQueueRebounceEvent {
                pr_head_sha,
                queue_commit_sha: before_commit_sha,
                queue_base_sha: event.queue_base_oid.as_deref(),
                failures: &failures,
                requeue: crate::queue_ci_contract::QueueRequeueContext {
                    event_created_at: event.created_at.as_deref(),
                    ..requeue
                },
            },
        )
        .await
        {
            // `ci_watch::on_merge_queue_rebounce_detected` is the single
            // authority for the merge-queue-failure -> blocked transition and
            // already logs it (at most once per before_commit_sha). Don't
            // re-log the same flip here — two log lines for one transition,
            // firing at the same instant, read like two redundant watchers.
            // Just aggregate the sweep metric. Note that `true` also covers a
            // first-failure requeue, so this metric counts queue failures
            // handled by a retry as well as those that became a repair.
            outcome.merge_queue_rebounced += 1;
        }
    }
}

/// A historical dequeue is actionable only while it is attributed to the
/// freshly-polled PR head. Missing current-head state is tolerated for the
/// first pass after an older database row; an explicit mismatch is stale.
pub(crate) fn dequeue_event_is_for_current_pr_head(
    event: &MergeQueueDequeueEvent,
    current_pr_head: Option<&str>,
) -> bool {
    match (event.pr_head_oid.as_deref(), current_pr_head) {
        (Some(event_head), Some(current_head)) => event_head == current_head,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// Derive the `merge_queue_state` DB string from a probe's merge-queue and
/// auto-merge flags. `Some("queued")` when the PR is in GitHub's merge
/// queue; `Some("auto_merge_enabled")` when auto-merge is armed but the PR
/// hasn't reached a queue (either the "Merge When Ready" request is still
/// pending required checks, or the repo has no merge queue at all); `None`
/// (NULL in DB) when neither. A queue entry always implies auto-merge is
/// also armed on GitHub's side, so `in_merge_queue` takes precedence.
///
/// Both values place the task in the macOS kanban's "Merging" section
/// (above "Today" in Done) — see [`merge_queue_detail_json`] for the
/// section's ordering key.
pub(crate) fn merge_queue_state_str(in_merge_queue: bool, auto_merge_enabled: bool) -> Option<&'static str> {
    if in_merge_queue {
        Some("queued")
    } else if auto_merge_enabled {
        Some("auto_merge_enabled")
    } else {
        None
    }
}

pub use boss_engine_storage_values::merge_queue_section::QUEUED_NO_POSITION_SECTION_ORDER;

/// `section_order` fallback for a merge-when-ready PR whose
/// `autoMergeRequest.enabledAt` GitHub didn't report. Sorts after every
/// merge-when-ready PR with a known enable time, at the very bottom of the
/// Merging section.
pub(crate) const MERGE_WHEN_READY_UNKNOWN_ENABLED_AT_SECTION_ORDER: i64 = i64::MAX;

/// Build the GitHub merge-queue web URL for a PR (`https://github.com/<owner>/<repo>/queue/<base-branch>`).
/// Returns `None` when `pr_url` is not a canonical GitHub PR URL or `base_branch` is missing/empty.
pub fn github_merge_queue_url(pr_url: &str, base_branch: Option<&str>) -> Option<String> {
    let base = base_branch.map(str::trim).filter(|s| !s.is_empty())?;
    let (owner, repo, _) = boss_github::pr_url::parse_pr_url_parts(pr_url)?;
    Some(format!("https://github.com/{owner}/{repo}/queue/{base}"))
}

/// Derive the Trunk merge-queue page URL from a `"Trunk Merge Queue (<branch>)"`
/// check run's `detailsUrl` (`https://app.trunk.io/<org>/merge-queue/<queue-uuid>/<pr-number>`),
/// stripping the trailing PR number segment when present.
pub(crate) fn trunk_merge_queue_url_from_details_url(details_url: &str) -> Option<String> {
    let trimmed = details_url.trim().trim_end_matches('/');
    if !trimmed.starts_with("https://app.trunk.io/") && !trimmed.starts_with("http://app.trunk.io/") {
        return None;
    }
    if !trimmed.contains("/merge-queue/") {
        return None;
    }
    if let Some((prefix, last)) = trimmed.rsplit_once('/')
        && !last.is_empty()
        && last.bytes().all(|b| b.is_ascii_digit())
    {
        return Some(prefix.to_owned());
    }
    Some(trimmed.to_owned())
}

/// A queue URL is evidence-backed; auto-merge can also be enabled without a queue.
pub fn verified_github_merge_queue_url(probe: &PrLifecycleProbe) -> Option<String> {
    (probe.in_merge_queue || probe.github_merge_queue_available == Some(true))
        .then(|| github_merge_queue_url(&probe.url, probe.base_ref_name.as_deref()))
        .flatten()
}

/// Build the `merge_queue_detail` JSON blob (`{"position", "state",
/// "enqueued_at", "section_order"}`) from a probe's merge-queue and
/// auto-merge sub-state. Returns `None` when the probe is in neither state
/// (nothing to show). Otherwise always includes `section_order` — the
/// engine-computed sort key the macOS kanban's Merging section renders in,
/// so the client never has to reconstruct "queue position first, then
/// merge-when-ready" ordering itself:
///   - queued: the GitHub queue position (falls back to
///     [`QUEUED_NO_POSITION_SECTION_ORDER`] if GitHub omitted it).
///   - auto-merge armed but not queued: the `enabledAt` epoch (falls back
///     to [`MERGE_WHEN_READY_UNKNOWN_ENABLED_AT_SECTION_ORDER`]) — always
///     larger than any realistic queue position/sentinel, so this bucket
///     sorts below every queued PR, and multiple armed PRs order by which
///     requested Merge When Ready first.
pub(crate) fn merge_queue_detail_json(probe: &PrLifecycleProbe) -> Option<String> {
    let section_order = if probe.in_merge_queue {
        probe.merge_queue_position.unwrap_or(QUEUED_NO_POSITION_SECTION_ORDER)
    } else if probe.auto_merge_enabled {
        probe
            .auto_merge_enabled_at
            .as_deref()
            .and_then(parse_iso8601_lenient)
            .unwrap_or(MERGE_WHEN_READY_UNKNOWN_ENABLED_AT_SECTION_ORDER)
    } else {
        return None;
    };
    let queue_url = verified_github_merge_queue_url(probe);
    serde_json::to_string(&serde_json::json!({
        "source": "github",
        "position": probe.merge_queue_position,
        "state": probe.merge_queue_entry_state,
        "enqueued_at": probe.merge_queue_enqueued_at,
        "section_order": section_order,
        "queue_url": queue_url,
    }))
    .ok()
}

/// Whether `product_id` is on the `trunk_queue` merge mechanism — the Trunk
/// probe owns `merge_queue_state`/`merge_queue_detail` and the eviction
/// signal for these products, so the GitHub-side probe must not write those
/// columns or run GitHub-queue-specific coordination (see
/// `preserve_merge_queue_state` in [`update_pr_poll_state`] and the
/// `check_merge_queue_rebounce` gate in [`run_one_pass`]/[`reconcile_one`]).
/// Defaults to `false` (treat as `direct`) on a missing product or a DB
/// error, logging the latter — a transient DB failure must not silently
/// disable GitHub-side merge handling for a `direct` product.
pub(crate) fn is_trunk_queue_product(work_db: &WorkDb, product_id: &str) -> bool {
    match work_db.get_product(product_id) {
        Ok(Some(product)) => matches!(
            crate::merge_mechanism::MergeMechanism::parse(product.merge_mechanism.as_deref()),
            Ok(crate::merge_mechanism::MergeMechanism::TrunkQueue { .. })
        ),
        Ok(None) => false,
        Err(err) => {
            tracing::warn!(
                product_id,
                ?err,
                "merge poller: failed to load product to check merge mechanism; treating as direct",
            );
            false
        }
    }
}

/// Fields pulled back out of a stored `merge_queue_detail` JSON blob — the
/// read-side counterpart to [`merge_queue_detail_json`]'s write. Used only
/// by [`renumber_merge_queue`] to re-sort and rebuild the blob for every
/// currently queued member of a product.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct StoredMergeQueueDetail {
    source: Option<String>,
    state: Option<String>,
    enqueued_at: Option<String>,
    position: Option<i64>,
    queue_url: Option<String>,
    status_label: Option<String>,
    queue_requeue: Option<serde_json::Value>,
}

pub(crate) fn parse_stored_merge_queue_detail(json: Option<&str>) -> StoredMergeQueueDetail {
    let parsed: Option<serde_json::Value> = json.and_then(|s| serde_json::from_str(s).ok());
    StoredMergeQueueDetail {
        source: parsed
            .as_ref()
            .and_then(|v| v.get("source"))
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        state: parsed
            .as_ref()
            .and_then(|v| v.get("state"))
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        enqueued_at: parsed
            .as_ref()
            .and_then(|v| v.get("enqueued_at"))
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        position: parsed.as_ref().and_then(|v| v.get("position")).and_then(|v| v.as_i64()),
        queue_url: parsed
            .as_ref()
            .and_then(|v| v.get("queue_url"))
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        status_label: parsed
            .as_ref()
            .and_then(|v| v.get("status_label"))
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        queue_requeue: parsed.as_ref().and_then(|v| v.get("queue_requeue")).cloned(),
    }
}

/// Sort key for [`renumber_merge_queue`]: ascending `enqueued_at` (GitHub's
/// immutable FIFO join time for a queue entry) first since it can't be
/// clobbered by our own renumbering the way a raw `position` value can;
/// falls back to the last-known raw `position`, then `task_id`, for members
/// missing an `enqueued_at` so the ranking stays fully deterministic. A
/// missing value on either axis always sorts after every present value on
/// that axis, rather than comparing as smaller/earlier.
pub(crate) fn merge_queue_sort_key(detail: &StoredMergeQueueDetail, task_id: &str) -> (u8, String, u8, i64, String) {
    let (enqueued_rank, enqueued_val) = match &detail.enqueued_at {
        Some(ts) => (0u8, ts.clone()),
        None => (1u8, String::new()),
    };
    let (position_rank, position_val) = match detail.position {
        Some(p) => (0u8, p),
        None => (1u8, i64::MAX),
    };
    (
        enqueued_rank,
        enqueued_val,
        position_rank,
        position_val,
        task_id.to_owned(),
    )
}

/// Recompute a canonical, contiguous, duplicate-free position for every
/// task in `product_id` currently in GitHub's merge queue
/// (`merge_queue_state = 'queued'`), and re-broadcast for every member
/// whose displayed position actually changed (mono#1997).
///
/// [`update_pr_poll_state`] only ever learns and writes a probed PR's OWN
/// raw `mergeQueueEntry.position` — siblings aren't touched by that write.
/// So when one member enters, exits, fails, or reorders, every other
/// member can keep showing a stale number, including one that now
/// collides with a sibling's (two cards both showing `#2`) or a missing
/// number for a member GitHub hadn't yet reported a position for. This
/// pass is the fix: called after every merge-queue-relevant probe write —
/// not just for the row that changed — it re-derives a fresh `1..N`
/// ranking from every currently-tracked queued member and rewrites +
/// re-broadcasts every row whose rank changed, so the WHOLE queue stays
/// self-consistent rather than only the mutated item.
///
/// Membership in the renumbered set is governed *only* by
/// `merge_queue_state == "queued"` — a queued-but-failing member (e.g. one
/// GitHub reports as `UNMERGEABLE` while it's being dequeued) keeps a
/// position like any other member for as long as that column still reads
/// `"queued"`, and is excluded the moment it flips away. That is the one
/// rule callers need: a failed member's number never races between
/// "kept" and "excluded" mid-transition.
pub(crate) async fn renumber_merge_queue(work_db: &WorkDb, publisher: &dyn ExecutionPublisher, product_id: &str) {
    let ctx = crate::merge_queue_renumber::RenumberContext {
        work_db,
        publisher,
        product_id,
        log_context: "merge poller",
        event: "merge_queue_renumbered",
    };
    crate::merge_queue_renumber::renumber_section_order(
        &ctx,
        |member| {
            Some((
                member.task_id,
                parse_stored_merge_queue_detail(member.merge_queue_detail.as_deref()),
            ))
        },
        merge_queue_sort_key,
        // Diff on the parsed position, not the raw JSON string: a member
        // already at its canonical rank must be skipped even though the
        // rewritten blob's key order/section_order differs byte-for-byte
        // from whatever an earlier write (or a legacy/pre-migration row)
        // left behind — this is the "only touch what changed" guarantee,
        // not merely a micro-optimisation.
        |detail, position| detail.position == Some(position),
        |detail, position| {
            let mut json = serde_json::json!({
                "source": detail.source.as_deref().unwrap_or("github"),
                "position": position,
                "state": detail.state,
                "enqueued_at": detail.enqueued_at,
                "section_order": position,
                "queue_url": detail.queue_url,
                "status_label": detail.status_label,
            });
            if let Some(ref requeue) = detail.queue_requeue {
                json["queue_requeue"] = requeue.clone();
            }
            serde_json::to_string(&json).ok()
        },
    )
    .await;
}

pub(crate) fn has_dequeue_events(events: &HashMap<String, Vec<MergeQueueDequeueEvent>>, url: &str) -> bool {
    events.get(url).is_some_and(|events| !events.is_empty())
}

pub(crate) async fn attach_github_queue_url(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    product_id: &str,
    work_item_id: &str,
    queue_url: Option<&str>,
) {
    let Ok(Some(raw)) = work_db.get_task_merge_queue_detail(work_item_id) else {
        return;
    };
    let Ok(mut obj) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw) else {
        return;
    };
    // Only backfill GitHub (or legacy untagged) blobs — never overwrite
    // conflict_resolution, ci_merge_rebase, or trunk blobs.
    match obj.get("source").and_then(|v| v.as_str()) {
        None | Some("github") => {}
        Some(_) => return,
    }
    if obj.get("queue_url").and_then(|v| v.as_str()) == queue_url
        && obj.get("source").and_then(|v| v.as_str()) == Some("github")
    {
        return;
    }
    obj.insert("source".to_owned(), serde_json::Value::String("github".to_owned()));
    obj.insert("queue_url".to_owned(), serde_json::json!(queue_url));
    let Ok(updated) = serde_json::to_string(&obj) else {
        return;
    };
    if matches!(
        work_db.update_task_pending_merge_queue_detail(work_item_id, &updated),
        Ok(true)
    ) {
        publisher
            .publish_work_item_runtime_changed(product_id, work_item_id, "github_queue_url_updated")
            .await;
    }
}

fn insert_trunk_queue_identity(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    repo: Option<&str>,
    target_branch: Option<&str>,
) {
    if let Some(repo) = repo.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("repo".to_owned(), serde_json::Value::String(repo.to_owned()));
    }
    if let Some(branch) = target_branch.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("target_branch".to_owned(), serde_json::Value::String(branch.to_owned()));
    }
}

pub(crate) async fn attach_trunk_queue_url(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    product_id: &str,
    work_item_id: &str,
    pr_url: &str,
    queue_url: &str,
    queue_identity: (Option<&str>, Option<&str>),
) {
    let (repo, target_branch) = queue_identity;
    if !crate::trunk_merge::is_specific_trunk_queue_url(queue_url) {
        return;
    }
    match work_db.get_task_merge_queue_detail(work_item_id) {
        Ok(Some(raw)) => {
            let Ok(mut obj) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw) else {
                return;
            };
            if obj.get("source").and_then(|v| v.as_str()) != Some("trunk") {
                return;
            }
            let existing = obj.get("queue_url").and_then(|v| v.as_str());
            if existing == Some(queue_url) {
                return;
            }
            obj.insert("queue_url".to_owned(), serde_json::Value::String(queue_url.to_owned()));
            insert_trunk_queue_identity(&mut obj, repo, target_branch);
            let Ok(updated) = serde_json::to_string(&obj) else {
                return;
            };
            if matches!(
                work_db.update_task_pending_merge_queue_detail(work_item_id, &updated),
                Ok(true)
            ) {
                publisher
                    .publish_work_item_runtime_changed(product_id, work_item_id, "trunk_queue_url_updated")
                    .await;
            }
        }
        Ok(None) => {
            // When no `merge_queue_detail` blob exists yet, only attach one if
            // the PR actually has an active merge request (local or Trunk).
            let has_active_request = matches!(work_db.get_active_trunk_merge_intent(work_item_id), Ok(Some(_)))
                || matches!(work_db.active_merge_intent(work_item_id, pr_url), Ok(Some(_)));
            if !has_active_request {
                return;
            }
            let mut obj = serde_json::Map::new();
            obj.insert("source".to_owned(), serde_json::Value::String("trunk".to_owned()));
            obj.insert("queue_url".to_owned(), serde_json::Value::String(queue_url.to_owned()));
            insert_trunk_queue_identity(&mut obj, repo, target_branch);
            let Ok(updated) = serde_json::to_string(&obj) else {
                return;
            };
            if matches!(
                work_db.update_task_pending_merge_queue_detail(work_item_id, &updated),
                Ok(true)
            ) {
                publisher
                    .publish_work_item_runtime_changed(product_id, work_item_id, "trunk_queue_url_updated")
                    .await;
            }
        }
        Err(_) => {}
    }
}

/// Remove a stored Trunk `queue_url` that is not verified for the current
/// `(repo, target_branch)` identity — a retarget with a cache miss must not
/// keep opening the previous branch's queue.
pub(crate) async fn drop_unverified_trunk_queue_url(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    product_id: &str,
    work_item_id: &str,
    repo: Option<&str>,
    target_branch: Option<&str>,
) {
    let Ok(Some(raw)) = work_db.get_task_merge_queue_detail(work_item_id) else {
        return;
    };
    let Ok(mut obj) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw) else {
        return;
    };
    if obj.get("source").and_then(|v| v.as_str()) != Some("trunk") {
        return;
    }
    let Some(existing) = obj
        .get("queue_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if !crate::trunk_merge::is_specific_trunk_queue_url(existing) {
        return;
    }
    let blob_repo = obj.get("repo").and_then(|v| v.as_str());
    let blob_branch = obj.get("target_branch").and_then(|v| v.as_str());
    let identity_matches = match (
        repo.map(str::trim).filter(|s| !s.is_empty()),
        target_branch.map(str::trim).filter(|s| !s.is_empty()),
        blob_repo,
        blob_branch,
    ) {
        (Some(want_repo), Some(want_branch), Some(have_repo), Some(have_branch)) => {
            want_repo.eq_ignore_ascii_case(have_repo) && want_branch == have_branch
        }
        _ => false,
    };
    if identity_matches {
        return;
    }
    obj.remove("queue_url");
    insert_trunk_queue_identity(&mut obj, repo, target_branch);
    let Ok(updated) = serde_json::to_string(&obj) else {
        return;
    };
    match work_db.update_task_pending_merge_queue_detail(work_item_id, &updated) {
        Ok(true) => {
            publisher
                .publish_work_item_runtime_changed(product_id, work_item_id, "trunk_queue_url_cleared")
                .await;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(work_item_id, ?err, "merge poller: failed to drop stale trunk queue_url");
        }
    }
}

/// Reap an active GitHub merge-queue remediation once the PR head advances
/// beyond the head captured by the ordered dequeue timeline. This is
/// deliberately independent of the current CI rollup: PR-head checks are a
/// different surface and are normally green throughout a queue-side failure.
///
/// Do not compare the synthetic queue commit to the PR head through Git
/// ancestry. GitHub's squash-mode queue commit has only the base commit as
/// its parent, so the compare API reports `diverged` even when that exact PR
/// head produced the failing merged result.
///
/// Returns the still-active merge-queue remediation after the reaper runs
/// (or `None` when none was active / the reaper retired it), so
/// [`update_pr_poll_state`] can reuse the row without a second sqlite
/// connection on the same sweep pass.
pub(crate) async fn reap_superseded_merge_queue_attempt(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    probe_result: &PrLifecycleProbe,
) -> Option<CiRemediation> {
    let active = match work_db.active_ci_remediation_for_work_item(&candidate.work_item_id) {
        Ok(Some(active)) if active.failure_kind.as_deref() == Some("merge_queue_rebounce") => active,
        Ok(_) => return None,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                ?err,
                "merge poller: failed to inspect active merge-queue remediation",
            );
            return None;
        }
    };
    let Some(current_head_sha) = probe_result.head_ref_oid.as_deref() else {
        ci_watch::record_declined_evaluation(candidate, &active, None, "merge_queue_reaper_missing_current_head");
        return Some(active);
    };
    // Rows created before the queue detector began storing the PR head used
    // the synthetic commit as both fields. There is no reliable way to
    // reconstruct the tested PR head from such a squash commit. Fail closed
    // while a linked revision is still live (do not re-mint mid-fix). A
    // concluded linked revision is the only safe escape: a never-linked or
    // unreadable row remains pinned and is retried on the next sweep.
    if active.before_commit_sha.as_deref() == Some(active.head_sha_at_trigger.as_str()) {
        if legacy_merge_queue_attempt_may_retire(work_db, &active) {
            let retired = ci_watch::retire_superseded_merge_queue_attempt(
                work_db,
                publisher,
                candidate,
                &active,
                ci_watch::MergeQueueAttemptRetirementReason::LegacyTriggerRevisionConcluded,
            )
            .await;
            return if retired { None } else { Some(active) };
        }
        ci_watch::record_declined_evaluation(
            candidate,
            &active,
            Some(current_head_sha),
            "merge_queue_reaper_legacy_trigger_has_no_pr_head",
        );
        return Some(active);
    }
    if crate::work::merge_queue_rebounce_pr_head(&active.head_sha_at_trigger) == current_head_sha {
        ci_watch::record_declined_evaluation(
            candidate,
            &active,
            Some(current_head_sha),
            "merge_queue_trigger_head_unchanged",
        );
        return Some(active);
    }
    let retired = ci_watch::retire_superseded_merge_queue_attempt(
        work_db,
        publisher,
        candidate,
        &active,
        ci_watch::MergeQueueAttemptRetirementReason::PrHeadAdvanced { current_head_sha },
    )
    .await;
    if retired { None } else { Some(active) }
}

/// Whether a pre-head-key merge-queue remediation may leave the fail-closed
/// legacy branch once its linked fix revision concludes. Keeps a missing,
/// unreadable, or still-live revision fail-closed so a legacy queue failure
/// cannot be cleared without evidence that its remediation ran.
fn legacy_merge_queue_attempt_may_retire(work_db: &WorkDb, active: &CiRemediation) -> bool {
    let Some(revision_id) = active.revision_task_id.as_deref() else {
        return false;
    };
    match work_db.get_work_item(revision_id) {
        Ok(WorkItem::Task(task) | WorkItem::Chore(task)) => matches!(
            task.status,
            crate::work::TaskStatus::InReview | crate::work::TaskStatus::Done | crate::work::TaskStatus::Archived
        ),
        Ok(_) => false,
        Err(err) => {
            tracing::warn!(
                revision_task_id = revision_id,
                ?err,
                "merge poller: failed to read legacy merge-queue fix revision; retaining attempt",
            );
            false
        }
    }
}

/// Argument bundle for [`sweep_stalled_reviewer`]; `review_result_written`
/// says the latest review execution recorded an informative `ReviewResult`.
/// A live pre-merge batch retains the hold even when this is true, regardless
/// of any other setting; its consolidated verdict owns advancement.
pub struct StalledReview<'a> {
    pub task_id: &'a str,
    pub product_id: &'a str,
    pub pr_url: &'a str,
    pub review_result_written: bool,
    /// True when a completion handler is present: a hold with no live pre-merge batch
    /// and no non-terminal `pr_review` is owned by
    /// [`sweep_deferred_review_admission`] so a previous cycle's verdict
    /// cannot skip review of a new head.
    pub skip_unbatched_review_holds: bool,
}

/// Reviewer-fallback: reconcile a task held in `active` after its latest AI
/// reviewer pass either finished without advancing it (missed Stop hook) or
/// ran past the stale threshold. A pass with a durable `ReviewResult` may
/// advance to `in_review`; a pass without one stays in Doing and is re-fired.
/// A live pre-merge batch suppresses both advancement and re-firing, including
/// when a prior execution has written a result; the batch owns its verdict.
pub async fn sweep_stalled_reviewer(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    stalled: StalledReview<'_>,
    pr_checker: &dyn PrStateChecker,
    outcome: &mut SweepOutcome,
) {
    let StalledReview {
        task_id,
        product_id,
        pr_url,
        review_result_written,
        skip_unbatched_review_holds,
    } = stalled;
    let cycle_root = match work_db.resolve_review_cycle_root(task_id) {
        Ok(root) => root,
        Err(error) => {
            tracing::warn!(task_id, ?error, "reviewer-fallback: failed to resolve review cycle");
            return;
        }
    };
    match work_db.has_live_pre_merge_review_batch(&cycle_root) {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(task_id, ?error, "reviewer-fallback: failed to check batch ownership");
            return;
        }
    }
    if skip_unbatched_review_holds && !has_nonterminal_pr_review(work_db, task_id, &cycle_root) {
        return;
    }
    if review_result_written {
        match work_db.advance_pending_review_task_to_in_review(task_id) {
            Ok(true) => {
                tracing::info!(
                    task_id,
                    pr_url,
                    "merge poller: reviewer-fallback advanced task from active to in_review \
                     after confirming a durable ReviewResult",
                );
                publisher
                    .publish_work_item_changed(product_id, task_id, "reviewer_fallback_advanced")
                    .await;
                outcome.reviewer_fallback_advanced += 1;
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(
                    task_id,
                    pr_url,
                    ?err,
                    "merge poller: reviewer-fallback failed to advance reviewed task to in_review",
                );
            }
        }
        return;
    }

    let churn_cutoff =
        boss_engine_utils::epoch_time::now_epoch_secs() - crate::work::ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS;
    let recent_uninformative = match work_db.count_recent_uninformative_pr_review_executions(task_id, churn_cutoff) {
        Ok(count) => count,
        Err(err) => {
            tracing::warn!(
                task_id,
                pr_url,
                ?err,
                "merge poller: failed to count unproductive review attempts"
            );
            return;
        }
    };
    if recent_uninformative >= crate::work::ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD {
        let failing_ids = work_db
            .list_recent_uninformative_pr_review_execution_ids(task_id, churn_cutoff)
            .unwrap_or_default();
        work_db.file_churn_guard_parked_attention(
            task_id,
            "merge_poller_reviewer_fallback",
            recent_uninformative,
            &failing_ids,
            "unproductive pr_review executions",
        );
        tracing::warn!(
            task_id,
            pr_url,
            recent_uninformative,
            threshold = crate::work::ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD,
            "merge poller: reviewer-fallback churn guard parked task without re-firing review",
        );
        return;
    }

    let prior_pr_review_id = match work_db.list_executions(Some(task_id)) {
        Ok(executions) => executions
            .into_iter()
            .rev()
            .find(|execution| execution.kind == boss_protocol::ExecutionKind::PrReview)
            .map(|execution| execution.id),
        Err(err) => {
            tracing::warn!(
                task_id,
                pr_url,
                ?err,
                "merge poller: failed to list executions before reviewer-fallback re-fire"
            );
            return;
        }
    };

    match work_db.request_pr_review(task_id, pr_checker) {
        Ok(execution) => {
            if prior_pr_review_id.as_deref() == Some(execution.id.as_str()) {
                tracing::debug!(
                    task_id,
                    pr_url,
                    execution_id = %execution.id,
                    "merge poller: reviewer-fallback observed an already-queued pr_review; not a re-fire"
                );
                return;
            }
            tracing::info!(
                task_id,
                pr_url,
                execution_id = %execution.id,
                "merge poller: reviewer-fallback re-enqueued a fresh pr_review execution; \
                 task remains in Doing until a ReviewResult is recorded",
            );
            publisher
                .publish_work_item_changed(product_id, task_id, "reviewer_fallback_review_refired")
                .await;
            outcome.reviewer_fallback_review_refired += 1;
            let body = "The automated reviewer for this PR did not complete a review pass. Its \
                 `pr_review` execution either finished without writing a `ReviewResult`, or remained \
                 running past the 10-minute stale threshold. This is distinct from \"reviewed, no \
                 findings.\" The task remains in Doing, and a fresh review has been re-enqueued; \
                 dismiss this item once that pass completes."
                .to_owned();
            if let Err(err) = work_db.create_attention_item(CreateAttentionItemInput {
                execution_id: None,
                work_item_id: Some(task_id.to_owned()),
                kind: boss_engine_storage_values::attention_kinds::PR_REVIEW_DIED_ATTENTION_KIND.to_owned(),
                status: None,
                title: "Automated review did not complete — replacement pending".to_owned(),
                body_markdown: body,
                resolved_at: None,
            }) {
                tracing::warn!(
                    task_id,
                    ?err,
                    "merge poller: failed to file review-missing attention item"
                );
            }
        }
        Err(err) => {
            tracing::warn!(
                task_id,
                pr_url,
                error = %err,
                "merge poller: reviewer-fallback could not re-enqueue a review",
            );
        }
    }
}

fn has_nonterminal_pr_review(work_db: &WorkDb, task_id: &str, cycle_root_id: &str) -> bool {
    let is_live_review = |work_item_id: &str| {
        work_db
            .list_executions(Some(work_item_id))
            .ok()
            .map(|executions| {
                executions.iter().any(|execution| {
                    execution.kind == boss_protocol::ExecutionKind::PrReview && !execution.status.is_terminal()
                })
            })
            .unwrap_or(false)
    };
    is_live_review(task_id) || (cycle_root_id != task_id && is_live_review(cycle_root_id))
}

pub(crate) fn sample_review_pool_gauges(work_db: &WorkDb, outcome: &mut SweepOutcome) {
    match work_db.review_pool_reserved_units() {
        Ok((pre, post)) => outcome.reserved_review_units = pre + post,
        Err(err) => tracing::warn!(?err, "merge poller: failed to sample review-pool reservations"),
    }
    match work_db.list_tasks_awaiting_pre_merge_review_admission() {
        Ok(items) => outcome.deferred_pre_merge_count = items.len(),
        Err(err) => tracing::warn!(?err, "merge poller: failed to sample deferred pre-merge holds"),
    }
}

#[cfg(test)]
mod github_pause_dequeue_tests {
    use super::*;

    #[test]
    fn parse_dequeue_output_stops_chunk_walk_immediately_when_paused() {
        let alias_map = BatchAliasMap::default();
        assert!(
            parse_dequeue_output(Err(boss_github::github_paused_io_error()), &alias_map).is_err(),
            "paused dequeue output must return Err(()) to break the chunk loop immediately"
        );
        assert!(
            parse_dequeue_output(
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe")),
                &alias_map
            )
            .is_ok(),
            "non-paused spawn errors continue remaining chunks"
        );
    }
}
