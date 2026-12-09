//! Confirmed withdrawal of GitHub-native merge requests.
use super::*;

pub(super) struct State {
    id: String,
    pub queued: bool,
    pub auto: bool,
}

#[async_trait]
pub(super) trait Client: Send + Sync {
    async fn probe(&self, url: &str) -> Result<State>;
    async fn dequeue(&self, id: &str) -> Result<()>;
    async fn disable(&self, url: &str) -> Result<()>;
}

pub(super) struct Github;

async fn command(query: &str, vars: &[(&str, &str)]) -> Result<serde_json::Value> {
    use boss_github::gh_runner::{CommandGhRunner, GhRunner};
    let value = gh_scope(callers::MERGE_WHEN_READY, CommandGhRunner.graphql(query, vars, None))
        .await
        .map_err(|err| anyhow!("GitHub merge withdrawal failed: {}", err.message))?;
    if let Some(errors) = value.get("errors") {
        anyhow::bail!("GitHub merge withdrawal failed: {errors}");
    }
    Ok(value)
}

#[async_trait]
impl Client for Github {
    async fn probe(&self, url: &str) -> Result<State> {
        let (owner, repo, number) =
            boss_github::pr_url::parse_pr_url_parts(url).ok_or_else(|| anyhow!("invalid PR URL: {url}"))?;
        let query = "query($owner:String!,$repo:String!,$number:Int!){repository(owner:$owner,name:$repo){pullRequest(number:$number){id mergeQueueEntry{id} autoMergeRequest{enabledAt}}}}";
        let value = command(
            query,
            &[("owner", owner), ("repo", repo), ("number", &number.to_string())],
        )
        .await?;
        let pr = &value["data"]["repository"]["pullRequest"];
        let id = pr["id"]
            .as_str()
            .ok_or_else(|| anyhow!("GitHub omitted PR merge state"))?;
        if pr.get("mergeQueueEntry").is_none() || pr.get("autoMergeRequest").is_none() {
            anyhow::bail!("GitHub omitted queue or auto-merge state");
        }
        Ok(State {
            id: id.into(),
            queued: !pr["mergeQueueEntry"].is_null(),
            auto: !pr["autoMergeRequest"].is_null(),
        })
    }

    async fn dequeue(&self, id: &str) -> Result<()> {
        command(
            "mutation($id:ID!){dequeuePullRequest(input:{pullRequestId:$id}){clientMutationId}}",
            &[("id", id)],
        )
        .await?;
        Ok(())
    }

    async fn disable(&self, url: &str) -> Result<()> {
        // gh may emit human-readable output on success.
        let output = gh_scope(
            callers::MERGE_WHEN_READY,
            gh_output(&["pr", "merge", "--disable-auto", url]),
        )
        .await?;
        anyhow::ensure!(
            output.status.success(),
            "GitHub disable-auto failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}

pub(super) async fn disarm(client: &dyn Client, url: &str) -> Result<()> {
    let state = client.probe(url).await?;
    if state.queued {
        client.dequeue(&state.id).await?;
    }
    if state.auto {
        client.disable(url).await?;
    }
    let confirmed = client.probe(url).await?;
    anyhow::ensure!(
        !confirmed.queued && !confirmed.auto,
        "GitHub merge withdrawal not confirmed: queued={}, auto_merge={}",
        confirmed.queued,
        confirmed.auto
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Mock {
        states: Mutex<std::collections::VecDeque<(bool, bool)>>,
        calls: Mutex<Vec<&'static str>>,
        fail: bool,
    }
    #[async_trait]
    impl Client for Mock {
        async fn probe(&self, _: &str) -> Result<State> {
            let (queued, auto) = self.states.lock().unwrap().pop_front().unwrap();
            Ok(State {
                id: "node".into(),
                queued,
                auto,
            })
        }
        async fn dequeue(&self, id: &str) -> Result<()> {
            assert_eq!(id, "node");
            self.calls.lock().unwrap().push("dequeue");
            anyhow::ensure!(!self.fail, "GitHub unavailable");
            Ok(())
        }
        async fn disable(&self, _: &str) -> Result<()> {
            self.calls.lock().unwrap().push("disable");
            Ok(())
        }
    }
    #[tokio::test]
    async fn withdraws_and_confirms() {
        for (initial, expected) in [
            ((true, false), vec!["dequeue"]),
            ((false, true), vec!["disable"]),
            ((true, true), vec!["dequeue", "disable"]),
            ((false, false), vec![]),
        ] {
            let mock = Mock {
                states: Mutex::new([initial, (false, false)].into()),
                calls: Mutex::new(vec![]),
                fail: false,
            };
            disarm(&mock, "url").await.unwrap();
            assert_eq!(*mock.calls.lock().unwrap(), expected);
        }
    }
    #[tokio::test]
    async fn rejects_failure_and_unconfirmed_success() {
        for fail in [true, false] {
            let mock = Mock {
                states: Mutex::new([(true, false), (true, false)].into()),
                calls: Mutex::new(vec![]),
                fail,
            };
            let error = disarm(&mock, "url").await.unwrap_err().to_string();
            assert!(error.contains(if fail { "GitHub unavailable" } else { "not confirmed" }));
        }
    }
}
