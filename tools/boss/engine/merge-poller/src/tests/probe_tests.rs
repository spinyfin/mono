use super::*;

/// Mapping table for the parser's `(raw_state × mergeable ×
/// mergeStateStatus)` rules. The truth table here mirrors the
/// design doc's Q1 classification rules and guards against future
/// tweaks rewriting them silently.
#[test]
fn parse_probe_covers_state_mergeable_status_matrix() {
    struct Case {
        label: &'static str,
        state: &'static str,
        merged_at: &'static str,
        mergeable: &'static str,
        merge_state_status: &'static str,
        base_ref_oid: &'static str,
        expect: PrLifecycleState,
        expect_base: Option<&'static str>,
    }
    let cases = [
        Case {
            label: "MERGED carries through even if mergeable is empty",
            state: "MERGED",
            merged_at: "2026-05-09T12:00:00Z",
            mergeable: "",
            merge_state_status: "",
            base_ref_oid: "abc",
            expect: PrLifecycleState::Merged,
            expect_base: Some("abc"),
        },
        Case {
            label: "non-empty mergedAt overrides state=OPEN (edge: GH lag)",
            state: "OPEN",
            merged_at: "2026-05-09T12:00:00Z",
            mergeable: "MERGEABLE",
            merge_state_status: "CLEAN",
            base_ref_oid: "abc",
            expect: PrLifecycleState::Merged,
            expect_base: Some("abc"),
        },
        Case {
            label: "CLOSED without merged falls to ClosedUnmerged",
            state: "CLOSED",
            merged_at: "",
            mergeable: "",
            merge_state_status: "",
            base_ref_oid: "abc",
            expect: PrLifecycleState::ClosedUnmerged,
            expect_base: Some("abc"),
        },
        Case {
            label: "OPEN + MERGEABLE/CLEAN is Clean",
            state: "OPEN",
            merged_at: "",
            mergeable: "MERGEABLE",
            merge_state_status: "CLEAN",
            base_ref_oid: "abc",
            expect: PrLifecycleState::Open(OpenPrStatus::clean()),
            expect_base: Some("abc"),
        },
        Case {
            label: "OPEN + CONFLICTING/DIRTY is Conflict",
            state: "OPEN",
            merged_at: "",
            mergeable: "CONFLICTING",
            merge_state_status: "DIRTY",
            base_ref_oid: "abc",
            expect: PrLifecycleState::Open(OpenPrStatus::conflict_only()),
            expect_base: Some("abc"),
        },
        Case {
            label: "CONFLICTING is Conflict even when mergeStateStatus has not reached DIRTY",
            state: "OPEN",
            merged_at: "",
            mergeable: "CONFLICTING",
            merge_state_status: "UNKNOWN",
            base_ref_oid: "abc",
            expect: PrLifecycleState::Open(OpenPrStatus::conflict_only()),
            expect_base: Some("abc"),
        },
        Case {
            label: "CONFLICTING + BLOCKED is still a conflict (branch protection coexists)",
            state: "OPEN",
            merged_at: "",
            mergeable: "CONFLICTING",
            merge_state_status: "BLOCKED",
            base_ref_oid: "abc",
            expect: PrLifecycleState::Open(OpenPrStatus::conflict_only()),
            expect_base: Some("abc"),
        },
        Case {
            label: "DIRTY without CONFLICTING falls to Clean (lag protection)",
            state: "OPEN",
            merged_at: "",
            mergeable: "MERGEABLE",
            merge_state_status: "DIRTY",
            base_ref_oid: "abc",
            expect: PrLifecycleState::Open(OpenPrStatus::clean()),
            expect_base: Some("abc"),
        },
        Case {
            label: "UNKNOWN mergeable maps to Unknown (indeterminate; skip conflict transitions)",
            state: "OPEN",
            merged_at: "",
            mergeable: "UNKNOWN",
            merge_state_status: "UNKNOWN",
            base_ref_oid: "abc",
            expect: PrLifecycleState::Open(OpenPrStatus::unknown_mergeability()),
            expect_base: Some("abc"),
        },
        Case {
            label: "BEHIND is mergeable; not a conflict",
            state: "OPEN",
            merged_at: "",
            mergeable: "MERGEABLE",
            merge_state_status: "BEHIND",
            base_ref_oid: "abc",
            expect: PrLifecycleState::Open(OpenPrStatus::clean()),
            expect_base: Some("abc"),
        },
        Case {
            label: "empty base ref is None",
            state: "OPEN",
            merged_at: "",
            mergeable: "MERGEABLE",
            merge_state_status: "CLEAN",
            base_ref_oid: "",
            expect: PrLifecycleState::Open(OpenPrStatus::clean()),
            expect_base: None,
        },
    ];
    for case in cases {
        let body = json_doc(
            case.state,
            case.merged_at,
            case.mergeable,
            case.merge_state_status,
            (case.base_ref_oid, ""),
            &[],
            serde_json::json!([{"name":"ci", "conclusion":"SUCCESS"}]),
        );
        let probe = parse_probe_json("https://example.test/pr/1", &body, None).unwrap();
        assert_eq!(
            probe.state, case.expect,
            "case `{}`: state mismatch (body: {:?})",
            case.label, body,
        );
        assert_eq!(
            probe.base_ref_oid.as_deref(),
            case.expect_base,
            "case `{}`: base_ref_oid mismatch",
            case.label,
        );
        assert!(
            probe.labels.is_empty(),
            "case `{}`: labels mismatch (none expected)",
            case.label,
        );
    }
}

/// Labels arrive as an array of `{name, …}` objects from gh. Empty
/// stays empty; the conflict-watch opt-out uses these to honour
/// the per-PR `boss/no-auto-rebase` label.
#[test]
fn parse_probe_parses_labels_column() {
    let body = json_doc(
        "OPEN",
        "",
        "MERGEABLE",
        "CLEAN",
        ("abc", ""),
        &["needs-review", "boss/no-auto-rebase"],
        serde_json::json!([]),
    );
    let probe = parse_probe_json("https://example.test/pr/2", &body, None).unwrap();
    assert_eq!(
        probe.labels,
        vec!["needs-review".to_owned(), "boss/no-auto-rebase".to_owned()],
    );

    let body_empty = json_doc(
        "OPEN",
        "",
        "MERGEABLE",
        "CLEAN",
        ("abc", ""),
        &[],
        serde_json::json!([]),
    );
    let probe_empty = parse_probe_json("https://example.test/pr/3", &body_empty, None).unwrap();
    assert!(probe_empty.labels.is_empty());
}

/// [`flatten_batched_pr_node`] reshapes the batched GraphQL response's
/// `{ nodes: [...] }` connections (labels/reviews/statusCheckRollup)
/// into the flat arrays `gh pr view --json` produces, so
/// [`parse_probe_json`] can consume either shape identically. This
/// pins that reshaping and round-trips the result through
/// `parse_probe_json` to confirm the two probe paths agree.
#[test]
fn flatten_batched_pr_node_matches_gh_pr_view_shape() {
    let node = serde_json::json!({
        "state": "OPEN",
        "mergedAt": null,
        "closedAt": null,
        "mergeable": "MERGEABLE",
        "mergeStateStatus": "CLEAN",
        "baseRefOid": "abc",
        "headRefOid": "def",
        "headRefName": "feature",
        "baseRefName": "main",
        "labels": { "nodes": [{ "name": "needs-review" }, { "name": "boss/no-auto-rebase" }] },
        "reviewDecision": "APPROVED",
        "reviews": { "nodes": [{ "author": { "login": "alice" }, "state": "APPROVED" }] },
        "mergeQueueEntry": null,
        "commits": {
            "nodes": [{
                "commit": {
                    "oid": "def",
                    "statusCheckRollup": {
                        "contexts": {
                            "totalCount": 1,
                            "pageInfo": {"hasNextPage": false},
                            "nodes": [{
                                "__typename": "CheckRun",
                                "name": "bazel-test",
                                "status": "COMPLETED",
                                "conclusion": "SUCCESS",
                                "detailsUrl": "https://github.com/o/r/actions/runs/1/job/2",
                            }]
                        }
                    }
                }
            }]
        },
    });
    let flat = flatten_batched_pr_node(&node);
    assert_eq!(
        flat["labels"],
        serde_json::json!([{ "name": "needs-review" }, { "name": "boss/no-auto-rebase" }])
    );
    assert_eq!(
        flat["reviews"],
        serde_json::json!([{ "author": { "login": "alice" }, "state": "APPROVED" }])
    );
    assert_eq!(flat["statusCheckRollup"][0]["name"], "bazel-test");
    assert_eq!(flat["mergeable"], "MERGEABLE");

    let probe = parse_probe_json("https://github.com/o/r/pull/1", &flat.to_string(), None).unwrap();
    assert_eq!(probe.state, PrLifecycleState::Open(OpenPrStatus::clean()));
    assert!(
        probe.ci_checks.as_ref().unwrap().settled(),
        "a verified complete green rollup settles"
    );
    assert_eq!(
        probe.labels,
        vec!["needs-review".to_owned(), "boss/no-auto-rebase".to_owned()]
    );
    assert_eq!(
        probe.review,
        PrReviewState::Approved {
            reviewers: vec!["alice".to_owned()]
        }
    );
    assert!(!probe.in_merge_queue);
}

/// Draft state and node id survive both probe shapes, and a response that
/// lacks them stays unknown instead of reading as "not a draft".
#[test]
fn draft_state_and_node_id_are_read_from_both_probe_shapes() {
    let node = serde_json::json!({"state": "OPEN", "id": "PR_node", "isDraft": true});
    for body in [node.to_string(), flatten_batched_pr_node(&node).to_string()] {
        let probe = parse_probe_json("https://github.com/o/r/pull/1", &body, None).unwrap();
        assert_eq!(probe.is_draft, Some(true));
        assert_eq!(probe.node_id.as_deref(), Some("PR_node"));
    }

    let node = serde_json::json!({"state": "OPEN"});
    for body in [node.to_string(), flatten_batched_pr_node(&node).to_string()] {
        let probe = parse_probe_json("https://github.com/o/r/pull/1", &body, None).unwrap();
        assert_eq!(probe.is_draft, None);
        assert_eq!(probe.node_id, None);
    }
}

/// A PR with no commits (or an empty check-run rollup) must flatten to
/// an empty `statusCheckRollup` array rather than panicking on the
/// missing `commits.nodes[0]` — mirrors a brand-new PR with no CI yet.
#[test]
fn flatten_batched_pr_node_handles_missing_commits() {
    let node = serde_json::json!({
        "state": "OPEN",
        "mergedAt": null,
        "closedAt": null,
        "mergeable": "UNKNOWN",
        "mergeStateStatus": "UNKNOWN",
        "baseRefOid": null,
        "headRefOid": null,
        "headRefName": null,
        "baseRefName": null,
        "labels": { "nodes": [] },
        "reviewDecision": null,
        "reviews": { "nodes": [] },
        "mergeQueueEntry": { "state": "QUEUED" },
        "commits": { "nodes": [] },
    });
    let flat = flatten_batched_pr_node(&node);
    assert_eq!(flat["statusCheckRollup"], serde_json::json!([]));
    assert_eq!(flat["labels"], serde_json::json!([]));

    let probe = parse_probe_json("https://github.com/o/r/pull/2", &flat.to_string(), None).unwrap();
    assert!(
        probe.in_merge_queue,
        "mergeQueueEntry passed through non-null -> in queue"
    );
}

/// A batch consisting entirely of non-canonical PR URLs must fail
/// fast, per-URL, without ever shelling out to `gh` — exercises the
/// `order.is_empty()` early return so a bad URL can't block the whole
/// pass on a subprocess call that was never going to succeed.
#[tokio::test]
async fn probe_batch_via_graphql_rejects_non_canonical_urls_without_a_network_call() {
    let urls = vec!["not-a-pr-url".to_owned(), "https://example.com/o/r/pull/1".to_owned()];
    let out = CommandMergeProbe::new().probe_batch_via_graphql(&urls).await;
    assert_eq!(out.len(), 2);
    assert!(out["not-a-pr-url"].is_err());
    assert!(out["https://example.com/o/r/pull/1"].is_err());
}

/// Two PRs in one repo plus one PR in a second repo must group into
/// exactly two `repository(...)` aliases, with each PR getting its own
/// `pullRequest(...)` alias nested inside the right repo block, and the
/// alias map must let the response walk find each URL back by those
/// same aliases.
#[test]
fn build_batch_query_groups_multiple_prs_per_repo_and_multiple_repos() {
    let urls = vec![
        "https://github.com/acme/widgets/pull/1".to_owned(),
        "https://github.com/acme/widgets/pull/2".to_owned(),
        "https://github.com/acme/gadgets/pull/7".to_owned(),
    ];
    let mut parsed: HashMap<String, (String, String, u64)> = HashMap::new();
    parsed.insert(urls[0].clone(), ("acme".to_owned(), "widgets".to_owned(), 1));
    parsed.insert(urls[1].clone(), ("acme".to_owned(), "widgets".to_owned(), 2));
    parsed.insert(urls[2].clone(), ("acme".to_owned(), "gadgets".to_owned(), 7));

    let (query, alias_map) = build_batch_query(&urls, &parsed, PR_PROBE_FIELDS);

    // BTreeMap ordering of (owner, repo) puts "gadgets" before "widgets".
    assert_eq!(alias_map.len(), 2, "two distinct repos -> two repo aliases");
    let (gadgets_alias, gadgets_prs) = &alias_map[0];
    let (widgets_alias, widgets_prs) = &alias_map[1];
    assert_eq!(gadgets_alias, "repo0");
    assert_eq!(widgets_alias, "repo1");
    assert_eq!(gadgets_prs.len(), 1, "one PR in the gadgets repo");
    assert_eq!(widgets_prs.len(), 2, "two PRs in the widgets repo");
    assert_eq!(gadgets_prs[0], ("pr0".to_owned(), urls[2].clone()));
    assert_eq!(widgets_prs[0], ("pr0".to_owned(), urls[0].clone()));
    assert_eq!(widgets_prs[1], ("pr1".to_owned(), urls[1].clone()));

    // The query text itself must reference every alias and PR number.
    assert!(query.contains("repo0: repository(owner: \"acme\", name: \"gadgets\")"));
    assert!(query.contains("repo1: repository(owner: \"acme\", name: \"widgets\")"));
    assert!(query.contains("pr0: pullRequest(number: 7)"));
    assert!(query.contains("pr0: pullRequest(number: 1)"));
    assert!(query.contains("pr1: pullRequest(number: 2)"));
}

/// The response walk must find each PR node back out by the aliases
/// `build_batch_query` produced, and must surface `None` (rather than
/// panicking or defaulting to `Some`) for a null node — the shape
/// GitHub returns for a force-deleted/transferred PR — while a
/// populated sibling PR in the same batch is unaffected.
#[test]
fn walk_batch_response_finds_nodes_by_alias_and_flags_null_nodes() {
    let alias_map: BatchAliasMap = vec![
        (
            "repo0".to_owned(),
            vec![
                ("pr0".to_owned(), "https://github.com/acme/widgets/pull/1".to_owned()),
                ("pr1".to_owned(), "https://github.com/acme/widgets/pull/2".to_owned()),
            ],
        ),
        (
            "repo1".to_owned(),
            vec![("pr0".to_owned(), "https://github.com/acme/gadgets/pull/7".to_owned())],
        ),
    ];
    let body = serde_json::json!({
        "data": {
            "repo0": {
                "pr0": { "state": "OPEN" },
                "pr1": null,
            },
            "repo1": {
                "pr0": { "state": "MERGED" },
            },
        }
    });

    let walked = walk_batch_response(&body, &alias_map);
    assert_eq!(walked.len(), 3);
    let by_url: HashMap<String, Option<&serde_json::Value>> = walked.into_iter().collect();

    assert_eq!(
        by_url["https://github.com/acme/widgets/pull/1"].map(|v| v["state"].clone()),
        Some(serde_json::json!("OPEN"))
    );
    assert_eq!(
        by_url["https://github.com/acme/widgets/pull/2"], None,
        "null node -> None"
    );
    assert_eq!(
        by_url["https://github.com/acme/gadgets/pull/7"].map(|v| v["state"].clone()),
        Some(serde_json::json!("MERGED"))
    );
}

/// Two repos, three PRs — the alias map the scoping tests below read errors
/// against.
fn two_repo_alias_map() -> BatchAliasMap {
    vec![
        (
            "repo0".to_owned(),
            vec![
                ("pr0".to_owned(), "https://github.com/acme/widgets/pull/1".to_owned()),
                ("pr1".to_owned(), "https://github.com/acme/widgets/pull/2".to_owned()),
            ],
        ),
        (
            "repo1".to_owned(),
            vec![("pr0".to_owned(), "https://github.com/acme/gadgets/pull/7".to_owned())],
        ),
    ]
}

fn url_set(urls: &[&str]) -> std::collections::HashSet<String> {
    urls.iter().map(|url| (*url).to_owned()).collect()
}

/// One PR that no longer resolves must cost one extra probe, not one per
/// tracked PR. This is the response GitHub actually returns for a deleted
/// PR number: the sibling nodes are all present, and the error's `path`
/// names the one alias that is not.
#[test]
fn a_pr_level_error_scopes_the_fallback_to_that_pr_alone() {
    let body = serde_json::json!({
        "data": { "repo0": { "pr0": { "state": "MERGED" }, "pr1": null }, "repo1": { "pr0": { "state": "OPEN" } } },
        "errors": [{
            "type": "NOT_FOUND",
            "path": ["repo0", "pr1"],
            "message": "Could not resolve to a PullRequest with the number of 2.",
        }],
    });

    assert_eq!(
        batch_error_scope(&body, &two_repo_alias_map()),
        BatchErrorScope::Urls(url_set(&["https://github.com/acme/widgets/pull/2"])),
    );
}

/// An error on a field *inside* a PR node leaves that node present but
/// partly null. It must not be read from the batch: a null CI rollup would
/// classify as green.
#[test]
fn a_nested_field_error_makes_its_own_pr_untrusted() {
    let body = serde_json::json!({
        "data": { "repo0": { "pr0": { "state": "OPEN", "commits": null }, "pr1": { "state": "OPEN" } } },
        "errors": [{ "path": ["repo0", "pr0", "commits", "nodes", 0], "message": "Something went wrong." }],
    });

    assert_eq!(
        batch_error_scope(&body, &two_repo_alias_map()),
        BatchErrorScope::Urls(url_set(&["https://github.com/acme/widgets/pull/1"])),
    );
}

/// A repository that no longer resolves takes its own PRs with it and
/// leaves every other repo's PRs readable from the batch.
#[test]
fn a_repo_level_error_scopes_the_fallback_to_that_repo() {
    let body = serde_json::json!({
        "data": { "repo0": null, "repo1": { "pr0": { "state": "OPEN" } } },
        "errors": [{ "type": "NOT_FOUND", "path": ["repo0"], "message": "Could not resolve to a Repository." }],
    });

    assert_eq!(
        batch_error_scope(&body, &two_repo_alias_map()),
        BatchErrorScope::Urls(url_set(&[
            "https://github.com/acme/widgets/pull/1",
            "https://github.com/acme/widgets/pull/2",
        ])),
    );
}

/// An error that names nothing in the batch says nothing about which nodes
/// are sound, so none of them is trusted.
#[test]
fn an_error_naming_no_alias_distrusts_the_whole_response() {
    let pathless = serde_json::json!({
        "data": { "repo0": { "pr0": { "state": "OPEN" } } },
        "errors": [{ "message": "Something went wrong while executing your query." }],
    });
    assert_eq!(
        batch_error_scope(&pathless, &two_repo_alias_map()),
        BatchErrorScope::Whole
    );

    let unknown_alias = serde_json::json!({
        "data": {},
        "errors": [
            { "path": ["repo0", "pr0"], "message": "scoped" },
            { "path": ["rateLimit"], "message": "not an alias of this batch" },
        ],
    });
    assert_eq!(
        batch_error_scope(&unknown_alias, &two_repo_alias_map()),
        BatchErrorScope::Whole,
        "one unscoped error is enough, whatever the others name",
    );
}

#[test]
fn a_response_without_errors_is_read_whole() {
    let alias_map = two_repo_alias_map();
    let no_field = serde_json::json!({ "data": { "repo0": { "pr0": { "state": "OPEN" } } } });
    assert_eq!(batch_error_scope(&no_field, &alias_map), BatchErrorScope::Clean);
    let empty = serde_json::json!({ "data": {}, "errors": [] });
    assert_eq!(batch_error_scope(&empty, &alias_map), BatchErrorScope::Clean);
}

/// `(state × mergeability × ci-leaf-set × combined-state)` matrix for
/// the CI predicate. Exercises the latest-leaf-per-name collapse, the
/// required/not-required filter, the closed conclusion set from design
/// §Q1, and the combined-commit-status fallback used to
/// surface EXPECTED (not-yet-submitted) required checks.
#[test]
fn parse_probe_covers_ci_leaf_set_matrix() {
    struct Case {
        label: &'static str,
        rollup: serde_json::Value,
        /// Simulates the legacy commit-status combined state returned by
        /// `GET /repos/{owner}/{repo}/commits/{sha}/status`.
        combined_state: Option<&'static str>,
        expect_ci: OpenPrCiStatus,
    }
    let failing_check = |name: &'static str, conclusion: &'static str, target: &'static str| {
        serde_json::json!({
            "name": name,
            "status": "COMPLETED",
            "conclusion": conclusion,
            "targetUrl": target,
            "isRequired": true,
        })
    };
    let success_check = |name: &'static str| {
        serde_json::json!({
            "name": name,
            "status": "COMPLETED",
            "conclusion": "SUCCESS",
            "isRequired": true,
        })
    };
    let cases = [
        Case {
            label: "no rollup, no combined state → Clean (no CI configured)",
            rollup: serde_json::json!([]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Clean,
        },
        Case {
            label: "no rollup + combined pending → InFlight (EXPECTED checks not yet submitted)",
            rollup: serde_json::json!([]),
            combined_state: Some("pending"),
            expect_ci: OpenPrCiStatus::InFlight,
        },
        Case {
            label: "no rollup + combined success → Clean (no required checks)",
            rollup: serde_json::json!([]),
            combined_state: Some("success"),
            expect_ci: OpenPrCiStatus::Clean,
        },
        Case {
            label: "no rollup + combined failure → InFlight (EXPECTED checks not yet submitted)",
            rollup: serde_json::json!([]),
            combined_state: Some("failure"),
            expect_ci: OpenPrCiStatus::InFlight,
        },
        Case {
            label: "all required checks SUCCESS → Clean",
            rollup: serde_json::json!([success_check("ci/build"), success_check("ci/test")]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Clean,
        },
        Case {
            label: "one required check FAILURE → Failing",
            rollup: serde_json::json!([success_check("ci/build"), failing_check("ci/test", "FAILURE", ""),]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "ci/test".into(),
                    conclusion: "FAILURE".into(),
                    target_url: "".into(),
                    provider: CiProvider::Other,
                    provider_job_id: None,
                }],
            },
        },
        Case {
            label: "later leaf wins for the same name (re-run success masks earlier FAILURE)",
            rollup: serde_json::json!([failing_check("ci/test", "FAILURE", ""), success_check("ci/test"),]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Clean,
        },
        Case {
            label: "later leaf wins for the same name (re-run FAILURE masks earlier success)",
            rollup: serde_json::json!([success_check("ci/test"), failing_check("ci/test", "FAILURE", ""),]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "ci/test".into(),
                    conclusion: "FAILURE".into(),
                    target_url: "".into(),
                    provider: CiProvider::Other,
                    provider_job_id: None,
                }],
            },
        },
        Case {
            label: "non-required failing check is ignored",
            rollup: serde_json::json!([
                {
                    "name": "third-party/lint",
                    "status": "COMPLETED",
                    "conclusion": "FAILURE",
                    "isRequired": false,
                },
                success_check("ci/test"),
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Clean,
        },
        Case {
            label: "required check IN_PROGRESS → InFlight (we wait)",
            rollup: serde_json::json!([
                {
                    "name": "ci/test",
                    "status": "IN_PROGRESS",
                    "conclusion": serde_json::Value::Null,
                    "isRequired": true,
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::InFlight,
        },
        Case {
            label: "STARTUP_FAILURE counts as failure (engine pre-triages to retrigger)",
            rollup: serde_json::json!([failing_check("ci/build", "STARTUP_FAILURE", "")]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "ci/build".into(),
                    conclusion: "STARTUP_FAILURE".into(),
                    target_url: "".into(),
                    provider: CiProvider::Other,
                    provider_job_id: None,
                }],
            },
        },
        Case {
            label: "TIMED_OUT counts as failure",
            rollup: serde_json::json!([failing_check("ci/test", "TIMED_OUT", "")]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "ci/test".into(),
                    conclusion: "TIMED_OUT".into(),
                    target_url: "".into(),
                    provider: CiProvider::Other,
                    provider_job_id: None,
                }],
            },
        },
        Case {
            label: "NEUTRAL and SKIPPED are passes (don't gate merge)",
            rollup: serde_json::json!([
                {
                    "name": "ci/changelog",
                    "status": "COMPLETED",
                    "conclusion": "NEUTRAL",
                    "isRequired": true,
                },
                {
                    "name": "ci/coverage",
                    "status": "COMPLETED",
                    "conclusion": "SKIPPED",
                    "isRequired": true,
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Clean,
        },
        // Fast-fail: a terminally-failed required check surfaces `Failing`
        // immediately, even while another required check is still running.
        // This is a prior regression fix: it had these two cases
        // returning `InFlight`, which hid real failures until the slowest
        // check finished. If a future change reintroduces the "wait for
        // all terminal" gate, these cases will fail and catch the regression.
        Case {
            label: "mixed: terminal failure + in-flight → Failing immediately (fast-fail)",
            rollup: serde_json::json!([
                failing_check("ci/test", "FAILURE", ""),
                {
                    "name": "ci/lint",
                    "status": "IN_PROGRESS",
                    "conclusion": serde_json::Value::Null,
                    "isRequired": true,
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "ci/test".into(),
                    conclusion: "FAILURE".into(),
                    target_url: "".into(),
                    provider: CiProvider::Other,
                    provider_job_id: None,
                }],
            },
        },
        Case {
            label: "mixed: terminal failure + queued → Failing immediately (fast-fail)",
            rollup: serde_json::json!([
                failing_check("ci/test", "FAILURE", ""),
                {
                    "name": "ci/lint",
                    "status": "QUEUED",
                    "conclusion": serde_json::Value::Null,
                    "isRequired": true,
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "ci/test".into(),
                    conclusion: "FAILURE".into(),
                    target_url: "".into(),
                    provider: CiProvider::Other,
                    provider_job_id: None,
                }],
            },
        },
        // Regression test for the exact prior-regression scenario: a fast check
        // (e.g. checkleft in 4s) fails terminally while a slow check
        // (e.g. bazel-test) is still running. Must surface Failing at once.
        Case {
            label: "fast-check terminal fail + slow check running → Failing (prior regression)",
            rollup: serde_json::json!([
                failing_check("buildkite/mono/checks", "FAILURE", "https://buildkite.com/acme/mono/builds/99"),
                {
                    "name": "buildkite/mono/bazel-test",
                    "status": "IN_PROGRESS",
                    "conclusion": serde_json::Value::Null,
                    "isRequired": true,
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "buildkite/mono/checks".into(),
                    conclusion: "FAILURE".into(),
                    target_url: "https://buildkite.com/acme/mono/builds/99".into(),
                    provider: CiProvider::Buildkite,
                    provider_job_id: None,
                }],
            },
        },
        Case {
            label: "all terminal, one failure → Failing (terminal gate satisfied)",
            rollup: serde_json::json!([success_check("ci/lint"), failing_check("ci/test", "FAILURE", ""),]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "ci/test".into(),
                    conclusion: "FAILURE".into(),
                    target_url: "".into(),
                    provider: CiProvider::Other,
                    provider_job_id: None,
                }],
            },
        },
        Case {
            label: "Buildkite target URL → provider inferred",
            rollup: serde_json::json!([failing_check(
                "buildkite/mono",
                "FAILURE",
                "https://buildkite.com/anthropic/mono/builds/42#01h-job-uuid",
            )]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "buildkite/mono".into(),
                    conclusion: "FAILURE".into(),
                    target_url: "https://buildkite.com/anthropic/mono/builds/42#01h-job-uuid".into(),
                    provider: CiProvider::Buildkite,
                    provider_job_id: Some("01h-job-uuid".into()),
                }],
            },
        },
        Case {
            label: "GitHub Actions target URL → provider inferred",
            rollup: serde_json::json!([failing_check(
                "gha/build",
                "FAILURE",
                "https://github.com/anthropic/mono/actions/runs/12345/job/67890",
            )]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "gha/build".into(),
                    conclusion: "FAILURE".into(),
                    target_url: "https://github.com/anthropic/mono/actions/runs/12345/job/67890".into(),
                    provider: CiProvider::GithubActions,
                    provider_job_id: Some("67890".into()),
                }],
            },
        },
        // ---- StatusContext leaf shape (legacy commit-status API,
        // used by Buildkite and other CI integrations). These
        // leaves carry `context` + `state` and have NO `status` or
        // `conclusion` field. Pre-fix the parser silently classified
        // every StatusContext leaf as InFlight; the next four cases
        // pin the StatusContext code path so a future regression
        // shows up as a test failure rather than a stuck yellow
        // clock on every chore card.
        Case {
            label: "StatusContext: all SUCCESS → Clean (Buildkite-style rollup)",
            rollup: serde_json::json!([
                {
                    "__typename": "StatusContext",
                    "context": "buildkite/mono",
                    "state": "SUCCESS",
                    "targetUrl": "https://buildkite.com/flunge/mono/builds/91",
                },
                {
                    "__typename": "StatusContext",
                    "context": "buildkite/mono/checks",
                    "state": "SUCCESS",
                    "targetUrl": "https://buildkite.com/flunge/mono/builds/91#abc",
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Clean,
        },
        Case {
            label: "StatusContext: PENDING → InFlight",
            rollup: serde_json::json!([
                {
                    "__typename": "StatusContext",
                    "context": "buildkite/mono",
                    "state": "PENDING",
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::InFlight,
        },
        Case {
            label: "StatusContext: FAILURE → Failing",
            rollup: serde_json::json!([
                {
                    "__typename": "StatusContext",
                    "context": "buildkite/mono",
                    "state": "FAILURE",
                    "targetUrl": "https://buildkite.com/flunge/mono/builds/91#019e",
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "buildkite/mono".into(),
                    conclusion: "FAILURE".into(),
                    target_url: "https://buildkite.com/flunge/mono/builds/91#019e".into(),
                    provider: CiProvider::Buildkite,
                    provider_job_id: Some("019e".into()),
                }],
            },
        },
        Case {
            label: "StatusContext: ERROR is a failure (legacy commit-status crash state)",
            rollup: serde_json::json!([
                {
                    "__typename": "StatusContext",
                    "context": "buildkite/mono",
                    "state": "ERROR",
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Failing {
                failures: vec![RequiredCheckFailure {
                    job_key: None,
                    name: "buildkite/mono".into(),
                    conclusion: "ERROR".into(),
                    target_url: "".into(),
                    provider: CiProvider::Other,
                    provider_job_id: None,
                }],
            },
        },
        Case {
            label: "Mixed CheckRun + StatusContext, all green → Clean",
            rollup: serde_json::json!([
                success_check("ci/build"),
                {
                    "__typename": "StatusContext",
                    "context": "buildkite/mono",
                    "state": "SUCCESS",
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Clean,
        },
        Case {
            label: "StatusContext: SUCCESS without __typename (defensive fallback)",
            rollup: serde_json::json!([
                {
                    "context": "legacy/check",
                    "state": "SUCCESS",
                },
            ]),
            combined_state: None,
            expect_ci: OpenPrCiStatus::Clean,
        },
    ];
    for case in cases {
        let body = json_doc(
            "OPEN",
            "",
            "MERGEABLE",
            "CLEAN",
            ("abc", "head-1"),
            &[],
            case.rollup.clone(),
        );
        let probe = parse_probe_json("https://example.test/pr/ci", &body, case.combined_state).unwrap();
        let actual_ci = match probe.state {
            PrLifecycleState::Open(OpenPrStatus { ci, .. }) => ci,
            other => panic!("case `{}`: expected Open, got {other:?}", case.label),
        };
        assert_eq!(actual_ci, case.expect_ci, "case `{}`: CI status mismatch", case.label,);
        if matches!(case.expect_ci, OpenPrCiStatus::Clean) && case.rollup.as_array().is_some_and(|r| r.is_empty()) {
            let checks = probe.ci_checks.as_ref().expect(case.label);
            assert!(!checks.settled(), "case `{}`: empty rollup must not settle", case.label);
        }
    }
}

/// `probe_via_cli` / `probe_each_individually` parse `gh pr view --json`
/// without `ciRollupComplete`. Lifecycle `ci` stays on the classifier;
/// the observation must not settle from an unproven page.
#[test]
fn cli_fallback_green_rollup_keeps_lifecycle_clean_without_settling() {
    let body = serde_json::json!({
        "state": "OPEN",
        "headRefOid": "head",
        "mergeable": "MERGEABLE",
        "mergeStateStatus": "CLEAN",
        "statusCheckRollup": [{
            "name": "build",
            "status": "COMPLETED",
            "conclusion": "SUCCESS",
        }],
    })
    .to_string();
    let probe = parse_probe_json("https://example.test/pr/cli", &body, None).unwrap();
    match &probe.state {
        PrLifecycleState::Open(OpenPrStatus {
            ci: OpenPrCiStatus::Clean,
            ..
        }) => {}
        other => panic!("expected lifecycle Clean, got {other:?}"),
    }
    let checks = probe.ci_checks.unwrap();
    assert_ne!(
        checks.completeness,
        boss_observation_contracts::ci_observations::CiCompleteness::Complete
    );
    assert!(!checks.settled());
    assert_eq!(checks.required_status, OpenPrCiStatus::InFlight);
}

/// GitHub's `commits/{sha}/status` endpoint returns `state:"pending"`
/// for a commit with zero recorded statuses. Without filtering on
/// `total_count` the empty-rollup PR card would render a stuck yellow
/// "waiting for CI" icon for repos that have no checks configured at
/// all. The helper must collapse that case to `None`, which the
/// caller folds into `OpenPrCiStatus::Clean`.
#[test]
fn parse_combined_status_zero_total_count_returns_none() {
    let body = serde_json::json!({"state": "pending", "total_count": 0}).to_string();
    assert_eq!(parse_combined_status_response(&body), None);
}

#[test]
fn parse_combined_status_surfaces_state_when_count_positive() {
    let cases = [
        ("pending", "pending"),
        ("PENDING", "pending"),
        ("success", "success"),
        ("failure", "failure"),
        ("error", "error"),
    ];
    for (input, expected) in cases {
        let body = serde_json::json!({"state": input, "total_count": 1}).to_string();
        assert_eq!(
            parse_combined_status_response(&body),
            Some(expected.to_string()),
            "state={input}",
        );
    }
}

#[test]
fn parse_combined_status_handles_missing_or_empty_fields() {
    // Missing total_count defaults to 0 → treat as no checks.
    let no_count = serde_json::json!({"state": "pending"}).to_string();
    assert_eq!(parse_combined_status_response(&no_count), None);

    // Empty state with positive count → None (defensive).
    let empty_state = serde_json::json!({"state": "", "total_count": 2}).to_string();
    assert_eq!(parse_combined_status_response(&empty_state), None);

    // Malformed JSON → None.
    assert_eq!(parse_combined_status_response("not json"), None);
}

#[test]
fn combined_state_lookup_propagates_rate_limit_and_swallows_other_errors() {
    use crate::probe::combined_state_lookup_outcome;
    assert!(combined_state_lookup_outcome(Err("GitHub API rate limit exceeded".into())).is_err());
    assert_eq!(
        combined_state_lookup_outcome(Err("connection reset".into())).unwrap(),
        None
    );
    assert!(
        combined_state_lookup_outcome(Err(crate::probe_budget::PROBE_DEADLINE_EXHAUSTED.to_owned())).is_err(),
        "an empty rollup whose REST lookup did not finish must not classify as Clean"
    );
    assert!(
        combined_state_lookup_outcome(Err(boss_github::GITHUB_PAUSED_MESSAGE.to_owned())).is_err(),
        "a paused commit-status lookup must not classify an empty rollup as Clean"
    );
    assert_eq!(
        combined_state_lookup_outcome(Ok(Some("pending".into())))
            .unwrap()
            .as_deref(),
        Some("pending")
    );
}

// ── ETag conditional-request plumbing ─────────────────────────────
//
// `gh api -i` mixes line endings: its own status line is `\n`-terminated
// while the header block it copies from the raw HTTP response is
// `\r\n`-terminated. These fixtures preserve that so the parser is
// exercised against the real shape, not an idealized one.

#[test]
fn parse_include_response_extracts_status_and_etag_on_200() {
    let stdout = gh_api_include_body(
        "HTTP/2.0 200 OK",
        &[
            ("Etag", "W/\"abc123\""),
            ("Content-Type", "application/json; charset=utf-8"),
        ],
        "{\"state\":\"success\",\"total_count\":1}",
    );
    let (status, etag, body) = parse_include_response(&stdout).unwrap();
    assert_eq!(status, 200);
    assert_eq!(etag, Some("W/\"abc123\"".to_owned()));
    assert_eq!(body, "{\"state\":\"success\",\"total_count\":1}");
}

#[test]
fn parse_include_response_handles_304_with_no_body() {
    let stdout = gh_api_include_body("HTTP/2.0 304 Not Modified", &[("Etag", "\"abc123\"")], "");
    let (status, etag, body) = parse_include_response(&stdout).unwrap();
    assert_eq!(status, 304);
    assert_eq!(etag, Some("\"abc123\"".to_owned()));
    assert_eq!(body, "");
}

#[test]
fn parse_include_response_is_case_insensitive_on_etag_header_name() {
    let stdout = gh_api_include_body("HTTP/2.0 200 OK", &[("ETAG", "\"xyz\"")], "{}");
    assert_eq!(parse_include_response(&stdout).unwrap().1, Some("\"xyz\"".to_owned()));
}

#[test]
fn parse_include_response_missing_etag_header_yields_none() {
    let stdout = gh_api_include_body("HTTP/2.0 200 OK", &[("Content-Type", "application/json")], "{}");
    assert_eq!(parse_include_response(&stdout).unwrap().1, None);
}

#[test]
fn parse_include_response_garbled_output_yields_none() {
    assert_eq!(parse_include_response(""), None);
    assert_eq!(parse_include_response("not an http response"), None);
}

#[test]
fn classify_conditional_output_maps_200_to_modified_with_etag() {
    let stdout = gh_api_include_body("HTTP/2.0 200 OK", &[("Etag", "\"v1\"")], "{\"state\":\"pending\"}");
    let output = std::process::Output {
        status: test_exit_status(0),
        stdout: stdout.into_bytes(),
        stderr: Vec::new(),
    };
    assert_eq!(
        classify_conditional_output(&output),
        ConditionalGetOutcome::Modified {
            body: "{\"state\":\"pending\"}".to_owned(),
            etag: Some("\"v1\"".to_owned()),
        },
    );
}

#[test]
fn classify_conditional_output_maps_304_to_not_modified_despite_nonzero_exit() {
    // `gh` exits non-zero on a 304 (any non-2xx is an error to it), so
    // the classifier must key off the parsed status line, not `status`.
    let stdout = gh_api_include_body("HTTP/2.0 304 Not Modified", &[("Etag", "\"v1\"")], "");
    let output = std::process::Output {
        status: test_exit_status(1),
        stdout: stdout.into_bytes(),
        stderr: b"gh: HTTP 304".to_vec(),
    };
    assert_eq!(classify_conditional_output(&output), ConditionalGetOutcome::NotModified);
}

#[test]
fn classify_conditional_output_maps_other_status_to_failed() {
    let stdout = gh_api_include_body("HTTP/2.0 500 Internal Server Error", &[], "oops");
    let output = std::process::Output {
        status: test_exit_status(1),
        stdout: stdout.into_bytes(),
        stderr: Vec::new(),
    };
    assert_eq!(classify_conditional_output(&output), ConditionalGetOutcome::Failed);
}

#[test]
fn classify_conditional_output_unparseable_stdout_is_failed() {
    let output = std::process::Output {
        status: test_exit_status(1),
        stdout: Vec::new(),
        stderr: b"gh: could not connect".to_vec(),
    };
    assert_eq!(classify_conditional_output(&output), ConditionalGetOutcome::Failed);
}

#[test]
fn resolve_and_cache_not_modified_replays_cached_state_without_mutating_cache() {
    let cache: std::sync::Mutex<HashMap<String, CachedCommitStatus>> = std::sync::Mutex::new(HashMap::from([(
        "repos/o/r/commits/sha1/status".to_owned(),
        CachedCommitStatus {
            etag: "\"v1\"".to_owned(),
            state: Some("success".to_owned()),
        },
    )]));
    let resolved = resolve_and_cache_combined_state(
        &cache,
        "repos/o/r/commits/sha1/status",
        ConditionalGetOutcome::NotModified,
    );
    assert_eq!(resolved, Some("success".to_owned()));
    // Cache entry is untouched by a replay.
    let entry = cache
        .lock()
        .unwrap()
        .get("repos/o/r/commits/sha1/status")
        .cloned()
        .unwrap();
    assert_eq!(entry.etag, "\"v1\"");
}

#[test]
fn resolve_and_cache_not_modified_with_no_prior_entry_returns_none() {
    let cache: std::sync::Mutex<HashMap<String, CachedCommitStatus>> = std::sync::Mutex::new(HashMap::new());
    let resolved = resolve_and_cache_combined_state(
        &cache,
        "repos/o/r/commits/sha1/status",
        ConditionalGetOutcome::NotModified,
    );
    assert_eq!(resolved, None);
}

#[test]
fn resolve_and_cache_modified_parses_body_and_refreshes_etag() {
    let cache: std::sync::Mutex<HashMap<String, CachedCommitStatus>> = std::sync::Mutex::new(HashMap::from([(
        "repos/o/r/commits/sha1/status".to_owned(),
        CachedCommitStatus {
            etag: "\"stale\"".to_owned(),
            state: Some("pending".to_owned()),
        },
    )]));
    let outcome = ConditionalGetOutcome::Modified {
        body: serde_json::json!({"state": "failure", "total_count": 1}).to_string(),
        etag: Some("\"fresh\"".to_owned()),
    };
    let resolved = resolve_and_cache_combined_state(&cache, "repos/o/r/commits/sha1/status", outcome);
    assert_eq!(resolved, Some("failure".to_owned()));
    let entry = cache
        .lock()
        .unwrap()
        .get("repos/o/r/commits/sha1/status")
        .cloned()
        .unwrap();
    assert_eq!(entry.etag, "\"fresh\"");
    assert_eq!(entry.state, Some("failure".to_owned()));
}

#[test]
fn resolve_and_cache_modified_without_etag_leaves_prior_cache_entry_in_place() {
    // No ETag on the response means there's nothing usable to send as
    // `If-None-Match` next time, so the stale cache entry (if any) is
    // left alone rather than wiped or refreshed with an empty etag.
    let cache: std::sync::Mutex<HashMap<String, CachedCommitStatus>> = std::sync::Mutex::new(HashMap::from([(
        "repos/o/r/commits/sha1/status".to_owned(),
        CachedCommitStatus {
            etag: "\"v1\"".to_owned(),
            state: Some("pending".to_owned()),
        },
    )]));
    let outcome = ConditionalGetOutcome::Modified {
        body: serde_json::json!({"state": "success", "total_count": 1}).to_string(),
        etag: None,
    };
    let resolved = resolve_and_cache_combined_state(&cache, "repos/o/r/commits/sha1/status", outcome);
    assert_eq!(resolved, Some("success".to_owned()));
    let entry = cache
        .lock()
        .unwrap()
        .get("repos/o/r/commits/sha1/status")
        .cloned()
        .unwrap();
    assert_eq!(entry.etag, "\"v1\"", "stale etag must survive an etag-less refresh");
}

#[test]
fn resolve_and_cache_failed_returns_none_and_does_not_mutate_cache() {
    let cache: std::sync::Mutex<HashMap<String, CachedCommitStatus>> = std::sync::Mutex::new(HashMap::from([(
        "repos/o/r/commits/sha1/status".to_owned(),
        CachedCommitStatus {
            etag: "\"v1\"".to_owned(),
            state: Some("success".to_owned()),
        },
    )]));
    let resolved =
        resolve_and_cache_combined_state(&cache, "repos/o/r/commits/sha1/status", ConditionalGetOutcome::Failed);
    assert_eq!(resolved, None);
    let entry = cache
        .lock()
        .unwrap()
        .get("repos/o/r/commits/sha1/status")
        .cloned()
        .unwrap();
    assert_eq!(
        entry.etag, "\"v1\"",
        "a failed fetch must not clobber a good cache entry"
    );
}

/// Conflict pre-empts CI in the joint state (design §Q1 dispatch
/// table); the parser still surfaces both axes so callers can
/// inspect either. The merge_poller sweep only acts on the conflict
/// axis when both fire, but the probe doesn't lose data.
#[test]
fn parse_probe_surfaces_conflict_and_ci_failure_together() {
    let body = json_doc(
        "OPEN",
        "",
        "CONFLICTING",
        "DIRTY",
        ("base-1", "head-1"),
        &[],
        serde_json::json!([{
            "name": "ci/test",
            "status": "COMPLETED",
            "conclusion": "FAILURE",
            "isRequired": true,
        }]),
    );
    let probe = parse_probe_json("https://example.test/pr/both", &body, None).unwrap();
    let open = match probe.state {
        PrLifecycleState::Open(open) => open,
        other => panic!("expected Open, got {other:?}"),
    };
    assert_eq!(open.mergeability, OpenPrMergeability::Conflict);
    assert!(
        matches!(open.ci, OpenPrCiStatus::Failing { .. }),
        "ci must remain Failing alongside Conflict; got {:?}",
        open.ci,
    );
    assert_eq!(probe.head_ref_oid.as_deref(), Some("head-1"));
}

/// The production wiring seam on the probe side: `parse_probe_json` must
/// populate `trunk_queue_check_failure` off the real rollup document.
///
/// Every other test of the capture calls `trunk_queue_check_failure` on a
/// raw leaf array, so none of them notices if the parser stops feeding it —
/// e.g. if the per-org review-signal partition just above the call is
/// reshaped and the Trunk leaf stops reaching `ci_leaves`. The field would
/// silently stay `None` and adoption would never fire, with a green suite.
///
/// The rollup is `brianduff/flunge` #1156's real one: the PR's own required
/// Buildkite context green, and Trunk's check failed because the eviction
/// happened on the ephemeral construction branch.
#[test]
fn parse_probe_populates_the_trunk_queue_check_failure() {
    let body = json_doc(
        "OPEN",
        "",
        "MERGEABLE",
        "CLEAN",
        ("base-1", "a898daa34a0151810ec44b2d69722f5df21119dd"),
        &[],
        serde_json::json!([
            {
                "__typename": "CheckRun",
                "name": "Trunk Merge Queue (main)",
                "status": "COMPLETED",
                "conclusion": "FAILURE",
                "detailsUrl": "https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e/1156",
                "completedAt": "2026-07-28T09:14:02Z",
            },
            {
                "__typename": "StatusContext",
                "context": "buildkite/flunge-ci",
                "state": "SUCCESS",
                "targetUrl": "https://buildkite.com/flunge/flunge-ci/builds/2833",
            },
        ]),
    );

    let probe = parse_probe_json("https://github.com/brianduff/flunge/pull/1156", &body, None).unwrap();

    let open = match probe.state {
        PrLifecycleState::Open(open) => open,
        other => panic!("expected Open, got {other:?}"),
    };
    assert_eq!(
        open.ci,
        OpenPrCiStatus::Clean,
        "the Trunk check must stay excluded from the CI axis — that half of the contract is unchanged",
    );

    let trunk = probe
        .trunk_queue_check_failure
        .expect("the parser must hand the Trunk leaf to the adoption lane");
    assert_eq!(trunk.name, "Trunk Merge Queue (main)");
    assert_eq!(trunk.conclusion, "FAILURE");
    assert_eq!(
        trunk.details_url,
        "https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e/1156",
    );
    assert_eq!(trunk.completed_at.as_deref(), Some("2026-07-28T09:14:02Z"));
}

/// …and a rollup with no Trunk leaf leaves the field `None`, which is the
/// case every PR outside a Trunk repo takes and the reason adoption costs
/// one `Option` test on the common path.
#[test]
fn parse_probe_leaves_the_trunk_queue_check_failure_absent_without_one() {
    let body = json_doc(
        "OPEN",
        "",
        "MERGEABLE",
        "CLEAN",
        ("base-1", "head-1"),
        &[],
        serde_json::json!([{
            "name": "ci/test",
            "status": "COMPLETED",
            "conclusion": "SUCCESS",
            "isRequired": true,
        }]),
    );
    let probe = parse_probe_json("https://example.test/pr/no-trunk", &body, None).unwrap();
    assert!(probe.trunk_queue_check_failure.is_none());
}

/// `mergeQueueEntry` field: non-null → `in_merge_queue = true`,
/// null / absent → `in_merge_queue = false`.
#[test]
fn parse_probe_detects_merge_queue_entry() {
    // PR in merge queue — mergeQueueEntry is a non-null object.
    let body_in_queue = {
        let mut doc: serde_json::Value = serde_json::from_str(&json_doc(
            "OPEN",
            "",
            "MERGEABLE",
            "CLEAN",
            ("", ""),
            &[],
            serde_json::json!([]),
        ))
        .unwrap();
        doc["mergeQueueEntry"] = serde_json::json!({"state": "QUEUED"});
        doc.to_string()
    };
    let probe = parse_probe_json("https://example.test/pr/mq1", &body_in_queue, None).unwrap();
    assert!(
        probe.in_merge_queue,
        "non-null mergeQueueEntry should set in_merge_queue"
    );

    // PR not in merge queue — mergeQueueEntry is JSON null.
    let body_null = {
        let mut doc: serde_json::Value = serde_json::from_str(&json_doc(
            "OPEN",
            "",
            "MERGEABLE",
            "CLEAN",
            ("", ""),
            &[],
            serde_json::json!([]),
        ))
        .unwrap();
        doc["mergeQueueEntry"] = serde_json::Value::Null;
        doc.to_string()
    };
    let probe_null = parse_probe_json("https://example.test/pr/mq2", &body_null, None).unwrap();
    assert!(
        !probe_null.in_merge_queue,
        "null mergeQueueEntry should clear in_merge_queue"
    );

    // PR not in merge queue — mergeQueueEntry field absent entirely
    // (older gh versions or repos without queue enabled).
    let body_absent = json_doc("OPEN", "", "MERGEABLE", "CLEAN", ("", ""), &[], serde_json::json!([]));
    let probe_absent = parse_probe_json("https://example.test/pr/mq3", &body_absent, None).unwrap();
    assert!(
        !probe_absent.in_merge_queue,
        "absent mergeQueueEntry should clear in_merge_queue",
    );
}

/// `mergeQueueEntry.{state,position,enqueuedAt}` parse through onto the
/// probe's sub-state fields, and clear back to `None` when not queued —
/// this is what the Review card's merging indicator renders as
/// queue-position / relative enqueued time.
#[test]
fn parse_probe_surfaces_merge_queue_sub_state() {
    let body_in_queue = {
        let mut doc: serde_json::Value = serde_json::from_str(&json_doc(
            "OPEN",
            "",
            "MERGEABLE",
            "CLEAN",
            ("", ""),
            &[],
            serde_json::json!([]),
        ))
        .unwrap();
        doc["mergeQueueEntry"] = serde_json::json!({
            "state": "AWAITING_CHECKS",
            "position": 1,
            "enqueuedAt": "2026-07-10T11:54:54Z",
        });
        doc.to_string()
    };
    let probe = parse_probe_json("https://example.test/pr/mqsub1", &body_in_queue, None).unwrap();
    assert!(probe.in_merge_queue);
    assert_eq!(probe.merge_queue_entry_state.as_deref(), Some("AWAITING_CHECKS"));
    assert_eq!(probe.merge_queue_position, Some(1));
    assert_eq!(probe.merge_queue_enqueued_at.as_deref(), Some("2026-07-10T11:54:54Z"));

    let body_not_queued = json_doc("OPEN", "", "MERGEABLE", "CLEAN", ("", ""), &[], serde_json::json!([]));
    let probe_not_queued = parse_probe_json("https://example.test/pr/mqsub2", &body_not_queued, None).unwrap();
    assert!(!probe_not_queued.in_merge_queue);
    assert_eq!(probe_not_queued.merge_queue_entry_state, None);
    assert_eq!(probe_not_queued.merge_queue_position, None);
    assert_eq!(probe_not_queued.merge_queue_enqueued_at, None);
}

/// `autoMergeRequest` non-null → `auto_merge_enabled = true` and its
/// `enabledAt` parses through; null, absent, or an unrelated document
/// clear it back to `false` — this is the "Merge When Ready, not yet
/// queued" signal the Merging section keys off.
#[test]
fn parse_probe_surfaces_auto_merge_request() {
    let body_armed = {
        let mut doc: serde_json::Value = serde_json::from_str(&json_doc(
            "OPEN",
            "",
            "MERGEABLE",
            "CLEAN",
            ("", ""),
            &[],
            serde_json::json!([]),
        ))
        .unwrap();
        doc["autoMergeRequest"] = serde_json::json!({"enabledAt": "2026-07-10T11:54:54Z"});
        doc.to_string()
    };
    let probe = parse_probe_json("https://example.test/pr/amr1", &body_armed, None).unwrap();
    assert!(probe.auto_merge_enabled);
    assert_eq!(probe.auto_merge_enabled_at.as_deref(), Some("2026-07-10T11:54:54Z"));

    let body_null = {
        let mut doc: serde_json::Value = serde_json::from_str(&json_doc(
            "OPEN",
            "",
            "MERGEABLE",
            "CLEAN",
            ("", ""),
            &[],
            serde_json::json!([]),
        ))
        .unwrap();
        doc["autoMergeRequest"] = serde_json::Value::Null;
        doc.to_string()
    };
    let probe_null = parse_probe_json("https://example.test/pr/amr2", &body_null, None).unwrap();
    assert!(!probe_null.auto_merge_enabled);
    assert_eq!(probe_null.auto_merge_enabled_at, None);

    let body_absent = json_doc("OPEN", "", "MERGEABLE", "CLEAN", ("", ""), &[], serde_json::json!([]));
    let probe_absent = parse_probe_json("https://example.test/pr/amr3", &body_absent, None).unwrap();
    assert!(!probe_absent.auto_merge_enabled);
    assert_eq!(probe_absent.auto_merge_enabled_at, None);
}

/// mono#1904 note: while a PR sits in the merge queue,
/// `mergeStateStatus` commonly reads `UNKNOWN` (GitHub is mid-recompute
/// against the synthetic merge commit). `classify_state`'s conflict
/// predicate requires *both* `mergeable == CONFLICTING` and
/// `mergeStateStatus == DIRTY`, so an `UNKNOWN` `mergeStateStatus` can
/// never trip it regardless of `mergeable` — this pins that down for the
/// specific queued case (prior art covers the general
/// UNKNOWN-must-not-be-MERGEABLE rule; this covers the newer
/// UNKNOWN-must-not-be-CONFLICT-while-queued rule from the same design
/// note) so conflict_watch never misfires a `blocked: merge_conflict`
/// flip on a PR that is actually mid-merge-queue-check.
#[test]
fn parse_probe_queued_with_unknown_merge_state_status_never_classifies_conflict() {
    for mergeable in ["MERGEABLE", "UNKNOWN"] {
        let body = {
            let mut doc: serde_json::Value = serde_json::from_str(&json_doc(
                "OPEN",
                "",
                mergeable,
                "UNKNOWN",
                ("base-1", "head-1"),
                &[],
                serde_json::json!([]),
            ))
            .unwrap();
            doc["mergeQueueEntry"] = serde_json::json!({
                "state": "AWAITING_CHECKS",
                "position": 1,
                "enqueuedAt": "2026-07-10T11:54:54Z",
            });
            doc.to_string()
        };
        let probe = parse_probe_json("https://example.test/pr/mqconflict", &body, None).unwrap();
        assert!(
            probe.in_merge_queue,
            "mergeable={mergeable}: queue entry must still parse"
        );
        let PrLifecycleState::Open(open) = &probe.state else {
            panic!("mergeable={mergeable}: expected Open state");
        };
        assert_ne!(
            open.mergeability,
            OpenPrMergeability::Conflict,
            "mergeable={mergeable}: a queued PR with mergeStateStatus=UNKNOWN must never classify as Conflict",
        );
    }
}

#[test]
fn batched_probe_rejects_checks_for_a_previous_head() {
    let node = serde_json::json!({
        "state": "OPEN", "headRefOid": "rebased-head",
        "commits": {"nodes": [{"commit": {
            "oid": "old-head",
            "statusCheckRollup": {"contexts": {"nodes": []}}
        }}]}
    });
    let flat = flatten_batched_pr_node(&node);
    let error = parse_probe_json("https://github.com/foo/bar/pull/3277", &flat.to_string(), None).unwrap_err();
    assert!(error.to_string().contains("does not match current PR head"));
}

#[tokio::test]
async fn command_merge_probe_is_pr_behind_base_fast_paths_behind_and_falls_back_to_compare() {
    use std::os::unix::process::ExitStatusExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let response_body = Arc::new(std::sync::Mutex::new("3\n".to_owned()));
    let calls_ref = calls.clone();
    let body_ref = response_body.clone();
    let mut probe_client = CommandMergeProbe::new();
    probe_client.test_runner = Some(Arc::new(move |_args| {
        calls_ref.fetch_add(1, Ordering::SeqCst);
        let stdout = body_ref.lock().unwrap().clone().into_bytes();
        Box::pin(async move {
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout,
                stderr: Vec::new(),
            })
        })
    }));

    let pr_url = "https://github.com/spinyfin/mono/pull/999";
    let behind_probe = PrLifecycleProbe::builder()
        .url(pr_url)
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .base_ref_name("main")
        .head_ref_oid("head-1")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .raw_merge_state_status("BEHIND")
        .build();
    assert!(probe_client.is_pr_behind_base(pr_url, &behind_probe).await.unwrap());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "BEHIND should short-circuit without gh compare"
    );

    let blocked_probe = PrLifecycleProbe::builder()
        .url(pr_url)
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .base_ref_name("main")
        .head_ref_oid("head-1")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .raw_merge_state_status("BLOCKED")
        .build();
    assert!(probe_client.is_pr_behind_base(pr_url, &blocked_probe).await.unwrap());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "BLOCKED must consult compare .behind_by"
    );

    *response_body.lock().unwrap() = "0\n".to_owned();
    assert!(!probe_client.is_pr_behind_base(pr_url, &blocked_probe).await.unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn graphql_error_classifier_covers_partial_and_access_failure_classes() {
    use crate::probe::{GraphqlErrorClass, classify_graphql_error_entry};

    let alias_map = two_repo_alias_map();

    let bad_scopes = serde_json::json!({
        "type": "INSUFFICIENT_SCOPES",
        "message": "Your token has not been granted the required scopes to execute this query."
    });
    assert_eq!(
        classify_graphql_error_entry(&bad_scopes, &alias_map),
        GraphqlErrorClass::Inaccessible
    );

    let rate_limited = serde_json::json!({
        "type": "RATE_LIMITED",
        "message": "API rate limit already exceeded for user ID 1."
    });
    assert_eq!(
        classify_graphql_error_entry(&rate_limited, &alias_map),
        GraphqlErrorClass::RateLimited
    );

    let pr_deleted = serde_json::json!({
        "type": "NOT_FOUND",
        "path": ["query", "repo0", "pr1"],
        "message": "Could not resolve to a PullRequest with the number of 2."
    });
    assert_eq!(
        classify_graphql_error_entry(&pr_deleted, &alias_map),
        GraphqlErrorClass::PrNotFound
    );

    let repo_deleted = serde_json::json!({
        "type": "NOT_FOUND",
        "path": ["repo0"],
        "message": "Could not resolve to a Repository with the name 'acme/widgets'."
    });
    assert_eq!(
        classify_graphql_error_entry(&repo_deleted, &alias_map),
        GraphqlErrorClass::Inaccessible
    );

    let saml_forbidden = serde_json::json!({
        "type": "FORBIDDEN",
        "path": ["repo1"],
        "message": "Resource protected by organization SAML enforcement."
    });
    assert_eq!(
        classify_graphql_error_entry(&saml_forbidden, &alias_map),
        GraphqlErrorClass::Inaccessible
    );

    let transient_timeout = serde_json::json!({
        "type": "SERVICE_UNAVAILABLE",
        "message": "Something went wrong while executing your query."
    });
    assert_eq!(
        classify_graphql_error_entry(&transient_timeout, &alias_map),
        GraphqlErrorClass::Transient
    );
}

#[tokio::test]
async fn batched_probe_handles_json_rate_limit_and_partial_errors_without_cli_storms() {
    use std::os::unix::process::ExitStatusExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let thirty_urls: Vec<String> = (1..=30)
        .map(|n| format!("https://github.com/acme/repo/pull/{n}"))
        .collect();

    // 1. HTTP-200 JSON `RATE_LIMITED` error (empty stderr) must stop immediately without bisecting.
    let rate_calls = Arc::new(AtomicUsize::new(0));
    let rate_ref = rate_calls.clone();
    let mut rate_probe = CommandMergeProbe::new();
    rate_probe.test_runner = Some(Arc::new(move |_args| {
        rate_ref.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: serde_json::json!({
                    "errors": [{
                        "type": "RATE_LIMITED",
                        "message": "API rate limit already exceeded for user ID 1."
                    }]
                })
                .to_string()
                .into_bytes(),
                stderr: Vec::new(),
            })
        })
    }));
    crate::poll_metrics::TEST_RATE_LIMIT_REMAINING
        .scope(std::sync::atomic::AtomicI64::new(5000), async {
            let res = rate_probe.probe_batch_via_graphql(&thirty_urls).await;
            assert_eq!(rate_calls.load(Ordering::SeqCst), 1);
            assert_eq!(rate_limit_throttle_factor(), 8.0);
            assert!(res.values().all(|r| r.is_err()));
        })
        .await;

    // 2. Partial-batch response with 1 healthy PR, 1 deleted PR (`NOT_FOUND`), and 1 SAML `FORBIDDEN` repo:
    // resolves all three directly from the batch response with 0 `gh pr view` CLI calls!
    let partial_cli = Arc::new(AtomicUsize::new(0));
    let partial_cli_ref = partial_cli.clone();
    let mut partial_probe = CommandMergeProbe::new();
    partial_probe.test_runner = Some(Arc::new(move |args| {
        if args.first().map(String::as_str) == Some("pr") {
            partial_cli_ref.fetch_add(1, Ordering::SeqCst);
        }
        let is_queue_cap = args.iter().any(|a| a.contains("mergeQueue(branch:"));
        Box::pin(async move {
            if is_queue_cap {
                return Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: serde_json::json!({
                        "data": {
                            "rateLimit": { "cost": 1, "limit": 5000, "remaining": 4990, "used": 10, "resetAt": "2026-12-13T22:00:00Z" },
                            "repository": { "mergeQueue": { "id": "MQ_1" } }
                        }
                    })
                    .to_string()
                    .into_bytes(),
                    stderr: Vec::new(),
                });
            }
            // BTreeMap groups ("acme", "locked") as repo0 and ("acme", "open") as repo1.
            let commits = serde_json::json!({ "nodes": [{ "commit": {
                "oid": "head-1",
                "statusCheckRollup": { "contexts": {
                    "totalCount": 1,
                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                    "nodes": [{
                        "__typename": "CheckRun",
                        "name": "ci/build",
                        "isRequired": true,
                        "status": "COMPLETED",
                        "conclusion": "SUCCESS"
                    }]
                }}
            }}]});
            let pr0 = serde_json::json!({
                "repository": { "defaultBranchRef": { "name": "main" } },
                "baseRef": { "target": { "oid": "base-1" } },
                "state": "OPEN",
                "mergedAt": null,
                "closedAt": null,
                "mergeable": "MERGEABLE",
                "mergeStateStatus": "CLEAN",
                "baseRefOid": "base-1",
                "headRefOid": "head-1",
                "headRefName": "feat",
                "baseRefName": "main",
                "labels": { "nodes": [] },
                "reviewDecision": "APPROVED",
                "reviews": { "nodes": [] },
                "mergeQueueEntry": null,
                "autoMergeRequest": null,
                "mergeCommit": null,
                "updatedAt": "2026-12-13T20:00:00Z",
                "commits": commits
            });
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: serde_json::json!({
                    "data": {
                        "rateLimit": { "cost": 1, "limit": 5000, "remaining": 4991, "used": 9, "resetAt": "2026-12-13T22:00:00Z" },
                        "repo0": null,
                        "repo1": { "pr0": pr0, "pr1": null }
                    },
                    "errors": [
                        {
                            "type": "FORBIDDEN",
                            "path": ["repo0"],
                            "message": "Resource protected by organization SAML enforcement."
                        },
                        {
                            "type": "NOT_FOUND",
                            "path": ["repo1", "pr1"],
                            "message": "Could not resolve to a PullRequest with the number of 404."
                        }
                    ]
                })
                .to_string()
                .into_bytes(),
                stderr: b"gh: GraphQL partial errors\n".to_vec(),
            })
        })
    }));
    let healthy_url = "https://github.com/acme/open/pull/100".to_owned();
    let deleted_url = "https://github.com/acme/open/pull/404".to_owned();
    let forbidden_url = "https://github.com/acme/locked/pull/7".to_owned();
    let partial_out = partial_probe
        .probe_batch_via_graphql(&[healthy_url.clone(), deleted_url.clone(), forbidden_url.clone()])
        .await;
    assert_eq!(
        partial_cli.load(Ordering::SeqCst),
        0,
        "0 CLI fallbacks for NOT_FOUND or FORBIDDEN"
    );
    assert!(matches!(
        partial_out[&healthy_url].as_ref().unwrap().state,
        PrLifecycleState::Open(_)
    ));
    assert_eq!(
        partial_out[&deleted_url].as_ref().unwrap().state,
        PrLifecycleState::ClosedUnmerged
    );
    assert!(
        partial_out[&forbidden_url]
            .as_ref()
            .is_err_and(|e| crate::probe::is_inaccessible_probe_error(e)),
        "repo-level FORBIDDEN must remain an inaccessible error, not ClosedUnmerged",
    );
}

#[tokio::test]
async fn whole_response_forbidden_without_data_skips_bisection_and_cli_fallback() {
    use std::os::unix::process::ExitStatusExt;

    let calls = Arc::new(AtomicUsize::new(0));
    let cli_calls = Arc::new(AtomicUsize::new(0));
    let calls_c = calls.clone();
    let cli_c = cli_calls.clone();
    let mut probe = CommandMergeProbe::new();
    probe.test_runner = Some(Arc::new(move |args| {
        if args.first().map(String::as_str) == Some("pr") {
            cli_c.fetch_add(1, Ordering::SeqCst);
        } else {
            calls_c.fetch_add(1, Ordering::SeqCst);
        }
        Box::pin(async {
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: serde_json::json!({
                    "errors": [{
                        "type": "FORBIDDEN",
                        "message": "Resource protected by organization SAML enforcement."
                    }]
                })
                .to_string()
                .into_bytes(),
                stderr: b"gh: Resource protected by organization SAML enforcement.\n".to_vec(),
            })
        })
    }));

    let urls = vec![
        "https://github.com/locked-org/repo/pull/1".to_owned(),
        "https://github.com/locked-org/repo/pull/2".to_owned(),
        "https://github.com/locked-org/repo/pull/3".to_owned(),
        "https://github.com/locked-org/repo/pull/4".to_owned(),
    ];
    let results = probe.probe_batch_via_graphql(&urls).await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "whole-scope FORBIDDEN without data must not bisect"
    );
    assert_eq!(
        cli_calls.load(Ordering::SeqCst),
        0,
        "whole-scope FORBIDDEN without data must not fall back to gh pr view"
    );
    for url in &urls {
        assert!(
            results[url]
                .as_ref()
                .is_err_and(|e| crate::probe::is_inaccessible_probe_error(e)),
            "expected inaccessible error prefix for {url}, got {:?}",
            results[url]
        );
    }
}

#[tokio::test]
async fn scoped_forbidden_without_data_marks_only_that_repo_and_reprobes_the_rest() {
    use std::os::unix::process::ExitStatusExt;

    let graphql_calls = Arc::new(AtomicUsize::new(0));
    let graphql_ref = graphql_calls.clone();
    let mut probe = CommandMergeProbe::new();
    probe.test_runner = Some(Arc::new(move |args| {
        let is_cli = args.first().map(String::as_str) == Some("pr");
        let is_queue_cap = args.iter().any(|a| a.contains("mergeQueue(branch:"));
        if !is_cli && !is_queue_cap {
            graphql_ref.fetch_add(1, Ordering::SeqCst);
        }
        let query = args.to_vec().join(" ");
        let first_chunk = query.contains("locked-org");
        Box::pin(async move {
            if is_queue_cap {
                return Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: serde_json::json!({
                        "data": {
                            "rateLimit": { "cost": 1, "limit": 5000, "remaining": 4990, "used": 10, "resetAt": "2026-12-13T22:00:00Z" },
                            "repository": { "mergeQueue": { "id": "MQ_1" } }
                        }
                    })
                    .to_string()
                    .into_bytes(),
                    stderr: Vec::new(),
                });
            }
            if is_cli {
                return Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: serde_json::json!({
                        "state": "OPEN",
                        "mergedAt": null,
                        "closedAt": null,
                        "mergeable": "MERGEABLE",
                        "mergeStateStatus": "CLEAN",
                        "baseRefOid": "base-1",
                        "headRefOid": "head-1",
                        "headRefName": "feat",
                        "baseRefName": "main",
                        "labels": [],
                        "reviewDecision": "APPROVED",
                        "reviews": [],
                        "autoMergeRequest": null,
                        "mergeCommit": null,
                        "updatedAt": "2026-12-13T20:00:00Z",
                        "statusCheckRollup": [],
                        "defaultBranch": "main"
                    })
                    .to_string()
                    .into_bytes(),
                    stderr: Vec::new(),
                });
            }
            if first_chunk {
                // BTreeMap: acme/widgets = repo0, locked-org/secret = repo1.
                return Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(1 << 8),
                    stdout: serde_json::json!({
                        "errors": [{
                            "type": "FORBIDDEN",
                            "path": ["repo1"],
                            "message": "Resource protected by organization SAML enforcement."
                        }]
                    })
                    .to_string()
                    .into_bytes(),
                    stderr: b"gh: Resource protected by organization SAML enforcement.\n".to_vec(),
                });
            }
            let commits = serde_json::json!({ "nodes": [{ "commit": {
                "oid": "head-1",
                "statusCheckRollup": { "contexts": {
                    "totalCount": 1,
                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                    "nodes": [{
                        "__typename": "CheckRun",
                        "name": "ci/build",
                        "isRequired": true,
                        "status": "COMPLETED",
                        "conclusion": "SUCCESS"
                    }]
                }}
            }}]});
            let pr0 = serde_json::json!({
                "repository": { "defaultBranchRef": { "name": "main" } },
                "baseRef": { "target": { "oid": "base-1" } },
                "state": "OPEN",
                "mergedAt": null,
                "closedAt": null,
                "mergeable": "MERGEABLE",
                "mergeStateStatus": "CLEAN",
                "baseRefOid": "base-1",
                "headRefOid": "head-1",
                "headRefName": "feat",
                "baseRefName": "main",
                "labels": { "nodes": [] },
                "reviewDecision": "APPROVED",
                "reviews": { "nodes": [] },
                "mergeQueueEntry": null,
                "autoMergeRequest": null,
                "mergeCommit": null,
                "updatedAt": "2026-12-13T20:00:00Z",
                "commits": commits
            });
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: serde_json::json!({
                    "data": {
                        "rateLimit": { "cost": 1, "limit": 5000, "remaining": 4991, "used": 9, "resetAt": "2026-12-13T22:00:00Z" },
                        "repo0": { "pr0": pr0 }
                    }
                })
                .to_string()
                .into_bytes(),
                stderr: Vec::new(),
            })
        })
    }));

    let healthy_a = "https://github.com/acme/widgets/pull/1".to_owned();
    let healthy_b = "https://github.com/acme/widgets/pull/2".to_owned();
    let locked = "https://github.com/locked-org/secret/pull/3".to_owned();
    let results = probe
        .probe_batch_via_graphql(&[healthy_a.clone(), healthy_b.clone(), locked.clone()])
        .await;

    assert!(
        graphql_calls.load(Ordering::SeqCst) >= 2,
        "the healthy repo must be re-probed after the scoped FORBIDDEN, got {} graphql calls",
        graphql_calls.load(Ordering::SeqCst)
    );
    assert!(
        results[&locked]
            .as_ref()
            .is_err_and(|e| crate::probe::is_inaccessible_probe_error(e)),
        "locked-org must be Inaccessible, got {:?}",
        results[&locked]
    );
    assert!(
        results[&healthy_a].as_ref().is_ok(),
        "acme/widgets PR 1 must not inherit the other repo's FORBIDDEN, got {:?}",
        results[&healthy_a]
    );
    assert!(
        results[&healthy_b].as_ref().is_ok(),
        "acme/widgets PR 2 must not inherit the other repo's FORBIDDEN, got {:?}",
        results[&healthy_b]
    );
}

#[test]
fn whole_batch_inaccessible_ignores_scoped_forbidden_when_a_pathless_error_is_present() {
    let body = serde_json::json!({
        "data": {
            "repo0": { "pr0": { "state": "OPEN" }, "pr1": { "state": "OPEN" } },
            "repo1": null
        },
        "errors": [
            {
                "type": "FORBIDDEN",
                "path": ["repo1"],
                "message": "Resource protected by organization SAML enforcement."
            },
            {
                "type": "SERVICE_UNAVAILABLE",
                "message": "Something went wrong while executing your query."
            }
        ]
    });

    assert_eq!(
        classify_whole_batch_inaccessible("", Some(&body), &two_repo_alias_map()),
        None,
        "the scoped FORBIDDEN must not make the healthy repo's PRs inaccessible"
    );
}

#[test]
fn whole_batch_inaccessible_requires_a_pathless_inaccessible_error() {
    let no_data_scoped = serde_json::json!({
        "errors": [{
            "type": "FORBIDDEN",
            "path": ["repo1"],
            "message": "Resource protected by organization SAML enforcement."
        }]
    });
    assert_eq!(
        classify_whole_batch_inaccessible("", Some(&no_data_scoped), &two_repo_alias_map()),
        None,
        "a repo-scoped FORBIDDEN with no data object must not condemn the rest of the chunk"
    );

    let pathless = serde_json::json!({
        "data": { "repo0": { "pr0": { "state": "OPEN" } } },
        "errors": [{
            "type": "FORBIDDEN",
            "message": "Resource protected by organization SAML enforcement."
        }]
    });
    assert!(matches!(
        classify_whole_batch_inaccessible("", Some(&pathless), &two_repo_alias_map()),
        Some(WholeBatchInaccessible::Inaccessible(_))
    ));

    let no_data_pathless = serde_json::json!({
        "errors": [{
            "type": "FORBIDDEN",
            "message": "Resource protected by organization SAML enforcement."
        }]
    });
    assert!(matches!(
        classify_whole_batch_inaccessible("", Some(&no_data_pathless), &two_repo_alias_map()),
        Some(WholeBatchInaccessible::Inaccessible(_))
    ));

    let insufficient_scopes = serde_json::json!({
        "errors": [{
            "type": "INSUFFICIENT_SCOPES",
            "message": "Your token has not been granted the required scopes to execute this query."
        }]
    });
    assert!(matches!(
        classify_whole_batch_inaccessible("", Some(&insufficient_scopes), &two_repo_alias_map()),
        Some(WholeBatchInaccessible::PassLevel(_))
    ));
}

#[test]
fn stderr_only_insufficient_scopes_is_a_pass_level_auth_failure() {
    let stderr =
        "GraphQL: INSUFFICIENT_SCOPES: Your token has not been granted the required scopes to execute this query.";
    assert!(
        crate::probe::is_auth_failure_text(stderr),
        "scope markers must match stderr as well as GraphQL messages"
    );
    assert!(matches!(
        classify_whole_batch_inaccessible(stderr, None, &two_repo_alias_map()),
        Some(WholeBatchInaccessible::PassLevel(_))
    ));
    assert!(crate::probe::is_pass_level_probe_error(stderr));
}

#[test]
fn auth_failure_markers_agree_across_stderr_message_and_pass_level_paths() {
    for marker in crate::probe::AUTH_FAILURE_MARKERS {
        assert!(
            crate::probe::is_auth_failure_text(marker),
            "{marker} must be an auth-failure marker"
        );
        assert!(
            crate::probe::is_pass_level_probe_error(marker),
            "{marker} must be pass-level on the error string"
        );
        assert!(
            matches!(
                classify_whole_batch_inaccessible(marker, None, &two_repo_alias_map()),
                Some(WholeBatchInaccessible::PassLevel(_))
            ),
            "{marker} must classify the stderr-only path as pass-level"
        );

        let graphql = serde_json::json!({
            "errors": [{
                "type": "FORBIDDEN",
                "message": marker,
            }]
        });
        assert!(
            matches!(
                classify_whole_batch_inaccessible("", Some(&graphql), &two_repo_alias_map()),
                Some(WholeBatchInaccessible::PassLevel(_))
            ),
            "{marker} must classify the GraphQL response-message path as pass-level"
        );
    }
}

#[tokio::test]
async fn request_auth_failure_aborts_remaining_chunks_without_per_url_penalty() {
    use std::os::unix::process::ExitStatusExt;

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = calls.clone();
    let mut probe = CommandMergeProbe::new();
    probe.test_runner = Some(Arc::new(move |_args| {
        calls_ref.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: Vec::new(),
                stderr: b"HTTP 401: Bad credentials\n".to_vec(),
            })
        })
    }));

    let urls: Vec<String> = (1..=60)
        .map(|n| format!("https://github.com/acme/repo/pull/{n}"))
        .collect();
    let results = probe.probe_batch_via_graphql(&urls).await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "an auth failure must abort the remaining chunks instead of querying them"
    );
    assert_eq!(results.len(), urls.len());
    for url in &urls {
        let err = results[url].as_ref().unwrap_err();
        assert!(
            crate::probe::is_pass_level_probe_error(err),
            "{url} should carry a pass-level auth error, got {err}"
        );
        assert!(
            !crate::probe::is_inaccessible_probe_error(err),
            "a request-level auth failure must not be a permanent per-URL error: {err}"
        );
    }
}

#[tokio::test]
async fn field_level_forbidden_on_non_null_pr_node_routes_to_cli_fallback_not_inaccessible() {
    use std::os::unix::process::ExitStatusExt;

    let cli_calls = Arc::new(AtomicUsize::new(0));
    let cli_calls_ref = cli_calls.clone();
    let mut probe = CommandMergeProbe::new();
    probe.test_runner = Some(Arc::new(move |args| {
        let is_cli = args.first().map(String::as_str) == Some("pr");
        let is_queue_cap = args.iter().any(|a| a.contains("mergeQueue(branch:"));
        if is_cli {
            cli_calls_ref.fetch_add(1, Ordering::SeqCst);
        }
        Box::pin(async move {
            if is_queue_cap {
                return Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: serde_json::json!({
                        "data": {
                            "rateLimit": { "cost": 1, "limit": 5000, "remaining": 4990, "used": 10, "resetAt": "2026-12-13T22:00:00Z" },
                            "repository": { "mergeQueue": null }
                        }
                    })
                    .to_string()
                    .into_bytes(),
                    stderr: Vec::new(),
                });
            }
            if is_cli {
                return Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(1 << 8),
                    stdout: Vec::new(),
                    stderr: b"HTTP 502 Bad Gateway\n".to_vec(),
                });
            }
            // Batch GraphQL returns a non-null PR node alongside a field-level
            // FORBIDDEN deep under statusCheckRollup.
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: serde_json::json!({
                    "data": {
                        "rateLimit": { "cost": 1, "limit": 5000, "remaining": 4991, "used": 9, "resetAt": "2026-12-13T22:00:00Z" },
                        "repo0": {
                            "pr0": {
                                "repository": { "defaultBranchRef": { "name": "main" } },
                                "baseRef": { "target": { "oid": "base-1" } },
                                "state": "MERGED",
                                "mergedAt": "2026-12-13T20:00:00Z",
                                "closedAt": "2026-12-13T20:00:00Z",
                                "mergeable": "UNKNOWN",
                                "mergeStateStatus": "UNKNOWN",
                                "baseRefOid": "base-1",
                                "headRefOid": "head-1",
                                "headRefName": "feat",
                                "baseRefName": "main",
                                "labels": { "nodes": [] },
                                "reviewDecision": "APPROVED",
                                "reviews": { "nodes": [] },
                                "mergeQueueEntry": null,
                                "autoMergeRequest": null,
                                "mergeCommit": { "oid": "merge-1" },
                                "updatedAt": "2026-12-13T20:00:00Z",
                                "commits": { "nodes": [{ "commit": { "oid": "head-1", "statusCheckRollup": null } }] }
                            }
                        }
                    },
                    "errors": [{
                        "type": "FORBIDDEN",
                        "path": ["repo0", "pr0", "commits", "nodes", 0, "commit", "statusCheckRollup"],
                        "message": "Resource not accessible by integration"
                    }]
                })
                .to_string()
                .into_bytes(),
                stderr: Vec::new(),
            })
        })
    }));

    let url = "https://github.com/acme/repo/pull/42".to_owned();
    let results = probe.probe_batch_via_graphql(std::slice::from_ref(&url)).await;
    assert_eq!(
        cli_calls.load(Ordering::SeqCst),
        1,
        "a nested field-level FORBIDDEN on a non-null PR node must fall back to CLI instead of permanently backing off the PR"
    );
    let err = results[&url].as_ref().unwrap_err();
    assert!(
        !crate::probe::is_inaccessible_probe_error(err),
        "a nested field-level FORBIDDEN must not produce a permanent inaccessible error, got {err}"
    );
}

struct RestoreErrorBackoff(bool);

impl RestoreErrorBackoff {
    fn off() -> Self {
        let previous = crate::error_backoff_enabled();
        crate::set_error_backoff_enabled(false);
        Self(previous)
    }
}

impl Drop for RestoreErrorBackoff {
    fn drop(&mut self) {
        crate::set_error_backoff_enabled(self.0);
    }
}

/// With the kill switch off, a request-level auth failure must not stop later
/// chunks: the old bisection path reaches the CLI fallback, then the remaining
/// chunks still run. With it on, the pass-level prefix would be propagated and
/// no later chunk would be queried.
#[tokio::test]
async fn error_backoff_flag_off_does_not_abort_later_chunks_on_auth_failure() {
    use std::os::unix::process::ExitStatusExt;

    let _restore = RestoreErrorBackoff::off();
    let graphql_calls = Arc::new(AtomicUsize::new(0));
    let cli_calls = Arc::new(AtomicUsize::new(0));
    let mut probe = CommandMergeProbe::new();
    probe.test_runner = Some(Arc::new({
        let graphql_calls = graphql_calls.clone();
        let cli_calls = cli_calls.clone();
        move |args| {
            if args.first().map(String::as_str) == Some("api") {
                graphql_calls.fetch_add(1, Ordering::SeqCst);
            } else {
                cli_calls.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async move {
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(1 << 8),
                    stdout: Vec::new(),
                    stderr: b"HTTP 401: Bad credentials\n".to_vec(),
                })
            })
        }
    }));

    let urls: Vec<String> = (1..=60)
        .map(|n| format!("https://github.com/acme/repo/pull/{n}"))
        .collect();
    let results = probe.probe_batch_via_graphql(&urls).await;

    assert_eq!(results.len(), urls.len());
    assert!(
        graphql_calls.load(Ordering::SeqCst) >= 3,
        "all three 25-PR chunks must still be attempted"
    );
    assert_eq!(
        cli_calls.load(Ordering::SeqCst),
        urls.len(),
        "each singleton bisection leaf must use the old CLI fallback"
    );
    for url in &urls {
        let err = results[url].as_ref().unwrap_err();
        assert!(
            !err.starts_with(crate::probe::PASS_LEVEL_PROBE_ERROR_PREFIX),
            "flag off must not synthesize a pass-level abort for {url}: {err}"
        );
    }
}

/// A scoped inaccessible error with no `data` object used to be resolved
/// directly from the GraphQL error (no CLI fallback). With the flag off it
/// must follow the old singleton-leaf CLI path.
#[tokio::test]
async fn error_backoff_flag_off_falls_back_to_cli_for_scoped_inaccessible_errors() {
    use std::os::unix::process::ExitStatusExt;

    let _restore = RestoreErrorBackoff::off();
    let cli_calls = Arc::new(AtomicUsize::new(0));
    let mut probe = CommandMergeProbe::new();
    probe.test_runner = Some(Arc::new({
        let cli_calls = cli_calls.clone();
        move |args| {
            let is_graphql = args.first().map(String::as_str) == Some("api");
            if !is_graphql {
                cli_calls.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async move {
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(1 << 8),
                    stdout: if is_graphql {
                        serde_json::json!({
                            "errors": [{
                                "type": "FORBIDDEN",
                                "path": ["repo0"],
                                "message": "Resource protected by organization SAML enforcement."
                            }]
                        })
                        .to_string()
                        .into_bytes()
                    } else {
                        Vec::new()
                    },
                    stderr: if is_graphql {
                        Vec::new()
                    } else {
                        b"HTTP 401: Bad credentials\n".to_vec()
                    },
                })
            })
        }
    }));

    let url = "https://github.com/acme/repo/pull/1".to_owned();
    let results = probe
        .probe_batch_with_deadline(
            std::slice::from_ref(&url),
            tokio::time::Instant::now() + Duration::from_secs(30),
            ProbeDepth::Full,
        )
        .await;

    assert_eq!(
        cli_calls.load(Ordering::SeqCst),
        1,
        "flag off must use the CLI fallback for the scoped error"
    );
    let err = results[&url].as_ref().unwrap_err();
    assert!(
        !crate::probe::is_inaccessible_probe_error(err),
        "flag off must not resolve the scoped error directly as inaccessible: {err}"
    );
}
