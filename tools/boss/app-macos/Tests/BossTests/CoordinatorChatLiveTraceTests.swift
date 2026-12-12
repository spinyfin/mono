import AppKit
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatLiveTraceTests: XCTestCase {
    func testFailedOrUnrelatedTurnsCannotPassLiveCapture() throws {
        func boundary(seq: UInt64, origin: CoordinatorChatTurnOrigin, error: String? = nil) -> CoordinatorChatItem {
            CoordinatorChatItem(id: "boundary-\(seq)", seq: seq, updatedSeq: seq, tsMs: 0,
                kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                    agentInitiated: false, error: error, origin: origin, stopReason: "end_turn")))
        }
        XCTAssertFalse(try BossCoordinatorChatLiveCapture.completedHumanTurn(
            [boundary(seq: 9, origin: .human), boundary(seq: 11, origin: .engine)], afterSeq: 10))
        XCTAssertThrowsError(try BossCoordinatorChatLiveCapture.completedHumanTurn(
            [boundary(seq: 11, origin: .human, error: "provider rejected prompt")], afterSeq: 10))
        XCTAssertTrue(try BossCoordinatorChatLiveCapture.completedHumanTurn(
            [boundary(seq: 11, origin: .human)], afterSeq: 10))
    }

    func testRefusedSendFailsImmediatelyWithComposerReason() {
        XCTAssertThrowsError(try BossCoordinatorChatLiveCapture.requireSubmitted(
            false, turn: 2, reason: "Disconnected from the engine.")) { error in
            XCTAssertEqual(
                String(describing: error),
                "could not send turn 2: Disconnected from the engine.")
        }
        XCTAssertThrowsError(try BossCoordinatorChatLiveCapture.requireSubmitted(
            false, turn: 1, reason: nil)) { error in
            XCTAssertEqual(
                String(describing: error),
                "could not send turn 1: composer refused the send")
        }
        XCTAssertNoThrow(try BossCoordinatorChatLiveCapture.requireSubmitted(true, turn: 1, reason: nil))
    }

    func testRecordsIntermediateChatGeometryWithoutMovingTheViewport() throws {
        let root = NSView(frame: NSRect(x: 0, y: 0, width: 900, height: 400))
        let sidebar = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 400))
        sidebar.documentView = NSView(frame: NSRect(x: 0, y: 0, width: 200, height: 2_000))
        root.addSubview(sidebar)
        let chat = NSScrollView(frame: NSRect(x: 250, y: 0, width: 420, height: 400))
        let document = NSView(frame: NSRect(x: 0, y: 0, width: 420, height: 900))
        document.postsFrameChangedNotifications = true
        document.addSubview(CoordinatorChatScrollLayoutCapture.Marker(frame: .zero))
        chat.documentView = document
        root.addSubview(chat)
        let window = NSWindow(contentRect: root.frame, styleMask: [], backing: .buffered, defer: false)
        window.contentView = root
        defer { window.contentView = nil }
        let trace = BossCoordinatorChatLiveTrace(model: CoordinatorChatModel(), window: window)
        trace.observe()
        XCTAssertEqual(trace.geometry?.documentHeight, 900, "Must select the transcript marker, not the first scroll view")
        let offset = chat.contentView.bounds.origin

        // These two notifications arrive before a periodic sample. This tests
        // the recorder, not whether a real conversation produces this sequence.
        document.setFrameSize(NSSize(width: 420, height: 700))
        document.setFrameSize(NSSize(width: 420, height: 900))
        XCTAssertEqual(chat.contentView.bounds.origin, offset, "Recording must not perform a catch-up scroll")

        let path = URL(fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory())
            .appendingPathComponent(UUID().uuidString + ".json")
        defer { try? FileManager.default.removeItem(at: path) }
        try trace.write(to: path.path)
        let samples = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: path)) as? [[String: Any]])
        let frameHeights = samples.filter { ($0["event"] as? String) == NSView.frameDidChangeNotification.rawValue }
            .compactMap { ($0["geometry"] as? [String: Any])?["documentHeight"] as? Double }
        XCTAssertEqual(frameHeights, [700, 900], "The trace must retain a shrink/regrow hidden between display ticks")
    }
}
