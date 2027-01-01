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
            Set(wire["categories"] as? [String] ?? []),
            ["merge", "failed"])
        XCTAssertEqual((wire["cursor"] as? [String: Any])?["seq"] as? Int64, 9)

        filters.scope = .allProducts
        let plain = ActivityFeedFilters().requestKey(selectedProductID: nil).wire(limit: 50, cursor: nil)
        XCTAssertNil(plain["product"])
        XCTAssertNil(plain["categories"])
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

    func testRefreshInsertsAtTheHeadWhenTheListIsFollowing() {
        let busy = ActivityFeedFixtures.busyDay()
        var state = ActivityFeedFixtures.loaded(Array(busy.dropFirst(3)))
        let revision = state.headRevision
        let follow = state.followHeadGeneration
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: busy), requestID: "r")
        XCTAssertEqual(state.events.map(\.id), busy.map(\.id))
        XCTAssertEqual(state.newAboveCount, 0)
        XCTAssertEqual(state.headRevision, revision, "the scroll view keeps its identity")
        XCTAssertEqual(state.followHeadGeneration, follow + 1, "the view scrolls to the content's top edge")
    }

    func testRefreshInsertsWithoutMovingRowsWhenPinned() {
        let busy = ActivityFeedFixtures.busyDay()
        var state = ActivityFeedFixtures.loaded(Array(busy.dropFirst(3)))
        let before = state.events
        let revision = state.headRevision
        let reading = before.first!.id
        state.pinVisibleRow = true
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: busy), requestID: "r")
        XCTAssertEqual(state.events.map(\.id), busy.map(\.id), "new rows are in the list")
        XCTAssertEqual(Array(state.events.dropFirst(3)), before, "the rows being read stay in place")
        XCTAssertEqual(state.events.first { $0.id == reading }?.id, reading)
        XCTAssertEqual(state.newAboveCount, 3)
        XCTAssertEqual(state.headRevision, revision, "the list does not jump to the head")

        state.jumpToNewHead()
        XCTAssertEqual(state.newAboveCount, 0)
        XCTAssertFalse(state.pinVisibleRow)
        XCTAssertEqual(state.headRevision, revision, "jumping only scrolls the existing list")
        XCTAssertEqual(state.events.map(\.id), busy.map(\.id))
    }

    func testRefreshWithNothingNewHoldsNothing() {
        let busy = ActivityFeedFixtures.busyDay()
        var state = ActivityFeedFixtures.loaded(busy)
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: busy), requestID: "r")
        XCTAssertEqual(state.newAboveCount, 0)
    }

    func testRefreshAppliesUpdatedActorsWithoutNewIds() {
        let busy = ActivityFeedFixtures.busyDay()
        var state = ActivityFeedFixtures.loaded(busy)
        let order = state.events.map(\.id)
        let cursor = state.nextCursor
        let revision = state.headRevision
        var updated = busy
        updated[5].actors = [ActivityActor(name: "Kira", role: "reviewing", agentType: "codex")]
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: updated), requestID: "r")
        XCTAssertEqual(state.events.map(\.id), order)
        XCTAssertEqual(state.nextCursor, cursor)
        XCTAssertEqual(state.headRevision, revision)
        XCTAssertEqual(state.newAboveCount, 0)
        XCTAssertEqual(state.events[5].actors.map(\.name), ["Kira"])
    }

    func testRefreshToleratesAPageThatRepeatsAnId() {
        let busy = ActivityFeedFixtures.busyDay()
        var state = ActivityFeedFixtures.loaded(busy)
        let order = state.events.map(\.id)
        var first = busy[5]
        first.actors = [ActivityActor(name: "Kira", role: "reviewing", agentType: "codex")]
        var repeated = busy
        repeated[5] = first
        repeated.insert(busy[5], at: 6)
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: repeated), requestID: "r")
        XCTAssertEqual(state.events.map(\.id), order)
        XCTAssertEqual(state.events[5].actors.map(\.name), ["Kira"])
    }

    func testMoreNewEventsThanOnePageReplacesTheFeed() {
        let many = ActivityFeedFixtures.many(120)
        var state = ActivityFeedFixtures.loaded(Array(many.suffix(50)))
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: Array(many.prefix(50)), nextCursor: ActivityFeedCursor(epochId: "e", seq: 5)),
                      requestID: "r")
        XCTAssertEqual(state.events.map(\.id), many.prefix(50).map(\.id))
        XCTAssertEqual(state.nextCursor?.seq, 5)
        XCTAssertEqual(state.newAboveCount, 0, "a gap replace jumps to the newest page")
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

        // A refresh after sliding replaces with the newest page so there is no silent gap.
        paged.begin(requestID: "refresh", purpose: .refresh, key: paged.key!)
        paged.receive(
            ActivityFeedPage(events: Array(events.prefix(50)), nextCursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 9950)),
            requestID: "refresh")
        XCTAssertEqual(paged.newAboveCount, 0, "an unchanged head page holds nothing new")
        let arrived = ActivityFeedFixtures.many(10_003)
        paged.begin(requestID: "newer", purpose: .refresh, key: paged.key!)
        paged.receive(
            ActivityFeedPage(events: Array(arrived.prefix(50)), nextCursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 9954)),
            requestID: "newer")
        XCTAssertEqual(paged.newAboveCount, 0, "a gap of more than one page replaces immediately")
        XCTAssertFalse(paged.hasDroppedNewer)
        XCTAssertEqual(paged.events.first?.id, arrived.first?.id)
        XCTAssertEqual(paged.nextCursor?.seq, 9954)
    }

    func testPinnedRefreshWithDroppedNewerLeavesTheShownRows() {
        let events = ActivityFeedFixtures.many(1_200)
        var state = ActivityFeedFixtures.loaded(Array(events.prefix(50)), more: true)
        var offset = 50
        while offset < events.count {
            let nextEnd = min(offset + 50, events.count)
            let hasMore = nextEnd < events.count
            let nextCursor = hasMore
                ? ActivityFeedCursor(epochId: "task_status_audit_v1", seq: Int64(events.count - nextEnd)) : nil
            state.begin(requestID: "o\(offset)", purpose: .older, key: state.key!)
            state.receive(
                ActivityFeedPage(events: Array(events[offset..<nextEnd]), nextCursor: nextCursor),
                requestID: "o\(offset)")
            offset = nextEnd
        }
        XCTAssertTrue(state.hasDroppedNewer)
        let shown = state.events
        let reading = shown.last!.id
        let revision = state.headRevision
        let cursor = state.nextCursor
        state.pinVisibleRow = true
        state.viewport.anchorRowID = reading
        let arrived = ActivityFeedFixtures.many(1_203)
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(
            ActivityFeedPage(events: Array(arrived.prefix(50)),
                             nextCursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 1_154)),
            requestID: "r")
        XCTAssertEqual(state.events.map(\.id), shown.map(\.id), "the row being read stays in the list")
        XCTAssertEqual(state.events.last?.id, reading)
        XCTAssertEqual(state.nextCursor, cursor)
        XCTAssertEqual(state.headRevision, revision)
        XCTAssertTrue(state.hasDroppedNewer, "back-to-latest stays available")
        XCTAssertFalse(state.needsBridgePage)
    }

    func testPinnedRefreshFillsAGapWithoutMovingTheReadRow() {
        let many = ActivityFeedFixtures.many(120)
        let shown = Array(many.suffix(50))
        var state = ActivityFeedFixtures.loaded(shown)
        let reading = shown.last!.id
        let revision = state.headRevision
        state.pinVisibleRow = true
        state.viewport.anchorRowID = reading
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(
            ActivityFeedPage(
                events: Array(many.prefix(50)),
                nextCursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: many[49].ledgerId)),
            requestID: "r")
        XCTAssertEqual(state.events.map(\.id), shown.map(\.id), "shown rows stay until the gap is filled")
        XCTAssertEqual(state.headRevision, revision)
        XCTAssertTrue(state.needsBridgePage)

        state.begin(requestID: "b", purpose: .bridge, key: state.key!)
        state.receive(
            ActivityFeedPage(
                events: Array(many[50..<100]),
                nextCursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: many[99].ledgerId)),
            requestID: "b")
        XCTAssertEqual(state.events.map(\.id), many.map(\.id))
        XCTAssertEqual(state.events.last?.id, reading)
        XCTAssertEqual(state.headRevision, revision)
        XCTAssertFalse(state.needsBridgePage)
        XCTAssertGreaterThan(state.newAboveCount, 0)
    }

    func testAbandonedBridgeRestartsOnTheNextRefresh() {
        let many = ActivityFeedFixtures.many(120)
        let shown = Array(many.suffix(50))
        var state = ActivityFeedFixtures.loaded(shown)
        state.pinVisibleRow = true
        state.viewport.anchorRowID = shown.last!.id
        let headCursor = ActivityFeedCursor(epochId: "task_status_audit_v1", seq: many[49].ledgerId)
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(
            ActivityFeedPage(events: Array(many.prefix(50)), nextCursor: headCursor), requestID: "r")
        XCTAssertTrue(state.needsBridgePage)

        state.begin(requestID: "b", purpose: .bridge, key: state.key!)
        XCTAssertTrue(state.fail(message: "boom", requestID: "b"))
        XCTAssertFalse(state.needsBridgePage)
        XCTAssertFalse(state.hasDroppedNewer)

        state.begin(requestID: "r2", purpose: .refresh, key: state.key!)
        state.receive(
            ActivityFeedPage(events: Array(many.prefix(50)), nextCursor: headCursor), requestID: "r2")
        XCTAssertTrue(state.needsBridgePage, "the same head page must start the fill again")

        state.begin(requestID: "b2", purpose: .bridge, key: state.key!)
        state.receive(
            ActivityFeedPage(
                events: Array(many[50..<100]),
                nextCursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: many[99].ledgerId)),
            requestID: "b2")
        XCTAssertEqual(state.events.map(\.id), many.map(\.id))
        XCTAssertFalse(state.needsBridgePage)
    }

    func testPinnedTrimSparesTheRowBeingRead() {
        let all = ActivityFeedFixtures.many(1_005)
        let shown = Array(all.dropFirst(5))
        var state = ActivityFeedFixtures.loaded(shown)
        XCTAssertEqual(state.events.count, ActivityFeedState.displayLimit)
        let reading = shown.last!.id
        let revision = state.headRevision
        state.pinVisibleRow = true
        state.viewport.anchorRowID = reading
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: all), requestID: "r")
        XCTAssertEqual(state.events.last?.id, reading, "the tail row being read is not trimmed")
        XCTAssertEqual(state.headRevision, revision)
        XCTAssertTrue(state.events.contains { $0.id == reading })
    }

    func testPinnedTrimRecordsSeenIdsBeforeDroppingTheFront() {
        let all = ActivityFeedFixtures.many(1_050)
        let shown = Array(all.dropFirst(50))
        var state = ActivityFeedFixtures.loaded(shown)
        XCTAssertEqual(state.events.count, ActivityFeedState.displayLimit)
        let reading = shown.last!.id
        let revision = state.headRevision
        state.pinVisibleRow = true
        state.viewport.anchorRowID = reading
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: all), requestID: "r")
        XCTAssertEqual(state.events.last?.id, reading)
        XCTAssertFalse(state.events.contains { $0.id == all[0].id }, "newest rows were trimmed from the front")

        state.pinVisibleRow = false
        state.begin(requestID: "r2", purpose: .refresh, key: state.key!)
        state.receive(
            ActivityFeedPage(
                events: Array(all.prefix(50)),
                nextCursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: all[49].ledgerId)),
            requestID: "r2")
        XCTAssertEqual(state.headRevision, revision, "trimmed newest rows must not look unseen")
        XCTAssertEqual(state.events.last?.id, reading, "the list is not replaced")
        XCTAssertEqual(state.newAboveCount, 0)
    }

    func testPinnedTrimSparesVisibleRowsBelowTheAnchor() {
        let all = ActivityFeedFixtures.many(1_005)
        let shown = Array(all.dropFirst(5))
        var state = ActivityFeedFixtures.loaded(shown)
        XCTAssertEqual(state.events.count, ActivityFeedState.displayLimit)
        let visible = Array(shown.suffix(8))
        let reading = visible.first!.id
        let revision = state.headRevision
        state.pinVisibleRow = true
        state.viewport.anchorRowID = reading
        state.viewport.visibleRowIDs = Set(visible.map(\.id))
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: all), requestID: "r")
        for event in visible {
            XCTAssertTrue(
                state.events.contains { $0.id == event.id },
                "visible row \(event.id) below the anchor must stay")
        }
        XCTAssertEqual(state.events.last?.id, visible.last?.id)
        XCTAssertEqual(state.headRevision, revision)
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

        // Trigger a refresh that inserts above a pinned row and shows the jump control.
        var state = model.activityFeed
        state.pinVisibleRow = true
        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: busy), requestID: "r")
        model.activityFeed = state
        XCTAssertEqual(model.activityFeed.newAboveCount, 3)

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
        XCTAssertEqual(sent()[1]["categories"] as? [String], ["merge"])
        XCTAssertTrue(model.activityFeed.isEmpty, "rows read with other filters are not shown")

        filters.scope = .allProducts
        model.setActivityFeedFilters(filters)
        XCTAssertNil(sent()[2]["product"])
    }

    func testRefreshReplyRestartsOlderLoadWhenTheFooterIsVisible() {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        let cursor = ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 127)
        reply(model, ActivityFeedFixtures.busyDay(), cursor: cursor)
        model.refreshActivityFeedNow()
        XCTAssertEqual(sent().count, 2)
        model.activityFeedFooterVisible = true
        model.loadOlderActivity()
        XCTAssertEqual(sent().count, 2, "a refresh in flight blocks the older load")
        reply(model, ActivityFeedFixtures.busyDay(), cursor: cursor)
        XCTAssertEqual(sent().count, 3)
        XCTAssertEqual((sent()[2]["cursor"] as? [String: Any])?["seq"] as? Int64, 127)
        XCTAssertEqual((sent()[2]["cursor"] as? [String: Any])?["epoch_id"] as? String, "task_status_audit_v1")
    }

    func testRefreshReplyDoesNotLoadOlderWhenTheFooterIsHidden() {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        let cursor = ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 127)
        reply(model, ActivityFeedFixtures.busyDay(), cursor: cursor)
        model.refreshActivityFeedNow()
        model.activityFeedFooterVisible = false
        reply(model, ActivityFeedFixtures.busyDay(), cursor: cursor)
        XCTAssertEqual(sent().count, 2)
    }

    func testFailedRefreshRestartsOlderLoadWhenTheFooterIsVisible() {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        let cursor = ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 127)
        reply(model, ActivityFeedFixtures.busyDay(), cursor: cursor)
        model.refreshActivityFeedNow()
        model.activityFeedFooterVisible = true
        model.applyEventForTest(.workError(message: "boom", requestId: model.activityFeed.pending?.id))
        XCTAssertEqual(sent().count, 3)
        XCTAssertEqual((sent()[2]["cursor"] as? [String: Any])?["seq"] as? Int64, 127)
    }

    func testTimedOutRefreshRestartsOlderLoadWhenTheFooterIsVisible() throws {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        let cursor = ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 127)
        reply(model, ActivityFeedFixtures.busyDay(), cursor: cursor)
        model.refreshActivityFeedNow()
        model.activityFeedFooterVisible = true
        let generation = try XCTUnwrap(model.activityFeed.pending?.generation)
        model.activityFeedTimedOut(generation: generation)
        XCTAssertEqual(sent().count, 3)
        XCTAssertEqual((sent()[2]["cursor"] as? [String: Any])?["seq"] as? Int64, 127)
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

        model.activityFeed.pinVisibleRow = true
        reply(model, busy)
        XCTAssertEqual(model.activityFeed.events.map(\.id), busy.map(\.id), "new rows are inserted")
        XCTAssertEqual(Array(model.activityFeed.events.dropFirst(2)), shown, "the rows being read stay in place")
        XCTAssertEqual(model.activityFeed.newAboveCount, 2)

        model.activityFeedDisappeared()
        XCTAssertFalse(model.activityFeed.pinVisibleRow, "closing the window unpins the next open")
        XCTAssertEqual(model.activityFeed.newAboveCount, 0)
        model.refreshActivityFeed(productID: boss.id, delay: .zero)
        XCTAssertNil(model.activityFeedRefreshTask, "a closed window stops refreshing")
    }

    func testFilterChangeAndReopenClearThePinBeforeTheNextRefresh() {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        let busy = ActivityFeedFixtures.busyDay()
        reply(model, Array(busy.dropFirst(3)))
        model.activityFeed.pinVisibleRow = true
        model.activityFeed.viewport.anchorRowID = busy[3].id
        model.refreshActivityFeedNow()
        reply(model, busy)
        XCTAssertEqual(model.activityFeed.newAboveCount, 3)
        XCTAssertTrue(model.activityFeed.pinVisibleRow)

        var filters = model.activityFeed.filters
        filters.keyOnly = true
        model.setActivityFeedFilters(filters)
        XCTAssertFalse(model.activityFeed.pinVisibleRow)
        XCTAssertEqual(model.activityFeed.newAboveCount, 0)
        XCTAssertNil(model.activityFeed.viewport.anchorRowID)
        reply(model, [busy[0]])
        let revision = model.activityFeed.headRevision
        let follow = model.activityFeed.followHeadGeneration
        let newer = ActivityFeedFixtures.event(
            ledger: 141, kind: "pr_merged", title: "Pull request merged: PR #5612",
            item: ActivityFeedFixtures.Item(id: "task_cache", shortID: 5601, name: "Cache the file list between checks"),
            at: ActivityFeedFixtures.today(18 * 3600), importance: "key", pullRequest: 5612)
        model.refreshActivityFeedNow()
        reply(model, [newer, busy[0]])
        XCTAssertEqual(model.activityFeed.headRevision, revision)
        XCTAssertEqual(model.activityFeed.followHeadGeneration, follow + 1)

        model.activityFeed.pinVisibleRow = true
        model.activityFeed.viewport.anchorRowID = busy[0].id
        model.activityFeedDisappeared()
        XCTAssertFalse(model.activityFeed.pinVisibleRow)
        XCTAssertEqual(model.activityFeed.newAboveCount, 0)
        let beforeReopen = sent().count
        model.activityFeedAppeared()
        XCTAssertEqual(sent().count, beforeReopen + 1, "reopen refreshes the loaded feed")
    }

    func testCatchUpRunsAfterAnInFlightOlderPageSettles() {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        let cursor = ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 127)
        reply(model, ActivityFeedFixtures.busyDay(), cursor: cursor)
        model.loadOlderActivity()
        XCTAssertTrue(model.activityFeed.loading)
        let inFlight = sent().count
        model.catchUpActivityFeedFromWake()
        XCTAssertEqual(sent().count, inFlight, "a pending older page holds the catch-up")
        XCTAssertTrue(model.activityFeedCatchUpPending)
        reply(model, Array(ActivityFeedFixtures.busyDay().suffix(2)))
        XCTAssertEqual(sent().count, inFlight + 1, "the catch-up runs once the older page settles")
        XCTAssertFalse(model.activityFeedCatchUpPending)
        XCTAssertEqual(model.activityFeed.pending?.purpose, .refresh)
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

    func testAllProductsInvalidationFromEachProductSchedulesARefresh() async {
        let (model, sent) = connectedModel()
        let now = "2026-12-01T00:00:00Z"
        model.products.append(WorkProduct(
            id: "prod_docs", name: "Docs site", slug: "docs-site", description: "", repoRemoteURL: nil,
            status: "active", createdAt: now, updatedAt: now))
        model.refetchCoalescingPolicy = RefetchCoalescingPolicy(window: .zero, maxWait: .seconds(1))
        model.activityFeedRefreshDelay = .zero

        model.activityFeedAppeared()
        reply(model, ActivityFeedFixtures.busyDay())
        var filters = model.activityFeed.filters
        filters.scope = .allProducts
        model.setActivityFeedFilters(filters)
        reply(model, ActivityFeedFixtures.allProducts())

        let countBefore = sent().count
        model.applyEventForTest(.workInvalidated(
            topic: model.workTopic(forProductID: "prod_docs"), productId: "prod_docs",
            itemIds: ["task_theme"]))
        await waitForActivityRefresh(model)
        XCTAssertEqual(sent().count, countBefore + 1, "an other-product signal refreshes the all-products feed")
        reply(model, ActivityFeedFixtures.allProducts())

        let afterDocs = sent().count
        model.applyEventForTest(.workInvalidated(
            topic: model.workTopic(forProductID: boss.id), productId: boss.id,
            itemIds: ["task_cache"]))
        await waitForActivityRefresh(model)
        XCTAssertEqual(sent().count, afterDocs + 1, "the selected product also refreshes the all-products feed")
        reply(model, ActivityFeedFixtures.allProducts())

        filters.scope = .selectedProduct
        model.setActivityFeedFilters(filters)
        reply(model, ActivityFeedFixtures.busyDay())
        let afterSwitch = sent().count
        model.applyEventForTest(.workInvalidated(
            topic: model.workTopic(forProductID: "prod_docs"), productId: "prod_docs",
            itemIds: ["task_theme"]))
        for _ in 0..<40 { await Task.yield() }
        await model.activityFeedRefreshTask?.value
        XCTAssertEqual(sent().count, afterSwitch, "a selected-product feed ignores another product's signal")
    }

    func testRefreshDoesNotDuplicateOrReorderRows() {
        let busy = ActivityFeedFixtures.busyDay()
        var state = ActivityFeedFixtures.loaded(Array(busy.dropFirst(2)))
        state.pinVisibleRow = true
        state.begin(requestID: "r1", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: busy), requestID: "r1")
        let ids = state.events.map(\.id)
        XCTAssertEqual(ids, busy.map(\.id))
        XCTAssertEqual(Set(ids).count, ids.count)

        state.begin(requestID: "r2", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: busy), requestID: "r2")
        XCTAssertEqual(state.events.map(\.id), ids)
        XCTAssertEqual(Set(state.events.map(\.id)).count, state.events.count)
        XCTAssertEqual(state.newAboveCount, 2, "a second refresh of the same head does not add more")
    }

    func testReconnectAndWakeCatchUpWithoutAClick() {
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        reply(model, ActivityFeedFixtures.busyDay())
        let loaded = sent().count

        model.activityFeedAppeared()
        XCTAssertEqual(sent().count, loaded + 1, "reconnect refreshes the loaded feed")
        reply(model, ActivityFeedFixtures.busyDay())

        model.catchUpActivityFeedFromWake()
        XCTAssertEqual(sent().count, loaded + 2, "wake refreshes while the window is open")

        model.activityFeedDisappeared()
        model.catchUpActivityFeedFromWake()
        XCTAssertEqual(sent().count, loaded + 2, "a closed window does no refresh work")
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

    func testShowingNewEventsOnAFullListSkipsNoHistory() {
        // `many` numbers the newest event highest, so the last 1,100 of 1,103
        // are the history before three new events arrive.
        let all = ActivityFeedFixtures.many(1_103)
        let history = Array(all.dropFirst(3))
        func cursor(after event: ActivityFeedEvent) -> ActivityFeedCursor {
            ActivityFeedCursor(epochId: "task_status_audit_v1", seq: event.ledgerId)
        }
        var state = ActivityFeedFixtures.loaded(Array(history.prefix(1_000)))
        state.begin(requestID: "o0", purpose: .older, key: state.key!)
        state.receive(ActivityFeedPage(events: [], nextCursor: cursor(after: history[999])), requestID: "o0")

        state.begin(requestID: "r", purpose: .refresh, key: state.key!)
        state.receive(
            ActivityFeedPage(events: Array(all.prefix(50)), nextCursor: cursor(after: all[49])), requestID: "r")
        XCTAssertEqual(state.events.map(\.id), all.prefix(1_000).map(\.id))

        // Answer the next older page as the engine would: rows before the cursor.
        let seq = state.nextCursor!.seq
        let page = Array(all.filter { $0.ledgerId < seq }.prefix(50))
        var seen = Set(state.events.map(\.id))
        state.begin(requestID: "o1", purpose: .older, key: state.key!)
        state.receive(ActivityFeedPage(events: page), requestID: "o1")
        seen.formUnion(state.events.map(\.id))
        XCTAssertEqual(seen, Set(all.prefix(1_050).map(\.id)))
    }

    func testAnEventAnchoredAtAnEarlierLedgerRowStillCountsAsNew() {
        let all = ActivityFeedFixtures.many(100)
        let head = Array(all.prefix(50))
        var state = ActivityFeedFixtures.loaded(Array(head.dropFirst(5)))
        // A refresh already showed newer rows; then an event anchored at an
        // earlier ledger row than the newest one seen is first emitted.
        state.begin(requestID: "r1", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: head), requestID: "r1")
        XCTAssertEqual(state.events.map(\.id), head.map(\.id))
        // A ledger row below the newest one seen, but never shown.
        let lateEvent = ActivityFeedFixtures.event(
            ledger: head[0].ledgerId - 200, kind: "merge_requested", title: "Merge requested",
            item: ActivityFeedFixtures.Item(id: "task_late", shortID: 1, name: "Late"), at: 1)
        state.begin(requestID: "r2", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: [head[0], lateEvent] + Array(head.dropFirst(1).prefix(10))), requestID: "r2")
        XCTAssertTrue(state.events.contains { $0.id == lateEvent.id })
    }

    func testALateEventInsertedWhilePinnedCountsAsNewAbove() {
        let all = ActivityFeedFixtures.many(100)
        let head = Array(all.prefix(50))
        var state = ActivityFeedFixtures.loaded(Array(head.dropFirst(5)))
        state.begin(requestID: "r1", purpose: .refresh, key: state.key!)
        state.receive(ActivityFeedPage(events: head), requestID: "r1")
        XCTAssertEqual(state.newAboveCount, 0)

        state.pinVisibleRow = true
        state.viewport.anchorRowID = head.last!.id
        let lateEvent = ActivityFeedFixtures.event(
            ledger: head[0].ledgerId - 200, kind: "merge_requested", title: "Merge requested",
            item: ActivityFeedFixtures.Item(id: "task_late", shortID: 1, name: "Late"), at: 1)
        state.begin(requestID: "r2", purpose: .refresh, key: state.key!)
        state.receive(
            ActivityFeedPage(events: [head[0], lateEvent] + Array(head.dropFirst(1).prefix(10))),
            requestID: "r2")
        XCTAssertTrue(state.events.contains { $0.id == lateEvent.id })
        XCTAssertEqual(state.newAboveCount, 1, "a late insert below the current first row still counts")
        XCTAssertTrue(state.pinVisibleRow)
    }

    func testSlidingTheWindowKeepsTheRowBeingReadInPlace() throws {
        let all = ActivityFeedFixtures.many(1_200)
        func cursor(after index: Int) -> ActivityFeedCursor {
            ActivityFeedCursor(epochId: "task_status_audit_v1", seq: all[index].ledgerId)
        }
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        reply(model, Array(all.prefix(1_000)), cursor: cursor(after: 999))

        var positions: [String: CGFloat] = [:]
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 760, height: 640),
            styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: ActivityFeedWindow(
            loadsOnAppear: false, rowPositionProbe: { positions[$0] = $1 })
            .environmentObject(model).frame(width: 760, height: 640))
        window.contentView = host
        func settle() {
            for _ in 0..<5 {
                host.layoutSubtreeIfNeeded()
                RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            }
        }
        settle()

        // Scroll to the end until the footer asks for the older page. The
        // lazy stack refines its height estimate as it goes.
        let scroll = try XCTUnwrap(Self.scrollView(in: host))
        for _ in 0..<40 where sent().count < 2 {
            let document = try XCTUnwrap(scroll.documentView)
            let bottom = max(0, document.frame.height - scroll.contentView.bounds.height)
            scroll.contentView.scroll(to: NSPoint(x: 0, y: document.isFlipped ? bottom : 0))
            scroll.reflectScrolledClipView(scroll.contentView)
            settle()
        }
        XCTAssertEqual(sent().count, 2, "reaching the end asks for one older page")

        // The list only tracks a row once the reader scrolls it, so finish
        // with wheel events, as a reader would.
        for delta in [40, 40, -40, -40, -40] {
            let event = try XCTUnwrap(
                CGEvent(
                    scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1,
                    wheel1: Int32(delta), wheel2: 0, wheel3: 0))
            scroll.scrollWheel(with: try XCTUnwrap(NSEvent(cgEvent: event)))
            settle()
        }

        // The last loaded row is on screen at the end of the list.
        let reading = all[999].id
        let before = try XCTUnwrap(positions[reading])
        XCTAssertTrue((0..<640).contains(before), "row being read is visible, at \(before)")

        reply(model, Array(all[1_000..<1_050]), cursor: cursor(after: 1_049))
        XCTAssertTrue(model.activityFeed.hasDroppedNewer, "the page slid the window")
        settle()

        XCTAssertEqual(try XCTUnwrap(positions[reading]), before, accuracy: 2, "the row being read must not move")
        XCTAssertEqual(sent().count, 2, "no further page is requested without scrolling")
        withExtendedLifetime(window) {}
    }

    func testHostedRefreshWhileScrolledKeepsTheReadRowInPlace() throws {
        let all = ActivityFeedFixtures.many(80)
        let shown = Array(all.dropFirst(3))
        let (model, _) = connectedModel()
        model.activityFeedAppeared()
        reply(model, shown)

        var positions: [String: CGFloat] = [:]
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 760, height: 640),
            styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: ActivityFeedWindow(
            loadsOnAppear: false, rowPositionProbe: { positions[$0] = $1 })
            .environmentObject(model).frame(width: 760, height: 640))
        window.contentView = host
        func settle() {
            for _ in 0..<3 {
                host.layoutSubtreeIfNeeded()
                RunLoop.current.run(until: Date().addingTimeInterval(0.04))
            }
        }
        settle()
        let scroll = try XCTUnwrap(Self.scrollView(in: host))
        let document = try XCTUnwrap(scroll.documentView)
        let mid = max(80, document.frame.height / 3)
        scroll.contentView.scroll(to: NSPoint(
            x: 0, y: document.isFlipped ? mid : max(0, document.frame.height - mid)))
        scroll.reflectScrolledClipView(scroll.contentView)
        settle()
        for _ in 0..<3 {
            try sendScrollWheel(delta: 40, to: scroll)
            settle()
        }
        XCTAssertTrue(model.activityFeed.pinVisibleRow, "scrolling away from the head pins the list")

        let reading = try XCTUnwrap(
            positions.first { (0..<640).contains($0.value) && $0.key != shown.first?.id }?.key)
        let before = try XCTUnwrap(positions[reading])
        XCTAssertTrue((0..<640).contains(before), "row being read is visible, at \(before)")
        let revision = model.activityFeed.headRevision

        model.refreshActivityFeedNow()
        reply(model, all)
        settle()

        XCTAssertTrue(model.activityFeed.pinVisibleRow)
        XCTAssertEqual(model.activityFeed.headRevision, revision)
        XCTAssertEqual(model.activityFeed.events.first?.id, all.first?.id, "new entries are present")
        XCTAssertEqual(try XCTUnwrap(positions[reading]), before, accuracy: 2, "the row being read must not move")
        withExtendedLifetime(window) {}
    }

    func testHostedRefreshAtTheTopKeepsARowExpanded() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let all = ActivityFeedFixtures.many(40)
            let shown = Array(all.dropFirst(3))
            let (model, _) = connectedModel()
            model.activityFeedAppeared()
            reply(model, shown)

            var positions: [String: CGFloat] = [:]
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 760, height: 640),
                styleMask: [.titled], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            let host = NSHostingView(rootView: ActivityFeedWindow(
                loadsOnAppear: false, rowPositionProbe: { positions[$0] = $1 })
                .environmentObject(model).frame(width: 760, height: 640))
            window.contentView = host
            defer { window.close() }
            settleHostedFeed(host)

            let expandID = shown[0].id
            let header = try XCTUnwrap(
                AccessibilityTestHelpers.findIdentifier("history-disclosure-\(expandID)", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(header))
            settleHostedFeed(host)
            XCTAssertEqual(AccessibilityTestHelpers.value(of: header) as? String, "expanded")

            let revision = model.activityFeed.headRevision
            model.refreshActivityFeedNow()
            reply(model, all)
            settleHostedFeed(host)

            XCTAssertEqual(model.activityFeed.headRevision, revision, "the list is not recreated")
            XCTAssertFalse(model.activityFeed.pinVisibleRow, "following the head must not pin")
            XCTAssertEqual(model.activityFeed.events.first?.id, all.first?.id)
            let headerAfter = try XCTUnwrap(
                AccessibilityTestHelpers.findIdentifier("history-disclosure-\(expandID)", in: host))
            XCTAssertEqual(AccessibilityTestHelpers.value(of: headerAfter) as? String, "expanded")
            let headY = try XCTUnwrap(positions[all[0].id])
            XCTAssertTrue((-8..<640).contains(headY), "the new head is shown, at \(headY)")
            let scroll = try XCTUnwrap(Self.scrollView(in: host))
            XCTAssertLessThanOrEqual(
                contentOffsetFromTop(scroll), 8, "refresh at the top stays at offset 0")

            let follow = model.activityFeed.followHeadGeneration
            let newer = ActivityFeedFixtures.many(43)
            model.refreshActivityFeedNow()
            reply(model, Array(newer.prefix(50)))
            settleHostedFeed(host)
            XCTAssertEqual(model.activityFeed.followHeadGeneration, follow + 1)
            XCTAssertFalse(model.activityFeed.pinVisibleRow, "a second refresh still follows the head")
            XCTAssertEqual(model.activityFeed.events.first?.id, newer.first?.id)
            XCTAssertLessThanOrEqual(
                contentOffsetFromTop(scroll), 8, "a second follow-head refresh stays at the top")
            withExtendedLifetime(window) {}
        }
    }

    func testHostedScrollingPublishesNothingAndForgetsRowsLeftBehind() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let all = ActivityFeedFixtures.many(203)
            let shown = Array(all.dropFirst(3))
            let (model, _) = connectedModel()
            model.activityFeedAppeared()
            reply(model, shown)

            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 760, height: 640),
                styleMask: [.titled], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            let host = NSHostingView(rootView: ActivityFeedWindow(loadsOnAppear: false)
                .environmentObject(model).frame(width: 760, height: 640))
            window.contentView = host
            defer { window.close() }
            settleHostedFeed(host)

            let expandID = shown[0].id
            let header = try XCTUnwrap(
                AccessibilityTestHelpers.findIdentifier("history-disclosure-\(expandID)", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(header))
            settleHostedFeed(host)

            let scroll = try XCTUnwrap(Self.scrollView(in: host))
            for _ in 0..<3 {
                try sendScrollWheel(delta: -200, to: scroll)
                settleHostedFeed(host)
            }
            XCTAssertTrue(model.activityFeed.pinVisibleRow)
            let viewport = model.activityFeed.viewport
            let before = viewport.visibleRowIDs
            var publishes = 0
            let observer = model.objectWillChange.sink { publishes += 1 }
            defer { observer.cancel() }
            for _ in 0..<5 {
                try sendScrollWheel(delta: -400, to: scroll)
                settleHostedFeed(host)
            }
            XCTAssertNotEqual(viewport.visibleRowIDs, before, "the scroll changed which rows show")
            XCTAssertEqual(publishes, 0, "viewport bookkeeping must not invalidate observing views")
            let leftBehind = viewport.visibleRowIDs
            XCTAssertFalse(leftBehind.isEmpty)

            model.refreshActivityFeedNow()
            reply(model, all)
            settleHostedFeed(host)
            let jump = try XCTUnwrap(
                AccessibilityTestHelpers.findButton(labeled: "3 new events", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(jump))
            settleHostedFeed(host)

            XCTAssertLessThanOrEqual(contentOffsetFromTop(scroll), 8, "the jump scrolls to the head")
            XCTAssertTrue(viewport.visibleRowIDs.contains(all[0].id))
            XCTAssertTrue(
                viewport.visibleRowIDs.isDisjoint(with: leftBehind),
                "rows left behind by the jump must not be trimmed around")
            let headerAfter = try XCTUnwrap(
                AccessibilityTestHelpers.findIdentifier("history-disclosure-\(expandID)", in: host))
            XCTAssertEqual(AccessibilityTestHelpers.value(of: headerAfter) as? String, "expanded")
            withExtendedLifetime(window) {}
        }
    }

    func testPinnedGapRefreshPagesUntilTheShownRowsOverlap() {
        let many = ActivityFeedFixtures.many(120)
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        reply(model, Array(many.suffix(50)))
        model.activityFeed.pinVisibleRow = true
        model.activityFeed.viewport.anchorRowID = many.last!.id
        let revision = model.activityFeed.headRevision
        let reading = many.last!.id
        model.refreshActivityFeedNow()
        reply(
            model, Array(many.prefix(50)),
            cursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: many[49].ledgerId))
        XCTAssertEqual(model.activityFeed.pending?.purpose, .bridge)
        XCTAssertEqual(sent().count, 3, "a pinned gap asks for older pages from the new head")
        reply(
            model, Array(many[50..<100]),
            cursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: many[99].ledgerId))
        XCTAssertEqual(model.activityFeed.events.map(\.id), many.map(\.id))
        XCTAssertEqual(model.activityFeed.events.last?.id, reading)
        XCTAssertEqual(model.activityFeed.headRevision, revision)
        XCTAssertNil(model.activityFeed.pending)
    }

    func testFailedBridgeRetriesOnRefreshAndFillsTheGap() {
        let many = ActivityFeedFixtures.many(120)
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        reply(model, Array(many.suffix(50)))
        model.activityFeed.pinVisibleRow = true
        model.activityFeed.viewport.anchorRowID = many.last!.id
        let reading = many.last!.id
        model.refreshActivityFeedNow()
        reply(
            model, Array(many.prefix(50)),
            cursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: many[49].ledgerId))
        XCTAssertEqual(model.activityFeed.pending?.purpose, .bridge)
        model.disconnectActivityFeed()
        XCTAssertFalse(model.activityFeed.needsBridgePage)
        XCTAssertFalse(model.activityFeed.hasDroppedNewer, "an abandoned fill must not look like a dropped head")
        XCTAssertEqual(model.activityFeed.events.last?.id, reading)

        let afterFail = sent().count
        model.retryActivityFeed()
        reply(
            model, Array(many.prefix(50)),
            cursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: many[49].ledgerId))
        XCTAssertEqual(model.activityFeed.pending?.purpose, .bridge, "retry must restart the gap fill")
        XCTAssertGreaterThan(sent().count, afterFail)
        reply(
            model, Array(many[50..<100]),
            cursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: many[99].ledgerId))
        XCTAssertEqual(model.activityFeed.events.map(\.id), many.map(\.id))
        XCTAssertEqual(model.activityFeed.events.last?.id, reading)
        XCTAssertFalse(model.activityFeed.needsBridgePage)
    }

    func testPinnedGapRefreshSendsBridgeWhileTheFooterIsVisible() {
        let many = ActivityFeedFixtures.many(120)
        let (model, sent) = connectedModel()
        model.activityFeedAppeared()
        reply(model, Array(many.suffix(50)))
        model.activityFeed.pinVisibleRow = true
        model.activityFeed.viewport.anchorRowID = many.last!.id
        model.activityFeedFooterVisible = true
        model.refreshActivityFeedNow()
        reply(
            model, Array(many.prefix(50)),
            cursor: ActivityFeedCursor(epochId: "task_status_audit_v1", seq: many[49].ledgerId))
        XCTAssertEqual(model.activityFeed.pending?.purpose, .bridge)
        XCTAssertEqual(sent().count, 3, "a visible footer must not skip the gap-fill request")
        XCTAssertEqual((sent()[2]["cursor"] as? [String: Any])?["seq"] as? Int64, many[49].ledgerId)
        XCTAssertFalse(model.activityFeed.canLoadOlder)
    }

    // MARK: Title layout

    func testInlineLabelsHideTheTaskNameButKeepProvenanceLinks() throws {
        let item = ActivityFeedFixtures.Item(id: "task_review", shortID: 5689, name: "Refresh the landing page theme")
        let event = ActivityFeedFixtures.event(
            ledger: 1, kind: "review_completed", title: "Review completed: 4 findings, revision created",
            item: item, at: 100, pullRequest: 5689)
        var history = event.event
        history.links.append(WorkItemHistoryLink(
            kind: "work_item", label: "Revision", target: "task_review_rev_2"))
        let row = ActivityFeedRow(ActivityFeedEvent(
            event: history, ledgerId: event.ledgerId, importance: event.importance, product: event.product))

        let inline = row.presentation.inlineLinks(ownPR: nil, itemName: row.event.itemName)
        XCTAssertEqual(inline.map(\.link.target),
                       [ActivityFeedFixtures.pullRequestBase + "5689", "task_review_rev_2"],
                       "the row can still open the PR; the item's own link is not repeated")
        XCTAssertEqual(inline.map(\.shortLabel), ["PR #5689", nil],
                       "a PR link carrying the task's own name is labelled by number")

        var revisionNamedLikeTask = history
        revisionNamedLikeTask.links = [
            WorkItemHistoryLink(kind: "work_item", label: item.name, target: item.id),
            WorkItemHistoryLink(kind: "work_item", label: item.name, target: "task_review_rev_2"),
        ]
        let revisionRow = WorkHistoryRowPresentation(event: revisionNamedLikeTask)
        XCTAssertEqual(
            revisionRow.inlineLinks(ownPR: nil, itemName: item.name).map(\.link.target),
            ["task_review_rev_2"],
            "a revision the event happened on still adds provenance even with the same name")

        var titledPR = history
        titledPR.links = [
            WorkItemHistoryLink(kind: "work_item", label: item.name, target: item.id),
            WorkItemHistoryLink(kind: "pull_request", label: "Refresh theme contrast ratios",
                                target: "https://github.com/spinyfin/mono/pull/5689"),
        ]
        let titled = WorkHistoryRowPresentation(event: titledPR).inlineLinks(ownPR: nil, itemName: item.name)
        XCTAssertEqual(titled.map(\.link.kind), ["pull_request"], "a PR title that adds information stays visible")
        XCTAssertEqual(titled.map(\.shortLabel), [nil])
    }

    func testActivityTitleUsesFreeWidthAcrossWindowSizes() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let windowWidths: [(String, CGFloat)] = [
                ("narrow", 620 - 32), ("usual", 675 - 32), ("wide", 900 - 32),
            ]
            let item = ActivityFeedFixtures.Item(id: "task_layout", shortID: 5688,
                                                 name: "Cache the file list between checks")
            let reviewItem = ActivityFeedFixtures.Item(id: "task_review", shortID: 5689,
                                                       name: "Refresh the landing page theme")
            let longWithPR = ActivityFeedFixtures.event(
                ledger: 1, kind: "merge_cancelled",
                title: "Merge request cancelled (the pull request has merge conflicts): PR #5688",
                item: item, at: 100, pullRequest: 5688)
            let longWithoutPR = ActivityFeedFixtures.event(
                ledger: 2, kind: "review_completed",
                title: "A deliberately long activity title that needs every free point of the row to fit without cutting",
                item: item, at: 99)
            let shortWithPR = ActivityFeedFixtures.event(
                ledger: 3, kind: "merge_requested", title: "Set to merge: PR #5688",
                item: item, at: 98, pullRequest: 5688)
            let shortWithLabel = makeActivityRow(
                ActivityFeedFixtures.event(
                    ledger: 4, kind: "review_completed", title: "Review completed: 4 findings",
                    item: reviewItem, at: 97, pullRequest: 5689),
                prLabel: "Refresh theme contrast ratios",
                extraLinks: [WorkItemHistoryLink(kind: "work_item", label: "Revision", target: "task_review_rev_2")])
            let rows = [longWithPR, longWithoutPR, shortWithPR, shortWithLabel]

            for (name, width) in windowWidths {
                for event in rows {
                    let row = ActivityFeedRow(event)
                    let frames = try renderedRowFrames(row, width: width)
                    XCTAssertGreaterThan(frames.header.width, 40, "\(name): title has room")
                    XCTAssertGreaterThan(frames.time.width, 0, "\(name): time stays visible")
                    XCTAssertLessThanOrEqual(
                        abs(frames.time.maxX - (frames.header.minX + width)), 2,
                        "\(name): the row fills its width")
                    for (previous, next) in zip(frames.ordered, frames.ordered.dropFirst()) {
                        XCTAssertGreaterThanOrEqual(next.minX - previous.maxX, -1,
                                                    "\(name): \(row.id) items do not overlap")
                    }
                    let trailing = frames.links.values.sorted { $0.minX < $1.minX } + [frames.time]
                    for (previous, next) in zip(trailing, trailing.dropFirst()) {
                        XCTAssertLessThanOrEqual(next.minX - previous.maxX, 10,
                                                 "\(name): \(row.id) labels and time stay together")
                    }
                    if let pullRequest = frames.pullRequest {
                        XCTAssertLessThanOrEqual(pullRequest.minX - frames.header.maxX, 6,
                                                 "\(name): the PR link follows the title")
                    }
                    let natural = naturalTitleRowWidth(row)
                    let items = frames.ordered.dropFirst()
                    let itemsWidth = items.reduce(CGFloat(0)) { $0 + $1.width }
                    if natural + itemsWidth + CGFloat(items.count) * 8 <= width - 1 {
                        XCTAssertGreaterThanOrEqual(
                            frames.header.width, natural - 3,
                            "\(name): \(row.id) shows the whole title when it fits")
                    }
                    if row.presentation.namedPR != nil {
                        XCTAssertNotNil(frames.pullRequest, "\(name): named PR stays visible")
                    }
                }
            }
        }
    }

    func testLongTitleKeepsWidthWhileLabelsShrinkFirst() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let item = ActivityFeedFixtures.Item(id: "task_labels", shortID: 5690,
                                                 name: "Cache the file list between checks")
            let base = ActivityFeedFixtures.event(
                ledger: 1, kind: "review_completed",
                title: "A deliberately long activity title that needs every free point of the row to fit without cutting",
                item: item, at: 100)
            let withoutLabel = ActivityFeedRow(base)
            let withLabel = ActivityFeedRow(makeActivityRow(
                ActivityFeedFixtures.event(
                    ledger: 2, kind: "review_completed",
                    title: "A deliberately long activity title that needs every free point of the row to fit without cutting",
                    item: item, at: 99),
                extraLinks: [WorkItemHistoryLink(kind: "work_item", label: "Revision", target: "task_labels_rev_2")]))
            let width: CGFloat = 620 - 32
            let noLabelFrames = try renderedRowFrames(withoutLabel, width: width)
            let labelFrames = try renderedRowFrames(withLabel, width: width)

            XCTAssertGreaterThanOrEqual(
                labelFrames.header.width, noLabelFrames.header.width - 2,
                "the title keeps its width; the lower-priority label gives way first")
            XCTAssertNil(labelFrames.links["history-link-work_item-task_labels_rev_2"],
                         "a title wider than the row leaves no room for the label")

            let short = ActivityFeedRow(makeActivityRow(
                ActivityFeedFixtures.event(
                    ledger: 3, kind: "review_completed", title: "Review completed: 4 findings",
                    item: item, at: 98),
                extraLinks: [WorkItemHistoryLink(kind: "work_item", label: "Revision", target: "task_labels_rev_2")]))
            let shortFrames = try renderedRowFrames(short, width: 900 - 32)
            let revision = try XCTUnwrap(shortFrames.links["history-link-work_item-task_labels_rev_2"])
            XCTAssertGreaterThanOrEqual(revision.width, naturalLabelWidth("Revision") - 3,
                                        "a label remains readable when there is room")

            let collapsedHeights = [withoutLabel, withLabel, short].map { row in
                let host = NSHostingView(rootView: WorkHistoryEventRow(
                    row: row.presentation, ownPR: nil, openLink: { _, _ in }, origin: nil,
                    initiallyExpanded: false, itemName: row.event.itemName).frame(width: width))
                host.layoutSubtreeIfNeeded()
                return host.fittingSize.height
            }
            for height in collapsedHeights {
                XCTAssertEqual(height, collapsedHeights[0], accuracy: 0.5,
                               "labels and title length leave the row height unchanged")
            }
        }
    }

    func testShortPullRequestTitleReadsAsOneSentenceInAWideRow() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let item = ActivityFeedFixtures.Item(id: "task_short", shortID: 5612,
                                                 name: "Cache the file list between checks")
            let row = ActivityFeedRow(ActivityFeedFixtures.event(
                ledger: 1, kind: "pr_merged", title: "Pull request merged: PR #5612",
                item: item, at: 100, pullRequest: 5612))
            let frames = try renderedRowFrames(row, width: 900 - 32)
            let pullRequest = try XCTUnwrap(frames.pullRequest)
            XCTAssertLessThanOrEqual(frames.header.width, naturalTitleRowWidth(row) + 3,
                                     "the title button ends where its text ends")
            XCTAssertLessThanOrEqual(pullRequest.minX - frames.header.maxX, 6)
            XCTAssertGreaterThan(frames.time.minX - pullRequest.maxX, 100,
                                 "spare width sits after the link")
        }
    }

    func testLabelsWithNoRoomAreRemovedFromTheRow() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let item = ActivityFeedFixtures.Item(id: "task_narrow", shortID: 5691,
                                                 name: "Cache the file list between checks")
            let row = ActivityFeedRow(makeActivityRow(
                ActivityFeedFixtures.event(
                    ledger: 1, kind: "review_completed",
                    title: "A deliberately long activity title that cannot fit in a narrow row with any labels",
                    item: item, at: 100),
                extraLinks: [
                    WorkItemHistoryLink(kind: "work_item", label: "Revision", target: "task_narrow_rev_2"),
                    WorkItemHistoryLink(kind: "transcript", label: "Transcript", target: "/recorded-run"),
                    WorkItemHistoryLink(kind: "review_guide", label: "Review guide", target: "guide_1"),
                ]))
            XCTAssertEqual(row.presentation.inlineLinks(ownPR: nil, itemName: item.name).count, 3)

            let host = NSHostingView(rootView: WorkHistoryEventRow(
                row: row.presentation, ownPR: nil, openLink: { _, _ in }, origin: nil,
                initiallyExpanded: false, itemName: item.name)
                .frame(width: 300, height: 56, alignment: .topLeading))
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 300, height: 56),
                styleMask: [.borderless], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            window.contentView = host
            host.frame = NSRect(x: 0, y: 0, width: 300, height: 56)
            defer { window.close() }
            for _ in 0..<3 {
                host.layoutSubtreeIfNeeded()
                RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            }

            for identifier in [
                "history-link-work_item-task_narrow_rev_2", "history-link-transcript-/recorded-run",
                "history-link-review_guide-guide_1",
            ] {
                XCTAssertNil(AccessibilityTestHelpers.findIdentifier(identifier, in: host), identifier)
            }
            let header = try XCTUnwrap(
                AccessibilityTestHelpers.findIdentifier("history-disclosure-\(row.id)", in: host))
            let frame = try accessibilityScreenFrame(of: header)
            let hit = try XCTUnwrap(
                host.accessibilityHitTest(NSPoint(x: frame.midX, y: frame.midY)) as? NSObject)
            XCTAssertEqual(AccessibilityTestHelpers.identifier(of: hit), "history-disclosure-\(row.id)",
                           "nothing sits over the title")
        }
    }

    private func makeActivityRow(
        _ event: ActivityFeedEvent, prLabel: String? = nil,
        extraLinks: [WorkItemHistoryLink] = []
    ) -> ActivityFeedEvent {
        var history = event.event
        if let prLabel {
            history.links = history.links.map { link in
                link.kind == "pull_request"
                    ? WorkItemHistoryLink(kind: link.kind, label: prLabel, target: link.target) : link
            }
        }
        history.links.append(contentsOf: extraLinks)
        return ActivityFeedEvent(
            event: history, ledgerId: event.ledgerId, importance: event.importance, product: event.product)
    }

    private struct RenderedRowFrames {
        let header: CGRect
        let time: CGRect
        let pullRequest: CGRect?
        let links: [String: CGRect]
        var ordered: [CGRect] {
            ([header] + (pullRequest.map { [$0] } ?? []) + links.values.sorted { $0.minX < $1.minX } + [time])
                .sorted { $0.minX < $1.minX }
        }
    }

    private func renderedRowFrames(_ row: ActivityFeedRow, width: CGFloat) throws -> RenderedRowFrames {
        let host = NSHostingView(rootView: WorkHistoryEventRow(
            row: row.presentation, ownPR: nil, openLink: { _, _ in }, origin: nil,
            initiallyExpanded: false, itemName: row.event.itemName)
            .frame(width: width, height: 56, alignment: .topLeading))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: width, height: 56),
            styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        host.frame = NSRect(x: 0, y: 0, width: width, height: 56)
        defer { window.close() }
        for _ in 0..<3 {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }

        let headerNode = try XCTUnwrap(
            AccessibilityTestHelpers.findIdentifier("history-disclosure-\(row.id)", in: host))
        let timeNode = try XCTUnwrap(
            AccessibilityTestHelpers.findIdentifier("history-time-\(row.id)", in: host))
        var links: [String: CGRect] = [:]
        if let prLink = row.presentation.namedPR?.link.link {
            let identifier = "history-link-pull_request-\(prLink.target)"
            if let node = AccessibilityTestHelpers.findIdentifier(identifier, in: host) {
                links[identifier] = try accessibilityScreenFrame(of: node)
            }
        }
        for item in row.presentation.inlineLinks(ownPR: nil, itemName: row.event.itemName) {
            let identifier = "history-link-\(item.link.kind)-\(item.link.target)"
            if let node = AccessibilityTestHelpers.findIdentifier(identifier, in: host) {
                links[identifier] = try accessibilityScreenFrame(of: node)
            }
        }
        let prFrame = row.presentation.namedPR.flatMap { named -> CGRect? in
            links.removeValue(forKey: "history-link-pull_request-\(named.link.link.target)")
        }
        return RenderedRowFrames(
            header: try accessibilityScreenFrame(of: headerNode),
            time: try accessibilityScreenFrame(of: timeNode),
            pullRequest: prFrame,
            links: links)
    }

    private func accessibilityScreenFrame(of node: NSObject) throws -> CGRect {
        let selector = NSSelectorFromString("accessibilityFrame")
        guard node.responds(to: selector) else { throw NSError(domain: "ActivityFeedTests", code: 1) }
        typealias Frame = @convention(c) (AnyObject, Selector) -> CGRect
        let frame = unsafeBitCast(node.method(for: selector), to: Frame.self)(node, selector)
        guard frame.width > 0, frame.height > 0 else { throw NSError(domain: "ActivityFeedTests", code: 2) }
        return frame
    }

    private func naturalTitleRowWidth(_ row: ActivityFeedRow) -> CGFloat {
        let title = row.presentation.namedPR?.prefix ?? row.presentation.title
        let host = NSHostingView(rootView: Text(title).fixedSize())
        host.layoutSubtreeIfNeeded()
        return host.fittingSize.width + 40
    }

    private func naturalLabelWidth(_ label: String) -> CGFloat {
        let host = NSHostingView(rootView: Text(label).font(.caption).lineLimit(1).fixedSize()
            .padding(.horizontal, 6).padding(.vertical, 2))
        host.layoutSubtreeIfNeeded()
        return host.fittingSize.width
    }

    private func settleHostedFeed(_ host: NSView) {
        for _ in 0..<5 {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
        if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
            host.cacheDisplay(in: host.bounds, to: bitmap)
        }
    }

    private func contentOffsetFromTop(_ scroll: NSScrollView) -> CGFloat {
        let clip = scroll.contentView
        guard let document = scroll.documentView else { return clip.bounds.origin.y }
        if document.isFlipped {
            return clip.bounds.origin.y
        }
        return max(0, document.frame.height - clip.bounds.height - clip.bounds.origin.y)
    }

    private func sendScrollWheel(delta: Int32, to scroll: NSScrollView) throws {
        let event = try XCTUnwrap(
            CGEvent(
                scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1,
                wheel1: delta, wheel2: 0, wheel3: 0))
        scroll.scrollWheel(with: try XCTUnwrap(NSEvent(cgEvent: event)))
    }

    private static func scrollView(in view: NSView) -> NSScrollView? {
        if let found = view as? NSScrollView { return found }
        return view.subviews.lazy.compactMap { scrollView(in: $0) }.first
    }

    private func waitForActivityRefresh(_ model: ChatViewModel) async {
        for _ in 0..<200 where model.activityFeedRefreshTask == nil {
            await Task.yield()
        }
        await model.activityFeedRefreshTask?.value
    }

    func testTopicsAddedByTheWindowRecoverRemediationState() {
        let (model, _) = connectedModel()
        let now = "2026-12-01T00:00:00Z"
        model.products.append(WorkProduct(
            id: "prod_docs", name: "Docs site", slug: "docs-site", description: "", repoRemoteURL: nil,
            status: "active", createdAt: now, updatedAt: now))
        var reads = 0
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "list_engine_attempts" { reads += 1 }
        }
        model.activityFeedAppeared()
        let afterOpening = reads

        var filters = model.activityFeed.filters
        filters.scope = .allProducts
        model.setActivityFeedFilters(filters)
        XCTAssertEqual(reads, afterOpening + 1, "a newly subscribed product recovers missed pushes")

        model.activityFeedDisappeared()
        XCTAssertEqual(reads, afterOpening + 1, "dropping topics reads nothing")
        model.activityFeedAppeared()
        XCTAssertEqual(reads, afterOpening + 2)
    }

    func testReconnectWhileHiddenCatchesUpWhenShown() {
        let (model, sent) = connectedModel()
        let host = NSHostingView(rootView: ActivityFeedWindow(loadsOnAppear: true)
            .environmentObject(model)
            .frame(width: 640, height: 420))
        let window = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: 640, height: 420),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.alphaValue = 0
        WindowVisibility.testOcclusionVisible = true
        defer { WindowVisibility.resetTestOverrides() }
        defer { window.close() }
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        RunLoop.current.run(until: Date().addingTimeInterval(0.2))
        XCTAssertGreaterThanOrEqual(sent().count, 1)
        reply(model, ActivityFeedFixtures.busyDay())
        let loaded = sent().count

        window.orderOut(nil)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        model.isConnected = false
        model.isConnected = true
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        XCTAssertEqual(sent().count, loaded,
                       "a reconnect while covered must not catch up until the window returns")

        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        WindowVisibility.ping(window)
        RunLoop.current.run(until: Date().addingTimeInterval(0.2))
        XCTAssertGreaterThan(sent().count, loaded,
                             "becoming visible must replay the missed reconnect catch-up")
    }

    func testWakeWhileHiddenCatchesUpWhenShown() {
        let (model, sent) = connectedModel()
        let host = NSHostingView(rootView: ActivityFeedWindow(loadsOnAppear: true)
            .environmentObject(model)
            .frame(width: 640, height: 420))
        let window = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: 640, height: 420),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.alphaValue = 0
        WindowVisibility.testOcclusionVisible = true
        defer { WindowVisibility.resetTestOverrides() }
        defer { window.close() }
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        RunLoop.current.run(until: Date().addingTimeInterval(0.2))
        reply(model, ActivityFeedFixtures.busyDay())
        let loaded = sent().count

        window.orderOut(nil)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        NSWorkspace.shared.notificationCenter.post(
            name: NSWorkspace.didWakeNotification, object: NSWorkspace.shared
        )
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        XCTAssertEqual(sent().count, loaded,
                       "a wake while covered must not catch up until the window returns")

        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        WindowVisibility.ping(window)
        RunLoop.current.run(until: Date().addingTimeInterval(0.2))
        XCTAssertGreaterThan(sent().count, loaded,
                             "becoming visible must catch up after a wake that happened while hidden")
    }

    func testFixtureLogViewerReadsNoLogs() {
        let fixture = DiagnosticsComponentScene.logFixture
        let logs = LogViewerModel(fixtureEntries: fixture)
        logs.start()
        RunLoop.current.run(until: Date().addingTimeInterval(0.2))
        XCTAssertEqual(logs.entries.map(\.id), fixture.map(\.id))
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

    // MARK: Provenance link routing

    func testSourceTranscriptLinkUsesOwningWorkItemIDInsteadOfCreatedItem() {
        let link = WorkItemHistoryLink(
            kind: "transcript",
            label: "Agent run",
            target: #"{"execution_id":"exec_origin","work_item_id":"task_origin"}"#
        )
        XCTAssertEqual(
            ActivityFeedWindow.resolveLinkAction(link, eventWorkItemId: "task_new", isKnownProject: { _ in false }),
            .openTranscript(taskId: "task_origin", executionId: "exec_origin")
        )
    }

    func testProjectOriginAndPlanDocumentWithoutWebURLResolveToActions() {
        let projectLink = WorkItemHistoryLink(kind: "origin", label: "My project", target: "proj_123")
        XCTAssertEqual(
            ActivityFeedWindow.resolveLinkAction(
                projectLink,
                eventWorkItemId: "task_new",
                isKnownProject: { $0 == "proj_123" }
            ),
            .revealProject(id: "proj_123")
        )

        let docLink = WorkItemHistoryLink(
            kind: "document",
            label: "docs/plan.md",
            target: #"{"path":"docs/plan.md","repo_remote_url":"https://github.com/acme/repo","git_ref":"main"}"#
        )
        XCTAssertEqual(
            ActivityFeedWindow.resolveLinkAction(docLink, eventWorkItemId: "task_new", isKnownProject: { _ in false }),
            .openDocument(
                WorkItemHistoryLink.DocumentTarget(
                    path: "docs/plan.md",
                    repoRemoteURL: "https://github.com/acme/repo",
                    gitRef: "main"
                ),
                workItemId: "task_new"
            )
        )
    }
}

final class ActivityActorPortraitsTests: XCTestCase {
    private func actor(_ name: String, reconciler: Bool = false) -> ActivityActor {
        ActivityActor(name: name, role: "reviewed", reconciler: reconciler)
    }

    func testAtMostThreePicturesAndTheReconcilerStaysVisible() {
        let actors = ["Phlox", "Kira", "Data", "Worf"].map { actor($0) } + [actor("Seven", reconciler: true)]
        let (shown, hidden) = ActivityActorPortraits.layout(actors)
        XCTAssertEqual(shown.map(\.name), ["Phlox", "Kira", "Seven"])
        XCTAssertEqual(hidden.map(\.name), ["Data", "Worf"])
    }

    func testDescriptionNamesTheAgentTypeOnlyWhenKnown() {
        XCTAssertEqual(ActivityActorPortraits.describe(actor("Phlox")), "Phlox, reviewed")
        XCTAssertEqual(
            ActivityActorPortraits.describe(ActivityActor(name: "Phlox", role: "reviewed", agentType: "claude")),
            "Phlox, reviewed (Claude)")
    }

    func testAnEntryDecodesWithAndWithoutActors() throws {
        var wire: [String: Any] = [
            "id": "audit:1", "work_item_id": "task_a", "kind": "work_item_started", "title": "Started work",
            "links": [], "metadata": [String: Any](), "timestamp_is_lower_bound": false,
            "ledger_id": 1, "importance": "normal",
            "product": ["id": "prod", "name": "Product", "slug": "product"],
        ]
        let bare = try XCTUnwrap(ActivityFeedPage.parse(["events": [wire]]))
        XCTAssertEqual(bare.events.first?.actors, [])
        wire["actors"] = [["name": "Phlox", "role": "did the work", "agent_type": "codex",
                           "run": ["work_item_id": "task_a", "execution_id": "exec_a", "run_id": "run_a"]]]
        let attributed = try XCTUnwrap(ActivityFeedPage.parse(["events": [wire]]))
        XCTAssertEqual(attributed.events.first?.actors,
                       [ActivityActor(name: "Phlox", role: "did the work", agentType: "codex",
                                     run: .init(workItemId: "task_a", executionId: "exec_a", runId: "run_a"))])
    }
}
