//! The GitHub calls this crate makes, through the shared [`GhRunner`] so they
//! honour the traffic pause and are counted like every other `gh` call.

use std::collections::BTreeSet;

use boss_github::gh_runner::{GhRunner, GhRunnerError};
use boss_github::{GhFailure, classify_failure};
use serde_json::Value;

use crate::checks::RequiredContexts;

pub const MARK_READY_MUTATION: &str = "mutation($id: ID!) { \
     markPullRequestReadyForReview(input: { pullRequestId: $id }) { pullRequest { isDraft } } }";

pub const PR_TARGET_QUERY: &str = "query($id: ID!) { node(id: $id) { ... on PullRequest { \
     headRefOid baseRefName baseRepository { nameWithOwner } } } }";

/// Refusals `gh api graphql` words in ways the shared classifier does not know.
const PUBLICATION_REFUSALS: [&str; 4] = ["not accessible", "does not have", "must have", "could not resolve to"];

/// How many branch rules one read returns; a full page may hide more.
const RULES_PAGE: usize = 100;

#[derive(Debug)]
pub(crate) enum MarkReadyError {
    Paused,
    RateLimited(String),
    Transient(String),
    Refused(String),
}

/// What GitHub says about the PR right now.
#[derive(Debug)]
pub(crate) struct PublicationTarget {
    pub head: String,
    pub required: RequiredContexts,
}

pub(crate) async fn publication_target(
    github: &dyn GhRunner,
    node_id: &str,
) -> Result<PublicationTarget, GhRunnerError> {
    let body = github.graphql(PR_TARGET_QUERY, &[("id", node_id)], None).await?;
    let pr = &body["data"]["node"];
    let (Some(head), Some(branch), Some(repo)) = (
        pr["headRefOid"].as_str(),
        pr["baseRefName"].as_str(),
        pr["baseRepository"]["nameWithOwner"].as_str(),
    ) else {
        return Err(GhRunnerError::transient("GitHub did not describe the pull request"));
    };
    // REST, because GraphQL reports required checks relative to the viewer: an
    // administrator who may bypass them sees an empty list.
    let branch = encode_path(branch);
    let protection = github
        .rest_get(&format!("repos/{repo}/branches/{branch}"), None)
        .await?
        .body;
    let rules = github
        .rest_get(
            &format!("repos/{repo}/rules/branches/{branch}?per_page={RULES_PAGE}"),
            None,
        )
        .await?
        .body;
    Ok(PublicationTarget {
        head: head.to_owned(),
        required: required_contexts(&protection, &rules),
    })
}

/// The union of classic branch protection and rulesets, or
/// [`RequiredContexts::Unknown`] if either cannot be read in full.
fn required_contexts(branch: &Value, rules: &Value) -> RequiredContexts {
    match (protection_contexts(branch), ruleset_contexts(rules)) {
        (Some(mut names), Some(more)) => {
            names.extend(more);
            RequiredContexts::Known(names)
        }
        _ => RequiredContexts::Unknown,
    }
}

fn protection_contexts(branch: &Value) -> Option<BTreeSet<String>> {
    if !branch["protected"].as_bool()? {
        return Some(BTreeSet::new());
    }
    let checks = &branch["protection"]["required_status_checks"];
    if checks["enforcement_level"].as_str()? == "off" {
        return Some(BTreeSet::new());
    }
    checks["contexts"]
        .as_array()?
        .iter()
        .map(|name| name.as_str().map(str::to_owned))
        .collect()
}

fn ruleset_contexts(rules: &Value) -> Option<BTreeSet<String>> {
    let rules = rules.as_array().filter(|rules| rules.len() < RULES_PAGE)?;
    let mut names = BTreeSet::new();
    for rule in rules {
        match rule["type"].as_str()? {
            "required_status_checks" => {
                for check in rule["parameters"]["required_status_checks"].as_array()? {
                    names.insert(check["context"].as_str()?.to_owned());
                }
            }
            // These require checks without naming them.
            "workflows" | "code_scanning" | "code_quality" => return None,
            _ => {}
        }
    }
    Some(names)
}

fn encode_path(branch: &str) -> String {
    branch
        .bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'/' => char::from(byte).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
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
    let shared = classify_failure(&error.message);
    let lower = error.message.to_ascii_lowercase();
    let message = error.message;
    if error.http_status == Some(429) || shared == GhFailure::RateLimited {
        MarkReadyError::RateLimited(message)
    } else if matches!(shared, GhFailure::NotAuthorized | GhFailure::NotFound)
        || matches!(error.http_status, Some(401 | 403 | 404 | 422))
        || PUBLICATION_REFUSALS.iter().any(|refusal| lower.contains(refusal))
    {
        MarkReadyError::Refused(message)
    } else {
        MarkReadyError::Transient(message)
    }
}
