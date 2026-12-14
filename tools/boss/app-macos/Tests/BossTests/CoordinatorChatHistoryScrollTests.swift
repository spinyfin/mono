import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatHistoryScrollTests: XCTestCase {
    func testBackgroundProgressHasZeroMovementForOneMinuteAtBottomAndInHistory() async throws {
        let oldScrollerPreference = UserDefaults.standard.object(forKey: "AppleShowScrollBars")
        UserDefaults.standard.set("Always", forKey: "AppleShowScrollBars")
        defer { UserDefaults.standard.set(oldScrollerPreference, forKey: "AppleShowScrollBars") }
        let model = CoordinatorChatPerformanceFixture.model(historyItems: 500)
        let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: model))
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()
        try await Task.sleep(for: .seconds(1))
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        scroll.scrollerStyle = .legacy
        host.layoutSubtreeIfNeeded()
        try await Task.sleep(for: .seconds(1))
        XCTAssertLessThan(scroll.contentView.bounds.width, scroll.bounds.width)
        let recorder = BossCoordinatorChatLiveTrace(model: model, window: window)
        recorder.observe()
        let output = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] ?? NSTemporaryDirectory()
        let path = URL(fileURLWithPath: output).appendingPathComponent("background-stability.png").path
        try await BossCoordinatorChatBackgroundStabilityCapture.run(
            model: model, scroll: scroll, recorder: recorder, path: path) { destination in
                let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
                host.cacheDisplay(in: host.bounds, to: bitmap)
                let data = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
                try data.write(to: URL(fileURLWithPath: destination))
            }
        let results = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf:
            URL(fileURLWithPath: path + ".json"))) as? [[String: Any]])
        XCTAssertFalse(results.isEmpty)
        for result in results {
            let offset = try XCTUnwrap(result["offset"] as? Double)
            XCTAssertEqual(result["minimum"] as? Double, offset)
            XCTAssertEqual(result["maximum"] as? Double, offset)
            XCTAssertGreaterThanOrEqual(try XCTUnwrap(result["seconds"] as? Double), 60)
            XCTAssertGreaterThan(try XCTUnwrap(result["updates"] as? Int), 0)
            let gap = try XCTUnwrap(result["bottomGap"] as? Double)
            if result["state"] as? String == "bottom" { XCTAssertLessThanOrEqual(gap, 20) }
            else { XCTAssertGreaterThan(gap, 100) }
        }
    }

    func testTraditionalScrollbarDoesNotMakeNativeMovementLookLikeResize() {
        let follow = CoordinatorChatFollowState()
        func sample(_ offset: CGFloat, viewportWidth: CGFloat, documentWidth: CGFloat = 403) -> CoordinatorChatScrollGeometry {
            CoordinatorChatScrollGeometry(offsetY: offset,
                contentSize: CGSize(width: documentWidth, height: 1000),
                containerSize: CGSize(width: viewportWidth, height: 400))
        }
        follow.geometryChanged(sample(600, viewportWidth: 403))
        follow.phaseChanged(.interacting, geometry: sample(600, viewportWidth: 420))
        follow.nativeLiveScrolled(sample(500, viewportWidth: 403))
        follow.phaseChanged(.idle, geometry: sample(500, viewportWidth: 420))
        XCTAssertFalse(follow.shouldFollowLayout)
        // A real text reflow still changes the measured document width.
        XCTAssertFalse(sample(500, viewportWidth: 420).hasSameViewport(
            as: sample(500, viewportWidth: 450, documentWidth: 433)))
    }

    func testNestedChatHostKeepsReadingPositionDuringConcurrentUpdates() throws {
        let oldScrollerPreference = UserDefaults.standard.object(forKey: "AppleShowScrollBars")
        UserDefaults.standard.set("Always", forKey: "AppleShowScrollBars")
        defer { UserDefaults.standard.set(oldScrollerPreference, forKey: "AppleShowScrollBars") }
        let fixture = CoordinatorChatFollowFixture(historyCount: 500)
        let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: fixture.model))
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        scroll.scrollerStyle = .legacy
        settle(host)
        XCTAssertEqual(scroll.scrollerStyle, .legacy)
        XCTAssertLessThan(scroll.contentView.bounds.width, scroll.bounds.width)
        let initial = scroll.documentVisibleRect.minY
        XCTAssertGreaterThan(initial, 1000)
        for _ in 0..<10 {
            // A topic publish and wheel event can share one event-loop cycle.
            // Do not force a layout pass between them: the live app does not.
            fixture.stream()
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 100)
            settle(host)
        }
        let reading = scroll.documentVisibleRect.minY
        XCTAssertLessThan(reading, initial - 500)
        var offsets = [reading]
        let observer = NotificationCenter.default.addObserver(forName: NSView.boundsDidChangeNotification,
            object: scroll.contentView, queue: .main) { _ in
            MainActor.assumeIsolated { offsets.append(scroll.documentVisibleRect.minY) }
        }
        defer { NotificationCenter.default.removeObserver(observer) }
        for index in 0..<20 {
            let agent = CoordinatorChatAgentItem(sessionId: "background", name: "Check project results",
                status: .running, parentSessionId: nil, endedTsMs: nil,
                latestActivity: "Read command \(index)", launchMode: .background)
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                CoordinatorChatItem(id: "background", seq: 5_000, updatedSeq: UInt64(5_000 + index),
                    tsMs: 0, kind: .agent(agent)))))
            fixture.stream()
            settle(host)
        }
        fixture.finish()
        fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
            CoordinatorChatItem(id: "new-tail", seq: 6_000, updatedSeq: 6_000, tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: "New reply at the transcript tail.",
                    clientMessageId: nil, messageId: nil, sender: nil))))))
        settle(host)
        fixture.model.apply(.fetch(CoordinatorChatFetchOutcome(
            generation: "fixture-gen-1", items: fixture.model.items, lastSeq: fixture.model.lastSeq,
            state: fixture.model.connectionState, inProgress: nil)), requestId: nil)
        fixture.model.draft = "Keep reading history.\nA second composer line.\nA third line."
        settle(host)
        XCTAssertTrue(fixture.model.submitDraft())
        settle(host)
        XCTAssertEqual(offsets.min(), reading)
        XCTAssertEqual(offsets.max(), reading)
        try AccessibilityTestHelpers.withAccessibilityTree {
            let jump = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier("coordinator-chat-jump-to-latest", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(jump))
        }
        settle(host)
        XCTAssertGreaterThanOrEqual(scroll.documentVisibleRect.maxY, (scroll.documentView?.frame.height ?? 0) - 20)
    }

    private func settle(_ host: NSView) {
        for _ in 0..<10 {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
        }
    }

    func testAtBottomStabilityAcrossStateComposerReloadAndGestureReturn() throws {
        let oldScrollerPreference = UserDefaults.standard.object(forKey: "AppleShowScrollBars")
        UserDefaults.standard.set("Always", forKey: "AppleShowScrollBars")
        defer { UserDefaults.standard.set(oldScrollerPreference, forKey: "AppleShowScrollBars") }
        let fixture = CoordinatorChatFollowFixture(historyCount: 100)
        fixture.model.draft = ""
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: fixture.model)
            .environment(\.coordinatorChatRenderProbe, probe))
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        scroll.scrollerStyle = .legacy
        settle(host)

        let workingState = CoordinatorChatConnectionState(
            authState: .authenticated, cancelRequested: false, lastSeq: fixture.model.lastSeq,
            phase: .working, supportsAsyncTasks: true, supportsBackgroundSubagents: true,
            agentName: nil, agentVersion: nil, mode: nil, model: nil, sessionId: nil,
            usage: CoordinatorChatUsage(size: 200_000, used: 50_000, limitKind: .autoCompact)
        )
        let idleState = CoordinatorChatConnectionState(
            authState: .authenticated, cancelRequested: false, lastSeq: fixture.model.lastSeq,
            phase: .idle, supportsAsyncTasks: true, supportsBackgroundSubagents: true,
            agentName: nil, agentVersion: nil, mode: nil, model: nil, sessionId: nil,
            usage: CoordinatorChatUsage(size: 200_000, used: 52_000, limitKind: .autoCompact)
        )
        var retryState = workingState
        retryState.apiRetry = CoordinatorChatApiRetry(attempt: 1, maxRetries: 5, retryDelayMs: 1000, message: "Overloaded")

        func assertNoMovementDuringNonAppendUpdates(label: String) {
            let startOffset = scroll.contentView.bounds.minY
            let startCommands = probe.scrollCommands
            var observedOffsets = [startOffset]
            let observer = NotificationCenter.default.addObserver(
                forName: NSView.boundsDidChangeNotification,
                object: scroll.contentView,
                queue: .main
            ) { _ in
                MainActor.assumeIsolated { observedOffsets.append(scroll.contentView.bounds.minY) }
            }
            defer { NotificationCenter.default.removeObserver(observer) }

            // .state transitions: working (Stop button) <-> idle, usage, API retry show/clear
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .state(workingState)))
            settle(host)
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .state(idleState)))
            settle(host)
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .state(retryState)))
            settle(host)
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .state(idleState)))
            settle(host)

            // Composer growth and clear while following at bottom
            fixture.model.draft = "Line 1\nLine 2\nLine 3\nLine 4"
            settle(host)
            fixture.model.draft = ""
            settle(host)

            // Snapshot reload with no new tail
            fixture.model.apply(.fetch(CoordinatorChatFetchOutcome(
                generation: "fixture-gen-1", items: fixture.model.items, lastSeq: fixture.model.lastSeq,
                state: idleState, inProgress: nil)), requestId: nil)
            settle(host)

            XCTAssertEqual(probe.isFollowing?(), true, "\(label): must remain following")
            XCTAssertEqual(probe.scrollCommands, startCommands, "\(label): non-append updates must not issue scroll commands")
            XCTAssertEqual(observedOffsets.min(), startOffset, "\(label): offset moved down/up (\(observedOffsets))")
            XCTAssertEqual(observedOffsets.max(), startOffset, "\(label): offset moved down/up (\(observedOffsets))")
        }

        // 1. Initial at-bottom stability
        let initialGap = max(0, (scroll.documentView?.frame.height ?? 0) - scroll.contentView.bounds.height)
            - scroll.contentView.bounds.minY
        XCTAssertLessThanOrEqual(initialGap, 1, "Bottom marker must land at the scroll edge, not 12pt short")
        assertNoMovementDuringNonAppendUpdates(label: "initial-bottom")

        // 2. Scroll up into history, then gesture all the way back to the bottom
        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 300)
        settle(host)
        XCTAssertEqual(probe.isFollowing?(), false)
        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: -10_000)
        settle(host)
        XCTAssertEqual(probe.isFollowing?(), true)
        let returnedGap = max(0, (scroll.documentView?.frame.height ?? 0) - scroll.contentView.bounds.height)
            - scroll.contentView.bounds.minY
        XCTAssertLessThanOrEqual(returnedGap, 1)

        // 3. Post-gesture-return at-bottom stability
        assertNoMovementDuringNonAppendUpdates(label: "post-gesture-bottom")

        // 4. Subsequent streaming and turn finish still follow to the bottom edge (no 12pt jump)
        fixture.stream()
        settle(host)
        fixture.finish()
        settle(host)
        let finalGap = max(0, (scroll.documentView?.frame.height ?? 0) - scroll.contentView.bounds.height)
            - scroll.contentView.bounds.minY
        XCTAssertEqual(probe.isFollowing?(), true)
        XCTAssertLessThanOrEqual(finalGap, 1)
    }
}
