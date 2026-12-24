//! Read a PR's head and its base age from GitHub.

use anyhow::{Context, Result};
use async_trait::async_trait;
use boss_gh_telemetry::{callers, scope};

use crate::{BaseAge, BaseAgeLookup, PrHead};

/// `merge_base_commit` is the base-branch commit the head is built on.
const BASE_AGE_JQ: &str = "[.merge_base_commit.sha, \
    (.merge_base_commit.commit.committer.date | fromdateiso8601 | tostring), \
    (.behind_by | tostring)] | @tsv";

pub struct GitHubBaseAgeLookup;

#[async_trait]
impl BaseAgeLookup for GitHubBaseAgeLookup {
    async fn head(&self, pr_url: &str) -> Result<PrHead> {
        let view = scope(
            callers::MERGE_WHEN_READY,
            boss_github::pr_files::fetch_pr_view_json(pr_url, "headRefOid,baseRefName"),
        )
        .await?;
        parse_head(&view).with_context(|| format!("unexpected PR view: {view}"))
    }

    async fn base_age(&self, pr_url: &str, base_branch: &str, head_sha: &str) -> Result<BaseAge> {
        let slug =
            boss_github::pr_url::repo_from_pr_url(pr_url).with_context(|| format!("not a GitHub PR URL: {pr_url}"))?;
        let line = scope(
            callers::MERGE_WHEN_READY,
            boss_github::compare::gh_compare_jq(slug, base_branch, head_sha, BASE_AGE_JQ),
        )
        .await?;
        parse(&line).with_context(|| format!("unexpected compare output: {line:?}"))
    }
}

fn parse_head(view: &serde_json::Value) -> Option<PrHead> {
    let field = |name: &str| view[name].as_str().filter(|value| !value.is_empty()).map(str::to_owned);
    Some(PrHead {
        head_sha: field("headRefOid")?,
        base_branch: field("baseRefName")?,
    })
}

fn parse(line: &str) -> Option<BaseAge> {
    let mut fields = line.split('\t');
    let base_sha = fields.next().filter(|sha| !sha.is_empty())?.to_owned();
    let base_committed_at = fields.next()?.parse().ok()?;
    let behind_by = fields.next()?.parse().ok()?;
    Some(BaseAge {
        base_sha,
        base_committed_at,
        behind_by,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_compare_projection() {
        assert_eq!(
            parse("abc123\t1797000000\t4"),
            Some(BaseAge {
                base_sha: "abc123".into(),
                base_committed_at: 1_797_000_000,
                behind_by: 4,
            })
        );
    }

    #[test]
    fn parses_the_pr_view_head() {
        let view = serde_json::json!({"headRefOid": "abc123", "baseRefName": "main"});
        assert_eq!(
            parse_head(&view),
            Some(PrHead {
                head_sha: "abc123".into(),
                base_branch: "main".into(),
            })
        );
        assert_eq!(parse_head(&serde_json::json!({"headRefOid": "abc123"})), None);
    }

    #[test]
    fn rejects_missing_fields() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("abc123\tnull\t4"), None);
    }
}
