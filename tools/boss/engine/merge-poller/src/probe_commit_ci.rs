//! CI checks addressed by commit id rather than by the PR's current head.
//!
//! GitHub keeps check results per commit, so a head a worker has since pushed
//! over still has its results. The shared PR observation only ever holds the
//! current head; this is the one lookup for an older one.

use boss_observation_contracts::ci_observations::CiChecks;
use serde_json::Value;

use super::*;
use crate::classify::{classify_ci_full, leaf_matches_check_name, review_signal_checks_for_owner};

/// Contexts fetched in one page; a commit with more is reported incomplete
/// (a failure among those listed is still a failure).
const COMMIT_CONTEXT_PAGE_SIZE: u32 = 100;

fn commit_ci_query(owner: &str, repo: &str, number: u64, sha: &str) -> String {
    let fields =
        crate::probe::ROLLUP_CONTEXT_NODE_FIELDS.replace(crate::probe::PR_NUMBER_PLACEHOLDER, &number.to_string());
    format!(
        "{{ repository(owner: \"{owner}\", name: \"{repo}\") {{ object(oid: \"{sha}\") {{ ... on Commit {{ oid \
         statusCheckRollup {{ contexts(first: {COMMIT_CONTEXT_PAGE_SIZE}) {{ totalCount pageInfo {{ hasNextPage }} \
         nodes {{ {fields} }} }} }} }} }} }} }}"
    )
}

/// Reshape the GraphQL response for one commit into [`CiChecks`]. `None` when
/// GitHub has no such commit or has recorded no checks for it.
pub(crate) fn parse_commit_ci(body: &Value, owner: &str) -> Option<CiChecks> {
    let commit = &body["data"]["repository"]["object"];
    let contexts = &commit["statusCheckRollup"]["contexts"];
    let leaves = contexts["nodes"].as_array().filter(|leaves| !leaves.is_empty())?;
    let complete =
        contexts["pageInfo"]["hasNextPage"] == false && contexts["totalCount"].as_u64() == Some(leaves.len() as u64);
    let review_signal_names = review_signal_checks_for_owner(owner);
    let ci_leaves: Vec<Value> = leaves
        .iter()
        .filter(|leaf| !leaf_matches_check_name(leaf, review_signal_names))
        .cloned()
        .collect();
    let status = classify_ci_full(&ci_leaves, None).status;
    let root = serde_json::json!({ "statusCheckRollup": leaves, "ciRollupComplete": complete });
    Some(crate::probe_ci::capture_checks(&root, owner, status))
}

impl CommandMergeProbe {
    pub(crate) async fn fetch_commit_ci(&self, pr_url: &str, sha: &str) -> Result<Option<CiChecks>> {
        let (owner, repo, number) = parse_pr_url_parts(pr_url).context("invalid GitHub PR URL")?;
        if sha.is_empty() || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(anyhow!("not a commit id: {sha:?}"));
        }
        let query = commit_ci_query(&owner, &repo, number, sha);
        let output = gh_scope(
            callers::MERGE_WHEN_READY,
            self.output(&["api", "graphql", "-f", &format!("query={query}")]),
        )
        .await
        .context("failed to spawn `gh api graphql`")?;
        if output.stdout.is_empty() {
            return Err(anyhow!(
                "commit CI lookup failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let body: Value = serde_json::from_slice(&output.stdout).context("invalid commit CI response")?;
        if body["data"]["repository"].is_null() {
            let errors = body.get("errors").map(Value::to_string).unwrap_or_default();
            return Err(anyhow!("commit CI lookup returned no repository: {errors}"));
        }
        Ok(parse_commit_ci(&body, &owner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_observation_contracts::ci_observations::CheckRole;

    fn body(nodes: Value, has_next: bool, total: u64) -> Value {
        serde_json::json!({ "data": { "repository": { "object": { "oid": "abc", "statusCheckRollup": {
            "contexts": { "totalCount": total, "pageInfo": { "hasNextPage": has_next }, "nodes": nodes }
        } } } } })
    }

    fn run(name: &str, conclusion: &str) -> Value {
        serde_json::json!({
            "__typename": "CheckRun", "name": name, "status": "COMPLETED",
            "conclusion": conclusion, "isRequired": true,
        })
    }

    #[test]
    fn a_failed_required_check_on_the_commit_is_reported_failing() {
        let checks = parse_commit_ci(&body(serde_json::json!([run("build", "FAILURE")]), false, 1), "o").unwrap();
        assert!(checks.checks.iter().any(|c| c.role == CheckRole::Ci && c.required));
        assert!(matches!(checks.required_status, OpenPrCiStatus::Failing { .. }));
    }

    #[test]
    fn a_commit_with_no_recorded_checks_has_no_result() {
        assert!(parse_commit_ci(&body(serde_json::json!([]), false, 0), "o").is_none());
        assert!(
            parse_commit_ci(
                &serde_json::json!({ "data": { "repository": { "object": null } } }),
                "o"
            )
            .is_none()
        );
    }

    #[test]
    fn a_truncated_page_is_incomplete() {
        let checks = parse_commit_ci(&body(serde_json::json!([run("build", "SUCCESS")]), true, 150), "o").unwrap();
        assert!(!checks.settled());
    }
}
