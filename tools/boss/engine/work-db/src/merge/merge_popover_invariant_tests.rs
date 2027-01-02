//! No merge status may leave its reader with nothing to do and nobody doing it.
//!
//! Each card state here is run through the real gate, the way the board
//! runs it (`merge_blocking::project`), and then through the popover.
//! Whatever the gate reports, the popover has to name who acts next; when
//! that is a person it has to offer a step this card can perform; and it has
//! to say so without the gate's own labels or the comparison's failure
//! strings.
use super::*;
use crate::merge_blocking::{ActiveRevisionSummary, MergeBlockingSignals, TrunkIntentSummary};
use crate::trunk_merge_intents::{TRUNK_INTENT_SUBMIT_FAILED, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT};
use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_CODES;
use boss_protocol::{
    CiFailureClassification, MERGE_INTENT_ACTIVE, MERGE_INTENT_CLOSED, MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED,
    MERGE_INTENT_DETAIL_QUEUE_CI_BUDGET_EXHAUSTED, MERGE_INTENT_DETAIL_WAITING_CI_BUDGET_EXHAUSTED,
    MERGE_INTENT_INVALIDATED, MERGE_INTENT_LAPSED, MERGE_INTENT_MERGED, MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED,
    MERGE_INTENT_REASON_NO_DECISION, MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED, MERGE_INTENT_REASONS,
    MERGE_INTENT_SUPERSEDED, MERGE_INTENT_WITHDRAWN, MERGE_POPOVER_ACTIONS, TaskKind,
};
use std::collections::BTreeSet;

const HEAD_A: &str = "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111";
const HEAD_B: &str = "bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222";

/// Every way a merge request stops being active.
const ENDED_STATUSES: &[&str] = &[
    MERGE_INTENT_NEEDS_REVIEW,
    MERGE_INTENT_LAPSED,
    MERGE_INTENT_INVALIDATED,
    MERGE_INTENT_WITHDRAWN,
    MERGE_INTENT_CLOSED,
    MERGE_INTENT_SUPERSEDED,
    MERGE_INTENT_MERGED,
];

/// Every reason a merge request can end with (the protocol's own list,
/// generated with the reason constants), no reason at all, and one that
/// does not exist yet: a reason added later must still land on a status
/// that names who acts.
fn reasons() -> Vec<Option<&'static str>> {
    let mut reasons = vec![None, Some("a_reason_added_later")];
    reasons.extend(MERGE_INTENT_REASONS.iter().copied().map(Some));
    reasons
}

/// What the automatic comparison of a fix reports when it cannot reach a
/// verdict, as the comparison writes it. File names are invented.
const COMPARISON_FAILURES: &[&str] = &[
    "no complete text patch for packages/contracts/src/lesson-plan.ts",
    "file mode changed without complete mode evidence for scripts/release.sh",
    "PR changed while collecting its repair review",
    "incomplete repaired PR inventory",
    "comparison has no merge base",
    "comparison has no file inventory",
    "PR comparison reached GitHub's 300-file cap",
    "rename has no previous filename",
    "patchless file has no blob SHA",
    "invalid or truncated unified diff response",
    "unified diff fallback is unavailable",
    "Patchless renames lack complete content and file mode evidence.",
    "rename pairing is ambiguous for src/area/feature.rs: multiple files with the same contents could be the rename, and GitHub did not choose a unique pairing",
    "could not compare renamed file src/area/feature.rs: contents changed without a text patch",
    "Could not serialize the PR comparison: key must be a string",
    "The approved and repaired patches are too large to compare automatically (912345 bytes).",
    "The approved and repaired patches are too large to compare automatically (912345 bytes). (src/a.rs, src/b.rs)",
    "refusing unsafe lockfile path `../Cargo.lock`",
    "PR metadata is missing required `headRefOid`",
    "PR source capture requires a canonical GitHub PR URL, got `example`",
];

/// The other details the gate records on a merge request that stopped.
const GATE_DETAILS: &[&str] = &[
    "The request ended. The revision that ended this request was MODEL EVIDENCE: inspect the changes above",
    "Review before merging: MODEL EVIDENCE: inspect the changes above",
    "Merge paused: MODEL EVIDENCE: inspect the changes above",
    "Merge cancelled: MODEL EVIDENCE: inspect the changes above",
    "MODEL EVIDENCE: inspect the changes above",
    "Review before merging",
    "Review before merging: repair review did not finish after three attempts.",
    "Review before merging: repair review failed three times: no verdict was returned",
    "Review before merging: The fix dropped the retry test that the approved change added.",
    "Review before merging again: an automatic CI fix changed the PR.",
    "Review before merging again: automatic CI fixes are suppressed for this PR head. Merge again when you want them retried.",
    "Review before merging again: automatic PR maintenance is off, so the merge that failed checks will not be retried.",
    MERGE_INTENT_DETAIL_QUEUE_CI_BUDGET_EXHAUSTED,
    "Review before merging again: the PR changed beyond what the automatic fixes account for (aaaa111 → bbbb222).",
    "Review before merging again: the PR changed without an automatic fix (aaaa111 → bbbb222).",
    "Review before merging again: the PR changed.",
    "Review before merging again: the merge ended and the PR could not be confirmed unchanged.",
    "Review before merging again: the merge left the queue on failed checks and no CI fix was started.",
    "Review before merging again: the merge was requested again automatically 3 times on the same head and has not completed.",
    "Review before merging again: this PR head already had a CI fix after a merge-queue failure. Merge again to retry.",
    "Review before merging again (older head aaaa111, current head bbbb222): Semantic conflict still needs a person.",
    "Review before merging again",
    "Merge paused: Conflict resolution needs a revision",
    "Merge paused: GitHub has not finished checking mergeability.",
    "Merge paused: GitHub kept refusing this merge. Check the PR on GitHub, then merge again.",
    "Merge paused: GitHub still reports pending checks after they passed. Check the PR on GitHub, then merge again.",
    "Merge paused: This PR needs an approving review before it can merge.",
    "Merge paused: address the requested review changes, then merge again.",
    MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED,
    MERGE_INTENT_DETAIL_WAITING_CI_BUDGET_EXHAUSTED,
    "Merge paused: the PR changed. Review the new commits, then merge again.",
    "Merge paused: automatic CI repairs were stopped for this pull request.",
    "Merge paused: automatic PR repairs are disabled. Fix the PR, then merge again.",
    "Merge paused: this pull request needs an update from its base branch.",
    "Merge paused: mark the PR ready for review, then merge again.",
    "Merge cancelled: conflict resolution was stopped manually.",
    "Merge again to retry: the merge at aaaa111 did not complete and the PR is unchanged.",
    "Merge again to retry: the repair preserves the approved changes, but no queue submission remains.",
    "Merge again when ready: GitHub did not answer 3 automatic requests to merge at aaaa111 (no reply).",
    "Merge again when ready: GitHub refused the automatic merge at aaaa111 (not mergeable).",
    "Merge again when ready: the PR was removed from the merge queue (manual_removal).",
    "For older head aaaa111 (current head bbbb222): Merge paused: the PR changed. Review the new commits, then merge again.",
];

/// Text a status must never show: the gate's own labels, commit ids, and the
/// comparison's failure wording.
const NEVER_SHOWN: &[&str] = &[
    "MODEL EVIDENCE",
    "Review before merging",
    "Your action:",
    "Merge paused:",
    "Merge cancelled:",
    "Merge again to retry:",
    "Merge again when ready:",
    "Merge request ended:",
    "Merge request paused:",
    "Merge blocked",
    "older head",
    "aaaa111",
    "bbbb222",
    "no complete text patch",
    "mode evidence",
    "collecting its repair review",
    "PR inventory",
    "merge base",
    "file inventory",
    "300-file cap",
    "previous filename",
    "blob SHA",
    "unified diff",
    "Patchless",
    "serialize",
    "bytes)",
    "unsafe lockfile path",
    "metadata is missing",
    "canonical GitHub PR URL",
    "none scheduled",
    "last reviewed",
    "changes above",
    "changes below",
    "differences below",
];

/// Statuses on which no step is pending for anybody.
const FINISHED: &[&str] = &["Merge: merged", "Merge: merged before pause"];
const ELSEWHERE: &[&str] = &["Merge: parent pull request", "Merge: no pull request"];
/// A merge nobody has asked for. Nothing is pending only while the card
/// cannot take the request; once it can, the person is who acts.
const UNREQUESTED: &[&str] = &[
    "Merge: not requested",
    "Merge: no conflicts",
    "Merge: waiting to resolve conflicts",
];

pub(super) fn card() -> Task {
    Task::builder()
        .id("card")
        .product_id("product")
        .name("Change")
        .description("")
        .created_at("")
        .updated_at("")
        .kind(TaskKind::Chore)
        .status(TaskStatus::InReview)
        .pr_url("https://github.com/example/repo/pull/42")
        .build()
}

pub(super) fn ended_intent(
    status: &str,
    reason: Option<&str>,
    detail: Option<&str>,
    decided: Option<&str>,
) -> MergeIntent {
    MergeIntent::builder()
        .id("request")
        .work_item_id("card")
        .pr_url("https://github.com/example/repo/pull/42")
        .status(status)
        .approved_head_sha(HEAD_A)
        .maybe_reason(reason)
        .maybe_detail(detail)
        .maybe_decided_head_sha(decided)
        .requested_at("1")
        .build()
}

/// Runs the gate over `task` exactly as the board does, which stamps what it
/// reports onto the card and drops a stopped request that no longer describes
/// the pull request, and returns the popover for the result.
fn through_the_gate(task: &mut Task, signals: &MergeBlockingSignals, hold: Option<&TaskRuntime>) -> MergePopoverStatus {
    crate::merge_blocking::project(task, Some(signals));
    resolve(task, hold)
}

fn describe(task: &Task, hold: Option<&TaskRuntime>) -> String {
    format!(
        "card status={:?} blocked_reason={:?} parked_at={:?} parked_via={:?} queue={:?} queue_detail={:?} \
         mergeable={:?} deferred={} ci={:?} review_required={:?} review_blocked={:?} ai_review={:?} ai_reviewing={} \
         last_reviewed={:?} revision={} revision_blocked={}\nintent={:?}\ngate={:?}\nhold={:?}",
        task.status,
        task.blocked_reason,
        task.parked_at,
        task.parked_via,
        task.merge_queue_state,
        task.merge_queue_detail,
        task.pr_mergeable_state,
        task.conflict_resolution_deferred,
        task.ci_required_state,
        task.review_required_state,
        task.review_blocked_category,
        task.ai_review_state,
        task.ai_reviewing,
        task.last_reviewed_sha,
        task.has_in_progress_revision,
        task.in_revision_blocked_only,
        task.merge_intent,
        task.merge_blocking_state,
        hold.map(|h| (h.dispatch_wait_reason.as_deref(), h.dispatch_wait_label.as_deref())),
    )
}

/// The invariant. `task` is the card as the popover saw it.
pub(super) fn assert_someone_acts_next(task: &Task, hold: Option<&TaskRuntime>, status: &MergePopoverStatus) {
    let context = || format!("{status:#?}\n{}", describe(task, hold));
    let summary = status.summary.as_str();
    assert!(
        summary.starts_with("Merge: "),
        "summary is not a merge status: {}",
        context()
    );
    assert!(!status.detail.trim().is_empty(), "nothing is explained: {}", context());
    assert!(
        matches!(status.tone.as_str(), "neutral" | "progress" | "attention" | "good")
            || (status.tone == "pending"
                && status.request_merge
                && status.next_actor.as_deref() == Some(NEXT_ACTOR_HUMAN)),
        "unknown tone: {}",
        context()
    );

    match status.next_actor.as_deref() {
        None => {
            assert!(
                FINISHED.contains(&summary) || ELSEWHERE.contains(&summary) || UNREQUESTED.contains(&summary),
                "a status with a step pending names nobody to take it: {}",
                context()
            );
            assert!(
                !UNREQUESTED.contains(&summary) || !can_request_merge(task),
                "the card can take a merge request, so the person is who acts: {}",
                context()
            );
            assert!(
                matches!(status.tone.as_str(), "neutral" | "good"),
                "a status asks for attention and names nobody: {}",
                context()
            );
            assert!(
                status.next_step.is_none() && status.action.is_none(),
                "a step is offered with nobody to take it: {}",
                context()
            );
        }
        Some(NEXT_ACTOR_BOSS) => {
            assert!(
                status
                    .next_step
                    .as_deref()
                    .is_some_and(|step| step.starts_with("Waiting on Boss.")),
                "{}",
                context()
            );
            assert_eq!(
                status.action,
                None,
                "a button is offered while Boss acts: {}",
                context()
            );
            assert_eq!(
                status.tone,
                "progress",
                "Boss is acting, which is progress: {}",
                context()
            );
        }
        Some(NEXT_ACTOR_EXTERNAL) => {
            let step = status.next_step.as_deref().unwrap_or_default();
            assert!(
                step.starts_with("Waiting on ")
                    && !step.starts_with("Waiting on Boss")
                    && !step.starts_with("Waiting on you"),
                "{}",
                context()
            );
            assert_eq!(
                status.action,
                None,
                "a button is offered for an outside wait: {}",
                context()
            );
        }
        Some(NEXT_ACTOR_HUMAN) => {
            assert_eq!(status.next_step.as_deref(), Some("Waiting on you."), "{}", context());
            assert_ne!(
                status.tone,
                "progress",
                "a status reads as progress while it waits on a person: {}",
                context()
            );
            let action = status
                .action
                .as_deref()
                .unwrap_or_else(|| panic!("a status waits on a person and offers no step: {}", context()));
            assert!(MERGE_POPOVER_ACTIONS.contains(&action), "unknown step: {}", context());
            // Each step has to be one this card can perform right now.
            let performable = match action {
                MERGE_POPOVER_ACTION_START_REVIEW => task.pr_url.is_some(),
                MERGE_POPOVER_ACTION_REQUEST_MERGE => can_request_merge(task),
                MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST => task.pr_url.as_deref().is_some_and(|url| !url.is_empty()),
                MERGE_POPOVER_ACTION_OPEN_REVISION => task.has_in_progress_revision,
                MERGE_POPOVER_ACTION_READ_REVIEW_FINDINGS => {
                    task.ai_review_state.as_deref() == Some("reviewed_with_findings")
                }
                MERGE_POPOVER_ACTION_UNPARK => {
                    task.is_parked()
                        && !task
                            .parked_via
                            .as_deref()
                            .is_some_and(|via| via.starts_with("project:"))
                }
                MERGE_POPOVER_ACTION_UNPARK_PROJECT => {
                    task.is_parked()
                        && task
                            .parked_via
                            .as_deref()
                            .is_some_and(|via| via.starts_with("project:"))
                }
                MERGE_POPOVER_ACTION_RESUME_DISPATCH => {
                    hold.and_then(|h| h.dispatch_wait_reason.as_deref()) == Some(DISPATCH_WAIT_REASON_DISPATCH_PAUSED)
                }
                _ => false,
            };
            assert!(
                performable,
                "the offered step is not one this card can perform: {}",
                context()
            );
        }
        Some(other) => panic!("unknown next actor {other:?}: {}", context()),
    }

    // Whenever the gate blocks, somebody is named. The exceptions are the
    // states where the block no longer stands in the way of anything: the
    // pull request merged, the conflict it reports is gone, or the conflict
    // waits for a merge request this card cannot take yet.
    if let Some(gate) = task.merge_blocking_state.as_deref() {
        let conflict_gone = matches!(gate.kind.as_str(), "conflict" | "queue_rejected_conflict")
            && task.pr_mergeable_state.as_deref() == Some("mergeable");
        let block_stands =
            !(FINISHED.contains(&summary) || conflict_gone || summary == "Merge: waiting to resolve conflicts");
        assert!(
            !block_stands || status.next_actor.is_some(),
            "the gate blocks ({}) and the popover names nobody: {}",
            gate.kind,
            context()
        );
    }

    for text in [
        Some(status.summary.as_str()),
        Some(status.detail.as_str()),
        status.next_step.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        for internal in NEVER_SHOWN {
            assert!(!text.contains(internal), "shows {internal:?}: {}", context());
        }
        for line in text.lines() {
            assert!(
                line.chars().next().is_some_and(char::is_uppercase),
                "a line does not read as a sentence ({line:?}): {}",
                context()
            );
        }
    }
}

/// Cards a stopped merge request can sit on.
fn cards_for_a_stopped_request() -> Vec<Task> {
    let mut cards = Vec::new();
    let in_review = card();
    cards.push(in_review.clone());
    let mut parked = in_review.clone();
    parked.parked_at = Some("2026-12-06T10:00:00Z".into());
    parked.parked_via = Some(boss_protocol::PARKED_VIA_DIRECT.into());
    cards.push(parked.clone());
    parked.parked_via = Some(boss_protocol::parked_via_project("project-1"));
    cards.push(parked);
    for reason in [
        "ci_failure",
        "ci_failure_exhausted",
        "merge_conflict",
        "review_feedback",
    ] {
        let mut blocked = in_review.clone();
        blocked.status = TaskStatus::Blocked;
        blocked.blocked_reason = Some(reason.into());
        cards.push(blocked);
    }
    for status in [TaskStatus::Active, TaskStatus::Todo] {
        let mut elsewhere = in_review.clone();
        elsewhere.status = status;
        cards.push(elsewhere);
    }
    // Whether a request stopped by spent CI repairs still stands depends on
    // what required checks report now.
    for checks in ["fail", "success", "in_progress"] {
        let mut checked = in_review.clone();
        checked.ci_required_state = Some(checks.into());
        cards.push(checked);
    }
    cards
}

fn stopped_request_details() -> Vec<Option<String>> {
    let mut details = vec![None];
    for failure in COMPARISON_FAILURES {
        details.push(Some(format!("Review before merging: {failure}")));
        details.push(Some(format!(
            "Review before merging (older head aaaa111, current head bbbb222): {failure}"
        )));
    }
    details.extend(GATE_DETAILS.iter().map(|detail| Some((*detail).to_owned())));
    details
}

#[test]
fn every_way_a_merge_request_stops_names_who_acts_next() {
    let details = stopped_request_details();
    let reasons = reasons();
    let mut checked = 0_u32;
    for base in cards_for_a_stopped_request() {
        for status in ENDED_STATUSES {
            for reason in &reasons {
                for detail in &details {
                    // The pull request either still sits on the commit the
                    // request was decided on, or has moved past it.
                    for current_head in [HEAD_A, HEAD_B] {
                        let mut task = base.clone();
                        task.ai_review_state = Some("review_not_required".into());
                        task.merge_intent = Some(ended_intent(status, *reason, detail.as_deref(), Some(HEAD_A)));
                        let signals = MergeBlockingSignals::builder().pr_head_sha(current_head).build();
                        let popover = through_the_gate(&mut task, &signals, None);
                        assert_someone_acts_next(&task, None, &popover);
                        // A request that stopped is never a finished or
                        // absent merge. The board takes the request off the
                        // card once it no longer describes the pull request
                        // (spent CI repairs after checks pass or the head
                        // moves); what is left is a merge nobody has asked
                        // for, which the invariant above already covers.
                        assert!(
                            task.merge_intent.is_none() || popover.next_actor.is_some(),
                            "a stopped merge request names nobody: {popover:#?}\n{}",
                            describe(&task, None)
                        );
                        checked += 1;
                    }
                }
            }
        }
    }
    assert!(checked > 100_000, "the matrix shrank to {checked} states");
}

/// Small deterministic generator, so a failure reproduces.
struct Sampler(u64);

impl Sampler {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        items[(self.next() % items.len() as u64) as usize].clone()
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.next().is_multiple_of(n)
    }

    fn text(&mut self, items: &[Option<&str>]) -> Option<String> {
        self.pick(items).map(str::to_owned)
    }
}

fn sampled_card(
    sampler: &mut Sampler,
    details: &[Option<String>],
    reasons: &[Option<&'static str>],
) -> (Task, MergeBlockingSignals, Option<TaskRuntime>) {
    let mut task = card();
    task.status = sampler.pick(&[
        TaskStatus::InReview,
        TaskStatus::InReview,
        TaskStatus::InReview,
        TaskStatus::Blocked,
        TaskStatus::Active,
        TaskStatus::Todo,
    ]);
    if task.status == TaskStatus::Blocked || sampler.one_in(12) {
        task.blocked_reason = sampler.text(&[
            Some("merge_conflict"),
            Some("ci_failure"),
            Some("ci_failure_exhausted"),
            Some("review_feedback"),
            Some("operator_question"),
        ]);
    }
    if sampler.one_in(40) {
        task.pr_url = None;
        if sampler.one_in(2) {
            task.kind = TaskKind::Revision;
            task.revision_parent_pr_url = Some("https://github.com/example/repo/pull/42".into());
        }
    }
    if sampler.one_in(8) {
        task.parked_at = Some("2026-12-06T10:00:00Z".into());
        task.parked_via = Some(if sampler.one_in(2) {
            boss_protocol::PARKED_VIA_DIRECT.to_owned()
        } else {
            boss_protocol::parked_via_project("project-1")
        });
    }
    task.merge_queue_state = sampler.text(&[
        None,
        None,
        None,
        Some("queued"),
        Some("auto_merge_enabled"),
        Some("resolving_conflicts"),
        Some("merged"),
        Some(crate::merge_intent_board::REQUESTED),
    ]);
    if sampler.one_in(3) {
        let mut detail = serde_json::Map::new();
        if let Some(source) = sampler.pick(&[
            None,
            Some("conflict_resolution"),
            Some("ci_merge_rebase"),
            Some("ci_repair"),
        ]) {
            detail.insert("source".into(), source.into());
        }
        if sampler.one_in(2) {
            detail.insert("paused_label".into(), "Automatic conflict resolution stopped.".into());
        }
        if sampler.one_in(12) {
            detail.insert("disarm_error".into(), "request failed".into());
        }
        if sampler.one_in(12) {
            detail.insert("rearm_error".into(), "request failed".into());
        }
        if sampler.one_in(16) {
            detail.insert("state".into(), "merged".into());
        }
        if sampler.one_in(16) {
            detail.insert(
                "status_label".into(),
                "Merged on GitHub before auto-merge could be turned off".into(),
            );
        }
        task.merge_queue_detail = Some(serde_json::Value::Object(detail).to_string());
    }
    task.pr_mergeable_state = sampler.text(&[
        None,
        Some("mergeable"),
        Some("mergeable"),
        Some("conflicting"),
        Some("unknown"),
    ]);
    task.conflict_resolution_deferred = sampler.one_in(3);
    task.ci_required_state = sampler.text(&[
        None,
        Some("success"),
        Some("success"),
        Some("fail"),
        Some("in_progress"),
    ]);
    if task.ci_required_state.as_deref() == Some("fail") && sampler.one_in(3) {
        task.ci_failure_classifications.push(
            CiFailureClassification::builder()
                .id("classification")
                .work_item_id("card")
                .pr_url("https://github.com/example/repo/pull/42")
                .head_sha(HEAD_B)
                .check_name("Rust")
                .job_id("job")
                .verdict("infra")
                .decision(sampler.pick(&["retried", "pending_retry", "fallback_retry_failed"]))
                .created_at("1")
                .build(),
        );
    }
    task.review_required_state = sampler.text(&[
        None,
        None,
        Some("required"),
        Some("changes_requested"),
        Some("approved"),
    ]);
    if sampler.one_in(2) {
        task.review_required_detail = Some(r#"["alice","bob"]"#.into());
    }
    task.review_blocked_category = sampler.text(&[
        None,
        None,
        None,
        Some("review_gave_up"),
        Some("review_unreviewed_after_reap"),
        Some("review_readmission_pending"),
    ]);
    task.ai_reviewing = sampler.one_in(10);
    task.ai_review_state = sampler.text(&[
        None,
        Some("not_reviewed"),
        Some("review_queued"),
        Some("reviewing"),
        Some("stale"),
        Some("reviewed_all_clear"),
        Some("reviewed_clean_pending"),
        Some("reviewed_with_findings"),
        Some("review_not_required"),
    ]);
    task.last_reviewed_sha = sampler.text(&[None, Some(HEAD_A), Some(HEAD_B)]);
    task.has_in_progress_revision = sampler.one_in(6);
    task.in_revision_blocked_only = task.has_in_progress_revision && sampler.one_in(2);

    if task.pr_url.is_some() && !sampler.one_in(4) {
        let status = if sampler.one_in(4) {
            MERGE_INTENT_ACTIVE
        } else {
            sampler.pick(ENDED_STATUSES)
        };
        let reason = sampler.pick(reasons);
        let detail = sampler.pick(details);
        let decided = sampler.pick(&[None, Some(HEAD_A), Some(HEAD_B)]);
        task.merge_intent = Some(ended_intent(status, reason, detail.as_deref(), decided));
    }

    let trunk_intent = sampler
        .pick(&[
            None,
            None,
            None,
            Some(("active", None)),
            Some(("active", Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT))),
            Some(("active", Some("failed"))),
            Some(("active", Some("pending_failure"))),
            Some(("active", Some(TRUNK_INTENT_SUBMIT_FAILED))),
            Some(("base_branch_mismatch", None)),
            Some(("exhausted", None)),
        ])
        .map(|(status, state)| TrunkIntentSummary {
            status: status.to_owned(),
            last_trunk_state: state.map(str::to_owned),
        });
    let active_revision = sampler.one_in(4).then(|| ActiveRevisionSummary {
        id: "rev_1".to_owned(),
        title: "Fix the review findings".to_owned(),
        status: sampler.pick(&["queued", "running"]).to_owned(),
    });
    let signals = MergeBlockingSignals::builder()
        .maybe_trunk_intent(trunk_intent)
        .has_active_conflict_resolution(sampler.one_in(6))
        .has_finished_conflict_resolution(sampler.one_in(4))
        .maybe_stopped_conflict_reason(sampler.text(&[None, None, None, Some("budget")]))
        .has_github_ci_eviction(sampler.one_in(8))
        .has_github_conflict_eviction(sampler.one_in(8))
        .maybe_pr_head_sha(sampler.text(&[None, Some(HEAD_A), Some(HEAD_B)]))
        .active_revisions(active_revision.into_iter().collect())
        .build();

    let hold = sampler.one_in(3).then(|| {
        let reason = if sampler.one_in(20) {
            "a_hold_added_later"
        } else {
            let index = (sampler.next() % DISPATCH_WAIT_REASON_CODES.len() as u64) as usize;
            DISPATCH_WAIT_REASON_CODES[index].0
        };
        TaskRuntime::builder()
            .work_item_id("card")
            .dispatch_wait_reason(reason)
            .dispatch_wait_label("Held by the scheduler")
            .build()
    });
    (task, signals, hold)
}

#[test]
fn no_card_state_leaves_a_blocked_merge_with_nobody_to_act() {
    let details = stopped_request_details();
    let reasons = reasons();
    let mut sampler = Sampler(0x9E37_79B9_7F4A_7C15);
    let mut actors = BTreeSet::new();
    let mut actions = BTreeSet::new();
    let mut gates = BTreeSet::new();
    for _ in 0..150_000 {
        let (mut task, signals, hold) = sampled_card(&mut sampler, &details, &reasons);
        let popover = through_the_gate(&mut task, &signals, hold.as_ref());
        assert_someone_acts_next(&task, hold.as_ref(), &popover);
        actors.insert(popover.next_actor.clone());
        actions.extend(popover.action.clone());
        gates.extend(task.merge_blocking_state.as_ref().map(|gate| gate.kind.clone()));
    }

    // The sample has to keep reaching the whole surface, or the test above
    // would pass by looking at less and less.
    assert_eq!(
        actors,
        BTreeSet::from([
            None,
            Some(NEXT_ACTOR_BOSS.to_owned()),
            Some(NEXT_ACTOR_EXTERNAL.to_owned()),
            Some(NEXT_ACTOR_HUMAN.to_owned()),
        ])
    );
    assert_eq!(
        actions,
        MERGE_POPOVER_ACTIONS
            .iter()
            .map(|action| (*action).to_owned())
            .collect::<BTreeSet<_>>(),
        "every step a status can offer is reached"
    );
    for kind in [
        "resolving_conflict",
        "conflict",
        "queue_rejected_conflict",
        "queue_rejected_ci",
        "queue_rejected",
        "merge_blocked",
        "merge_paused",
    ] {
        assert!(gates.contains(kind), "the sample never reached the {kind} gate");
    }
}

/// An uncomparable fix with no review scheduled waits on a person and
/// offers the merge request.
#[test]
fn an_uncomparable_fix_waits_on_the_person_and_offers_the_merge_request() {
    let mut task = card();
    task.pr_mergeable_state = Some("mergeable".into());
    task.ci_required_state = Some("success".into());
    task.ai_review_state = Some("review_not_required".into());
    task.last_reviewed_sha = Some(HEAD_A.into());
    task.merge_intent = Some(ended_intent(
        MERGE_INTENT_NEEDS_REVIEW,
        Some(MERGE_INTENT_REASON_NO_DECISION),
        Some("Review before merging: no complete text patch for packages/contracts/src/lesson-plan.ts"),
        Some(HEAD_B),
    ));
    let signals = MergeBlockingSignals::builder().pr_head_sha(HEAD_B).build();
    let popover = through_the_gate(&mut task, &signals, None);

    assert_eq!(task.merge_blocking_state.as_ref().unwrap().kind, "merge_blocked");
    assert_eq!(popover.summary, "Merge: review needed");
    assert_eq!(
        popover.detail,
        "Boss could not confirm that the automatic fix kept the changes you approved.\n\
         Open the pull request to inspect the changes, then request the merge again."
    );
    assert_eq!(popover.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert_eq!(popover.next_step.as_deref(), Some("Waiting on you."));
    assert_eq!(popover.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
    assert_someone_acts_next(&task, None, &popover);
}

#[test]
fn a_change_beyond_the_automatic_fixes_waits_on_the_person_and_offers_the_merge_request() {
    let mut task = card();
    task.pr_mergeable_state = Some("mergeable".into());
    task.ai_review_state = Some("review_not_required".into());
    task.last_reviewed_sha = Some(HEAD_A.into());
    task.merge_intent = Some(ended_intent(
        MERGE_INTENT_NEEDS_REVIEW,
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION),
        Some(
            "Review before merging again: the PR changed beyond what the automatic fixes account for (aaaa111 → bbbb222).",
        ),
        Some(HEAD_B),
    ));
    let signals = MergeBlockingSignals::builder().pr_head_sha(HEAD_B).build();
    let popover = through_the_gate(&mut task, &signals, None);

    assert_eq!(popover.summary, "Merge: review needed");
    assert_eq!(
        popover.detail,
        "The pull request changed beyond what automatic fixes account for.\nReview the current pull request and decide whether its changes should be included, then request the merge again."
    );
    assert_eq!(popover.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert_eq!(popover.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
    assert_someone_acts_next(&task, None, &popover);
}

/// The automatic review asked for changes, the revision that made them has
/// finished and checks are green. Nothing else is coming, so the request for
/// the merge is the step, and it is offered.
#[test]
fn a_request_ended_by_review_findings_offers_the_merge_request_once_the_fixes_land() {
    let mut task = card();
    task.pr_mergeable_state = Some("mergeable".into());
    task.ci_required_state = Some("success".into());
    task.ai_review_state = Some("review_not_required".into());
    task.last_reviewed_sha = Some(HEAD_A.into());
    task.merge_intent = Some(ended_intent(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some("the automatic review asked for changes"),
        Some(HEAD_A),
    ));
    let signals = MergeBlockingSignals::builder()
        .pr_head_sha(HEAD_B)
        .has_finished_conflict_resolution(true)
        .build();
    let popover = through_the_gate(&mut task, &signals, None);

    assert_eq!(task.merge_blocking_state.as_ref().unwrap().kind, "merge_blocked");
    assert_eq!(popover.summary, "Merge: request ended");
    assert_eq!(
        popover.detail,
        "The merge request ended because a revision ran after the merge was requested.\nReview the updated pull request, then request the merge again."
    );
    assert_eq!(popover.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert_eq!(popover.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
    assert_someone_acts_next(&task, None, &popover);

    // While the revision is still making those changes, Boss is who acts.
    task.has_in_progress_revision = true;
    task.ai_review_state = Some("reviewed_with_findings".into());
    let working = through_the_gate(&mut task, &signals, None);
    assert_eq!(working.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert_eq!(working.action, None);
    assert_someone_acts_next(&task, None, &working);
}

/// An unreviewed conflict fix offers explicit current-head AI review,
/// including when a merge request is already active.
#[test]
fn an_unreviewed_conflict_fix_offers_explicit_ai_review() {
    for requested in [false, true] {
        let mut task = card();
        task.pr_mergeable_state = Some("mergeable".into());
        task.ci_required_state = Some("success".into());
        task.ai_review_state = Some("not_reviewed".into());
        if requested {
            task.merge_intent = Some(ended_intent(MERGE_INTENT_ACTIVE, None, None, None));
        }
        let signals = MergeBlockingSignals::builder()
            .has_finished_conflict_resolution(true)
            .has_github_conflict_eviction(true)
            .build();
        let popover = through_the_gate(&mut task, &signals, None);
        assert_eq!(popover.action.as_deref(), Some(MERGE_POPOVER_ACTION_START_REVIEW));
        assert_someone_acts_next(&task, None, &popover);
        // The explicit admission path creates a review batch; the projected
        // review state then advances this same card to waiting on Boss.
        task.ai_review_state = Some("review_queued".into());
        task.merge_intent = Some(ended_intent(MERGE_INTENT_ACTIVE, None, None, None));
        let queued = through_the_gate(&mut task, &signals, None);
        assert_eq!(queued.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
        assert_eq!(queued.action, None);
    }
}

#[test]
fn focus_hold_offers_explicit_review_and_future_holds_remain_owned_by_boss() {
    let mut task = card();
    task.merge_intent = Some(ended_intent(MERGE_INTENT_ACTIVE, None, None, None));
    task.ai_review_state = Some("not_reviewed".into());
    let hold = TaskRuntime::builder()
        .work_item_id(&task.id)
        .dispatch_wait_reason(DISPATCH_WAIT_REASON_FOCUS_MODE)
        .dispatch_wait_label("Review held outside the focus set")
        .build();
    let result = resolve(&task, Some(&hold));
    assert_eq!(result.action.as_deref(), Some(MERGE_POPOVER_ACTION_START_REVIEW));
    assert_eq!(
        result.next_actor.as_deref(),
        Some(actor_for_wait_reason(DISPATCH_WAIT_REASON_FOCUS_MODE))
    );
    let (next, _, _) = review_hold_next("a_future_hold");
    assert!(matches!(next, MergeStep::Boss));
    for (reason, _) in DISPATCH_WAIT_REASON_CODES {
        let (next, _, _) = review_hold_next(reason);
        let actor = match next {
            MergeStep::Boss => NEXT_ACTOR_BOSS,
            MergeStep::External(_) => NEXT_ACTOR_EXTERNAL,
            MergeStep::Human(_) => NEXT_ACTOR_HUMAN,
            MergeStep::Nobody => panic!("a hold must have an owner"),
        };
        assert_eq!(actor, actor_for_wait_reason(reason), "{reason}");
    }
}

/// A card that cannot take a merge request is never offered one: the step
/// falls back to the pull request, which every such card has.
#[test]
fn a_card_that_cannot_take_a_merge_request_is_sent_to_the_pull_request() {
    for (status, blocked_reason) in [
        (TaskStatus::Active, None),
        (TaskStatus::Blocked, Some("review_feedback")),
    ] {
        let mut task = card();
        task.status = status.clone();
        task.blocked_reason = blocked_reason.map(str::to_owned);
        task.merge_intent = Some(ended_intent(
            MERGE_INTENT_NEEDS_REVIEW,
            Some(MERGE_INTENT_REASON_NO_DECISION),
            Some("Review before merging: comparison has no merge base"),
            Some(HEAD_A),
        ));
        let signals = MergeBlockingSignals::builder().pr_head_sha(HEAD_A).build();
        let popover = through_the_gate(&mut task, &signals, None);
        assert_eq!(popover.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
        assert_eq!(
            popover.action.as_deref(),
            Some(MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST),
            "{status:?} {blocked_reason:?}"
        );
    }
}

/// An item blocked on a conflict that has since gone cannot take a merge
/// request yet, and does not have to: the next check of the pull request
/// returns it to review. Boss is named, not nobody.
#[test]
fn a_conflict_block_on_a_clean_pull_request_waits_on_boss() {
    let mut task = card();
    task.status = TaskStatus::Blocked;
    task.blocked_reason = Some("merge_conflict".into());
    task.pr_mergeable_state = Some("mergeable".into());
    let signals = MergeBlockingSignals::builder().build();
    let popover = through_the_gate(&mut task, &signals, None);
    assert_eq!(popover.summary, "Merge: conflict cleared");
    assert_eq!(popover.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert_eq!(popover.action, None);
    assert_someone_acts_next(&task, None, &popover);

    // Back in review, the request is the step, and it is offered.
    task.status = TaskStatus::InReview;
    task.blocked_reason = None;
    let in_review = through_the_gate(&mut task, &signals, None);
    assert_eq!(in_review.summary, "Merge: no conflicts");
    assert_eq!(in_review.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
}

/// A parked item is sent to the control that un-parks it, and a row its
/// project parked is sent to the project, where un-parking is accepted.
#[test]
fn a_request_ended_by_parking_offers_the_unpark_that_applies() {
    let mut task = card();
    task.merge_intent = Some(ended_intent(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_PARKED),
        None,
        Some(HEAD_A),
    ));
    let signals = MergeBlockingSignals::builder().pr_head_sha(HEAD_A).build();

    task.parked_at = Some("2026-12-06T10:00:00Z".into());
    task.parked_via = Some(boss_protocol::PARKED_VIA_DIRECT.into());
    let direct = through_the_gate(&mut task, &signals, None);
    assert_eq!(direct.action.as_deref(), Some(MERGE_POPOVER_ACTION_UNPARK));
    assert!(direct.detail.contains("Unpark this item"));

    task.parked_via = Some(boss_protocol::parked_via_project("project-1"));
    let project = through_the_gate(&mut task, &signals, None);
    assert_eq!(project.action.as_deref(), Some(MERGE_POPOVER_ACTION_UNPARK_PROJECT));
    assert!(project.detail.contains("Unpark its project"));

    task.parked_at = None;
    task.parked_via = None;
    let unparked = through_the_gate(&mut task, &signals, None);
    assert_eq!(unparked.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
    assert!(!unparked.detail.contains("Unpark"));
}

/// A request stopped because automatic CI repairs ran out sends the person to
/// the failing checks, whatever the stored sentence says. Once the checks it
/// describes no longer fail, the stop leaves the card and the merge can be
/// requested.
#[test]
fn a_request_stopped_by_spent_ci_repairs_sends_the_person_to_the_failing_checks() {
    for (reason, cause) in [
        (
            MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED,
            "Automatic CI repairs reached their limit and required checks still fail.",
        ),
        (
            MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED,
            "The automatic CI-fix limit was reached, so the failed merge will not be retried automatically.",
        ),
    ] {
        let mut task = card();
        task.pr_mergeable_state = Some("mergeable".into());
        task.ci_required_state = Some("fail".into());
        task.merge_intent = Some(ended_intent(
            MERGE_INTENT_NEEDS_REVIEW,
            Some(reason),
            Some("A sentence that has been reworded since."),
            Some(HEAD_A),
        ));
        let signals = MergeBlockingSignals::builder().pr_head_sha(HEAD_A).build();
        let stopped = through_the_gate(&mut task, &signals, None);

        assert_eq!(
            task.merge_blocking_state.as_ref().unwrap().kind,
            "merge_blocked",
            "{reason}"
        );
        assert_eq!(stopped.summary, "Merge: paused", "{reason}");
        assert_eq!(
            stopped.detail,
            format!("{cause}\nFix the failing checks, then request the merge again."),
            "{reason}"
        );
        assert_eq!(stopped.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN), "{reason}");
        assert_eq!(
            stopped.action.as_deref(),
            Some(MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST),
            "{reason}"
        );
        assert_someone_acts_next(&task, None, &stopped);

        // A new commit whose checks pass.
        task.ci_required_state = Some("success".into());
        let signals = MergeBlockingSignals::builder().pr_head_sha(HEAD_B).build();
        let moved_on = through_the_gate(&mut task, &signals, None);

        assert!(task.merge_intent.is_none(), "{reason}: the stop stays on the card");
        assert!(task.merge_blocking_state.is_none(), "{reason}: the gate still blocks");
        assert_eq!(moved_on.summary, "Merge: no conflicts", "{reason}");
        assert_eq!(moved_on.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN), "{reason}");
        assert_eq!(
            moved_on.action.as_deref(),
            Some(MERGE_POPOVER_ACTION_REQUEST_MERGE),
            "{reason}"
        );
        assert_someone_acts_next(&task, None, &moved_on);
    }
}

/// Model evidence remains available without becoming the primary message.
#[test]
fn review_evidence_is_only_in_details() {
    let finding = "Model evidence: inspect the changes above before accepting.";
    for prefix in ["Review before merging: ", "Review before merging again: ", ""] {
        let mut task = card();
        task.merge_intent = Some(ended_intent(
            MERGE_INTENT_NEEDS_REVIEW,
            Some(MERGE_INTENT_REASON_NO_DECISION),
            Some(&format!("{prefix}{finding}")),
            Some(HEAD_A),
        ));
        let signals = MergeBlockingSignals::builder().pr_head_sha(HEAD_A).build();
        let popover = through_the_gate(&mut task, &signals, None);
        assert_someone_acts_next(&task, None, &popover);
        assert!(!popover.detail.contains(finding));
        let review = popover.repair_review.expect("keep the evidence in Details");
        assert!(serde_json::to_string(&review).unwrap().contains(finding));
    }
}

#[test]
fn typed_ended_request_reasons_keep_recorded_prose_in_details() {
    use boss_protocol::{MergeRequestEndReason, MergeRequestEnded};
    for reason in [
        MergeRequestEndReason::OutsideScope,
        MergeRequestEndReason::ReversedOwnerDecision,
        MergeRequestEndReason::MissingMainSnapshot,
    ] {
        let note = MergeRequestEnded::builder()
            .reason(reason)
            .files(vec!["src/client.rs".into()])
            .approved_head(HEAD_A)
            .repaired_head(HEAD_B)
            .detail("MODEL EVIDENCE: inspect the changes above")
            .build();
        let mut task = card();
        task.merge_intent = Some(ended_intent(
            MERGE_INTENT_NEEDS_REVIEW,
            Some(note.reason.code()),
            Some(&note.detail),
            Some(HEAD_B),
        ));
        let status = resolve_with_admission_and_note(&task, None, Some(HEAD_B), false, Some(&note));
        assert_someone_acts_next(&task, None, &status);
        assert!(
            status
                .summary
                .ends_with(note.summary().strip_prefix("Merge request ended: ").unwrap())
        );
        assert_eq!(status.details, vec![note.detail.clone()]);
        assert_eq!(status.ended_request, Some(note));
        assert_eq!(status.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
    }
}

#[test]
fn only_held_background_review_owns_the_merge_next_step() {
    use boss_protocol::GatekeeperEventState;
    for state in GatekeeperEventState::ALL {
        let mut task = card();
        task.background_review_state = Some(*state);
        let popover = resolve(&task, None);
        assert_someone_acts_next(&task, None, &popover);
        assert!(!popover.detail.contains("background reviewer"));
        assert_eq!(popover.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
        task.status = TaskStatus::Blocked;
        task.blocked_reason = Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER.into());
        let popover = resolve(&task, None);
        match state {
            GatekeeperEventState::Queued | GatekeeperEventState::Evaluating => {
                assert!(popover.detail.contains("background reviewer is evaluating"));
                assert_eq!(popover.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
                assert!(popover.action.is_none());
            }
            GatekeeperEventState::Resolved | GatekeeperEventState::Passthrough => {
                // A held question remains authoritative until the block clears.
                assert!(popover.detail.contains("background reviewer"));
                assert!(popover.action.is_none());
            }
        }
    }
    let mut task = card();
    task.status = TaskStatus::Blocked;
    task.blocked_reason = Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER.into());
    let popover = resolve(&task, None);
    assert_someone_acts_next(&task, None, &popover);
    assert!(popover.detail.contains("background reviewer is evaluating"));
    assert!(popover.action.is_none());
}

#[test]
fn queued_followup_triage_preserves_underlying_merge_status_and_action() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE gatekeeper_events(work_item_id TEXT, state TEXT, trigger_kind TEXT);
         INSERT INTO gatekeeper_events VALUES ('card', 'queued', 'followup_proposals');",
    )
    .unwrap();
    let mut mergeable = card();
    mergeable.pr_mergeable_state = Some("mergeable".into());
    let expected = resolve(&mergeable, None);
    assert_eq!(expected.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
    let mut tasks = vec![mergeable.clone()];
    attach_background_review(&conn, &mut tasks, &mut []);
    assert_eq!(
        tasks[0].background_review_state,
        Some(boss_protocol::GatekeeperEventState::Queued)
    );
    assert_eq!(resolve(&tasks[0], None), expected);
    assert_someone_acts_next(&tasks[0], None, &expected);
    capture_reviewer_projection("mergeable", &tasks[0]);

    let mut conflict = mergeable.clone();
    conflict.pr_mergeable_state = Some("conflicting".into());
    let mut failed = mergeable.clone();
    failed.ci_required_state = Some("fail".into());
    let mut queued = mergeable.clone();
    queued.merge_queue_state = Some("queued".into());
    let mut ended = mergeable;
    ended.merge_intent = Some(ended_intent(
        MERGE_INTENT_LAPSED,
        Some(MERGE_INTENT_REASON_ATTEMPT_ENDED),
        None,
        None,
    ));
    for (name, task) in [
        ("conflict", conflict),
        ("failed-checks", failed),
        ("queued", queued),
        ("ended", ended),
    ] {
        let expected = resolve(&task, None);
        let mut tasks = vec![task];
        attach_background_review(&conn, &mut tasks, &mut []);
        assert_eq!(resolve(&tasks[0], None), expected);
        capture_reviewer_projection(name, &tasks[0]);
    }
}

fn capture_reviewer_projection(name: &str, task: &Task) {
    if let Ok(output) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
        for (prefix, scoped) in [("before", false), ("after", true)] {
            let mut task = task.clone();
            task.merge_popover_status = Some(resolve_with_reviewer_scope(
                &task, None, None, false, None, scoped, None,
            ));
            std::fs::write(
                std::path::Path::new(&output).join(format!("reviewer-{prefix}-{name}.json")),
                serde_json::to_vec_pretty(
                    &serde_json::json!({ "caption": format!("Follow-up triage: {name}"), "task": task }),
                )
                .unwrap(),
            )
            .unwrap();
        }
    }
}

#[test]
fn reviewer_scope_kill_switch_restores_the_legacy_override() {
    let mut task = card();
    task.background_review_state = Some(boss_protocol::GatekeeperEventState::Queued);
    let legacy = resolve_with_reviewer_scope(&task, None, None, false, None, false, None);
    assert!(legacy.detail.contains("background reviewer"));
    assert_eq!(legacy.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert!(legacy.action.is_none());
    assert_eq!(
        resolve(&task, None).action.as_deref(),
        Some(MERGE_POPOVER_ACTION_REQUEST_MERGE)
    );
}

#[test]
fn active_background_review_never_masks_a_failed_disarm_or_a_merged_pull_request() {
    use boss_protocol::GatekeeperEventState;
    let outcomes = [
        (r#"{"disarm_error":"boom"}"#, None, "could not pause merging"),
        (r#"{"state":"merged"}"#, None, "merged"),
        ("{}", Some("merged"), "merged"),
    ];
    for (detail, queue, expected) in outcomes {
        for state in GatekeeperEventState::ALL {
            let mut task = card();
            task.background_review_state = Some(*state);
            task.merge_queue_detail = Some(detail.into());
            task.merge_queue_state = queue.map(str::to_owned);
            let popover = resolve(&task, None);
            assert_someone_acts_next(&task, None, &popover);
            assert!(
                popover.summary.contains(expected),
                "{state:?} {detail}: {}",
                popover.summary
            );
        }
    }
}

#[test]
fn background_review_projection_drops_resolved_events() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE gatekeeper_events(work_item_id TEXT, state TEXT, trigger_kind TEXT);")
        .unwrap();
    let mut tasks = vec![card()];
    for state in boss_protocol::GatekeeperEventState::ALL {
        conn.execute("DELETE FROM gatekeeper_events", []).unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events VALUES ('card', ?1, 'followup_proposals')",
            [state.as_str()],
        )
        .unwrap();
        attach_background_review(&conn, &mut tasks, &mut []);
        assert_eq!(tasks[0].background_review_state, state.is_active().then_some(*state));
        assert_someone_acts_next(&tasks[0], None, &resolve(&tasks[0], None));
    }
}

/// Each failure the comparison can report is restated; none reaches the
/// popover in the comparison's own words.
#[test]
fn every_comparison_failure_is_restated_in_plain_words() {
    for failure in COMPARISON_FAILURES {
        let restated = plain_repair_cause(failure).unwrap_or_else(|| panic!("{failure:?} is not restated"));
        assert!(restated.ends_with('.'), "{failure:?} became {restated:?}");
        for internal in NEVER_SHOWN {
            assert!(!restated.contains(internal), "{failure:?} became {restated:?}");
        }
    }
    assert_eq!(
        plain_repair_cause("no complete text patch for packages/contracts/src/lesson-plan.ts").as_deref(),
        Some(
            "GitHub did not provide the full change to packages/contracts/src/lesson-plan.ts, so Boss could not compare it."
        )
    );
    assert_eq!(
        plain_repair_cause(
            "The approved and repaired patches are too large to compare automatically (912345 bytes). (src/a.rs, src/b.rs)"
        )
        .as_deref(),
        Some("The changes are too large to compare automatically. Files that differ: src/a.rs, src/b.rs.")
    );
    assert_eq!(
        plain_repair_cause(
            "rename pairing is ambiguous for src/area/feature.rs: multiple files with the same contents could be the rename, and GitHub did not choose a unique pairing"
        )
        .as_deref(),
        Some(
            "The rename of src/area/feature.rs could not be matched automatically. The approved change and the repair paired it differently, and the contents cannot tell which pairing is right."
        )
    );
    assert_eq!(
        plain_repair_cause("could not compare renamed file src/area/feature.rs: contents changed without a text patch")
            .as_deref(),
        Some("The renamed file src/area/feature.rs changed in a way Boss could not compare automatically.")
    );
}

/// The app shows a button only for a step it knows. Its list of steps is read
/// from the Swift source, so a step added on one side alone fails here rather
/// than reaching a card as a step with no button.
#[test]
fn the_app_knows_every_step_the_popover_can_offer() {
    let swift = include_str!(env!("BOSS_WORK_MERGE_POPOVER_ACTION_SWIFT"));
    let app_steps: BTreeSet<&str> = swift
        .lines()
        .filter_map(|line| line.trim().strip_prefix("case "))
        .filter_map(|case| case.split_once(" = \"")?.1.strip_suffix('"'))
        .collect();
    let engine_steps: BTreeSet<&str> = MERGE_POPOVER_ACTIONS.iter().copied().collect();
    assert_eq!(
        app_steps, engine_steps,
        "WorkMergePopoverAction.swift and MERGE_POPOVER_ACTIONS must name the same steps"
    );
}
