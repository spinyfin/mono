use crate::GitHubRelease;

/// Build trigger sources the release tool accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Schedule,
    Ui,
    Api,
}

/// Converts a Buildkite source into the closed set accepted by a release
/// workflow. Push and pull-request builds are rejected before any release
/// operation can begin.
pub fn assert_allowed_trigger(source: &str) -> crate::Result<Trigger> {
    match source {
        "schedule" => Ok(Trigger::Schedule),
        "ui" => Ok(Trigger::Ui),
        "api" => Ok(Trigger::Api),
        _ => Err(crate::ReleaseError::UnsupportedTrigger {
            trigger_source: source.to_owned(),
        }),
    }
}

/// Inputs needed to decide whether a release run can proceed.
#[derive(Debug, Clone, Copy)]
pub struct SkipInput<'a> {
    pub trigger: Trigger,
    pub head_sha: &'a str,
    pub last_published: Option<&'a GitHubRelease>,
    pub last_published_sha: Option<&'a str>,
    pub change_paths: &'a [String],
    pub changed_paths: &'a [String],
}

/// The outcome of an idempotency/change-detection decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipDecision {
    Proceed,
    Skip(SkipReason),
}

/// The concrete reason a run is a no-op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    AlreadyReleased { tag: String },
    NoRelevantChanges { tag: String },
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyReleased { tag } => write!(
                formatter,
                "HEAD is already {tag} — re-releasing the same commit is a no-op"
            ),
            Self::NoRelevantChanges { tag } => {
                write!(formatter, "no release-affecting changes since {tag}")
            }
        }
    }
}

/// Log line `prepare` prints when it decides the run is a no-op. The
/// boss-release CI already-tagged skip prints the AlreadyReleased form of
/// this line without building the release tool.
pub fn skip_log_line(reason: &SkipReason) -> String {
    format!("release skipped: {reason}")
}

/// Decides whether a release run should stop before allocating a new version.
///
/// Idempotency applies to every accepted trigger. Only scheduled runs use
/// change detection; an explicit UI/API request proceeds unless its commit was
/// already published. An unknown last-tag SHA fails open, matching the current
/// scripts' behaviour rather than silently suppressing a requested release.
pub fn should_skip(input: SkipInput<'_>) -> SkipDecision {
    if let (Some(last_release), Some(last_sha)) = (input.last_published, input.last_published_sha)
        && input.head_sha == last_sha
    {
        return SkipDecision::Skip(SkipReason::AlreadyReleased {
            tag: last_release.tag_name.clone(),
        });
    }

    let (Some(last_release), Some(_)) = (input.last_published, input.last_published_sha) else {
        return SkipDecision::Proceed;
    };
    if input.trigger != Trigger::Schedule {
        return SkipDecision::Proceed;
    }

    let touched_relevant_path = input.changed_paths.iter().any(|changed| {
        input.change_paths.iter().any(|release_path| {
            let release_path = release_path.trim_end_matches('/');
            changed == release_path || changed.starts_with(&format!("{release_path}/"))
        })
    });
    if touched_relevant_path {
        SkipDecision::Proceed
    } else {
        SkipDecision::Skip(SkipReason::NoRelevantChanges {
            tag: last_release.tag_name.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, draft: bool) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.to_owned(),
            draft,
            ..GitHubRelease::default()
        }
    }

    fn input<'a>(
        trigger: Trigger,
        last_published: Option<&'a GitHubRelease>,
        last_published_sha: Option<&'a str>,
        change_paths: &'a [String],
        changed_paths: &'a [String],
    ) -> SkipInput<'a> {
        SkipInput {
            trigger,
            head_sha: "head",
            last_published,
            last_published_sha,
            change_paths,
            changed_paths,
        }
    }

    #[test]
    fn rejects_non_release_trigger_sources() {
        let error = assert_allowed_trigger("push").expect_err("push trigger must fail");

        assert!(error.to_string().contains("expected schedule, ui, or api"), "{error}");
    }

    #[test]
    fn accepts_each_release_trigger_source() {
        assert_eq!(
            assert_allowed_trigger("schedule").expect("schedule is allowed"),
            Trigger::Schedule
        );
        assert_eq!(assert_allowed_trigger("ui").expect("ui is allowed"), Trigger::Ui);
        assert_eq!(assert_allowed_trigger("api").expect("api is allowed"), Trigger::Api);
    }

    #[test]
    fn does_not_rerelease_the_head_commit_for_manual_triggers() {
        let release = release("v1.2.3", false);
        let release_paths = vec!["tools/release/".to_owned(), ".buildkite/release.yml".to_owned()];
        let decision = should_skip(input(Trigger::Ui, Some(&release), Some("head"), &release_paths, &[]));

        assert_eq!(
            decision,
            SkipDecision::Skip(SkipReason::AlreadyReleased {
                tag: "v1.2.3".to_owned()
            })
        );
    }

    #[test]
    fn scheduled_run_skips_when_no_configured_path_changed() {
        let release = release("v1.2.3", false);
        let release_paths = vec!["tools/release/".to_owned(), ".buildkite/release.yml".to_owned()];
        let changed = vec!["docs/readme.md".to_owned()];
        let decision = should_skip(input(
            Trigger::Schedule,
            Some(&release),
            Some("previous"),
            &release_paths,
            &changed,
        ));

        assert_eq!(
            decision,
            SkipDecision::Skip(SkipReason::NoRelevantChanges {
                tag: "v1.2.3".to_owned()
            })
        );
    }

    #[test]
    fn scheduled_run_proceeds_when_a_configured_path_changed() {
        let release = release("v1.2.3", false);
        let release_paths = vec!["tools/release/".to_owned(), ".buildkite/release.yml".to_owned()];
        let changed = vec!["tools/release/src/lib.rs".to_owned()];

        assert_eq!(
            should_skip(input(
                Trigger::Schedule,
                Some(&release),
                Some("previous"),
                &release_paths,
                &changed,
            )),
            SkipDecision::Proceed
        );
    }

    #[test]
    fn scheduled_run_does_not_match_a_sibling_path() {
        let release = release("v1.2.3", false);
        let release_paths = vec!["tools/release".to_owned()];
        let changed = vec!["tools/release-notes/x.md".to_owned()];

        assert_eq!(
            should_skip(input(
                Trigger::Schedule,
                Some(&release),
                Some("previous"),
                &release_paths,
                &changed,
            )),
            SkipDecision::Skip(SkipReason::NoRelevantChanges {
                tag: "v1.2.3".to_owned()
            })
        );
    }

    #[test]
    fn manual_trigger_proceeds_for_a_new_commit_without_matching_paths() {
        let release = release("v1.2.3", false);
        let release_paths = vec!["tools/release/".to_owned(), ".buildkite/release.yml".to_owned()];

        assert_eq!(
            should_skip(input(
                Trigger::Api,
                Some(&release),
                Some("previous"),
                &release_paths,
                &[],
            )),
            SkipDecision::Proceed
        );
    }

    #[test]
    fn skip_reasons_render_as_operator_facing_sentences() {
        assert_eq!(
            SkipReason::AlreadyReleased {
                tag: "demo-v1.0.0".to_owned()
            }
            .to_string(),
            "HEAD is already demo-v1.0.0 — re-releasing the same commit is a no-op"
        );
        assert_eq!(
            SkipReason::NoRelevantChanges {
                tag: "demo-v1.0.0".to_owned()
            }
            .to_string(),
            "no release-affecting changes since demo-v1.0.0"
        );
        assert_eq!(
            skip_log_line(&SkipReason::AlreadyReleased {
                tag: "boss-v1.0.1102".to_owned()
            }),
            "release skipped: HEAD is already boss-v1.0.1102 — re-releasing the same commit is a no-op"
        );
    }
}
