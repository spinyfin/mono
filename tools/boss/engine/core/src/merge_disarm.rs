//! Confirmed withdrawal of GitHub-native merge requests.
use super::*;
use boss_github::gh_runner::{
    GhRunner, GhRunnerError, MERGE_QUEUE_DISARM_PR_FIELDS, RemovedFromMergeQueueRecord,
    parse_latest_removed_from_merge_queue_event, parse_merge_queue_snapshot,
};

#[derive(Debug)]
pub(super) struct State {
    id: String,
    pub queued: bool,
    pub auto: bool,
    pub merged: bool,
    pub latest_removed_event: Option<RemovedFromMergeQueueRecord>,
}

/// Dequeue was requested for a queued PR, but GitHub has not yet confirmed
/// both `mergeQueueEntry: null` and a fresh `RemovedFromMergeQueueEvent`.
/// Callers must NOT treat `auto_merge_enabled() == Ok(false)` as confirmation.
#[derive(Debug)]
pub(crate) struct DequeueNotConfirmed {
    pub reason: String,
    /// Pre-dequeue `RemovedFromMergeQueueEvent` id observed before sending
    /// `dequeuePullRequest` (`None` if no prior removal event existed).
    pub before_removed_event_id: Option<String>,
}

impl std::fmt::Display for DequeueNotConfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for DequeueNotConfirmed {}

/// The pull request merged while the engine was withdrawing its merge.
#[derive(Debug)]
pub(super) struct MergeCompletedDuringDisarm;

impl std::fmt::Display for MergeCompletedDuringDisarm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("pull request merged while withdrawing the merge")
    }
}

impl std::error::Error for MergeCompletedDuringDisarm {}

/// GitHub reported no queue entry and no auto-merge on a just-accepted request.
/// The projections may still be materializing; the caller should retry later.
#[derive(Debug)]
pub(super) struct MergeStateStillMaterializing;

impl std::fmt::Display for MergeStateStillMaterializing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GitHub merge state has not materialized yet")
    }
}

impl std::error::Error for MergeStateStillMaterializing {}

#[async_trait]
pub(super) trait Client: Send + Sync {
    async fn probe(&self, url: &str) -> Result<State>;
    async fn dequeue(&self, id: &str) -> Result<()>;
    async fn disable(&self, id: &str) -> Result<()>;
}

pub(super) struct Github<'a> {
    pub runner: &'a dyn GhRunner,
}

impl Github<'_> {
    async fn command(&self, query: &str, vars: &[(&str, &str)]) -> Result<serde_json::Value> {
        let value = gh_scope(callers::MERGE_WHEN_READY, self.runner.graphql(query, vars, None))
            .await
            .map_err(|err: GhRunnerError| anyhow!("GitHub merge withdrawal failed: {}", err.message))?;
        if let Some(errors) = value.get("errors") {
            anyhow::bail!("GitHub merge withdrawal failed: {errors}");
        }
        Ok(value)
    }
}

#[async_trait]
impl Client for Github<'_> {
    async fn probe(&self, url: &str) -> Result<State> {
        let (owner, repo, number) =
            boss_github::pr_url::parse_pr_url_parts(url).ok_or_else(|| anyhow!("invalid PR URL: {url}"))?;
        let rate_limit = boss_gh_telemetry::RATE_LIMIT_SELECTION;
        let fields = MERGE_QUEUE_DISARM_PR_FIELDS;
        let query = format!(
            "query($owner:String!,$repo:String!,$number:Int!){{ {rate_limit} repository(owner:$owner,name:$repo){{pullRequest(number:$number){{ {fields} }}}}}}"
        );
        let number = number.to_string();
        let value = self
            .command(&query, &[("owner", owner), ("repo", repo), ("number", &number)])
            .await?;
        let snapshot = parse_merge_queue_snapshot(&value)?;
        let latest_removed_event = parse_latest_removed_from_merge_queue_event(&value);
        Ok(State {
            id: snapshot.node_id,
            queued: snapshot.entry.is_some(),
            auto: snapshot.auto_merge,
            merged: snapshot.pr_state.eq_ignore_ascii_case("MERGED"),
            latest_removed_event,
        })
    }

    async fn dequeue(&self, id: &str) -> Result<()> {
        self.command(
            "mutation($id:ID!){dequeuePullRequest(input:{id:$id}){clientMutationId}}",
            &[("id", id)],
        )
        .await?;
        Ok(())
    }

    async fn disable(&self, id: &str) -> Result<()> {
        self.command(
            "mutation($id:ID!){disablePullRequestAutoMerge(input:{pullRequestId:$id}){clientMutationId}}",
            &[("id", id)],
        )
        .await?;
        Ok(())
    }
}

pub(super) async fn disarm(client: &dyn Client, url: &str) -> Result<()> {
    disarm_with_baseline(client, url, None).await
}

pub(super) async fn disarm_with_baseline(
    client: &dyn Client,
    url: &str,
    persisted_before_removed_id: Option<&str>,
) -> Result<()> {
    disarm_with_guard(
        client,
        url,
        boss_engine_merge_poller::merge_mutation_rate_limit_guard_enabled(),
        persisted_before_removed_id,
    )
    .await
}

/// With `guard` on, a PR that GitHub reports as neither queued nor
/// auto-merging gets no blind dequeue / disable mutations: there is nothing
/// to withdraw yet, and the caller already retries a still-materializing
/// request on a later pass.
///
/// When `persisted_before_removed_id` is `Some(baseline)`, a prior attempt
/// already observed `queued = true` and sent `dequeuePullRequest`; retries MUST
/// NOT complete via `MergeStateStillMaterializing` and MUST observe a newer
/// `RemovedFromMergeQueueEvent` (any non-empty id when `baseline == ""`, or an
/// id different from `baseline` otherwise).
async fn disarm_with_guard(
    client: &dyn Client,
    url: &str,
    guard: bool,
    persisted_before_removed_id: Option<&str>,
) -> Result<()> {
    let state = client.probe(url).await?;
    if state.merged {
        return Err(MergeCompletedDuringDisarm.into());
    }
    let empty = !state.queued && !state.auto;
    if empty {
        if let Some(baseline) = persisted_before_removed_id {
            let baseline_opt = (!baseline.is_empty()).then_some(baseline);
            return match state.latest_removed_event.as_ref() {
                Some(event) if Some(event.id.as_str()) != baseline_opt => {
                    if event.reason.eq_ignore_ascii_case("MERGED") {
                        Err(MergeCompletedDuringDisarm.into())
                    } else {
                        Ok(())
                    }
                }
                _ => Err(DequeueNotConfirmed {
                    reason: "GitHub merge queue withdrawal not confirmed on retry: mergeQueueEntry is null without a fresh RemovedFromMergeQueueEvent".to_owned(),
                    before_removed_event_id: baseline_opt.map(str::to_owned),
                }
                .into()),
            };
        }
        if guard {
            return Err(MergeStateStillMaterializing.into());
        }
    }
    let before_removed_id = persisted_before_removed_id
        .map(|s| (!s.is_empty()).then(|| s.to_owned()))
        .unwrap_or_else(|| state.latest_removed_event.as_ref().map(|ev| ev.id.clone()));
    if state.queued || empty {
        match client.dequeue(&state.id).await {
            Err(err) if !empty => return Err(err),
            _ => {}
        }
    }
    if state.auto || empty {
        match client.disable(&state.id).await {
            Err(err) if !empty => return Err(err),
            _ => {}
        }
    }
    let confirmed = client.probe(url).await?;
    if confirmed.merged {
        return Err(MergeCompletedDuringDisarm.into());
    }
    if confirmed.queued || confirmed.auto {
        let message = format!(
            "GitHub merge withdrawal not confirmed: queued={}, auto_merge={}",
            confirmed.queued, confirmed.auto
        );
        if state.queued || persisted_before_removed_id.is_some() {
            return Err(DequeueNotConfirmed {
                reason: message,
                before_removed_event_id: before_removed_id,
            }
            .into());
        }
        anyhow::bail!("{message}");
    }
    if state.queued || persisted_before_removed_id.is_some() {
        match confirmed.latest_removed_event.as_ref() {
            Some(event) if Some(&event.id) != before_removed_id.as_ref() => {
                if event.reason.eq_ignore_ascii_case("MERGED") {
                    return Err(MergeCompletedDuringDisarm.into());
                }
            }
            _ => {
                return Err(DequeueNotConfirmed {
                    reason: "GitHub merge queue withdrawal not confirmed: mergeQueueEntry is null without a fresh RemovedFromMergeQueueEvent".to_owned(),
                    before_removed_event_id: before_removed_id,
                }
                .into());
            }
        }
    }
    if empty {
        return Err(MergeStateStillMaterializing.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct MockState {
        queued: bool,
        auto: bool,
        merged: bool,
        removed_event: Option<RemovedFromMergeQueueRecord>,
    }

    fn mock_state(queued: bool, auto: bool, merged: bool) -> MockState {
        MockState {
            queued,
            auto,
            merged,
            removed_event: None,
        }
    }

    fn removed(id: &str, reason: &str) -> Option<RemovedFromMergeQueueRecord> {
        Some(RemovedFromMergeQueueRecord {
            id: id.to_owned(),
            reason: reason.to_owned(),
            created_at: Some("2026-12-11T00:00:00Z".to_owned()),
        })
    }

    struct Mock {
        states: Mutex<VecDeque<MockState>>,
        calls: Mutex<Vec<&'static str>>,
        fail: bool,
    }
    #[async_trait]
    impl Client for Mock {
        async fn probe(&self, _: &str) -> Result<State> {
            let next = self.states.lock().unwrap().pop_front().unwrap();
            Ok(State {
                id: "node".into(),
                queued: next.queued,
                auto: next.auto,
                merged: next.merged,
                latest_removed_event: next.removed_event,
            })
        }
        async fn dequeue(&self, id: &str) -> Result<()> {
            assert_eq!(id, "node");
            self.calls.lock().unwrap().push("dequeue");
            anyhow::ensure!(!self.fail, "GitHub unavailable");
            Ok(())
        }
        async fn disable(&self, id: &str) -> Result<()> {
            assert_eq!(id, "node");
            self.calls.lock().unwrap().push("disable");
            Ok(())
        }
    }

    #[tokio::test]
    async fn withdraws_and_confirms() {
        for (initial, confirmed, expected) in [
            (
                mock_state(true, false, false),
                MockState {
                    queued: false,
                    auto: false,
                    merged: false,
                    removed_event: removed("RMQE_1", "MANUALLY_REMOVED"),
                },
                vec!["dequeue"],
            ),
            (
                mock_state(false, true, false),
                mock_state(false, false, false),
                vec!["disable"],
            ),
            (
                mock_state(true, true, false),
                MockState {
                    queued: false,
                    auto: false,
                    merged: false,
                    removed_event: removed("RMQE_2", "MANUALLY_REMOVED"),
                },
                vec!["dequeue", "disable"],
            ),
        ] {
            let mock = Mock {
                states: Mutex::new([initial, confirmed].into()),
                calls: Mutex::new(vec![]),
                fail: false,
            };
            disarm(&mock, "url").await.unwrap();
            assert_eq!(*mock.calls.lock().unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn unguarded_empty_probe_still_attempts_withdrawal_and_does_not_complete() {
        let mock = Mock {
            states: Mutex::new([mock_state(false, false, false), mock_state(false, false, false)].into()),
            calls: Mutex::new(vec![]),
            fail: false,
        };
        let err = disarm_with_guard(&mock, "url", false, None).await.unwrap_err();
        assert!(err.is::<MergeStateStillMaterializing>(), "{err:#}");
        assert_eq!(*mock.calls.lock().unwrap(), ["dequeue", "disable"]);
    }

    #[tokio::test]
    async fn guarded_empty_probe_sends_no_mutations() {
        let mock = Mock {
            states: Mutex::new([mock_state(false, false, false)].into()),
            calls: Mutex::new(vec![]),
            fail: false,
        };
        let err = disarm_with_guard(&mock, "url", true, None).await.unwrap_err();
        assert!(err.is::<MergeStateStillMaterializing>(), "{err:#}");
        assert!(mock.calls.lock().unwrap().is_empty(), "no blind dequeue or disable");
        assert!(mock.states.lock().unwrap().is_empty(), "exactly one probe");
    }

    #[tokio::test]
    async fn guarded_armed_probe_still_withdraws() {
        let mock = Mock {
            states: Mutex::new(
                [
                    mock_state(true, true, false),
                    MockState {
                        queued: false,
                        auto: false,
                        merged: false,
                        removed_event: removed("RMQE_3", "MANUALLY_REMOVED"),
                    },
                ]
                .into(),
            ),
            calls: Mutex::new(vec![]),
            fail: false,
        };
        disarm_with_guard(&mock, "url", true, None).await.unwrap();
        assert_eq!(*mock.calls.lock().unwrap(), ["dequeue", "disable"]);
    }

    #[tokio::test]
    async fn a_merge_between_probe_and_confirmation_leaves_the_obligation() {
        let mock = Mock {
            states: Mutex::new([mock_state(true, false, false), mock_state(false, false, true)].into()),
            calls: Mutex::new(vec![]),
            fail: false,
        };
        let err = disarm(&mock, "url").await.unwrap_err();
        assert!(err.is::<MergeCompletedDuringDisarm>(), "{err:#}");
        assert_eq!(*mock.calls.lock().unwrap(), ["dequeue"]);
    }

    #[tokio::test]
    async fn rejects_failure_and_unconfirmed_success() {
        for fail in [true, false] {
            let mock = Mock {
                states: Mutex::new([mock_state(true, false, false), mock_state(true, false, false)].into()),
                calls: Mutex::new(vec![]),
                fail,
            };
            let error = disarm(&mock, "url").await.unwrap_err();
            if fail {
                assert!(error.to_string().contains("GitHub unavailable"), "{error:#}");
            } else {
                assert!(error.is::<DequeueNotConfirmed>(), "{error:#}");
            }
        }
    }

    #[tokio::test]
    async fn dequeue_requires_fresh_removed_from_merge_queue_event() {
        // Null mergeQueueEntry without any RemovedFromMergeQueueEvent is NOT confirmed.
        let no_event = Mock {
            states: Mutex::new([mock_state(true, false, false), mock_state(false, false, false)].into()),
            calls: Mutex::new(vec![]),
            fail: false,
        };
        let err = disarm(&no_event, "url").await.unwrap_err();
        assert!(err.is::<DequeueNotConfirmed>(), "{err:#}");

        // Stale pre-existing event id is NOT confirmation of the new dequeue.
        let stale_event = Mock {
            states: Mutex::new(
                [
                    MockState {
                        queued: true,
                        auto: false,
                        merged: false,
                        removed_event: removed("RMQE_OLD", "FAILED_CHECKS"),
                    },
                    MockState {
                        queued: false,
                        auto: false,
                        merged: false,
                        removed_event: removed("RMQE_OLD", "FAILED_CHECKS"),
                    },
                ]
                .into(),
            ),
            calls: Mutex::new(vec![]),
            fail: false,
        };
        let err = disarm(&stale_event, "url").await.unwrap_err();
        assert!(err.is::<DequeueNotConfirmed>(), "{err:#}");

        // Removed event with reason MERGED signals MergeCompletedDuringDisarm.
        let merged_event = Mock {
            states: Mutex::new(
                [
                    mock_state(true, false, false),
                    MockState {
                        queued: false,
                        auto: false,
                        merged: false,
                        removed_event: removed("RMQE_MERGED", "MERGED"),
                    },
                ]
                .into(),
            ),
            calls: Mutex::new(vec![]),
            fail: false,
        };
        let err = disarm(&merged_event, "url").await.unwrap_err();
        assert!(err.is::<MergeCompletedDuringDisarm>(), "{err:#}");
    }

    #[tokio::test]
    async fn retry_with_persisted_baseline_requires_newer_removed_event_even_when_empty() {
        // After an initial DequeueNotConfirmed with baseline "RMQE_OLD", a
        // retry that sees queued=false and still "RMQE_OLD" must stay
        // DequeueNotConfirmed (never MergeStateStillMaterializing).
        let still_stale = Mock {
            states: Mutex::new(
                [MockState {
                    queued: false,
                    auto: false,
                    merged: false,
                    removed_event: removed("RMQE_OLD", "FAILED_CHECKS"),
                }]
                .into(),
            ),
            calls: Mutex::new(vec![]),
            fail: false,
        };
        let err = disarm_with_guard(&still_stale, "url", true, Some("RMQE_OLD"))
            .await
            .unwrap_err();
        assert!(err.is::<DequeueNotConfirmed>(), "{err:#}");

        // Once a newer RemovedFromMergeQueueEvent arrives, confirmation succeeds.
        let confirmed = Mock {
            states: Mutex::new(
                [MockState {
                    queued: false,
                    auto: false,
                    merged: false,
                    removed_event: removed("RMQE_NEW", "MANUALLY_REMOVED"),
                }]
                .into(),
            ),
            calls: Mutex::new(vec![]),
            fail: false,
        };
        disarm_with_guard(&confirmed, "url", true, Some("RMQE_OLD"))
            .await
            .unwrap();
    }

    type GraphQlCall = (String, Vec<(String, String)>);

    struct ScriptedGh {
        responses: Mutex<VecDeque<std::result::Result<serde_json::Value, GhRunnerError>>>,
        calls: Mutex<Vec<GraphQlCall>>,
    }

    #[async_trait]
    impl GhRunner for ScriptedGh {
        async fn graphql(
            &self,
            query: &str,
            vars: &[(&str, &str)],
            _: Option<&str>,
        ) -> std::result::Result<serde_json::Value, GhRunnerError> {
            self.calls.lock().unwrap().push((
                query.to_owned(),
                vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
            ));
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("no more GraphQL responses")
        }
        async fn rest_get(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> std::result::Result<boss_github::gh_runner::GhResponse, GhRunnerError> {
            unimplemented!("merge withdrawal does not use REST GET")
        }
        async fn rest_patch(
            &self,
            _: &str,
            _: &[(&str, &str)],
            _: Option<&str>,
        ) -> std::result::Result<boss_github::gh_runner::GhResponse, GhRunnerError> {
            unimplemented!("merge withdrawal does not use REST PATCH")
        }
        async fn rest_post(
            &self,
            _: &str,
            _: &serde_json::Value,
            _: Option<&str>,
        ) -> std::result::Result<boss_github::gh_runner::GhResponse, GhRunnerError> {
            unimplemented!("merge withdrawal does not use REST POST")
        }
    }

    fn pr_body(id: &str, state: &str, queue: serde_json::Value, auto: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"data": {"repository": {"pullRequest": {
            "id": id, "state": state, "headRefOid": "abc",
            "mergeQueueEntry": queue, "autoMergeRequest": auto
        }}}})
    }

    fn github<'a>(runner: &'a ScriptedGh) -> Github<'a> {
        Github { runner }
    }

    const PR: &str = "https://github.com/example/repo/pull/42";

    #[tokio::test]
    async fn production_client_parses_queued_auto_merged_and_errors() {
        let queued = pr_body(
            "PR_1",
            "OPEN",
            serde_json::json!({"id": "MQE_1"}),
            serde_json::Value::Null,
        );
        let auto = pr_body(
            "PR_1",
            "OPEN",
            serde_json::Value::Null,
            serde_json::json!({"enabledAt": "2026-01-01T00:00:00Z"}),
        );
        let merged = pr_body("PR_1", "MERGED", serde_json::Value::Null, serde_json::Value::Null);
        let missing = serde_json::json!({"data": {"repository": {"pullRequest": {
            "id": "PR_1", "state": "OPEN", "headRefOid": "abc", "mergeQueueEntry": null
        }}}});
        let errors = serde_json::json!({"errors": [{"message": "boom"}]});
        let runner = ScriptedGh {
            responses: Mutex::new(
                [
                    Ok(queued),
                    Ok(auto),
                    Ok(merged),
                    Ok(missing),
                    Ok(errors),
                    Err(GhRunnerError::transient("network")),
                ]
                .into(),
            ),
            calls: Mutex::new(vec![]),
        };
        let client = github(&runner);
        let queued = client.probe(PR).await.unwrap();
        assert!(queued.queued && !queued.auto && !queued.merged && queued.id == "PR_1");
        let auto_only = client.probe(PR).await.unwrap();
        assert!(!auto_only.queued && auto_only.auto && !auto_only.merged);
        let merged_state = client.probe(PR).await.unwrap();
        assert!(merged_state.merged && !merged_state.queued && !merged_state.auto);
        assert!(
            client.probe(PR).await.unwrap_err().to_string().contains("omitted"),
            "a missing autoMergeRequest field is an error"
        );
        assert!(
            client.probe(PR).await.unwrap_err().to_string().contains("boom"),
            "GraphQL errors fail the probe"
        );
        assert!(client.probe(PR).await.unwrap_err().to_string().contains("network"));
        let probe = &runner.calls.lock().unwrap()[0];
        assert!(probe.0.contains(MERGE_QUEUE_DISARM_PR_FIELDS), "{}", probe.0);
        assert!(probe.0.contains(boss_gh_telemetry::RATE_LIMIT_SELECTION), "{}", probe.0);
        assert_eq!(
            probe.1,
            [
                ("owner".into(), "example".into()),
                ("repo".into(), "repo".into()),
                ("number".into(), "42".into())
            ]
        );
    }

    #[tokio::test]
    async fn dequeue_mutation_sends_the_pr_node_id() {
        let runner = ScriptedGh {
            responses: Mutex::new([Ok(serde_json::json!({"data": {"dequeuePullRequest": null}}))].into()),
            calls: Mutex::new(vec![]),
        };
        github(&runner).dequeue("PR_1").await.unwrap();
        let (query, vars) = &runner.calls.lock().unwrap()[0];
        assert!(query.contains("dequeuePullRequest(input:{id:$id})"), "{query}");
        assert!(!query.contains("pullRequestId"), "{query}");
        assert_eq!(vars, &[("id".into(), "PR_1".into())]);
    }
}
