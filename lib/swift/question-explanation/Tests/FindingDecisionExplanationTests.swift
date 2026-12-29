import BossQuestionExplanation
import XCTest

final class FindingDecisionExplanationTests: XCTestCase {
    private let choices = [
        "In scope: add to a revision", "Out of scope: drop", "Separate work: propose a follow-up",
    ]
    private let example = """
    What this question is asking:
    PR #4253 changes the order revisions run in when a PR has both a merge-conflict fix and a review-findings fix waiting.
    • Old behaviour: a new conflict fix jumped ahead of an already-waiting review-findings fix, using saved “wait for” links.
    • New behaviour: first come, first served. The PR stops creating those links.

    What the finding wants:
    The reviewer wants to remove links the old code already wrote, so fixes queued before an upgrade also use the new order.

    What the scope increase would be:
    A one-time cleanup on upgrade to remove old links from not-yet-started revisions and restore the normal order, plus an upgrade test. This is a small migration, but it rewrites existing production data.

    What happens if you drop it:
    Only PRs caught mid-queue during upgrade keep the old order. Their conflict fix still runs first, which works. Once it finishes, the link no longer holds anything back. New revisions use the new order. The difference is temporary, heals itself, and nothing gets stuck.

    Recommendation:
    Out of scope: drop
    A short-lived ordering difference for a handful of PRs does not justify a migration that rewrites live data.

    Details:
    The old prioritize_conflict_revision function persisted dependency edges and changed executions to waiting_dependency; an existing linked conflict revision returns StillLive.
    """

    func testEveryPartAndExactRecommendationAreParsed() throws {
        let explanation = try XCTUnwrap(FindingDecisionExplanation(example, choices: choices))
        XCTAssertEqual(explanation.parts.count, 4)
        XCTAssertTrue(explanation.parts.allSatisfy { !$0.isEmpty })
        XCTAssertEqual(explanation.choice, "Out of scope: drop")
        XCTAssertTrue(explanation.reason.contains("does not justify"))
        XCTAssertTrue(explanation.details?.contains("prioritize_conflict_revision") == true)
        XCTAssertFalse(explanation.parts.joined().contains("prioritize_conflict_revision"))
        for heading in FindingDecisionExplanation.headings {
            XCTAssertNil(FindingDecisionExplanation(
                example.replacingOccurrences(of: heading + ":", with: ""),
                choices: choices
            ), heading)
        }
    }

    func testRecommendationChoiceAndReasonAreTrimmed() throws {
        let padded = example.replacingOccurrences(
            of: "Recommendation:\nOut of scope: drop\n",
            with: "Recommendation:\nOut of scope: drop   \n\n  "
        )
        let explanation = try XCTUnwrap(FindingDecisionExplanation(padded, choices: choices))
        XCTAssertEqual(explanation.choice, "Out of scope: drop")
        XCTAssertFalse(explanation.reason.hasPrefix("\n"))
        XCTAssertFalse(explanation.reason.hasPrefix(" "))
        XCTAssertTrue(explanation.reason.hasPrefix("A short-lived ordering difference"))
    }

    func testUnmatchedRecommendationChoiceFallsBackToLegacy() {
        let unmatched = example.replacingOccurrences(
            of: "Out of scope: drop",
            with: "Ignore this finding"
        )
        XCTAssertNil(
            FindingDecisionExplanation(unmatched, choices: choices),
            "An unrecognized recommendation choice must fall back to the legacy renderer"
        )
    }
}
