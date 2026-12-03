use super::*;
use std::{collections::VecDeque, sync::Mutex};

enum Step {
    Probe(&'static str),
    Checks(&'static str),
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
        let Step::Probe(status) = self.next() else {
            panic!("expected probe")
        };
        Ok(MergeProbe::builder()
            .head_ref_oid("head")
            .merge_state_status(status)
            .mergeable("MERGEABLE")
            .state("OPEN")
            .is_draft(false)
            .review_decision("APPROVED")
            .build())
    }
    async fn checks(&self, _: &str) -> Result<Vec<serde_json::Value>> {
        let Step::Checks(bucket) = self.next() else {
            panic!("expected checks")
        };
        if bucket == "none" {
            return parse_required_checks(b"", b"no required checks reported");
        }
        Ok(vec![serde_json::json!({"bucket": bucket})])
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
    let script = Script(Mutex::new(steps.into()));
    let result = orchestrate(&script, "https://github.com/example/repo/pull/42", None).await;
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
    assert!(parse_required_checks(b"", b"no checks reported").unwrap().is_empty());
    assert_eq!(
        parse_required_checks(b"", b"HTTP 502")
            .unwrap_err()
            .downcast_ref::<MergeFailure>(),
        Some(&MergeFailure::RequiredChecksUnconfirmed)
    );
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
