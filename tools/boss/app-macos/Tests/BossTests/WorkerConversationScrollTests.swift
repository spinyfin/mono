import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class WorkerConversationScrollTests: XCTestCase {
    func testPinnedFollowAndUnpinnedReadingDuringWorkerUpdates() throws {
        let store = WorkerConversationStore()
        store.transport = WorkerConversationTransport(requestPage: { _, _ in "page" })
        let model = store.model(runId: "scroll-test")
        model.load()
        model.receivePage(WorkerConversationSnapshot(items: (1...80).map(item), runStatus: "running"), requestId: "page")
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: WorkerConversationPane(store: store, runId: "scroll-test", live: nil)
            .environment(\.coordinatorChatRenderProbe, probe))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 520, height: 640),
            styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        pump(host)
        let scroll = try XCTUnwrap(scrolls(host).max { overflow($0) < overflow($1) })
        XCTAssertGreaterThan(overflow(scroll), 500)
        XCTAssertEqual(scroll.contentView.bounds.minY, overflow(scroll), accuracy: 4)

        var samples = 0
        probe.willDraw = {
            samples += 1
            XCTAssertEqual(scroll.contentView.bounds.minY, self.overflow(scroll), accuracy: 4,
                "Pinned worker transcript must follow on every presented frame")
        }
        for index in 81...85 {
            model.receiveUpdate(WorkerConversationSnapshot(items: [item(index)]))
            pump(host, didDraw: probe.willDraw)
        }
        XCTAssertGreaterThan(samples, 0)
        probe.willDraw = nil

        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: scroll)
        scroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, overflow(scroll) - 300)))
        scroll.reflectScrolledClipView(scroll.contentView)
        NotificationCenter.default.post(name: NSScrollView.didLiveScrollNotification, object: scroll)
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: scroll)
        pump(host)
        XCTAssertEqual(probe.isFollowing?(), false)
        let document = try XCTUnwrap(scroll.documentView)
        let anchor = try XCTUnwrap(probe.nativeRows.frames(in: document)
            .filter { $0.value.intersects(scroll.documentVisibleRect) }
            .min { $0.value.minY < $1.value.minY })
        let expected = anchor.value.minY - scroll.contentView.bounds.minY
        samples = 0
        probe.willDraw = {
            samples += 1
            guard let frame = probe.nativeRowFrame(anchor.key, in: document) else {
                return XCTFail("Worker reading anchor disappeared")
            }
            XCTAssertEqual(frame.minY - scroll.contentView.bounds.minY, expected, accuracy: 4,
                "Worker updates must preserve the visible reading row")
        }
        for index in 86...90 {
            model.receiveUpdate(WorkerConversationSnapshot(items: [item(index)]))
            pump(host, didDraw: probe.willDraw)
        }
        XCTAssertGreaterThan(samples, 0)
        XCTAssertEqual(probe.isFollowing?(), false)
        probe.willDraw = nil
    }

    func testFoldedPageCanLoadEarlierMessagesWithoutScrolling() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            var requestedBefore: [UInt64?] = []
            let store = WorkerConversationStore()
            store.transport = WorkerConversationTransport(requestPage: { _, before in
                requestedBefore.append(before)
                return before == nil ? "page" : "older"
            })
            let model = store.model(runId: "folded-history")
            let calls = (2...201).map { index in
                CoordinatorChatItem(id: "call-\(index)", seq: UInt64(index), updatedSeq: UInt64(index), tsMs: 0,
                    kind: .toolCall(CoordinatorChatToolCallItem(
                        toolCallId: "call-\(index)", blockedByAutoMode: false, status: .completed,
                        title: "pwd", toolKind: .execute, input: nil, nonExecutionKind: nil,
                        output: nil, parentToolCallId: nil, toolName: "Bash")))
            }
            let host = NSHostingView(rootView: WorkerConversationPane(store: store, runId: "folded-history", live: nil))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 520, height: 640),
                                  styleMask: [.titled], backing: .buffered, defer: false)
            window.contentView = host
            defer { window.contentView = nil }
            pump(host)
            model.receivePage(WorkerConversationSnapshot(items: calls, hasOlder: true, runStatus: "running"),
                              requestId: "page")
            XCTAssertEqual(model.rows.count, 1)
            pump(host)
            let scroll = try XCTUnwrap(scrolls(host).max { overflow($0) < overflow($1) })
            XCTAssertEqual(overflow(scroll), 0, accuracy: 1)
            let button = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier(
                "worker-conversation-load-earlier", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(button))
            pump(host)
            XCTAssertEqual(requestedBefore.last!, 2)
            model.receivePage(WorkerConversationSnapshot(items: [item(1)], hasOlder: false, runStatus: "running"),
                              requestId: "older")
            pump(host)
            XCTAssertEqual(model.rows.first?.id, "reply-1")
            XCTAssertNil(AccessibilityTestHelpers.findIdentifier("worker-conversation-load-earlier", in: host))
        }
    }

    private func item(_ index: Int) -> CoordinatorChatItem {
        CoordinatorChatItem(id: "reply-\(index)", seq: UInt64(index), updatedSeq: UInt64(index), tsMs: 0,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator,
                text: "Reply \(index): " + String(repeating: "Worker progress with readable wrapped text. ", count: 6),
                clientMessageId: nil, messageId: nil, sender: nil)))
    }

    private func scrolls(_ view: NSView) -> [NSScrollView] {
        ((view as? NSScrollView).map { [$0] } ?? []) + view.subviews.flatMap(scrolls)
    }

    private func overflow(_ scroll: NSScrollView) -> CGFloat {
        max(0, (scroll.documentView?.frame.height ?? 0) + scroll.contentInsets.bottom - scroll.contentView.bounds.height)
    }

    private func pump(_ host: NSView, didDraw: (() -> Void)? = nil) {
        for _ in 0..<12 {
            RunLoop.main.run(until: Date().addingTimeInterval(0.01))
            host.layoutSubtreeIfNeeded()
            host.displayIfNeeded()
            if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
                host.cacheDisplay(in: host.bounds, to: bitmap)
                didDraw?()
            }
        }
    }
}
