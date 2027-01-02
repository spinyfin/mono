import Foundation

// ===========================================================================
// Core work-item models. `WorkTask` is the app's mirror of
// `boss_protocol::WorkItem` — the task/chore/project/design row every other
// surface hangs off — together with its derived badges, priority and node-id
// vocabulary, runtime state, and dependency rows.
//
// Related models live in sibling files, split out to keep this one under the
// repo's file-size check: Models+Automations.swift, Models+Editorial.swift,
// Models+Products.swift, Models+WorkBoard.swift, Models+Transcript.swift,
// Models+WorkerActivity.swift, Models+CI.swift, Models+Engine.swift,
// Models+AttentionItems.swift, Models+GitHubAuth.swift,
// Models+WorkCardSnapshot.swift, Models+WorkerSlotSnapshot.swift.
// ===========================================================================

struct WorkTask: Identifiable, Hashable {
    let id: String
    let productID: String
    let projectID: String?
    let kind: String
    var name: String
    var description: String
    var status: String
    var priority: String
    var ordinal: Int?
    var prURL: String?
    var deletedAt: String?
    var createdAt: String
    var updatedAt: String
    /// `'human'` (default) when the most recent status change came
    /// from a CLI / app caller; `'engine'` when the engine flipped
    /// the status itself. The kanban renders the auto-block chain
    /// badge only when this is `'engine'` so manual blocks stay
    /// visually quiet (they already get the lane).
    var lastStatusActor: String = "human"
    /// The surface that filed this row — `cli`, `bossctl`, `mac_app`,
    /// `engine_auto`, or `unknown`. Pre-column rows arrive as
    /// `unknown` from the engine's migration default.
    var createdVia: String = "unknown"
    var provenance: WorkProvenance? = nil
    /// Per-work-item repo override. `nil` → inherit from the parent
    /// product's `repoRemoteURL`. Pre-column rows decode as `nil`
    /// because serde skips the field when it's `None` on the wire
    /// (see `Task.repo_remote_url` in `boss_protocol::types`).
    var repoRemoteURL: String? = nil
    /// When `status == "blocked"`, the engine's discriminator for
    /// *why* — `"dependency"`, `"merge_conflict"`, `"review_feedback"`,
    /// `"ci_failure"`, `"ci_failure_exhausted"`. `nil` for non-blocked
    /// rows and for legacy blocked rows without a tracked reason.
    /// Phase 1 of the merge-conflict design only populates this; the
    /// kanban renders it as no-op decoration until a later phase wires
    /// the badge labels through.
    var blockedReason: String? = nil
    /// Long-form, verbatim sibling of `blockedReason`: the explanation the
    /// short pill label has no room for. Rendered as a tooltip on the pill
    /// exactly as written — no title-casing, no truncation. `nil` when
    /// there's nothing beyond the label; the pill then falls back to
    /// showing the untruncated `blockedReason` in its tooltip instead.
    /// Mirrors `Task.blocked_detail` on the wire.
    var blockedDetail: String? = nil
    /// Soft FK to the engine attempt currently trying to clear the
    /// block (a `conflict_resolutions.id` for `merge_conflict`).
    /// Discriminated by `blockedReason`; `nil` for blocks without an
    /// engine-managed attempt.
    var blockedAttemptID: String? = nil
    /// Per-product short id. `nil` only on rows predating the migration
    /// (the engine backfills these at startup, so `nil` is transient).
    /// Mirrors `Task.short_id` on the wire.
    var shortID: Int? = nil
    /// When `true` the engine will dispatch a worker the moment a slot
    /// is free. Rows with `status=todo AND autostart=true` that have no
    /// active execution are "dispatch-pending" — the engine has committed
    /// to running them but the pool is full. The kanban routes these to
    /// the Doing column with a distinct waiting indicator rather than
    /// leaving them in Backlog. Defaults to `false` when absent from the
    /// wire so legacy rows without the field stay in Backlog (unchanged).
    var autostart: Bool = false
    /// Durable "future scope" classification. When `true`, this item was
    /// filed as deferred / not-yet-in-scope: the engine still auto-unblocks
    /// it and keeps it visible/schedulable, but never auto-dispatches it
    /// until a human explicitly approves it. Distinct from `autostart` (a
    /// one-shot dispatch-timing pause) and from the transient
    /// `deferred_scope` attention marker. Rendered as a muted "Future"
    /// badge in Backlog regardless of status. Defaults to `false` when absent from the wire.
    var deferred: Bool = false
    /// When `true`, a person performs or judges this work — no agent
    /// worker is spawned and nothing auto-completes the row. The card
    /// may sit in Doing for days by design. Close only via
    /// `boss task complete --summary`. Rendered as a "Human" badge so
    /// it is never confused with a stalled agent run. Defaults to
    /// `false` when absent from the wire.
    var humanDriven: Bool = false
    /// Prose outcome from the human close ritual. `nil` until closed.
    var completionSummary: String? = nil
    /// Aggregate required-CI state at last merge-poller probe. One of:
    /// `"in_progress"`, `"success"`, `"fail"`, `"unknown"`. `nil` until the
    /// first probe completes. Only rendered when `status == "in_review"` and
    /// `prURL` is non-nil; hidden otherwise.
    var ciRequiredState: String? = nil
    /// JSON-encoded list of failing check objects for the CI tooltip.
    /// Each object has `"name"` and `"conclusion"` keys. `nil` unless
    /// `ciRequiredState == "fail"`.
    var ciRequiredDetail: String? = nil
    /// Pre-dispatch CI failure classifications recorded for the current PR head
    /// (freshest first). Populated by the engine; rendered in the CI popover.
    var ciFailureClassifications: [WorkCiFailureClassification] = []
    /// Review-gating state at last merge-poller probe. One of:
    /// `"required"`, `"approved"`, `"changes_requested"`, `"unknown"`. `nil`
    /// until the first probe completes. Only rendered when `status == "in_review"`
    /// and `prURL` is non-nil; hidden otherwise.
    var reviewRequiredState: String? = nil
    /// JSON-encoded list of reviewer login strings for the review tooltip.
    /// `nil` unless `reviewRequiredState` is `"approved"` or
    /// `"changes_requested"`.
    var reviewRequiredDetail: String? = nil
    /// RFC 3339 timestamp of the most recent successful poll that wrote the
    /// PR state fields above. `nil` until the first probe completes.
    var prStatePolledAt: String? = nil
    /// Merge-queue / auto-merge state at last poll. `"queued"` when the PR
    /// is currently in GitHub's merge queue; `"auto_merge_enabled"` when
    /// GitHub auto-merge is armed (Merge When Ready is still waiting on
    /// checks, or the repo has no merge queue) but the PR hasn't reached a
    /// queue; `nil` when neither. Either non-nil value moves the task into
    /// the kanban's "Merging" section — see `boardColumn` /
    /// `isInMergingSection`.
    var mergeQueueState: String? = nil
    /// JSON-encoded merge-queue/auto-merge sub-state: `{"position",
    /// "state", "enqueued_at", "section_order"}`. `nil` unless
    /// `mergeQueueState` is non-nil. Parsed by `MergeQueueDetail.parse(json:)`
    /// for the Merging section's compact badge and sort order.
    var mergeQueueDetail: String? = nil
    /// The standing merge request on this card, when one says something about
    /// it. Mirrors `Task.merge_intent`; see `WorkMergeIntent`.
    var mergeIntent: WorkMergeIntent? = nil
    /// Engine-derived merge-blocking state (conflict, queue rejection, or
    /// blocked merge intent). Mirrors `Task.merge_blocking_state`.
    var mergeBlockingState: WorkMergeBlockingState? = nil
    var mergePopoverStatus: WorkMergePopoverStatus? = nil
    /// Recorded small-overage file-count allowance. Mirrors `Task.file_count_allowance`.
    var fileCountAllowance: WorkFileCountAllowance? = nil
    /// Structured plan-size and scope-decision disclosures approved through
    /// Merge in Review on design tasks. Mirrors `Task.design_plan_signoff`.
    var designPlanSignoff: WorkDesignPlanSignoff? = nil
    /// Raw GitHub mergeability at last poll, independent of CI, review, and
    /// merge-queue state. One of `"mergeable"`, `"conflicting"`, or
    /// `"unknown"`; `nil` until the first probe completes. This is the only
    /// field that reflects whether the PR's head actually merges cleanly —
    /// `mergeQueueState == "auto_merge_enabled"` means GitHub will merge the
    /// PR *once it becomes mergeable*, not that it is mergeable now, so a
    /// card can legitimately show both "auto-merge armed" and
    /// `prMergeableState == "conflicting"` simultaneously (mono#2303).
    /// Mirrors `Task.pr_mergeable_state` on the wire.
    var prMergeableState: String? = nil
    var conflictResolutionDeferred: Bool = false
    /// Unacknowledged engine-initiated stop of this item (autostart turned
    /// off, or a never-started execution abandoned with no replacement).
    /// `nil` when there is none. Mirrors `Task.auto_stop_notice` on the wire.
    var autoStopNotice: AutoStopNotice? = nil
    /// Stable upstream pointer to the external tracker issue linked to this
    /// work item. `nil` when no binding exists. Mirrors `Task.external_ref`.
    var externalRef: WorkItemExternalRef? = nil
    /// Soft FK to the parent task for `kind == "revision"` rows. `nil`
    /// for non-revision rows. Mirrors `Task.parent_task_id` on the wire.
    var parentTaskId: String? = nil
    /// Engine-computed R-number for revision tasks (1-based, chain-root-scoped).
    /// `nil` for non-revision rows. Mirrors the derived `revision_seq` field.
    var revisionSeq: Int? = nil
    /// Denormalized parent chain-root PR URL for fast revision card rendering.
    /// `nil` for non-revision rows. Mirrors `revision_parent_pr_url` on the wire.
    var revisionParentPrUrl: String? = nil
    /// `true` when any descendant revision task in the chain can still change
    /// the PR (`todo`, `active` or `blocked` — see `canStillChangePR`).
    /// Indicates new commits may still arrive and the PR should not be merged
    /// yet. Only meaningful on chain-root tasks that carry a `prURL`. Mirrors
    /// `has_in_progress_revision` on the wire.
    var hasInProgressRevision: Bool = false
    /// `true` when `hasInProgressRevision` is set and every open descendant
    /// revision is `blocked` (none is running). Lets the card render the badge
    /// as blocked. Mirrors `in_revision_blocked_only` on the wire.
    var inRevisionBlockedOnly: Bool = false
    /// Engine-authored status/reason summary for open descendant revisions on
    /// a chain-root task. Mirrors `in_progress_revision_status` on the wire.
    var inProgressRevisionStatus: StatusReasonSummary? = nil
    /// Engine-authored concrete explanation for a `status == "blocked"` item.
    /// Mirrors `blocked_status_summary` on the wire.
    var blockedStatusSummary: StatusReasonSummary? = nil
    /// `true` when at least one non-blocked descendant revision targets CI
    /// (`ci-fix:*` or human-filed). Unrelated review or conflict revisions
    /// leave this `false`. Mirrors `has_in_progress_ci_fix_revision` on the wire.
    var hasInProgressCiFixRevision: Bool = false
    /// `waiting`, `failed`, or `failed_needs_attention` while a PR delivered
    /// ahead of its CI is held for required checks. Mirrors `ci_continuation`
    /// on the wire.
    var ciContinuation: String? = nil
    /// `true` when this row's own attachments (or, for a chain-root task, a
    /// direct revision child's own attachments) are non-empty. Derived
    /// projection, not stored. Gates the kanban card's screenshot-viewer
    /// affordance. Mirrors `has_attachments` on the wire.
    var hasAttachments: Bool = false
    /// Size estimate for this work item. One of `trivial`, `small`, `medium`,
    /// `large`, `max`. `nil` when the row has no effort estimate (pre-column
    /// rows or items where the engine emitted `null`). Mirrors
    /// `Task.effort_level` on the wire; absent means unset, NOT medium.
    var effortLevel: String? = nil
    /// What kind of thinking this work item needs — `standard` or
    /// `investigation` — independent of `effortLevel`'s size. Mirrors
    /// `Task.reasoning` on the wire. `nil` means the row was never classified
    /// (pre-column rows); it does NOT mean `standard`.
    var reasoning: String? = nil
    /// Non-null when this task was produced by an automation triage run.
    /// Mirrors `Task.source_automation_id` on the wire. Used to display
    /// the automation-provenance badge on the card and to route execution
    /// to the automations worker pool. Cards with this set DO appear on
    /// the kanban — the purple wand icon distinguishes them from human-filed
    /// work so the user can still review and merge their PRs.
    var sourceAutomationId: String? = nil
    /// Parking provenance. `parkedAt` (epoch seconds, decimal string) is the
    /// single load-bearing fact: non-`nil` means the owner parked this row.
    /// `parkedVia` is `"direct"` or `"project:<id>"` (stamped by the project's
    /// park cascade). Mirror `Task.parked_*` on the wire; see `isParked`.
    var parkedAt: String? = nil
    var parkedBy: String? = nil
    var parkedReason: String? = nil
    var parkedVia: String? = nil
    /// Epoch seconds (decimal string) at which the engine resumes a parked
    /// task by itself. `nil` for a park with no date.
    var parkedUntil: String? = nil
    /// Engine-resolved review activity, including a held revision's started
    /// batch across reviewer re-admission, consolidation and verdict apply.
    /// First admission to the review pool remains queued.
    var aiReviewing: Bool = false
    /// Engine-reported stage of the AI review cycle (`"reviewers"`,
    /// `"consolidation"` or `"applying"`). Mirrors `Task.ai_review_stage`; only set while
    /// `aiReviewing` is true.
    var aiReviewStage: String? = nil
    /// Engine-resolved parent-card rollup, including review-phase blocked revisions.
    var boardFoldedRevision: Bool = false
    /// Engine-resolved review for the current PR head. `not_reviewed`
    /// explicitly marks missing review evidence; `reviewed_clean_pending`
    /// means AI passed but CI, mergeability, or revisions prevent readiness.
    /// Mirrors `Task.ai_review_state`; the app does not reconcile history.
    var aiReviewState: String? = nil
    var aiReviewBadge: AIReviewBadgePresentation? = nil
    /// The revision task that carries the review comments for
    /// `aiReviewState == "reviewed_with_findings"`, when one was
    /// successfully created. `nil` for every other state, and also `nil`
    /// for `"reviewed_with_findings"` itself when revision creation failed
    /// — there is nothing to reveal in that case. Mirrors
    /// `Task.ai_review_findings_revision_id` on the wire.
    var aiReviewFindingsRevisionId: String? = nil
    /// HEAD SHA of the PR at the time the most recent AI review pass
    /// completed; `nil` until at least one pass has finished. Mirrors
    /// `Task.last_reviewed_sha` on the wire.
    var lastReviewedSha: String? = nil
    /// `true` when this is a Review-lane card waiting on the user and
    /// nothing else: an open PR with no blocked pill, no `in revision`
    /// badge, all required CI checks green, and no merge conflict with the
    /// base branch. Engine-computed (not derived in the view layer) so the
    /// CLI and any future surface agree with the board. Mirrors
    /// `Task.ready_for_review` on the wire; `false` when absent.
    var readyForReview: Bool = false
    /// The labelled Review-column section the engine grouped this card
    /// under, or `nil` for a row that is not a Review-lane card (and for an
    /// engine that predates the field). Engine-computed — the board renders
    /// the key it is given and never re-derives it from the badge fields
    /// above. Mirrors `Task.review_section` on the wire.
    var reviewSection: ReviewSection? = nil
    /// Whether the engine's payload carried the `review_section` key at all
    /// — as a section or as `null`. A section-aware engine always writes the
    /// key (null for a row that is not a Review-lane card), so a payload
    /// without it came from an engine that predates the field: the one case
    /// where a Review card with `reviewSection == nil` is not a defect (see
    /// `ChatViewModel.missingReviewSectionIsExpected(for:)`). Rows built
    /// in-app rather than parsed off the wire default to `false` for the
    /// same reason — no engine vouched for them.
    var reviewSectionReported: Bool = false
    /// GitHub's `updatedAt` for the bound PR (RFC 3339), engine-supplied.
    /// Together with `updatedAt` it keys the Review column's Pending-section
    /// order. Mirrors `Task.pr_updated_at` on the wire.
    var prUpdatedAt: String? = nil
    /// Engine-written owner action and concurrent blocking facts. The full
    /// text is available from the card subtitle. Mirrors `Task.review_blocked_reason`.
    var reviewBlockedReason: String? = nil
    var reviewCardSummary: String? = nil
    /// Machine key for `reviewBlockedReason`. Mirrors
    /// `Task.review_blocked_category`.
    var reviewBlockedCategory: String? = nil
    /// Resolved doc-link state for this work item. Independent of `kind`
    /// — any task may carry a per-task pointer. Mirrors `Task.doc_link_state`
    /// on the wire: the engine resolves the task's own `doc_*` columns
    /// into the same `ProjectDesignDocState` the kanban already renders
    /// for project design docs (a separate, project-level pointer). The
    /// card feeds this into the doc-link affordance. `nil` when the item
    /// has no per-task pointer (hides the affordance).
    var docLinkState: ProjectDesignDocState? = nil
    /// Current lifecycle of this task's PR review-guide series: one of
    /// `"idle"`, `"queued"`, `"ready"`, `"failed"`, or `nil` when no series
    /// has been captured yet for this task's PR (including every non-root
    /// row — a series is always keyed by the chain-root task id). Mirrors
    /// `Task.review_guide_lifecycle` on the wire. Independent of
    /// `ciRequiredState` / `reviewRequiredState` / merge readiness — this
    /// says nothing about whether the PR is approved or mergeable, only
    /// whether an explanation is available. `"queued"` covers both
    /// "not yet started" and "actively generating".
    var reviewGuideLifecycle: String? = nil
    /// The review-guide series' currently readable version id, if any —
    /// pass to `GetReviewGuideContent` to fetch its Markdown. Mirrors
    /// `Task.review_guide_readable_version_id` on the wire. Can be
    /// non-nil even while `reviewGuideLifecycle` is `"queued"` or
    /// `"failed"`: an older version stays open/readable while a refresh
    /// is in flight or has failed.
    var reviewGuideReadableVersionId: String? = nil
    /// The series' current source comparison. The viewer pins whatever
    /// version the user opened, so displayed staleness is this id compared
    /// against that version's own `comparisonId`, not
    /// `reviewGuideStaleSource` (which describes only the current readable
    /// version). Mirrors `Task.review_guide_selected_comparison_id`.
    var reviewGuideSelectedComparisonId: String? = nil
    /// `true` when `reviewGuideReadableVersionId` was generated against a
    /// source comparison that is no longer current — the PR's head actually
    /// moved since that version was produced, not merely a same-comparison
    /// prompt/prose retry. Mirrors `Task.review_guide_stale_source` on the
    /// wire. `nil` until a readable version exists.
    var reviewGuideStaleSource: Bool? = nil
    /// Engine-recorded reason the series is `"failed"`. Mirrors
    /// `Task.review_guide_error` on the wire. The app renders this text;
    /// it does not infer a cause. `nil` when lifecycle is not `"failed"`
    /// or the attempt stored no error.
    var reviewGuideError: String? = nil
    /// Whether the engine permits this card to offer review-guide
    /// generation. Mirrors `Task.review_guide_eligible` on the wire. The
    /// engine owns the rule; `nil` means it did not report one (an older
    /// payload), so the card must not offer generation.
    var reviewGuideEligible: Bool? = nil
    /// Engine-provided reason automatic review-guide generation was
    /// deliberately skipped for this root card's PR (e.g. `"No guide: doc-only PR"`).
    /// Mirrors `Task.review_guide_skip_reason` on the wire.
    var reviewGuideSkipReason: String? = nil

    /// Short id of the reviewed task that produced this follow-up.
    /// Set on follow-ups and on review-scope decision chores; `nil` otherwise.
    /// Mirrors `Task.origin_task_short_id` on the wire.
    var originTaskShortId: Int? = nil
    /// GitHub PR number this row refers back to. Set on follow-ups and on
    /// review-scope decision chores; `nil` otherwise. Combined with the
    /// product (or per-task) repo to build the origin PR link on the card.
    /// Mirrors `Task.origin_pr_number` on the wire.
    var originPrNumber: Int? = nil

    /// Unix epoch seconds (decimal string) at which this task last
    /// transitioned into a terminal status (`done` or `archived`).
    /// `nil` for non-terminal rows and for terminal rows
    /// pre-dating the engine migration (those get `created_at` as a
    /// conservative backfill). The Done-lane bucketing groups by this
    /// field so a bulk mutation that re-stamps `updated_at` on many done
    /// rows does not mis-count them as completed today.
    /// Mirrors `Task.completed_at` on the wire.
    var completedAt: String? = nil

    /// Machine discriminator for a dispatch failure the engine gave up
    /// retrying (e.g. `"cube_workspace_lease_failed"`) — set only when a
    /// pre-start dispatch attempt (cube repo ensure, workspace lease,
    /// change create, run start, …) failed non-transiently and the engine
    /// bounced this row back to Backlog with `autostart` cleared. `nil`
    /// for every task with no unresolved dispatch failure — the
    /// overwhelming majority. Distinguishes a card that is genuinely
    /// broken from one that is merely `status=="todo" && autostart` and
    /// waiting on a free worker slot (which never sets this field).
    /// Mirrors `Task.dispatch_failed_reason` on the wire.
    var dispatchFailedReason: String? = nil
    /// Human-readable error text for `dispatchFailedReason` (e.g. the
    /// underlying cube lease error message). Rendered directly on the
    /// kanban card so the user can see why without digging into
    /// dispatch logs. Mirrors `Task.dispatch_failed_error` on the wire.
    var dispatchFailedError: String? = nil
    /// RFC 3339 timestamp of the dispatch failure recorded in
    /// `dispatchFailedReason`. `nil` whenever that field is `nil`.
    /// Mirrors `Task.dispatch_failed_at` on the wire.
    var dispatchFailedAt: String? = nil

    /// Free-form user/agent labels on this leaf work item. Empty when
    /// none are set. Mirrors `Task.tags` on the wire. Owned by the leaf
    /// card row — revisions do not inherit parent tags. Caps enforced by
    /// the engine (24 chars / 5 tags); the card truncates display further
    /// if needed and collapses entirely when empty.
    var tags: [String] = []

    /// The open question a blocked worker asked the user, or `nil` when
    /// there is none (never asked, answered, withdrawn, or of an answer type
    /// this build cannot render). Mirrors `Task.operator_question`.
    var operatorQuestion: OperatorQuestion? = nil
    var navigator: NavigatorProjection? = nil

    var isChore: Bool {
        kind == "chore" || (kind == "followup" && projectID == nil)
    }

    /// Human-readable label for the work item's kind, shown in the card
    /// detail popover. Falls back to a title-cased rendering of the raw
    /// kind string so a kind the app doesn't explicitly know about still
    /// reads sensibly instead of being mislabeled "Task" (issue #886).
    var kindLabel: String {
        switch kind {
        case "chore": return "Chore"
        case "followup": return "Followup"
        case "investigation": return "Investigation"
        case "revision": return "Revision"
        case "design": return "Design"
        case "project_task", "task": return "Task"
        default:
            return kind
                .split(separator: "_")
                .map { $0.prefix(1).uppercased() + $0.dropFirst() }
                .joined(separator: " ")
        }
    }
}

/// Derivation helpers for the kanban card's "blocked" badge — the
/// orange chip in the card footer that reads e.g. `Merge Conflict` /
/// `Blocked`. Centralised so the View and unit tests share one rule.
///
/// **Rule:** the badge MUST only render when `task.status == "blocked"`.
/// Per the engine spec (`Task::blocked_reason` doc), the scalar
/// `blocked_reason` field is `NULL` on rows whose `status` is not
/// `'blocked'`. A non-blocked row carrying a non-nil `blockedReason`
/// is, by definition, locally stale (the engine has cleared the
/// scalar but the macOS reducer hasn't reconverged yet — typically
/// because an `events.sock` envelope was dropped or the work-tree
/// refresh hasn't landed). The badge must NOT mirror that stale
/// signal: the lane is the source of truth, and the lane comes from
/// `status`. So the badge derivation gates on `status` rather than
/// trusting `blockedReason` in isolation. See the chore card
/// `Kanban chore card shows stale "Merge Conflict" badge` regression.
enum WorkBlockedBadge {
    /// Footer chip text for `task`, or `nil` when no chip should
    /// appear. Callers pass the chip text straight into `WorkStatusBadge`;
    /// the `nil` path collapses the chip entirely.
    static func badgeText(for task: WorkTask) -> String? {
        guard task.status == "blocked" else { return nil }
        guard let reason = task.blockedReason else { return "Blocked" }
        if isAnsweredAndWaiting(task), let detail = task.blockedDetail,
           !summaryAlreadyNamesWait(task.blockedStatusSummary) {
            return detail
        }
        return label(forReason: reason)
    }

    /// The engine sends blockers exactly when its summary and blocker rows
    /// explain the wait; without them the answered detail is the only
    /// readable explanation.
    private static func summaryAlreadyNamesWait(_ summary: StatusReasonSummary?) -> Bool {
        !(summary?.blockers.isEmpty ?? true)
    }

    /// Prefix stored in `blockedDetail` after a question is answered while
    /// prerequisites still gate the row; the suffix names those prerequisites.
    static let answeredWaitingPrefix = "Answered · waits for "

    /// `true` for a dependency-blocked row whose operator question was
    /// answered and which now waits on its gating prerequisites. The engine
    /// persists this in `blockedDetail`, so it survives a relaunch.
    static func isAnsweredAndWaiting(_ task: WorkTask) -> Bool {
        task.status == "blocked"
            && task.blockedReason == "dependency"
            && (task.blockedDetail?.hasPrefix(answeredWaitingPrefix) ?? false)
    }

    /// Tooltip content for the blocked pill: the verbatim, untransformed
    /// `blockedDetail` when set, otherwise the raw (untruncated)
    /// `blockedReason` as a fallback so rows with prose already sitting in
    /// the label field — written before `blockedDetail` existed, or by a
    /// caller that still crams explanation into the label — stay readable
    /// via hover instead of silently truncating with no way to recover the
    /// rest. `nil` when the badge itself wouldn't render (mirrors
    /// `badgeText`'s status gate).
    static func badgeTooltip(for task: WorkTask) -> String? {
        guard task.status == "blocked" else { return nil }
        return engineTooltip(for: task).map {
            let prose = FriendlyDateProse.engine($0)
            return [prose.text, prose.help].filter { !$0.isEmpty }.joined(separator: "\n")
        }
    }

    private static func engineTooltip(for task: WorkTask) -> String? {
        if let detail = task.blockedDetail, !detail.isEmpty {
            return detail
        }
        if let summary = task.blockedStatusSummary {
            if let detail = summary.detail, !detail.isEmpty {
                return "\(summary.summary)\n\(detail)"
            }
            return summary.summary
        }
        return task.blockedReason
    }

    /// Human-readable label for a raw `blocked_reason` string. Used by
    /// [[badgeText(for:)]] and by any future surface (e.g. detail
    /// metadata row) that needs the same vocabulary. Falls back to a
    /// title-cased version of the raw value so unknown / future reason
    /// codes degrade gracefully rather than rendering as the empty
    /// string.
    static func label(forReason reason: String) -> String {
        switch reason {
        case "dependency": return "Dependency"
        case "merge_conflict": return "Merge Conflict"
        case "ci_failure": return "CI Failure"
        case "ci_failure_exhausted": return "CI Failed"
        case "review_feedback": return "Review"
        case "awaiting_operator_answer": return "Needs Answer"
        case "spawning_attempt_retired_unsuccessfully": return "Fix Attempt Ended"
        default: return reason.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    /// Known short `blocked_reason` discriminators — the cases
    /// [[label(forReason:)]] maps to a fixed label rather than
    /// title-casing verbatim. Shared with [[hasMoreInfo(for:)]] so the
    /// "more info" affordance only lights up for reasons that actually
    /// hit the title-casing fallback (i.e. custom/freeform text, which is
    /// exactly the case that can be truncated prose).
    private static let knownReasons: Set<String> = [
        "dependency", "merge_conflict", "ci_failure", "ci_failure_exhausted", "review_feedback",
        "awaiting_operator_answer", "spawning_attempt_retired_unsuccessfully",
    ]

    /// Whether the blocked pill has meaningfully more to say than its
    /// visible label, i.e. whether to show the "hover for more" dot.
    /// True whenever `blockedDetail` is set (the explicit long-form
    /// field), or when `blockedReason` isn't one of the known short
    /// discriminators above (the title-cased fallback branch) — that's
    /// exactly the "prose crammed into the label" case the tooltip
    /// fallback in [[badgeTooltip(for:)]] exists to recover. Known
    /// discriminators never light the dot: their tooltip is the same
    /// information, just differently cased, not additional information.
    static func hasMoreInfo(for task: WorkTask) -> Bool {
        guard task.status == "blocked" else { return false }
        if let detail = task.blockedDetail, !detail.isEmpty {
            return true
        }
        guard let reason = task.blockedReason else { return false }
        return !knownReasons.contains(reason)
    }
}

/// Canonical priority vocabulary shared by tasks, chores, and
/// projects. Lives in one place so kanban chips, edit pickers, and
/// any future filter UI all speak the same dialect.
enum WorkPriority: String, CaseIterable, Identifiable {
    case low
    case medium
    case high
    /// The human owner's escape hatch above `high`. The engine accepts
    /// it only from a human session (never from the coordinator's CLI
    /// tier or a worker), so it is offered here, in the app, and
    /// refused with a "Work Error" alert for anything else. A critical
    /// item dispatches ahead of everything, past the interactive
    /// concurrency cap, and through an operator dispatch pause.
    case critical

    var id: String { rawValue }

    /// Tolerant decoder. Pre-priority rows arrive without the field
    /// (older engines, unmigrated DBs, hand-built JSON in tests); we
    /// fall back to `.medium` to match the schema default rather than
    /// surfacing `nil` and forcing every call site to special-case it.
    static func parse(_ raw: String?) -> WorkPriority {
        guard let raw, let value = WorkPriority(rawValue: raw.lowercased()) else {
            return .medium
        }
        return value
    }

    /// Larger is more urgent. Matches the engine's
    /// `navigator_projection::priority_rank`.
    var rank: Int {
        switch self {
        case .low: return 0
        case .medium: return 1
        case .high: return 2
        case .critical: return 3
        }
    }

    var label: String {
        switch self {
        case .low: return "Low"
        case .medium: return "Medium"
        case .high: return "High"
        case .critical: return "Critical"
        }
    }
}

enum WorkNodeID: Hashable {
    case product(String)
    case project(String)
    case task(String)
    case chore(String)
}

extension WorkTask {
    /// Mirrors the engine's `TaskStatus::can_still_change_pr`: a revision in
    /// `todo`, `active` or `blocked` may still push to its parent PR. This is
    /// the single definition behind the "in revision" badge, its hover/click
    /// list, and the engine's merge-gate warning. Keep in sync with
    /// `protocol/src/types/task.rs`.
    var canStillChangePR: Bool {
        status == "todo" || status == "active" || status == "blocked"
    }

    /// Canonical mapping from engine status → kanban column.
    ///
    /// Tasks/chores carry one of `todo`, `active`, `blocked`,
    /// `in_review`, `done` (plus `archived`, which is filtered out by
    /// `deleted_at`). `blocked` splits by reason:
    ///   • Review-phase reasons (`merge_conflict`, `ci_failure`,
    ///     `ci_failure_exhausted`, `review_feedback`) → Review. The item
    ///     has an open PR; the block is transient and in-flight. The card
    ///     shows the reason badge so the state is legible.
    ///   • Everything else (dependency, nil, unknown) → Backlog: the item
    ///     can't start yet, so from the user's perspective it sits with
    ///     the not-yet-active pile.
    ///
    /// Open owner questions receive an engine Review section regardless of
    /// their stored status, so they take precedence over this status fallback.
    ///
    /// Dispatch-pending rows (`status=todo AND autostart=true`) route to
    /// Doing rather than Backlog. From the user's perspective these rows
    /// are already committed — the engine will start them as soon as
    /// scheduling reaches them — so they belong visually with active work,
    /// not with unscheduled backlog items. The card renders a distinct
    /// hourglass indicator to distinguish "queued" from "working"; see
    /// `WorkCardLiveStatus.resolve` for how the subtitle picks
    /// apart "not yet scheduled" from "genuinely waiting on pool capacity".
    ///
    /// A row the engine gave up starting (`dispatchFailedReason` set) is
    /// NOT dispatch-pending: the engine clears `autostart` in the same
    /// transaction that stamps the failure (see
    /// `WorkDb::bounce_dispatch_failed_to_backlog`), so it falls straight
    /// through to Backlog below instead of rendering as a phantom
    /// "waiting for a slot" card indistinguishable from genuine capacity
    /// wait. The card still surfaces the failure via the error banner —
    /// see `WorkBoardCardView`.
    ///
    /// An `in_review` task that is either in GitHub's merge queue or has
    /// Merge When Ready armed (`isInMergingSection`) routes to Done instead
    /// of Review — it renders in the Done column's collapsible "Merging"
    /// section, above "Today". This is a pure re-derivation of existing
    /// engine state (`mergeQueueState`), not a new transition: the task's
    /// `status` never changes, so if the PR later drops out of the queue
    /// without merging, the next poll clears `mergeQueueState` and this
    /// same switch naturally routes the card back to Review.
    var boardColumn: WorkBoardColumnKey {
        if reviewSection != nil { return .review }
        // Keep in sync with the engine BoardRow position used to resolve drops.
        if deferred { return .backlog }
        switch status {
        case "active":
            return .doing
        case "in_review" where isInMergingSection:
            return .done
        case "in_review":
            return .review
        case "done":
            return .done
        case "todo" where autostart:
            return .doing
        case "blocked" where isReviewPhaseBlocked:
            return .review
        default:
            return .backlog
        }
    }

    /// The engine resolves whether this revision is represented on its parent.
    /// Board membership consumes the projection without inferring it from status.
    var isFoldedRevision: Bool {
        boardFoldedRevision
    }

    /// `true` when this task is blocked for a review-phase reason —
    /// it has an open PR and the block is transient (conflict resolution
    /// or CI fix in progress). These tasks render in Review, not Backlog.
    var isReviewPhaseBlocked: Bool {
        switch blockedReason {
        case "merge_conflict", "ci_failure", "ci_failure_exhausted", "review_feedback":
            return true
        default:
            return false
        }
    }


    /// `true` when the task's PR is either in GitHub's merge queue or has
    /// Merge When Ready armed (`mergeQueueState == "queued"` or
    /// `"auto_merge_enabled"`). Drives both `boardColumn` (routes the card
    /// into Done's "Merging" section) and the compact queue badge.
    ///
    /// Gated on `status == "in_review"`: a `done` task can carry a stale
    /// `mergeQueueState` if the merge transition raced the poller's next
    /// dequeue write (the engine also clears it server-side in
    /// `mark_chore_pr_merged`, but this guard keeps the client correct even
    /// against a row that predates that fix or a late-arriving write). Without
    /// the guard, `computeWorkSections` would bucket a just-merged task into
    /// the "Merging" section forever instead of the normal Done/recency
    /// buckets.
    var isInMergingSection: Bool {
        status == "in_review" && mergeQueueState != nil
    }

    /// `true` when a card held in Merging by a standing request (nothing is
    /// queued yet) has a popover status offering to request the merge again,
    /// for example to retry a stopped conflict fix.
    var offersMergeRetryInMerging: Bool {
        isInMergingSection && mergeQueueState == "merge_requested"
            && mergePopoverStatus?.action == WorkMergePopoverAction.requestMerge.rawValue
    }

    /// `true` when the Merge When Ready control should be offered for this
    /// task: it is sitting in the Review column, it has a non-empty PR URL,
    /// it is not already in the merge queue (`mergeQueueState == nil`), and
    /// it is either genuinely `"in_review"`, `blocked` on `ci_failure` /
    /// `ci_failure_exhausted`, or `blocked` on `merge_conflict` while the PR
    /// is not already mergeable (matching the engine's `can_request_merge`).
    /// The engine treats a CI-blocked click as a behind-base rebase then arms
    /// merge, and a merge-conflict-blocked click as retrying conflict repair
    /// while keeping the merge request standing; other review-phase blocks
    /// (`review_feedback`) still hide the control. This is the single source
    /// of truth for that eligibility — both the board card's snapshot builder
    /// (`ChatViewModel+BoardHelpers.swift`) and the review-guide viewer header
    /// (`ReviewGuideViewerHeader.swift`) call this so they cannot drift.
    var isMergeWhenReadyEligible: Bool {
        boardColumn == .review
            && prURL.map { !$0.isEmpty } == true
            && mergeQueueState == nil
            && designPlanSignoff?.blocksMerge != true
            && (status == "in_review"
                || (status == "blocked"
                    && (blockedReason == "ci_failure"
                        || blockedReason == "ci_failure_exhausted"
                        || (blockedReason == "merge_conflict"
                            && prMergeableState != "mergeable"))))
    }

    /// Mirrors `Task::is_parked`: the row carries its own park stamp and is
    /// still open. A merged or archived row keeps its stamp as history but is
    /// finished work and must not hide behind the parked filter. This reads
    /// only the row's own stamp; `ChatViewModel.isParked(_:)` adds the
    /// parked-project backstop.
    var hasOwnParkStamp: Bool {
        parkedAt != nil && status != "done" && status != "archived"
    }

    /// `true` when the stamp came from the project's park cascade, so only
    /// un-parking the project (not this row) can clear it.
    var isParkedViaProject: Bool {
        parkedVia?.hasPrefix("project:") == true
    }
}

struct QueuedTooltipTime: Hashable {
    let label: String
    let epoch: Int64

    init?(payload: [String: Any]) {
        guard let label = payload["label"] as? String,
              let epoch = Self.parseEpoch(payload["epoch"]) else { return nil }
        self.label = label
        self.epoch = epoch
    }

    var formatted: String {
        FriendlyDate.absolute(epochSeconds: epoch) ?? "Time unavailable"
    }

    private static func parseEpoch(_ value: Any?) -> Int64? {
        switch value {
        case let number as NSNumber: return number.int64Value
        case let number as Int: return Int64(number)
        case let number as Int64: return number
        case let text as String: return Int64(text)
        default: return nil
        }
    }
}

struct QueuedDisplay: Hashable {
    let text: String
    let nextUpText: String?
    let tooltipTimes: [QueuedTooltipTime]

    init?(_ payload: [String: Any]) {
        guard let text = payload["text"] as? String else { return nil }
        self.text = text
        self.nextUpText = payload["next_up_text"] as? String
        let raw = payload["tooltip_times"] as? [[String: Any]] ?? []
        self.tooltipTimes = raw.compactMap { QueuedTooltipTime(payload: $0) }
    }

    var tooltip: String {
        if tooltipTimes.isEmpty { return text }
        return text + "\n" + tooltipTimes.map { "\($0.label) \($0.formatted)" }.joined(separator: "\n")
    }
}

struct WorkTaskRuntime: Hashable {
    let workItemID: String
    let executionStatus: String?
    let runStatus: String?
    /// Active or most recent execution id for this work item. Used to
    /// join task → LiveWorkerState (engine registers LiveWorkerState
    /// with `run_id == execution_id`).
    let executionID: String?
    /// Unix epoch seconds (decimal string); set only during the engine's
    /// backoff after a pre-spawn dispatch failure, `nil` for a genuine
    /// capacity wait. Mirrors `TaskRuntime.dispatch_retry_at` on the wire.
    var dispatchRetryAt: String?
    /// Why the item is waiting rather than running, as the engine's wait
    /// classifier reports it: a wait code (e.g. `pool_exhausted`,
    /// `project_order`) or the scheduler's own sentence for one hold. `nil`
    /// when the item is not waiting on dispatch. `unclassified` marks a wait
    /// the engine could not name. Mirrors `TaskRuntime.dispatch_wait_reason`.
    let dispatchWaitReason: String?
    /// Unix epoch seconds (decimal string) since `dispatchWaitReason` took
    /// its current value. Mirrors `TaskRuntime.dispatch_wait_since`.
    let dispatchWaitSince: String?
    var dispatchNotBefore: String? = nil
    var dispatchWaitBlocker: DispatchWaitBlocker? = nil
    /// The engine's phrase for `dispatchWaitReason`, rendered as given. The
    /// app never maps a wait code to text itself. Mirrors
    /// `TaskRuntime.dispatch_wait_label`.
    var dispatchWaitLabel: String? = nil
    /// Failed attempts that produced a `failure_backoff` wait. Empty for
    /// every other reason. Newest last. Mirrors `TaskRuntime.dispatch_failures`.
    var dispatchFailures: [DispatchFailureAttempt] = []
    /// Engine-selected queued label. The app paints `text` and localizes
    /// each `tooltipTimes` epoch. Mirrors `TaskRuntime.queued_display`.
    var queuedDisplay: QueuedDisplay? = nil
    /// Who acts next to unblock this wait: `"boss"`, `"human"`, or `"external"`.
    var nextActor: String? = nil
    /// Compact wait chain from the immediate parent to the root blocker.
    var waitChain: [WaitBlockerRef] = []
}

/// One row from `work_item_dependencies` — the dependent is gated by
/// the prerequisite for `relation` ("blocks" today). Carried in the
/// work tree so the kanban can render "Blocked by <prereq title>" on
/// blocked cards without an N+1 round trip.
struct WorkItemDependency: Hashable {
    let dependentID: String
    let prerequisiteID: String
    let relation: String
    /// The end of this edge that lives in another product, so is missing from
    /// this product's work tree.
    var externalPeer: ExternalDependencyPeer? = nil

    /// The peer, when it is the end named `id`.
    func externalPeer(at id: String) -> ExternalDependencyPeer? {
        externalPeer?.id == id ? externalPeer : nil
    }
}

/// A dependency end in another product, as the engine describes it. Mirrors
/// `boss_protocol::ExternalDependencyRef`.
struct ExternalDependencyPeer: Hashable, Decodable {
    let id: String
    let shortID: Int?
    let kind: WorkDependencyRow.WorkDependencyKind
    let name: String
    let productID: String
    let productSlug: String
    let status: String

    enum CodingKeys: String, CodingKey {
        case id, kind, name, status
        case shortID = "short_id"
        case productID = "product_id"
        case productSlug = "product_slug"
    }

    /// `slug/T<n> Name` (`P` for a project).
    var label: String {
        guard let shortID else { return "\(productSlug) \(name)" }
        return "\(productSlug)/\(kind == .project ? "P" : "T")\(shortID) \(name)"
    }

    var row: WorkDependencyRow {
        WorkDependencyRow(id: id, title: label, status: status, kind: kind)
    }
}

/// One execution of a task, mirroring `boss_protocol::WorkExecution`.
/// Used by the transcript viewer's execution list.
struct ExecutionVM: Identifiable, Hashable, RevisionChainItem {
    var kindLabel: String {
        switch kind {
        case "project_design": "Project Design"
        case "revision_implementation": "Revision"
        case "ci_remediation": "CI Remediation"
        case "investigation_implementation": "Investigation"
        case "pr_review": "PR Review"
        case "pr_review_guide": "Review Guide"
        default: kind.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    let id: String
    /// The task id that owns this execution. When a transcript viewer
    /// loads the full revision chain, executions from revision tasks
    /// carry those tasks' ids here rather than the chain root's id. For a
    /// `pr_review_guide` run, whose wire `work_item_id` is a review
    /// comparison id rather than a task id, this is the engine-resolved
    /// owning task (see `owning_task_id` in `parseExecutionVM`).
    let workItemId: String
    let kind: String
    let status: String
    /// The actual driver recorded at launch. `nil` means this execution
    /// predates launch recording or never spawned; it is not Claude.
    let driver: String?
    let model: String?
    /// The effort level frozen at launch. A `nil` effort with a driver is an
    /// intentionally unclassified execution, distinct from not-recorded.
    let effortLevel: String?
    let runId: String?
    let startedAt: String?
    let endedAt: String?
    /// `startedAt` / `endedAt` parsed once at decode time. The engine stamps
    /// epoch-seconds strings (ISO-8601 is also accepted); `nil` means absent
    /// or unparseable, in which case consumers fall back to the raw string.
    let startedDate: Date?
    let endedDate: Date?
}

/// Resolved dependency row used by the card detail Dependencies
/// subsection. Joins the raw edge against the product's tasks /
/// chores / projects so the popover can render the prereq's title
/// and current status without re-walking the work tree.
struct WorkDependencyRow: Identifiable, Hashable {
    let id: String
    let title: String
    let status: String
    let kind: WorkDependencyKind

    enum WorkDependencyKind: String, Hashable, Decodable {
        case task
        case chore
        case project
        case unknown
    }
}

/// A person's standing request to merge this card's PR, as the engine
/// reports it on `Task.merge_intent`. The request outlives the merge attempt
/// it started: it stays `active` while CI is fixed or a conflict is resolved,
/// and the engine ends it with a sentence saying why. The engine decides what
/// it means; this type only chooses which of the engine's words go where.
struct WorkMergeIntent: Hashable {
    /// `active`, or how it ended: `needs_review`, `lapsed`, `invalidated`.
    var status: String
    /// The PR head the merge was requested for.
    var approvedHeadSha: String? = nil
    /// The PR head the engine last compared against the approved one.
    var decidedHeadSha: String? = nil
    /// Engine-authored SHA when the ended finding applies to an older head.
    /// Render this; do not infer staleness from `decidedHeadSha` or length.
    var staleHeadSha: String? = nil
    /// Engine code for why it ended.
    var reason: String? = nil
    /// Engine-authored sentence: why it ended and what to do.
    var detail: String? = nil
    /// Merges the engine re-requested under this request on its own.
    var automaticMerges: Int = 0
    var retryAt: Int64? = nil
    /// Durable engine identity; unrelated updates to an old intent are not a new acceptance.
    var id: String? = nil

    /// Parse the engine's `merge_intent` object. `nil` for a missing key or a
    /// payload without a status, so an older engine simply shows nothing.
    static func parse(_ payload: Any?) -> WorkMergeIntent? {
        guard let object = payload as? [String: Any], let status = object["status"] as? String else {
            return nil
        }
        return WorkMergeIntent(
            status: status,
            approvedHeadSha: object["approved_head_sha"] as? String,
            decidedHeadSha: object["decided_head_sha"] as? String,
            staleHeadSha: object["stale_head_sha"] as? String,
            reason: object["reason"] as? String,
            detail: object["detail"] as? String,
            automaticMerges: (object["automatic_merges"] as? NSNumber)?.intValue ?? 0,
            retryAt: (object["retry_at"] as? NSNumber)?.int64Value,
            id: object["id"] as? String
        )
    }

    var isActive: Bool { status == "active" }

    var friendlyDetail: String? {
        guard let detail else { return nil }
        guard retryAt != nil else { return detail }
        let reason = detail.replacingOccurrences(of: "; Boss will retry automatically", with: "")
        return FriendlyDate.scheduledAction(reason: reason, epochSeconds: retryAt, action: "retries")
    }

    /// The engine's explanation of a request that ended. A live worker or
    /// dispatch status outranks it on the card; it still outranks a leftover
    /// merge-paused label.
    var endedDetail: String? { isActive ? nil : detail }

    /// The fallback line for a request that still stands on a card that is
    /// not in the Merging section, where the section itself already says so.
    func standingLabel(inMergingSection: Bool) -> String? {
        isActive && !inMergingSection ? (friendlyDetail ?? "Merge requested") : nil
    }

    /// Short SHAs compared when an ended merge intent evaluated a newer head.
    struct ShaComparison: Hashable {
        let approved: String
        let decided: String
    }

    var shaComparison: ShaComparison? {
        guard let approved = approvedHeadSha, let decided = decidedHeadSha, approved != decided else {
            return nil
        }
        return ShaComparison(approved: Self.short(approved), decided: Self.short(decided))
    }

    /// The popover's "Merge request" row: the engine's sentence for an ended
    /// request, or the head a standing one was made for, then the two heads
    /// when a decision compared them and any automatic re-merges.
    var popoverText: String {
        let headLine = isActive
            ? (approvedHeadSha.map { "Requested for \(Self.short($0)), still standing" } ?? "Requested, still standing")
            : (detail ?? "Ended: \(status.replacingOccurrences(of: "_", with: " "))")
        var lines = [headLine]
        if let shaComparison {
            lines.append("\(shaComparison.approved) → \(shaComparison.decided)")
        }
        if retryAt != nil, let friendlyDetail { lines.append(friendlyDetail) }
        if automaticMerges > 0 {
            lines.append("Re-merged automatically \(automaticMerges)×")
        }
        return lines.joined(separator: "\n")
    }

    private static func short(_ sha: String) -> String { String(sha.prefix(7)) }
}

/// Wire `kind` values for `WorkMergeBlockingState`, matching
/// `MERGE_BLOCKING_KIND_*` in boss-protocol.
enum MergeBlockingKind {
    static let resolvingConflict = "resolving_conflict"
    static let conflict = "conflict"
    static let queueRejectedConflict = "queue_rejected_conflict"
    static let queueRejectedCi = "queue_rejected_ci"
    static let queueRejected = "queue_rejected"
    static let mergeBlocked = "merge_blocked"
    static let mergePaused = "merge_paused"
    /// Boss is fixing failing checks and no merge queue rejected anything.
    static let repairingChecks = "repairing_checks"

    static func conveysConflict(_ kind: String) -> Bool {
        kind == resolvingConflict || kind == conflict || kind == queueRejectedConflict
    }
}

/// Engine-derived merge-blocking state for a PR card (`Task.merge_blocking_state`).
struct WorkMergeBlockingState: Hashable {
    var kind: String
    var badgeLabel: String
    var statusLine: String
    var tooltip: String
    var nextActor: String? = nil
    var nextStep: String? = nil
    var popoverTitle: String? = nil

    var isBossNextActor: Bool { nextActor == "boss" }

    static func parse(_ payload: Any?) -> WorkMergeBlockingState? {
        guard let object = payload as? [String: Any],
              let kind = object["kind"] as? String,
              let badgeLabel = object["badge_label"] as? String,
              let statusLine = object["status_line"] as? String,
              let tooltip = object["tooltip"] as? String
        else {
            return nil
        }
        return WorkMergeBlockingState(
            kind: kind,
            badgeLabel: badgeLabel,
            statusLine: statusLine,
            tooltip: tooltip,
            nextActor: object["next_actor"] as? String,
            nextStep: object["next_step"] as? String,
            popoverTitle: object["popover_title"] as? String
        )
    }
}

/// Recorded pre-dispatch CI failure classification (`Task.ci_failure_classifications`).
struct WorkCiFailureClassification: Hashable, Identifiable {
    var id: String
    var checkName: String
    var buildId: String?
    var jobId: String
    var host: String?
    var retryHost: String? = nil
    var verdict: String
    var decision: String
    var matchedSignature: String?
    var signalLabel: String?
    var sameHostRetry: Bool
    var refundedAttemptId: String?
    var displaySummary: String?

    var isAutoRetry: Bool {
        decision == "pending_retry" || decision == "retried" || decision == "retried_and_refunded"
    }

    var summaryLine: String {
        if let displaySummary, !displaySummary.isEmpty {
            return displaySummary
        }
        // Older engines omit `display_summary`; keep a short fallback rather
        // than mirroring the Rust formatter.
        let hostPart = host.flatMap { $0.isEmpty ? nil : " on \($0)" } ?? ""
        return "Failure\(hostPart) (\(verdict)/\(decision))"
    }

    static func parseList(_ payload: Any?) -> [WorkCiFailureClassification] {
        guard let list = payload as? [[String: Any]] else { return [] }
        return list.compactMap { obj in
            guard let id = obj["id"] as? String,
                  let checkName = obj["check_name"] as? String,
                  let jobId = obj["job_id"] as? String,
                  let verdict = obj["verdict"] as? String,
                  let decision = obj["decision"] as? String
            else {
                return nil
            }
            return WorkCiFailureClassification(
                id: id,
                checkName: checkName,
                buildId: obj["build_id"] as? String,
                jobId: jobId,
                host: obj["host"] as? String,
                retryHost: obj["retry_host"] as? String,
                verdict: verdict,
                decision: decision,
                matchedSignature: obj["matched_signature"] as? String,
                signalLabel: obj["signal_label"] as? String,
                sameHostRetry: obj["same_host_retry"] as? Bool ?? false,
                refundedAttemptId: obj["refunded_attempt_id"] as? String,
                displaySummary: obj["display_summary"] as? String
            )
        }
    }
}

/// Complete engine-authored popover; no local diagnostic lines are appended.
struct WorkMergePopoverStatus: Hashable {
    var requestMerge: Bool = false
    var repairReview: WorkMergeRepairReview? = nil
    var summary: String
    var detail: String
    var tone: String
    /// Who moves the merge forward: `boss`, `human` or `external`. Absent
    /// when no step is pending on this card.
    var nextActor: String? = nil
    /// The engine's sentence naming that actor.
    var nextStep: String? = nil
    /// The step offered to the person; see `WorkMergePopoverAction`.
    var action: String? = nil
    /// True when pressing `request_merge` retries a failed or paused conflict fix.
    var retryConflictFix: Bool = false
    /// Cards the merge is waiting on, rendered below the engine's text.
    var blockers: [WaitBlockerRef] = []
    /// Work-item id of the running conflict-fix revision while Boss is resolving conflicts.
    var runningRevisionID: String? = nil

    static func parse(_ payload: Any?) -> Self? {
        guard let object = payload as? [String: Any],
              let summary = object["summary"] as? String,
              let detail = object["detail"] as? String,
              let tone = object["tone"] as? String else { return nil }
        return Self(
            requestMerge: object["request_merge"] as? Bool ?? false,
            repairReview: WorkMergeRepairReview.parse(object["repair_review"]),
            summary: summary, detail: detail, tone: tone,
            nextActor: object["next_actor"] as? String,
            nextStep: object["next_step"] as? String,
            action: object["action"] as? String,
            retryConflictFix: object["retry_conflict_fix"] as? Bool ?? false,
            blockers: (object["blockers"] as? [[String: Any]] ?? []).compactMap { WaitBlockerRef(payload: $0) },
            runningRevisionID: object["running_revision_id"] as? String
        )
    }
}

/// Recorded small-overage file-count allowance (`Task.file_count_allowance`).
struct WorkFileCountAllowance: Hashable {
    var files: Int
    var limit: Int
    var executionId: String
    var recordedAt: String
    var summary: String

    static func parse(_ payload: Any?) -> WorkFileCountAllowance? {
        guard let object = payload as? [String: Any],
              let files = (object["files"] as? NSNumber)?.intValue,
              let limit = (object["limit"] as? NSNumber)?.intValue,
              let executionId = object["execution_id"] as? String,
              let recordedAt = object["recorded_at"] as? String,
              let summary = object["summary"] as? String,
              !summary.isEmpty
        else {
            return nil
        }
        return WorkFileCountAllowance(
            files: files,
            limit: limit,
            executionId: executionId,
            recordedAt: recordedAt,
            summary: summary
        )
    }
}

/// Engine-projected design plan size and `## Scope vs. the ask` disclosures
/// (`Task.design_plan_signoff`), approved once through Merge in Review.
struct WorkDesignPlanSignoff: Hashable {
    enum State: String, Hashable {
        case pendingMerge = "pending_merge"
        case mergeRequested = "merge_requested"
        case staleHead = "stale_head"
        case approved = "approved"
    }

    struct HumanStep: Hashable {
        var title: String
        var action: String
        var whyRequired: String
        var whyHuman: String
        var doneWhen: String
    }

    var state: State
    var proposalId: String = ""
    var reviewedPrUrl: String = ""
    var reviewedPrHeadSha: String
    var currentPrHeadSha: String? = nil
    var inScopeEntryCount: Int
    var deferredEntryCount: Int = 0
    var estimatedChangedFiles: Int
    var estimatedChangedLines: Int
    var sizeSignoffRequired: Bool = false
    var sizeNote: String? = nil
    var sizeSummary: String
    var scopeDecisions: [String] = []
    var humanSteps: [HumanStep] = []
    var approvalStatement: String
    var blocksMerge: Bool = false
    var mergeBlockedReason: String? = nil

    var reviewedShortSha: String {
        String(reviewedPrHeadSha.prefix(7))
    }

    private var humanOnlyDisclosures: Bool {
        !sizeSignoffRequired && scopeDecisions.isEmpty && !humanSteps.isEmpty
    }

    var headline: String {
        switch state {
        case .pendingMerge:
            switch (sizeSignoffRequired, !scopeDecisions.isEmpty) {
            case (true, true): return "Plan size & scope approved via Merge"
            case (true, false): return "Plan size approved via Merge"
            case (false, true): return "Scope decisions approved via Merge"
            case (false, false):
                return humanOnlyDisclosures ? "Owner actions included in this plan" : "Implementation plan disclosures"
            }
        case .mergeRequested:
            return humanOnlyDisclosures ? "Owner actions approved for queued merge" : "Plan size & scope approved for queued merge"
        case .staleHead:
            return humanOnlyDisclosures ? "Owner actions outdated on updated PR" : "Plan disclosures outdated on updated PR"
        case .approved:
            return humanOnlyDisclosures ? "Owner actions approved via Merge" : "Plan size & scope approved via Merge"
        }
    }

    static func parse(_ payload: Any?) -> WorkDesignPlanSignoff? {
        guard let object = payload as? [String: Any],
              let rawState = object["state"] as? String,
              let state = State(rawValue: rawState),
              let reviewedPrHeadSha = object["reviewed_pr_head_sha"] as? String,
              let inScope = (object["in_scope_entry_count"] as? NSNumber)?.intValue,
              let files = (object["estimated_changed_files"] as? NSNumber)?.intValue,
              let lines = (object["estimated_changed_lines"] as? NSNumber)?.intValue,
              let sizeSummary = object["size_summary"] as? String,
              let approvalStatement = object["approval_statement"] as? String,
              !sizeSummary.isEmpty,
              !approvalStatement.isEmpty
        else {
            return nil
        }
        let decisions = (object["scope_decisions"] as? [Any] ?? []).compactMap { item -> String? in
            guard let text = item as? String else { return nil }
            let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        }
        let humanSteps = (object["human_steps"] as? [[String: Any]] ?? []).compactMap { item -> HumanStep? in
            guard let title = (item["title"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
                  let action = (item["action"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !title.isEmpty, !action.isEmpty
            else {
                return nil
            }
            return HumanStep(
                title: title,
                action: action,
                whyRequired: (item["why_required"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? "",
                whyHuman: (item["why_human"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? "",
                doneWhen: (item["done_when"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            )
        }
        return WorkDesignPlanSignoff(
            state: state,
            proposalId: object["proposal_id"] as? String ?? "",
            reviewedPrUrl: object["reviewed_pr_url"] as? String ?? "",
            reviewedPrHeadSha: reviewedPrHeadSha,
            currentPrHeadSha: object["current_pr_head_sha"] as? String,
            inScopeEntryCount: inScope,
            deferredEntryCount: (object["deferred_entry_count"] as? NSNumber)?.intValue ?? 0,
            estimatedChangedFiles: files,
            estimatedChangedLines: lines,
            sizeSignoffRequired: object["size_signoff_required"] as? Bool ?? false,
            sizeNote: object["size_note"] as? String,
            sizeSummary: sizeSummary,
            scopeDecisions: decisions,
            humanSteps: humanSteps,
            approvalStatement: approvalStatement,
            blocksMerge: object["blocks_merge"] as? Bool ?? false,
            mergeBlockedReason: object["merge_blocked_reason"] as? String
        )
    }
}
