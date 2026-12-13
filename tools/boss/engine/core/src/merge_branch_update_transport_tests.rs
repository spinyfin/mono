use super::*;
use boss_github::gh_runner::{GhResponse, GhRunnerError};
use serde_json::{Value, json};

struct Runner {
    first_parent: &'static str,
    error: Option<&'static str>,
}

#[async_trait::async_trait]
impl GhRunner for Runner {
    async fn graphql(
        &self,
        query: &str,
        vars: &[(&str, &str)],
        _: Option<&str>,
    ) -> std::result::Result<Value, GhRunnerError> {
        if query.starts_with("query") {
            assert_eq!(vars, &[("url", "https://github.com/example/repo/pull/42")]);
            return Ok(json!({"data": {"resource": {"id": "pr-node"}}}));
        }
        assert!(query.contains("expectedHeadOid:$head,updateMethod:MERGE"));
        assert_eq!(vars, &[("id", "pr-node"), ("head", "approved")]);
        if let Some(error) = self.error {
            return Err(GhRunnerError::transient(error));
        }
        Ok(json!({"data": {"updatePullRequestBranch": {"pullRequest": {
            "headRefOid": "updated", "headRef": {"target": {"parents": {"nodes": [
                {"oid": self.first_parent}, {"oid": "base"}
            ]}}}
        }}}}))
    }
    async fn rest_get(&self, _: &str, _: Option<&str>) -> std::result::Result<GhResponse, GhRunnerError> {
        panic!("unexpected REST call")
    }
    async fn rest_patch(
        &self,
        _: &str,
        _: &[(&str, &str)],
        _: Option<&str>,
    ) -> std::result::Result<GhResponse, GhRunnerError> {
        panic!("unexpected REST call")
    }
    async fn rest_post(&self, _: &str, _: &Value, _: Option<&str>) -> std::result::Result<GhResponse, GhRunnerError> {
        panic!("unexpected REST call")
    }
}

#[tokio::test]
async fn github_update_preserves_expected_head_and_verifies_merge_parent() {
    let runner = Runner {
        first_parent: "approved",
        error: None,
    };
    assert_eq!(
        update_on_github(&runner, "https://github.com/example/repo/pull/42", "approved")
            .await
            .unwrap(),
        "updated"
    );
    let runner = Runner {
        first_parent: "concurrent-push",
        error: None,
    };
    assert!(
        update_on_github(&runner, "https://github.com/example/repo/pull/42", "approved")
            .await
            .unwrap_err()
            .to_string()
            .contains("expected head")
    );
}

#[tokio::test]
async fn github_update_distinguishes_conflicts_from_permission_errors() {
    for (message, conflict) in [
        ("Merge conflict", true),
        ("Resource not accessible by integration", false),
    ] {
        let runner = Runner {
            first_parent: "approved",
            error: Some(message),
        };
        let error = update_on_github(&runner, "https://github.com/example/repo/pull/42", "approved")
            .await
            .unwrap_err();
        assert_eq!(
            matches!(error.downcast_ref::<MergeFailure>(), Some(MergeFailure::Conflict)),
            conflict
        );
    }
}
