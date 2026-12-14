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
}
