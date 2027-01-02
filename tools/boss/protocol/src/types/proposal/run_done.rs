//! Terminal worker declarations and their structured evidence claims.

use serde::{Deserialize, Serialize};

/// How a run ended, as the worker itself states it in a
/// [`RunDoneProposalPayload`]. Closed vocabulary: the engine branches on
/// this, so "some other thing happened" is not an option a worker gets to
/// invent — an outcome the list cannot express is a `blocked` declaration
/// plus prose, not a new variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunDoneOutcome {
    /// The run produced its deliverable: a PR was opened or pushed to, a
    /// review verdict was written, a comment reply was posted, a triage
    /// outcome was declared. What "the deliverable" is varies by execution
    /// kind; that the worker is finished does not.
    Delivered,
    /// The run verified there was nothing to produce — the change is
    /// already on the base branch, the reviewer finding needs no code
    /// change, the automation found a clean repo. The same claim the
    /// retired `NO_CHANGES_NEEDED` text marker used to make, on the typed
    /// declaration channel.
    NoChangesNeeded,
    /// The run is over without delivering: the worker cannot proceed. This
    /// is a *terminal* declaration, distinct from
    /// [`ProposalKind::Blocked`], which pauses a run that is still live —
    /// a worker that is stopping declares this outcome with its blocker
    /// or decision request. No companion live-run signal is required.
    Blocked,
    /// Stop this attempt and resume automatically after the recorded prerequisites settle.
    WaitingPrerequisites,
}

impl RunDoneOutcome {
    pub const ALL: &'static [RunDoneOutcome] = &[
        RunDoneOutcome::Delivered,
        RunDoneOutcome::NoChangesNeeded,
        RunDoneOutcome::Blocked,
        RunDoneOutcome::WaitingPrerequisites,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RunDoneOutcome::Delivered => "delivered",
            RunDoneOutcome::NoChangesNeeded => "no_changes_needed",
            RunDoneOutcome::Blocked => "blocked",
            RunDoneOutcome::WaitingPrerequisites => "waiting_prerequisites",
        }
    }
}

impl std::fmt::Display for RunDoneOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for RunDoneOutcome {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "delivered" => Ok(RunDoneOutcome::Delivered),
            "no_changes_needed" => Ok(RunDoneOutcome::NoChangesNeeded),
            "blocked" => Ok(RunDoneOutcome::Blocked),
            "waiting_prerequisites" => Ok(RunDoneOutcome::WaitingPrerequisites),
            other => Err(format!(
                "unknown run-done outcome `{other}`; expected one of: delivered, \
                 no_changes_needed, blocked, waiting_prerequisites"
            )),
        }
    }
}

/// Canonical `run_done` side key marking a small-overage file-count
/// acknowledgement. The validator derives it from a within-band
/// `question.answer_type` file-count report; proposal apply keeps it only
/// while the allowance kill switch is on, and the app reads it to keep the
/// acknowledged declaration non-terminal.
pub const RUN_DONE_FILE_COUNT_ALLOWANCE_KEY: &str = "file_count_allowance";

/// Canonical `run_done` side key carrying a CI-fix worker's structured claim
/// that the failing check reproduces on unmodified `main`. Rides beside
/// [`RunDoneProposalPayload`] so existing struct literals remain unaffected.
pub const RUN_DONE_MAIN_RED_KEY: &str = "main_red";

/// Structured claim submitted by a CI-fix worker when a PR's failing check
/// reproduces on unmodified `main`. The engine verifies this against `main`'s
/// own CI status before moving the revision to a waiting state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MainRedClaim {
    /// Unmodified `main` commit SHA on which the failure reproduced.
    pub main_commit: String,
    /// Failing required check name matching GitHub check-run / status context.
    pub check_name: String,
}

/// Extract the [`MainRedClaim`] stored on a `run_done` proposal payload, if any.
pub fn run_done_main_red_claim(payload_json: &str) -> Option<MainRedClaim> {
    serde_json::from_str::<serde_json::Value>(payload_json)
        .ok()?
        .get(RUN_DONE_MAIN_RED_KEY)
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
}

/// Payload for [`super::ProposalKind::RunDone`] — the worker's terminal
/// declaration that its run is finished.
///
/// This is the one proposal kind that is meaningful for **every** execution
/// kind, because it says nothing about a PR: a revision that pushed to its
/// chain root's branch, a reviewer that wrote a verdict artifact, an
/// answer-agent that posted a reply, and a triage pass that created a task
/// all declare with the same verb. That universality is the point — the
/// kinds that terminate without creating anything are exactly the ones the
/// engine could previously only guess about.
///
/// `summary` is required prose (single line, no markdown structure
/// expected): a human reading the stored row must be able to tell what the
/// worker claims it did without opening the transcript. It is deliberately
/// not optional — a bare "done" is the same information vacuum the
/// declaration exists to fill.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunDoneProposalPayload {
    pub outcome: RunDoneOutcome,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<crate::OperatorQuestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_ci_evidence: Option<crate::QueueCiEvidence>,
    /// Superseding PR reference (URL, `owner/repo#N`, `#N`, or number) when
    /// asking to close the bound PR as superseded (`blocked` with `yes_no`)
    /// or when declaring `delivered` after closing it with approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}
