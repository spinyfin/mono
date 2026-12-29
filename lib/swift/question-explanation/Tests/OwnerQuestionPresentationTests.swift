import BossQuestionExplanation
import XCTest

final class OwnerQuestionPresentationTests: XCTestCase {
    func testPRHeadLinksRejectUnsafePathsAndDropQueryAndFragment() {
        let pr = "https://github.com/spinyfin/mono/pull/5790?tab=files#discussion"
        XCTAssertEqual(
            OwnerQuestionPresentation.fileURL(path: "Sources/App.swift", prURL: pr)?.absoluteString,
            "https://github.com/spinyfin/mono/blob/refs/pull/5790/head/Sources/App.swift"
        )
        for path in ["../secret", "/etc/passwd", "a//b", "a/./b", "a b.swift", "description"] {
            XCTAssertNil(OwnerQuestionPresentation.fileURL(path: path, prURL: pr))
        }
        XCTAssertNil(OwnerQuestionPresentation.fileURL(path: "App.swift", prURL: "http://github.com/a/b/pull/1"))
    }

    func testWaitAndCustomLabelsMapRecommendationToDisplayedOption() {
        let explanation = "Context:\nA person must confirm.\nYes:\nProceed.\nNo:\nWait.\nRecommendation:\nI recommend No because confirmation is needed."
        XCTAssertEqual(OwnerQuestionPresentation.recommendedYesNo(
            explanation: explanation, yes: nil, no: nil, waitsForPerson: true
        ), "No, wait")
        XCTAssertEqual(OwnerQuestionPresentation.yesNoLabels(yes: "Proceed", no: "Hold", waitsForPerson: true).no, "Hold")
        XCTAssertEqual(OwnerQuestionPresentation.yesNoLabels(yes: "", no: "", waitsForPerson: true).no, "No, wait")
    }

    func testStoppedReasonUsesFallbackOnlyForIncompleteUnforwardedQuestions() {
        XCTAssertEqual(OwnerQuestionPresentation.stoppedReason(
            questionID: "oq_incomplete_example", forwardedRewrite: false, runSummary: " \n"
        ), "The worker gave no reason")
        XCTAssertEqual(OwnerQuestionPresentation.stoppedReason(
            questionID: "oq_incomplete_example", forwardedRewrite: false, runSummary: "Needs a credential\n  Preserve these words.\n"
        ), "Needs a credential\n  Preserve these words.\n")
        XCTAssertNil(OwnerQuestionPresentation.stoppedReason(
            questionID: "oq_incomplete_example", forwardedRewrite: true, runSummary: "Old summary"
        ))
        XCTAssertNil(OwnerQuestionPresentation.stoppedReason(
            questionID: "ordinary", forwardedRewrite: false, runSummary: "Summary"
        ))
    }
}
