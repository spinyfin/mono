import XCTest
@testable import Boss

/// The merge confirmation is the only disclosure on some surfaces (the board
/// card footer), so it must name the human tasks Merge approves.
final class MergeConsentHumanStepTests: XCTestCase {
    private func payload() -> [String: Any] {
        [
            "state": "pending_merge",
            "reviewed_pr_head_sha": "0720827462db0bccbcd08e85eda443fce60f5921",
            "in_scope_entry_count": 2,
            "estimated_changed_files": 8,
            "estimated_changed_lines": 200,
            "size_summary": "2 implementation tasks (~8 files, ~200 lines)",
            "approval_statement": "Choosing Merge approves 1 human task assigned to you.",
            "human_steps": [[
                "title": "Export the signing certificate",
                "action": "Export the certificate and add it as a secret.",
                "why_required": "Release builds cannot be signed without it.",
                "why_human": "Only the account holder can export it.",
                "done_when": "The secret exists.",
            ]],
        ]
    }

    func testSignoffParsesHumanSteps() throws {
        let signoff = try XCTUnwrap(WorkDesignPlanSignoff.parse(payload()))
        XCTAssertEqual(signoff.humanSteps, [
            WorkDesignPlanSignoff.HumanStep(
                title: "Export the signing certificate",
                action: "Export the certificate and add it as a secret.",
                whyRequired: "Release builds cannot be signed without it.",
                whyHuman: "Only the account holder can export it.",
                doneWhen: "The secret exists."
            )
        ])
    }

    @MainActor
    func testConsentMessageListsEveryHumanStepField() throws {
        let message = MergeWhenReadyConsent.message(for: try XCTUnwrap(WorkDesignPlanSignoff.parse(payload())))
        for expected in [
            "Export the signing certificate",
            "Export the certificate and add it as a secret.",
            "Why required: Release builds cannot be signed without it.",
            "Why human: Only the account holder can export it.",
            "Done when: The secret exists.",
        ] {
            XCTAssertTrue(message.contains(expected), "missing: \(expected)")
        }
    }
}
