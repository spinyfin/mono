import XCTest
@testable import Boss

/// `deferredScopeActionInFlightIDs` drives the popover row's disabled
/// "acting" state (see `ChatViewModel.deferredScopeActionInFlightIDs`).
/// Mirrors `MergeWhenReadyFeedbackTests`' coverage of the sibling
/// `mergingWhenReadyIDs` in-flight guard.
@MainActor
final class DeferredScopeInFlightTests: XCTestCase {

    func testAcceptWhileDisconnectedSurfacesErrorWithoutMarkingInFlight() {
        let model = makeModel()
        XCTAssertFalse(model.isConnected)

        model.acceptDeferredScopeAttention(id: "attn_1")

        XCTAssertNil(model.workErrorMessage)
        XCTAssertTrue(model.disconnectedActionNotice?.contains("try again") == true)
        XCTAssertFalse(model.deferredScopeActionInFlightIDs.contains("attn_1"))
        XCTAssertTrue(model.engine.hasUnsentAction(kind: "accept_deferred_scope_attention"))
    }

    func testCreateTaskWhileDisconnectedShowsRetryNotice() {
        let model = makeModel()
        model.createTaskFromDeferredScopeAttention(attentionID: "attn_1")
        XCTAssertNil(model.workErrorMessage)
        XCTAssertTrue(model.disconnectedActionNotice?.contains("try again") == true)
        XCTAssertTrue(model.deferredScopeActionInFlightIDs.isEmpty)
        XCTAssertTrue(model.engine.hasUnsentAction(kind: "create_task_from_deferred_scope_attention"))
    }

    func testCreateTaskWhileAlreadyInFlightIsANoOp() {
        let model = makeModel()
        model.deferredScopeActionInFlightIDs.insert("attn_1")
        model.workErrorMessage = nil

        model.createTaskFromDeferredScopeAttention(attentionID: "attn_1")

        XCTAssertNil(model.workErrorMessage, "a duplicate tap while in flight must not re-guard or surface an error")
        XCTAssertTrue(model.deferredScopeActionInFlightIDs.contains("attn_1"))
    }

    func testAttentionItemUpdatedPushClearsInFlightID() {
        let model = makeModel()
        model.deferredScopeActionInFlightIDs.insert("attn_1")

        model.applyEventForTest(.attentionItemUpdated(item: makeDeferredScopeItem(id: "attn_1")))

        XCTAssertFalse(model.deferredScopeActionInFlightIDs.contains("attn_1"))
    }

    func testWorkErrorClearsAllInFlightIDs() {
        let model = makeModel()
        model.deferredScopeActionInFlightIDs = ["attn_1", "attn_2"]

        model.applyEventForTest(.workError(message: "boom", requestId: nil))

        XCTAssertTrue(model.deferredScopeActionInFlightIDs.isEmpty)
    }

    func testDisconnectClearsAllInFlightIDs() {
        let model = makeModel()
        model.deferredScopeActionInFlightIDs = ["attn_1", "attn_2"]

        model.applyEventForTest(.disconnected)

        XCTAssertTrue(model.deferredScopeActionInFlightIDs.isEmpty, "a request in flight when the link drops can never complete")
    }

    func testDeferredWorkIndexRebuildsAfterIncrementalAndBulkUpdates() {
        let model = makeModel()
        let root = makeTask("root")
        var revision = makeTask("revision", kind: "revision")
        revision.parentTaskId = root.id
        var nested = makeTask("nested", kind: "revision")
        nested.parentTaskId = revision.id
        var followup = makeTask("followup")
        followup.createdVia = "deferred-scope:revision:proposal"
        model.choresByProductID["product"] = [root, followup]
        model.productLevelRevisionsByProductID["product"] = [nested, revision]

        XCTAssertEqual(model.deferredWorkIndex.rootByTaskID[nested.id], root.id)
        XCTAssertEqual(model.deferredWorkIndex.followupIDsByRootID[root.id], [followup.id])
        XCTAssertEqual(model.deferredWorkIndex.originByFollowupID[followup.id], revision.id)
        XCTAssertNotNil(model.cachedDeferredWorkIndex)
        let cached = model.deferredWorkIndex
        for _ in 0..<10 {
            XCTAssertTrue(model.deferredWorkIndex === cached)
            XCTAssertEqual(model.deferredWorkIndex.followupIDsByRootID[root.id], [followup.id])
        }

        followup.status = "archived"
        model.applyIncrementalTaskUpdate(followup, isChore: true)
        XCTAssertNil(model.cachedDeferredWorkIndex)
        XCTAssertNil(model.deferredWorkIndex.followupIDsByRootID[root.id])
        followup.status = "todo"
        model.choresByProductID["product"] = [root, followup]
        XCTAssertEqual(model.deferredWorkIndex.followupIDsByRootID[root.id], [followup.id])
        model.choresByProductID = [:]
        XCTAssertNil(model.deferredWorkIndex.originByFollowupID[followup.id])
    }

    func testDeferredWorkFallbacksAndDependencyInvalidation() {
        let model = makeModel()
        var root = makeTask("root")
        root.shortID = 1
        let other = makeTask("other")
        var followup = makeTask("followup", kind: "followup")
        followup.name = "Deferred: remaining work"
        followup.originTaskShortId = 1
        model.tasksByProjectID["project"] = [root, other]
        model.productLevelTasksByProductID["product"] = [followup]
        XCTAssertEqual(model.deferredWorkIndex.originByFollowupID[followup.id], root.id)
        model.dependenciesByProductID["product"] = [
            WorkItemDependency(dependentID: followup.id, prerequisiteID: other.id, relation: "blocks")
        ]
        XCTAssertEqual(model.deferredWorkIndex.followupIDsByRootID[other.id], [followup.id])
        XCTAssertNil(model.deferredWorkIndex.followupIDsByRootID[root.id])
        followup.deletedAt = "2026-01-01"
        model.productLevelTasksByProductID["product"] = [followup]
        XCTAssertNil(model.deferredWorkIndex.followupIDsByRootID[other.id])
    }

    func testCyclesAndDuplicateBucketsDoNotDuplicateFollowups() {
        let model = makeModel()
        var first = makeTask("first", kind: "revision")
        var second = makeTask("second", kind: "revision")
        first.parentTaskId = second.id
        second.parentTaskId = first.id
        var followup = makeTask("followup")
        followup.createdVia = "deferred-scope:second:proposal"
        model.tasksByProjectID["project"] = [first, second, followup]
        model.choresByProductID["product"] = [followup]
        XCTAssertEqual(model.deferredWorkIndex.rootByTaskID[first.id], first.id)
        XCTAssertEqual(model.deferredWorkIndex.rootByTaskID[second.id], first.id)
        XCTAssertEqual(model.deferredWorkIndex.followupIDsByRootID[first.id], [followup.id])
    }

    func testAttentionCachePreservesSourceFilteringAndRefreshes() {
        let model = makeModel()
        model.selectedWorkProductID = "product"
        let entry = DeferredScopeAttention(item: makeDeferredScopeItem(id: "attention"), sourceWorkItemID: "root")
        model.deferredScopeAttentionsByProductID["product"] = [entry]
        XCTAssertEqual(model.deferredScopeAttentions(forWorkItemID: "root").map(\.id), ["attention"])
        XCTAssertTrue(model.deferredScopeAttentions(forWorkItemID: "revision").isEmpty)
        model.applyEventForTest(.deferredScopeAttentionsList(productID: "product", items: []))
        XCTAssertTrue(model.deferredScopeAttentions(forWorkItemID: "root").isEmpty)
    }

    private func makeTask(_ id: String, kind: String = "chore") -> WorkTask {
        WorkTask(id: id, productID: "product", projectID: nil, kind: kind, name: id,
                 description: "", status: "todo", priority: "medium", ordinal: nil,
                 prURL: nil, deletedAt: nil, createdAt: "2026-01-01", updatedAt: "2026-01-01",
                 autostart: false)
    }

    func testLegacyAttentionIndexFollowsChangedChainRoots() {
        let model = makeModel()
        model.selectedWorkProductID = "product"
        let first = makeTask("first")
        let second = makeTask("second")
        var revision = makeTask("revision", kind: "revision")
        revision.parentTaskId = first.id
        model.choresByProductID["product"] = [first, second]
        model.productLevelRevisionsByProductID["product"] = [revision]
        model.deferredScopeAttentionsByProductID["product"] = [
            DeferredScopeAttention(item: makeDeferredScopeItem(id: "attention"), sourceWorkItemID: revision.id)
        ]
        XCTAssertEqual(model.deferredScopeAttentions(forWorkItemID: first.id).map(\.id), ["attention"])
        XCTAssertNotNil(model.cachedDeferredScopeAttentions?["product"]?[first.id])
        revision.parentTaskId = second.id
        model.applyIncrementalTaskUpdate(revision, isChore: false)
        XCTAssertTrue(model.deferredScopeAttentions(forWorkItemID: first.id).isEmpty)
        XCTAssertEqual(model.deferredScopeAttentions(forWorkItemID: second.id).map(\.id), ["attention"])
    }

    func testRevisionDeferredScopeIsVisibleOnParentCardAcrossLanesAndWhenConverted() {
        let model = makeModel()
        let product = WorkProduct(
            id: "prod_1",
            name: "Product",
            slug: "product",
            description: "",
            repoRemoteURL: "https://github.com/org/repo",
            status: "active",
            createdAt: "2026-01-01T00:00:00Z",
            updatedAt: "2026-01-01T00:00:00Z"
        )
        var parent = WorkTask(
            id: "task_parent",
            productID: "prod_1",
            projectID: nil,
            kind: "chore",
            name: "Parent PR",
            description: "",
            status: "active",
            priority: "medium",
            ordinal: nil,
            prURL: "https://github.com/org/repo/pull/274",
            deletedAt: nil,
            createdAt: "2026-01-01T00:00:00Z",
            updatedAt: "2026-01-01T00:00:00Z",
            autostart: true
        )
        parent.shortID = 4
        var revision = WorkTask(
            id: "task_rev",
            productID: "prod_1",
            projectID: nil,
            kind: "revision",
            name: "Revision 1",
            description: "",
            status: "blocked",
            priority: "medium",
            ordinal: nil,
            prURL: nil,
            deletedAt: nil,
            createdAt: "2026-01-01T00:00:00Z",
            updatedAt: "2026-01-01T00:00:00Z",
            autostart: false
        )
        revision.parentTaskId = "task_parent"
        revision.blockedReason = "awaiting_operator_answer"

        var followup = WorkTask(
            id: "task_followup",
            productID: "prod_1",
            projectID: nil,
            kind: "followup",
            name: "Deferred: Geometry group",
            description: "Deferred scope.\n\n```\n[deferred-scope] summary=\"Geometry group\" reason=\"Split review\"\n```",
            status: "blocked",
            priority: "medium",
            ordinal: nil,
            prURL: nil,
            deletedAt: nil,
            createdAt: "2026-01-01T00:00:00Z",
            updatedAt: "2026-01-01T00:00:00Z",
            autostart: true
        )
        followup.shortID = 9
        followup.blockedReason = "dependency"
        followup.createdVia = "deferred-scope:task_parent:prop_1"
        followup.originTaskShortId = 4

        model.products = [product]
        model.selectedWorkProductID = "prod_1"
        model.choresByProductID["prod_1"] = [parent, followup]
        model.productLevelRevisionsByProductID["prod_1"] = [revision]
        model.rebuildTaskIndex()
        model.dependenciesByProductID["prod_1"] = [
            WorkItemDependency(dependentID: "task_followup", prerequisiteID: "task_parent", relation: "blocks")
        ]

        let resolvedForParent = model.deferredScopeAttentions(forWorkItemID: "task_parent")
        XCTAssertEqual(resolvedForParent.map { $0.id }, ["task_followup"])
        XCTAssertEqual(resolvedForParent[0].item.title, "T9: Deferred: Geometry group")

        let resolvedForRevision = model.deferredScopeAttentions(forWorkItemID: "task_rev")
        XCTAssertEqual(resolvedForRevision.map { $0.id }, ["task_followup"])

        XCTAssertEqual(model.deferredScopeFollowups(for: "task_parent").map { $0.id }, ["task_followup"])
        XCTAssertEqual(model.deferredScopeOrigins(for: "task_followup").map { $0.id }, ["task_parent"])

        // Card snapshot in Doing/Blocked lane (not only Review) shows the deferred-scope badge.
        let snapshot = model.workCardSnapshot(
            for: parent,
            column: .doing,
            isSelected: false,
            isFrontierHighlighted: false,
            boardStyle: .elevated,
            liveState: nil,
            now: Date()
        )
        XCTAssertTrue(snapshot.showsDeferredScopeBadge)
        XCTAssertEqual(snapshot.deferredScopeItems.map { $0.id }, ["task_followup"])
        XCTAssertNotNil(model.cachedDeferredWorkIndex)
        followup.status = "archived"
        model.choresByProductID["prod_1"] = [parent, followup]
        XCTAssertNil(model.cachedDeferredWorkIndex)
        XCTAssertTrue(model.deferredScopeAttentions(forWorkItemID: parent.id).isEmpty)
        followup.status = "blocked"
        model.choresByProductID["prod_1"] = [parent, followup]
        XCTAssertEqual(model.deferredScopeAttentions(forWorkItemID: revision.id).count, 1)

    }

    // MARK: - Helpers

    private func makeModel() -> ChatViewModel {
        ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
    }

    private func makeDeferredScopeItem(id: String) -> WorkAttentionItem {
        WorkAttentionItem(
            id: id,
            executionID: "exec_1",
            workItemID: nil,
            kind: "deferred_scope",
            status: "open",
            title: "Some deferred scope",
            bodyMarkdown: "",
            createdAt: "2026-01-01T00:00:00Z",
            resolvedAt: nil,
            convertedTaskID: nil
        )
    }
}
