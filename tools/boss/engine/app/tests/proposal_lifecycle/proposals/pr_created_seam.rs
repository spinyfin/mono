//! Handler-level coverage of permanent PR-report conflict rejection.

use super::*;

const PR_CREATED_URL_ONE: &str = "https://github.com/spinyfin/mono/pull/1";
const PR_CREATED_URL_TWO: &str = "https://github.com/spinyfin/mono/pull/2";

fn chore_pr_url(fx: &WorkerFixture) -> Option<String> {
    match fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap() {
        boss_work_db::WorkItem::Chore(task) => task.pr_url,
        other => panic!("expected chore, got {other:?}"),
    }
}

async fn submit_pr_created(fx: &WorkerFixture, url: &str, key: &str) -> FrontendEvent {
    call_with_peer(
        &fx.server_state,
        Some(fx.peer_pid),
        submit_request_keyed(&fx.execution_id, ProposalKind::PrCreated, json!({"pr_url": url}), key),
    )
    .await
}

/// A conflicting `pr_created` submission is stored as `Rejected` and the
/// existing binding stays in place.
#[tokio::test]
async fn conflicting_pr_created_is_rejected() {
    let fx = WorkerFixture::new();

    let (first, _) = submitted(submit_pr_created(&fx, PR_CREATED_URL_ONE, "pr-1").await);
    assert_eq!(first.state, ProposalState::Applied);
    assert_eq!(chore_pr_url(&fx).as_deref(), Some(PR_CREATED_URL_ONE));

    let (second, _) = submitted(submit_pr_created(&fx, PR_CREATED_URL_TWO, "pr-2").await);
    assert_eq!(
        second.state,
        ProposalState::Rejected,
        "terminal policy must reject a conflicting PR URL"
    );
    assert_eq!(
        chore_pr_url(&fx).as_deref(),
        Some(PR_CREATED_URL_ONE),
        "the original binding must survive a rejected conflict"
    );
}

/// Persisted false seam overrides cannot permit a conflicting PR report.
#[tokio::test]
async fn conflicting_pr_created_is_rejected_after_reload() {
    let fx = WorkerFixture::new();
    std::fs::write(
        fx.server_state.feature_flags.path(),
        "worker_terminal_protocol = false\npr_created_proposals_seam = false\nrun_done_proposals_seam = false\n",
    )
    .unwrap();
    fx.server_state.feature_flags.load().unwrap();

    let (first, _) = submitted(submit_pr_created(&fx, PR_CREATED_URL_ONE, "pr-1").await);
    assert_eq!(first.state, ProposalState::Applied);
    assert_eq!(chore_pr_url(&fx).as_deref(), Some(PR_CREATED_URL_ONE));

    let (second, _) = submitted(submit_pr_created(&fx, PR_CREATED_URL_TWO, "pr-2").await);
    assert_eq!(
        second.state,
        ProposalState::Rejected,
        "persisted false seam overrides must not admit a conflicting PR report"
    );
    assert_eq!(
        chore_pr_url(&fx).as_deref(),
        Some(PR_CREATED_URL_ONE),
        "the original binding must survive the rejected conflicting declaration"
    );
}
