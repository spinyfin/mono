//! On-demand comment reads through the shared GitHub runner. A GitHub User
//! account can also be used by an agent, so it is never proof of a human.

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use crate::{InstructionAuthor, InstructionRef, InstructionSnapshot};

pub async fn fetch(reference: &InstructionRef) -> Result<Option<InstructionSnapshot>> {
    let InstructionRef::PullRequestConversationComment {
        repository, comment_id, ..
    } = reference
    else {
        bail!("expected a pull request comment reference");
    };
    ensure!(valid_repository(repository), "invalid GitHub repository");
    let path = format!("repos/{repository}/issues/comments/{comment_id}");
    let output = boss_github::gh_runner::gh_output(&["api", &path]).await?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        if error.contains("(HTTP 404)") {
            return Ok(None);
        }
        bail!("reading instruction comment: {error}");
    }
    parse(reference, &serde_json::from_slice(&output.stdout)?)
}

fn valid_repository(repository: &str) -> bool {
    let parts: Vec<_> = repository.split('/').collect();
    parts.len() == 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && *part != "."
                && *part != ".."
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
}

/// The provider's issue URL binds the comment to the PR; caller claims do not.
pub fn parse(reference: &InstructionRef, json: &Value) -> Result<Option<InstructionSnapshot>> {
    let InstructionRef::PullRequestConversationComment {
        repository,
        pr_number,
        comment_id,
    } = reference
    else {
        bail!("expected a pull request comment reference");
    };
    ensure!(
        json["id"].as_u64() == Some(*comment_id),
        "GitHub returned a different comment"
    );
    let issue_url = format!("https://api.github.com/repos/{repository}/issues/{pr_number}");
    // Preserve an observed comment even when it is on a different PR, but
    // leave its design unset so the resolver returns AnotherDesign.
    let belongs_to_pr = json["issue_url"].as_str() == Some(&issue_url);
    let login = json["user"]["login"].as_str();
    let author = if json["user"]["type"].as_str() == Some("Bot") || login.is_some_and(|s| s.ends_with("[bot]")) {
        InstructionAuthor::Bot
    } else {
        InstructionAuthor::Unverifiable
    };
    let mut snapshot = InstructionSnapshot::builder()
        .reference(reference.clone())
        .text(json["body"].as_str().context("GitHub comment has no body")?)
        .written_at(
            chrono::DateTime::parse_from_rfc3339(
                json["created_at"]
                    .as_str()
                    .context("GitHub comment has no creation time")?,
            )?
            .timestamp(),
        )
        .author(author)
        .maybe_identity(login.map(str::to_owned))
        .maybe_source_version(json["updated_at"].as_str().map(str::to_owned))
        .build();
    if belongs_to_pr {
        // Internal marker consumed by the DB adapter, never a design id.
        snapshot.context = issue_url;
    }
    Ok(Some(snapshot))
}

/// Retain a legacy link as a reference only; it carries no author evidence.
pub fn reference_from_created_via(via: &str) -> Option<InstructionRef> {
    let (pr, comment) = via.strip_prefix("pr-comment:")?.rsplit_once(':')?;
    let (repository, number) = pr.rsplit_once('#')?;
    valid_repository(repository).then_some(InstructionRef::PullRequestConversationComment {
        repository: repository.to_owned(),
        pr_number: number.parse().ok()?,
        comment_id: comment.parse().ok()?,
    })
}
