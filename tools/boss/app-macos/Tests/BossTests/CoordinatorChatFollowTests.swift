import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatFollowTests: XCTestCase {
    private func geometry(_ offset: CGFloat, height: CGFloat = 1000, viewport: CGFloat = 400)
        -> CoordinatorChatScrollGeometry
    {
        CoordinatorChatScrollGeometry(
            offsetY: offset,
            contentSize: CGSize(width: 420, height: height),
            containerSize: CGSize(width: 420, height: viewport)
        )
    }

    func testLayoutGrowthAndComposerResizeNeverUnpin() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.pinToBottom()
        // Send, streamed deltas, tool output, and turn end all grow the document
        // before its offset catches up. None represents a user scrolling up.
        for height: CGFloat in [1100, 1250, 1500, 1700] {
            follow.geometryChanged(geometry(600, height: height))
            XCTAssertTrue(follow.shouldFollowLayout)
        }
        follow.geometryChanged(geometry(600, height: 1700, viewport: 500))
        XCTAssertTrue(follow.isFollowing)
    }

    func testScrollUpDuringStreamStaysUnpinnedUntilSendOrJump() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(600))
        follow.geometryChanged(geometry(400))
        XCTAssertFalse(follow.isFollowing)
        follow.phaseChanged(.decelerating, geometry: geometry(350))
        follow.phaseChanged(.idle, geometry: geometry(300))
        for height: CGFloat in [1100, 1250, 1500, 1700] {
            follow.geometryChanged(geometry(300, height: height))
            XCTAssertFalse(follow.isFollowing)
            XCTAssertFalse(follow.shouldFollowLayout)
        }
        follow.pinToBottom()
        XCTAssertTrue(follow.shouldFollowLayout)
        follow.geometryChanged(geometry(300, height: 1800))
        XCTAssertTrue(follow.isFollowing)
    }

    func testScrollingDownWhileContentGrowsDoesNotUnpin() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(600))
        follow.geometryChanged(geometry(600, height: 1200))
        follow.geometryChanged(geometry(650, height: 1200))
        follow.phaseChanged(.idle, geometry: geometry(650, height: 1200))
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testExplicitPinSupersedesAnActiveGesture() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(400))
        XCTAssertFalse(follow.isFollowing)
        follow.pinToBottom()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.idle, geometry: geometry(600))
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testLayoutDuringGestureAndProgrammaticScrollingDoNotUnpin() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(600))
        follow.geometryChanged(geometry(700, height: 1200))
        XCTAssertTrue(follow.isFollowing)
        XCTAssertFalse(follow.shouldFollowLayout)
        follow.phaseChanged(.idle, geometry: geometry(700, height: 1200))
        follow.phaseChanged(.animating, geometry: geometry(700, height: 1200))
        follow.geometryChanged(geometry(750, height: 1200))
        XCTAssertTrue(follow.isFollowing)
    }

    func testScrollingBackToBottomRepinsIncludingFinalPhaseMovement() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(400))
        XCTAssertFalse(follow.isFollowing)
        follow.phaseChanged(.idle, geometry: geometry(590))
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testOnlyExplicitSendsRequestRepinning() throws {
        let model = CoordinatorChatModel()
        model.appSessionRegistered()
        model.loadFixture(items: [])
        model.sendMessage = { _, _, _ in "send" }
        XCTAssertEqual(model.sendScrollVersion, 0)
        XCTAssertFalse(model.send(text: "  "))
        XCTAssertEqual(model.sendScrollVersion, 0)
        XCTAssertTrue(model.send(text: "hello"))
        XCTAssertEqual(model.sendScrollVersion, 1)
        let outgoing = try XCTUnwrap(model.outgoing.first)
        model.apply(.sent(clientMessageId: outgoing.clientMessageId), requestId: "send")
        XCTAssertEqual(model.sendScrollVersion, 1)
        model.sendMessage = { _, _, _ in nil }
        XCTAssertFalse(model.send(text: "cannot deliver"))
        XCTAssertEqual(model.sendScrollVersion, 1)
    }

    func testHostedPanelFollowsSendStreamToolAndTurnEnd() throws {
        try checkHostedPanel(scrollUp: false)
    }

    func testElasticOverscrollPastBottomKeepsFollowing() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(600))
        follow.geometryChanged(geometry(660))
        XCTAssertTrue(geometry(660).isAtBottom)
        XCTAssertTrue(follow.isFollowing)
        // Elastic rebound decreases offsetY while still past the bottom edge.
        follow.geometryChanged(geometry(630))
        XCTAssertTrue(geometry(630).isAtBottom)
        XCTAssertTrue(follow.isFollowing)
        follow.phaseChanged(.decelerating, geometry: geometry(625))
        XCTAssertTrue(follow.isFollowing)
        // Content growth coinciding with the final rebound sample must not leave follow paused.
        follow.phaseChanged(.idle, geometry: geometry(625, height: 1100))
        XCTAssertTrue(follow.isFollowing)
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testInformationalNoticeCanBeSelectedAndCopied() throws {
        let noticeText = "Engine notice: selectable informational message"
        let model = CoordinatorChatModel()
        model.appSessionRegistered()
        model.loadFixture(items: [
            CoordinatorChatItem(
                id: "notice-info",
                seq: 1,
                updatedSeq: 1,
                tsMs: 0,
                kind: .notice(CoordinatorChatNoticeItem(
                    noticeKind: .info,
                    text: noticeText,
                    postTokens: nil,
                    preTokens: nil,
                    trigger: nil
                ))
            ),
        ])
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model).frame(width: 420, height: 320))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 320),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)

        func descendants(_ view: NSView) -> [NSView] {
            [view] + view.subviews.flatMap(descendants)
        }
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        let candidates = descendants(scroll).filter { view in
            !(view is CoordinatorChatComposerNSTextView)
                && view.responds(to: #selector(NSText.selectAll(_:)))
                && view.responds(to: #selector(NSText.copy(_:)))
        }
        let target = try XCTUnwrap(
            candidates.first,
            "Informational notice must render a selectable responder view inside the conversation list"
        )
        XCTAssertTrue(window.makeFirstResponder(target))
        target.perform(#selector(NSText.selectAll(_:)), with: nil)
        let copyItem = NSMenuItem(title: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "")
        if let validator = target as? NSUserInterfaceValidations {
            XCTAssertTrue(validator.validateUserInterfaceItem(copyItem))
        }
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        target.perform(#selector(NSText.copy(_:)), with: nil)
        XCTAssertEqual(pasteboard.string(forType: .string), noticeText)
    }

    func testCatchUpCoalescesAndRechecksUserIntent() {
        let tracker = CoordinatorChatFollowState()
        tracker.geometryChanged(geometry(600))
        var requests: [String] = []
        for label in ["first", "second", "latest"] {
            tracker.scheduleCatchUpIfNeeded { requests.append(label) }
        }
        XCTAssertTrue(requests.isEmpty, "Follow corrections must never scroll synchronously")
        drainFollowActions()
        XCTAssertEqual(requests, ["latest"])

        tracker.scheduleCatchUpIfNeeded { requests.append("cancelled") }
        tracker.phaseChanged(.interacting, geometry: geometry(600))
        tracker.geometryChanged(geometry(400))
        drainFollowActions()
        XCTAssertEqual(requests, ["latest"], "A queued follow must not override a new user scroll")
    }

    func testLaterLayoutGrowthCanFollowAfterReachingBottom() {
        let tracker = CoordinatorChatFollowState()
        var scrolls = 0
        for index in 0..<5 {
            let height = CGFloat(1000 + index * 100)
            tracker.geometryChanged(geometry(height - 600, height: height))
            tracker.scheduleCatchUpIfNeeded { scrolls += 1 }
            drainFollowActions()
            XCTAssertEqual(scrolls, index + 1)
            tracker.geometryChanged(geometry(height - 400, height: height))
        }
    }

    func testNativeLayoutObserverIgnoresOffsetsAndDetaches() {
        let follow = CoordinatorChatFollowState()
        var changes = 0
        follow.layoutChanged = { changes += 1 }
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        let document = NSView(frame: NSRect(x: 0, y: 0, width: 200, height: 300))
        scroll.documentView = document
        observer.attach(scroll)
        XCTAssertEqual(changes, 0)
        drainFollowActions()
        XCTAssertEqual(changes, 1)

        scroll.contentView.scroll(to: NSPoint(x: 0, y: 30))
        observer.attach(scroll)
        drainFollowActions()
        XCTAssertEqual(changes, 1, "Scrolling and unchanged layout must not request another scroll")

        document.setFrameSize(NSSize(width: 200, height: 320))
        document.setFrameSize(NSSize(width: 200, height: 340))
        XCTAssertEqual(changes, 1)
        drainFollowActions()
        XCTAssertEqual(changes, 2, "One layout pass must publish only its final size")

        observer.attach(nil)
        document.setFrameSize(NSSize(width: 200, height: 400))
        drainFollowActions()
        XCTAssertEqual(changes, 2, "Detached views must not request follow corrections")
    }

    private func drainFollowActions() {
        let drained = expectation(description: "Queued follow actions completed")
        DispatchQueue.main.async { drained.fulfill() }
        wait(for: [drained], timeout: 1)
    }

    func testHostedPanelStaysUnpinnedWhenUserScrollsUpDuringReply() throws {
        try checkHostedPanel(scrollUp: true)
    }

    func testReturningToBottomKeepsFollowingComposerResize() throws {
        let fixture = CoordinatorChatFollowFixture()
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: fixture.model)
            .environment(\.coordinatorChatRenderProbe, probe))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        for delta: Int32 in [100_000, -100_000] {
            let phases = probe.nonIdleScrollPhases
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: delta)
            let deadline = Date().addingTimeInterval(2)
            repeat { settle(host) }
            while (probe.nonIdleScrollPhases == phases || probe.scrollPhase != .idle) && Date() < deadline
            XCTAssertGreaterThan(probe.nonIdleScrollPhases, phases)
            XCTAssertEqual(probe.scrollPhase, .idle)
            // Complete the deferred target update and lazy row measurement.
            for _ in 0..<3 { settle(host) }
            if delta > 0 { XCTAssertLessThan(scroll.documentVisibleRect.minY, 20) }
        }
        assertAtBottom(scroll)
        fixture.model.draft = String(repeating: "A longer draft grows the composer.\n", count: 12)
        settle(host)
        assertAtBottom(scroll)
    }

    func testLongTableFollowsViewportResizeAndSettles() throws {
        try checkLongTable(selectBeforeStreaming: true)
    }

    func testLongTableCanBeSelectedAfterStreamingWithoutPriorSelection() throws {
        try checkLongTable(selectBeforeStreaming: false)
    }

    private func checkLongTable(selectBeforeStreaming: Bool) throws {
        let model = CoordinatorChatModel(publishInterval: .zero)
        model.appSessionRegistered()
        model.loadFixture(items: (1...12).map { index in CoordinatorChatItem(
            id: "table-\(index)", seq: UInt64(index), updatedSeq: UInt64(index), tsMs: 0,
            kind: .message(CoordinatorChatMessageItem(
                role: .coordinator, text: BossMarkdownLayoutCapture.markdown + String(repeating: "\n\nEarlier context.", count: index),
                clientMessageId: nil, messageId: nil, sender: nil
            ))
        ) })
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 520, height: 700),
                              styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host, legacyScrollers: true)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        for width: CGFloat in [560, 420, 640, 520] {
            window.setContentSize(NSSize(width: width, height: 700))
            settle(host, legacyScrollers: true)
            assertAtBottom(scroll)
            if selectBeforeStreaming {
                XCTAssertNoThrow(try BossMarkdownLayoutCapture.selectText(in: window), "Visible table at width \(width)")
            }
        }
        var reply = BossMarkdownLayoutCapture.markdown
        for index in 0..<12 {
            let delta = index == 0 ? reply : "\n\nA new streamed paragraph \(index).\n"
            model.draft += "Typing while a long table is visible. "
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "streamed-table", seq: UInt64(index + 100),
                                            offset: index == 0 ? 0 : reply.utf8.count, text: delta)
            )))
            if index > 0 { reply += delta }
            window.setContentSize(NSSize(width: index.isMultiple(of: 2) ? 560 : 520, height: 700))
            settle(host, legacyScrollers: true)
        }
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
            CoordinatorChatItem(id: "streamed-table", seq: 112, updatedSeq: 112, tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator, text: reply, clientMessageId: nil, messageId: nil, sender: nil
                )))
        )))
        settle(host, legacyScrollers: true)
        assertAtBottom(scroll)
        XCTAssertNoThrow(try BossMarkdownLayoutCapture.selectText(in: window), "Visible table after streaming")
        let settledOffset = scroll.documentVisibleRect.origin
        let settledSize = scroll.documentView?.frame.size
        for _ in 0..<3 {
            settle(host, legacyScrollers: true)
            XCTAssertEqual(scroll.documentVisibleRect.origin, settledOffset)
            XCTAssertEqual(scroll.documentView?.frame.size, settledSize)
        }
    }

    private func checkHostedPanel(scrollUp: Bool) throws {
        let fixture = CoordinatorChatFollowFixture()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: fixture.model).frame(width: 420, height: 620))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        assertAtBottom(scroll)
        fixture.send()
        XCTAssertTrue(fixture.model.draft.isEmpty)
        XCTAssertEqual(fixture.model.sendScrollVersion, 1)
        settle(host)
        assertAtBottom(scroll)
        for _ in 0..<4 {
            fixture.stream()
            settle(host)
            assertAtBottom(scroll)
        }
        if scrollUp {
            try CoordinatorChatFollowFixture.scrollUp(in: host)
            settle(host)
            XCTAssertLessThan(scroll.documentVisibleRect.maxY, (scroll.documentView?.frame.height ?? 0) - 100)
        }
        let offset = scroll.documentVisibleRect.minY
        fixture.stream()
        fixture.finish()
        settle(host)
        if scrollUp {
            XCTAssertEqual(scroll.documentVisibleRect.minY, offset, accuracy: 1)
            fixture.model.draft = "Send again to resume following"
            XCTAssertTrue(fixture.model.submitDraft())
            settle(host)
            assertAtBottom(scroll)
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "second-reply", seq: 200, offset: 0,
                                            text: String(repeating: "The next reply keeps following.\n\n", count: 8))
            )))
            settle(host)
        }
        assertAtBottom(scroll)
    }

    private func settle(_ host: NSView, legacyScrollers: Bool = false) {
        host.layoutSubtreeIfNeeded()
        if legacyScrollers { setLegacyScrollers(in: host) }
        RunLoop.current.run(until: Date().addingTimeInterval(0.15))
        host.layoutSubtreeIfNeeded()
    }

    private func setLegacyScrollers(in view: NSView) {
        if let scroll = view as? NSScrollView, scroll.scrollerStyle != .legacy {
            scroll.scrollerStyle = .legacy
        }
        for child in view.subviews { setLegacyScrollers(in: child) }
    }

    private func assertAtBottom(_ scroll: NSScrollView, file: StaticString = #filePath, line: UInt = #line) {
        // Following is queued outside the SwiftUI update. Lazy measurement and
        // composer resizing can schedule another catch-up after the first turn.
        // Observe the destination rather than assuming one fixed delay is enough.
        let deadline = Date().addingTimeInterval(2)
        var stableTurns = 0
        var previousHeight: CGFloat?
        while stableTurns < 3, Date() < deadline {
            scroll.window?.contentView?.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            let height = scroll.documentView?.frame.height ?? 0
            let bottom = scroll.documentVisibleRect.maxY
            if bottom >= height - 20, bottom <= height + 1, previousHeight == height {
                stableTurns += 1
            } else {
                stableTurns = 0
            }
            previousHeight = height
        }
        let height = scroll.documentView?.frame.height ?? 0
        XCTAssertGreaterThan(height, scroll.contentSize.height, file: file, line: line)
        XCTAssertGreaterThanOrEqual(scroll.documentVisibleRect.maxY, height - 20, file: file, line: line)
        XCTAssertLessThanOrEqual(scroll.documentVisibleRect.maxY, height + 1, file: file, line: line)
    }
}
