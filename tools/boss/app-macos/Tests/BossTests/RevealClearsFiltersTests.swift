import XCTest
@testable import Boss

/// Regression coverage for issue #1249: `bossctl reveal <id>` scrolls the
/// kanban to a card and highlights it, but if an active board filter
/// excludes the target the card stays hidden and the scroll lands on
/// nothing — `reveal` reports success while revealing nothing.
///
/// `revealWorkCard` must reset the narrowing filters (search query,
/// blocked-only, chores-only, hidden chores) and reconcile the project
/// filter (kept when the target's card is in it, otherwise switched to
/// the target's project, All only when it has none) before scrolling so
/// the revealed card is guaranteed visible.
@MainActor
final class RevealClearsFiltersTests: XCTestCase {

    func testRevealClearsSearchTextThatHidesTarget() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(tasks: [
            makeTask(id: "task_a", name: "Apple"),
            makeTask(id: "task_b", name: "Banana"),
        ]))
        // A stale search filter that excludes the reveal target.
        model.workSearchText = "Banana"
        XCTAssertFalse(
            model.visibleWorkItems.contains { $0.id == "task_a" },
            "precondition: search filter hides the target card"
        )

        model.revealWorkCard("task_a", productID: "prod_test")

        XCTAssertEqual(model.workSearchText, "", "reveal must clear the search filter")
        XCTAssertTrue(
            model.visibleWorkItems.contains { $0.id == "task_a" },
            "revealed card must be visible after the search filter is cleared"
        )
        XCTAssertEqual(model.revealScrollTarget, "task_a", "reveal must queue a scroll to the card")
    }

    func testRevealClearsBlockedOnlyFilter() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(tasks: [
            makeTask(id: "task_a", name: "Apple", status: "todo"),
        ]))
        model.showBlockedOnly = true
        XCTAssertFalse(model.visibleWorkItems.contains { $0.id == "task_a" })

        model.revealWorkCard("task_a", productID: "prod_test")

        XCTAssertFalse(model.showBlockedOnly, "reveal must clear the blocked-only filter")
        XCTAssertTrue(model.visibleWorkItems.contains { $0.id == "task_a" })
    }

    func testRevealClearsChoresOnlyFilterToShowATask() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(
            tasks: [makeTask(id: "task_a", name: "Apple", projectID: "proj_test")],
            chores: [makeTask(id: "chore_x", name: "Chore", projectID: nil)]
        ))
        // Chores-only hides the project task we want to reveal.
        model.filterToChoresOnly = true
        XCTAssertFalse(model.visibleWorkItems.contains { $0.id == "task_a" })

        model.revealWorkCard("task_a", productID: "prod_test")

        XCTAssertFalse(model.filterToChoresOnly, "reveal must clear the chores-only filter")
        XCTAssertTrue(model.visibleWorkItems.contains { $0.id == "task_a" })
    }

    func testRevealRestoresHiddenChoresToShowAChore() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(
            chores: [makeTask(id: "chore_x", name: "Chore", projectID: nil)]
        ))
        // Chores hidden — a chore reveal target would stay invisible.
        model.includeChores = false
        XCTAssertFalse(model.visibleWorkItems.contains { $0.id == "chore_x" })

        model.revealWorkCard("chore_x", productID: "prod_test")

        XCTAssertTrue(model.includeChores, "reveal must re-enable chores so a chore target shows")
        XCTAssertTrue(model.visibleWorkItems.contains { $0.id == "chore_x" })
    }

    func testRevealKeepsProjectFilterWhenTargetIsInIt() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(tasks: [makeTask(id: "task_a", name: "Apple")]))
        model.selectedProjectFilterIDs = ["proj_test"]

        model.revealWorkCard("task_a", productID: "prod_test")

        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test"], "same-project reveal must keep the filter")
        XCTAssertEqual(model.revealScrollTarget, "task_a")
    }

    func testRevealSwitchesProjectFilterToTargetsProjectWhenHidden() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(tasks: [makeTask(id: "task_a", name: "Apple")]))
        model.selectedProjectFilterIDs = ["proj_other"]

        model.revealWorkCard("task_a", productID: "prod_test")

        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test"])
    }

    func testRevealClearsProjectFilterWhenTargetHasNoProject() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(chores: [makeTask(id: "chore_x", name: "Chore", projectID: nil)]))
        model.selectedProjectFilterIDs = ["proj_test"]

        model.revealWorkCard("chore_x", productID: "prod_test")

        XCTAssertTrue(model.selectedProjectFilterIDs.isEmpty)
    }

    func testRevisionInFilteredProjectKeepsFilter() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(tasks: [
            makeTask(id: "parent", name: "Parent", status: "active"),
            makeTask(id: "rev", name: "Rev", status: "active", kind: "revision", parentTaskId: "parent"),
        ]))
        model.selectedProjectFilterIDs = ["proj_test"]
        model.revealWorkCard("rev", productID: "prod_test")
        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test"])
    }

    func testRevisionInOtherProjectSwitchesFilter() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(tasks: [
            makeTask(id: "parent", name: "Parent", status: "active"),
            makeTask(id: "rev", name: "Rev", status: "active", kind: "revision", parentTaskId: "parent"),
        ]))
        model.selectedProjectFilterIDs = ["proj_other"]
        model.revealWorkCard("rev", productID: "prod_test")
        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test"])
    }

    func testRolledUpRevisionKeepsFilterViaParentHostCard() {
        for status in ["in_review", "done"] {
            let model = makeModel()
            model.applyEventForTest(makeWorkTreeEvent(tasks: [
                makeTask(id: "parent", name: "Parent", status: "active"),
                makeTask(id: "rev", name: "Rev", status: status, projectID: "proj_other",
                         kind: "revision", parentTaskId: "parent"),
            ]))
            model.selectedProjectFilterIDs = ["proj_test"]
            model.revealWorkCard("rev", productID: "prod_test")
            XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test"], status)
        }
    }

    func testMultiProjectFilterContainingTargetsProjectIsKept() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(tasks: [makeTask(id: "task_a", name: "Apple")]))
        model.selectedProjectFilterIDs = ["proj_test", "proj_other"]
        model.revealWorkCard("task_a", productID: "prod_test")
        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test", "proj_other"])
    }

    func testDeferredSameProductRevealKeepsFilterThroughTreeLoad() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(tasks: [makeTask(id: "task_a", name: "Apple")]))
        model.selectedProjectFilterIDs = ["proj_test"]
        model.revealWorkCard("later", productID: "prod_test")
        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test"], "unresolved target must not drop the filter")
        model.applyEventForTest(makeWorkTreeEvent(tasks: [
            makeTask(id: "task_a", name: "Apple"), makeTask(id: "later", name: "Later"),
        ]))
        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test"])
        XCTAssertEqual(model.revealScrollTarget, "later")
    }

    func testCrossProductRevealSwitchesFilterToTargetsProject() {
        let model = makeModel()
        model.products.append(WorkProduct(
            id: "prod_other", name: "Other", slug: "other", description: "",
            repoRemoteURL: "https://github.com/org/other.git", status: "active",
            createdAt: "2026-05-26T00:00:00Z", updatedAt: "2026-05-26T00:00:00Z"
        ))
        model.selectedProjectFilterIDs = ["proj_elsewhere"]
        model.revealWorkCard("task_a", productID: "prod_other")
        model.applyEventForTest(makeWorkTreeEvent(tasks: [makeTask(id: "task_a", name: "Apple")], productID: "prod_other"))
        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test"])
    }

    func testCommentRevisionRevealLoadsItsUnselectedProduct() {
        let model = makeModel()
        model.products.append(WorkProduct(
            id: "prod_other", name: "Other", slug: "other", description: "",
            repoRemoteURL: "https://github.com/org/other.git", status: "active",
            createdAt: "2026-05-26T00:00:00Z", updatedAt: "2026-05-26T00:00:00Z"
        ))
        XCTAssertNil(model.task(withID: "revision"))
        model.commentBridge.revealRevision("revision", productID: "prod_other")
        XCTAssertNil(model.workErrorMessage)
        model.applyEventForTest(makeWorkTreeEvent(
            tasks: [makeTask(id: "revision", name: "Revision")], productID: "prod_other"
        ))
        XCTAssertEqual(model.revealScrollTarget, "revision")
    }

    func testCrossProductRevealWithoutFilterStaysUnfiltered() {
        let model = makeModel()
        model.products.append(WorkProduct(
            id: "prod_other", name: "Other", slug: "other", description: "",
            repoRemoteURL: "https://github.com/org/other.git", status: "active",
            createdAt: "2026-05-26T00:00:00Z", updatedAt: "2026-05-26T00:00:00Z"
        ))
        model.revealWorkCard("task_a", productID: "prod_other")
        model.applyEventForTest(makeWorkTreeEvent(tasks: [makeTask(id: "task_a", name: "Apple")], productID: "prod_other"))
        XCTAssertTrue(model.selectedProjectFilterIDs.isEmpty)
    }

    func testEveryLifecycleStateRequiresExactViewportConfirmation() {
        for status in ["todo", "active", "blocked", "in_review", "done", "archived"] {
            let model = makeModel()
            var task = makeTask(id: "target", name: "Target", status: status)
            task.prURL = "https://github.com/example/repo/pull/42"
            model.applyEventForTest(makeWorkTreeEvent(tasks: [task]))
            var result: EngineRevealResult?
            XCTAssertEqual(
                model.revealWorkCard("target", productID: "prod_test") { result = $0 },
                .revealed(cardID: "target"), status
            )
            XCTAssertNil(result, status)
            XCTAssertNil(model.revealHighlightID, status)
            model.confirmReveal(cardID: "target", generation: model.revealGeneration)
            guard case .success = result else { return XCTFail("expected visible \(status) card") }
            XCTAssertEqual(model.revealHighlightID, "target", status)
        }
    }

    func testNoVisibleCardNeverReportsSuccess() {
        let model = makeModel()
        let deadlines = captureRevealDeadlines(of: model)
        model.applyEventForTest(makeWorkTreeEvent(tasks: [makeTask(id: "done", name: "Done", status: "done")]))
        var result: EngineRevealResult?
        model.revealWorkCard("done", productID: "prod_test") { result = $0 }
        XCTAssertNil(result, "scheduling a scroll is not success")
        XCTAssertNil(model.revealHighlightID)
        XCTAssertEqual(deadlines.armed.count, 1, "a visibility deadline is armed for the scheduled scroll")
        // No viewport ever confirms the card; the deadline elapses.
        deadlines.fire(0)
        guard case .failure(.internalFailure(let reason)) = result else {
            return XCTFail("a card with no mounted viewport must fail")
        }
        XCTAssertTrue(reason.contains("did not become visible"))
        XCTAssertNil(model.revealScrollTarget)
        XCTAssertNil(model.revealHighlightID)
    }

    func testOnlyCurrentExactCardCanAcknowledgeReveal() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent(tasks: [
            makeTask(id: "first", name: "First"), makeTask(id: "second", name: "Second"),
        ]))
        var first: EngineRevealResult?
        var second: EngineRevealResult?
        model.revealWorkCard("first", productID: "prod_test") { first = $0 }
        let stale = model.revealGeneration
        model.revealWorkCard("second", productID: "prod_test") { second = $0 }
        guard case .failure(.internalFailure(let reason)) = first else {
            return XCTFail("superseded request must fail")
        }
        XCTAssertTrue(reason.contains("superseded"))
        model.confirmReveal(cardID: "first", generation: stale)
        model.confirmReveal(cardID: "first", generation: model.revealGeneration)
        model.confirmReveal(cardID: "second", generation: stale)
        XCTAssertNil(second)
        XCTAssertNil(model.revealHighlightID)
        model.confirmReveal(cardID: "second", generation: model.revealGeneration)
        guard case .success = second else { return XCTFail("visible exact target must succeed") }
        XCTAssertEqual(model.revealHighlightID, "second")
    }

    func testDeferredRevealResolvesAfterTreeAndStillWaitsForViewport() {
        let model = makeModel()
        var result: EngineRevealResult?
        model.revealWorkCard("later", productID: "prod_test") { result = $0 }
        XCTAssertNil(result)
        model.applyEventForTest(makeWorkTreeEvent(tasks: [makeTask(id: "later", name: "Later")]))
        XCTAssertEqual(model.revealScrollTarget, "later")
        XCTAssertNil(result)
        model.confirmReveal(cardID: "later", generation: model.revealGeneration)
        guard case .success = result else { return XCTFail("expected confirmed success") }
    }

    func testDelayedTreeGetsFullVisibilityDeadline() {
        let model = makeModel()
        let deadlines = captureRevealDeadlines(of: model)
        var result: EngineRevealResult?
        model.revealWorkCard("later", productID: "prod_test") { result = $0 }
        let treeDeadline = model.revealDeadlineToken
        XCTAssertEqual(deadlines.armed.count, 1, "waiting for the tree arms a deadline")
        model.applyEventForTest(makeWorkTreeEvent(tasks: [makeTask(id: "later", name: "Later")]))
        XCTAssertNotEqual(model.revealDeadlineToken, treeDeadline)
        XCTAssertEqual(deadlines.armed.count, 2, "the tree's arrival arms a fresh visibility deadline")
        // The original tree deadline elapses after the tree arrived.
        deadlines.fire(0)
        XCTAssertNil(result, "the original tree deadline must not expire the visibility phase")
        model.confirmReveal(cardID: "later", generation: model.revealGeneration)
        guard case .success = result else { return XCTFail("expected confirmed success") }
        // The visibility deadline elapsing after confirmation changes nothing.
        deadlines.fire(1)
        guard case .success = result else { return XCTFail("a stale deadline must not overwrite success") }
    }

    func testEngineRevealOfAProjectFocusesTheProjectBoard() {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent())
        model.setNavigationMode(.agents)
        XCTAssertEqual(model.navigationMode, .agents)

        model.applyEventForTest(.engineRequest(
            requestId: "reveal-proj",
            request: .revealWorkItem(workItemId: "proj_test", productId: "prod_test")
        ))

        XCTAssertEqual(model.navigationMode, .work)
        XCTAssertEqual(model.currentSelectedProductID, "prod_test")
        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test"])
    }

    func testEngineRevealOfAProjectIdSucceedsBeforeTheTreeLoads() {
        let model = makeModel()
        model.setNavigationMode(.agents)
        XCTAssertNil(model.project(withID: "proj_other"))

        model.applyEventForTest(.engineRequest(
            requestId: "reveal-proj",
            request: .revealWorkItem(workItemId: "proj_other", productId: "prod_test")
        ))

        XCTAssertEqual(model.navigationMode, .work)
        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_other"])
    }

    func testEngineRevealOfAProjectClearsFiltersAndSupersedesPendingCardReveal() {
        let model = makeModel()
        let task = makeTask(id: "task_in_proj", name: "Project task", projectID: "proj_test")
        let chore = makeTask(id: "chore_1", name: "Chore", projectID: nil, kind: "chore")
        model.applyEventForTest(makeWorkTreeEvent(tasks: [task], chores: [chore]))
        model.filterToChoresOnly = true
        model.showBlockedOnly = true
        model.workSearchText = "nomatch"
        XCTAssertFalse(model.visibleWorkItems.map(\.id).contains("task_in_proj"))

        var pendingResult: EngineRevealResult?
        model.revealWorkCard("missing_card", productID: "prod_test") { pendingResult = $0 }
        XCTAssertEqual(model.pendingRevealScrollID, "missing_card")

        model.filterToChoresOnly = true
        model.showBlockedOnly = true
        model.workSearchText = "nomatch"

        var projectResult: EngineRevealResult?
        model.handleEngineRevealWorkItem("proj_test", productID: "prod_test") { projectResult = $0 }

        guard case .success = projectResult else {
            return XCTFail("expected project reveal to succeed, got \(String(describing: projectResult))")
        }
        guard case .failure(.internalFailure(let reason)) = pendingResult else {
            return XCTFail("expected pending card reveal to be superseded, got \(String(describing: pendingResult))")
        }
        XCTAssertTrue(reason.contains("superseded"))
        XCTAssertNil(model.pendingRevealScrollID)
        XCTAssertFalse(model.filterToChoresOnly)
        XCTAssertFalse(model.showBlockedOnly)
        XCTAssertEqual(model.workSearchText, "")
        XCTAssertEqual(model.selectedProjectFilterIDs, ["proj_test"])
        XCTAssertTrue(model.visibleWorkItems.map(\.id).contains("task_in_proj"))
    }

    func testThreadRevealLabelsUpdateWhenTheWorkTreeLoads() {
        let model = makeModel()
        let projectLink = CoordinatorThreadLink(kind: .project, targetId: "proj_test", productId: "prod_test")
        let taskLink = CoordinatorThreadLink(kind: .workItem, targetId: "task_1", productId: "prod_test")
        let choreLink = CoordinatorThreadLink(kind: .workItem, targetId: "chore_1", productId: "prod_test")
        let investigationLink = CoordinatorThreadLink(kind: .workItem, targetId: "inv_1", productId: "prod_test")
        let revisionLink = CoordinatorThreadLink(kind: .workItem, targetId: "rev_1", productId: "prod_test")
        model.coordinatorChat.threads.loadFixture(
            threads: [
                CoordinatorThreadSummary(
                    id: "thr_1",
                    primaryProductId: "prod_test",
                    title: "Cache rollout",
                    links: [projectLink, taskLink, choreLink, investigationLink, revisionLink]
                ),
            ],
            selectedProductId: "prod_test",
            productSlugs: ["prod_test": "test"]
        )
        XCTAssertEqual(model.coordinatorChat.threads.chipLabel(for: projectLink), "Project")
        XCTAssertEqual(model.coordinatorChat.threads.chipLabel(for: taskLink), "Work item")
        XCTAssertEqual(model.coordinatorChat.threads.chipLabel(for: choreLink), "Work item")
        XCTAssertEqual(model.coordinatorChat.threads.chipLabel(for: investigationLink), "Work item")
        XCTAssertEqual(model.coordinatorChat.threads.chipLabel(for: revisionLink), "Work item")

        var project = WorkProject(
            id: "proj_test",
            productID: "prod_test",
            name: "Test Project",
            slug: "test-project",
            description: "",
            goal: "",
            status: "active",
            priority: "medium",
            createdAt: "2026-05-26T00:00:00Z",
            updatedAt: "2026-05-26T00:00:00Z"
        )
        project.shortID = 3
        var task = makeTask(id: "task_1", name: "Task", projectID: "proj_test")
        task.shortID = 11
        var chore = makeTask(id: "chore_1", name: "Chore", projectID: nil, kind: "chore")
        chore.shortID = 12
        var investigation = makeTask(id: "inv_1", name: "Investigation", projectID: nil, kind: "investigation")
        investigation.shortID = 13
        var revision = makeTask(
            id: "rev_1", name: "Revision", status: "doing", projectID: nil, kind: "revision", parentTaskId: "chore_1"
        )
        revision.shortID = 14
        model.applyEventForTest(.workTree(
            product: model.products[0],
            projects: [project],
            tasks: [task, investigation, revision],
            chores: [chore],
            taskRuntimes: [],
            dependencies: [],
            ideas: []
        ))
        XCTAssertEqual(model.coordinatorChat.threads.chipLabel(for: projectLink), ShortIDLabel.project(3))
        XCTAssertEqual(model.coordinatorChat.threads.chipLabel(for: taskLink), ShortIDLabel.task(11))
        XCTAssertEqual(model.coordinatorChat.threads.chipLabel(for: choreLink), ShortIDLabel.task(12))
        XCTAssertEqual(model.coordinatorChat.threads.chipLabel(for: investigationLink), ShortIDLabel.task(13))
        XCTAssertEqual(model.coordinatorChat.threads.chipLabel(for: revisionLink), ShortIDLabel.task(14))
    }

    func testLoadedTreeMissingDeferredTargetFailsWithReason() {
        let model = makeModel()
        var result: EngineRevealResult?
        model.revealWorkCard("missing", productID: "prod_test") { result = $0 }
        model.applyEventForTest(makeWorkTreeEvent())
        guard case .failure(.internalFailure(let reason)) = result else {
            return XCTFail("a loaded tree without the target must fail")
        }
        XCTAssertTrue(reason.contains("missing"))
        XCTAssertTrue(reason.contains("no card"))
    }

    func testRevealDoneItemOutsideLoadedWindowThenActiveItemBothSucceedWithoutFullHistory() throws {
        let model = makeModel()
        let now = Date()
        let todayStamp = String(Int64(now.timeIntervalSince1970))
        let yesterdayStamp = String(Int64(now.addingTimeInterval(-86_400).timeIntervalSince1970))

        var todayDone = makeTask(id: "chore_today", name: "Merged today", status: "done", projectID: nil, kind: "chore")
        todayDone.completedAt = todayStamp
        let activeReview = makeTask(id: "task_active_review", name: "In review task", status: "in_review")

        let selection = WorkDoneSelection(now: now)
        let summaries = [
            WorkDoneSummary(["id": "today", "expanded": true, "total_count": 1, "chore_count": 1])!,
            WorkDoneSummary(["id": "yesterday", "expanded": false, "total_count": 1, "chore_count": 1])!,
            WorkDoneSummary(["id": "earlier", "expanded": false, "total_count": 5000, "chore_count": 5000])!,
        ]
        model.applyEventForTest(.workTree(
            product: model.products[0],
            projects: [WorkProject(
                id: "proj_test", productID: "prod_test", name: "Test Project", slug: "test-project",
                description: "", goal: "", status: "active", priority: "medium",
                createdAt: todayStamp, updatedAt: todayStamp
            )],
            tasks: [activeReview],
            chores: [todayDone],
            taskRuntimes: [],
            dependencies: [],
            ideas: [],
            doneMetadata: WorkDoneMetadata(selection: selection, summaries: summaries)
        ))
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        defer {
            model.applyEventForTest(.disconnected)
            model.engine.outboundRecorder = nil
        }

        // 1. Reveal a done chore from Yesterday (omitted from the loaded window).
        var doneResult: EngineRevealResult?
        XCTAssertEqual(
            model.revealWorkCard("chore_yesterday", productID: "prod_test") { doneResult = $0 },
            .deferred
        )
        XCTAssertFalse(
            requests.contains { req in
                guard req["type"] as? String == "get_work_tree",
                      let sel = req["done_sections"] as? [String: Any],
                      let expanded = sel["expanded_buckets"] as? [String] else { return false }
                return expanded.contains("earlier")
            },
            "revealing a Yesterday chore must never expand the 5000-row Earlier bucket"
        )
        let patchReq = try XCTUnwrap(requests.first { $0["type"] as? String == "get_work_runtime_patch" })
        XCTAssertEqual(patchReq["item_ids"] as? [String], ["chore_yesterday"])
        let lookupID = try XCTUnwrap(model.revealLookup.requestID)

        var yesterdayChore = makeTask(
            id: "chore_yesterday", name: "Merged yesterday", status: "done", projectID: nil, kind: "chore"
        )
        yesterdayChore.completedAt = yesterdayStamp
        model.applyEventForTest(.workRuntimePatch(
            productId: "prod_test",
            cards: [WorkRuntimePatchCard(
                item: .chore(yesterdayChore),
                runtime: WorkTaskRuntime(workItemID: yesterdayChore.id, executionStatus: nil, runStatus: nil,
                                         executionID: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)
            )],
            absent: [],
            isComplete: true,
            requestId: lookupID,
            revision: nil
        ))

        XCTAssertTrue(model.engine.doneRequests.isPinned("yesterday", productID: "prod_test"))
        XCTAssertFalse(model.engine.doneRequests.isPinned("earlier", productID: "prod_test"))
        let yesterdaySection = try XCTUnwrap(model.workSections(in: .done).first { $0.id == "done-yesterday" })
        XCTAssertEqual(yesterdaySection.expandedOverride, true)
        XCTAssertTrue(yesterdaySection.items.contains { $0.id == "chore_yesterday" })
        XCTAssertEqual(model.revealScrollTarget, "chore_yesterday")
        model.confirmReveal(cardID: "chore_yesterday", generation: model.revealGeneration)
        guard case .success = doneResult else {
            return XCTFail("expected Yesterday done chore reveal to succeed, got \(String(describing: doneResult))")
        }
        XCTAssertEqual(model.revealHighlightID, "chore_yesterday")

        // 2. Reveal an active in-review task right afterwards.
        var activeResult: EngineRevealResult?
        XCTAssertEqual(
            model.revealWorkCard("task_active_review", productID: "prod_test") { activeResult = $0 },
            .revealed(cardID: "task_active_review")
        )
        XCTAssertEqual(model.revealScrollTarget, "task_active_review")
        model.confirmReveal(cardID: "task_active_review", generation: model.revealGeneration)
        guard case .success = activeResult else {
            return XCTFail("expected active task reveal to succeed, got \(String(describing: activeResult))")
        }
        XCTAssertEqual(model.revealHighlightID, "task_active_review")
    }

    func testRevealDeletedItemFailsFastWithSpecificReadableMessageWithoutWaitingForDeadline() throws {
        let model = makeModel()
        let deadlines = captureRevealDeadlines(of: model)
        model.applyEventForTest(makeWorkTreeEvent(tasks: [makeTask(id: "live", name: "Live")]))
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        defer { model.applyEventForTest(.disconnected) }

        var result: EngineRevealResult?
        XCTAssertEqual(
            model.revealWorkCard("task_deleted", productID: "prod_test") { result = $0 },
            .deferred
        )
        XCTAssertEqual(deadlines.armed.count, 1)
        let lookupID = try XCTUnwrap(model.revealLookup.requestID)
        model.applyEventForTest(.workRuntimePatch(
            productId: "prod_test",
            cards: [],
            absent: ["task_deleted"],
            isComplete: true,
            requestId: lookupID,
            revision: nil
        ))
        // Must fail immediately when absence is returned — before any deadline fires.
        guard case .failure(.internalFailure(let reason)) = result else {
            return XCTFail("deleted item must fail fast, got \(String(describing: result))")
        }
        XCTAssertTrue(reason.contains("deleted or archived"), "got: \(reason)")
        XCTAssertFalse(reason.contains("work tree did not arrive"), "got: \(reason)")

        // In-app reveal errors strip internal RPC prefix and leave unrelated viewers untouched.
        model.executionsInFlightTaskIDs.insert("live")
        model.applyEventForTest(.workError(
            message: "reveal_work_item: boss/T7 (\"Old item\") was deleted and is no longer on the board.",
            requestId: "req-reveal"
        ))
        XCTAssertEqual(model.workErrorMessage, "boss/T7 (\"Old item\") was deleted and is no longer on the board.")
        XCTAssertTrue(model.executionsInFlightTaskIDs.contains("live"))
    }

    func testRevealTaskInArchivedProjectEnablesArchivedProjectsForSessionWithoutPersisting() {
        let model = makeModel()
        let archivedProject = WorkProject(
            id: "proj_archived",
            productID: "prod_test",
            name: "Archived Project",
            slug: "archived-project",
            description: "",
            goal: "",
            status: "archived",
            priority: "medium",
            createdAt: "2026-05-26T00:00:00Z",
            updatedAt: "2026-05-26T00:00:00Z"
        )
        let archivedProjectTask = makeTask(
            id: "task_in_archived_project",
            name: "Visible when archived projects shown",
            status: "done",
            projectID: "proj_archived"
        )
        model.applyEventForTest(.workTree(
            product: model.products[0],
            projects: [archivedProject],
            tasks: [archivedProjectTask],
            chores: [],
            taskRuntimes: [],
            dependencies: [],
            ideas: []
        ))
        XCTAssertFalse(model.showArchivedProjects)
        XCTAssertFalse(model.visibleWorkItems.contains { $0.id == archivedProjectTask.id })

        var result: EngineRevealResult?
        XCTAssertEqual(
            model.revealWorkCard(archivedProjectTask.id, productID: "prod_test") { result = $0 },
            .revealed(cardID: archivedProjectTask.id)
        )
        XCTAssertTrue(model.showArchivedProjects, "reveal must show archived projects for the session")
        XCTAssertFalse(model.defaults.bool(forKey: model.showArchivedProjectsDefaultsKey))
        XCTAssertTrue(model.visibleWorkItems.contains { $0.id == archivedProjectTask.id })
        XCTAssertEqual(model.revealScrollTarget, archivedProjectTask.id)
        model.confirmReveal(cardID: archivedProjectTask.id, generation: model.revealGeneration)
        guard case .success = result else {
            return XCTFail("expected task in archived project to reveal, got \(String(describing: result))")
        }
    }

    func testRevealAutomationDoneChoreFromNavigatorPromotesToKanbanWithoutLosingCard() throws {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent())
        model.navigator.mode = .navigator
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        defer { model.applyEventForTest(.disconnected) }

        var result: EngineRevealResult?
        XCTAssertEqual(
            model.revealWorkCard("chore_auto_done", productID: "prod_test") { result = $0 },
            .deferred
        )
        let historyReqID = try XCTUnwrap(model.doneHistoryReveal.requestID)
        var autoChore = makeTask(
            id: "chore_auto_done", name: "Nightly sweep", status: "done", projectID: nil, kind: "chore"
        )
        autoChore.sourceAutomationId = "auto_1"
        autoChore.navigator = nil
        model.receiveDoneHistory(
            WorkDoneHistoryPage(
                productID: "prod_test",
                rootIDs: [autoChore.id],
                tasks: [autoChore],
                runtimes: [],
                nextCursor: nil
            ),
            requestID: historyReqID
        )
        XCTAssertEqual(model.navigator.mode, .kanban)
        XCTAssertEqual(model.revealScrollTarget, autoChore.id)
        model.confirmReveal(cardID: autoChore.id, generation: model.revealGeneration)
        guard case .success = result else {
            return XCTFail("expected automation done chore fallback to Kanban to succeed")
        }
    }

    // MARK: - Helpers

    /// Captured reveal deadlines, fired by the test instead of waiting
    /// out the real interval.
    @MainActor
    private final class CapturedDeadlines {
        var armed: [@MainActor () -> Void] = []
        func fire(_ index: Int) {
            guard armed.indices.contains(index) else {
                return XCTFail("no reveal deadline \(index) was armed (\(armed.count) armed)")
            }
            armed[index]()
        }
    }

    private func captureRevealDeadlines(of model: ChatViewModel) -> CapturedDeadlines {
        let deadlines = CapturedDeadlines()
        model.revealDeadlineScheduler = { deadlines.armed.append($0) }
        return deadlines
    }

    func testRevealIgnoresUnrelatedTreeOnLoadedBoardAndRejectsOldSelection() throws {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent())
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        defer { model.applyEventForTest(.disconnected) }
        model.noteWorkTreeRequested(productID: "prod_test", requestID: "unrelated")
        XCTAssertEqual(model.revealWorkCard("target", productID: "prod_test"), .deferred)
        let requestID = try XCTUnwrap(model.revealLookup.requestID)
        var target = makeTask(id: "target", name: "Yesterday", status: "done")
        target.completedAt = String(Int64(Date().addingTimeInterval(-86_400).timeIntervalSince1970))
        let oldSelection = model.engine.doneRequests.current(productID: "prod_test") ?? WorkDoneSelection()
        model.applyEventForTest(.workRuntimePatch(
            productId: "prod_test", cards: [revealPatch(target)], absent: [], isComplete: true,
            requestId: requestID, revision: 10
        ))
        XCTAssertEqual(model.revealScrollTarget, "target")
        XCTAssertTrue(model.engine.doneRequests.isPinned("yesterday", productID: "prod_test"))
        XCTAssertFalse(model.acceptDoneSelection(WorkDoneMetadata(selection: oldSelection), productID: "prod_test"))
        model.applyEventForTest(.workTree(
            product: model.products[0], projects: [], tasks: [], chores: [], taskRuntimes: [],
            dependencies: [], ideas: [], requestId: "unrelated", revision: 10,
            doneMetadata: WorkDoneMetadata(selection: oldSelection)
        ))
        XCTAssertNotNil(model.boardTask(withID: "target"))
        model.failBoardRead(requestID: "unrelated")
        XCTAssertEqual(model.revealScrollTarget, "target")
    }

    func testNavigatorTreeCanOmitKanbanPinsUntilReturningToKanban() {
        let model = makeModel()
        model.engine.doneRequests.pin("yesterday", productID: "prod_test", expanded: true)
        model.navigator.mode = .navigator
        model.engine.doneRequests.setPagedHistory(true, productID: "prod_test")
        let paged = model.engine.doneRequests.selection(productID: "prod_test", requestID: "navigator-tree")
        XCTAssertTrue(model.acceptDoneSelection(WorkDoneMetadata(selection: paged), productID: "prod_test"))
        model.navigator.mode = .kanban
        XCTAssertFalse(model.acceptDoneSelection(WorkDoneMetadata(selection: paged), productID: "prod_test"))
    }

    func testBufferedRevealRereadsAfterNewerTreeOrMutation() throws {
        for newerTree in [false, true] {
            let model = makeModel()
            model.isConnected = true
            model.engine.simulateConnectedForTesting = true
            defer { model.applyEventForTest(.disconnected) }
            XCTAssertEqual(model.revealWorkCard("target", productID: "prod_test"), .deferred)
            model.boardReadFences["prod_test"]?.trees.removeAll()
            model.noteWorkTreeRequested(productID: "prod_test", requestID: "cold-tree")
            let requestID = try XCTUnwrap(model.revealLookup.requestID)
            let target = makeTask(id: "target", name: "Old value")
            model.applyEventForTest(.workRuntimePatch(
                productId: "prod_test", cards: [revealPatch(target)], absent: [], isComplete: true,
                requestId: requestID, revision: 10
            ))
            XCTAssertTrue(model.revealLookup.received)
            if newerTree {
                XCTAssertTrue(model.acceptWorkTree(productID: "prod_test", requestID: "cold-tree", revision: 11))
            } else {
                model.noteBoardRevision(11, item: .task(target))
                model.failBoardRead(requestID: "cold-tree")
            }
            model.finishPendingDoneReveal(productID: "prod_test")
            XCTAssertNil(model.boardTask(withID: "target"))
            let retry = try XCTUnwrap(model.revealLookup.requestID)
            XCTAssertNotEqual(retry, requestID)
            model.applyEventForTest(.workRuntimePatch(
                productId: "prod_test", cards: [], absent: ["target"], isComplete: true,
                requestId: retry, revision: 12
            ))
            XCTAssertNil(model.boardTask(withID: "target"))
            XCTAssertEqual(model.boardReadFences["prod_test"]?.revision, 12)
        }
    }

    func testFailedLastTreeWakesBufferedReveal() throws {
        let model = makeModel()
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        defer { model.applyEventForTest(.disconnected) }
        _ = model.revealWorkCard("target", productID: "prod_test")
        model.boardReadFences["prod_test"]?.trees.removeAll()
        model.noteWorkTreeRequested(productID: "prod_test", requestID: "cold-tree")
        let requestID = try XCTUnwrap(model.revealLookup.requestID)
        model.applyEventForTest(.workRuntimePatch(
            productId: "prod_test", cards: [revealPatch(makeTask(id: "target", name: "Target", projectID: nil))],
            absent: [], isComplete: true, requestId: requestID, revision: 10
        ))
        XCTAssertNil(model.revealScrollTarget)
        model.failBoardRead(requestID: "cold-tree")
        XCTAssertEqual(model.revealScrollTarget, "target")
        XCTAssertEqual(model.boardReadFences["prod_test"]?.revision, 10)
    }

    func testIncompleteRevealReplyReportsReadFailureInsteadOfDeletion() throws {
        let model = makeModel()
        model.applyEventForTest(makeWorkTreeEvent())
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        defer { model.applyEventForTest(.disconnected) }
        var result: EngineRevealResult?
        _ = model.revealWorkCard("target", productID: "prod_test") { result = $0 }
        let requestID = try XCTUnwrap(model.revealLookup.requestID)
        model.applyEventForTest(.workRuntimePatch(
            productId: "prod_test", cards: [], absent: ["target"], isComplete: false,
            requestId: requestID, revision: 100
        ))
        guard case .failure(.internalFailure(let reason)) = result else { return XCTFail("Expected read error") }
        XCTAssertTrue(reason.contains("completely read"))
        XCTAssertFalse(reason.contains("deleted"))
        XCTAssertNotEqual(model.boardReadFences["prod_test"]?.revision, 100)
    }

    private func revealPatch(_ task: WorkTask) -> WorkRuntimePatchCard {
        WorkRuntimePatchCard(item: .task(task), runtime: WorkTaskRuntime(
            workItemID: task.id, executionStatus: nil, runStatus: nil, executionID: nil,
            dispatchWaitReason: nil, dispatchWaitSince: nil
        ))
    }

    private func makeTask(
        id: String,
        name: String,
        status: String = "todo",
        projectID: String? = "proj_test",
        kind: String = "task",
        parentTaskId: String? = nil
    ) -> WorkTask {
        var task = WorkTask(
            id: id,
            productID: "prod_test",
            projectID: projectID,
            kind: kind,
            name: name,
            description: "",
            status: status,
            priority: "medium",
            ordinal: nil,
            prURL: nil,
            deletedAt: nil,
            createdAt: "2026-05-26T00:00:00Z",
            updatedAt: "2026-05-26T00:00:00Z"
        )
        task.parentTaskId = parentTaskId
        task.boardFoldedRevision = kind == "revision" && (status == "in_review" || status == "done")
        return task
    }

    private func makeWorkTreeEvent(
        tasks: [WorkTask] = [], chores: [WorkTask] = [], productID: String = "prod_test"
    ) -> EngineEvent {
        let project = WorkProject(
            id: "proj_test",
            productID: "prod_test",
            name: "Test Project",
            slug: "test-project",
            description: "",
            goal: "",
            status: "active",
            priority: "medium",
            createdAt: "2026-05-26T00:00:00Z",
            updatedAt: "2026-05-26T00:00:00Z"
        )
        return .workTree(
            product: WorkProduct(
                id: productID,
                name: "Test Product",
                slug: "test",
                description: "",
                repoRemoteURL: "https://github.com/org/repo.git",
                status: "active",
                createdAt: "2026-05-26T00:00:00Z",
                updatedAt: "2026-05-26T00:00:00Z"
            ),
            projects: [project],
            tasks: tasks,
            chores: chores,
            taskRuntimes: [],
            dependencies: [],
            ideas: []
        )
    }

    private func makeModel() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.products = [
            WorkProduct(
                id: "prod_test",
                name: "Test Product",
                slug: "test",
                description: "",
                repoRemoteURL: "https://github.com/org/repo.git",
                status: "active",
                createdAt: "2026-05-26T00:00:00Z",
                updatedAt: "2026-05-26T00:00:00Z"
            )
        ]
        model.selectWorkProduct("prod_test")
        return model
    }
}
