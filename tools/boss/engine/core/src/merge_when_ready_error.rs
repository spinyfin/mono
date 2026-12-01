//! Classify merge refusals once, without exposing GitHub command output in cards.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MergeFailure {
    AlreadyClean,
    AutoMergeDisabled,
    Pending,
    Conflict,
    Closed,
    Permission,
    HeadChanged,
    Other,
}

impl MergeFailure {
    pub(super) fn classify(output: &str) -> Self {
        let text = output.to_ascii_lowercase();
        if text.contains("is in clean status") {
            Self::AlreadyClean
        } else if text.contains("auto merge is not allowed for this repository") {
            Self::AutoMergeDisabled
        } else if text.contains("head commit") || text.contains("head sha") {
            Self::HeadChanged
        } else if text.contains("conflict") || text.contains("cannot be cleanly created") {
            Self::Conflict
        } else if text.contains("closed") || text.contains("not open") {
            Self::Closed
        } else if text.contains("resource not accessible")
            || text.contains("permission")
            || text.contains("bad credentials")
            || text.contains("http 403")
            || text.contains("http 401")
        {
            Self::Permission
        } else if text.contains("checks")
            || text.contains("base branch policy prohibits")
            || text.contains("protected branch")
            || text.contains("required status")
        {
            Self::Pending
        } else {
            Self::Other
        }
    }
}

impl std::fmt::Display for MergeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AlreadyClean | Self::Other => {
                "GitHub could not complete the merge. Check the PR on GitHub and try again."
            }
            Self::AutoMergeDisabled | Self::Pending => "Merge is waiting for required checks or branch requirements.",
            Self::Conflict => "Resolve the PR conflicts before merging again.",
            Self::Closed => "This PR is closed and cannot be merged.",
            Self::Permission => "GitHub did not allow the merge. Check your sign-in and repository permissions.",
            Self::HeadChanged => "The PR changed since the merge was requested. Review it and merge again.",
        })
    }
}
impl std::error::Error for MergeFailure {}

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
        Err(MergeFailure::AlreadyClean | MergeFailure::AutoMergeDisabled) if first == MergeMode::Auto => {
            match run(MergeMode::Direct).await {
                Ok(()) => Ok(true),
                Err(MergeFailure::Pending) => Ok(false),
                Err(err) => Err(err),
            }
        }
        Err(MergeFailure::Pending) if first == MergeMode::Direct => match run(MergeMode::Auto).await {
            Ok(()) => Ok(true),
            Err(MergeFailure::AlreadyClean) => match run(MergeMode::Direct).await {
                Ok(()) => Ok(true),
                Err(MergeFailure::Pending) => Ok(false),
                Err(err) => Err(err),
            },
            Err(MergeFailure::AutoMergeDisabled) => Ok(false),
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
            ("GraphQL: Pull request is closed", MergeFailure::Closed),
            ("GraphQL: Unexpected problem", MergeFailure::Other),
        ] {
            let failure = MergeFailure::classify(text);
            assert_eq!(failure, expected);
            let mut count = 0;
            assert_eq!(
                attempt_merge(false, |_| {
                    count += 1;
                    std::future::ready(Err(failure))
                })
                .await,
                Err(expected)
            );
            assert_eq!(count, 1);
            assert!(!failure.to_string().contains("GraphQL"));
        }
    }
}
