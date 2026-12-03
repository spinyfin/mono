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

    func testHostedPanelStaysUnpinnedWhenUserScrollsUpDuringReply() throws {
        try checkHostedPanel(scrollUp: true)
    }

    private func checkHostedPanel(scrollUp: Bool) throws {
        let fixture = CoordinatorChatFollowFixture()
        let metrics = CoordinatorChatScrollMetrics()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: fixture.model, scrollMetrics: metrics)
            .frame(width: 420, height: 620))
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
        let commandsBeforeReply = metrics.scrollCommands
        fixture.stream()
        fixture.finish()
        settle(host)
        if scrollUp {
            XCTAssertEqual(metrics.scrollCommands, commandsBeforeReply)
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

    func testLongStaticTranscriptScrollWorkIsBounded() throws {
        try checkStaticScroll(trackpad: false)
    }

    func testLongStaticTranscriptTrackpadMomentumWorkIsBounded() throws {
        try checkStaticScroll(trackpad: true)
    }

    private func checkStaticScroll(trackpad: Bool) throws {
        let fixture = CoordinatorChatFollowFixture(historyCount: 300)
        let metrics = CoordinatorChatScrollMetrics()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: fixture.model, scrollMetrics: metrics)
            .frame(width: 420, height: 620))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        assertAtBottom(scroll)
        metrics.bodyEvaluations = 0
        metrics.geometryCallbacks = 0
        metrics.stateUpdates = 0
        metrics.scrollCommands = 0
        let initialOffset = scroll.documentVisibleRect.minY
        for index in 0..<60 {
            if trackpad {
                // Quartz phase values: began, changed, ended; then momentum
                // begin, continue, end. Deliver directly to the isolated view.
                let phase: Int64 = index == 0 ? 1 : (index < 30 ? 2 : (index == 30 ? 4 : 0))
                let momentum: Int64 = index == 31 ? 1 : (index > 31 ? (index == 59 ? 3 : 2) : 0)
                try CoordinatorChatFollowFixture.scroll(in: host, pixels: 100, phase: phase, momentum: momentum)
            } else {
                try CoordinatorChatFollowFixture.scrollUp(in: host)
            }
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        settle(host)
        print("STATIC SCROLL trackpad=\(trackpad): geometry=\(metrics.geometryCallbacks) state=\(metrics.stateUpdates) body=\(metrics.bodyEvaluations) commands=\(metrics.scrollCommands)")
        XCTAssertLessThan(scroll.documentVisibleRect.minY, initialOffset - 1000)
        XCTAssertGreaterThan(metrics.geometryCallbacks, 30)
        XCTAssertEqual(metrics.scrollCommands, 0)
        XCTAssertLessThanOrEqual(metrics.stateUpdates, trackpad ? 6 : 4)
        XCTAssertLessThanOrEqual(metrics.bodyEvaluations, 4)
    }

    private func settle(_ host: NSView) {
        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.15))
        host.layoutSubtreeIfNeeded()
    }

    private func assertAtBottom(_ scroll: NSScrollView, file: StaticString = #filePath, line: UInt = #line) {
        let height = scroll.documentView?.frame.height ?? 0
        XCTAssertGreaterThan(height, scroll.contentSize.height, file: file, line: line)
        XCTAssertGreaterThanOrEqual(scroll.documentVisibleRect.maxY, height - 20, file: file, line: line)
    }
}
