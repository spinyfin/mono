import BossQuestionExplanation
import XCTest

final class QuestionLineBreaksTests: XCTestCase {
    private func rendered(_ markdown: String) throws -> String {
        String(QuestionLineBreaks.preserving(try AttributedString(markdown: markdown)).characters)
    }

    func testLabelledLinesStaySeparateThroughTheSharedParser() throws {
        let explanation = """
        Context:
        Why it stopped: the **first** reason.
        What it tried: `a second` one.
        What is left: a third.
        Yes:
        Continue.
        Retries once.
        No:
        Stop.
        Recommendation:
        I recommend Yes.
        Why: it is small.
        """
        let parsed = try XCTUnwrap(OperatorQuestionExplanation(explanation))

        XCTAssertEqual(
            try rendered(parsed.context),
            "Why it stopped: the first reason.\nWhat it tried: a second one.\nWhat is left: a third."
        )
        XCTAssertEqual(try rendered(try XCTUnwrap(parsed.yes)), "Continue.\nRetries once.")
        XCTAssertEqual(try rendered(parsed.recommendation), "I recommend Yes.\nWhy: it is small.")
    }

    func testFormattingAndBlockStructureAreKept() throws {
        let source = "- **one**\n  still one\n- two\n\n```\ncode\nmore\n```"
        let parsed = try AttributedString(markdown: source)
        let preserved = QuestionLineBreaks.preserving(parsed)

        XCTAssertEqual(String(preserved.characters), "one\nstill onetwocode\nmore\n")
        XCTAssertEqual(preserved.runs.map(\.presentationIntent).last, parsed.runs.map(\.presentationIntent).last)
        let bold = try XCTUnwrap(preserved.range(of: "one"))
        XCTAssertEqual(preserved[bold].runs.first?.inlinePresentationIntent, .stronglyEmphasized)
    }

    func testAnExplicitHardBreakIsNotDoubled() throws {
        XCTAssertEqual(try rendered("first  \nsecond"), "first\nsecond")
    }
}
