import XCTest
@testable import Boss

final class CoordinatorSystemPromptTests: XCTestCase {
    /// The shared classification block is spliced between two literals; each
    /// section heading must stay on its own line after a blank line.
    func testSharedClassificationSectionsKeepBlankLineSeparation() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("boss-prompt-test-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        BossPaneModel.renderSessionDirectory(at: dir, directDeveloperMode: false)
        let prompt = try String(
            contentsOf: dir.appendingPathComponent("CLAUDE.md"), encoding: .utf8)

        for heading in ["## Reasoning classification", "## Worker effort escalation"] {
            let range = try XCTUnwrap(prompt.range(of: heading), "missing \(heading)")
            let before = prompt[..<range.lowerBound]
            XCTAssertTrue(
                before.hasSuffix("\n\n"),
                "\(heading) must start a line preceded by a blank line")
        }
    }
}
