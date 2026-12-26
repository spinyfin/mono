import AppKit
import SwiftUI
import XCTest

@testable import BossFlowLayout

@MainActor
final class FlowLayoutTests: XCTestCase {
    private func size(of layout: FlowLayout, widths: [CGFloat], proposal: CGFloat) -> CGSize {
        let host = NSHostingController(
            rootView: layout {
                ForEach(0..<widths.count, id: \.self) { index in
                    Color.clear.frame(width: widths[index], height: 10)
                }
            }
        )
        return host.sizeThatFits(in: CGSize(width: proposal, height: 1000))
    }

    func testChipsWrapOntoNewLineWhenRowIsFull() {
        let layout = FlowLayout(horizontalSpacing: 6, verticalSpacing: 4)
        let single = size(of: layout, widths: [40, 40], proposal: 200)
        let wrapped = size(of: layout, widths: [40, 40], proposal: 60)
        XCTAssertEqual(single.height, 10)
        XCTAssertEqual(wrapped.height, 24)
    }

    func testZeroProposalDoesNotProduceNegativeWidth() {
        let layout = FlowLayout()
        let result = size(of: layout, widths: [40], proposal: 0)
        XCTAssertGreaterThanOrEqual(result.width, 0)
    }
}
