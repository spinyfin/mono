import AppKit
import XCTest
@testable import Boss

/// When a turn ends, the streamed reply row is replaced by the finished
/// message. Textual lays a new row out without its text first, so the
/// document briefly shrinks to the reply's header and then grows back to the
/// same height. The clip view is clamped to the shorter document during that
/// pass. A pinned transcript must still end the turn at the bottom, showing
/// the end of the reply; an unpinned one must stay where the reader left it.
@MainActor
final class CoordinatorChatTurnEndFollowTests: XCTestCase {
    func testPinnedTranscriptEndsTurnAtBottomAfterReplyRemeasures() {
        let harness = Harness()
        harness.settle()
        XCTAssertEqual(harness.visibleMaxY, Harness.fullHeight, accuracy: 1)

        harness.remeasureFinishedReply()
        harness.settle()

        XCTAssertEqual(harness.document.frame.height, Harness.fullHeight)
        XCTAssertEqual(harness.visibleMaxY, Harness.fullHeight, accuracy: 1,
                       "The end of the finished reply must be in view")
        XCTAssertTrue(harness.follow.isFollowing)
    }

    func testUnpinnedTranscriptIsNotMovedWhenReplyRemeasures() {
        let harness = Harness()
        harness.settle()
        harness.follow.pauseFollowing()
        let scrollsBefore = harness.scrolls

        harness.remeasureFinishedReply()
        harness.settle()

        XCTAssertEqual(harness.scrolls, scrollsBefore)
        XCTAssertEqual(harness.visibleMaxY, Harness.shrunkHeight, accuracy: 1)
        XCTAssertFalse(harness.follow.isFollowing)
    }

    /// A real scroll view and layout observer wired to the follow state the
    /// way the panel wires them: a layout change requests a catch-up, and the
    /// catch-up scrolls the clip view to the end of the document.
    @MainActor
    private final class Harness {
        static let fullHeight: CGFloat = 1_800
        static let shrunkHeight: CGFloat = 1_350
        static let viewport = NSSize(width: 420, height: 540)

        let follow = CoordinatorChatFollowState()
        let scroll = NSScrollView(frame: NSRect(origin: .zero, size: viewport))
        let document = FlippedView(frame: NSRect(x: 0, y: 0, width: viewport.width, height: fullHeight))
        let observer: CoordinatorChatScrollLayoutCapture.Coordinator
        private(set) var scrolls = 0

        init() {
            observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
            scroll.documentView = document
            follow.layoutChanged = { [unowned self] in
                follow.scheduleCatchUpIfNeeded { [unowned self] in
                    scrolls += 1
                    scrollClip(to: document.frame.height - Self.viewport.height)
                }
            }
            scrollClip(to: Self.fullHeight - Self.viewport.height)
            observer.attach(scroll)
        }

        var visibleMaxY: CGFloat { scroll.contentView.bounds.maxY }

        /// The finished reply first measures as its header alone and then
        /// fills in its text, all before the observer's queued pass runs.
        func remeasureFinishedReply() {
            document.setFrameSize(NSSize(width: Self.viewport.width, height: Self.shrunkHeight))
            scrollClip(to: Self.shrunkHeight - Self.viewport.height)
            document.setFrameSize(NSSize(width: Self.viewport.width, height: Self.fullHeight))
        }

        func settle() {
            for _ in 0..<5 {
                RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            }
        }

        private func scrollClip(to offset: CGFloat) {
            scroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, offset)))
            scroll.reflectScrolledClipView(scroll.contentView)
        }
    }

    private final class FlippedView: NSView {
        override var isFlipped: Bool { true }
    }
}
