import XCTest
@testable import Boss

/// Unit tests for `WorkCardSnapshot` (design entry 4) and
/// `WorkBoardCardView`'s snapshot-derived `Equatable` (entry 5 of
/// `boss-ui-performance-improvements.md`). Exhaustive equality coverage:
/// non-rendered `WorkTask` fields preserve snapshot equality; every rendered
/// field flips it; Mirror classification fails when `WorkTask` gains a field
/// that is not listed here. Card-view `==` tracks the snapshot (including
/// board style) and ignores closures.
///
/// Gate:
/// 1. Two `WorkTask`s that differ only in non-rendered fields produce
///    equal snapshots.
/// 2. Every `WorkTask` stored property is classified as rendered or
///    non-rendered — Mirror reflection fails the suite if a new field is
///    added to `WorkTask` without updating the classification.
/// 3. Every rendered field participates in snapshot equality (mutating it
///    alone flips `==`), so a field that is later rendered by the card but
///    omitted from the snapshot builder is forced into the classification
///    list and must grow a mutation case here.
/// 4. `WorkBoardCardView.==` follows the snapshot and ignores action
///    closures so `.equatable()` can skip unchanged card bodies.
@MainActor
final class WorkCardSnapshotTests: XCTestCase {

    func testDoingCardUsesEnginePersonaAndFallback() {
        var live = Self.makeLiveState(liveStatus: nil)
        let names: [String?] = ["Worf", "Ensign 41", "Data (Remote)", "", nil]
        for name in names {
            live.name = name
            let snapshot = WorkCardSnapshot.build(
                task: Self.makeTask(status: "active"),
                context: WorkCardSnapshotContext(column: .doing, liveState: live)
            )
            let slice = snapshot
            let expected = (name == nil || name == "") ? "Worker \(live.runId)" : name
            XCTAssertEqual(slice.assignedWorkerName, expected)
            XCTAssertEqual(slice.assignedSlotId, live.slotId)
        }
    }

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
        "activeCIInfraClassifications",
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
        "parkedVia",
        // Origin and creation time show in the card popover, which reads the task.
        "createdAt",
        "provenance",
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

    // MARK: - Engine-stop notice

    func testAutoStopNoticeParsesTheWirePayloadAndNamesTheCause() throws {
        let notice = try XCTUnwrap(AutoStopNotice.parse([
            "audit_id": 41,
            "reason_code": "ghost_active_demoted",
            "detail": "item was active with no run ever started",
            "changed_at": "1799990000",
            "autostart_disabled": true,
            "execution_abandoned": true,
        ] as [String: Any]))
        XCTAssertEqual(notice.auditId, 41)
        XCTAssertEqual(notice.headline, "Engine stopped this — autostart off, queued run withdrawn")
        XCTAssertTrue(notice.summary.hasPrefix("Reason: ghost active demoted"), notice.summary)

        let abandonedOnly = AutoStopNotice(
            auditId: 1, reasonCode: "x", detail: nil, changedAt: "",
            autostartDisabled: false, executionAbandoned: true
        )
        XCTAssertEqual(abandonedOnly.headline, "Engine withdrew this item's queued run")
        let autostartOnly = AutoStopNotice(
            auditId: 1, reasonCode: "x", detail: nil, changedAt: "",
            autostartDisabled: true, executionAbandoned: false
        )
        XCTAssertEqual(autostartOnly.headline, "Engine turned off autostart")
    }

    func testAutoStopNoticeIsAbsentWhenTheEngineSendsNone() {
        XCTAssertNil(AutoStopNotice.parse(nil))
        XCTAssertNil(AutoStopNotice.parse(NSNull()))
        XCTAssertNil(AutoStopNotice.parse(["reason_code": "x"] as [String: Any]))
    }

    func testAcknowledgeAutoStopNoticeSendsTheAuditIdPatch() {
        let notice = AutoStopNotice(
            auditId: 41, reasonCode: "ghost_active_demoted", detail: nil, changedAt: "1799990000",
            autostartDisabled: true, executionAbandoned: false
        )
        let patch = notice.acknowledgePatch
        XCTAssertEqual(patch.count, 1)
        XCTAssertEqual((patch["acknowledge_auto_stop_through"] as? NSNumber)?.int64Value, 41)

        var task = Self.makeTask(id: "task_stop")
        task.autoStopNotice = notice
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.choresByProductID = ["prod_test": [task]]
        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }
        model.acknowledgeAutoStopNotice(for: task)

        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent.first?["type"] as? String, "update_work_item")
        XCTAssertEqual(sent.first?["id"] as? String, "task_stop")
        let sentPatch = sent.first?["patch"] as? [String: Any]
        XCTAssertEqual((sentPatch?["acknowledge_auto_stop_through"] as? NSNumber)?.int64Value, 41)
    }

    func testAutoStopBannerIsHiddenWhileDispatchFailedReasonIsSet() {
        var task = Self.makeTask(id: "task_stop")
        task.autoStopNotice = AutoStopNotice(
            auditId: 1, reasonCode: "x", detail: nil, changedAt: "",
            autostartDisabled: true, executionAbandoned: false
        )
        XCTAssertNotNil(AutoStopNotice.visibleNotice(on: task))
        task.dispatchFailedReason = "cube_workspace_lease_failed"
        XCTAssertNil(AutoStopNotice.visibleNotice(on: task))
        task.autoStopNotice = nil
        task.dispatchFailedReason = nil
        XCTAssertNil(AutoStopNotice.visibleNotice(on: task))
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
                name: "activeCIInfraClassifications",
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
                    t.activeCIInfraClassifications = [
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

    // MARK: - Spot checks retained from entry-4 landing (derived / badges)

    func testPriorityHighFlipsChipVisibility() {
        let low = Self.makeTask(id: "task_1", priority: "medium")
        let high = Self.makeTask(id: "task_1", priority: "high")
        let ctx = WorkCardSnapshotContext(column: .backlog)
        let lowSnap = WorkCardSnapshot.build(task: low, context: ctx)
        let highSnap = WorkCardSnapshot.build(task: high, context: ctx)
        XCTAssertFalse(lowSnap.showsHighPriorityChip)
        XCTAssertTrue(highSnap.showsHighPriorityChip)
        XCTAssertNotEqual(lowSnap, highSnap)
    }

    /// `critical` gets its own marker, distinct from the `H` chip: a
    /// critical card must never read as merely high, and a high card must
    /// never read as critical.
    func testPriorityCriticalShowsDistinctChip() {
        let high = Self.makeTask(id: "task_1", priority: "high")
        let critical = Self.makeTask(id: "task_1", priority: "critical")
        let ctx = WorkCardSnapshotContext(column: .backlog)
        let highSnap = WorkCardSnapshot.build(task: high, context: ctx)
        let criticalSnap = WorkCardSnapshot.build(task: critical, context: ctx)
        XCTAssertTrue(criticalSnap.showsCriticalPriorityChip)
        XCTAssertFalse(criticalSnap.showsHighPriorityChip)
        XCTAssertFalse(highSnap.showsCriticalPriorityChip)
        XCTAssertNotEqual(highSnap, criticalSnap)
        XCTAssertEqual(WorkPriority.parse("CRITICAL"), .critical)
        XCTAssertEqual(WorkPriority.critical.label, "Critical")
    }

    func testTagsChangeProducesHasTagChips() {
        var a = Self.makeTask(id: "task_1")
        a.tags = ["alpha"]
        let ctx = WorkCardSnapshotContext(column: .backlog)
        XCTAssertTrue(WorkCardSnapshot.build(task: a, context: ctx).hasTagChips)
    }

    // MARK: - Derived lane booleans

    func testIsDispatchPendingWhenTodoAutostart() {
        let task = Self.makeTask(status: "todo", autostart: true)
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .doing)
        )
        XCTAssertTrue(snap.isDispatchPending)
        XCTAssertEqual(snap.activityState, .dispatchPending)
        XCTAssertFalse(snap.isResolvingConflicts)
        XCTAssertFalse(snap.isRemediatingCI)
        XCTAssertFalse(snap.isAIReviewing)
    }

    func testIsResolvingConflictsInDoing() {
        var task = Self.makeTask(status: "blocked")
        task.blockedReason = "merge_conflict"
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .doing)
        )
        XCTAssertTrue(snap.isResolvingConflicts)
        XCTAssertTrue(snap.showsResolvingConflictsBadge)
        XCTAssertFalse(snap.showsBlockedLock)
        XCTAssertFalse(snap.showsBlockedChrome)
        XCTAssertNil(snap.blockedBadgeText)
    }

    func testIsResolvingConflictsFalseOutsideDoing() {
        var task = Self.makeTask(status: "blocked")
        task.blockedReason = "merge_conflict"
        // Review-phase blocked routes the card to Review, not Doing.
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review)
        )
        XCTAssertFalse(snap.isResolvingConflicts)
        XCTAssertTrue(snap.showsBlockedLock)
        XCTAssertEqual(snap.blockedBadgeText, "Merge Conflict")
        XCTAssertTrue(snap.showsBlockedChrome)
    }

    func testIsRemediatingCIInDoing() {
        var task = Self.makeTask(status: "blocked")
        task.blockedReason = "ci_failure"
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .doing)
        )
        XCTAssertTrue(snap.isRemediatingCI)
        XCTAssertTrue(snap.showsResolvingCIBadge)
        XCTAssertFalse(snap.showsResolvingConflictsBadge)
        XCTAssertFalse(snap.showsBlockedLock)
    }

    func testIsAIReviewingInDoing() {
        var task = Self.makeTask(status: "active")
        task.aiReviewing = true
        task.aiReviewState = "reviewing"
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .doing)
        )
        XCTAssertTrue(snap.isAIReviewing)
        XCTAssertNil(snap.aiReviewState)
    }

    /// The Doing card words a consolidating review differently from the
    /// parallel reviewers, from the engine-reported stage alone.
    func testDoingCardCaptionFollowsEngineReviewStage() {
        func caption(stage: String?) -> AgentActivityState? {
            var task = Self.makeTask(status: "active")
            task.aiReviewing = true
            task.aiReviewStage = stage
            return WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .doing)).activityState
        }
        XCTAssertEqual(caption(stage: "reviewers"), .waiting(reason: "AI review in progress"))
        XCTAssertEqual(caption(stage: "consolidation"), .waiting(reason: "Consolidating review findings"))
    }

    func testIsAIReviewingFalseOutsideDoing() {
        var task = Self.makeTask(status: "active")
        task.aiReviewing = true
        task.aiReviewState = "reviewing"
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog)
        )
        // Both the badge and live activity respect their lane visibility.
        XCTAssertFalse(snap.isAIReviewing)
        XCTAssertNil(snap.aiReviewState)
        XCTAssertNil(snap.activityState)
    }

    /// A cycle root stays `in_review` (Review lane) while an automated
    /// review pass runs against it — `start_execution_run` and
    /// `request_pr_review_in_tx` deliberately never pull it back to
    /// `active` for this. The Review-lane card must still surface that a
    /// pass is running via the Review-only badge.
    func testAIReviewStateBadgeVisibleOnReviewLaneCard() {
        var task = Self.makeTask(status: "in_review", prURL: "https://github.com/spinyfin/mono/pull/1")
        task.aiReviewing = true
        task.aiReviewState = "reviewing"
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review)
        )
        XCTAssertEqual(snap.aiReviewState, "reviewing")
    }

    // MARK: - Per-badge visibility

    func testCIAutoFixedHiddenWhenFailureChipPresent() {
        let task = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/9")
        let badge = CiFailureBadge(state: .inFlight, attemptsUsed: 1, budget: 3)
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .review,
                showsCIAutoFixedBadge: true,
                ciFailureBadge: badge
            )
        )
        XCTAssertFalse(snap.statuses.first { $0.id == .ci }!.detail.contains("automatically fixed"))
        XCTAssertTrue(snap.showsCIFailureChip)
    }

    func testShowsEffortAndReasoningChips() {
        var task = Self.makeTask()
        task.effortLevel = "large"
        task.reasoning = "investigation"
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertTrue(snap.showsEffortChip)
        XCTAssertTrue(snap.showsReasoningChip)
    }

    func testShowsPlannerStagedBadge() {
        var task = Self.makeTask(status: "todo", autostart: false)
        task.createdVia = "engine_auto"
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertTrue(snap.showsPlannerStagedBadge)
        XCTAssertTrue(task.isPlannerStaged)
    }

    func testShowsAutomationBadge() {
        var task = Self.makeTask()
        task.sourceAutomationId = "auto_1"
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertTrue(snap.showsAutomationBadge)
    }

    func testShowsDeferredBadge() {
        var task = Self.makeTask()
        task.deferred = true
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertTrue(snap.showsDeferredBadge)
        XCTAssertTrue(snap.deferred)
    }

    func testProjectBadgeVisibility() {
        let task = Self.makeTask(id: "task_1")
        let withProject = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog, projectName: "Ship It")
        )
        let without = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog, projectName: nil)
        )
        let empty = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog, projectName: "")
        )
        XCTAssertTrue(withProject.showsProjectBadge)
        XCTAssertFalse(without.showsProjectBadge)
        XCTAssertFalse(empty.showsProjectBadge)
    }

    func testContextSelectionAndFrontierParticipateInEquality() {
        let task = Self.makeTask()
        let a = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog, isSelected: false)
        )
        let b = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog, isSelected: true)
        )
        let c = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .backlog,
                isSelected: false,
                isFrontierHighlighted: true
            )
        )
        XCTAssertNotEqual(a, b)
        XCTAssertNotEqual(a, c)
        XCTAssertTrue(b.isSelected)
        XCTAssertTrue(c.isFrontierHighlighted)
    }

    // MARK: - CI / review / merge queue gating by column

    func testCIAndReviewStateGatedToReviewLane() {
        var task = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/3")
        task.ciRequiredState = "success"
        task.ciRequiredDetail = "[]"
        task.reviewRequiredState = "approved"
        task.reviewRequiredDetail = "[\"alice\"]"
        task.prMergeableState = "mergeable"

        let review = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review)
        )
        XCTAssertEqual(review.ciRequiredState, "success")
        XCTAssertEqual(review.reviewRequiredState, "approved")
        XCTAssertTrue(review.hasPRRow)
        XCTAssertTrue(review.hasReviewRow)
        XCTAssertEqual(review.prMergeableState, "mergeable")

        let backlog = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertNil(backlog.ciRequiredState)
        XCTAssertNil(backlog.reviewRequiredState)
        XCTAssertFalse(backlog.hasReviewRow)
        // prMergeableState is unconditional (mono#2366).
        XCTAssertEqual(backlog.prMergeableState, "mergeable")
    }

    /// Mirrors `testCIAndReviewStateGatedToReviewLane`: the review-guide
    /// badge is Review-lane only on the card (design: "It appears in
    /// Review for cards with a bound PR"); task detail/popover reads the
    /// raw `WorkTask` fields directly instead of through the snapshot, so
    /// the affordance stays reachable once the card leaves Review.
    func testReviewGuidePresentationGatedToReviewLane() {
        var task = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/3")
        task.reviewGuideLifecycle = "ready"
        task.reviewGuideReadableVersionId = "prgv_1"

        let review = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(review.reviewGuidePresentation?.kind, .ready)

        let done = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .done))
        XCTAssertNil(done.reviewGuidePresentation)
    }

    /// `WorkTask.isMergeWhenReadyEligible` is the single shared predicate
    /// both the card's snapshot builder (`showsMergeWhenReady`) and
    /// `ReviewGuideViewerHeader` gate the Merge When Ready control on. A
    /// task only routed into the Review column because it is `blocked` on
    /// `ci_failure` / `ci_failure_exhausted` is eligible (Merge rebases a
    /// behind-base branch). Other review-phase blocks must not be eligible,
    /// even though their `boardColumn` is `.review`.
    func testIsMergeWhenReadyEligibleMatchesCardGate() {
        let eligible = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/3")
        XCTAssertEqual(eligible.boardColumn, .review)
        XCTAssertTrue(eligible.isMergeWhenReadyEligible)

        var blockedOnCIFailure = Self.makeTask(status: "blocked", prURL: "https://github.com/x/y/pull/3")
        blockedOnCIFailure.blockedReason = "ci_failure"
        XCTAssertEqual(blockedOnCIFailure.boardColumn, .review, "blocked-for-review-reason routes into Review")
        XCTAssertTrue(
            blockedOnCIFailure.isMergeWhenReadyEligible,
            "CI-blocked Review cards must offer Merge so the engine can rebase a behind-base branch"
        )

        var blockedOnCIFailureExhausted = Self.makeTask(status: "blocked", prURL: "https://github.com/x/y/pull/3")
        blockedOnCIFailureExhausted.blockedReason = "ci_failure_exhausted"
        XCTAssertTrue(blockedOnCIFailureExhausted.isMergeWhenReadyEligible)

        var blockedOnMergeConflict = Self.makeTask(status: "blocked", prURL: "https://github.com/x/y/pull/3")
        blockedOnMergeConflict.blockedReason = "merge_conflict"
        blockedOnMergeConflict.prMergeableState = "conflicting"
        XCTAssertTrue(
            blockedOnMergeConflict.isMergeWhenReadyEligible,
            "Merge-conflict-blocked Review cards must offer Merge so the owner can retry conflict repair"
        )

        var blockedOnMergeConflictAlreadyMergeable = blockedOnMergeConflict
        blockedOnMergeConflictAlreadyMergeable.prMergeableState = "mergeable"
        XCTAssertFalse(blockedOnMergeConflictAlreadyMergeable.isMergeWhenReadyEligible)

        // Paused conflict resolution uses the explicit retry_conflict_fix flag,
        // and resolving conflicts preserves running_revision_id for popover linking.
        let handlers = WorkMergeActionHandlers(requestMerge: {})
        var pausedCard = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/3")
        pausedCard.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: paused",
            "detail": "Automatic conflict resolution paused.\nRequest merge to retry the conflict fix.",
            "tone": "attention", "next_actor": "human", "next_step": "Waiting on you.", "action": "request_merge",
            "retry_conflict_fix": true,
        ])
        let pausedStatus = WorkCardStatus.build(task: pausedCard, context: WorkCardSnapshotContext(column: .review))
            .first { $0.id == .merge }!
        XCTAssertTrue(pausedStatus.retryConflictFix)
        XCTAssertEqual(
            WorkCardMergeNextStep.offeredButton(status: pausedStatus, handlers: handlers)?.title,
            "Merge (retries the conflict fix)"
        )

        // A standing request holds that card in Merging with nothing queued,
        // so the popover's retry still needs a handler there.
        var heldCard = pausedCard
        XCTAssertFalse(heldCard.offersMergeRetryInMerging)
        heldCard.mergeQueueState = "merge_requested"
        XCTAssertTrue(heldCard.offersMergeRetryInMerging)
        heldCard.mergeQueueState = "queued"
        XCTAssertFalse(heldCard.offersMergeRetryInMerging)

        var resolvingCard = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/3")
        resolvingCard.hasInProgressRevision = false
        resolvingCard.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: resolving conflicts",
            "detail": "Boss is fixing the merge conflict (Resolve conflict is running).",
            "tone": "progress", "next_actor": "boss", "next_step": "Waiting on Boss. Nothing is needed from you.",
            "running_revision_id": "rev-conflict-42",
        ])
        let resolvingStatus = WorkCardStatus.build(task: resolvingCard, context: WorkCardSnapshotContext(column: .review))
            .first { $0.id == .merge }!
        XCTAssertEqual(resolvingStatus.runningRevisionID, "rev-conflict-42")
        XCTAssertNil(resolvingStatus.mergeAction)
        var opened: String?
        let runningHandlers = WorkMergeActionHandlers(
            openRevision: { opened = "most-recent" },
            openRunningRevision: { opened = "rev-conflict-42" }
        )
        let showRunning = WorkCardStatusPopoverContent.showRunningRevisionAction(
            status: resolvingStatus, handlers: runningHandlers
        )
        XCTAssertNotNil(showRunning)
        showRunning?()
        XCTAssertEqual(opened, "rev-conflict-42")
        XCTAssertNil(WorkCardStatusPopoverContent.showRunningRevisionAction(
            status: resolvingStatus, handlers: WorkMergeActionHandlers(openRevision: {})
        ))

        var blockedOnReviewFeedback = Self.makeTask(status: "blocked", prURL: "https://github.com/x/y/pull/3")
        blockedOnReviewFeedback.blockedReason = "review_feedback"
        XCTAssertFalse(blockedOnReviewFeedback.isMergeWhenReadyEligible)

        let noPRURL = Self.makeTask(status: "in_review", prURL: nil)
        XCTAssertFalse(noPRURL.isMergeWhenReadyEligible)

        var alreadyQueued = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/3")
        alreadyQueued.mergeQueueState = "queued"
        XCTAssertFalse(alreadyQueued.isMergeWhenReadyEligible)

        var ciBlockedAlreadyQueued = Self.makeTask(status: "blocked", prURL: "https://github.com/x/y/pull/3")
        ciBlockedAlreadyQueued.blockedReason = "ci_failure"
        ciBlockedAlreadyQueued.mergeQueueState = "queued"
        XCTAssertFalse(ciBlockedAlreadyQueued.isMergeWhenReadyEligible)
    }

    /// `workCardSnapshot` gates Merge When Ready on the *effective* column
    /// (optimistic drag included), not only `task.boardColumn`. An
    /// `in_review` task still reports `.review` on the model while a drag
    /// to Doing is in flight; the snapshot built for `.doing` must hide
    /// the control so confirming it cannot fire `merge_when_ready`.
    func testWorkCardSnapshotHidesMergeWhenReadyWhenEffectiveColumnIsNotReview() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let task = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/3")
        XCTAssertTrue(task.isMergeWhenReadyEligible)
        XCTAssertEqual(task.boardColumn, .review)

        let dragged = model.workCardSnapshot(
            for: task,
            column: .doing,
            isSelected: false,
            isFrontierHighlighted: false,
            boardStyle: .productDefault,
            liveState: nil
        )
        XCTAssertFalse(dragged.showsMergeWhenReady)

        let review = model.workCardSnapshot(
            for: task,
            column: .review,
            isSelected: false,
            isFrontierHighlighted: false,
            boardStyle: .productDefault,
            liveState: nil
        )
        XCTAssertTrue(review.showsMergeWhenReady)
    }

    /// The design requires distinguishing source staleness (the PR's head
    /// actually moved) from a same-comparison prompt/prose retry failure —
    /// only the former earns "covers an older revision" wording.
    func testReviewGuideCardPresentationDistinguishesStaleSourceOnRefreshFailed() {
        let sameComparisonRetryFailure = ReviewGuideCardPresentation.from(
            lifecycle: "failed",
            readableVersionId: "prgv_1",
            staleSource: false
        )
        XCTAssertEqual(sameComparisonRetryFailure?.kind, .refreshFailed)
        XCTAssertEqual(sameComparisonRetryFailure?.tooltip, "Explanation refresh failed. Retry?")

        let staleSourceFailure = ReviewGuideCardPresentation.from(
            lifecycle: "failed",
            readableVersionId: "prgv_1",
            staleSource: true
        )
        XCTAssertEqual(staleSourceFailure?.kind, .refreshFailed)
        XCTAssertTrue(staleSourceFailure?.tooltip.contains("older revision") ?? false)
    }

    /// The five brief states from the design's "Review card and viewer"
    /// table, all mechanically derivable from `reviewGuideLifecycle` +
    /// whether a readable version already exists.
    func testReviewGuideCardPresentationStates() {
        XCTAssertNil(ReviewGuideCardPresentation.from(lifecycle: nil, readableVersionId: nil))
        XCTAssertNil(ReviewGuideCardPresentation.from(lifecycle: "idle", readableVersionId: nil))

        let generating = ReviewGuideCardPresentation.from(lifecycle: "queued", readableVersionId: nil)
        XCTAssertEqual(generating?.kind, .generating)
        XCTAssertFalse(generating?.showsDocumentButton ?? true)
        XCTAssertTrue(generating?.showsProgress ?? false)
        XCTAssertFalse(generating?.showsRetry ?? true)

        let refreshing = ReviewGuideCardPresentation.from(lifecycle: "queued", readableVersionId: "prgv_1")
        XCTAssertEqual(refreshing?.kind, .refreshing)
        XCTAssertTrue(refreshing?.showsDocumentButton ?? false)
        XCTAssertTrue(refreshing?.showsProgress ?? false)
        XCTAssertFalse(refreshing?.showsRetry ?? true)

        let ready = ReviewGuideCardPresentation.from(lifecycle: "ready", readableVersionId: "prgv_1")
        XCTAssertEqual(ready?.kind, .ready)
        XCTAssertTrue(ready?.showsDocumentButton ?? false)
        XCTAssertFalse(ready?.showsProgress ?? true)
        XCTAssertFalse(ready?.showsRetry ?? true)

        let failed = ReviewGuideCardPresentation.from(lifecycle: "failed", readableVersionId: nil)
        XCTAssertEqual(failed?.kind, .failed)
        XCTAssertFalse(failed?.showsDocumentButton ?? true)
        XCTAssertFalse(failed?.showsProgress ?? true)
        XCTAssertTrue(failed?.showsRetry ?? false)

        let refreshFailed = ReviewGuideCardPresentation.from(lifecycle: "failed", readableVersionId: "prgv_1")
        XCTAssertEqual(refreshFailed?.kind, .refreshFailed)
        XCTAssertTrue(refreshFailed?.showsDocumentButton ?? false)
        XCTAssertFalse(refreshFailed?.showsProgress ?? true)
        XCTAssertTrue(refreshFailed?.showsRetry ?? false)
    }

    /// Pre-snapshot gate was `task.prURL != nil` (not non-empty). Empty
    /// string still reserves the review-indicator row when review state
    /// is present; the PR link row (`hasPRRow`) stays suppressed.
    func testHasReviewRowAllowsEmptyPRURL() {
        var emptyURL = Self.makeTask(status: "in_review", prURL: "")
        emptyURL.reviewRequiredState = "approved"
        let emptySnap = WorkCardSnapshot.build(
            task: emptyURL,
            context: WorkCardSnapshotContext(column: .review)
        )
        XCTAssertTrue(emptySnap.hasReviewRow)
        XCTAssertFalse(emptySnap.hasPRRow)

        var nilURL = Self.makeTask(status: "in_review", prURL: nil)
        nilURL.reviewRequiredState = "approved"
        let nilSnap = WorkCardSnapshot.build(
            task: nilURL,
            context: WorkCardSnapshotContext(column: .review)
        )
        XCTAssertFalse(nilSnap.hasReviewRow)
        XCTAssertFalse(nilSnap.hasPRRow)
    }

    /// Board style is an equatable input so `.equatable()` re-evaluates
    /// card chrome when the user flips `boss.kanban.boardStyle`.
    func testBoardStyleParticipatesInEquality() {
        let task = Self.makeTask()
        let classic = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog, boardStyle: .classic)
        )
        let airy = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog, boardStyle: .airy)
        )
        XCTAssertEqual(classic.boardStyle, .classic)
        XCTAssertEqual(airy.boardStyle, .airy)
        XCTAssertNotEqual(classic, airy)
    }

    /// Gating prereq *rows* are not stored on the snapshot — only the
    /// precomputed tooltip participates in equality. Prereq-id churn
    /// with an identical tooltip must not force body re-eval.
    func testGatingPrereqIDsDoNotAffectEqualityWhenTooltipMatches() {
        let task = Self.makeTask(status: "blocked")
        let rowA = WorkDependencyRow(
            id: "prereq_a",
            title: "Phase 1",
            status: "todo",
            kind: .task
        )
        let rowB = WorkDependencyRow(
            id: "prereq_b",
            title: "Phase 1",
            status: "todo",
            kind: .task
        )
        let a = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .backlog,
                isAutoBlocked: true,
                gatingPrereqs: [rowA]
            )
        )
        let b = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .backlog,
                isAutoBlocked: true,
                gatingPrereqs: [rowB]
            )
        )
        XCTAssertEqual(a.autoBlockTooltip, b.autoBlockTooltip)
        XCTAssertEqual(a, b)
    }

    func testMergeQueueStateOnlyWhenInMergingSection() {
        var task = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/4")
        task.mergeQueueState = "queued"
        task.mergeQueueDetail = "{\"position\":1}"
        XCTAssertTrue(task.isInMergingSection)

        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .done)
        )
        XCTAssertEqual(snap.mergeQueueState, "queued")
        XCTAssertEqual(snap.mergeQueueDetail, "{\"position\":1}")

        task.mergeQueueState = nil
        task.mergeQueueDetail = nil
        let review = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review)
        )
        XCTAssertNil(review.mergeQueueState)
    }

    func testEngineMergeProgressAndFailureAreVisibleOnTheCard() {
        var task = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/4")
        task.mergeQueueState = "resolving_conflicts"
        task.mergeQueueDetail = #"{"status_label":"Resolving conflicts with main…"}"#
        task.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: resolving conflicts", detail: "Resolving conflicts with main…", tone: "progress"
        )
        let merging = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .done))
        XCTAssertTrue(task.isInMergingSection)
        XCTAssertNil(merging.liveStatus)
        XCTAssertEqual(merging.statuses.first { $0.id == .merge }?.tone, .progress)
        XCTAssertTrue(merging.statuses.first { $0.id == .merge }?.detail.contains("Resolving conflicts with main…") == true)
        task.mergeQueueState = nil
        task.mergeQueueDetail = #"{"status_label":"Merge paused: Conflict resolution needs a revision"}"#
        task.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: paused", detail: "Merge paused: Conflict resolution needs a revision", tone: "attention"
        )
        let stopped = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        XCTAssertFalse(task.isInMergingSection)
        XCTAssertNil(stopped.liveStatus)
        XCTAssertTrue(stopped.statuses.first { $0.id == .merge }?.detail.contains("Merge paused: Conflict resolution needs a revision") == true)
    }

    func testDisarmFailureOutranksLiveStatusAndEndedIntent() {
        var task = Self.makeTask(status: "in_review", prURL: "https://github.com/x/y/pull/4")
        let warning = "Merge not paused: couldn't turn off auto-merge on GitHub"
        task.mergeQueueDetail = #"{"status_label":"Merge not paused: couldn't turn off auto-merge on GitHub","disarm_error":"GitHub unavailable"}"#
        task.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: could not pause merging", detail: warning, tone: "attention"
        )
        for ended in [false, true] {
            task.mergeIntent = ended
                ? WorkMergeIntent(status: "invalidated", detail: "Merge request ended: a revision started.")
                : nil
            for liveStatus in [nil, "Next up"] as [String?] {
                let snapshot = WorkCardSnapshot.build(
                    task: task,
                    context: WorkCardSnapshotContext(column: .review, liveStatus: liveStatus)
                )
                XCTAssertEqual(snapshot.liveStatus, liveStatus)
                XCTAssertEqual(snapshot.statuses.first { $0.id == .merge }?.tone, .attention)
                XCTAssertTrue(snapshot.statuses.first { $0.id == .merge }?.detail.contains(warning) == true)
            }
        }
    }

    // MARK: - Live status + activity

    func testLiveStatusFromContext() {
        let task = Self.makeTask(status: "active")
        let live = WorkerLiveState(
            slotId: 2,
            runId: "exec-1",
            model: "claude-opus-4-7",
            shellPid: 1,
            lastEventAt: "2026-06-01T00:00:00Z",
            currentTool: nil,
            lastToolEndedAt: nil,
            activity: .working,
            liveStatus: "Editing Models.swift",
            liveStatusAt: "2026-06-01T00:00:00Z",
            recoveryStatus: nil,
            tmuxHosted: nil
        )
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .doing,
                liveState: live,
                liveStatus: "Editing Models.swift",
                liveStatusActivity: .working,
                liveStatusLastEventAt: "2026-06-01T00:00:00Z"
            )
        )
        XCTAssertEqual(snap.liveStatus, "Editing Models.swift")
        XCTAssertEqual(snap.assignedSlotId, 2)
        XCTAssertTrue(snap.hasLiveStatus)
        XCTAssertEqual(snap.activityState, .active)
    }

    func testReviewQuestionCardKeepsLiveWorkerActivityAndSlot() {
        var task = Self.makeTask(status: "active")
        task.operatorQuestion = OperatorQuestion(
            id: "oq_1",
            text: "Proceed?",
            answerType: .yesNo,
            explanation: "",
            askedAt: "2026-06-01T00:00:00Z",
            executionID: "exec-1"
        )
        let live = WorkerLiveState(
            slotId: 3,
            runId: "exec-1",
            model: "claude-opus-4-7",
            shellPid: 1,
            lastEventAt: "2026-06-01T00:00:00Z",
            currentTool: nil,
            lastToolEndedAt: nil,
            activity: .working,
            liveStatus: "Editing",
            liveStatusAt: "2026-06-01T00:00:00Z",
            recoveryStatus: nil,
            tmuxHosted: nil
        )
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review, liveState: live)
        )
        XCTAssertEqual(snap.assignedSlotId, 3)
        XCTAssertEqual(snap.activityState, .active)

        var plainReview = task
        plainReview.operatorQuestion = nil
        let plain = WorkCardSnapshot.build(
            task: plainReview,
            context: WorkCardSnapshotContext(column: .review, liveState: live)
        )
        XCTAssertNil(plain.assignedSlotId)
        XCTAssertNil(plain.activityState)
    }

    func testDispatchPendingSuppressesLiveStatusActivity() {
        let task = Self.makeTask(status: "todo", autostart: true)
        let live = WorkerLiveState(
            slotId: 1,
            runId: "exec-1",
            model: "m",
            shellPid: 1,
            lastEventAt: "t",
            currentTool: nil,
            lastToolEndedAt: nil,
            activity: .working,
            liveStatus: "stale",
            liveStatusAt: "t",
            recoveryStatus: nil,
            tmuxHosted: nil
        )
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .doing,
                liveState: live,
                liveStatus: "Waiting for a slot"
            )
        )
        XCTAssertTrue(snap.isDispatchPending)
        XCTAssertNil(snap.liveStatusActivity)
        XCTAssertNil(snap.liveStatusLastEventAt)
        XCTAssertEqual(snap.liveStatus, "Waiting for a slot")
    }

    // MARK: - Revision header + rollup

    func testRevisionCardFields() {
        var task = Self.makeTask(kind: "revision", name: "Address feedback")
        task.revisionSeq = 2
        task.createdVia = "merge-conflict:abc"
        task.revisionParentPrUrl = "https://github.com/x/y/pull/10"
        // prURL stays nil so the parent-PR row is eligible.
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .doing, parentShortID: 7)
        )
        XCTAssertEqual(snap.revisionSeq, 2)
        XCTAssertEqual(snap.engineRevisionOrigin, .mergeConflict)
        XCTAssertEqual(snap.parentShortID, 7)
        XCTAssertTrue(snap.hasRevisionParentPRRow)
        XCTAssertFalse(snap.hasPRRow)
    }

    func testRevisionParentPRRowSuppressedWhenSameAsOwnPR() {
        var task = Self.makeTask(kind: "revision", name: "R1", prURL: "https://github.com/x/y/pull/10")
        task.revisionSeq = 1
        task.revisionParentPrUrl = "https://github.com/x/y/pull/10"
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review)
        )
        XCTAssertFalse(snap.hasRevisionParentPRRow)
        XCTAssertTrue(snap.hasPRRow)
    }

    func testOriginPRRowOnFollowupWithoutOwnPR() {
        var task = Self.makeTask(kind: "followup", name: "PR #5313 review: 1 finding(s)")
        task.originTaskShortId = 42
        task.originPrNumber = 5313
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .review,
                productRepoURL: "git@github.com:spinyfin/mono.git"
            )
        )
        XCTAssertFalse(snap.hasPRRow)
        XCTAssertTrue(snap.hasOriginPRRow)
        XCTAssertEqual(snap.originPrUrl, "https://github.com/spinyfin/mono/pull/5313")
        XCTAssertFalse(WorkBoardCardFooterSlice(snapshot: snap).isEmpty)
        XCTAssertEqual(
            originPullRequestLinkTitle(url: snap.originPrUrl!, ambiguousRepoNames: []),
            "from mono#5313"
        )
    }

    func testOriginPRRowKeptBesideDistinctOwnPR() {
        var task = Self.makeTask(
            kind: "followup",
            name: "PR #5313 review: 1 finding(s)",
            prURL: "https://github.com/spinyfin/mono/pull/5401"
        )
        task.originTaskShortId = 42
        task.originPrNumber = 5313
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .review,
                productRepoURL: "https://github.com/spinyfin/mono.git"
            )
        )
        XCTAssertTrue(snap.hasPRRow)
        XCTAssertTrue(snap.hasOriginPRRow)
        XCTAssertEqual(snap.originPrUrl, "https://github.com/spinyfin/mono/pull/5313")
        XCTAssertEqual(snap.prURL, "https://github.com/spinyfin/mono/pull/5401")
    }

    func testOriginPRRowSuppressedWhenSameAsOwnPR() {
        var task = Self.makeTask(
            kind: "followup",
            name: "PR #5313 review: 1 finding(s)",
            prURL: "https://github.com/spinyfin/mono/pull/5313"
        )
        task.originTaskShortId = 42
        task.originPrNumber = 5313
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .review,
                productRepoURL: "git@github.com:spinyfin/mono.git"
            )
        )
        XCTAssertTrue(snap.hasPRRow)
        XCTAssertFalse(snap.hasOriginPRRow)
        XCTAssertNil(snap.originPrUrl)
    }

    func testOriginPRRowUsesOwnPRRepoWhenProductRemoteMissing() {
        var task = Self.makeTask(
            kind: "chore",
            name: "Scope decision",
            prURL: "https://github.com/spinyfin/mono/pull/5401"
        )
        task.originTaskShortId = 42
        task.originPrNumber = 5313
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review)
        )
        XCTAssertTrue(snap.hasOriginPRRow)
        XCTAssertEqual(snap.originPrUrl, "https://github.com/spinyfin/mono/pull/5313")
    }

    func testOriginPRRowHiddenWhenOriginTaskShortIDNil() {
        var task = Self.makeTask(
            kind: "followup",
            name: "Cross-product follow-up"
        )
        task.originPrNumber = 5313
        task.originTaskShortId = nil
        task.repoRemoteURL = "git@github.com:other/target.git"
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .review,
                productRepoURL: "git@github.com:other/target.git"
            )
        )
        XCTAssertFalse(snap.hasOriginPRRow)
        XCTAssertNil(snap.originPrUrl)
    }

    func testOriginPRRowUsesOriginTaskRepoOverrideAndPRURL() {
        var task = Self.makeTask(kind: "followup", name: "Same-product follow-up")
        task.originTaskShortId = 42
        task.originPrNumber = 5313
        let fromOverride = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .review,
                productRepoURL: "git@github.com:spinyfin/mono.git",
                originRepoRemoteURL: "git@github.com:acme/override.git"
            )
        )
        XCTAssertEqual(fromOverride.originPrUrl, "https://github.com/acme/override/pull/5313")

        let fromPRURL = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .review,
                productRepoURL: "git@github.com:spinyfin/mono.git",
                originRepoRemoteURL: "git@github.com:acme/override.git",
                originPRURL: "https://github.com/org/actual/pull/5313"
            )
        )
        XCTAssertEqual(fromPRURL.originPrUrl, "https://github.com/org/actual/pull/5313")
    }

    func testOriginPRRowHiddenWithoutNumberOrRepo() {
        let none = WorkCardSnapshot.build(
            task: Self.makeTask(kind: "followup", name: "No origin"),
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertFalse(none.hasOriginPRRow)
        XCTAssertNil(none.originPrUrl)

        var numberOnly = Self.makeTask(kind: "followup", name: "No repo")
        numberOnly.originTaskShortId = 42
        numberOnly.originPrNumber = 5313
        let missingRepo = WorkCardSnapshot.build(
            task: numberOnly,
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertFalse(missingRepo.hasOriginPRRow)
        XCTAssertNil(missingRepo.originPrUrl)
    }

    func testInReviewRevisionsParticipateInEquality() {
        let task = Self.makeTask()
        let rollup = WorkCardRevisionRollup(
            id: "rev_1",
            revisionSeq: 1,
            name: "Fix nits",
            revisionParentPrUrl: "https://github.com/x/y/pull/1"
        )
        let with = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review, inReviewRevisions: [rollup])
        )
        let without = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review, inReviewRevisions: [])
        )
        XCTAssertTrue(with.hasInReviewRevisions)
        XCTAssertFalse(without.hasInReviewRevisions)
        XCTAssertNotEqual(with, without)

        let liveRollup = WorkCardRevisionRollup(
            id: "rev_1",
            revisionSeq: 1,
            name: "Fix nits",
            revisionParentPrUrl: "https://github.com/x/y/pull/1",
            isLive: true
        )
        let withLive = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review, inReviewRevisions: [liveRollup])
        )
        XCTAssertNotEqual(with, withLive)
    }

    func testCompletedInReviewRevisionWithNothingLiveRendersSettled() {
        var revision = Self.makeTask(
            id: "rev_settled",
            kind: "revision",
            name: "Address review findings",
            status: "in_review"
        )
        revision.revisionSeq = 1
        revision.revisionParentPrUrl = "https://github.com/x/y/pull/4756"

        let completedRuntime = WorkTaskRuntime(
            workItemID: revision.id,
            executionStatus: "completed",
            runStatus: "completed",
            executionID: "exec_1",
            dispatchWaitReason: nil,
            dispatchWaitSince: nil
        )
        let settled = WorkCardRevisionRollup(revision: revision, runtime: completedRuntime, liveState: nil)
        XCTAssertFalse(settled.isLive)
        XCTAssertEqual(RevisionRollupLine.seqLabel(for: settled), "R1")

        let noRuntime = WorkCardRevisionRollup(revision: revision, runtime: nil, liveState: nil)
        XCTAssertFalse(noRuntime.isLive)
        XCTAssertEqual(RevisionRollupLine.seqLabel(for: noRuntime), "R1")

        for liveStatus in ["running", "waiting_human", "queued", "ready", "claimed", "waiting_dependency"] {
            let liveRuntime = WorkTaskRuntime(
                workItemID: revision.id,
                executionStatus: liveStatus,
                runStatus: liveStatus == "running" ? "running" : nil,
                executionID: "exec_live",
                dispatchWaitReason: nil,
                dispatchWaitSince: nil
            )
            let live = WorkCardRevisionRollup(revision: revision, runtime: liveRuntime, liveState: nil)
            XCTAssertTrue(live.isLive, "expected executionStatus=\(liveStatus) to be live")
            XCTAssertEqual(RevisionRollupLine.seqLabel(for: live), "⟳ R1")
        }
    }

    // MARK: - Snapshot self-equality / value semantics

    func testSnapshotEqualsItselfAndCopy() {
        var task = Self.makeTask(name: "Ship", status: "active")
        task.effortLevel = "medium"
        task.tags = ["perf"]
        task.shortID = 18
        let ctx = WorkCardSnapshotContext(
            column: .doing,
            projectName: "UI",
            isSelected: true,
            liveStatus: "Building",
            showsTerminalButton: true,
            terminalTooltip: "Open terminal in workspace"
        )
        let a = WorkCardSnapshot.build(task: task, context: ctx)
        let b = a
        XCTAssertEqual(a, b)
        XCTAssertEqual(a, WorkCardSnapshot.build(task: task, context: ctx))
    }

    func testStandaloneShortIDWhenNoPR() {
        var task = Self.makeTask(prURL: nil)
        task.shortID = 42
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertTrue(snap.hasStandaloneShortID)
        XCTAssertEqual(snap.shortID, 42)
        XCTAssertFalse(snap.hasPRRow)
    }

    // MARK: - WorkBoardCardView Equatable (entry 5)

    /// Closures must not participate in `==` — otherwise every parent
    /// re-render that rebuilds action handlers would defeat `.equatable()`.
    func testCardViewEquatableIgnoresClosures() {
        let snap = WorkCardSnapshot.build(
            task: Self.makeTask(name: "Ship it"),
            context: WorkCardSnapshotContext(column: .backlog)
        )
        let a = WorkBoardCardView(
            snapshot: snap,
            onOpenTerminal: { /* a */ },
            onMergeWhenReady: { /* a */ }
        )
        let b = WorkBoardCardView(
            snapshot: snap,
            onOpenTerminal: { /* b — different identity */ },
            onMergeWhenReady: { /* b */ }
        )
        XCTAssertEqual(a, b)
    }

    /// Snapshot inequality must surface on the view so `.equatable()`
    /// re-evaluates body when rendered inputs change.
    func testCardViewEquatableTracksSnapshot() {
        let base = Self.makeTask(name: "Before")
        let changed = Self.makeTask(id: base.id, name: "After")
        let ctx = WorkCardSnapshotContext(column: .backlog)
        let a = WorkBoardCardView(snapshot: WorkCardSnapshot.build(task: base, context: ctx))
        let b = WorkBoardCardView(snapshot: WorkCardSnapshot.build(task: changed, context: ctx))
        XCTAssertNotEqual(a, b)
    }

    /// Keyed revision-hover state is outside the snapshot but still changes
    /// card chrome, so it must participate in the leaf view's equality.
    func testCardViewEquatableTracksRevisionHighlight() {
        let snapshot = WorkCardSnapshot.build(
            task: Self.makeTask(name: "Revision"),
            context: WorkCardSnapshotContext(column: .doing)
        )
        let idle = WorkBoardCardView(snapshot: snapshot)
        let highlighted = WorkBoardCardView(
            snapshot: snapshot,
            isRevisionHighlighted: true
        )
        XCTAssertNotEqual(idle, highlighted)
    }

    /// Board-style flip must surface on the view so already-mounted
    /// cards re-style instead of keeping previous chrome under
    /// `.equatable()`.
    func testCardViewEquatableTracksBoardStyle() {
        let task = Self.makeTask(name: "Ship")
        let a = WorkBoardCardView(
            snapshot: WorkCardSnapshot.build(
                task: task,
                context: WorkCardSnapshotContext(column: .backlog, boardStyle: .classic)
            )
        )
        let b = WorkBoardCardView(
            snapshot: WorkCardSnapshot.build(
                task: task,
                context: WorkCardSnapshotContext(column: .backlog, boardStyle: .elevated)
            )
        )
        XCTAssertNotEqual(a, b)
    }

    // MARK: - Card body subview slices (entry 9 decomposition)

    /// A live-status flip must invalidate only the live-status slice —
    /// title / badge / footer / revision slices stay equal so AttributeGraph
    /// can skip those subtrees under `.equatable()`.
    func testLiveStatusFlipIsolatesToLiveStatusSlice() {
        let task = Self.makeTask(name: "Ship", status: "active")
        let base = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .doing,
                liveStatus: "Thinking",
                liveStatusActivity: .working,
                liveStatusLastEventAt: "2026-01-01T00:00:00Z"
            )
        )
        let flipped = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .doing,
                liveStatus: "Waiting for input",
                liveStatusActivity: .waitingForInput,
                liveStatusLastEventAt: "2026-01-01T00:00:01Z"
            )
        )

        XCTAssertNotEqual(
            WorkBoardCardLiveStatusRowSlice(snapshot: base),
            WorkBoardCardLiveStatusRowSlice(snapshot: flipped)
        )
        XCTAssertEqual(
            WorkBoardCardTitleRowSlice(snapshot: base),
            WorkBoardCardTitleRowSlice(snapshot: flipped)
        )
        XCTAssertEqual(
            WorkBoardCardBadgeStripSlice(snapshot: base),
            WorkBoardCardBadgeStripSlice(snapshot: flipped)
        )
        XCTAssertEqual(
            WorkBoardCardFooterSlice(snapshot: base),
            WorkBoardCardFooterSlice(snapshot: flipped)
        )
        XCTAssertNil(WorkBoardCardRevisionHeaderSlice(snapshot: base))
        XCTAssertNil(WorkBoardCardRevisionHeaderSlice(snapshot: flipped))

        // View-level equality follows the same isolation: only the
        // live-status row compares unequal.
        XCTAssertNotEqual(
            WorkBoardCardLiveStatusRow(slice: WorkBoardCardLiveStatusRowSlice(snapshot: base)!),
            WorkBoardCardLiveStatusRow(slice: WorkBoardCardLiveStatusRowSlice(snapshot: flipped)!)
        )
        XCTAssertEqual(
            WorkBoardCardTitleRow(slice: WorkBoardCardTitleRowSlice(snapshot: base)),
            WorkBoardCardTitleRow(slice: WorkBoardCardTitleRowSlice(snapshot: flipped))
        )
        XCTAssertEqual(
            WorkBoardCardBadgeStrip(slice: WorkBoardCardBadgeStripSlice(snapshot: base)),
            WorkBoardCardBadgeStrip(slice: WorkBoardCardBadgeStripSlice(snapshot: flipped))
        )
        XCTAssertEqual(
            WorkBoardCardFooter(slice: WorkBoardCardFooterSlice(snapshot: base)),
            WorkBoardCardFooter(slice: WorkBoardCardFooterSlice(snapshot: flipped))
        )
    }

    /// Title renames must not re-equate the live-status or footer slices.
    func testTitleRenameIsolatesToTitleSlice() {
        let before = WorkCardSnapshot.build(
            task: Self.makeTask(id: "task_title", name: "Before"),
            context: WorkCardSnapshotContext(column: .backlog)
        )
        let after = WorkCardSnapshot.build(
            task: Self.makeTask(id: "task_title", name: "After"),
            context: WorkCardSnapshotContext(column: .backlog)
        )

        XCTAssertNotEqual(
            WorkBoardCardTitleRowSlice(snapshot: before),
            WorkBoardCardTitleRowSlice(snapshot: after)
        )
        XCTAssertEqual(
            WorkBoardCardLiveStatusRowSlice(snapshot: before),
            WorkBoardCardLiveStatusRowSlice(snapshot: after)
        )
        XCTAssertEqual(
            WorkBoardCardBadgeStripSlice(snapshot: before),
            WorkBoardCardBadgeStripSlice(snapshot: after)
        )
        XCTAssertEqual(
            WorkBoardCardFooterSlice(snapshot: before),
            WorkBoardCardFooterSlice(snapshot: after)
        )
    }

    /// Badge presence (e.g. high priority) must not re-equate title or
    /// live-status slices.
    func testPriorityBadgeFlipIsolatesToBadgeStripSlice() {
        let low = WorkCardSnapshot.build(
            task: Self.makeTask(id: "task_pri", name: "Ship", priority: "medium"),
            context: WorkCardSnapshotContext(column: .backlog)
        )
        let high = WorkCardSnapshot.build(
            task: Self.makeTask(id: "task_pri", name: "Ship", priority: "high"),
            context: WorkCardSnapshotContext(column: .backlog)
        )

        XCTAssertNotEqual(
            WorkBoardCardBadgeStripSlice(snapshot: low),
            WorkBoardCardBadgeStripSlice(snapshot: high)
        )
        XCTAssertEqual(
            WorkBoardCardTitleRowSlice(snapshot: low),
            WorkBoardCardTitleRowSlice(snapshot: high)
        )
        XCTAssertEqual(
            WorkBoardCardLiveStatusRowSlice(snapshot: low),
            WorkBoardCardLiveStatusRowSlice(snapshot: high)
        )
        XCTAssertEqual(
            WorkBoardCardFooterSlice(snapshot: low),
            WorkBoardCardFooterSlice(snapshot: high)
        )
    }

    /// PR URL / CI state changes stay on the footer slice.
    func testPRRowFlipIsolatesToFooterSlice() {
        var bareTask = Self.makeTask(id: "task_pr", name: "Ship")
        bareTask.shortID = 12
        let bare = WorkCardSnapshot.build(
            task: bareTask,
            context: WorkCardSnapshotContext(column: .review)
        )

        var withPRTask = Self.makeTask(
            id: "task_pr",
            name: "Ship",
            prURL: "https://github.com/spinyfin/mono/pull/1"
        )
        withPRTask.shortID = 12
        withPRTask.ciRequiredState = "success"
        let withPR = WorkCardSnapshot.build(
            task: withPRTask,
            context: WorkCardSnapshotContext(column: .review)
        )

        XCTAssertNotEqual(
            WorkBoardCardFooterSlice(snapshot: bare),
            WorkBoardCardFooterSlice(snapshot: withPR)
        )
        XCTAssertEqual(
            WorkBoardCardTitleRowSlice(snapshot: bare),
            WorkBoardCardTitleRowSlice(snapshot: withPR)
        )
        XCTAssertEqual(
            WorkBoardCardBadgeStripSlice(snapshot: bare),
            WorkBoardCardBadgeStripSlice(snapshot: withPR)
        )
        XCTAssertEqual(
            WorkBoardCardLiveStatusRowSlice(snapshot: bare),
            WorkBoardCardLiveStatusRowSlice(snapshot: withPR)
        )
    }

    func testOriginPRRowFlipIsolatesToFooterSlice() {
        var bareTask = Self.makeTask(id: "task_origin", kind: "followup", name: "Follow-up")
        bareTask.shortID = 12
        let context = WorkCardSnapshotContext(
            column: .review,
            productRepoURL: "git@github.com:spinyfin/mono.git"
        )
        let bare = WorkCardSnapshot.build(task: bareTask, context: context)

        var withOrigin = bareTask
        withOrigin.originTaskShortId = 42
        withOrigin.originPrNumber = 5313
        let origin = WorkCardSnapshot.build(task: withOrigin, context: context)

        XCTAssertNotEqual(
            WorkBoardCardFooterSlice(snapshot: bare),
            WorkBoardCardFooterSlice(snapshot: origin)
        )
        XCTAssertEqual(
            WorkBoardCardTitleRowSlice(snapshot: bare),
            WorkBoardCardTitleRowSlice(snapshot: origin)
        )
        XCTAssertEqual(
            WorkBoardCardBadgeStripSlice(snapshot: bare),
            WorkBoardCardBadgeStripSlice(snapshot: origin)
        )
        XCTAssertEqual(
            WorkBoardCardLiveStatusRowSlice(snapshot: bare),
            WorkBoardCardLiveStatusRowSlice(snapshot: origin)
        )
    }

    /// Revision header appears only for revision cards with a seq, and
    /// parent-short-id churn is confined to that slice.
    func testRevisionHeaderSliceGatingAndIsolation() {
        let ordinary = WorkCardSnapshot.build(
            task: Self.makeTask(name: "Ship"),
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertNil(WorkBoardCardRevisionHeaderSlice(snapshot: ordinary))

        var revTaskA = Self.makeTask(id: "task_rev", kind: "revision", name: "Fix")
        revTaskA.revisionSeq = 2
        let revA = WorkCardSnapshot.build(
            task: revTaskA,
            context: WorkCardSnapshotContext(column: .doing, parentShortID: 10)
        )

        var revTaskB = Self.makeTask(id: "task_rev", kind: "revision", name: "Fix")
        revTaskB.revisionSeq = 2
        let revB = WorkCardSnapshot.build(
            task: revTaskB,
            context: WorkCardSnapshotContext(column: .doing, parentShortID: 11)
        )
        let headerA = WorkBoardCardRevisionHeaderSlice(snapshot: revA)
        let headerB = WorkBoardCardRevisionHeaderSlice(snapshot: revB)
        XCTAssertNotNil(headerA)
        XCTAssertNotNil(headerB)
        XCTAssertNotEqual(headerA, headerB)

        // Parent-id is header-only; title still shares name/kind.
        XCTAssertEqual(
            WorkBoardCardTitleRowSlice(snapshot: revA),
            WorkBoardCardTitleRowSlice(snapshot: revB)
        )
        XCTAssertEqual(
            WorkBoardCardRevisionHeader(slice: headerA!),
            WorkBoardCardRevisionHeader(slice: headerA!)
        )
        XCTAssertNotEqual(
            WorkBoardCardRevisionHeader(slice: headerA!),
            WorkBoardCardRevisionHeader(slice: headerB!)
        )
    }

    /// Badge-strip view equality ignores action-handler identity, matching
    /// the card-level closure rule so `.equatable()` is not forced by
    /// rebuilt closures from the column container.
    func testActionRowEquatableIgnoresClosures() {
        let snap = WorkCardSnapshot.build(
            task: Self.makeTask(name: "Ship"),
            context: WorkCardSnapshotContext(
                column: .review,
                showsTerminalButton: true,
                showsMergeWhenReady: true
            )
        )
        let slice = WorkBoardCardBadgeStripSlice(snapshot: snap)
        let a = WorkBoardCardFooterActions(
            slice: slice,
            onOpenTerminal: { /* a */ },
            onMergeWhenReady: { /* a */ }
        )
        let b = WorkBoardCardFooterActions(
            slice: slice,
            onOpenTerminal: { /* b */ },
            onMergeWhenReady: { /* b */ }
        )
        XCTAssertEqual(a, b)
    }

    /// Empty footers report `isEmpty` so the card shell can omit the
    /// trailing sibling and avoid a phantom VStack spacing gap.
    func testFooterSliceIsEmptyWhenNoSectionsRender() {
        // No shortID and no PR → no standalone id, no PR row, no review.
        let snap = WorkCardSnapshot.build(
            task: Self.makeTask(name: "Ship"),
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertTrue(WorkBoardCardFooterSlice(snapshot: snap).isEmpty)

        var withIDTask = Self.makeTask(name: "Ship")
        withIDTask.shortID = 7
        let withID = WorkCardSnapshot.build(
            task: withIDTask,
            context: WorkCardSnapshotContext(column: .backlog)
        )
        XCTAssertFalse(WorkBoardCardFooterSlice(snapshot: withID).isEmpty)
    }

    /// Footer view equality ignores hover-handler identity (same rule as
    /// the badge strip and card shell).
    func testStatusRowEquatableIgnoresClosures() {
        var task = Self.makeTask(name: "Ship")
        task.shortID = 7
        let snap = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review)
        )
        let a = WorkBoardCardStatusRow(
            statuses: snap.statuses,
            onRevisionHover: { _ in /* a */ }
        )
        let b = WorkBoardCardStatusRow(
            statuses: snap.statuses,
            onRevisionHover: { _ in /* b */ }
        )
        XCTAssertEqual(a, b)
    }

    /// Selection / board-style chrome lives on the card shell only — content
    /// subview slices must not re-equate when those fields flip.
    func testChromeOnlyFieldsIsolateFromContentSlices() {
        let task = Self.makeTask(name: "Ship")
        let base = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .backlog,
                isSelected: false,
                boardStyle: .classic
            )
        )
        let selected = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .backlog,
                isSelected: true,
                boardStyle: .classic
            )
        )
        let elevated = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .backlog,
                isSelected: false,
                boardStyle: .elevated
            )
        )

        XCTAssertNotEqual(base, selected)
        XCTAssertNotEqual(base, elevated)

        for chrome in [selected, elevated] {
            XCTAssertEqual(
                WorkBoardCardTitleRowSlice(snapshot: base),
                WorkBoardCardTitleRowSlice(snapshot: chrome)
            )
            XCTAssertEqual(
                WorkBoardCardLiveStatusRowSlice(snapshot: base),
                WorkBoardCardLiveStatusRowSlice(snapshot: chrome)
            )
            XCTAssertEqual(
                WorkBoardCardBadgeStripSlice(snapshot: base),
                WorkBoardCardBadgeStripSlice(snapshot: chrome)
            )
            XCTAssertEqual(
                WorkBoardCardFooterSlice(snapshot: base),
                WorkBoardCardFooterSlice(snapshot: chrome)
            )
            XCTAssertNil(WorkBoardCardRevisionHeaderSlice(snapshot: base))
            XCTAssertNil(WorkBoardCardRevisionHeaderSlice(snapshot: chrome))
        }
    }

    /// Without a blocked-by line, non-lock status flips must not re-equate
    /// the title slice (prefix is paint-only when the line is present).
    func testTitleSliceIgnoresStatusWhenBlockedByEmpty() {
        let active = WorkCardSnapshot.build(
            task: Self.makeTask(id: "task_status", name: "Ship", status: "active"),
            context: WorkCardSnapshotContext(column: .doing)
        )
        let done = WorkCardSnapshot.build(
            task: Self.makeTask(id: "task_status", name: "Ship", status: "done"),
            context: WorkCardSnapshotContext(column: .doing)
        )
        XCTAssertEqual(
            WorkBoardCardTitleRowSlice(snapshot: active),
            WorkBoardCardTitleRowSlice(snapshot: done)
        )

        // When blockedBy is painted, prefix selection still participates.
        let waiting = WorkCardSnapshot.build(
            task: Self.makeTask(id: "task_wait", name: "Ship", status: "active"),
            context: WorkCardSnapshotContext(
                column: .doing,
                blockedBy: "T1 Ship prep"
            )
        )
        let blocked = WorkCardSnapshot.build(
            task: Self.makeTask(id: "task_wait", name: "Ship", status: "blocked"),
            context: WorkCardSnapshotContext(
                column: .doing,
                blockedBy: "T1 Ship prep"
            )
        )
        XCTAssertNotEqual(
            WorkBoardCardTitleRowSlice(snapshot: waiting),
            WorkBoardCardTitleRowSlice(snapshot: blocked)
        )
    }

    /// Engine-written review-blocked reasons already include their lead-in
    /// ("Needs you:" / "CI retrying:"); the title row must not add "Blocked:".
    func testTitleSliceRendersReviewBlockedReasonWithoutPrefix() {
        func slice(reason: String) -> WorkBoardCardTitleRowSlice {
            var task = Self.makeTask(
                id: "task_review_reason",
                status: "in_review",
                prURL: "https://github.com/x/y/pull/3"
            )
            task.reviewBlockedReason = reason
            task.reviewCardSummary = "Review needs attention"
            return WorkBoardCardTitleRowSlice(
                snapshot: WorkCardSnapshot.build(
                    task: task,
                    context: WorkCardSnapshotContext(column: .review)
                )
            )
        }

        let needsYou = slice(reason: "Needs you: merge conflict with main")
        XCTAssertEqual(needsYou.blockedBy, "Review needs attention")
        XCTAssertEqual(needsYou.blockedByDetails, "Needs you: merge conflict with main")

        let retrying = slice(reason: "CI retrying: HTTP 504 in checks (1/2)")
        XCTAssertEqual(retrying.blockedBy, "Review needs attention")
        XCTAssertEqual(retrying.blockedByDetails, "CI retrying: HTTP 504 in checks (1/2)")
    }

    /// Engine `blockedStatusSummary` is the card sentence when both it and the
    /// app-composed `blockedBy` titles are present.
    func testTitleSlicePrefersEngineBlockedSummaryOverAppBlockedBy() {
        for state in ["CI running", "in merge queue, position 3"] {
            var task = Self.makeTask(id: "task_engine_block", name: "Needs parser", status: "blocked")
            task.blockedStatusSummary = StatusReasonSummary(
                tone: "pending",
                summary: "Waiting for Add parser support — isse#259 (\(state), dependency)",
                blockers: [
                    WaitBlockerRef(
                        workItemID: "task_dep",
                        productID: "prod_test",
                        shortID: 259,
                        title: "Add parser support",
                        status: "in_review",
                        prURL: "https://github.com/brianduff/isse/pull/259",
                        prLabel: "isse#259",
                        stateLabel: state
                    ),
                ]
            )
            task.reviewCardSummary = "Waiting on prerequisites"
            let slice = WorkBoardCardTitleRowSlice(
                snapshot: WorkCardSnapshot.build(
                    task: task,
                    context: WorkCardSnapshotContext(
                        column: .backlog,
                        blockedBy: "Add parser support"
                    )
                )
            )
            XCTAssertEqual(slice.blockedBy, "Waiting on prerequisites")
            XCTAssertEqual(slice.blockedByDetails, "Waiting for Add parser support — isse#259 (\(state), dependency)")
            XCTAssertFalse(slice.blockedBy?.hasPrefix("Blocked by") ?? false)
        }
    }

    func testBacklogTitlePreservesEngineCauseWithoutResolvedBlockers() {
        for (reason, summary) in [
            ("worker_failed", "Blocked: worker failed"),
            ("dependency", "Waiting on prerequisites")
        ] {
            var task = Self.makeTask(status: "blocked")
            task.blockedReason = reason
            task.reviewCardSummary = summary
            task.blockedStatusSummary = StatusReasonSummary(tone: "pending", summary: "Full engine reason", detail: "More context")
            let slice = WorkBoardCardTitleRowSlice(snapshot: WorkCardSnapshot.build(
                task: task, context: WorkCardSnapshotContext(column: .backlog)))
            XCTAssertEqual(slice.blockedBy, summary)
            XCTAssertEqual(slice.blockedByDetails, "Full engine reason\n\nMore context")
        }
    }

    // MARK: - WorkCardLiveStatus (entry 6 observation detach)

    /// Live-status resolution is pure and lives outside the card so the
    /// column container can stamp it into the snapshot without the card
    /// observing `LiveWorkerStateStore`.
    func testLiveStatusNilOutsideDoing() {
        let task = Self.makeTask(status: "active")
        let live = Self.makeLiveState(liveStatus: "Working")
        XCTAssertNil(WorkCardLiveStatus.resolve(
            task: task, column: .backlog, runtime: nil, liveState: live
        ))
        XCTAssertNil(WorkCardLiveStatus.resolve(
            task: task, column: .review, runtime: nil, liveState: live
        ))
    }

    func testLiveStatusDispatchPendingWithoutReasonIsAnUnexpectedState() {
        let task = Self.makeTask(status: "todo", autostart: true)
        let runtime = WorkTaskRuntime(
            workItemID: task.id,
            executionStatus: "ready",
            runStatus: nil,
            executionID: "exec-1",
            dispatchRetryAt: nil,
            dispatchWaitReason: nil,
            dispatchWaitSince: nil
        )
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: runtime, liveState: nil
            ),
            "Unexpected state — the engine sent no reason for this wait"
        )
    }

    func testLiveStatusClaimedWithoutEngineReasonIsUnexpected() {
        let task = Self.makeTask(status: "todo", autostart: true)
        let runtime = WorkTaskRuntime(
            workItemID: task.id,
            executionStatus: "claimed",
            runStatus: nil,
            executionID: "exec-1",
            dispatchRetryAt: nil,
            dispatchWaitReason: nil,
            dispatchWaitSince: nil
        )
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: runtime, liveState: nil
            ),
            "Unexpected state — the engine sent no reason for this wait"
        )
    }

    func testLiveStatusDispatchPendingNotReadyIsQueued() {
        let task = Self.makeTask(status: "todo", autostart: true)
        let runtime = WorkTaskRuntime(
            workItemID: task.id,
            executionStatus: "waiting_dependency",
            runStatus: nil,
            executionID: nil,
            dispatchRetryAt: nil,
            dispatchWaitReason: "project_order",
            dispatchWaitSince: nil,
            dispatchWaitLabel: "waiting for an earlier task in its project"
        )
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: runtime, liveState: nil
            ),
            "Queued — waiting for an earlier task in its project"
        )
    }

    func testLiveStatusUsesDispatcherWaitReason() {
        let task = Self.makeTask(status: "todo", autostart: true)
        let runtime = WorkTaskRuntime(
            workItemID: task.id,
            executionStatus: "ready",
            runStatus: nil,
            executionID: "exec-1",
            dispatchRetryAt: nil,
            dispatchWaitReason: "pool_exhausted",
            dispatchWaitSince: nil,
            dispatchWaitLabel: "worker pool full"
        )
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: runtime, liveState: nil
            ),
            "Queued — worker pool full"
        )
    }

    func testLiveStatusPrefersRecoveryOverLiveStatus() {
        let task = Self.makeTask(status: "active")
        let live = Self.makeLiveState(
            liveStatus: "Editing Models.swift",
            recoveryStatus: "Recovering from API error…"
        )
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: nil, liveState: live
            ),
            "Recovering from API error…"
        )
    }

    func testLiveStatusNilDuringConflictRemediation() {
        var task = Self.makeTask(status: "blocked")
        task.blockedReason = "merge_conflict"
        let live = Self.makeLiveState(liveStatus: "Resolving")
        XCTAssertNil(WorkCardLiveStatus.resolve(
            task: task, column: .doing, runtime: nil, liveState: live
        ))
    }

    /// A held card whose reviewers live on another work item (a revision's
    /// PR review is bound to the chain root) still says it is in AI review.
    func testLiveStatusNamesAIReviewWhenCardHasNoWorkerOfItsOwn() {
        var task = Self.makeTask(status: "active")
        task.aiReviewing = true
        task.aiReviewStage = "reviewers"
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(task: task, column: .doing, runtime: nil, liveState: nil),
            "AI review in progress"
        )
        task.aiReviewStage = "consolidation"
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(task: task, column: .doing, runtime: nil, liveState: nil),
            "Consolidating review findings"
        )
        XCTAssertNil(WorkCardLiveStatus.resolve(
            task: task, column: .doing, runtime: nil, liveState: Self.makeLiveState(liveStatus: "Reading")
        ))
    }

    func testLiveStatusPassesThroughWorkerLiveStatus() {
        let task = Self.makeTask(status: "active")
        let live = Self.makeLiveState(liveStatus: "Editing Models.swift")
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: nil, liveState: live
            ),
            "Editing Models.swift"
        )
    }

    // MARK: - Helpers

    private static func makeLiveState(
        liveStatus: String?,
        recoveryStatus: String? = nil
    ) -> WorkerLiveState {
        WorkerLiveState(
            slotId: 1,
            runId: "exec-1",
            model: "m",
            shellPid: 1,
            lastEventAt: "t",
            currentTool: nil,
            lastToolEndedAt: nil,
            activity: .working,
            liveStatus: liveStatus,
            liveStatusAt: "t",
            recoveryStatus: recoveryStatus,
            tmuxHosted: nil
        )
    }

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
