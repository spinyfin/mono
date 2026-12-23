//! Every GraphQL query the merge poller sends is valid against GitHub's
//! public schema, and a query GitHub rejects as invalid is failed for the
//! pass instead of being retried in halves and per PR.
//!
//! The probe tests drive `CommandMergeProbe` through its `gh` seam and check
//! the queries it actually sent, so a selection-set change is validated
//! without a hand-kept copy of the query.

use super::*;
use crate::probe::{FULL_PROBE_CHUNK_SIZE, ProbeDepth};
use crate::probe_budget::PassProbe;
use boss_observation_contracts::ci_observations::CiCompleteness;
use std::os::unix::process::ExitStatusExt;
use std::sync::Mutex as StdMutex;

const PR_BASE: &str = "https://github.com/foo/bar/pull";

fn urls(count: usize) -> Vec<String> {
    (1..=count).map(|n| format!("{PR_BASE}/{n}")).collect()
}

fn output(success: bool, stdout: &serde_json::Value) -> std::io::Result<std::process::Output> {
    Ok(std::process::Output {
        status: std::process::ExitStatus::from_raw(if success { 0 } else { 256 }),
        stdout: stdout.to_string().into_bytes(),
        stderr: if success {
            Vec::new()
        } else {
            b"gh: GraphQL error".to_vec()
        },
    })
}

fn assert_valid(query: &str) {
    if let Err(errors) = boss_github_graphql_schema::validate_query(query) {
        panic!("GitHub would reject this query:\n{errors}\n\nquery: {query}");
    }
}

/// `(pr alias, PR number)` for each `pullRequest(number: N)` in `query`.
fn queried(query: &str) -> Vec<(String, u64)> {
    query
        .match_indices("pullRequest(number: ")
        .map(|(at, matched)| {
            let number: String = query[at + matched.len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            let alias_end = query[..at].rfind(':').unwrap();
            let alias_start = query[..alias_end].rfind(' ').unwrap() + 1;
            (query[alias_start..alias_end].to_owned(), number.parse().unwrap())
        })
        .collect()
}

type Calls = Arc<StdMutex<Vec<Vec<String>>>>;

/// A runner that records every `gh` call and answers it with `respond`.
fn recording(
    calls: &Calls,
    respond: impl Fn(&[String]) -> std::io::Result<std::process::Output> + Send + Sync + 'static,
) -> CommandMergeProbe {
    let calls = calls.clone();
    let mut probe = CommandMergeProbe::new();
    probe.test_runner = Some(Arc::new(move |args| {
        calls.lock().unwrap().push(args.clone());
        let result = respond(&args);
        Box::pin(async move { result })
    }));
    probe
}

fn graphql_queries(calls: &Calls) -> Vec<String> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|args| args.get(1).map(String::as_str) == Some("graphql"))
        .map(|args| {
            let query = args.iter().find_map(|arg| arg.strip_prefix("query=")).unwrap();
            query.to_owned()
        })
        .collect()
}

/// An open PR whose first rollup page holds one required and one optional
/// status and says another page follows, so the probe also sends its
/// rollup-continuation query.
fn open_node_with_next_page(number: u64) -> serde_json::Value {
    serde_json::json!({
        "state": "OPEN",
        "mergeable": "MERGEABLE",
        "mergeStateStatus": "CLEAN",
        "baseRefName": "main",
        "headRefOid": format!("head-{number}"),
        "updatedAt": "2026-12-13T00:00:00Z",
        "commits": {"nodes": [{"commit": {
            "oid": format!("head-{number}"),
            "statusCheckRollup": {"contexts": {
                "totalCount": 3,
                "pageInfo": {"hasNextPage": true, "endCursor": "cursor-1"},
                "nodes": [
                    {"__typename": "StatusContext", "context": "ci/required", "state": "SUCCESS", "isRequired": true},
                    {"__typename": "StatusContext", "context": "ci/optional", "state": "FAILURE", "isRequired": false},
                ],
            }},
        }}]},
    })
}

fn continuation_page() -> serde_json::Value {
    serde_json::json!({"commits": {"nodes": [{"commit": {"oid": "head", "statusCheckRollup": {"contexts": {
        "pageInfo": {"hasNextPage": false, "endCursor": null},
        "nodes": [{"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS", "isRequired": true}],
    }}}}]}})
}

/// A GitHub that answers every aliased PR in a probe or continuation query.
fn answer(args: &[String]) -> std::io::Result<std::process::Output> {
    let query = args
        .iter()
        .find_map(|arg| arg.strip_prefix("query="))
        .unwrap_or_default();
    let continuation = query.contains("after:");
    let nodes: serde_json::Map<String, serde_json::Value> = queried(query)
        .into_iter()
        .map(|(alias, number)| {
            let node = if continuation {
                continuation_page()
            } else {
                open_node_with_next_page(number)
            };
            (alias, node)
        })
        .collect();
    output(true, &serde_json::json!({"data": {"repo0": nodes}}))
}

#[tokio::test]
async fn every_query_a_full_probe_sends_is_valid_against_the_github_schema() {
    let calls = Calls::default();
    let probe = recording(&calls, answer);

    let results = probe.probe_batch(&urls(3)).await;

    assert!(results.values().all(Result::is_ok), "{results:?}");
    let queries = graphql_queries(&calls);
    assert!(
        queries.iter().any(|query| query.contains("after:")),
        "the rollup continuation query was exercised: {queries:?}"
    );
    for query in &queries {
        assert_valid(query);
    }
}

#[tokio::test]
async fn every_query_a_shallow_probe_sends_is_valid_against_the_github_schema() {
    let calls = Calls::default();
    let probe = recording(&calls, answer);

    let _ = probe.probe_chunked(&urls(3), ProbeDepth::Shallow).await;

    let queries = graphql_queries(&calls);
    assert!(!queries.is_empty());
    for query in &queries {
        assert_valid(query);
    }
}

#[test]
fn the_other_merge_poller_queries_are_valid_against_the_github_schema() {
    let urls = urls(2);
    let parsed: HashMap<String, (String, String, u64)> = urls
        .iter()
        .map(|url| {
            let (owner, repo, number) = parse_pr_url_parts(url).unwrap();
            (url.clone(), (owner.to_owned(), repo.to_owned(), number))
        })
        .collect();
    let (dequeue, _) = crate::probe::build_batch_query(&urls, &parsed, crate::DEQUEUE_EVENTS_FIELDS);
    assert_valid(&dequeue);
    assert_valid(crate::queue_capability::MERGE_QUEUE_CAPABILITY_QUERY);
    assert_valid(&crate::poll_metrics::rate_limit_refresh_query());
}

/// `isRequired` answers "required for which PR", so each aliased PR asks it
/// with its own number, and the answer reaches the probe's check list.
#[tokio::test]
async fn is_required_is_asked_per_pr_and_read_back() {
    let calls = Calls::default();
    let probe = recording(&calls, answer);

    let results = probe
        .probe_batch(&[format!("{PR_BASE}/7"), format!("{PR_BASE}/42")])
        .await;

    let first = &graphql_queries(&calls)[0];
    assert!(first.contains("pullRequest(number: 7) {"));
    assert!(first.contains("isRequired(pullRequestNumber: 7)"));
    assert!(first.contains("isRequired(pullRequestNumber: 42)"));
    assert!(!first.contains(crate::probe::PR_NUMBER_PLACEHOLDER));
    let probe = results[&format!("{PR_BASE}/42")].as_ref().unwrap();
    let required = |name: &str| probe.pr_checks.iter().find(|c| c.name == name).unwrap().is_required;
    assert!(required("ci/required"));
    assert!(!required("ci/optional"));
    assert!(required("build"), "a continuation page's leaves carry it too");
}

/// GitHub's response to the query that shipped with `isRequired` selected
/// directly on the rollup union: no `data`, one validation error.
fn selection_mismatch() -> serde_json::Value {
    serde_json::json!({"errors": [{
        "path": ["query", "repo0", "pr0", "commits", "nodes", "commit", "statusCheckRollup", "contexts", "nodes", "isRequired"],
        "extensions": {"code": "selectionMismatch", "nodeName": "StatusCheckRollupContext"},
        "locations": [{"line": 1, "column": 140}],
        "message": "Selections can't be made directly on unions (see selections on StatusCheckRollupContext)",
    }]})
}

/// A query GitHub rejects as invalid costs one call for the pass: no halving,
/// no per-PR fallback, an error for every PR naming GitHub's message, and a
/// rejection recorded in the pass trace. The remaining chunks are aborted
/// because the same request-level failure would repeat for each of them.
#[tokio::test]
async fn a_rejected_query_is_not_retried_in_halves_or_per_pr() {
    let calls = Calls::default();
    let probe = recording(&calls, |args| {
        assert_eq!(
            args.get(1).map(String::as_str),
            Some("graphql"),
            "no per-PR fallback: {args:?}"
        );
        output(false, &selection_mismatch())
    });
    let state = PassState::default();
    state.trace.begin();
    let pass_probe = PassProbe {
        inner: &probe,
        state: &state,
        pass_end: None,
    };
    let all = urls(FULL_PROBE_CHUNK_SIZE * 2);

    let results = pass_probe.probe_batch(&all).await;

    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "the rejected query aborts remaining chunks"
    );
    assert_eq!(results.len(), all.len());
    for url in &all {
        let err = results[url].as_ref().unwrap_err();
        assert!(err.starts_with(crate::query_rejection::QUERY_REJECTED), "{err}");
        assert!(err.contains("Selections can't be made directly on unions"), "{err}");
    }
    let rejected = state.trace.probe_work("probe_query_rejected");
    assert_eq!(rejected.attempted, 1);
    assert_eq!(rejected.deferred, FULL_PROBE_CHUNK_SIZE);
}

/// A rejection that arrives with a zero exit status is handled the same way.
#[tokio::test]
async fn a_rejected_query_with_a_successful_exit_is_not_retried() {
    let calls = Calls::default();
    let probe = recording(&calls, |_| output(true, &selection_mismatch()));

    let results = probe.probe_batch(&urls(4)).await;

    assert_eq!(calls.lock().unwrap().len(), 1);
    assert!(results.values().all(|r| {
        r.as_ref()
            .unwrap_err()
            .starts_with(crate::query_rejection::QUERY_REJECTED)
    }));
}

/// A failure that may be size- or load-related (here GitHub's execution
/// timeout, which carries `data: null`) still retries in halves.
#[tokio::test]
async fn an_execution_timeout_still_retries_in_halves() {
    let calls = Calls::default();
    let probe = recording(&calls, |args| {
        let query = args
            .iter()
            .find_map(|arg| arg.strip_prefix("query="))
            .unwrap_or_default();
        if queried(query).len() > 1 {
            output(
                false,
                &serde_json::json!({"data": null, "errors": [{"message": "Something went wrong while executing your query. This may be the result of a timeout, or it could be a GitHub bug."}]}),
            )
        } else {
            answer(args)
        }
    });

    let results = probe.probe_batch(&urls(4)).await;

    assert!(results.values().all(Result::is_ok), "{results:?}");
    let sizes: Vec<usize> = graphql_queries(&calls)
        .iter()
        .map(|q| queried(q).len())
        .filter(|n| *n > 0)
        .collect();
    assert_eq!(
        &sizes[..3],
        &[4, 2, 1],
        "the batch was halved down to single PRs: {sizes:?}"
    );
}

#[test]
fn only_request_errors_are_classified_as_rejections() {
    use crate::query_rejection::request_error_messages;
    assert_eq!(
        request_error_messages(&selection_mismatch()),
        Some(vec![
            "Selections can't be made directly on unions (see selections on StatusCheckRollupContext)".to_owned()
        ])
    );
    let parse_error = serde_json::json!({"errors": [{"message": "Parse error on \"}\" (RCURLY) at [1, 5]"}]});
    assert!(request_error_messages(&parse_error).is_some());
    let missing_argument = serde_json::json!({"errors": [{"message": "Field 'pullRequest' is missing required arguments: number", "extensions": {"code": "missingRequiredArguments"}}]});
    assert!(request_error_messages(&missing_argument).is_some());

    // Quota and size limits depend on the batch, not the query's validity.
    let rate_limited = serde_json::json!({"errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}]});
    assert_eq!(request_error_messages(&rate_limited), None);
    let node_limit = serde_json::json!({"errors": [{"type": "MAX_NODE_LIMIT_EXCEEDED", "message": "too many nodes"}]});
    assert_eq!(request_error_messages(&node_limit), None);
    // A response with `data`, even null, reached execution.
    let timeout =
        serde_json::json!({"data": null, "errors": [{"message": "Something went wrong", "extensions": {"code": "x"}}]});
    assert_eq!(request_error_messages(&timeout), None);
    let unresolved = serde_json::json!({"data": {"repo0": {"pr0": null}}, "errors": [{"type": "NOT_FOUND", "path": ["repo0", "pr0"], "message": "Could not resolve"}]});
    assert_eq!(request_error_messages(&unresolved), None);
    // An error with neither a validation code nor a parse message is not
    // known to be deterministic.
    let unknown = serde_json::json!({"errors": [{"message": "Something went wrong"}]});
    assert_eq!(request_error_messages(&unknown), None);
}

/// Probes one PR whose rollup spans two pages of three contexts in total, with
/// the second page altered by `alter`.
async fn two_page_completeness(alter: fn(&mut serde_json::Value)) -> CiCompleteness {
    let calls = Calls::default();
    let probe = recording(&calls, move |args| {
        let query = args
            .iter()
            .find_map(|arg| arg.strip_prefix("query="))
            .unwrap_or_default();
        let nodes: serde_json::Map<String, serde_json::Value> = queried(query)
            .into_iter()
            .map(|(alias, number)| {
                let node = if query.contains("after:") {
                    let mut page = continuation_page();
                    page["commits"]["nodes"][0]["commit"]["oid"] = format!("head-{number}").into();
                    alter(&mut page);
                    page
                } else {
                    open_node_with_next_page(number)
                };
                (alias, node)
            })
            .collect();
        output(true, &serde_json::json!({"data": {"repo0": nodes}}))
    });
    let url = format!("{PR_BASE}/7");
    let mut results = probe.probe_batch(std::slice::from_ref(&url)).await;
    let checks = results.remove(&url).unwrap().unwrap().ci_checks.unwrap();
    checks.completeness
}

#[tokio::test]
async fn a_rollup_read_to_its_last_page_is_complete() {
    assert_eq!(two_page_completeness(|_| {}).await, CiCompleteness::Complete);
}

#[tokio::test]
async fn a_rollup_not_proven_exhausted_on_one_head_stays_incomplete() {
    let alterations: [fn(&mut serde_json::Value); 3] = [
        |page| page["commits"]["nodes"][0]["commit"]["oid"] = "moved".into(),
        // Every extra page says another follows, so the page cap ends the walk.
        |page| {
            page["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["pageInfo"] =
                serde_json::json!({"hasNextPage": true, "endCursor": "again"});
        },
        // Fewer contexts than the first page counted.
        |page| {
            page["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"] = serde_json::json!([]);
        },
    ];
    for alter in alterations {
        assert!(matches!(
            two_page_completeness(alter).await,
            CiCompleteness::Incomplete { .. }
        ));
    }
}
