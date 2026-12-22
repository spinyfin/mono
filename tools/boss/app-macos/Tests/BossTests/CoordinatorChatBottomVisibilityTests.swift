import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatBottomVisibilityTests: XCTestCase {
    func testNativeLayoutSettlingReconcilesWithoutChangingFollowIntent() {
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 420, height: 400))
        let document = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 420, height: 200))
        scroll.documentView = document
        let capture = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        capture.attach(scroll)
        defer { capture.attach(nil) }
        settle(scroll)
        XCTAssertTrue(follow.isBottomVisible, "A short transcript fits without scrolling")

        document.setFrameSize(CGSize(width: 420, height: 700))
        settle(scroll)
        XCTAssertFalse(follow.isBottomVisible, "New content below an unpinned reader needs the button")
        XCTAssertFalse(follow.shouldFollowLayout)

        // A final markdown row can shrink and regrow within one layout turn.
        // Read the latest native geometry, not the intermediate notification.
        document.setFrameSize(CGSize(width: 420, height: 200))
        document.setFrameSize(CGSize(width: 420, height: 700))
        settle(scroll)
        XCTAssertFalse(follow.isBottomVisible)
        XCTAssertFalse(follow.isFollowing)

        document.setFrameSize(CGSize(width: 420, height: 200))
        settle(scroll)
        XCTAssertTrue(follow.isBottomVisible, "Settling can reveal the bottom without a scroll gesture")
        XCTAssertFalse(follow.isFollowing)
    }

    func testRuntimeFlagRestoresLegacyButtonInOpenPanel() throws {
        let app = ComponentCaptureContext.makeDisconnectedModel()
        XCTAssertTrue(app.coordinatorChat.reconcilesBottomVisibility)
        let flag = FeatureFlag(name: CoordinatorChatFollowState.bottomVisibilityFlag,
            description: "Bottom visibility", category: "app", defaultEnabled: true,
            enabled: false, capabilityPresent: nil)
        app.applyEventForTest(.featureFlagsList(flags: [flag], experiments: []))
        XCTAssertFalse(app.coordinatorChat.reconcilesBottomVisibility)
        app.applyEventForTest(.featureFlagSet(name: flag.name, enabled: true))
        XCTAssertTrue(app.coordinatorChat.reconcilesBottomVisibility)

        try withPanel { fixture, host, _, scroll, probe in
            try CoordinatorChatFollowFixture.scroll(in: host, pixels: 8)
            settle(host)
            assertJump(false, in: host)
            let offset = scroll.documentVisibleRect.minY
            let commands = probe.scrollCommands
            fixture.model.reconcilesBottomVisibility = false
            settle(host)
            assertJump(true, in: host)
            fixture.model.reconcilesBottomVisibility = true
            settle(host)
            assertJump(false, in: host)
            XCTAssertFalse(probe.isFollowing?() ?? true)
            XCTAssertEqual(scroll.documentVisibleRect.minY, offset)
            XCTAssertEqual(probe.scrollCommands, commands)
        }
    }

    func testVisibleLatestHidesButtonWithoutResumingFollow() throws {
        try withPanel { fixture, host, _, scroll, probe in
            fixture.stream()
            fixture.finish()
            settle(host)
            try CoordinatorChatFollowFixture.scroll(in: host, pixels: 8)
            settle(host)
            XCTAssertFalse(probe.isFollowing?() ?? true)
            XCTAssertLessThanOrEqual(bottomGap(scroll), 20)
            assertJump(false, in: host)

            let offset = scroll.documentVisibleRect.minY
            let commands = probe.scrollCommands
            startNewReply(fixture.model)
            settle(host)
            XCTAssertGreaterThan(bottomGap(scroll), 20)
            assertJump(true, in: host)
            XCTAssertEqual(scroll.documentVisibleRect.minY, offset, accuracy: 1)
            XCTAssertEqual(probe.scrollCommands, commands)
        }
    }

    func testHistoryKeepsPositionDuringStreamingAndFinalReplyThenJumpFollows() throws {
        try withPanel { fixture, host, _, scroll, probe in
            try CoordinatorChatFollowFixture.scrollUp(in: host)
            settle(host)
            XCTAssertFalse(probe.isFollowing?() ?? true)
            assertJump(true, in: host)
            let offset = scroll.documentVisibleRect.minY
            let commands = probe.scrollCommands
            fixture.stream()
            settle(host)
            assertJump(true, in: host)
            fixture.finish()
            settle(host)
            assertJump(true, in: host)
            XCTAssertEqual(scroll.documentVisibleRect.minY, offset, accuracy: 1)
            XCTAssertEqual(probe.scrollCommands, commands)

            try AccessibilityTestHelpers.withAccessibilityTree {
                let button = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier(
                    "coordinator-chat-jump-to-latest", in: host))
                XCTAssertTrue(AccessibilityTestHelpers.performPress(button))
            }
            settle(host)
            XCTAssertLessThanOrEqual(bottomGap(scroll), 2)
            assertJump(false, in: host)
            XCTAssertTrue(probe.isFollowing?() ?? false)
            startNewReply(fixture.model)
            settle(host)
            XCTAssertLessThanOrEqual(bottomGap(scroll), 2)
            assertJump(false, in: host)
        }
    }

    func testManualReturnAndFinalStreamSettlingHideButton() throws {
        try withPanel { fixture, host, _, scroll, probe in
            try CoordinatorChatFollowFixture.scrollUp(in: host)
            settle(host)
            fixture.stream()
            settle(host)
            assertJump(true, in: host)
            try CoordinatorChatFollowFixture.scroll(in: host, pixels: -100_000)
            settle(host)
            XCTAssertTrue(probe.isFollowing?() ?? false)
            assertJump(false, in: host)
            fixture.stream()
            fixture.finish()
            settle(host)
            XCTAssertLessThanOrEqual(bottomGap(scroll), 2)
            assertJump(false, in: host)
        }
    }

    func testViewportResizeReconcilesBothDirectionsWithoutScrolling() throws {
        try withPanel { _, host, window, scroll, probe in
            try CoordinatorChatFollowFixture.scrollUp(in: host)
            settle(host)
            assertJump(true, in: host)
            let commands = probe.scrollCommands
            let originalSize = window.contentLayoutRect.size
            window.setContentSize(CGSize(width: originalSize.width, height: originalSize.height + bottomGap(scroll) + 40))
            settle(host)
            XCTAssertLessThanOrEqual(bottomGap(scroll), 2)
            assertJump(false, in: host)
            XCTAssertFalse(probe.isFollowing?() ?? true)
            window.setContentSize(originalSize)
            settle(host)
            XCTAssertGreaterThan(bottomGap(scroll), 20)
            assertJump(true, in: host)
            XCTAssertFalse(probe.isFollowing?() ?? true)
            XCTAssertEqual(probe.scrollCommands, commands)
        }
    }

    private func withPanel(
        _ body: (CoordinatorChatFollowFixture, NSView, NSWindow, NSScrollView, CoordinatorChatRenderProbe) throws -> Void
    ) throws {
        let fixture = CoordinatorChatFollowFixture(historyCount: 12)
        fixture.model.draft = ""
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: fixture.model)
            .environment(\.coordinatorChatRenderProbe, probe))
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 520, height: 680),
                              styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        try body(fixture, host, window, scroll, probe)
    }

    private func settle(_ host: NSView) {
        CoordinatorChatBottomVisibilityComponentScene.settle(host)
    }

    private func startNewReply(_ model: CoordinatorChatModel) {
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
            CoordinatorChatMessageDelta(itemId: "next-reply", seq: 500, offset: 0,
                text: String(repeating: "New content arriving below the reading position.\n\n", count: 6))
        )))
        XCTAssertNotNil(model.streamingDisplay)
    }

    private func bottomGap(_ scroll: NSScrollView) -> CGFloat {
        (scroll.documentView?.frame.height ?? 0) + scroll.contentInsets.bottom - scroll.documentVisibleRect.maxY
    }

    private func assertJump(_ visible: Bool, in host: NSView, file: StaticString = #filePath, line: UInt = #line) {
        AccessibilityTestHelpers.withAccessibilityTree {
            XCTAssertEqual(AccessibilityTestHelpers.findIdentifier("coordinator-chat-jump-to-latest", in: host) != nil,
                           visible, file: file, line: line)
        }
    }

    private final class FlippedDocument: NSView {
        override var isFlipped: Bool { true }
    }
}
