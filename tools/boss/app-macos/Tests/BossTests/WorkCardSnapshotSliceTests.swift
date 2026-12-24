import XCTest
@testable import Boss

/// Subview-slice isolation tests split out of `WorkCardSnapshotTests` so
/// each test file stays under the repository size limit and compiles
/// independently in any `app_test_shards` module.
@MainActor
final class WorkCardSnapshotSliceTests: XCTestCase {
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
