//! Resolve the repository a research subagent names to a Cube `repo_id`.

use std::sync::Arc;

use boss_execution_contracts::{CubeClient, CubeRepoSummary};

/// Match a repository selector (`<repo_id>`, `<owner>/<name>`, or git remote
/// URL) against `cube repo list` summaries.
fn match_registered_repo<'a>(repos: &'a [CubeRepoSummary], selector: &str) -> Option<&'a CubeRepoSummary> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = repos.iter().find(|repo| repo.repo_id == trimmed) {
        return Some(exact);
    }
    if git_utils::repo_slug::is_owner_name_slug(trimmed) {
        return repos
            .iter()
            .find(|repo| git_utils::repo_slug::origin_path_matches_slug(&repo.origin, trimmed));
    }
    repos
        .iter()
        .find(|repo| git_utils::repo_slug::origin_urls_equivalent(&repo.origin, trimmed))
}

/// Resolve `selector` to an already-registered Cube `repo_id`. An unknown
/// selector is refused: registering a repository clones it and runs its setup
/// steps, so it must be a separate action the user takes.
pub(crate) async fn resolve_repo_id(cube: &Arc<dyn CubeClient>, selector: &str) -> anyhow::Result<String> {
    let repos = cube.list_repos().await?;
    match match_registered_repo(&repos, selector) {
        Some(found) => Ok(found.repo_id.clone()),
        None => anyhow::bail!(
            "repository `{}` is not registered with Cube; research leases only use registered repositories, \
             so ask the user to register it first",
            selector.trim()
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn repo(repo_id: &str, origin: &str) -> CubeRepoSummary {
        CubeRepoSummary {
            repo_id: repo_id.to_owned(),
            origin: origin.to_owned(),
            main_branch: "main".to_owned(),
            workspace_root: PathBuf::from("/tmp/cube-ws"),
            workspace_prefix: format!("{repo_id}-agent-"),
            source: None,
        }
    }

    #[test]
    fn selectors_match_registered_repos_by_id_slug_and_origin_url() {
        let repos = vec![
            repo("bduff", "git@github.com:ls/bduff.git"),
            repo("mono", "git@github.com:spinyfin/mono.git"),
        ];
        for selector in ["mono", "spinyfin/mono", "https://github.com/spinyfin/mono.git"] {
            assert_eq!(
                match_registered_repo(&repos, selector).map(|r| r.repo_id.as_str()),
                Some("mono"),
                "{selector}"
            );
        }
        assert!(match_registered_repo(&repos, "spinyfin/other").is_none());
        assert!(match_registered_repo(&repos, "   ").is_none());
    }
}
