//! The one GitHub write this crate makes, through the shared [`GhRunner`] so it
//! honours the traffic pause and is counted like every other `gh` call.

use boss_github::gh_runner::{GhRunner, GhRunnerError};

pub const MARK_READY_MUTATION: &str = "mutation($id: ID!) { \
     markPullRequestReadyForReview(input: { pullRequestId: $id }) { pullRequest { isDraft } } }";

#[derive(Debug)]
pub(crate) enum MarkReadyError {
    Paused,
    RateLimited(String),
    Transient(String),
    Refused(String),
}

pub(crate) async fn mark_ready(github: &dyn GhRunner, node_id: &str) -> Result<(), MarkReadyError> {
    let body = github
        .graphql(MARK_READY_MUTATION, &[("id", node_id)], None)
        .await
        .map_err(classify)?;
    if body["data"]["markPullRequestReadyForReview"]["pullRequest"]["isDraft"] == false {
        Ok(())
    } else {
        Err(MarkReadyError::Transient(
            "GitHub did not confirm the pull request is ready for review".to_owned(),
        ))
    }
}

/// `gh api graphql` reports most refusals with no HTTP status, so the message
/// decides.
fn classify(error: GhRunnerError) -> MarkReadyError {
    if error.is_paused() {
        return MarkReadyError::Paused;
    }
    let lower = error.message.to_ascii_lowercase();
    let message = error.message;
    if error.http_status == Some(429) || lower.contains("rate limit") {
        MarkReadyError::RateLimited(message)
    } else if matches!(error.http_status, Some(401 | 403 | 404 | 422))
        || ["not accessible", "does not have", "must have", "could not resolve to"]
            .iter()
            .any(|refusal| lower.contains(refusal))
    {
        MarkReadyError::Refused(message)
    } else {
        MarkReadyError::Transient(message)
    }
}
