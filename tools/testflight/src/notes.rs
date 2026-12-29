use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use git_changelog::{ChangelogRenderer, ExtractionConfig, PlainTextRenderer, extract_changelog};
use git_utils::repo_slug::parse_github_slug;

use crate::runner::{Command, CommandRunner};

/// Apple documents a 4,000-character limit for App Store version localizations,
/// not for beta build localizations. Keep a lower, explicit safety margin until
/// beta-build documentation confirms its limit.
pub(crate) const WHATS_NEW_LIMIT: usize = 3_500;
const TRUNCATION_SUFFIX: &str = "\n…";

/// Arguments for [`generate_notes`].
pub struct NotesRequest<'a> {
    pub git_dir: &'a Path,
    pub from: &'a str,
    pub to: &'a str,
    pub paths: &'a [String],
    pub github_repo: Option<&'a str>,
    pub empty_text: &'a str,
}

/// Print bounded plain-text release notes for a commit range.
///
/// Fetches full history first if the checkout is shallow, then uses the
/// changelog library. Product-specific "nothing changed" copy is `empty_text`.
pub fn generate_notes<R: CommandRunner>(runner: &R, request: NotesRequest<'_>) -> Result<String> {
    let repo_path = request
        .git_dir
        .canonicalize()
        .with_context(|| format!("invalid git directory {}", request.git_dir.display()))?;
    ensure_full_history(runner, &repo_path)?;
    let repo_slug = match request.github_repo {
        Some(slug) => slug.to_owned(),
        None => repo_slug_from_origin(runner, &repo_path)?,
    };
    let range = extract_changelog(&ExtractionConfig {
        repo_path,
        from_tag: request.from.to_owned(),
        to_tag: request.to.to_owned(),
        path_globs: request.paths.to_vec(),
        repo_slug,
        enrich: false,
    })?;
    let notes = if range.entries.is_empty() {
        request.empty_text.to_owned()
    } else {
        PlainTextRenderer.render(&range).trim().to_owned()
    };
    Ok(truncate_whats_new(&notes))
}

pub(crate) fn truncate_whats_new(notes: &str) -> String {
    if notes.chars().count() <= WHATS_NEW_LIMIT {
        return notes.to_string();
    }
    let kept_chars = WHATS_NEW_LIMIT - TRUNCATION_SUFFIX.chars().count();
    let prefix: String = notes.chars().take(kept_chars).collect();
    format!("{prefix}{TRUNCATION_SUFFIX}")
}

fn ensure_full_history<R: CommandRunner>(runner: &R, repo_path: &Path) -> Result<()> {
    release_process::history::ensure_full_history(runner, Some(repo_path))
}

fn repo_slug_from_origin<R: CommandRunner>(runner: &R, repo_path: &Path) -> Result<String> {
    let url = git(
        runner,
        repo_path,
        ["remote", "get-url", "origin"],
        Duration::from_secs(30),
    )?;
    let url = url.trim();
    parse_github_slug(url)
        .ok_or_else(|| anyhow::anyhow!("could not parse a GitHub owner/repo slug from remote URL: {url}"))
}

fn git<R: CommandRunner>(
    runner: &R,
    repo_path: &Path,
    args: impl IntoIterator<Item = &'static str>,
    timeout: Duration,
) -> Result<String> {
    let mut argv = vec!["-C".to_owned(), repo_path.display().to_string()];
    argv.extend(args.into_iter().map(str::to_owned));
    let command = Command {
        program: "git".to_owned(),
        args: argv,
    };
    let output = runner
        .run_with_timeout(&command, timeout)
        .with_context(|| format!("failed to run {}", command.line()))?;
    if !output.success {
        let stderr = output.stderr.trim();
        if stderr.is_empty() {
            bail!("command failed: `{}`", command.line());
        }
        bail!("command failed: `{}`: {stderr}", command.line());
    }
    Ok(output.stdout)
}

/// Used only by tests that want to exercise unshallowing without git log.
#[cfg(test)]
pub(crate) fn ensure_full_history_for_test<R: CommandRunner>(runner: &R, repo_path: &Path) -> Result<()> {
    ensure_full_history(runner, repo_path)
}

#[cfg(test)]
pub(crate) fn repo_slug_from_origin_for_test<R: CommandRunner>(runner: &R, repo_path: &Path) -> Result<String> {
    repo_slug_from_origin(runner, repo_path)
}
