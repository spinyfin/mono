import XCTest

@testable import BossIOS

final class ReviewGuideStatusTests: XCTestCase {
    func testAbbreviatesOnlyRevisionUpdateCommit() {
        let sha = "1dbb486ba5b91ab70d3712f7061154341073018e"
        XCTAssertEqual(
            WorkPresentation.reviewGuideStatus("Updated for a revision at \(sha)"),
            "Updated for a revision at 1dbb486b")
        for status in [
            "No open findings", "Updating after a revision...",
            "Updated for a revision at 1dbb486b", "Other status at \(sha)",
            "Updated for a revision at not-a-commit",
        ] {
            XCTAssertEqual(WorkPresentation.reviewGuideStatus(status), status)
        }
    }
}
