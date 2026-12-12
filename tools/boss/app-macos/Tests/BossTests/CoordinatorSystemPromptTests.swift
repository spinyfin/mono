import XCTest
@testable import Boss

final class CoordinatorSystemPromptTests: XCTestCase {
    /// The shared classification block is spliced between two literals; each
    /// section heading must stay on its own line after a blank line.
    func testSharedClassificationSectionsKeepBlankLineSeparation() throws {
        for directDeveloperMode in [false, true] {
            let prompt = bossSystemPrompt(directDeveloperMode: directDeveloperMode)
            for heading in ["## Reasoning classification", "## Worker effort escalation"] {
                let range = try XCTUnwrap(prompt.range(of: heading), "missing \(heading)")
                XCTAssertTrue(
                    prompt[..<range.lowerBound].hasSuffix("\n\n"),
                    "\(heading) must start a line preceded by a blank line")
            }
        }
    }
}
