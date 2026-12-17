use super::*;
use std::{collections::VecDeque, sync::Mutex};

enum Step {
    Probe(&'static str),
    ProbeFailure(&'static str),
    /// `(mergeStateStatus, mergeable)`.
    ProbeMergeable(&'static str, &'static str),
    ProbeUnanswered(&'static str),
    Checks(&'static str),
    ChecksUnanswered(&'static str),
    Merge(MergeMode, Result<(), MergeFailure>),
}
struct Script(Mutex<VecDeque<Step>>);
impl Script {
    fn next(&self) -> Step {
        self.0.lock().unwrap().pop_front().expect("unexpected GitHub call")
    }
}
#[async_trait]
impl MergeClient for Script {
    async fn probe(&self, _: &str) -> Result<MergeProbe> {
        let (status, mergeable) = match self.next() {
            Step::Probe(status) => (status, "MERGEABLE"),
            Step::ProbeFailure(stderr) => {
                use std::os::unix::process::ExitStatusExt;
                return parse_merge_probe(&std::process::Output {
                    status: std::process::ExitStatus::from_raw(256),
                    stdout: vec![],
                    stderr: stderr.as_bytes().to_vec(),
                })
                .await;
            }
            Step::ProbeMergeable(status, mergeable) => (status, mergeable),
            Step::ProbeUnanswered(message) => return Err(MergeNotAnswered::new(message).into()),
            _ => panic!("expected probe"),
        };
        Ok(MergeProbe::builder()
            .head_ref_oid("head")
            .merge_state_status(status)
            .mergeable(mergeable)
            .state("OPEN")
            .is_draft(false)
            .review_decision("APPROVED")
            .build())
    }
    async fn checks(&self, _: &str) -> Result<Vec<serde_json::Value>> {
        match self.next() {
            Step::ChecksUnanswered(message) => Err(MergeFailure::NotAnswered(message.into()).into()),
            Step::Checks("none") => parse_required_checks(b"", b"no required checks reported"),
            Step::Checks(bucket) => Ok(vec![serde_json::json!({"bucket": bucket})]),
            _ => panic!("expected checks"),
        }
    }
    async fn merge(&self, _: &str, head: &str, mode: MergeMode) -> Result<(), MergeFailure> {
        assert_eq!(head, "head");
        let Step::Merge(expected, result) = self.next() else {
            panic!("expected merge")
        };
        assert_eq!(mode, expected);
        result
    }
}
async fn run(steps: Vec<Step>) -> Result<DirectMergeSuccess> {
    run_with_head(steps, None).await
}

async fn run_with_head(steps: Vec<Step>, expected_head: Option<&str>) -> Result<DirectMergeSuccess> {
    let script = Script(Mutex::new(steps.into()));
    let result = orchestrate(&script, "https://github.com/example/repo/pull/42", expected_head).await;
    assert!(script.0.lock().unwrap().is_empty(), "unused GitHub calls");
    result
}

#[tokio::test]
async fn ready_states_merge_directly() {
    for state in ["CLEAN", "UNSTABLE", "HAS_HOOKS"] {
        assert!(
            run(vec![Step::Probe(state), Step::Merge(MergeMode::Direct, Ok(()))])
                .await
                .is_ok()
        );
    }
}

fn blocked() -> Vec<Step> {
    vec![
        Step::Probe("BLOCKED"),
        Step::Checks("pass"),
        Step::Merge(MergeMode::Auto, Err(MergeFailure::AutoMergeDisabled)),
        Step::Merge(MergeMode::Direct, Err(MergeFailure::Pending)),
    ]
}

#[tokio::test]
async fn disabled_auto_merge_waits_only_for_observed_pending_checks() {
    let mut steps = blocked();
    steps.extend([Step::Probe("BLOCKED"), Step::Checks("pending")]);
    assert!(run(steps).await.unwrap_err().is::<WaitingForChecks>());
}

#[tokio::test]
async fn passing_or_absent_checks_report_branch_rules() {
    for bucket in ["pass", "none"] {
        let mut steps = blocked();
        steps.extend([
            Step::Probe("BLOCKED"),
            Step::Checks(bucket),
            Step::Merge(MergeMode::Direct, Err(MergeFailure::Pending)),
            Step::Probe("BLOCKED"),
            Step::Checks(bucket),
        ]);
        let err = run(steps).await.unwrap_err();
        assert_eq!(err.downcast_ref::<MergeFailure>(), Some(&MergeFailure::BranchRules));
    }
}

#[tokio::test]
async fn checks_finishing_during_verification_merge_directly() {
    let mut steps = blocked();
    steps.extend([
        Step::Probe("BLOCKED"),
        Step::Checks("pass"),
        Step::Merge(MergeMode::Direct, Ok(())),
    ]);
    assert!(run(steps).await.is_ok());
}

#[tokio::test]
async fn checks_restarting_during_final_direct_attempt_are_verified() {
    let mut steps = blocked();
    steps.extend([
        Step::Probe("CLEAN"),
        Step::Checks("pass"),
        Step::Merge(MergeMode::Direct, Err(MergeFailure::Pending)),
        Step::Probe("BLOCKED"),
        Step::Checks("pending"),
    ]);
    assert!(run(steps).await.unwrap_err().is::<WaitingForChecks>());
}

#[test]
fn absent_required_checks_are_distinct_from_unreadable_checks() {
    assert!(
        parse_required_checks(
            b"",
            b"no required checks reported on the 'fix-connection-timeout' branch"
        )
        .unwrap()
        .is_empty()
    );
    assert!(matches!(
        parse_required_checks(b"", b"HTTP 502").unwrap_err().downcast_ref::<MergeFailure>(),
        Some(MergeFailure::NotAnswered(detail)) if detail.to_ascii_lowercase().contains("http 502")
    ));
    assert!(parse_required_checks(b"", b"no checks reported").unwrap().is_empty());
    assert_eq!(
        parse_required_checks(b"", b"garbled required-check payload")
            .unwrap_err()
            .downcast_ref::<MergeFailure>(),
        Some(&MergeFailure::RequiredChecksUnconfirmed)
    );
    assert_eq!(
        parse_required_checks(b"not JSON", b"")
            .unwrap_err()
            .downcast_ref::<MergeFailure>(),
        Some(&MergeFailure::RequiredChecksUnconfirmed)
    );
}

#[test]
fn a_rate_limited_checks_call_is_unanswered() {
    let err = parse_required_checks(b"", b"GraphQL: API rate limit already exceeded for user ID 401512.");
    assert!(matches!(
        err.unwrap_err().downcast_ref::<MergeFailure>(),
        Some(MergeFailure::NotAnswered(message)) if message.contains("rate limit")
    ));
}

#[tokio::test]
async fn pending_required_check_wording_from_direct_falls_back_to_auto() {
    assert!(
        run(vec![
            Step::Probe("CLEAN"),
            Step::Merge(
                MergeMode::Direct,
                Err(MergeFailure::classify("5 of 5 required status checks are expected")),
            ),
            Step::Merge(MergeMode::Auto, Ok(())),
        ])
        .await
        .is_ok()
    );
}

#[tokio::test]
async fn auto_disabled_pending_required_checks_wait_for_observed_checks() {
    let err = run(vec![
        Step::Probe("BLOCKED"),
        Step::Checks("pass"),
        Step::Merge(MergeMode::Auto, Err(MergeFailure::AutoMergeDisabled)),
        Step::Merge(
            MergeMode::Direct,
            Err(MergeFailure::classify("Required status check \"build\" is expected")),
        ),
        Step::Probe("BLOCKED"),
        Step::Checks("pending"),
    ])
    .await
    .unwrap_err();
    assert!(err.is::<WaitingForChecks>());
}

#[tokio::test]
async fn genuine_push_restriction_does_not_wait() {
    let err = run(vec![
        Step::Probe("BLOCKED"),
        Step::Checks("pass"),
        Step::Merge(
            MergeMode::Auto,
            Err(MergeFailure::classify("GH013: repository rule violations")),
        ),
    ])
    .await
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<MergeFailure>(),
        Some(&MergeFailure::PushRestriction {
            github_output: "GH013: repository rule violations".into()
        })
    );
}

fn conflict(err: anyhow::Error) -> bool {
    err.downcast_ref::<MergeFailure>() == Some(&MergeFailure::Conflict)
}

#[tokio::test]
async fn a_conflicting_probe_is_reported_as_a_conflict_before_any_merge_call() {
    for (status, mergeable) in [
        ("DIRTY", "CONFLICTING"),
        ("DIRTY", "UNKNOWN"),
        ("BLOCKED", "CONFLICTING"),
    ] {
        let err = run(vec![Step::ProbeMergeable(status, mergeable)]).await.unwrap_err();
        assert!(conflict(err), "{status}/{mergeable}");
    }
}

/// GitHub computes mergeability lazily: the probe before the request can say
/// `UNKNOWN` for a PR that conflicts, and the refusal may not name the
/// conflict. The conflict must still be reported as one.
#[tokio::test]
async fn an_unsettled_probe_followed_by_a_vague_refusal_is_a_conflict_once_github_settles() {
    for refusal in [MergeFailure::Other, MergeFailure::BranchRules] {
        let err = run(vec![
            Step::ProbeMergeable("BLOCKED", "UNKNOWN"),
            Step::Checks("pass"),
            Step::Merge(MergeMode::Auto, Err(refusal.clone())),
            Step::Merge(MergeMode::Direct, Err(refusal)),
            Step::ProbeMergeable("DIRTY", "CONFLICTING"),
        ])
        .await
        .unwrap_err();
        assert!(conflict(err));
    }
}

#[tokio::test]
async fn a_vague_refusal_stays_vague_when_github_settles_without_a_conflict() {
    let err = run(vec![
        Step::ProbeMergeable("BLOCKED", "UNKNOWN"),
        Step::Checks("pass"),
        Step::Merge(MergeMode::Auto, Err(MergeFailure::Other)),
        Step::Merge(MergeMode::Direct, Err(MergeFailure::Other)),
        Step::ProbeMergeable("BLOCKED", "MERGEABLE"),
    ])
    .await
    .unwrap_err();
    assert_eq!(err.downcast_ref::<MergeFailure>(), Some(&MergeFailure::Other));
}

/// The probe before the request can be stale in the other direction too:
/// it reads `MERGEABLE`, a base-branch move makes the PR conflict, and the
/// refusal does not name it. No second press is needed to find that out.
#[tokio::test]
async fn a_stale_mergeable_probe_followed_by_a_vague_refusal_is_a_conflict_once_github_settles() {
    for refusal in [MergeFailure::Other, MergeFailure::BranchRules] {
        let err = run(vec![
            Step::Probe("BLOCKED"),
            Step::Checks("pass"),
            Step::Merge(MergeMode::Auto, Err(refusal.clone())),
            Step::Merge(MergeMode::Direct, Err(refusal)),
            Step::ProbeMergeable("DIRTY", "CONFLICTING"),
        ])
        .await
        .unwrap_err();
        assert!(conflict(err));
    }
}

#[tokio::test]
async fn a_vague_refusal_stays_vague_when_the_fresh_state_is_settled_and_clean() {
    let err = run(vec![
        Step::Probe("BLOCKED"),
        Step::Checks("pass"),
        Step::Merge(MergeMode::Auto, Err(MergeFailure::Other)),
        Step::Merge(MergeMode::Direct, Err(MergeFailure::Other)),
        Step::ProbeMergeable("BLOCKED", "MERGEABLE"),
    ])
    .await
    .unwrap_err();
    assert_eq!(err.downcast_ref::<MergeFailure>(), Some(&MergeFailure::Other));
}

/// GitHub still has not settled after the refusal: the outcome must not hang
/// on timing or a second press, so the request is held for the merge poller,
/// which classifies it against the PR's state on its next passes.
#[tokio::test]
async fn an_unsettled_state_after_a_vague_refusal_holds_the_request_for_reconciliation() {
    for first in ["UNKNOWN", "MERGEABLE"] {
        let err = run(vec![
            Step::ProbeMergeable("BLOCKED", first),
            Step::Checks("pass"),
            Step::Merge(MergeMode::Auto, Err(MergeFailure::Other)),
            Step::Merge(MergeMode::Direct, Err(MergeFailure::Other)),
            Step::ProbeMergeable("BLOCKED", "UNKNOWN"),
        ])
        .await
        .unwrap_err();
        let unsettled = err
            .downcast_ref::<MergeabilityUnsettled>()
            .expect("an unsettled mergeability result");
        assert!(
            !err.is::<WaitingForChecks>(),
            "must not be misclassified as WaitingForChecks"
        );
        assert_eq!(unsettled.head_sha, "head");
    }
}

#[tokio::test]
async fn temporary_merge_failure_retains_the_probed_head_without_fallback_calls() {
    for ready in [true, false] {
        let mut steps = vec![Step::Probe(if ready { "CLEAN" } else { "BLOCKED" })];
        if !ready {
            steps.push(Step::Checks("pass"));
        }
        steps.push(Step::Merge(
            if ready { MergeMode::Direct } else { MergeMode::Auto },
            Err(MergeFailure::NotAnswered("HTTP 429: API rate limit".into())),
        ));
        let error = run(steps).await.unwrap_err();
        let temporary = error.downcast_ref::<MergeNotAnswered>().unwrap();
        assert_eq!(temporary.head_sha.as_deref(), Some("head"));
        assert!(temporary.to_string().contains("HTTP 429"));
    }
}

#[tokio::test]
async fn a_rate_limited_probe_keeps_the_approved_head() {
    let error = run_with_head(
        vec![Step::ProbeUnanswered("GraphQL: API rate limit already exceeded")],
        Some("approved-head"),
    )
    .await
    .unwrap_err();
    let temporary = error.downcast_ref::<MergeNotAnswered>().unwrap();
    assert_eq!(temporary.head_sha.as_deref(), Some("approved-head"));
}

#[tokio::test]
async fn unanswered_verification_keeps_the_probed_head() {
    for extra in [
        vec![Step::ProbeUnanswered("GraphQL: API rate limit already exceeded")],
        vec![
            Step::Probe("BLOCKED"),
            Step::ChecksUnanswered("GraphQL: API rate limit already exceeded"),
        ],
    ] {
        let mut steps = blocked();
        steps.extend(extra);
        let error = run(steps).await.unwrap_err();
        let temporary = error.downcast_ref::<MergeNotAnswered>().unwrap();
        assert_eq!(temporary.head_sha.as_deref(), Some("head"));
    }
}

#[tokio::test]
async fn rate_limited_probe_stops_before_any_merge_command() {
    for message in [
        "API rate limit exceeded",
        "GraphQL: RATE_LIMITED",
        "HTTP 429",
        "abuse detection",
    ] {
        let err = run(vec![Step::ProbeFailure(message)]).await.unwrap_err();
        assert!(
            err.downcast_ref::<MergeNotAnswered>()
                .is_some_and(|temporary| temporary.to_string().contains(message)),
            "{err:#}"
        );
    }
}

#[test]
fn rate_limited_required_check_read_is_unanswered() {
    let err = parse_required_checks(b"", b"HTTP 429").unwrap_err();
    assert!(matches!(
        err.downcast_ref::<MergeFailure>(),
        Some(MergeFailure::NotAnswered(_))
    ));
}

#[tokio::test]
async fn unanswered_required_checks_read_aborts_only_when_rate_limit_guard_is_on() {
    // Guard ON: abort before calling merge when required-checks read is unanswered.
    let guard_on = Script(Mutex::new(
        vec![Step::Probe("BLOCKED"), Step::ChecksUnanswered("HTTP 502: Bad Gateway")].into(),
    ));
    let err = orchestrate_with_guard(&guard_on, "https://github.com/example/repo/pull/42", None, true)
        .await
        .unwrap_err();
    assert!(guard_on.0.lock().unwrap().is_empty(), "unused GitHub calls");
    assert!(
        err.downcast_ref::<MergeNotAnswered>()
            .is_some_and(|e| e.to_string().contains("HTTP 502")),
        "{err:#}"
    );

    // Guard OFF: ignore the unanswered required-checks read and proceed to arm auto-merge.
    let guard_off = Script(Mutex::new(
        vec![
            Step::Probe("BLOCKED"),
            Step::ChecksUnanswered("HTTP 502: Bad Gateway"),
            Step::Merge(MergeMode::Auto, Ok(())),
        ]
        .into(),
    ));
    let ok = orchestrate_with_guard(&guard_off, "https://github.com/example/repo/pull/42", None, false)
        .await
        .unwrap();
    assert!(guard_off.0.lock().unwrap().is_empty(), "unused GitHub calls");
    assert_eq!(ok.head_sha, "head");
}
