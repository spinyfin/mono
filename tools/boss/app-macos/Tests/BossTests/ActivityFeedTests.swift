import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class ActivityFeedTests: XCTestCase {
    private let boss = ActivityFeedFixtures.boss

    // MARK: Wire

    func testFeedPageDecodesTheEnginesFlattenedEvents() throws {
        let page = try XCTUnwrap(ActivityFeedPage.parse([
            "events": [[
                "id": "audit:7", "work_item_id": "task_1", "work_item_short_id": 42, "kind": "pr_opened",
                "links": [
                    ["kind": "work_item", "label": "Fix it", "target": "task_1"],
                    ["kind": "pull_request", "label": "Fix it", "target": "https://github.com/o/r/pull/9"],
                ],
                "metadata": ["audit_id": 7], "timestamp_is_lower_bound": false,
                "title": "Pull request opened: PR #9", "occurred_at_epoch_s": 1_790_000_100,
                "ledger_id": 7, "importance": "key",
                "product": ["id": "p1", "name": "Mono", "slug": "mono"],
            ]],
            "next_cursor": ["epoch_id": "task_status_audit_v1", "seq": 7],
        ]))
        let event = try XCTUnwrap(page.events.first)
        XCTAssertEqual(event.id, "audit:7")
        XCTAssertEqual(event.itemIDLabel, "T42")
        XCTAssertEqual(event.itemName, "Fix it")
        XCTAssertEqual(event.importance, "key")
        XCTAssertEqual(event.product.slug, "mono")
        XCTAssertEqual(event.event.title, "Pull request opened: PR #9")
        XCTAssertEqual(page.nextCursor, ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 7))
    }

    func testRequestPassesTheFiltersThroughUnchanged() {
        var filters = ActivityFeedFilters()
        filters.keyOnly = true
        filters.types = [.merge, .failed]
        let key = filters.requestKey(selectedProductID: "prod_boss")
        let cursor = ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 9)
        let wire = key.wire(limit: 50, cursor: cursor)
        XCTAssertEqual(wire["type"] as? String, "get_activity_feed")
        XCTAssertEqual(wire["product"] as? String, "prod_boss")
        XCTAssertEqual(wire["importance"] as? String, "key")
        XCTAssertEqual(wire["limit"] as? Int, 50)
        XCTAssertEqual(
            Set(wire["kinds"] as? [String] ?? []),
            Set(ActivityEventType.merge.kinds + ActivityEventType.failed.kinds))
        XCTAssertEqual((wire["cursor"] as? [String: Any])?["seq"] as? Int64, 9)

        filters.scope = .allProducts
        let plain = ActivityFeedFilters().requestKey(selectedProductID: nil).wire(limit: 50, cursor: nil)
        XCTAssertNil(plain["product"])
        XCTAssertNil(plain["kinds"])
        XCTAssertNil(plain["importance"])
        XCTAssertNil(plain["cursor"])
        XCTAssertNil(filters.requestKey(selectedProductID: "prod_boss").productID)
    }

    // MARK: State

    func testFirstPageGroupsRowsUnderDaysNewestFirst() {
        let state = ActivityFeedFixtures.loaded(ActivityFeedFixtures.busyDay())
        XCTAssertEqual(state.sections.count, 1)
        let ids = state.sections.flatMap(\.rows).map(\.id)
        XCTAssertEqual(ids, state.events.map(\.id))
        XCTAssertEqual(ids.first, "audit:140")
    }

    func testRowItemLineReplacesTheItemChip() throws {
        let state = ActivityFeedFixtures.loaded(ActivityFeedFixtures.busyDay())
        let merged = try XCTUnwrap(state.sections.flatMap(\.rows).first { $0.event.event.kind == "pr_merged" })
        XCTAssertEqual(merged.presentation.event.links.map(\.kind), ["pull_request"])
        XCTAssertEqual(merged.event.itemName, "Cache the file list between checks")
    }

    func testStaleReplyIsIgnored() {
        var state = ActivityFeedState()
        let key = ActivityFeedFilters().requestKey(selectedProductID: "prod_boss")
        state.begin(requestID: "first", purpose: .reload, key: key)
        state.begin(requestID: "second", purpose: .reload, key: key)
        XCTAssertFalse(state.receive(ActivityFeedPage(events: ActivityFeedFixtures.busyDay()), requestID: "first"))
        XCTAssertTrue(state.isEmpty)
        XCTAssertTrue(state.receive(ActivityFeedPage(events: ActivityFeedFixtures.busyDay()), requestID: "second"))
        XCTAssertEqual(state.events.count, 14)
    }

    func testRefreshHoldsNewEventsInsteadOfMovingRows() {
        let busy = ActivityFeedFixtures.busyDay()
        var state = ActivityFeedFixtures.loaded(Array(busy.dropFirst(3)))
        let before = state.events
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: busy), requestID: "r")
        XCTAssertEqual(state.events, before, "refresh must not change the rows on screen")
        XCTAssertEqual(state.waitingCount, 3)

        state.showWaiting()
        XCTAssertEqual(state.events.map(\.id), busy.map(\.id))
        XCTAssertEqual(state.waitingCount, 0)
    }

    func testRefreshWithNothingNewHoldsNothing() {
        let busy = ActivityFeedFixtures.busyDay()
        var state = ActivityFeedFixtures.loaded(busy)
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: busy), requestID: "r")
        XCTAssertEqual(state.waitingCount, 0)
    }

    func testMoreNewEventsThanOnePageReplacesTheFeedWhenShown() {
        let many = ActivityFeedFixtures.many(120)
        var state = ActivityFeedFixtures.loaded(Array(many.suffix(50)))
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: Array(many.prefix(50)), nextCursor: ActivityFeedCursor(epochId: "e", seq: 5)),
                      requestID: "r")
        state.showWaiting()
        XCTAssertEqual(state.events.map(\.id), many.prefix(50).map(\.id))
        XCTAssertEqual(state.nextCursor?.seq, 5)
    }

    func testOlderPageAppendsBelowAndKeepsTheRowsAbove() {
        let many = ActivityFeedFixtures.many(100)
        var state = ActivityFeedFixtures.loaded(Array(many.prefix(50)), more: true)
        let shown = state.events
        state.begin(requestID: "o", purpose: .older, key: state.key!)
        state.receive(ActivityFeedPage(events: Array(many[40..<100])), requestID: "o")
        XCTAssertEqual(Array(state.events.prefix(50)), shown)
        XCTAssertEqual(state.events.map(\.id), many.map(\.id), "overlap is not repeated")
        XCTAssertNil(state.nextCursor)
    }

    func testRenderingStaysBoundedForTenThousandEvents() {
        let events = ActivityFeedFixtures.many(10_000)
        let state = ActivityFeedFixtures.loaded(events, more: true)
        XCTAssertEqual(state.events.count, ActivityFeedState.displayLimit)
        XCTAssertEqual(state.sections.flatMap(\.rows).count, ActivityFeedState.displayLimit)
        XCTAssertNotNil(state.nextCursor, "cursor stays intact so older events remain reachable")

        // Paging through all 10,000 events with identical filters keeps the window
        // bounded while reaching every event past displayLimit.
        var seenIDs = Set(events.prefix(50).map(\.id))
        var paged = ActivityFeedFixtures.loaded(Array(events.prefix(50)), more: true)
        var offset = 50
        while paged.nextCursor != nil, offset < events.count {
            let nextEnd = min(offset + 50, events.count)
            let hasMore = nextEnd < events.count
            let nextCursor = hasMore ? ActivityFeedCursor(epochId: "task_status_audit_v1", seq: Int64(events.count - nextEnd)) : nil
            paged.begin(requestID: "p\(offset)", purpose: .older, key: paged.key!)
            paged.receive(
                ActivityFeedPage(events: Array(events[offset..<nextEnd]), nextCursor: nextCursor),
                requestID: "p\(offset)")
            XCTAssertLessThanOrEqual(paged.events.count, ActivityFeedState.displayLimit)
            XCTAssertLessThanOrEqual(paged.sections.flatMap(\.rows).count, ActivityFeedState.displayLimit)
            seenIDs.formUnion(paged.events.map(\.id))
            offset = nextEnd
        }
        XCTAssertEqual(seenIDs.count, 10_000, "every event past 1,000 must be reachable")
        XCTAssertTrue(paged.hasDroppedNewer, "newest rows are dropped once past displayLimit")
        XCTAssertNil(paged.nextCursor, "cursor clears only when the engine has no more rows")
        XCTAssertEqual(paged.events.last?.id, events.last?.id)

        // Showing a waiting refresh after sliding replaces with the newest page and resets dropped state.
        paged.begin(requestID: "refresh", purpose: .refresh, key: paged.key!)
        paged.receive(
            ActivityFeedPage(events: Array(events.prefix(50)), nextCursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 9950)),
            requestID: "refresh")
        XCTAssertEqual(paged.waitingCount, 50)
        paged.showWaiting()
        XCTAssertFalse(paged.hasDroppedNewer)
        XCTAssertEqual(paged.events.first?.id, events.first?.id)
        XCTAssertEqual(paged.nextCursor?.seq, 9950)
    }

    func testAttentionEventTypeIncludesQuestionsDecisionsAndCIResult() {
        var filters = ActivityFeedFilters()
        filters.types = [.attention]
        let wire = filters.requestKey(selectedProductID: boss.id).wire(limit: 50, cursor: nil)
        XCTAssertEqual(
            Set(wire["kinds"] as? [String] ?? []),
            Set(["attention_raised", "decision_recorded", "ci_result"]))
    }

    func testWindowLaysOutTenThousandEventsPromptly() {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.isConnected = true
        model.activityFeed = ActivityFeedFixtures.loaded(ActivityFeedFixtures.many(10_000), more: true)
        let host = NSHostingView(rootView: ActivityFeedWindow(loadsOnAppear: false)
            .environmentObject(model).frame(width: 760, height: 640))
        host.frame = NSRect(x: 0, y: 0, width: 760, height: 640)
        let start = Date()
        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        host.layoutSubtreeIfNeeded()
        XCTAssertLessThan(Date().timeIntervalSince(start), 10, "the window must not render every event")
        withExtendedLifetime(host) {}
    }

    func testWindowLaysOutTenThousandSingleDayEventsPromptly() {
        let base = ActivityFeedFixtures.today(12 * 3600)
        let item = ActivityFeedFixtures.Item(id: "task_busy", shortID: 99, name: "Busy day item")
        let events = (0..<10_000).map { index in
            ActivityFeedFixtures.event(
                ledger: Int64(10_000 - index), kind: "work_item_started", title: "Started work",
                item: item, at: base - Int64(index % 3600))
        }
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.isConnected = true
        model.activityFeed = ActivityFeedFixtures.loaded(events, more: true)
        XCTAssertEqual(model.activityFeed.sections.count, 1, "fixture places every event on one day")
        let host = NSHostingView(rootView: ActivityFeedWindow(loadsOnAppear: false)
            .environmentObject(model).frame(width: 760, height: 640))
        host.frame = NSRect(x: 0, y: 0, width: 760, height: 640)
        let start = Date()
        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        host.layoutSubtreeIfNeeded()
        XCTAssertLessThan(Date().timeIntervalSince(start), 10, "a single busy day must stay lazy")
        withExtendedLifetime(host) {}
    }

    func testWaitingButtonOverlayDoesNotMoveScrollViewFrame() throws {
        func findScrollView(in view: NSView) -> NSScrollView? {
            if let sv = view as? NSScrollView { return sv }
            for sub in view.subviews {
                if let found = findScrollView(in: sub) { return found }
            }
            return nil
        }

        let busy = ActivityFeedFixtures.busyDay()
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.isConnected = true
        model.activityFeed = ActivityFeedFixtures.loaded(Array(busy.dropFirst(3)))

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 760, height: 640),
            styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: ActivityFeedWindow(loadsOnAppear: false)
            .environmentObject(model).frame(width: 760, height: 640))
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        host.layoutSubtreeIfNeeded()

        let scrollBefore = try XCTUnwrap(findScrollView(in: host))
        let frameBefore = scrollBefore.convert(scrollBefore.bounds, to: host)

        // Trigger a refresh that makes the "Show 3 new events" button appear.
        var state = model.activityFeed
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: busy), requestID: "r")
        model.activityFeed = state
        XCTAssertEqual(model.activityFeed.waitingCount, 3)

        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        host.layoutSubtreeIfNeeded()

        let scrollAfter = try XCTUnwrap(findScrollView(in: host))
        let frameAfter = scrollAfter.convert(scrollAfter.bounds, to: host)
        XCTAssertEqual(frameAfter, frameBefore, "showing the new-events button must not move the scroll view")
        withExtendedLifetime(window) {}
    }

    func testErrorsDisabledTimeoutAndDisconnectAreReported() {
        let key = ActivityFeedFilters().requestKey(selectedProductID: nil)
        var state = ActivityFeedState()
        state.begin(requestID: "a", purpose: .reload, key: key)
        state.fail(message: "boom", requestID: "a")
        XCTAssertEqual(state.error, "boom")
        XCTAssertFalse(state.disabled)

        state.begin(requestID: "b", purpose: .reload, key: key)
        state.fail(message: "activity feed is disabled (`activity_feed` is off)", requestID: "b")
        XCTAssertTrue(state.disabled)
        XCTAssertNil(state.error)

        let generation = state.begin(requestID: "c", purpose: .reload, key: key)!
        XCTAssertTrue(state.failOnTimeout(generation: generation))
        XCTAssertNotNil(state.error)

        state.begin(requestID: "d", purpose: .reload, key: key)
        XCTAssertTrue(state.failOnDisconnect())
        XCTAssertEqual(state.error, "Connection lost while loading activity.")

        var loaded = ActivityFeedFixtures.loaded(ActivityFeedFixtures.busyDay(), more: true)
        loaded.begin(requestID: "o", purpose: .older, key: loaded.key!)
        loaded.fail(message: "boom", requestID: "o")
        XCTAssertEqual(loaded.olderError, "boom")
        XCTAssertEqual(loaded.events.count, 14, "a failed page keeps what is shown")
        XCTAssertFalse(loaded.canLoadOlder)
    }

    // MARK: Model

    private func connectedModel() -> (ChatViewModel, () -> [[String: Any]]) {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let now = "2026-12-01T00:00:00Z"
        model.products = [
            WorkProduct(id: boss.id, name: "Boss", slug: "boss", description: "", repoRemoteURL: nil,
                        status: "active", createdAt: now, updatedAt: now),
        ]
        model.selectWorkProduct(boss.id)
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "get_activity_feed" { sent.append(payload) }
        }
        return (model, { sent })
    }

    private func reply(_ model: ChatViewModel, _ events: [ActivityFeedEvent], cursor: ActivityFeedCursor? = nil) {
        model.applyEventForTest(.activityFeed(
            page: ActivityFeedPage(events: events, nextCursor: cursor),
            requestId: model.activityFeed.pending?.id))
    }

    func testOpeningAndChangingFiltersRequestsTheFirstPage() {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        XCTAssertEqual(sent().count, 1)
        XCTAssertEqual(sent()[0]["product"] as? String, boss.id)
        XCTAssertEqual(sent()[0]["limit"] as? Int, ActivityFeedState.pageSize)
        reply(model, ActivityFeedFixtures.busyDay())
        XCTAssertEqual(model.activityFeed.events.count, 14)

        var filters = model.activityFeed.filters
        filters.keyOnly = true
        filters.types = [.merge]
        model.setActivityFeedFilters(filters)
        XCTAssertEqual(sent().count, 2)
        XCTAssertEqual(sent()[1]["importance"] as? String, "key")
        XCTAssertEqual(sent()[1]["kinds"] as? [String], ActivityEventType.merge.kinds)
        XCTAssertTrue(model.activityFeed.isEmpty, "rows read with other filters are not shown")

        filters.scope = .allProducts
        model.setActivityFeedFilters(filters)
        XCTAssertNil(sent()[2]["product"])
    }

    func testScrollingToTheEndRequestsOlderEventsFromTheCursor() {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        let cursor = ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 127)
        reply(model, ActivityFeedFixtures.busyDay(), cursor: cursor)
        model.loadOlderActivity()
        XCTAssertEqual(sent().count, 2)
        let wireCursor = sent()[1]["cursor"] as? [String: Any]
        XCTAssertEqual(wireCursor?["seq"] as? Int64, 127)
        XCTAssertEqual(wireCursor?["epoch_id"] as? String, "task_status_audit_v1")
        model.loadOlderActivity()
        XCTAssertEqual(sent().count, 2, "one older page at a time")
    }

    func testProductUpdateSignalIsThrottledAndRefreshesWithoutMovingRows() async {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        let busy = ActivityFeedFixtures.busyDay()
        reply(model, Array(busy.dropFirst(2)))
        let shown = model.activityFeed.events

        model.refreshActivityFeed(productID: "another-product", delay: .zero)
        XCTAssertNil(model.activityFeedRefreshTask, "other products do not refresh this feed")
        for _ in 0..<20 { model.refreshActivityFeed(productID: boss.id, delay: .zero) }
        XCTAssertEqual(sent().count, 1, "bursts wait for the shared refresh")
        await model.activityFeedRefreshTask?.value
        XCTAssertEqual(sent().count, 2)

        reply(model, busy)
        XCTAssertEqual(model.activityFeed.events, shown)
        XCTAssertEqual(model.activityFeed.waitingCount, 2)
        model.showWaitingActivity()
        XCTAssertEqual(model.activityFeed.events.map(\.id), busy.map(\.id))

        model.activityFeedDisappeared()
        model.refreshActivityFeed(productID: boss.id, delay: .zero)
        XCTAssertNil(model.activityFeedRefreshTask, "a closed window stops refreshing")
    }

    func testEmptyFirstPageWithCursorContinuesScanningToLaterMatch() {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        XCTAssertEqual(sent().count, 1)

        // First page empty, cursor points older.
        reply(model, [], cursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 500))
        XCTAssertEqual(sent().count, 2, "must automatically fetch older page when empty with cursor")
        XCTAssertEqual((sent()[1]["cursor"] as? [String: Any])?["seq"] as? Int64, 500)
        XCTAssertNotNil(model.activityFeed.nextCursor)
        XCTAssertTrue(model.activityFeed.loadingOlder)

        // Second page also empty, cursor moves further back.
        reply(model, [], cursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 250))
        XCTAssertEqual(sent().count, 3, "must continue scanning sparse empty pages")
        XCTAssertEqual((sent()[2]["cursor"] as? [String: Any])?["seq"] as? Int64, 250)

        // Third page matches events.
        let match = [ActivityFeedFixtures.busyDay()[0]]
        reply(model, match, cursor: nil)
        XCTAssertEqual(sent().count, 3)
        XCTAssertEqual(model.activityFeed.events, match)
        XCTAssertNil(model.activityFeed.nextCursor)
    }

    func testExhaustingSparseEmptyPagesReachesTerminalEmptyState() {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        reply(model, [], cursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 500))
        XCTAssertEqual(sent().count, 2)
        reply(model, [], cursor: nil)
        XCTAssertEqual(sent().count, 2)
        XCTAssertTrue(model.activityFeed.hasLoaded)
        XCTAssertTrue(model.activityFeed.isEmpty)
        XCTAssertNil(model.activityFeed.nextCursor)
    }

    func testRefreshDoesNotRewindCursorWhenEmpty() {
        var state = ActivityFeedState()
        let key = state.filters.requestKey(selectedProductID: boss.id)
        state.begin(requestID: "init", purpose: .reload, key: key)
        let scannedCursor = ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 500)
        state.receive(ActivityFeedPage(events: [], nextCursor: scannedCursor), requestID: "init")

        state.begin(requestID: "refresh", purpose: .refresh, key: key)
        let firstPageCursor = ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 900)
        state.receive(ActivityFeedPage(events: [], nextCursor: firstPageCursor), requestID: "refresh")
        XCTAssertEqual(state.nextCursor, scannedCursor, "refresh must not rewind nextCursor past scanned empty pages")
    }

    func testAllProductsScopeSubscribesToAllProductsAndRefreshesOnInvalidation() async {
        let (model, sent) = connectedModel()
        let now = "2026-12-01T00:00:00Z"
        model.products.append(WorkProduct(
            id: "prod_docs", name: "Docs site", slug: "docs-site", description: "", repoRemoteURL: nil,
            status: "active", createdAt: now, updatedAt: now))

        model.activityFeedAppeared()
        reply(model, ActivityFeedFixtures.busyDay())
        XCTAssertTrue(model.subscribedWorkTopics.contains("work.product.\(boss.id)"))
        XCTAssertFalse(model.subscribedWorkTopics.contains("work.product.prod_docs"))

        var filters = model.activityFeed.filters
        filters.scope = .allProducts
        model.setActivityFeedFilters(filters)
        reply(model, ActivityFeedFixtures.allProducts())
        XCTAssertTrue(model.subscribedWorkTopics.contains("work.product.\(boss.id)"))
        XCTAssertTrue(model.subscribedWorkTopics.contains("work.product.prod_docs"))

        let countBefore = sent().count
        model.refreshActivityFeed(productID: "prod_docs", delay: .zero)
        XCTAssertNotNil(model.activityFeedRefreshTask, "non-selected product invalidation schedules refresh in All products scope")
        await model.activityFeedRefreshTask?.value
        XCTAssertEqual(sent().count, countBefore + 1)

        filters.scope = .selectedProduct
        model.setActivityFeedFilters(filters)
        XCTAssertFalse(model.subscribedWorkTopics.contains("work.product.prod_docs"), "leaving All products drops extra topics")

        filters.scope = .allProducts
        model.setActivityFeedFilters(filters)
        XCTAssertTrue(model.subscribedWorkTopics.contains("work.product.prod_docs"))
        model.activityFeedDisappeared()
        XCTAssertFalse(model.subscribedWorkTopics.contains("work.product.prod_docs"), "closing window drops extra topics")
    }

    func testFollowingTheSelectedProductReloadsWhenItChanges() {
        let (model, sent) = connectedModel()
        let now = "2026-12-01T00:00:00Z"
        model.products.append(WorkProduct(
            id: "prod_docs", name: "Docs site", slug: "docs-site", description: "", repoRemoteURL: nil,
            status: "active", createdAt: now, updatedAt: now))
        model.activityFeedAppeared()
        reply(model, ActivityFeedFixtures.busyDay())
        model.selectWorkProduct("prod_docs")
        model.activityFeedSelectionChanged()
        XCTAssertEqual(sent().count, 2)
        XCTAssertEqual(sent()[1]["product"] as? String, "prod_docs")
    }

    // MARK: Windows

    func testWindowEntriesHaveDistinctShortcutsAndDiagnosticsKeepsItsOwn() {
        let entries = SecondaryWindowMenu.entries
        XCTAssertEqual(Set(entries.map(\.shortcutLabel)).count, entries.count)
        XCTAssertEqual(Set(entries.map(\.windowID)).count, entries.count)
        XCTAssertEqual(Set(entries.map(\.title)).count, entries.count)
        XCTAssertEqual(SecondaryWindowMenu.diagnostics.shortcutLabel, "⇧⌘L")
        XCTAssertNotEqual(SecondaryWindowMenu.activity.shortcutLabel, "⇧⌘L")
    }
}
