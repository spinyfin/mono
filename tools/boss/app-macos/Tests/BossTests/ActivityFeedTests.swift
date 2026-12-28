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
        XCTAssertTrue(state.reachedDisplayLimit)
        XCTAssertNil(state.nextCursor, "no further paging past the display limit")

        // The same cap holds when pages arrive one after another.
        var paged = ActivityFeedFixtures.loaded(Array(events.prefix(50)), more: true)
        var offset = 50
        while let cursor = paged.nextCursor, offset < events.count {
            paged.begin(requestID: "p\(offset)", purpose: .older, key: paged.key!)
            paged.receive(
                ActivityFeedPage(events: Array(events[offset..<offset + 50]), nextCursor: cursor),
                requestID: "p\(offset)")
            offset += 50
        }
        XCTAssertEqual(paged.events.count, ActivityFeedState.displayLimit)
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
