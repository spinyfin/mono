import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatScrollIntentTests: XCTestCase {
    func testBackgroundAgentUpdatesNeverMoveViewportForOneMinute() throws {
        let fixture = CoordinatorChatFollowFixture()
        let probe = CoordinatorChatRenderProbe()
        let started = UInt64(Date().timeIntervalSince1970 * 1000) - 55_000
        var sequence: UInt64 = 100
        func updateAgent(activity: String?) {
            sequence += 1
            let agent = CoordinatorChatAgentItem(sessionId: "background", name: "Check build and test results",
                status: .running, parentSessionId: nil, endedTsMs: nil, latestActivity: activity,
                launchMode: .background)
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                CoordinatorChatItem(id: "background", seq: 100, updatedSeq: sequence, tsMs: started, kind: .agent(agent)))))
        }
        func appendTool(_ index: Int) {
            sequence += 1
            let tool = CoordinatorChatToolCallItem(toolCallId: "child-\(index)", blockedByAutoMode: false,
                status: .completed, title: "Inspect project files \(index)", toolKind: .read,
                input: nil, nonExecutionKind: nil, output: nil, parentToolCallId: nil, toolName: "Read",
                agentSessionId: "background")
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                CoordinatorChatItem(id: "child-\(index)", seq: sequence, updatedSeq: sequence, tsMs: started, kind: .toolCall(tool)))))
        }
        updateAgent(activity: nil)
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: fixture.model)
            .environment(\.coordinatorChatRenderProbe, probe).frame(width: 280, height: 620))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 280, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host, probe: probe)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        let document = try XCTUnwrap(scroll.documentView)
        let following = try XCTUnwrap(probe.isFollowing)
        let commands = probe.scrollCommands
        let version = fixture.model.scrollVersion
        let offset = scroll.documentVisibleRect.minY
        let height = document.frame.height
        var offsets = [offset]
        var heights = [height]
        let observer = NotificationCenter.default.addObserver(forName: NSView.boundsDidChangeNotification,
            object: scroll.contentView, queue: .main) { _ in
            MainActor.assumeIsolated { offsets.append(scroll.documentVisibleRect.minY) }
        }
        defer { NotificationCenter.default.removeObserver(observer) }
        try capture(host, name: "background-start")
        let start = Date()
        var updates = 0
        repeat {
            let activity = updates.isMultiple(of: 2) ? "Read build output" : "Run the full project checks and inspect all failing command output"
            updateAgent(activity: activity)
            appendTool(updates)
            settle(host, probe: probe)
            heights.append(document.frame.height)
            updates += 1
        } while Date().timeIntervalSince(start) < 61
        XCTAssertTrue(following())
        XCTAssertEqual(fixture.model.scrollVersion, version, "In-place agent updates are not new transcript rows")
        XCTAssertEqual(probe.scrollCommands, commands)
        XCTAssertEqual(offsets.min(), offset)
        XCTAssertEqual(offsets.max(), offset)
        XCTAssertEqual(heights.min(), height)
        XCTAssertEqual(heights.max(), height)
        print("BACKGROUND_STABILITY seconds=\(Date().timeIntervalSince(start)) updates=\(updates) offset=\(offsets.min()!)...\(offsets.max()!) height=\(heights.min()!)...\(heights.max()!) commands=\(probe.scrollCommands - commands)")
        try capture(host, name: "background-updated")

        try CoordinatorChatFollowFixture.scroll(in: host, pixels: 100)
        settle(host, probe: probe)
        XCTAssertFalse(following())
        let reading = scroll.documentVisibleRect.minY
        let readingCommands = probe.scrollCommands
        for index in updates..<(updates + 20) {
            updateAgent(activity: index.isMultiple(of: 2) ? nil : "Inspect another command")
            appendTool(index)
            settle(host, probe: probe)
            XCTAssertEqual(scroll.documentVisibleRect.minY, reading, accuracy: 1)
        }
        XCTAssertFalse(following())
        XCTAssertEqual(probe.scrollCommands, readingCommands)
        try capture(host, name: "background-reading-history")
    }

    private func geometry(_ offset: CGFloat, height: CGFloat = 1000) -> CoordinatorChatScrollGeometry {
        CoordinatorChatScrollGeometry(offsetY: offset,
            contentSize: CGSize(width: 420, height: height),
            containerSize: CGSize(width: 420, height: 400))
    }

    func testSmallUpwardGestureCancelsQueuedCatchUp() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        var scrolls = 0
        follow.scheduleCatchUpIfNeeded { scrolls += 1 }
        follow.phaseChanged(.interacting, geometry: geometry(600))
        follow.nativeLiveScrolled(geometry(590))
        follow.phaseChanged(.idle, geometry: geometry(590))
        drain()
        XCTAssertFalse(follow.isFollowing)
        XCTAssertEqual(scrolls, 0)
    }

    func testLayoutClampDuringGestureDoesNotResumeFollowing() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(400))
        XCTAssertFalse(follow.isFollowing)
        // A newly measured row shrinks the document to the current viewport.
        // This is geometry, not a downward gesture back to the latest reply.
        follow.nativeLiveScrolled(geometry(400, height: 800))
        follow.phaseChanged(.idle, geometry: geometry(400, height: 800))
        follow.geometryChanged(geometry(400))
        XCTAssertFalse(follow.isFollowing)
    }

    func testDownwardGestureResumesButRestingGeometryDoesNot() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(400))
        follow.phaseChanged(.idle, geometry: geometry(400))
        follow.geometryChanged(geometry(600))
        XCTAssertFalse(follow.isFollowing)
        follow.phaseChanged(.interacting, geometry: geometry(600))
        follow.phaseChanged(.idle, geometry: geometry(600))
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testSmallUserScrollSurvivesStatusReplayAndNewReply() throws {
        let fixture = CoordinatorChatFollowFixture()
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: fixture.model)
            .environment(\.coordinatorChatRenderProbe, probe).frame(width: 420, height: 620))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host, probe: probe)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        let following = try XCTUnwrap(probe.isFollowing)
        let bottom = scroll.documentVisibleRect.minY
        try capture(host, name: "following")
        try CoordinatorChatFollowFixture.scroll(in: host, pixels: 1)
        settle(host, probe: probe)
        let reading = scroll.documentVisibleRect.minY
        XCTAssertLessThan(reading, bottom)
        XCTAssertFalse(following())
        let commands = probe.scrollCommands
        let replay = try XCTUnwrap(fixture.model.transcriptItems.first)
        for index in 0..<20 {
            let state = CoordinatorChatConnectionState(authState: .authenticated, cancelRequested: false,
                lastSeq: fixture.model.lastSeq, phase: .idle, supportsAsyncTasks: true,
                supportsBackgroundSubagents: true, agentName: nil, agentVersion: nil, mode: nil,
                model: nil, sessionId: nil,
                usage: CoordinatorChatUsage(size: 100_000, used: UInt64(index * 100)))
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .state(state)))
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(replay)))
            // Reapply the same panel just as a parent invalidation does, without
            // replacing its identity or resetting the scroll state.
            host.rootView = CoordinatorChatPanel(model: fixture.model)
                .environment(\.coordinatorChatRenderProbe, probe).frame(width: 420, height: 620)
            host.layoutSubtreeIfNeeded()
        }
        fixture.stream()
        fixture.finish()
        settle(host, probe: probe)
        XCTAssertFalse(following())
        XCTAssertEqual(probe.scrollCommands, commands)
        XCTAssertEqual(scroll.documentVisibleRect.minY, reading, accuracy: 1)
        print("SCROLL_INTENT bottom=\(bottom) reading=\(reading) after=\(scroll.documentVisibleRect.minY) commands=\(probe.scrollCommands - commands)")
        try capture(host, name: "scroll-up-update-burst")
        try AccessibilityTestHelpers.withAccessibilityTree {
            settle(host, probe: probe)
            let jump = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier("coordinator-chat-jump-to-latest", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(jump))
        }
        settle(host, probe: probe)
        XCTAssertTrue(following())
        XCTAssertGreaterThan(probe.scrollCommands, commands)
        XCTAssertGreaterThanOrEqual(scroll.documentVisibleRect.maxY, (scroll.documentView?.frame.height ?? 0) - 20)
        try capture(host, name: "jump-to-latest")
    }

    private func capture(_ host: NSView, name: String) throws {
        if let directory = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] {
            let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: bitmap)
            let png = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
            try png.write(to: URL(fileURLWithPath: directory + "/\(name).png"))
        }
    }

    private func drain() {
        let done = expectation(description: "queued scroll processed")
        DispatchQueue.main.async { done.fulfill() }
        wait(for: [done], timeout: 1)
    }

    private func settle(_ host: NSView, probe: CoordinatorChatRenderProbe) {
        let deadline = Date().addingTimeInterval(5)
        var previous: NSRect?
        var stable = 0
        repeat {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
            let scroll = CoordinatorChatFollowFixture.findScroll(in: host)
            let geometry = NSRect(origin: scroll?.documentVisibleRect.origin ?? .zero,
                                  size: scroll?.documentView?.frame.size ?? .zero)
            stable = geometry == previous && probe.scrollPhase == .idle ? stable + 1 : 0
            previous = geometry
        } while stable < 10 && Date() < deadline
        XCTAssertEqual(stable, 10, "Scroll phase and lazy layout did not settle")
    }
}
