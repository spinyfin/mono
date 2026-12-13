//! Classify merge refusals once, without exposing GitHub command output in cards.

/// User-facing explanation returned when a merge is requested while runtime
/// GitHub API traffic is paused.
pub const GITHUB_PAUSED_MERGE_MESSAGE: &str = "GitHub traffic is paused; resume GitHub traffic before merging.";

/// Whose job it is to act on a [`MergeFailure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeFailureKind {
    /// The PR conflicts. The engine resolves it and merges again; the request
    /// stands and nobody is asked to do anything.
    MergeConflict,
    /// Anything else.
    NotAConflict,
}

macro_rules! merge_failures {
    ($(
        $(#[$doc:meta])*
        $variant:ident $(($carried:ty = $example:expr))? $({ $field:ident: $field_ty:ty = $field_example:expr })?
            => $kind:ident, $classification:literal,
    )+) => {
        /// Why a merge did not happen.
        ///
        /// Declared as a table so that a new refusal cannot be added without
        /// saying whether it is a conflict and giving its stable event-bus
        /// classification: conflicts are routed to the engine's own resolution,
        /// never back to the person.
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum MergeFailure {
            $($(#[$doc])* $variant $(($carried))? $({ $field: $field_ty })?,)+
        }

        impl MergeFailure {
            pub fn kind(&self) -> MergeFailureKind {
                match self {
                    $(Self::$variant { .. } => MergeFailureKind::$kind,)+
                }
            }

            /// Stable snake_case classification published on
            /// [`boss_event_bus::Event::DirectMergeAttemptFailed`].
            pub fn classification(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $classification,)+
                }
            }

            /// One of every refusal, for tests that must cover them all.
            #[cfg(any(test, feature = "test-support"))]
            pub fn one_of_each() -> Vec<Self> {
                vec![$(Self::$variant $(($example))? $({ $field: $field_example })?,)+]
            }
        }
    };
}

/// Whether a refused merge was refused because the PR conflicts.
pub fn is_merge_conflict(err: &anyhow::Error) -> bool {
    err.is::<super::MergeConflictObserved>()
        || err
            .downcast_ref::<MergeFailure>()
            .is_some_and(|failure| failure.kind() == MergeFailureKind::MergeConflict)
}

/// Stable snake_case classification of any direct-merge error returned by
/// [`super::DirectMergeExecutor`], for
/// [`boss_event_bus::Event::DirectMergeAttemptFailed`].
pub fn classify_direct_merge_error(err: &anyhow::Error) -> &'static str {
    if err.is::<super::MergeConflictObserved>() {
        "conflict"
    } else if err.is::<WaitingForChecks>() {
        "waiting_for_checks"
    } else if err.is::<MergeabilityUnsettled>() {
        "mergeability_unsettled"
    } else if err.is::<super::MergeNotAnswered>() {
        "not_answered"
    } else if let Some(failure) = err.downcast_ref::<MergeFailure>() {
        failure.classification()
    } else {
        "other"
    }
}

merge_failures! {
    AlreadyClean => NotAConflict, "already_clean",
    AutoMergeDisabled => NotAConflict, "auto_merge_disabled",
    Pending => NotAConflict, "pending",
    Conflict => MergeConflict, "conflict",
    Closed => NotAConflict, "closed",
    Permission => NotAConflict, "permission",
    HeadChanged => NotAConflict, "head_changed",
    Other => NotAConflict, "other",
    PushRestriction {
        github_output: String = "merge_when_ready: last_trunk_state=boss:secret https://github.com/private".into()
    } => NotAConflict, "push_restriction",
    BranchRules => NotAConflict, "branch_rules",
    BehindBase => NotAConflict, "behind_base",
    MergeMethodNotAllowed => NotAConflict, "merge_method_not_allowed",
    Draft => NotAConflict, "draft",
    ReviewRequired => NotAConflict, "review_required",
    ChangesRequested => NotAConflict, "changes_requested",
    FailedChecks => NotAConflict, "failed_checks",
    ProbeUnavailable => NotAConflict, "probe_unavailable",
    ProbeAccessDenied => NotAConflict, "probe_access_denied",
    IncompletePr => NotAConflict, "incomplete_pr",
    MissingHead => NotAConflict, "missing_head",
    RequiredChecksUnreadable => NotAConflict, "required_checks_unreadable",
    RequiredChecksUnconfirmed => NotAConflict, "required_checks_unconfirmed",
    /// Runtime GitHub API traffic is paused; no `gh` command was executed.
    Paused => NotAConflict, "paused",
    /// `gh` got no answer from GitHub (it did not run, or the request hit the
    /// network, a server error or a rate limit). Carries the diagnostic for logs;
    /// it is never shown on a card.
    NotAnswered(String = "could not reach GitHub".into()) => NotAConflict, "not_answered",
}

fn is_transport_failure(text: &str) -> bool {
    [
        "network connection",
        "connection reset",
        "eof",
        "timeout",
        "tls",
        "permission denied",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

fn is_pending_check_refusal(text: &str) -> bool {
    text.contains("base branch policy prohibits")
        || (text.contains("required status") && (text.contains("expected") || text.contains("pending")))
}

fn is_behind_base(text: &str) -> bool {
    text.contains("not up to date with the base") || text.contains("head branch is not up to date")
}

fn is_merge_method_not_allowed(text: &str) -> bool {
    (text.contains("squash") && text.contains("not allowed"))
        || (text.contains("merge method") && text.contains("not allowed"))
}

fn is_terminal_without_fallback(err: &MergeFailure) -> bool {
    is_terminal_without_fallback_guarded(err, boss_engine_merge_poller::merge_mutation_rate_limit_guard_enabled())
}

/// With `guard` on, GitHub not answering (including a rate limit) is
/// terminal: trying another merge mechanism would only spend more of the
/// same exhausted mutation budget.
fn is_terminal_without_fallback_guarded(err: &MergeFailure, guard: bool) -> bool {
    (guard && matches!(err, MergeFailure::NotAnswered(_)))
        || matches!(
            err,
            MergeFailure::Paused
                | MergeFailure::Conflict
                | MergeFailure::Closed
                | MergeFailure::Permission
                | MergeFailure::HeadChanged
                | MergeFailure::PushRestriction { .. }
                | MergeFailure::BehindBase
                | MergeFailure::MergeMethodNotAllowed
        )
}

impl MergeFailure {
    pub(super) fn classify(output: &str) -> Self {
        let text = output.to_ascii_lowercase();
        if text.contains("is in clean status") {
            Self::AlreadyClean
        } else if text.contains("auto merge is not allowed for this repository")
            || text.contains("is in unstable status")
            || text.contains("has_hooks")
            || text.contains("is in has hooks status")
            || text.contains("protected branch rules not configured")
        {
            Self::AutoMergeDisabled
        } else if text.contains("head commit")
            || text.contains("head sha")
            || text.contains("head branch was modified")
            || text.contains("expected head")
        {
            Self::HeadChanged
        } else if text.contains("conflict")
            || text.contains("cannot be cleanly created")
            || text.contains("is in dirty status")
        {
            Self::Conflict
        } else if is_transport_failure(&text) {
            Self::Other
        } else if text.contains("pull request is closed") || text.contains("is not open") {
            Self::Closed
        } else if text.contains("rate limit") || text.contains("rate_limit") {
            Self::Other
        } else if text.contains("resource not accessible")
            || text.contains("bad credentials")
            || text.contains("http 403")
            || text.contains("http 401")
            || text.contains("does not have the correct permissions")
            || text.contains("does not have permission to")
            || text.contains("must have write access")
        {
            Self::Permission
        } else if is_pending_check_refusal(&text) {
            Self::Pending
        } else if crate::merge_mechanism::is_push_restriction_error(output) {
            Self::PushRestriction {
                github_output: output.to_owned(),
            }
        } else if text.contains("checks") || text.contains("protected branch") || text.contains("required status") {
            Self::Pending
        } else if is_behind_base(&text) {
            Self::BehindBase
        } else if is_merge_method_not_allowed(&text) {
            Self::MergeMethodNotAllowed
        } else {
            Self::Other
        }
    }
}

impl std::fmt::Display for MergeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AlreadyClean | Self::Other | Self::NotAnswered(_) => {
                "This PR could not be merged; check it on GitHub and try again."
            }
            Self::AutoMergeDisabled | Self::Pending => "Merge is waiting for required checks or branch requirements.",
            Self::Conflict => "Resolve the PR conflicts before merging again.",
            Self::Closed => "This PR is closed and cannot be merged.",
            Self::Permission => "GitHub did not allow this PR to merge; check your sign-in and repository permissions.",
            Self::BranchRules | Self::PushRestriction { .. } => {
                "GitHub’s branch rules are blocking this PR; check its merge requirements on GitHub."
            }
            Self::BehindBase => "This PR needs an update from its base branch before merging again.",
            Self::MergeMethodNotAllowed => {
                "This PR cannot be squash merged; enable squash merging in the repository settings and try again."
            }
            Self::Draft => "Mark the PR ready for review before merging.",
            Self::ReviewRequired => "This PR needs an approving review before it can merge.",
            Self::ChangesRequested => "Address the requested review changes before merging again.",
            Self::FailedChecks => "This PR’s required checks failed; fix them before merging again.",
            Self::HeadChanged => "This PR changed since the merge was requested; review it and merge again.",
            Self::ProbeUnavailable => {
                "Could not read the PR from GitHub; check your connection and sign-in, then try again."
            }
            Self::ProbeAccessDenied => {
                "Could not read the PR from GitHub; check your connection and repository access, then try again."
            }
            Self::IncompletePr => "GitHub returned incomplete PR information; try again shortly.",
            Self::MissingHead => "GitHub has not reported the PR head yet; try again shortly.",
            Self::RequiredChecksUnreadable => "Required checks could not be read; try merging again shortly.",
            Self::RequiredChecksUnconfirmed => {
                "Required checks could not be confirmed; check the PR on GitHub and try again."
            }
            Self::Paused => GITHUB_PAUSED_MERGE_MESSAGE,
        })
    }
}
impl std::error::Error for MergeFailure {}

#[cfg(test)]
#[test]
fn every_merge_failure_has_plain_language_display() {
    for failure in MergeFailure::one_of_each() {
        let message = failure.to_string();
        for token in [
            "merge_when_ready:",
            "last_trunk_state=",
            "boss:",
            "https://",
            "github_output",
            "head_sha",
        ] {
            assert!(!message.contains(token), "{failure:?}: {message}");
        }
        assert_eq!(message.matches('.').count(), 1, "{message}");
        assert!(message.len() < 150, "{message}");
        // A refusal that tells the person about a conflict is a conflict, and
        // the engine has to own it.
        assert_eq!(
            message.to_lowercase().contains("conflict"),
            failure.kind() == MergeFailureKind::MergeConflict,
            "{failure:?}: {message}"
        );
    }
}

/// The command could not queue the merge; the caller must durably hold it.
#[derive(Debug)]
pub struct WaitingForChecks {
    /// Exact head approved by this request.
    pub head_sha: String,
}
impl std::fmt::Display for WaitingForChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Will merge when checks pass")
    }
}
impl std::error::Error for WaitingForChecks {}

/// GitHub refused a merge with an unclassified error and a fresh probe still
/// reads `mergeable == UNKNOWN`. The caller holds the request standing while
/// GitHub finishes computing mergeability so a subsequent `CONFLICTING` probe
/// can hand off to conflict resolution without losing the request.
#[derive(Debug)]
pub struct MergeabilityUnsettled {
    /// Exact head approved by this request.
    pub head_sha: String,
}
impl std::fmt::Display for MergeabilityUnsettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waiting for GitHub to finish checking mergeability")
    }
}
impl std::error::Error for MergeabilityUnsettled {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MergeMode {
    Direct,
    Auto,
}

/// Try the alternate mechanism, with one final direct attempt if CI finishes. GitHub can change state between calls;
/// a refused queue followed by pending checks becomes a durable local wait.
pub(super) async fn attempt_merge<F, Fut>(ready: bool, mut run: F) -> Result<bool, MergeFailure>
where
    F: FnMut(MergeMode) -> Fut,
    Fut: std::future::Future<Output = Result<(), MergeFailure>>,
{
    let first = if ready { MergeMode::Direct } else { MergeMode::Auto };
    match run(first).await {
        Ok(()) => Ok(true),
        Err(err) if first == MergeMode::Auto && !is_terminal_without_fallback(&err) => {
            match run(MergeMode::Direct).await {
                Ok(()) => Ok(true),
                Err(MergeFailure::Pending) => Ok(false),
                Err(err) => Err(err),
            }
        }
        Err(MergeFailure::Pending) if first == MergeMode::Direct => match run(MergeMode::Auto).await {
            Ok(()) => Ok(true),
            Err(MergeFailure::AutoMergeDisabled | MergeFailure::Pending) => Ok(false),
            Err(err) if !is_terminal_without_fallback(&err) => match run(MergeMode::Direct).await {
                Ok(()) => Ok(true),
                Err(MergeFailure::Pending) => Ok(false),
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        },
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn github_refusals_choose_the_other_mechanism() {
        for (ready, text, modes) in [
            (
                false,
                "GraphQL: Pull request Pull request is in clean status (enablePullRequestAutoMerge)",
                [MergeMode::Auto, MergeMode::Direct],
            ),
            (
                false,
                "GraphQL: Auto merge is not allowed for this repository (enablePullRequestAutoMerge)",
                [MergeMode::Auto, MergeMode::Direct],
            ),
            (
                true,
                "the base branch policy prohibits the merge",
                [MergeMode::Direct, MergeMode::Auto],
            ),
        ] {
            let mut calls = Vec::new();
            let result = attempt_merge(ready, |mode| {
                calls.push(mode);
                std::future::ready(if calls.len() == 1 {
                    Err(MergeFailure::classify(text))
                } else {
                    Ok(())
                })
            })
            .await;
            assert_eq!(result, Ok(true));
            assert_eq!(calls, modes);
        }
    }

    #[tokio::test]
    async fn unavailable_queue_and_pending_direct_merge_hold_the_request() {
        for (ready, failures) in [
            (false, [MergeFailure::AutoMergeDisabled, MergeFailure::Pending]),
            (false, [MergeFailure::AlreadyClean, MergeFailure::Pending]),
            (true, [MergeFailure::Pending, MergeFailure::AutoMergeDisabled]),
        ] {
            let mut failures = failures.into_iter();
            assert_eq!(
                attempt_merge(ready, |_| std::future::ready(Err(failures.next().unwrap()))).await,
                Ok(false)
            );
            assert_eq!(failures.next(), None);
        }
    }

    #[tokio::test]
    async fn checks_finishing_during_fallback_merge_directly() {
        let mut replies = [Err(MergeFailure::Pending), Err(MergeFailure::AlreadyClean), Ok(())].into_iter();
        let mut modes = vec![];
        assert_eq!(
            attempt_merge(true, |mode| {
                modes.push(mode);
                std::future::ready(replies.next().unwrap())
            })
            .await,
            Ok(true)
        );
        assert_eq!(modes, [MergeMode::Direct, MergeMode::Auto, MergeMode::Direct]);
    }

    #[tokio::test]
    async fn genuine_refusals_stop_without_raw_output() {
        for (text, expected) in [
            (
                "GraphQL: Resource not accessible by integration (enablePullRequestAutoMerge)",
                MergeFailure::Permission,
            ),
            ("HTTP 401: Bad credentials", MergeFailure::Permission),
            ("Pull request is not mergeable: conflicts", MergeFailure::Conflict),
            ("Pull request #7 is in dirty status", MergeFailure::Conflict),
            ("GraphQL: Pull request is closed", MergeFailure::Closed),
            ("GraphQL: Unexpected problem", MergeFailure::Other),
            ("HTTP 403: API rate limit exceeded", MergeFailure::Other),
        ] {
            let failure = MergeFailure::classify(text);
            assert_eq!(failure, expected);
            let mut count = 0;
            assert_eq!(
                attempt_merge(false, |_| {
                    count += 1;
                    std::future::ready(Err(failure.clone()))
                })
                .await,
                Err(expected.clone())
            );
            assert_eq!(count, if expected == MergeFailure::Other { 2 } else { 1 });
            assert!(!failure.to_string().contains("GraphQL"));
        }
    }
}

#[cfg(test)]
mod rate_limit_guard_tests {
    use super::*;

    #[test]
    fn unanswered_is_terminal_only_with_the_guard_on() {
        let rate_limited = MergeFailure::NotAnswered("gh pr merge failed: API rate limit already exceeded".into());
        assert!(is_terminal_without_fallback_guarded(&rate_limited, true));
        assert!(!is_terminal_without_fallback_guarded(&rate_limited, false));
        assert!(!is_terminal_without_fallback_guarded(&MergeFailure::Pending, true));
        assert!(is_terminal_without_fallback_guarded(&MergeFailure::Conflict, false));
    }

    #[tokio::test]
    async fn rate_limited_auto_merge_does_not_fall_through_to_direct_merge() {
        let mut calls = vec![];
        let result = attempt_merge(false, |mode| {
            calls.push(mode);
            std::future::ready(Err(MergeFailure::NotAnswered("API rate limit already exceeded".into())))
        })
        .await;
        assert!(matches!(result, Err(MergeFailure::NotAnswered(_))));
        assert_eq!(calls, [MergeMode::Auto]);
    }
}

#[cfg(test)]
mod wording_tests {
    use super::*;
    #[tokio::test]
    async fn unavailable_auto_merge_wordings_fall_back() {
        for text in [
            "Pull request is in unstable status",
            "Pull request has_hooks",
            "Protected branch rules not configured",
        ] {
            assert_eq!(MergeFailure::classify(text), MergeFailure::AutoMergeDisabled);
            let mut calls = vec![];
            assert_eq!(
                attempt_merge(false, |mode| {
                    calls.push(mode);
                    std::future::ready(if mode == MergeMode::Auto {
                        Err(MergeFailure::classify(text))
                    } else {
                        Ok(())
                    })
                })
                .await,
                Ok(true)
            );
            assert_eq!(calls, [MergeMode::Auto, MergeMode::Direct]);
        }
    }
    #[test]
    fn expected_head_and_push_restriction_wordings_are_typed() {
        for text in [
            "Head branch was modified. Review and try the merge again.",
            "expected head did not match",
        ] {
            assert_eq!(MergeFailure::classify(text), MergeFailure::HeadChanged);
        }
        assert_eq!(
            MergeFailure::classify("GH013: repository rule violations"),
            MergeFailure::PushRestriction {
                github_output: "GH013: repository rule violations".into()
            }
        );
        assert_eq!(
            MergeFailure::classify("this repository requires a merge queue for pull request merges"),
            MergeFailure::PushRestriction {
                github_output: "this repository requires a merge queue for pull request merges".into()
            }
        );
    }

    #[test]
    fn pending_required_checks_are_not_push_restrictions() {
        for text in [
            "5 of 5 required status checks are expected",
            "Required status check \"build\" is expected",
        ] {
            assert_eq!(MergeFailure::classify(text), MergeFailure::Pending);
        }
    }

    #[test]
    fn transport_and_local_permission_errors_are_temporary() {
        for text in [
            "use of closed network connection",
            "connection reset by peer",
            "open ~/.config/gh/hosts.yml: permission denied",
        ] {
            assert_eq!(MergeFailure::classify(text), MergeFailure::Other, "{text}");
        }
    }

    #[test]
    fn graphql_merge_permission_refusal_is_permission() {
        assert_eq!(
            MergeFailure::classify("octocat does not have the correct permissions to execute `MergePullRequest`"),
            MergeFailure::Permission
        );
    }

    #[test]
    fn behind_base_and_disallowed_squash_are_typed() {
        assert_eq!(
            MergeFailure::classify("head branch is not up to date with the base branch"),
            MergeFailure::BehindBase
        );
        assert_eq!(
            MergeFailure::classify("Merge method squash is not allowed on this repository"),
            MergeFailure::MergeMethodNotAllowed
        );
    }

    #[tokio::test]
    async fn pending_required_checks_fall_back_instead_of_push_restriction() {
        for text in [
            "5 of 5 required status checks are expected",
            "Required status check \"build\" is expected",
        ] {
            let mut calls = vec![];
            assert_eq!(
                attempt_merge(true, |mode| {
                    calls.push(mode);
                    std::future::ready(if mode == MergeMode::Direct {
                        Err(MergeFailure::classify(text))
                    } else {
                        Ok(())
                    })
                })
                .await,
                Ok(true)
            );
            assert_eq!(calls, [MergeMode::Direct, MergeMode::Auto]);
        }
    }

    #[tokio::test]
    async fn auto_push_restriction_is_terminal_even_if_direct_would_be_pending() {
        let mut calls = vec![];
        let result = attempt_merge(false, |mode| {
            calls.push(mode);
            std::future::ready(Err(if mode == MergeMode::Auto {
                MergeFailure::PushRestriction {
                    github_output: "GH013: repository rule violations".into(),
                }
            } else {
                MergeFailure::Pending
            }))
        })
        .await;
        assert_eq!(
            result,
            Err(MergeFailure::PushRestriction {
                github_output: "GH013: repository rule violations".into()
            })
        );
        assert_eq!(calls, [MergeMode::Auto]);
    }

    #[tokio::test]
    async fn direct_pending_then_auto_push_restriction_stays_terminal() {
        let mut replies = [
            Err(MergeFailure::Pending),
            Err(MergeFailure::PushRestriction {
                github_output: "GH013: repository rule violations".into(),
            }),
        ]
        .into_iter();
        let mut calls = vec![];
        let result = attempt_merge(true, |mode| {
            calls.push(mode);
            std::future::ready(replies.next().unwrap())
        })
        .await;
        assert_eq!(
            result,
            Err(MergeFailure::PushRestriction {
                github_output: "GH013: repository rule violations".into()
            })
        );
        assert_eq!(calls, [MergeMode::Direct, MergeMode::Auto]);
    }
}
