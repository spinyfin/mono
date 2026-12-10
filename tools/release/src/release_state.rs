use std::time::Duration;

use git_utils::gh_cli::{GhFailure, classify_failure};
use serde::Deserialize;

use crate::version::{highest_matching_tag, matching_tag_counter};
use crate::{Command, CommandRunner, ReleaseConfig, ReleaseError, Result, retry_command};

const RELEASE_LIST_ATTEMPTS: usize = 3;
const REMOTE_TAG_ATTEMPTS: usize = 3;
const API_TIMEOUT: Duration = Duration::from_secs(60);
const TAG_LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);

/// The release fields needed by resolution, skip decisions and draft recovery.
/// GitHub's API supplies more fields, which Serde intentionally ignores.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    pub draft: bool,
    /// GitHub's id for the release. Edits and deletions address a draft by id
    /// because a draft's tag name is not guaranteed to be unique.
    #[serde(default)]
    pub id: u64,
    /// The release notes. On a draft they also carry the claim of the run that
    /// last worked on it.
    #[serde(default)]
    pub body: Option<String>,
}

/// Most-recent published and draft releases, held separately so a draft never
/// narrows the next published changelog or change-detection range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastReleases {
    pub published: Option<GitHubRelease>,
    pub draft: Option<GitHubRelease>,
}

/// A release API snapshot together with its independently enumerated remote
/// tags. The constructor verifies that the snapshot cannot under-report a
/// newer matching tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseState {
    pub releases: Vec<GitHubRelease>,
    pub last: LastReleases,
    pub remote_tags: Vec<String>,
}

/// Reads the GitHub REST releases list and remote tag list through the injected
/// runner. The REST list intentionally avoids `gh release list`, whose
/// GraphQL transport shares a rate-limit budget with unrelated status polling.
pub fn query_release_state(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    manifest_contents: Option<&str>,
) -> Result<ReleaseState> {
    let releases = list_releases(runner, &config.repo)?;
    let remote_tags = list_remote_tags(runner, &config.tag_prefix)?;
    verify_remote_tags(runner, config, manifest_contents, &releases, &remote_tags)?;
    let last = resolve_last_release(&releases, config, manifest_contents)?;

    Ok(ReleaseState {
        releases,
        last,
        remote_tags,
    })
}

/// Splits releases into the highest matching published and draft values.
/// Tags outside the configured version family are ignored, and API list order
/// is never used as a proxy for version order.
pub fn resolve_last_release(
    releases: &[GitHubRelease],
    config: &ReleaseConfig,
    manifest_contents: Option<&str>,
) -> Result<LastReleases> {
    let mut published = None;
    let mut draft = None;
    for release in releases {
        let Some(counter) = matching_tag_counter(
            &config.version,
            &config.tag_prefix,
            manifest_contents,
            &release.tag_name,
        )?
        else {
            continue;
        };
        let selected = if release.draft { &mut draft } else { &mut published };
        if selected.as_ref().is_none_or(|(highest, _)| counter > *highest) {
            *selected = Some((counter, release.clone()));
        }
    }
    Ok(LastReleases {
        published: published.map(|(_, release)| release),
        draft: draft.map(|(_, release)| release),
    })
}

/// Every unpublished draft in the configured version family, paired with its
/// counter and ordered from the highest counter down.
pub(crate) fn family_drafts(
    releases: &[GitHubRelease],
    config: &ReleaseConfig,
    manifest_contents: Option<&str>,
) -> Result<Vec<(u64, GitHubRelease)>> {
    let mut drafts = Vec::new();
    for release in releases.iter().filter(|release| release.draft) {
        if let Some(counter) = matching_tag_counter(
            &config.version,
            &config.tag_prefix,
            manifest_contents,
            &release.tag_name,
        )? {
            drafts.push((counter, release.clone()));
        }
    }
    drafts.sort_by_key(|(counter, _)| std::cmp::Reverse(*counter));
    Ok(drafts)
}

fn list_releases(runner: &impl CommandRunner, repo: &str) -> Result<Vec<GitHubRelease>> {
    let command = Command::new(
        "gh",
        [
            "api".to_owned(),
            format!("repos/{repo}/releases"),
            "--paginate".to_owned(),
            "-X".to_owned(),
            "GET".to_owned(),
            "-F".to_owned(),
            "per_page=100".to_owned(),
        ],
    );
    let mut last_error = String::new();
    for attempt in 1..=RELEASE_LIST_ATTEMPTS {
        match runner.run_with_timeout(&command, API_TIMEOUT) {
            Ok(output) if output.success => return Ok(serde_json::from_str(&output.stdout)?),
            Ok(output) => last_error = output.stderr,
            Err(error) => last_error = error.to_string(),
        }
        if attempt < RELEASE_LIST_ATTEMPTS {
            let delay = Duration::from_secs((attempt * 5) as u64);
            eprintln!(
                "release list attempt {attempt}/{RELEASE_LIST_ATTEMPTS} failed: {last_error}; retrying in {} seconds",
                delay.as_secs()
            );
            runner.sleep(delay);
        }
    }
    Err(ReleaseError::ReleaseListUnavailable {
        attempts: RELEASE_LIST_ATTEMPTS,
        last_error,
    })
}

fn list_remote_tags(runner: &impl CommandRunner, tag_prefix: &str) -> Result<Vec<String>> {
    let command = Command::new(
        "git",
        [
            "ls-remote".to_owned(),
            "--tags".to_owned(),
            "origin".to_owned(),
            format!("refs/tags/{tag_prefix}*"),
        ],
    );
    let output = retry_command(
        runner,
        "git ls-remote",
        &command,
        API_TIMEOUT,
        REMOTE_TAG_ATTEMPTS,
        Duration::from_secs(5),
    )
    .map_err(ReleaseError::RemoteTagsUnavailable)?;
    Ok(parse_remote_tags(&output.stdout))
}

fn verify_remote_tags(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    manifest_contents: Option<&str>,
    releases: &[GitHubRelease],
    remote_tags: &[String],
) -> Result<()> {
    let release_tags = releases
        .iter()
        .map(|release| release.tag_name.clone())
        .collect::<Vec<_>>();
    let highest_api = highest_matching_tag(&config.version, &config.tag_prefix, manifest_contents, &release_tags)?;
    let highest_remote = highest_matching_tag(&config.version, &config.tag_prefix, manifest_contents, remote_tags)?;

    let Some((remote_counter, remote_tag)) = highest_remote else {
        return Ok(());
    };
    if highest_api
        .as_ref()
        .is_some_and(|(api_counter, _)| *api_counter >= remote_counter)
    {
        return Ok(());
    }

    let command = Command::new(
        "gh",
        [
            "api".to_owned(),
            format!("repos/{}/releases/tags/{remote_tag}", config.repo),
        ],
    );
    let mut last_detail = String::new();
    for attempt in 1..=REMOTE_TAG_ATTEMPTS {
        match runner.run_with_timeout(&command, TAG_LOOKUP_TIMEOUT) {
            Ok(output) if output.success => {
                return Err(ReleaseError::ReleaseListUnderreported {
                    api_tag: highest_api.map(|(_, tag)| tag),
                    remote_tag,
                });
            }
            Ok(output) => {
                // Only a confirmed HTTP 404 means the tag has no release.
                // Connection resets, EOF, 429s and other 5xx responses are retried.
                if classify_failure(&output.stderr) == GhFailure::NotFound {
                    return Err(ReleaseError::LeakedRemoteTag { tag: remote_tag });
                }
                last_detail = output.stderr;
            }
            Err(error) => last_detail = error.to_string(),
        }
        if attempt < REMOTE_TAG_ATTEMPTS {
            runner.sleep(Duration::from_secs((attempt * 5) as u64));
        }
    }
    Err(ReleaseError::ReleaseTagLookupUnavailable {
        tag: remote_tag,
        detail: format!("failed after {REMOTE_TAG_ATTEMPTS} attempts: {last_detail}"),
    })
}

fn parse_remote_tags(stdout: &str) -> Vec<String> {
    let mut tags = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().last())
        .filter_map(|reference| reference.strip_prefix("refs/tags/"))
        .map(|tag| tag.strip_suffix("^{}").unwrap_or(tag).to_owned())
        .collect::<Vec<_>>();
    tags.sort();
    tags.dedup();
    tags
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::time::Duration;

    use super::*;
    use crate::{CommandOutput, RunnerError};

    const CONFIG: &str = include_str!("testdata/alpha-release.toml");
    const MANIFEST: &str = include_str!("testdata/alpha-package.toml");
    const RELEASES: &str = include_str!("testdata/releases.json");
    const REMOTE_TAGS: &str = include_str!("testdata/remote-tags.txt");

    struct FixtureRunner {
        responses: RefCell<VecDeque<std::result::Result<CommandOutput, RunnerError>>>,
        calls: RefCell<Vec<Command>>,
        sleeps: RefCell<Vec<Duration>>,
    }

    impl FixtureRunner {
        fn new(responses: impl IntoIterator<Item = std::result::Result<CommandOutput, RunnerError>>) -> Self {
            Self {
                responses: RefCell::new(responses.into_iter().collect()),
                calls: RefCell::new(Vec::new()),
                sleeps: RefCell::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for FixtureRunner {
        fn run(&self, command: &Command) -> std::result::Result<CommandOutput, RunnerError> {
            self.calls.borrow_mut().push(command.clone());
            self.responses
                .borrow_mut()
                .pop_front()
                .expect("fixture response for command")
        }

        fn sleep(&self, duration: Duration) {
            self.sleeps.borrow_mut().push(duration);
        }
    }

    fn success(stdout: &str) -> std::result::Result<CommandOutput, RunnerError> {
        Ok(CommandOutput {
            success: true,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    fn release(tag: &str, draft: bool) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.to_owned(),
            draft,
            ..GitHubRelease::default()
        }
    }

    #[test]
    fn lists_every_family_draft_from_the_highest_counter_down() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let releases = vec![
            release("demo-v0.4.1-alpha.7", true),
            release("demo-v0.4.1-alpha.12", false),
            release("demo-v0.3.9-alpha.99", true),
            release("demo-v0.4.1-alpha.11", true),
            release("other-v0.4.1-alpha.20", true),
        ];

        let drafts = family_drafts(&releases, &config, Some(MANIFEST)).expect("list drafts");

        assert_eq!(
            drafts
                .iter()
                .map(|(counter, release)| (*counter, release.tag_name.as_str()))
                .collect::<Vec<_>>(),
            vec![(11, "demo-v0.4.1-alpha.11"), (7, "demo-v0.4.1-alpha.7")]
        );
    }

    #[test]
    fn reads_the_id_and_notes_a_draft_is_edited_by() {
        let releases: Vec<GitHubRelease> = serde_json::from_str(
            r#"[{"id":42,"tag_name":"demo-v0.4.1-alpha.9","draft":true,"body":"notes"},{"tag_name":"demo-v0.4.1-alpha.8","draft":false,"body":null}]"#,
        )
        .expect("parse releases");

        assert_eq!(releases[0].id, 42);
        assert_eq!(releases[0].body.as_deref(), Some("notes"));
        assert_eq!(releases[1].id, 0);
        assert_eq!(releases[1].body, None);
    }

    #[test]
    fn splits_published_and_draft_releases_from_captured_json() {
        let releases: Vec<GitHubRelease> = serde_json::from_str(RELEASES).expect("parse captured JSON");
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let last = resolve_last_release(&releases, &config, Some(MANIFEST)).expect("resolve last releases");

        assert_eq!(last.published.expect("published").tag_name, "demo-v0.4.1-alpha.8");
        assert_eq!(last.draft.expect("draft").tag_name, "demo-v0.4.1-alpha.9");
    }

    #[test]
    fn selects_the_highest_release_in_the_configured_version_family() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let releases = vec![
            release("demo-v0.3.9-alpha.99", false),
            release("demo-v0.4.1-alpha.8", false),
            release("demo-v0.4.1-alpha.10", false),
            release("demo-v0.4.1-alpha.bad", true),
            release("demo-v0.4.1-alpha.9", true),
        ];

        let last = resolve_last_release(&releases, &config, Some(MANIFEST)).expect("resolve last releases");

        assert_eq!(last.published.expect("published").tag_name, "demo-v0.4.1-alpha.10");
        assert_eq!(last.draft.expect("draft").tag_name, "demo-v0.4.1-alpha.9");
    }

    #[test]
    fn queries_rest_releases_and_remote_tags_through_the_runner() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let runner = FixtureRunner::new([success(RELEASES), success(REMOTE_TAGS)]);

        let state = query_release_state(&runner, &config, Some(MANIFEST)).expect("query release state");

        assert_eq!(state.remote_tags, vec!["demo-v0.4.1-alpha.8", "demo-v0.4.1-alpha.9"]);
        assert_eq!(state.last.published.expect("published").tag_name, "demo-v0.4.1-alpha.8");
        assert_eq!(state.last.draft.expect("draft").tag_name, "demo-v0.4.1-alpha.9");
        assert_eq!(
            runner.calls.into_inner(),
            vec![
                Command::new(
                    "gh",
                    [
                        "api",
                        "repos/example/project/releases",
                        "--paginate",
                        "-X",
                        "GET",
                        "-F",
                        "per_page=100",
                    ],
                ),
                Command::new("git", ["ls-remote", "--tags", "origin", "refs/tags/demo-v*"]),
            ]
        );
    }

    #[test]
    fn fails_closed_when_remote_tags_exceed_the_api_snapshot() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let remote_tags = "abc\trefs/tags/demo-v0.4.1-alpha.10\n";
        let runner = FixtureRunner::new([
            success(RELEASES),
            success(remote_tags),
            success(r#"{"tag_name":"demo-v0.4.1-alpha.10"}"#),
        ]);

        let error = query_release_state(&runner, &config, Some(MANIFEST)).expect_err("incomplete API list must fail");

        assert!(
            matches!(error, ReleaseError::ReleaseListUnderreported { .. }),
            "{error}"
        );
    }

    #[test]
    fn reports_a_leaked_remote_tag_when_lookup_returns_not_found() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let remote_tags = "abc\trefs/tags/demo-v0.4.1-alpha.10\n";
        let runner = FixtureRunner::new([
            success(RELEASES),
            success(remote_tags),
            Ok(CommandOutput {
                success: false,
                stdout: String::new(),
                stderr: "not found".to_owned(),
            }),
        ]);

        let error = query_release_state(&runner, &config, Some(MANIFEST)).expect_err("leaked tag must fail");

        assert!(matches!(error, ReleaseError::LeakedRemoteTag { .. }), "{error}");
    }

    #[test]
    fn reports_an_unavailable_tag_lookup() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let remote_tags = "abc\trefs/tags/demo-v0.4.1-alpha.10\n";
        let runner = FixtureRunner::new([
            success(RELEASES),
            success(remote_tags),
            Err(RunnerError::new("network unavailable")),
            Err(RunnerError::new("network unavailable")),
            Err(RunnerError::new("network unavailable")),
        ]);

        let error = query_release_state(&runner, &config, Some(MANIFEST)).expect_err("unknown tag state must fail");

        assert!(
            matches!(error, ReleaseError::ReleaseTagLookupUnavailable { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("3 attempts"), "{error}");
    }

    #[test]
    fn reports_an_unavailable_remote_tag_list() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let runner = FixtureRunner::new([
            success(RELEASES),
            Err(RunnerError::new("network unavailable")),
            Err(RunnerError::new("network unavailable")),
            Err(RunnerError::new("network unavailable")),
        ]);

        let error = query_release_state(&runner, &config, Some(MANIFEST)).expect_err("remote tags must be available");

        assert!(matches!(error, ReleaseError::RemoteTagsUnavailable(_)), "{error}");
        assert!(error.to_string().contains("3 attempts"), "{error}");
    }

    #[test]
    fn retries_a_failed_release_list_before_accepting_a_snapshot() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let runner = FixtureRunner::new([
            Ok(CommandOutput {
                success: false,
                stdout: String::new(),
                stderr: "temporary API failure".to_owned(),
            }),
            success(RELEASES),
            success(REMOTE_TAGS),
        ]);

        query_release_state(&runner, &config, Some(MANIFEST)).expect("retry should succeed");

        assert_eq!(runner.calls.borrow().len(), 3);
        assert_eq!(*runner.sleeps.borrow(), vec![Duration::from_secs(5)]);
    }

    #[test]
    fn reports_the_last_error_after_all_release_list_attempts_fail() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let runner = FixtureRunner::new([
            Err(RunnerError::new("first")),
            Err(RunnerError::new("second")),
            Err(RunnerError::new("third")),
        ]);

        let error = query_release_state(&runner, &config, Some(MANIFEST)).expect_err("all attempts must fail");

        assert!(
            matches!(error, ReleaseError::ReleaseListUnavailable { attempts: 3, ref last_error } if last_error == "third"),
            "{error}"
        );
        assert_eq!(
            *runner.sleeps.borrow(),
            vec![Duration::from_secs(5), Duration::from_secs(10)]
        );
    }

    fn leaked_tag_runner(
        responses: impl IntoIterator<Item = std::result::Result<CommandOutput, RunnerError>>,
    ) -> FixtureRunner {
        let config_releases = success(RELEASES);
        let remote_tags = success("abc\trefs/tags/demo-v0.4.1-alpha.10\n");
        let mut all = vec![config_releases, remote_tags];
        all.extend(responses);
        FixtureRunner::new(all)
    }

    fn failed_lookup(stderr: &str) -> std::result::Result<CommandOutput, RunnerError> {
        Ok(CommandOutput {
            success: false,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        })
    }

    #[test]
    fn retries_connection_reset_eof_rate_limit_and_other_5xx_tag_lookups() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let runner = leaked_tag_runner([
            failed_lookup("connection reset by peer"),
            failed_lookup("EOF"),
            failed_lookup("HTTP 429: Too Many Requests"),
        ]);

        let error = query_release_state(&runner, &config, Some(MANIFEST)).expect_err("exhausted transients");
        assert!(
            matches!(error, ReleaseError::ReleaseTagLookupUnavailable { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("3 attempts"), "{error}");
    }

    #[test]
    fn retries_a_non_enumerated_5xx_then_reports_a_confirmed_missing_release() {
        let config = ReleaseConfig::parse(CONFIG).expect("parse config");
        let runner = leaked_tag_runner([
            failed_lookup("HTTP 599: unknown"),
            failed_lookup("gh: Not Found (HTTP 404)"),
        ]);

        let error = query_release_state(&runner, &config, Some(MANIFEST)).expect_err("404 is a leaked tag");
        assert!(matches!(error, ReleaseError::LeakedRemoteTag { .. }), "{error}");
        assert_eq!(runner.calls.borrow().len(), 4);
    }
}
