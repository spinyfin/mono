import XCTest
@testable import BossScreenshotOrdering

final class ScreenshotOrderingTests: XCTestCase {
    private struct Item: Equatable {
        let id: String
        let caption: String
    }

    private func arranged(_ items: [Item]) -> [String] {
        ScreenshotOrdering.arrange(items) { $0.caption }.map(\.id)
    }

    func testInterleavedComparisonsBecomeAdjacentBeforeThenAfterAcrossRevisions() {
        let input = [
            Item(id: "wide-after", caption: "Wide table, AFTER the fix"),
            Item(id: "narrow-after", caption: "Narrow table: after"),
            Item(id: "other", caption: "Unrelated evidence"),
            Item(id: "wide-before", caption: "wide table — before the fix"),
            Item(id: "narrow-before", caption: "Narrow table: before"),
        ]
        XCTAssertEqual(
            arranged(input),
            ["wide-before", "wide-after", "narrow-before", "narrow-after", "other"]
        )
    }

    func testUnpairedAmbiguousAndEmptyCaptionsKeepTheirOrderAndEveryRow() {
        let input = [
            Item(id: "one", caption: "Before wide"),
            Item(id: "two", caption: "After narrow"),
            Item(id: "three", caption: "Before and after"),
            Item(id: "four", caption: ""),
            Item(id: "five", caption: "Afterward"),
            Item(id: "six", caption: "Before before"),
        ]
        XCTAssertEqual(arranged(input), input.map(\.id))
        XCTAssertEqual(arranged([]), [])
        XCTAssertEqual(arranged([input[0]]), [input[0].id])
    }

    func testBarePhaseCaptionsAndRepeatedEvidenceAreNotDropped() {
        let input = [
            Item(id: "a", caption: "After"),
            Item(id: "b", caption: "BEFORE"),
            Item(id: "c", caption: "After"),
            Item(id: "d", caption: "Before"),
            Item(id: "e", caption: "After"),
        ]
        XCTAssertEqual(arranged(input), ["b", "a", "d", "c", "e"])
    }
}