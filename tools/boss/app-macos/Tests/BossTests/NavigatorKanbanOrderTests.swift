import XCTest
@testable import Boss

@MainActor
final class NavigatorKanbanOrderTests: XCTestCase {
    private static func makeTask(
        id: String,
        name: String,
        status: String,
        navigatorSection: String,
        sortKey: String,
        ordinal: Int? = nil,
        projectID: String = "alpha",
        createdAt: String = "2026-12-09T10:00:00Z",
        updatedAt: String = "2026-12-09T10:00:00Z",
        completedAt: String? = nil,
        reviewSection: ReviewSection? = nil,
        blockedReason: String? = nil,
        askedAt: String? = nil
    ) -> WorkTask {
        var task = WorkTask(
            id: id,
            productID: NavigatorTestFixture.product.id,
            projectID: projectID,
            kind: "task",
            name: name,
            description: "",
            status: status,
            priority: "medium",
            ordinal: ordinal,
            prURL: status == "in_review" || status == "done" ? "https://github.com/spinyfin/mono/pull/1" : nil,
            deletedAt: nil,
            createdAt: createdAt,
            updatedAt: updatedAt
        )
        task.completedAt = completedAt
        task.reviewSection = reviewSection
        task.reviewSectionReported = reviewSection != nil
        task.blockedReason = blockedReason
        if let askedAt {
            task.reviewSection = .needsAttention
            task.reviewSectionReported = true
            task.operatorQuestion = OperatorQuestion(
                id: "oq_\(id)",
                text: "Proceed?",
                answerType: .yesNo,
                explanation: "",
                askedAt: askedAt,
                executionID: "exec_\(id)"
            )
        }
        let wire: [String: Any] = [
            "version": 1,
            "root_task_id": id,
            "root": [
                "section": navigatorSection,
                "sort_key": sortKey,
                "default_detail": navigatorSection == "ready" ? "review" : "activity",
                "reason": ["type": "active", "activity": "coding"],
                "reason_label": "Working",
                "revisions": ["open": 0, "total": 0],
                "activities": [] as [[String: Any]],
                "actions": [] as [[String: Any]],
                "commands": [] as [[String: Any]],
            ] as [String: Any],
        ]
        task.navigator = NavigatorProjection.parse(wire)
        return task
    }

    func testReviewSubgroupsKeepReadyFirstAndRevisionInReviewColumn() {
        let ready = Self.makeTask(id: "ready", name: "Ready", status: "in_review",
                                  navigatorSection: "ready", sortKey: "3", reviewSection: .ready)
        var revising = Self.makeTask(id: "revising", name: "Revising", status: "in_review",
                                     navigatorSection: "working", sortKey: "1", reviewSection: .inRevision)
        revising.hasInProgressRevision = true
        revising.mergeIntent = WorkMergeIntent(status: "needs_review", detail: "Review the conflict fix before merging")
        revising.reviewBlockedReason = "Review the conflict fix before merging"
        let review = Self.makeTask(id: "owner", name: "Owner question", status: "in_review",
                                   navigatorSection: "needs_attention", sortKey: "2", reviewSection: .needsAttention,
                                   askedAt: "2026-12-09T10:00:00Z")
        let model = NavigatorTestFixture.model([revising, review, ready])
        let sections = model.workSections(in: .review)
        XCTAssertEqual(sections.map(\.title), ["Needs Attention", "Ready", "In Revision"])
        XCTAssertEqual(sections.first?.items.map(\.id), [review.id])
        XCTAssertEqual(sections.first { $0.title == "Needs Attention" }?.items.map(\.id), [review.id])
        XCTAssertEqual(sections.first { $0.title == "In Revision" }?.items.map(\.id), [revising.id])
        XCTAssertEqual(model.navigatorSections.first { $0.section == .ready }?.rows.map(\.id),
                       sections.filter { $0.title != "Needs Attention" }.flatMap { $0.items.map(\.id) })
        XCTAssertTrue(model.workItems(in: .doing).isEmpty)
    }

    func testEveryNavigatorSectionMatchesCorrespondingKanbanLaneOrderIncludingTies() throws {
        // Ready (Review ▸ Ready): newest createdAt first, ties by name ascending, then id ascending.
        // `sort_key` is intentionally inverted so any reliance on engine sort_key fails.
        let readyOldest = Self.makeTask(
            id: "ready_old", name: "Alpha oldest", status: "in_review",
            navigatorSection: "ready", sortKey: "0001",
            createdAt: "2026-12-09T08:00:00Z", reviewSection: .ready
        )
        let readyTieB = Self.makeTask(
            id: "ready_b", name: "Same title", status: "in_review",
            navigatorSection: "ready", sortKey: "0002",
            createdAt: "2026-12-09T12:00:00Z", reviewSection: .ready
        )
        let readyTieA = Self.makeTask(
            id: "ready_a", name: "Same title", status: "in_review",
            navigatorSection: "ready", sortKey: "0003",
            createdAt: "2026-12-09T12:00:00Z", reviewSection: .ready
        )
        let readyNewestByName = Self.makeTask(
            id: "ready_new", name: "AAA newest", status: "in_review",
            navigatorSection: "ready", sortKey: "0004",
            createdAt: "2026-12-09T12:00:00Z", reviewSection: .ready
        )

        // Working: Coding / Reviewing / Queued, with dispatch positions ahead of ordinals.
        let workOrd2 = Self.makeTask(
            id: "work_2", name: "Zeta", status: "active",
            navigatorSection: "working", sortKey: "0001",
            ordinal: 2, createdAt: "2026-12-09T08:00:00Z"
        )
        let workOrd1 = Self.makeTask(
            id: "work_1", name: "Beta", status: "active",
            navigatorSection: "working", sortKey: "0002",
            ordinal: 1, createdAt: "2026-12-09T11:00:00Z"
        )
        let workTieB = Self.makeTask(
            id: "work_tie_b", name: "Tie", status: "active",
            navigatorSection: "working", sortKey: "0003",
            ordinal: 3, createdAt: "2026-12-09T09:00:00Z"
        )
        let workTieA = Self.makeTask(
            id: "work_tie_a", name: "Tie", status: "active",
            navigatorSection: "working", sortKey: "0004",
            ordinal: 3, createdAt: "2026-12-09T09:00:00Z"
        )

        // Needs attention (Review ▸ Needs Attention): oldest askedAt first, ties by id, unparseable last.
        let attnGarbage = Self.makeTask(
            id: "attn_0", name: "Unparseable", status: "blocked",
            navigatorSection: "needs_attention", sortKey: "0001",
            blockedReason: "awaiting_operator_answer", askedAt: "not-a-date"
        )
        let attnNewest = Self.makeTask(
            id: "attn_new", name: "Newest", status: "blocked",
            navigatorSection: "needs_attention", sortKey: "0002",
            blockedReason: "awaiting_operator_answer", askedAt: "2026-12-09T12:00:00Z"
        )
        let attnTieB = Self.makeTask(
            id: "attn_tie_b", name: "Tie B", status: "blocked",
            navigatorSection: "needs_attention", sortKey: "0003",
            blockedReason: "awaiting_operator_answer", askedAt: "2026-12-09T08:00:00Z"
        )
        let attnTieA = Self.makeTask(
            id: "attn_tie_a", name: "Tie A", status: "blocked",
            navigatorSection: "needs_attention", sortKey: "0004",
            blockedReason: "awaiting_operator_answer", askedAt: "2026-12-09T08:00:00Z"
        )

        // Backlog (Backlog): blocked first, then ordinal ascending, createdAt ascending, name, id.
        let backTodoFirst = Self.makeTask(
            id: "back_todo_1", name: "Todo 1", status: "todo",
            navigatorSection: "backlog", sortKey: "0001",
            ordinal: 1, createdAt: "2026-12-09T07:00:00Z"
        )
        let backTodoSecond = Self.makeTask(
            id: "back_todo_2", name: "Todo 2", status: "todo",
            navigatorSection: "backlog", sortKey: "0002",
            ordinal: 2, createdAt: "2026-12-09T06:00:00Z"
        )
        let backBlocked = Self.makeTask(
            id: "back_blocked", name: "Blocked", status: "blocked",
            navigatorSection: "backlog", sortKey: "0003",
            ordinal: 99, createdAt: "2026-12-09T12:00:00Z"
        )

        // Landed (Done): newest completedAt/updatedAt first, ties by id.
        let landedOlder = Self.makeTask(
            id: "landed_old", name: "Older", status: "done",
            navigatorSection: "landed", sortKey: "0001",
            updatedAt: "2026-12-01T08:00:00Z", completedAt: "2026-12-01T08:00:00Z"
        )
        let landedTieB = Self.makeTask(
            id: "landed_tie_b", name: "Tie B", status: "done",
            navigatorSection: "landed", sortKey: "0002",
            updatedAt: "2026-12-09T12:00:00Z", completedAt: "2026-12-09T12:00:00Z"
        )
        let landedTieA = Self.makeTask(
            id: "landed_tie_a", name: "Tie A", status: "done",
            navigatorSection: "landed", sortKey: "0003",
            updatedAt: "2026-12-09T12:00:00Z", completedAt: "2026-12-09T12:00:00Z"
        )

        let allTasks = [
            readyOldest, readyTieB, readyTieA, readyNewestByName,
            workOrd2, workOrd1, workTieB, workTieA,
            attnGarbage, attnNewest, attnTieB, attnTieA,
            backTodoSecond, backTodoFirst, backBlocked,
            landedOlder, landedTieB, landedTieA,
        ]
        let model = NavigatorTestFixture.model(allTasks)
        model.workBoardGrouping = .none
        model.doingSectionsByID = [workTieA.id: .coding, workTieB.id: .reviewing]
        model.queuedDispatchByID = [
            workOrd2.id: QueuedDispatch(pool: .main, position: 0),
            workOrd1.id: QueuedDispatch(pool: .main, position: 1),
        ]

        let kanbanReadyIDs = try XCTUnwrap(
            model.workSections(in: .review).first { $0.id == "review-ready" }?.items.map(\.id)
        )
        let kanbanWorkingIDs = model.workSections(in: .doing)
            .flatMap { $0.items.map(\.id) }
        let kanbanNeedsAttentionIDs = try XCTUnwrap(
            model.workSections(in: .review).first { $0.id == "review-needs_attention" }?.items.map(\.id)
        )
        let kanbanBacklogIDs = try XCTUnwrap(
            model.workSections(in: .backlog).first?.items.map(\.id)
        )
        let kanbanDoneIDs = model.workSections(in: .done).flatMap { $0.items.map(\.id) }

        let navBySection = Dictionary(uniqueKeysWithValues: model.navigatorSections.map { ($0.section, $0.rows.map(\.id)) })

        XCTAssertEqual(navBySection[.ready], kanbanReadyIDs)
        XCTAssertEqual(kanbanReadyIDs, ["ready_new", "ready_a", "ready_b", "ready_old"])

        XCTAssertEqual(navBySection[.working], kanbanWorkingIDs)
        XCTAssertEqual(kanbanWorkingIDs, ["work_tie_a", "work_tie_b", "work_2", "work_1"])

        XCTAssertEqual(navBySection[.needsAttention], kanbanNeedsAttentionIDs)
        XCTAssertEqual(kanbanNeedsAttentionIDs, ["attn_tie_a", "attn_tie_b", "attn_new", "attn_0"])

        XCTAssertEqual(navBySection[.backlog], kanbanBacklogIDs)
        XCTAssertEqual(kanbanBacklogIDs, ["back_blocked", "back_todo_1", "back_todo_2"])

        XCTAssertEqual(navBySection[.landed], kanbanDoneIDs)
        XCTAssertEqual(kanbanDoneIDs, ["landed_tie_a", "landed_tie_b", "landed_old"])
    }

    func testLiveDoingUpdatesInvalidateNavigatorOrder() {
        let tasks = (1...3).map { (ordinal: Int) in
            Self.makeTask(id: "work_\(ordinal)", name: "Work", status: "active",
                          navigatorSection: "working", sortKey: "\(ordinal)", ordinal: ordinal)
        }
        let model = NavigatorTestFixture.model(tasks)
        func workingIDs() -> [String] {
            model.navigatorSections.first { $0.section == .working }?.rows.map(\.id) ?? []
        }
        XCTAssertEqual(workingIDs(), ["work_1", "work_2", "work_3"])
        model.applyEventForTest(.workerLiveStatesList(states: [], doingSections: ["work_3": .coding]))
        XCTAssertEqual(workingIDs(), ["work_3", "work_1", "work_2"])
        model.applyEventForTest(.workerLiveStatesList(
            states: [], doingSections: ["work_3": .coding],
            queuedDispatch: ["work_2": QueuedDispatch(pool: .main, position: 0)]
        ))
        XCTAssertEqual(workingIDs(), ["work_3", "work_2", "work_1"])
        XCTAssertEqual(workingIDs(), model.workSections(in: .doing).flatMap { $0.items.map(\.id) })
    }

    func testProjectGroupingAndMergingMatchRenderedSections() {
        let alpha = Self.makeTask(
            id: "alpha", name: "Alpha", status: "todo",
            navigatorSection: "backlog", sortKey: "2", ordinal: 99
        )
        let beta = Self.makeTask(
            id: "beta", name: "Beta", status: "todo",
            navigatorSection: "backlog", sortKey: "1", ordinal: 1, projectID: "beta"
        )
        let completed = Self.makeTask(
            id: "completed", name: "Completed", status: "done",
            navigatorSection: "landed", sortKey: "0", completedAt: "2026-12-09T12:00:00Z"
        )
        var mergingFirst = Self.makeTask(
            id: "merging_first", name: "Merging first", status: "in_review",
            navigatorSection: "landed", sortKey: "2", completedAt: "2026-12-01T12:00:00Z"
        )
        mergingFirst.mergeQueueState = "queued"
        mergingFirst.mergeQueueDetail = #"{"section_order":1}"#
        var mergingSecond = Self.makeTask(
            id: "merging_second", name: "Merging second", status: "in_review",
            navigatorSection: "landed", sortKey: "1", completedAt: "2026-12-08T12:00:00Z"
        )
        mergingSecond.mergeQueueState = "queued"
        mergingSecond.mergeQueueDetail = #"{"section_order":2}"#
        let model = NavigatorTestFixture.model([beta, completed, mergingSecond, alpha, mergingFirst])
        model.workBoardGrouping = .project

        XCTAssertEqual(
            model.navigatorSections.first { $0.section == .backlog }?.rows.map(\.id),
            model.workSections(in: .backlog).flatMap { $0.items.map(\.id) }
        )
        XCTAssertEqual(model.navigatorSections.filter { $0.section == .merging || $0.section == .landed }.flatMap { $0.rows.map(\.id) },
                       model.workSections(in: .done).flatMap { $0.items.map(\.id) })
        XCTAssertEqual(model.navigatorSections.first { $0.section == .merging }?.rows.map(\.id), ["merging_first", "merging_second"])
        XCTAssertEqual(model.navigatorSections.first { $0.section == .backlog }?.rows.map(\.id), ["alpha", "beta"])
        XCTAssertEqual(
            model.navigatorSections.first { $0.section == .landed }?.rows.map(\.id),
            ["completed"]
        )
    }

    func testManualReorderUpdatesNavigatorAndKanbanIdentically() {
        var first = Self.makeTask(
            id: "t1", name: "First", status: "todo",
            navigatorSection: "backlog", sortKey: "0001", ordinal: 1
        )
        var second = Self.makeTask(
            id: "t2", name: "Second", status: "todo",
            navigatorSection: "backlog", sortKey: "0002", ordinal: 2
        )
        let model = NavigatorTestFixture.model([first, second])
        model.workBoardGrouping = .none

        XCTAssertEqual(
            model.navigatorSections.first { $0.section == .backlog }?.rows.map(\.id),
            ["t1", "t2"]
        )
        XCTAssertEqual(model.workItems(in: .backlog).map(\.id), ["t1", "t2"])

        // Simulate manual reorder swapping ordinals.
        first.ordinal = 2
        second.ordinal = 1
        NavigatorTestFixture.snapshot(model, [first, second])

        XCTAssertEqual(
            model.navigatorSections.first { $0.section == .backlog }?.rows.map(\.id),
            ["t2", "t1"]
        )
        XCTAssertEqual(
            model.navigatorSections.first { $0.section == .backlog }?.rows.map(\.id),
            model.workItems(in: .backlog).map(\.id)
        )
    }

    func testMergingMatchesBoardMembershipOrderCountsAndCollapse() throws {
        var queued = Self.makeTask(id: "queued", name: "Queued", status: "in_review",
                                  navigatorSection: "backlog", sortKey: "9")
        queued.mergeQueueState = "queued"
        queued.mergeQueueDetail = "{\"section_order\":1}"
        var armed = Self.makeTask(id: "armed", name: "Armed", status: "in_review",
                                 navigatorSection: "ready", sortKey: "0")
        armed.mergeQueueState = "auto_merge_enabled"
        armed.mergeQueueDetail = "{\"section_order\":2}"
        var landed = NavigatorTestFixture.task("landed", section: "backlog")
        landed.status = "done"
        landed.mergeQueueState = "queued"
        let review = Self.makeTask(id: "review", name: "Review", status: "in_review",
                                  navigatorSection: "working", sortKey: "0", reviewSection: .ready)
        let model = NavigatorTestFixture.model([armed, review, landed, queued])
        func merging() throws -> NavigatorSectionRows {
            try XCTUnwrap(model.navigatorSections.first { $0.section == .merging })
        }
        let board = model.workSections(in: .done).first { $0.groupKey == .merging }
        XCTAssertEqual(try merging().rows.map(\.id), board?.items.map(\.id))
        XCTAssertEqual(try merging().rows.map(\.id), ["queued", "armed"])
        XCTAssertEqual(try merging().total, 2)
        let sections = model.navigatorSections.map(\.section)
        XCTAssertLessThan(try XCTUnwrap(sections.firstIndex(of: .merging)),
                          try XCTUnwrap(sections.firstIndex(of: .landed)))
        model.setNavigatorSection(.merging, expanded: false)
        XCTAssertFalse(model.navigatorVisibleRows.contains { $0.id == queued.id })
        XCTAssertEqual(try merging().total, 2)
        model.selectNavigatorRoot(queued.id)
        model.revealNavigatorSelection()
        XCTAssertFalse(model.navigatorCollapsed.contains(.merging))
        XCTAssertTrue(model.navigatorVisibleRows.contains { $0.id == queued.id })
        model.workSearchText = "Queued"
        XCTAssertEqual(try merging().rows.map(\.id), ["queued"])
        XCTAssertEqual(try merging().total, 2)
        model.workSearchText = ""
        NavigatorTestFixture.snapshot(model, [review])
        XCTAssertEqual(try merging().total, 0)
        XCTAssertTrue(try merging().rows.isEmpty)
    }

    func testDoneWithoutPRUsesBoardDoneLaneForEveryWorkKind() throws {
        for kind in ["followup", "chore", "task", "investigation", "revision"] {
            var task = NavigatorTestFixture.task(kind, section: "backlog", kind: kind)
            task.status = "done"
            task.prURL = nil
            task.autostart = false
            let model = NavigatorTestFixture.model([task])
            let board = model.workItems(in: .done).map(\.id)
            XCTAssertEqual(board, [task.id], kind)
            XCTAssertEqual(model.navigatorSections.first { $0.section == .landed }?.rows.map(\.id), board, kind)
            XCTAssertTrue(model.navigatorSections.first { $0.section == .backlog }?.rows.isEmpty == true, kind)
        }
    }
}
