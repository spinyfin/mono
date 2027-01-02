import XCTest
@testable import Boss

/// Exhaustive `WorkTask` stored-property coverage for `WorkCardSnapshot`.
///
/// Split from `WorkCardSnapshotTests` to keep each test source focused and
/// under the file/size limit. Every stored property is classified as rendered
/// or non-rendered; every non-rendered field must preserve snapshot equality;
/// every rendered field must flip it.
@MainActor
final class WorkCardSnapshotFieldCoverageTests: XCTestCase {

    // MARK: - Exhaustive WorkTask stored-property classification

    /// `WorkTask` fields the snapshot builder reads (directly or via helpers
    /// such as `WorkBlockedBadge` / `isPlannerStaged` / `isInMergingSection`).
    /// Each entry must have a case in
    /// `testEveryRenderedWorkTaskFieldFlipsSnapshotEquality`.
    private static let renderedWorkTaskFieldNames: Set<String> = [
        "id",
        "kind",
        "name",
        "status",
        "priority",
        "tags",
        "effortLevel",
        "reasoning",
        "deferred",
        "humanDriven",
        "shortID",
        "prURL",
        "originPrNumber",
        "revisionParentPrUrl",
        "revisionSeq",
        "createdVia",
        "hasInProgressRevision",
        "inRevisionBlockedOnly",
        "inProgressRevisionStatus",
        "blockedStatusSummary",
        "hasInProgressCiFixRevision",
        "ciContinuation",
        "hasAttachments",
        "sourceAutomationId",
        "autostart",
        "blockedReason",
        "blockedDetail",
        "operatorQuestion",
        "aiReviewing",
        "aiReviewStage",
        "aiReviewState",
        "aiReviewBadge",
        "aiReviewFindingsRevisionId",
        "lastReviewedSha",
        "ciRequiredState",
        "ciRequiredDetail",
        "ciFailureClassifications",
        "reviewRequiredState",
        "reviewRequiredDetail",
        "mergeQueueState",
        "mergeQueueDetail",
        "mergeIntent",
        "mergeBlockingState",
        "mergePopoverStatus",
        "fileCountAllowance",
        "prMergeableState",
        "conflictResolutionDeferred",
        "reviewGuideLifecycle",
        "reviewGuideReadableVersionId",
        "reviewGuideStaleSource",
        "reviewGuideError",
        "reviewGuideEligible",
        "reviewGuideSkipReason",
        "reviewBlockedReason",
        "reviewCardSummary",
    ]

    /// `WorkTask` fields the snapshot intentionally ignores. Changing any of
    /// these alone must not flip snapshot equality. Includes fields the card
    /// still reads today via other inputs (e.g. `lastStatusActor` →
    /// `isAutoBlocked` on the context, `docLinkState` → `designDocState` on
    /// the context, `dispatchFailed*` banners not yet on the snapshot).
    private static let nonRenderedWorkTaskFieldNames: Set<String> = [
        // Event activity alone does not hold the card. Its actual hold and
        // merge projection arrive through blockedReason and mergePopoverStatus.
        "backgroundReviewState",
        "productID",
        "projectID",
        "description",
        "ordinal",
        "deletedAt",
        "updatedAt",
        "lastStatusActor",
        "repoRemoteURL",
        "blockedAttemptID",
        "prStatePolledAt",
        "externalRef",
        "parentTaskId",
        "readyForReview",
        "reviewSection",
        "reviewSectionReported",
        "boardFoldedRevision",
        "prUpdatedAt",
        "reviewBlockedCategory",
        "docLinkState",
        "reviewGuideSelectedComparisonId",
        "originTaskShortId",
        "completedAt",
        "dispatchFailedReason",
        "dispatchFailedError",
        "dispatchFailedAt",
        // The engine-stop banner renders from the task beside the card, not
        // through the snapshot, like the dispatch-failure banner.
        "autoStopNotice",
        "completionSummary",
        // Navigator placement is independent of the Kanban card snapshot.
        "navigator",
        // The parked chip reaches the snapshot as `context.parked` (the stamp
        // may come from the project), so the raw stamp fields are not read.
        "parkedAt",
        "parkedBy",
        "parkedReason",
        "parkedUntil",
        "parkedVia",
        // Origin, creation time, and design-plan review disclosures show in the popover/Navigator.
        "createdAt",
        "provenance",
        "designPlanSignoff",
    ]

    /// Fails when a new stored property is added to `WorkTask` without
    /// classifying it as rendered or non-rendered for the snapshot.
    func testWorkTaskStoredPropertyClassificationIsExhaustive() {
        let mirrored = Set(
            Mirror(reflecting: Self.makeTask()).children.compactMap(\.label)
        )
        let classified = Self.renderedWorkTaskFieldNames
            .union(Self.nonRenderedWorkTaskFieldNames)
        let overlap = Self.renderedWorkTaskFieldNames
            .intersection(Self.nonRenderedWorkTaskFieldNames)

        XCTAssertTrue(
            overlap.isEmpty,
            "field(s) listed as both rendered and non-rendered: \(overlap.sorted())"
        )
        XCTAssertEqual(
            mirrored.subtracting(classified).sorted(),
            [],
            """
            WorkTask gained stored properties not classified for WorkCardSnapshot. \
            Add each to renderedWorkTaskFieldNames (and a flip-equality case) or \
            nonRenderedWorkTaskFieldNames (and the non-rendered equality case). \
            Unclassified: \(mirrored.subtracting(classified).sorted())
            """
        )
        XCTAssertEqual(
            classified.subtracting(mirrored).sorted(),
            [],
            """
            Classification lists reference properties Mirror no longer sees on \
            WorkTask (renamed/removed?): \(classified.subtracting(mirrored).sorted())
            """
        )
    }

    // MARK: - Equatable: every non-rendered field preserves equality

    /// Fields the card body never reads through the snapshot — product/project
    /// ids, timestamps, description, ordinal, readyForReview, dispatch failure,
    /// etc. — must not flip snapshot equality when they alone change.
    func testNonRenderedTaskFieldsDoNotAffectEquality() {
        var base = Self.makeTask(id: "task_shared", productID: "prod_a", projectID: "proj_a")
        base.description = "original description"
        base.ordinal = 1
        base.readyForReview = false
        base.completedAt = nil
        base.dispatchFailedReason = nil
        base.dispatchFailedError = nil
        base.dispatchFailedAt = nil
        base.originTaskShortId = nil
        base.blockedAttemptID = nil
        base.prStatePolledAt = nil
        base.lastStatusActor = "human"
        base.repoRemoteURL = nil
        base.parentTaskId = nil
        base.externalRef = nil
        base.docLinkState = nil
        base.completionSummary = nil
        base.parkedAt = nil
        base.parkedBy = nil
        base.parkedReason = nil
        base.parkedVia = nil
        base.parkedUntil = nil

        var other = Self.makeTask(
            id: "task_shared",
            productID: "prod_other",
            projectID: "proj_other",
            updatedAt: "2099-01-02T00:00:00Z",
            deletedAt: "2099-01-03T00:00:00Z"
        )
        other.description = "totally different prose the card never shows"
        other.ordinal = 99
        other.readyForReview = true
        other.completedAt = "2099-01-04T00:00:00Z"
        other.dispatchFailedReason = "cube_workspace_lease_failed"
        other.dispatchFailedError = "lease exploded"
        other.dispatchFailedAt = "2099-01-05T00:00:00Z"
        other.originTaskShortId = 42
        other.blockedAttemptID = "attempt_xyz"
        other.prStatePolledAt = "2099-01-06T00:00:00Z"
        other.lastStatusActor = "engine"
        other.repoRemoteURL = "https://github.com/other/repo.git"
        other.parentTaskId = "task_parent_other"
        other.externalRef = WorkItemExternalRef(
            kind: "github",
            canonicalID: "spinyfin/mono#999",
            raw: "{}",
            webURL: "https://github.com/spinyfin/mono/issues/999"
        )
        other.docLinkState = .broken(reason: "missing path")
        other.completionSummary = "done by hand, no agent run"
        other.parkedAt = "1799990000"
        other.parkedBy = "human"
        other.parkedReason = "not now"
        other.parkedVia = "direct"
        other.parkedUntil = "1800590000"
        other.designPlanSignoff = WorkDesignPlanSignoff(state: .pendingMerge, reviewedPrHeadSha: "0720827", currentPrHeadSha: "0720827", inScopeEntryCount: 13, deferredEntryCount: 0, estimatedChangedFiles: 190, estimatedChangedLines: 3120, sizeSignoffRequired: true, sizeNote: nil, sizeSummary: "13 tasks", scopeDecisions: [], approvalStatement: "Choosing Merge approves this plan.", blocksMerge: false, mergeBlockedReason: nil)

        let context = WorkCardSnapshotContext(column: .backlog)
        let a = WorkCardSnapshot.build(task: base, context: context)
        let b = WorkCardSnapshot.build(task: other, context: context)
        XCTAssertEqual(a, b, "snapshots must ignore non-rendered WorkTask fields")
    }

    /// One-at-a-time: each non-rendered field alone must preserve equality.
    /// Complements the bulk test so a future regression on a single field is
    /// pinpointed by name.
    func testEveryNonRenderedWorkTaskFieldPreservesSnapshotEquality() {
        let ctx = WorkCardSnapshotContext(column: .backlog)
        let cases: [(String, (WorkTask) -> WorkTask)] = [
            ("backgroundReviewState", { t in var t = t; t.backgroundReviewState = "evaluating"; return t }),
            ("productID", { _ in Self.makeTask(id: "task_shared", productID: "prod_other") }),
            ("projectID", { _ in Self.makeTask(id: "task_shared", projectID: "proj_other") }),
            ("description", { t in var t = t; t.description = "other prose"; return t }),
            ("ordinal", { t in var t = t; t.ordinal = 77; return t }),
            ("deletedAt", { _ in
                Self.makeTask(id: "task_shared", deletedAt: "2099-01-01T00:00:00Z")
            }),
            ("updatedAt", { _ in
                Self.makeTask(id: "task_shared", updatedAt: "2099-01-01T00:00:00Z")
            }),
            ("lastStatusActor", { t in var t = t; t.lastStatusActor = "engine"; return t }),
            ("repoRemoteURL", { t in
                var t = t; t.repoRemoteURL = "https://github.com/x/y.git"; return t
            }),
            ("blockedAttemptID", { t in
                var t = t; t.blockedAttemptID = "attempt_1"; return t
            }),
            ("prStatePolledAt", { t in
                var t = t; t.prStatePolledAt = "2099-01-01T00:00:00Z"; return t
            }),
            ("externalRef", { t in
                var t = t
                t.externalRef = WorkItemExternalRef(
                    kind: "github",
                    canonicalID: "org/repo#1",
                    raw: "{}",
                    webURL: "https://github.com/org/repo/issues/1"
                )
                return t
            }),
            ("parentTaskId", { t in var t = t; t.parentTaskId = "task_parent"; return t }),
            ("readyForReview", { t in var t = t; t.readyForReview = true; return t }),
            ("boardFoldedRevision", { t in var t = t; t.boardFoldedRevision = true; return t }),
            ("reviewSection", { t in var t = t; t.reviewSection = .blocked; return t }),
            ("reviewSectionReported", { t in var t = t; t.reviewSectionReported = true; return t }),
            ("prUpdatedAt", { t in var t = t; t.prUpdatedAt = "2026-05-25T00:00:00Z"; return t }),
            ("reviewBlockedCategory", { t in var t = t; t.reviewBlockedCategory = "ci_failing"; return t }),
            ("docLinkState", { t in
                var t = t; t.docLinkState = .notSet; return t
            }),
            ("reviewGuideSelectedComparisonId", { t in
                var t = t; t.reviewGuideSelectedComparisonId = "prgc_1"; return t
            }),
            ("originTaskShortId", { t in var t = t; t.originTaskShortId = 9; return t }),
            ("createdAt", { t in var t = t; t.createdAt = "2099-01-01T00:00:00Z"; return t }),
            ("provenance", { t in
                var t = t
                t.provenance = WorkProvenance.parse(["creator_kind": "human_cli", "creator_label": "CLI",
                    "created_at": t.createdAt, "summary": "Created from the CLI"])
                return t
            }),
            ("completedAt", { t in
                var t = t; t.completedAt = "2099-01-01T00:00:00Z"; return t
            }),
            ("dispatchFailedReason", { t in
                var t = t; t.dispatchFailedReason = "cube_workspace_lease_failed"; return t
            }),
            ("dispatchFailedError", { t in
                var t = t; t.dispatchFailedError = "boom"; return t
            }),
            ("dispatchFailedAt", { t in
                var t = t; t.dispatchFailedAt = "2099-01-01T00:00:00Z"; return t
            }),
            ("autoStopNotice", { t in
                var t = t
                t.autoStopNotice = AutoStopNotice(
                    auditId: 7,
                    reasonCode: "ghost_active_demoted",
                    detail: nil,
                    changedAt: "1799990000",
                    autostartDisabled: true,
                    executionAbandoned: true
                )
                return t
            }),
            ("completionSummary", { t in
                var t = t; t.completionSummary = "shipped without agent run"; return t
            }),
            ("navigator", { t in
                var t = t
                t.navigator = NavigatorProjection(version: 1, rootTaskId: "other_root", root: nil)
                return t
            }),
            ("parkedAt", { t in
                var t = t; t.parkedAt = "1799990000"; return t
            }),
            ("parkedBy", { t in
                var t = t; t.parkedBy = "human"; return t
            }),
            ("parkedReason", { t in
                var t = t; t.parkedReason = "not now"; return t
            }),
            ("parkedVia", { t in
                var t = t; t.parkedVia = "project:proj_a"; return t
            }),
            ("parkedUntil", { t in
                var t = t; t.parkedUntil = "1800590000"; return t
            }),
            ("designPlanSignoff", { t in
                var t = t
                t.designPlanSignoff = WorkDesignPlanSignoff(state: .pendingMerge, reviewedPrHeadSha: "0720827", currentPrHeadSha: "0720827", inScopeEntryCount: 4, deferredEntryCount: 0, estimatedChangedFiles: 48, estimatedChangedLines: 820, sizeSignoffRequired: false, sizeNote: nil, sizeSummary: "4 tasks", scopeDecisions: ["Decision S1"], approvalStatement: "Merge approves.", blocksMerge: false, mergeBlockedReason: nil)
                return t
            }),
        ]

        XCTAssertEqual(
            Set(cases.map(\.0)),
            Self.nonRenderedWorkTaskFieldNames,
            "per-field non-rendered cases must match nonRenderedWorkTaskFieldNames"
        )

        let base = Self.makeTask(id: "task_shared")
        let baseSnap = WorkCardSnapshot.build(task: base, context: ctx)
        for (name, mutate) in cases {
            let other = mutate(base)
            let otherSnap = WorkCardSnapshot.build(task: other, context: ctx)
            XCTAssertEqual(
                baseSnap,
                otherSnap,
                "non-rendered field \(name) must not flip snapshot equality"
            )
        }
    }

    // MARK: - Equatable: every rendered field flips equality

    /// Table-driven: for each rendered `WorkTask` field, a base task and a
    /// single-field mutation under a context where the field is visible on
    /// the snapshot. Adding a field to `renderedWorkTaskFieldNames` without a
    /// case here fails the name-set assertion.
    func testEveryRenderedWorkTaskFieldFlipsSnapshotEquality() {
        struct Case {
            let name: String
            let context: WorkCardSnapshotContext
            let base: () -> WorkTask
            let mutate: (WorkTask) -> WorkTask
        }

        let backlog = WorkCardSnapshotContext(column: .backlog)
        let doing = WorkCardSnapshotContext(column: .doing)
        let review = WorkCardSnapshotContext(column: .review)
        let done = WorkCardSnapshotContext(column: .done)

        let cases: [Case] = [
            Case(
                name: "id",
                context: backlog,
                base: { Self.makeTask(id: "task_a") },
                mutate: { _ in Self.makeTask(id: "task_b") }
            ),
            Case(
                name: "kind",
                context: backlog,
                base: { Self.makeTask(id: "task_1", kind: "chore") },
                mutate: { _ in Self.makeTask(id: "task_1", kind: "revision") }
            ),
            Case(
                name: "name",
                context: backlog,
                base: { Self.makeTask(id: "task_1", name: "Alpha") },
                mutate: { _ in Self.makeTask(id: "task_1", name: "Beta") }
            ),
            Case(
                name: "status",
                context: doing,
                base: { Self.makeTask(id: "task_1", status: "todo") },
                mutate: { _ in Self.makeTask(id: "task_1", status: "active") }
            ),
            Case(
                name: "priority",
                context: backlog,
                base: { Self.makeTask(id: "task_1", priority: "medium") },
                mutate: { _ in Self.makeTask(id: "task_1", priority: "high") }
            ),
            Case(
                name: "tags",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1"); t.tags = ["alpha"]; return t
                },
                mutate: {
                    var t = $0; t.tags = ["beta"]; return t
                }
            ),
            Case(
                name: "effortLevel",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1"); t.effortLevel = "small"; return t
                },
                mutate: {
                    var t = $0; t.effortLevel = "large"; return t
                }
            ),
            Case(
                name: "reasoning",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1"); t.reasoning = "standard"; return t
                },
                mutate: {
                    var t = $0; t.reasoning = "investigation"; return t
                }
            ),
            Case(
                name: "deferred",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1"); t.deferred = false; return t
                },
                mutate: {
                    var t = $0; t.deferred = true; return t
                }
            ),
            Case(
                name: "humanDriven",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1"); t.humanDriven = false; return t
                },
                mutate: {
                    var t = $0; t.humanDriven = true; return t
                }
            ),
            Case(
                name: "shortID",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1"); t.shortID = 1; return t
                },
                mutate: {
                    var t = $0; t.shortID = 2; return t
                }
            ),
            Case(
                name: "prURL",
                context: review,
                base: {
                    Self.makeTask(id: "task_1", prURL: "https://github.com/x/y/pull/1")
                },
                mutate: {
                    _ in Self.makeTask(id: "task_1", prURL: "https://github.com/x/y/pull/2")
                }
            ),
            Case(
                name: "revisionParentPrUrl",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1", kind: "revision")
                    t.revisionParentPrUrl = "https://github.com/x/y/pull/10"
                    return t
                },
                mutate: {
                    var t = $0
                    t.revisionParentPrUrl = "https://github.com/x/y/pull/11"
                    return t
                }
            ),
            Case(
                name: "revisionSeq",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1", kind: "revision")
                    t.revisionSeq = 1
                    return t
                },
                mutate: {
                    var t = $0; t.revisionSeq = 2; return t
                }
            ),
            Case(
                name: "createdVia",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1", status: "todo", autostart: false)
                    t.createdVia = "cli"
                    return t
                },
                mutate: {
                    var t = $0; t.createdVia = "engine_auto"; return t
                }
            ),
            Case(
                name: "hasInProgressRevision",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1")
                    t.hasInProgressRevision = false
                    return t
                },
                mutate: {
                    var t = $0; t.hasInProgressRevision = true; return t
                }
            ),
            Case(
                name: "inRevisionBlockedOnly",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1")
                    t.inRevisionBlockedOnly = false
                    return t
                },
                mutate: {
                    var t = $0; t.inRevisionBlockedOnly = true; return t
                }
            ),
            Case(
                name: "inProgressRevisionStatus",
                context: review,
                base: {
                    var t = Self.makeTask(id: "task_1", status: "in_review")
                    t.prURL = "https://github.com/brianduff/isse/pull/260"
                    t.hasInProgressRevision = true
                    t.inProgressRevisionStatus = nil
                    return t
                },
                mutate: {
                    var t = $0
                    t.inProgressRevisionStatus = StatusReasonSummary(
                        tone: "pending",
                        summary: "Waiting for isse#259 to merge (dependency)"
                    )
                    return t
                }
            ),
            Case(
                name: "blockedStatusSummary",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1", status: "blocked")
                    t.blockedStatusSummary = nil
                    return t
                },
                mutate: {
                    var t = $0
                    t.blockedStatusSummary = StatusReasonSummary(
                        tone: "pending",
                        summary: "Waiting for isse#259 to merge (dependency)"
                    )
                    return t
                }
            ),
            Case(
                name: "hasInProgressCiFixRevision",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1")
                    t.hasInProgressCiFixRevision = false
                    return t
                },
                mutate: {
                    var t = $0; t.hasInProgressCiFixRevision = true; return t
                }
            ),
            Case(
                name: "ciContinuation",
                context: backlog,
                base: {
                    Self.makeTask(id: "task_1")
                },
                mutate: {
                    var t = $0; t.ciContinuation = "waiting"; return t
                }
            ),
            Case(
                name: "hasAttachments",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1")
                    t.hasAttachments = false
                    return t
                },
                mutate: {
                    var t = $0; t.hasAttachments = true; return t
                }
            ),
            Case(
                name: "sourceAutomationId",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1")
                    t.sourceAutomationId = nil
                    return t
                },
                mutate: {
                    var t = $0; t.sourceAutomationId = "auto_1"; return t
                }
            ),
            Case(
                name: "autostart",
                context: doing,
                base: { Self.makeTask(id: "task_1", status: "todo", autostart: false) },
                mutate: { _ in Self.makeTask(id: "task_1", status: "todo", autostart: true) }
            ),
            Case(
                name: "blockedReason",
                context: review,
                base: {
                    var t = Self.makeTask(id: "task_1", status: "blocked")
                    t.blockedReason = "dependency"
                    return t
                },
                mutate: {
                    var t = $0; t.blockedReason = "review_feedback"; return t
                }
            ),
            Case(
                name: "blockedDetail",
                context: review,
                base: {
                    var t = Self.makeTask(id: "task_1", status: "blocked")
                    t.blockedReason = "dependency"
                    t.blockedDetail = nil
                    return t
                },
                mutate: {
                    var t = $0; t.blockedDetail = "waiting on parent PR"; return t
                }
            ),
            Case(
                name: "operatorQuestion",
                context: review,
                base: {
                    var t = Self.makeTask(id: "task_1", status: "blocked")
                    t.blockedReason = "awaiting_operator_answer"
                    t.reviewSection = .needsAttention
                    t.operatorQuestion = OperatorQuestion(
                        id: "oq_1", text: "Approve the bypass?", answerType: .yesNo,
                        explanation: "why", askedAt: "1791158400", executionID: "exec_1"
                    )
                    return t
                },
                mutate: {
                    var t = $0
                    t.operatorQuestion = OperatorQuestion(
                        id: "oq_1", text: "Approve a different bypass?", answerType: .yesNo,
                        explanation: "why", askedAt: "1791158400", executionID: "exec_1"
                    )
                    return t
                }
            ),
            Case(
                name: "aiReviewing",
                context: doing,
                base: {
                    var t = Self.makeTask(id: "task_1", status: "active")
                    t.aiReviewing = false
                    return t
                },
                mutate: {
                    var t = $0; t.aiReviewing = true; return t
                }
            ),
            Case(
                name: "aiReviewStage",
                context: doing,
                base: {
                    var t = Self.makeTask(id: "task_1", status: "active")
                    t.aiReviewing = true
                    t.aiReviewStage = "reviewers"
                    return t
                },
                mutate: {
                    var t = $0; t.aiReviewStage = "consolidation"; return t
                }
            ),
            Case(
                name: "aiReviewBadge",
                context: review,
                base: { Self.makeTask(id: "task_1", status: "in_review", prURL: "https://github.com/example/repo/pull/42") },
                mutate: {
                    var t = $0
                    t.aiReviewBadge = AIReviewBadgePresentation(
                        label: "AI reviewing…", systemImage: "brain", tooltip: "Review running"
                    )
                    return t
                }
            ),
            Case(
                name: "aiReviewState",
                context: review,
                base: {
                    var t = Self.makeTask(id: "task_1", prURL: "https://github.com/example/repo/pull/42")
                    t.aiReviewState = nil
                    return t
                },
                mutate: {
                    var t = $0; t.aiReviewState = "reviewing"; return t
                }
            ),
            Case(
                name: "aiReviewFindingsRevisionId",
                context: review,
                base: {
                    var t = Self.makeTask(id: "task_1", prURL: "https://github.com/example/repo/pull/42")
                    t.aiReviewState = "reviewed_with_findings"
                    t.aiReviewFindingsRevisionId = nil
                    return t
                },
                mutate: {
                    var t = $0; t.aiReviewFindingsRevisionId = "task_followup_1"; return t
                }
            ),
            Case(
                name: "lastReviewedSha",
                context: review,
                base: {
                    var t = Self.makeTask(id: "task_1", prURL: "https://github.com/example/repo/pull/42")
                    t.aiReviewState = "not_reviewed"
                    t.lastReviewedSha = nil
                    return t
                },
                mutate: {
                    var t = $0; t.lastReviewedSha = "abcdef1234567890"; return t
                }
            ),
            Case(
                name: "ciRequiredState",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                    t.ciRequiredState = "success"
                    return t
                },
                mutate: {
                    var t = $0; t.ciRequiredState = "fail"; return t
                }
            ),
            Case(
                name: "ciRequiredDetail",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                    t.ciRequiredState = "fail"
                    t.ciRequiredDetail = nil
                    return t
                },
                mutate: {
                    var t = $0
                    t.ciRequiredDetail = "[{\"name\":\"test\",\"conclusion\":\"failure\"}]"
                    return t
                }
            ),
            Case(
                name: "ciFailureClassifications",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                    t.ciRequiredState = "fail"
                    return t
                },
                mutate: {
                    var t = $0
                    t.ciFailureClassifications = [
                        WorkCiFailureClassification(
                            id: "cfc_1",
                            checkName: "bazel-build-test",
                            buildId: "1",
                            jobId: "job-1",
                            host: "rascal",
                            verdict: "infra",
                            decision: "retried",
                            matchedSignature: "disk_full",
                            signalLabel: "disk full",
                            sameHostRetry: false,
                            refundedAttemptId: nil,
                            displaySummary: "Infrastructure failure on rascal (disk full): retried, no attempt used"
                        ),
                    ]
                    return t
                }
            ),
            Case(
                name: "reviewRequiredState",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                    t.reviewRequiredState = "required"
                    return t
                },
                mutate: {
                    var t = $0; t.reviewRequiredState = "approved"; return t
                }
            ),
            Case(
                name: "reviewRequiredDetail",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                    t.reviewRequiredState = "approved"
                    t.reviewRequiredDetail = nil
                    return t
                },
                mutate: {
                    var t = $0; t.reviewRequiredDetail = "[\"alice\"]"; return t
                }
            ),
            Case(
                name: "reviewGuideEligible",
                context: review,
                base: {
                    Self.makeTask(id: "task_1", status: "in_review", prURL: "https://github.com/x/y/pull/3")
                },
                mutate: { var t = $0; t.reviewGuideEligible = true; return t }
            ),
            Case(
                name: "reviewGuideSkipReason",
                context: review,
                base: {
                    Self.makeTask(id: "task_1", status: "in_review", prURL: "https://github.com/x/y/pull/3")
                },
                mutate: { var t = $0; t.reviewGuideSkipReason = "Automatic guides skip documents."; return t }
            ),
            Case(
                name: "reviewGuideLifecycle",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                    t.reviewGuideLifecycle = "queued"
                    return t
                },
                mutate: {
                    var t = $0; t.reviewGuideLifecycle = "ready"; return t
                }
            ),
            Case(
                name: "reviewGuideReadableVersionId",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                    t.reviewGuideLifecycle = "ready"
                    t.reviewGuideReadableVersionId = nil
                    return t
                },
                mutate: {
                    var t = $0; t.reviewGuideReadableVersionId = "prgv_1"; return t
                }
            ),
            Case(
                name: "reviewGuideStaleSource",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                    t.reviewGuideLifecycle = "failed"
                    t.reviewGuideReadableVersionId = "prgv_1"
                    t.reviewGuideStaleSource = false
                    return t
                },
                mutate: {
                    var t = $0; t.reviewGuideStaleSource = true; return t
                }
            ),
            Case(
                name: "reviewGuideError",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                    t.reviewGuideLifecycle = "failed"
                    t.reviewGuideError = "hook trust refused"
                    return t
                },
                mutate: {
                    var t = $0; t.reviewGuideError = "pane spawn failed"; return t
                }
            ),
            Case(
                name: "reviewGuideSkipReason",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                    t.reviewGuideReadableVersionId = nil
                    t.reviewGuideSkipReason = nil
                    return t
                },
                mutate: {
                    var t = $0; t.reviewGuideSkipReason = "No guide: doc-only PR"; return t
                }
            ),
            Case(
                name: "mergeQueueState",
                context: done,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/4"
                    )
                    t.mergeQueueState = "queued"
                    return t
                },
                mutate: {
                    var t = $0; t.mergeQueueState = "auto_merge_enabled"; return t
                }
            ),
            Case(
                name: "mergeQueueDetail",
                context: done,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/4"
                    )
                    t.mergeQueueState = "queued"
                    t.mergeQueueDetail = "{\"position\":1}"
                    return t
                },
                mutate: {
                    var t = $0; t.mergeQueueDetail = "{\"position\":2}"; return t
                }
            ),
            Case(
                name: "mergeIntent",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/4"
                    )
                    t.mergePopoverStatus = WorkMergePopoverStatus(summary: "Merge: requested", detail: "Waiting.", tone: "progress")
                    t.mergeIntent = WorkMergeIntent(status: "active")
                    return t
                },
                mutate: {
                    var t = $0
                    t.mergeIntent = WorkMergeIntent(status: "active", detail: "Waiting.", retryAt: 1_791_158_400)
                    return t
                }
            ),
            Case(
                name: "mergePopoverStatus",
                context: review,
                base: { Self.makeTask(id: "task_1", status: "in_review", prURL: "https://github.com/x/y/pull/4") },
                mutate: {
                    var t = $0
                    t.mergePopoverStatus = WorkMergePopoverStatus(
                        summary: "Merge: resolving conflicts", detail: "Boss is fixing the conflict.", tone: "progress"
                    )
                    return t
                }
            ),
            Case(
                name: "fileCountAllowance",
                context: review,
                base: {
                    var t = Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/4"
                    )
                    t.mergePopoverStatus = WorkMergePopoverStatus(summary: "Merge: requested", detail: "Waiting.", tone: "progress")
                    t.fileCountAllowance = WorkFileCountAllowance(
                        files: 33, limit: 30, executionId: "exec_allowance",
                        recordedAt: "2026-12-06T17:30:00Z",
                        summary: "33 / 30 files: within small-overage allowance"
                    )
                    return t
                },
                mutate: {
                    var t = $0
                    t.fileCountAllowance?.summary = "32 / 30 files: within small-overage allowance"
                    return t
                }
            ),
            Case(
                name: "mergeBlockingState",
                context: review,
                base: {
                    Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/4"
                    )
                },
                mutate: {
                    var t = $0
                    t.mergeBlockingState = WorkMergeBlockingState(
                        kind: "conflict",
                        badgeLabel: "Conflict",
                        statusLine: "Pull request has merge conflicts",
                        tooltip: "This pull request has merge conflicts with its base branch."
                    )
                    return t
                }
            ),
            Case(
                name: "conflictResolutionDeferred",
                context: backlog,
                base: { Self.makeTask(id: "task_1") },
                mutate: {
                    var t = $0; t.conflictResolutionDeferred = true; return t
                }
            ),
            Case(
                name: "prMergeableState",
                context: backlog,
                base: {
                    var t = Self.makeTask(id: "task_1")
                    t.prMergeableState = "mergeable"
                    return t
                },
                mutate: {
                    var t = $0; t.prMergeableState = "conflicting"; return t
                }
            ),
            Case(
                name: "reviewCardSummary",
                context: review,
                base: { Self.makeTask(id: "task_1", status: "in_review", prURL: "https://github.com/x/y/pull/3") },
                mutate: {
                    var t = $0; t.reviewCardSummary = "Review before merging: check changes in 5 files"; return t
                }
            ),
            Case(
                name: "reviewBlockedReason",
                context: review,
                base: {
                    Self.makeTask(
                        id: "task_1",
                        status: "in_review",
                        prURL: "https://github.com/x/y/pull/3"
                    )
                },
                mutate: {
                    var t = $0; t.reviewBlockedReason = "Needs you: merge conflict with main"; return t
                }
            ),
            Case(
                name: "originPrNumber",
                context: WorkCardSnapshotContext(
                    column: .backlog,
                    productRepoURL: "git@github.com:spinyfin/mono.git"
                ),
                base: {
                    var t = Self.makeTask(id: "task_1")
                    t.originTaskShortId = 9
                    return t
                },
                mutate: {
                    var t = $0; t.originPrNumber = 5313; return t
                }
            ),
        ]

        XCTAssertEqual(
            Set(cases.map(\.name)),
            Self.renderedWorkTaskFieldNames,
            "per-field rendered cases must match renderedWorkTaskFieldNames exactly"
        )

        for c in cases {
            let baseTask = c.base()
            let otherTask = c.mutate(baseTask)
            let a = WorkCardSnapshot.build(task: baseTask, context: c.context)
            let b = WorkCardSnapshot.build(task: otherTask, context: c.context)
            XCTAssertNotEqual(
                a,
                b,
                "rendered field \(c.name) must participate in snapshot equality"
            )
        }
    }

    func testNonBlockingReviewerActivityPreservesReviewCardSnapshot() {
        var task = Self.makeTask(id: "review-card", status: "in_review", prURL: "https://github.com/x/y/pull/4")
        task.ciRequiredState = "fail"
        task.aiReviewState = "review_not_required"
        task.hasInProgressRevision = true
        task.inProgressRevisionStatus = StatusReasonSummary(tone: "attention", summary: "Revision needs a decision", nextActor: "human")
        let context = WorkCardSnapshotContext(column: .review)
        let original = WorkCardSnapshot.build(task: task, context: context)
        for activity in ["queued", "evaluating"] {
            task.backgroundReviewState = activity
            XCTAssertEqual(WorkCardSnapshot.build(task: task, context: context), original,
                           "Non-blocking \(activity) activity must preserve the card and its owner actions")
        }
    }

    // MARK: - Helpers

    private static func makeTask(
        id: String = "task_\(UUID().uuidString)",
        productID: String = "prod_test",
        projectID: String? = nil,
        kind: String = "chore",
        name: String = "Test work",
        status: String = "todo",
        priority: String = "medium",
        prURL: String? = nil,
        autostart: Bool = false,
        createdAt: String = "2026-05-14T00:00:00Z",
        updatedAt: String = "2026-05-14T00:00:00Z",
        deletedAt: String? = nil
    ) -> WorkTask {
        var task = WorkTask(
            id: id,
            productID: productID,
            projectID: projectID,
            kind: kind,
            name: name,
            description: "",
            status: status,
            priority: priority,
            ordinal: nil,
            prURL: prURL,
            deletedAt: deletedAt,
            createdAt: createdAt,
            updatedAt: updatedAt
        )
        task.autostart = autostart
        return task
    }
}
