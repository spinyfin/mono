import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class MergeRepairReviewTests: XCTestCase {
    func testDetailWindowIsIndependentOfTransientBoardPopover() throws {
        let popover = NSPopover()
        popover.behavior = .transient
        popover.contentViewController = NSHostingController(rootView: WorkCardStatusPopoverContent(
            status: BossMergeRepairCapture.status(count: 20)
        ))
        let detail = MergeRepairReviewWindow.makeWindow(review: BossMergeRepairCapture.review(count: 20))
        defer { detail.close() }
        popover.close()
        popover.contentViewController = nil
        XCTAssertNotNil(detail.contentViewController)
        XCTAssertNil(detail.sheetParent)
        XCTAssertNil(detail.parent)
        XCTAssertFalse(detail.isReleasedWhenClosed)
        XCTAssertEqual(detail.title, "Merge review details")
        XCTAssertEqual(detail.tabbingMode, .disallowed)
    }

    func testEnginePayloadCarriesItemsAndKeepsRawTextOutOfPopoverProse() throws {
        let review = try XCTUnwrap(WorkMergePopoverStatus.parse([
            "summary": "Merge: review needed", "detail": "The conflict fix needs review.", "tone": "attention",
            "repair_review": ["summary": "The conflict fix needs review.", "items": [
                ["file": "src/feature.rs", "description": "Allows more requests"],
            ], "detail": "The AFTER patch contains raw model evidence."],
        ])?.repairReview)
        XCTAssertEqual(review.items.first?.file, "src/feature.rs")
        XCTAssertEqual(review.detail, "The AFTER patch contains raw model evidence.")
        for count in [1, 5, 20] {
            let status = BossMergeRepairCapture.status(count: count)
            XCTAssertTrue(status.detail.contains("Review these changes, then request the merge again."))
            XCTAssertNil(status.findingSummary)
            XCTAssertTrue(status.findingDetails.isEmpty)
            XCTAssertEqual(status.repairReview?.visibleItems.count, min(5, count))
            XCTAssertEqual(status.repairReview?.remainingCount, max(0, count - 5))
            XCTAssertEqual(status.linkTitle, "Open pull request")
            XCTAssertNotNil(status.link)
        }
    }

    func testRenderedPopoversStayBoundedForOneFiveTwentyAndOversizedItems() throws {
        var heights: [CGFloat] = []
        for (count, oversized) in [(1, false), (5, false), (20, false), (1, true)] {
            let host = NSHostingView(rootView: WorkCardStatusPopoverContent(
                status: BossMergeRepairCapture.status(count: count, oversized: oversized)
            ))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 340, height: 500),
                                  styleMask: [.borderless], backing: .buffered, defer: false)
            window.contentView = host
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            let size = host.fittingSize
            heights.append(size.height)
            XCTAssertGreaterThan(size.height, 80)
            XCTAssertLessThanOrEqual(size.height, 480, "count=\(count), oversized=\(oversized)")
            XCTAssertLessThanOrEqual(size.width, 360)
            host.frame.size = size
            host.layoutSubtreeIfNeeded()
            let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: bitmap)
        }
        XCTAssertLessThanOrEqual(abs(heights[2] - heights[1]), 40, "twenty items add only the remaining-count row")
        XCTAssertLessThan(heights[3], heights[1], "a huge item cannot become a text wall")
    }
}
