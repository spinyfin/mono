import XCTest
@testable import Boss

final class RouteModelsTests: XCTestCase {
    func testWireRoundTripPreservesWaitAndOptionalSnapshot() {
        let wait = RouteDecisionFixtures.wait()
        let parsed = RouteDecision.parse(RouteDecisionFixtures.wireObject(wait))
        XCTAssertEqual(parsed, wait)
        XCTAssertNil(parsed?.chosenDriver)
        XCTAssertEqual(parsed?.waitReason, "quota held")
        XCTAssertEqual(parsed?.nextEligibleAt, RouteDecisionFixtures.nextEligibleAt)

        var expired = RouteDecisionFixtures.expiredSnapshot()
        expired.snapshotJson = nil
        XCTAssertEqual(RouteDecision.parse(RouteDecisionFixtures.wireObject(expired))?.snapshotJson, nil)
        XCTAssertEqual(RouteFormatter.snapshotMissingNote(expired), "Inputs and candidates were cleared after 30 days.")
    }

    func testParseListRejectsACorruptRow() {
        let good = RouteDecisionFixtures.wireObject(RouteDecisionFixtures.weighted())
        XCTAssertEqual(RouteDecision.parseList([good])?.count, 1)
        XCTAssertNil(RouteDecision.parseList([good, ["id": "corrupt"]]))
    }

    func testSnapshotParsesCandidatesInputsAndLegacy() throws {
        let decision = RouteDecisionFixtures.weighted()
        let snapshot = try XCTUnwrap(decision.snapshot)
        XCTAssertEqual(snapshot.legacy?.driver, "claude")
        XCTAssertEqual(snapshot.decision?.signals?.familyCiFixLoops, 2)
        XCTAssertEqual(snapshot.decision?.route?.driver, "codex")
        XCTAssertEqual(snapshot.decision?.candidates?.map(\.driver), ["claude", "codex", "agy", "bedrock"])
        XCTAssertEqual(snapshot.decision?.candidates?.first { $0.driver == "codex" }?.verdict, "chosen")
        let inputs = RouteFormatter.inputLines(decision)
        XCTAssertTrue(inputs.contains { $0.label == "Class" && $0.value == "Revision · CI" })
        XCTAssertTrue(inputs.contains { $0.label == "Legacy" && $0.value.contains("Claude") })
        XCTAssertTrue(
            snapshot.decision?.candidates?.contains { $0.driver == "bedrock" } == true,
            "fixture includes the Bedrock candidate so the expanded row names it"
        )
    }

    func testFilterWireValueOmitsUnrestrictedFields() {
        XCTAssertTrue(RouteDecisionFilter().wireValue.isEmpty)
        let filled = RouteDecisionFilter(
            driver: "codex",
            workClass: "revision_ci",
            basis: "weighted",
            mode: "shadow",
            sinceEpochS: 100,
            untilEpochS: 200,
            limit: 200
        ).wireValue
        XCTAssertEqual(filled["driver"] as? String, "codex")
        XCTAssertEqual(filled["work_class"] as? String, "revision_ci")
        XCTAssertEqual(filled["basis"] as? String, "weighted")
        XCTAssertEqual(filled["mode"] as? String, "shadow")
        XCTAssertEqual(filled["since_epoch_s"] as? Int64, 100)
        XCTAssertEqual(filled["until_epoch_s"] as? Int64, 200)
        XCTAssertEqual(filled["limit"] as? UInt32, 200)
        XCTAssertNil(filled["band"])
        XCTAssertNil(filled["filter"])
    }

    func testSummaryWaitAndModeLabels() {
        XCTAssertEqual(
            RouteFormatter.summaryLine(RouteDecisionFixtures.weighted()),
            "Codex · gpt-6.1-sol · medium · Weighted"
        )
        XCTAssertTrue(RouteFormatter.summaryLine(RouteDecisionFixtures.wait()).hasPrefix("Waiting: quota held until "))
        XCTAssertEqual(RouteFormatter.modeLabel("shadow"), "Shadow")
        XCTAssertEqual(RouteFormatter.modeLabel("enforce"), "Enforce")
        XCTAssertEqual(RouteFormatter.modeLabel("enforced"), "Enforce")
        XCTAssertEqual(RouteFormatter.driverLabel("agy-3p"), DriverSlug.agy3p.displayName)
        XCTAssertEqual(RouteFormatter.driverLabel("bedrock"), DriverSlug.bedrock.displayName)
        XCTAssertEqual(
            RouteFormatter.verdictParagraph(RouteDecisionFixtures.weighted()),
            "Chose Codex (gpt-6.1-sol, medium) because it won the weighted draw among open candidates. Legacy would have used Claude."
        )
        XCTAssertEqual(
            RouteFormatter.disagreementNote(RouteDecisionFixtures.weighted()),
            "Legacy would have used Claude"
        )
        XCTAssertNil(RouteFormatter.disagreementNote(RouteDecisionFixtures.matchingShadow()))
    }

    func testShadowDisagreementIgnoresEnforceAndUncomparedRows() {
        let rows = [
            RouteDecisionFixtures.weighted(),
            RouteDecisionFixtures.matchingShadow(),
            RouteDecisionFixtures.wait(),
            RouteDecisionFixtures.enforcedPin(),
        ]
        let summary = RouteFormatter.disagreement(rows)
        XCTAssertEqual(summary.shadowCount, 3)
        XCTAssertEqual(summary.comparedCount, 2)
        XCTAssertEqual(summary.differingCount, 1)
        XCTAssertEqual(summary.line, "1 of 2 shadow decisions differ from the legacy driver (50%).")
        XCTAssertEqual(RouteFormatter.disagreement([]).line, "No shadow decisions in this list.")
    }

    func testLatestPerExecutionKeepsTheNewestId() {
        var first = RouteDecisionFixtures.wait(id: 1, executionId: "same")
        first.decidedAt = 10
        var second = RouteDecisionFixtures.weighted(id: 2, executionId: "same")
        second.decidedAt = 20
        var third = RouteDecisionFixtures.matchingShadow(id: 3, executionId: "other")
        third.decidedAt = 15
        let latest = RouteFormatter.latestPerExecution([first, second, third])
        XCTAssertEqual(latest.map(\.id), [2, 3])
    }

    func testWorkItemLineNamesTheExecutionKind() {
        let line = RouteFormatter.workItemLine(
            decision: RouteDecisionFixtures.weighted(),
            kind: "ci_remediation"
        )
        XCTAssertTrue(line.hasPrefix("CI fix: Codex"))
        XCTAssertTrue(line.contains("Legacy would have used Claude"))
        XCTAssertEqual(RouteFormatter.executionKindLabel("chore_implementation"), "Chore")
    }
}
