import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorThreadsPaneTests: XCTestCase {
    // MARK: - Helpers

    private struct ListCall: Equatable {
        let productId: String?
        let includeClosed: Bool
        let search: String?
    }

    private final class Recorder {
        var lists: [ListCall] = []
        var closed: [String] = []
        var reopened: [String] = []
        var seen: [(String?, UInt64)] = []
        private var counter = 0

        func nextId() -> String {
            counter += 1
            return "req-\(counter)"
        }
    }

    private func makeModel(recorder: Recorder = Recorder()) -> (CoordinatorThreadsModel, Recorder) {
        let model = CoordinatorThreadsModel()
        model.listThreads = { productId, includeClosed, search in
            recorder.lists.append(ListCall(productId: productId, includeClosed: includeClosed, search: search))
            return recorder.nextId()
        }
        model.closeThread = { id in
            recorder.closed.append(id)
            return recorder.nextId()
        }
        model.reopenThread = { id in
            recorder.reopened.append(id)
            return recorder.nextId()
        }
        model.markThreadSeen = { id, ts in
            recorder.seen.append((id, ts))
            return recorder.nextId()
        }
        model.nowMs = { 5_000 }
        return (model, recorder)
    }

    private func thread(
        _ id: String,
        product: String = "prod_a",
        title: String? = nil,
        status: CoordinatorThreadStatus = .active,
        statusLine: String = "",
        activity: UInt64 = 100,
        products: [String] = [],
        links: [CoordinatorThreadLink] = [],
        reportedAt: UInt64? = nil,
        lastSeenAt: UInt64? = nil,
        updatedAt: UInt64 = 0,
        closedAt: UInt64? = nil,
        awaitingOwnerReply: Bool = false
    ) -> CoordinatorThreadSummary {
        CoordinatorThreadSummary(
            id: id,
            primaryProductId: product,
            title: title ?? id,
            statusLine: statusLine,
            status: status,
            updatedAtMs: updatedAt,
            lastActivityAtMs: activity,
            reportedAtMs: reportedAt,
            lastSeenAtMs: lastSeenAt,
            closedAtMs: closedAt,
            productIds: products.isEmpty ? [product] : products,
            links: links,
            awaitingOwnerReply: awaitingOwnerReply
        )
    }

    private func hostHeight(of view: some View, width: CGFloat = 480) -> CGFloat {
        let host = NSHostingView(rootView: view)
        host.frame = NSRect(x: 0, y: 0, width: width, height: 600)
        host.layoutSubtreeIfNeeded()
        return host.fittingSize.height
    }

    // MARK: - Decoding

    func testDecodesThreadOutcomeAndTopicUpdate() throws {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-threads-decode.sock")
        let threadPayload: [String: Any] = [
            "id": "thr_1",
            "primary_product_id": "prod_a",
            "title": "Cache rollout",
            "status_line": "Needs attention · T12 question open",
            "status": "reported",
            "creation_trigger": "ongoing_effort",
            "primary_project_id": "proj_1",
            "created_at": 10,
            "updated_at": 20,
            "last_activity_at": 30,
            "reported_at": 40,
            "last_seen_at": 35,
            "product_ids": ["prod_a", "prod_b"],
            "links": [
                ["target_kind": "project", "target_id": "proj_1", "product_id": "prod_a"],
                ["target_kind": "subagent", "target_id": "gen:x"],
            ],
        ]

        let outcome = try XCTUnwrap(client.parseCoordinatorChatOutcome([
            "type": "threads",
            "threads": [threadPayload],
            "threads_enabled": true,
        ]))
        guard case let .threads(threads, enabled) = outcome else {
            return XCTFail("expected .threads outcome, got \(outcome)")
        }
        XCTAssertTrue(enabled)
        let decoded = try XCTUnwrap(threads.first)
        XCTAssertEqual(decoded.id, "thr_1")
        XCTAssertEqual(decoded.status, .reported)
        XCTAssertEqual(decoded.creationTrigger, .ongoingEffort)
        XCTAssertEqual(decoded.reportedAtMs, 40)
        XCTAssertEqual(decoded.lastSeenAtMs, 35)
        XCTAssertEqual(decoded.productIds, ["prod_a", "prod_b"])
        XCTAssertEqual(decoded.links.map(\.kind), [.project, .subagent])
        XCTAssertTrue(decoded.needsAttention)
        XCTAssertTrue(decoded.hasUnreadReport)
        XCTAssertFalse(decoded.awaitingOwnerReply)

        let awaiting = try XCTUnwrap(client.parseCoordinatorThreadSummary([
            "id": "thr_ask", "primary_product_id": "prod_a", "title": "Retry policy",
            "status": "active", "awaiting_owner_reply": true,
        ]))
        XCTAssertTrue(awaiting.awaitingOwnerReply)
        XCTAssertEqual(awaiting.paneGroup, 0)
        XCTAssertEqual(decoded.revealTargets.map(\.targetId), ["proj_1"])

        let update = try XCTUnwrap(client.parseCoordinatorChatTopicUpdate([
            "type": "threads",
            "upserted": [threadPayload],
            "removed_ids": ["thr_gone"],
            "merged_ids": ["thr_gone": "thr_1"],
            "item_threads": [["item_uid": "gen:g:msg-1", "thread_ids": ["thr_1", "thr_2"]]],
            "threads_enabled": false,
        ]))
        XCTAssertEqual(update, .threads(
            upserted: threads,
            removedIds: ["thr_gone"],
            mergedIds: ["thr_gone": "thr_1"],
            itemThreads: [CoordinatorChatItemThreadTags(itemUid: "gen:g:msg-1", threadIds: ["thr_1", "thr_2"])],
            threadsEnabled: false
        ))

        let unknown = client.parseCoordinatorThreadSummary(["id": "t", "primary_product_id": "p", "title": "T", "status": "future"])
        XCTAssertEqual(unknown?.status, .unknown("future"))
        XCTAssertNil(client.parseCoordinatorThreadSummary(["title": "no id"]))
    }

    func testFetchAndHistoryCarryTheThreadOverlay() throws {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-threads-overlay.sock")
        let state: [String: Any] = ["phase": ["phase": "idle"], "auth_state": "authenticated", "last_seq": 1]
        let tags: [[String: Any]] = [["item_uid": "gen:g:msg-1", "thread_ids": ["thr_1"]]]
        let threadPayload: [String: Any] = [
            "id": "thr_1", "primary_product_id": "prod_a", "title": "T", "status": "active",
        ]

        let fetch = try XCTUnwrap(client.parseCoordinatorChatOutcome([
            "type": "fetch", "generation": "g", "last_seq": 1, "state": state, "items": [],
            "threads": [threadPayload], "item_threads": tags,
        ]))
        guard case let .fetch(snapshot) = fetch else { return XCTFail("expected fetch") }
        XCTAssertEqual(snapshot.threads.map(\.id), ["thr_1"])
        XCTAssertEqual(snapshot.itemThreads.map(\.itemUid), ["gen:g:msg-1"])

        let history = try XCTUnwrap(client.parseCoordinatorChatOutcome(["type": "history", "item_threads": tags]))
        guard case let .history(page) = history else { return XCTFail("expected history") }
        XCTAssertEqual(page.itemThreads.first?.threadIds, ["thr_1"])
    }

    func testThreadRequestsUseTheChatWireOperations() throws {
        func json(_ payload: [String: Any]) throws -> NSDictionary {
            try XCTUnwrap(JSONSerialization.jsonObject(
                with: JSONSerialization.data(withJSONObject: payload)
            ) as? NSDictionary)
        }
        XCTAssertEqual(
            try json(EngineClient.coordinatorChatThreadPayload(
                op: "list_threads", productId: "prod_a", includeClosed: true, search: "cache"
            )),
            ["type": "coordinator_chat", "op": "list_threads", "product_id": "prod_a",
             "include_closed": true, "search": "cache"]
        )
        XCTAssertEqual(
            try json(EngineClient.coordinatorChatThreadPayload(op: "list_threads", productId: "prod_a", includeClosed: false)),
            ["type": "coordinator_chat", "op": "list_threads", "product_id": "prod_a", "include_closed": false]
        )
        XCTAssertEqual(
            try json(EngineClient.coordinatorChatThreadPayload(op: "close_thread", threadId: "thr_1")),
            ["type": "coordinator_chat", "op": "close_thread", "thread_id": "thr_1"]
        )
        XCTAssertEqual(
            try json(EngineClient.coordinatorChatThreadPayload(op: "mark_thread_seen", seenTsMs: 1_795_000_000_000)),
            ["type": "coordinator_chat", "op": "mark_thread_seen", "seen_ts_ms": 1_795_000_000_000]
        )
    }

    // MARK: - Ordering

    func testEveryPairOfGroupsKeepsWaitingThenRunningThenUnread() {
        let waiting = thread("ask", status: .active, activity: 100, awaitingOwnerReply: true)
        let running = thread("run", status: .active, activity: 900)
        let unread = thread("unread", status: .reported, activity: 800, reportedAt: 800)
        let read = thread("read", status: .reported, activity: 700, reportedAt: 700, lastSeenAt: 700)
        let boardQuestion = thread(
            "board", status: .active, statusLine: "Needs attention · question open", activity: 500
        )

        func ids(_ threads: [CoordinatorThreadSummary]) -> [String] {
            let (model, _) = makeModel()
            model.setSelectedProduct("prod_a")
            model.applyList(threads: threads, threadsEnabled: true, requestId: nil)
            return model.visibleThreads.map(\.id)
        }

        XCTAssertEqual(ids([running, waiting]), ["ask", "run"], "waiting vs running")
        XCTAssertEqual(ids([unread, waiting]), ["ask", "unread"], "waiting vs unread")
        XCTAssertEqual(ids([unread, running]), ["run", "unread"], "running vs unread")
        XCTAssertEqual(ids([read, waiting]), ["ask", "read"], "waiting vs read result")
        XCTAssertEqual(ids([read, running]), ["run", "read"], "running vs read result")
        XCTAssertEqual(ids([read, unread]), ["unread", "read"], "unread vs read result")
        XCTAssertEqual(
            ids([boardQuestion, waiting, running, unread, read]),
            ["ask", "run", "board", "unread", "read"],
            "a board question card does not jump ahead of a chat reply the owner owes"
        )
    }

    func testOrderingAppliesOnInitialLoadAndLifecycleTransitions() {
        let (model, _) = makeModel()
        model.setSelectedProduct("prod_a")
        model.applyFetch(
            threads: [
                thread("run", status: .active, activity: 400),
                thread("unread", status: .reported, activity: 300, reportedAt: 300),
                thread("ask", status: .active, activity: 200, awaitingOwnerReply: true),
                thread("read", status: .reported, activity: 100, reportedAt: 100, lastSeenAt: 100),
            ],
            itemThreads: []
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["ask", "run", "unread", "read"])

        // The owner replied: waiting -> running, still above unread.
        model.applyUpdate(
            upserted: [thread("ask", status: .active, activity: 200)],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["run", "ask", "unread", "read"])

        // The coordinator asks again on the older thread: waiting overtakes a
        // newer thread that is still running.
        model.applyUpdate(
            upserted: [thread("ask", status: .active, activity: 200, awaitingOwnerReply: true)],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["ask", "run", "unread", "read"])

        // The owner answers, so both threads are running again.
        model.applyUpdate(
            upserted: [thread("ask", status: .active, activity: 200)],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["run", "ask", "unread", "read"])

        // Running finishes with an unread result.
        model.applyUpdate(
            upserted: [thread("run", status: .reported, activity: 400, reportedAt: 400)],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["ask", "run", "unread", "read"])

        // Coordinator asks again on the older running thread.
        model.applyUpdate(
            upserted: [thread("ask", status: .active, activity: 200, awaitingOwnerReply: true)],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["ask", "run", "unread", "read"])
    }

    func testOrderingTiesBreakByIdDescendingWithinEachGroup() {
        let (model, _) = makeModel()
        model.setSelectedProduct("prod_a")
        model.applyUpdate(
            upserted: [
                thread("unread_a", status: .reported, activity: 100, reportedAt: 100),
                thread("run_a", status: .active, activity: 100),
                thread("unread_b", status: .reported, activity: 100, reportedAt: 100),
                thread("run_b", status: .active, activity: 100),
                thread("ask_a", status: .active, activity: 100, awaitingOwnerReply: true),
                thread("ask_b", status: .active, activity: 100, awaitingOwnerReply: true),
            ],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        XCTAssertEqual(
            model.visibleThreads.map(\.id),
            ["ask_b", "ask_a", "run_b", "run_a", "unread_b", "unread_a"]
        )
    }

    func testOrderingUsesAuthoritativeStatusNotStatusLineOrUnread() {
        let (model, _) = makeModel()
        model.setSelectedProduct("prod_a")
        model.applyUpdate(
            upserted: [
                thread("looks_done", status: .active, statusLine: "Result reported in chat", activity: 100),
                thread("looks_running", status: .reported, statusLine: "Running · claude", activity: 900, reportedAt: 900),
                thread(
                    "looks_waiting",
                    status: .active,
                    statusLine: "Waiting for a reply",
                    activity: 50
                ),
            ],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["looks_done", "looks_waiting", "looks_running"])
    }

    func testATitleLongerThanFortyEightCharactersIsKeptInFull() {
        let (model, _) = makeModel()
        model.setSelectedProduct("prod_a")
        let title = "NativeLink worker rollout: skip only when a newer build is healthy"
        XCTAssertGreaterThan(title.count, 48)
        model.applyList(
            threads: [thread("long", title: title, status: .active, activity: 100)],
            threadsEnabled: true,
            requestId: nil
        )
        XCTAssertEqual(model.visibleThreads.first?.title, title)
    }

    // MARK: - Product scoping

    func testSwitchingProductReprojectsFromCacheAndRefreshesTheNewProduct() {
        let (model, recorder) = makeModel()
        model.sessionRegistered()
        model.setSelectedProduct("prod_a")
        model.setProductSlugs(["prod_a": "alpha", "prod_b": "beta"])
        model.applyUpdate(
            upserted: [
                thread("only_a", product: "prod_a", activity: 10),
                thread("only_b", product: "prod_b", activity: 20),
                thread("both", product: "prod_a", activity: 30, products: ["prod_a", "prod_b"]),
            ],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["both", "only_a"])
        XCTAssertEqual(model.otherProductSlugs(of: model.visibleThreads[0]), ["beta"])
        XCTAssertEqual(model.otherProductSlugs(of: model.visibleThreads[1]), [])

        let listsBeforeSwitch = recorder.lists.count
        model.setSelectedProduct("prod_b")
        // Re-projected synchronously, before any engine answer.
        XCTAssertEqual(model.visibleThreads.map(\.id), ["both", "only_b"])
        XCTAssertEqual(model.otherProductSlugs(of: model.visibleThreads[0]), ["alpha"])
        XCTAssertEqual(recorder.lists.count, listsBeforeSwitch + 1)
        XCTAssertEqual(recorder.lists.last?.productId, "prod_b")
        XCTAssertEqual(recorder.lists.last?.includeClosed, true)

        model.setSelectedProduct(nil)
        XCTAssertTrue(model.visibleThreads.isEmpty)
        XCTAssertFalse(model.isPaneVisible)
    }

    func testNothingIsRequestedBeforeTheSessionRegisters() {
        let (model, recorder) = makeModel()
        model.setSelectedProduct("prod_a")
        XCTAssertTrue(recorder.lists.isEmpty)
        model.sessionRegistered()
        XCTAssertEqual(recorder.lists.count, 1)
        model.connectionLost()
        model.setSelectedProduct("prod_b")
        XCTAssertEqual(recorder.lists.count, 1)
    }

    func testOpenListIsAuthoritativeButKeepsThreadsPushedAfterTheRequest() {
        let (model, _) = makeModel()
        model.sessionRegistered()
        model.setSelectedProduct("prod_a")
        model.applyUpdate(
            upserted: [thread("stale"), thread("kept")], removedIds: [], itemThreads: [], threadsEnabled: true
        )
        model.refresh() // "req-2": sent once both threads are cached
        model.applyUpdate(upserted: [thread("fresh")], removedIds: [], itemThreads: [], threadsEnabled: true)
        model.applyList(threads: [thread("kept")], threadsEnabled: true, requestId: "req-2")
        XCTAssertEqual(Set(model.visibleThreads.map(\.id)), ["kept", "fresh"])
    }

    func testLateListDoesNotOverwriteANewerPush() {
        let (model, recorder) = makeModel()
        model.sessionRegistered()
        model.setSelectedProduct("prod_a")
        model.applyUpdate(
            upserted: [thread("a", statusLine: "old", updatedAt: 10)],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        model.refresh()
        let listId = "req-\(recorder.lists.count)"
        model.applyUpdate(
            upserted: [thread("a", statusLine: "new", updatedAt: 20)],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        model.applyList(
            threads: [thread("a", statusLine: "old", updatedAt: 10)],
            threadsEnabled: true,
            requestId: listId
        )
        XCTAssertEqual(model.visibleThreads.first?.statusLine, "new")
        XCTAssertEqual(model.visibleThreads.first?.updatedAtMs, 20)
    }

    func testFetchOverlayOnlyAddsThreads() {
        let (model, _) = makeModel()
        model.setSelectedProduct("prod_a")
        model.applyUpdate(upserted: [thread("a")], removedIds: [], itemThreads: [], threadsEnabled: true)
        model.applyFetch(
            threads: [thread("b", activity: 200)],
            itemThreads: [CoordinatorChatItemThreadTags(itemUid: "gen:g:1", threadIds: ["b"])]
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["b", "a"])
        XCTAssertEqual(model.threadIds(forItemUid: "gen:g:1"), ["b"])
    }

    // MARK: - Kill switch

    func testKillSwitchHidesThePaneAndDropsCachedThreads() {
        let (model, recorder) = makeModel()
        model.sessionRegistered()
        model.setSelectedProduct("prod_a")
        model.applyUpdate(
            upserted: [thread("a"), thread("c", status: .closed)],
            removedIds: [],
            itemThreads: [CoordinatorChatItemThreadTags(itemUid: "gen:g:1", threadIds: ["a"])],
            threadsEnabled: true
        )
        XCTAssertTrue(model.isPaneVisible)

        model.applyUpdate(upserted: [], removedIds: [], itemThreads: [], threadsEnabled: false)
        XCTAssertFalse(model.threadsEnabled)
        XCTAssertFalse(model.isPaneVisible)
        XCTAssertTrue(model.visibleThreads.isEmpty)
        XCTAssertTrue(model.closedThreads.isEmpty)
        XCTAssertEqual(model.threadIds(forItemUid: "gen:g:1"), [])

        // Turning it back on re-lists open and closed threads so the Closed
        // button is reachable without waiting for a chat Fetch.
        let listsWhileOff = recorder.lists.count
        model.applyList(threads: [], threadsEnabled: true, requestId: nil)
        XCTAssertTrue(model.threadsEnabled)
        XCTAssertGreaterThan(recorder.lists.count, listsWhileOff)
        XCTAssertEqual(recorder.lists.last?.includeClosed, true)
        let reenableId = "req-\(recorder.lists.count)"
        model.applyList(
            threads: [thread("c", status: .closed)],
            threadsEnabled: true,
            requestId: reenableId
        )
        XCTAssertTrue(model.visibleThreads.isEmpty)
        XCTAssertEqual(model.closedThreads.map(\.id), ["c"])
        XCTAssertTrue(model.isPaneVisible)
    }

    // MARK: - Closed threads

    func testClosedThreadsCollapseIntoABarAndAreSearchable() {
        let (model, _) = makeModel()
        model.setSelectedProduct("prod_a")
        XCTAssertFalse(model.isPaneVisible)

        model.applyUpdate(
            upserted: [
                thread("r", title: "Cache eviction", status: .resolved),
                thread("c", title: "Docs links", status: .closed),
                thread("e", title: "Flake triage", status: .expired, statusLine: "cache agent running"),
            ],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        XCTAssertTrue(model.visibleThreads.isEmpty)
        XCTAssertEqual(model.closedCount, 3)
        XCTAssertTrue(model.isPaneVisible, "only-closed threads keep the Closed bar")
        XCTAssertEqual(Set(model.closedThreads(matching: "CACHE").map(\.id)), ["r", "e"])
        XCTAssertEqual(model.closedThreads(matching: "  ").count, 3)
        XCTAssertTrue(model.closedThreads(matching: "nothing").isEmpty)
    }

    func testClosedSearchAsksTheEngineAndKeepsOpenThreadsWhenAnswered() {
        let (model, recorder) = makeModel()
        model.sessionRegistered()
        model.setSelectedProduct("prod_a")
        model.applyUpdate(upserted: [thread("open")], removedIds: [], itemThreads: [], threadsEnabled: true)

        model.refreshClosed(search: " cache ")
        XCTAssertEqual(recorder.lists.last, ListCall(productId: "prod_a", includeClosed: true, search: "cache"))
        model.applyList(
            threads: [thread("old", title: "Cache old", status: .resolved)],
            threadsEnabled: true,
            requestId: "req-2"
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["open"], "a search answer is not an open-thread list")
        XCTAssertEqual(model.closedThreads.map(\.id), ["old"])
    }

    func testSwitchingToAProductWithOnlyClosedThreadsLoadsThem() {
        let (model, recorder) = makeModel()
        model.sessionRegistered()
        model.setSelectedProduct("prod_a")
        model.applyList(
            threads: [thread("open_a")],
            threadsEnabled: true,
            requestId: "req-\(recorder.lists.count)"
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["open_a"])

        model.setSelectedProduct("prod_b")
        XCTAssertTrue(model.visibleThreads.isEmpty)
        XCTAssertTrue(model.closedThreads.isEmpty)
        XCTAssertFalse(model.isPaneVisible)
        XCTAssertEqual(recorder.lists.last, ListCall(productId: "prod_b", includeClosed: true, search: nil))

        model.applyList(
            threads: [thread("closed_b", product: "prod_b", status: .closed)],
            threadsEnabled: true,
            requestId: "req-\(recorder.lists.count)"
        )
        XCTAssertTrue(model.visibleThreads.isEmpty)
        XCTAssertEqual(model.closedThreads.map(\.id), ["closed_b"])
        XCTAssertTrue(model.isPaneVisible)
    }

    func testRevealLabelsRefreshWhenTheLookupChanges() {
        let (model, _) = makeModel()
        var labels: [String: String] = [:]
        model.revealLabel = { labels[$0.targetId] }
        model.setSelectedProduct("prod_a")
        let link = CoordinatorThreadLink(kind: .project, targetId: "proj_1", productId: "prod_a")
        model.applyUpdate(
            upserted: [thread("a", links: [link])],
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        XCTAssertEqual(model.chipLabel(for: link), "Project")

        labels["proj_1"] = "P3"
        model.refreshRevealLabels()
        XCTAssertEqual(model.chipLabel(for: link), "P3")
    }

    // MARK: - Mutations

    func testCloseReopenAndSeenGoThroughTheEngine() {
        let (model, recorder) = makeModel()
        let unread = thread("r", status: .reported, reportedAt: 4_000, lastSeenAt: 1_000)
        let running = thread("a")
        model.setSelectedProduct("prod_a")
        model.applyUpdate(upserted: [unread, running], removedIds: [], itemThreads: [], threadsEnabled: true)

        model.close(running)
        model.reopen(running)
        XCTAssertEqual(recorder.closed, ["a"])
        XCTAssertEqual(recorder.reopened, ["a"])

        model.markSeen(running)
        XCTAssertTrue(recorder.seen.isEmpty, "only an unread report needs a seen mark")

        XCTAssertTrue(model.visibleThreads.first { $0.id == "r" }?.hasUnreadReport == true)
        model.markSeen(unread)
        XCTAssertEqual(recorder.seen.count, 1)
        XCTAssertEqual(recorder.seen.first?.0, "r")
        XCTAssertEqual(recorder.seen.first?.1, 5_000)
        XCTAssertTrue(
            model.visibleThreads.first { $0.id == "r" }?.hasUnreadReport == false,
            "the unread mark clears before the engine confirms"
        )
    }

    func testMarkingAnUnreadResultReadMovesItBehindOtherReadResults() {
        let (model, recorder) = makeModel()
        let running = thread("run", status: .active, activity: 300)
        let unread = thread("unread", status: .reported, activity: 100, reportedAt: 400)
        let read = thread("read", status: .reported, activity: 200, reportedAt: 200, lastSeenAt: 200)
        model.setSelectedProduct("prod_a")
        model.applyUpdate(
            upserted: [running, unread, read], removedIds: [], itemThreads: [], threadsEnabled: true
        )
        XCTAssertEqual(model.visibleThreads.map(\.id), ["run", "unread", "read"])

        model.markSeen(unread)
        XCTAssertEqual(recorder.seen.map(\.0), ["unread"])
        XCTAssertEqual(model.visibleThreads.map(\.id), ["run", "read", "unread"])
        XCTAssertFalse(model.visibleThreads.first { $0.id == "unread" }?.hasUnreadReport == true)
    }

    func testRefusedRequestsSurfaceInlineAndClear() {
        let (model, _) = makeModel()
        model.setSelectedProduct("prod_a")
        model.close(thread("a"))
        XCTAssertTrue(model.handleRequestError("coordinator_chat: coordinator threads are disabled", requestId: "req-1"))
        XCTAssertEqual(model.actionError, "coordinator threads are disabled")
        XCTAssertFalse(model.handleRequestError("unrelated", requestId: "req-99"))

        model.applyList(threads: [], threadsEnabled: true, requestId: nil)
        XCTAssertNil(model.actionError)
    }

    // MARK: - Chat model routing

    func testThreadPushesDoNotRollTheChatGeneration() {
        let model = CoordinatorChatModel()
        model.loadFixture(items: [])
        let generation = model.generation
        model.setSelectedProduct(id: "prod_a")

        model.apply(CoordinatorChatTopicEvent(
            generation: "another-generation",
            update: .threads(
                upserted: [thread("a")], removedIds: [], itemThreads: [], threadsEnabled: true
            )
        ))
        XCTAssertEqual(model.generation, generation)
        XCTAssertEqual(model.threads.visibleThreads.map(\.id), ["a"])

        model.apply(.threads(threads: [thread("a"), thread("b", activity: 500)], threadsEnabled: true), requestId: nil)
        XCTAssertEqual(model.threads.visibleThreads.map(\.id), ["b", "a"])
    }

    func testResyncRefetchesThreadsEvenWhenTheChatBackendGuardReturnsEarly() {
        let model = CoordinatorChatModel()
        var listCount = 0
        model.threads.listThreads = { _, includeClosed, _ in
            XCTAssertTrue(includeClosed)
            listCount += 1
            return "req-\(listCount)"
        }
        model.threads.sessionRegistered()
        model.threads.setSelectedProduct("prod_a")
        let afterSelect = listCount
        XCTAssertGreaterThan(afterSelect, 0)

        model.handleResyncRequired()
        XCTAssertEqual(listCount, afterSelect + 1, "resync must refetch threads even when chat is inactive")
    }

    func testClosedPopoverTimestampHelpIsTheExactLocalTime() {
        let closed = thread("c", status: .closed, activity: 1_700_000_000_000, closedAt: 1_700_000_000_000)
        XCTAssertEqual(
            CoordinatorClosedThreadsPopover.timestampHelp(for: closed),
            FriendlyDate.absolute(epochSeconds: Int64(1_700_000_000))
        )
        XCTAssertNotEqual(
            CoordinatorClosedThreadsPopover.refreshKey(productId: "prod_a", search: ""),
            CoordinatorClosedThreadsPopover.refreshKey(productId: "prod_b", search: "")
        )
    }

    // MARK: - Presentation

    /// Measures the hosted pane against a hosted row, so the expectation
    /// follows the row's real laid-out height.
    func testPaneShowsAtMostThreeWholeRows() {
        let row = hostHeight(of: CoordinatorThreadRow(thread: thread("t"), otherProducts: [], chips: []))
        XCTAssertGreaterThan(row, 0)
        let divider = hostHeight(of: VStack(spacing: 0) { Divider() })

        for (count, visibleRows) in [(1, 1), (3, 3), (6, 3)] {
            let (model, _) = makeModel()
            model.setSelectedProduct("prod_a")
            model.applyUpdate(
                upserted: (0..<count).map { thread("t\($0)", activity: UInt64($0)) },
                removedIds: [],
                itemThreads: [],
                threadsEnabled: true
            )
            XCTAssertEqual(
                hostHeight(of: CoordinatorThreadsPane(threads: model)),
                CGFloat(visibleRows) * row + divider,
                accuracy: 0.5,
                "\(count) threads"
            )
        }
    }

    func testPaneCollapsesWhenEmptyAndStopsAtTheCapWhenFull() {
        let (model, _) = makeModel()
        model.setSelectedProduct("prod_a")
        let pane = CoordinatorThreadsPane(threads: model)
        XCTAssertLessThan(hostHeight(of: pane), 1, "an empty pane takes no space")

        model.applyUpdate(
            upserted: (0..<10).map { thread("t\($0)", activity: UInt64($0)) },
            removedIds: [],
            itemThreads: [],
            threadsEnabled: true
        )
        let full = hostHeight(of: pane)
        let capped = CoordinatorThreadsPane.listHeight(forRowCount: 10)
        XCTAssertGreaterThanOrEqual(full, capped)
        XCTAssertLessThan(full, capped + 8, "ten threads scroll inside the cap instead of growing the pane")
    }

    func testPanelMountsThePaneAndItsCloseButtonReachesTheEngine() throws {
        let recorder = Recorder()
        let model = CoordinatorChatModel()
        model.loadFixture(items: [])
        model.threads.closeThread = { id in
            recorder.closed.append(id)
            return recorder.nextId()
        }
        model.setSelectedProduct(id: "prod_a")

        try AccessibilityTestHelpers.withAccessibilityTree {
            let host = NSHostingView(rootView: CoordinatorChatPanel(model: model).frame(width: 480, height: 600))
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 480, height: 600),
                styleMask: [.borderless], backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = host
            defer { window.close() }
            settle(host)
            XCTAssertNil(
                AccessibilityTestHelpers.findIdentifier("coordinator-threads-pane", in: host),
                "no threads, no pane"
            )

            model.threads.applyUpdate(upserted: [thread("a")], removedIds: [], itemThreads: [], threadsEnabled: true)
            settle(host)
            XCTAssertNotNil(AccessibilityTestHelpers.findIdentifier("coordinator-threads-pane", in: host))
            let close = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier("coordinator-thread-close-a", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(close))
            XCTAssertEqual(recorder.closed, ["a"])
        }
    }

    private func settle(_ host: NSView) {
        for _ in 0..<12 {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
        }
    }
}
