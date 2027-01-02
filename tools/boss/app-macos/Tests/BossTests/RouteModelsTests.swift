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
        XCTAssertEqual(inputs.first { $0.label == "Decided" }?.timestamp, decision.decidedAt)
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

    func testModeAndDriverLabels() {
        XCTAssertEqual(RouteFormatter.modeLabel("shadow"), "Shadow")
        XCTAssertEqual(RouteFormatter.modeLabel("enforce"), "Enforce")
        XCTAssertEqual(RouteFormatter.modeLabel("enforced"), "Enforce")
        XCTAssertEqual(RouteFormatter.driverLabel("agy-3p"), DriverSlug.agy3p.displayName)
        XCTAssertEqual(RouteFormatter.driverLabel("bedrock"), DriverSlug.bedrock.displayName)
    }

    func testDifferingChoiceIsWordedByMode() {
        let shadow = RouteDecisionFixtures.weighted()
        XCTAssertEqual(RouteFormatter.summaryLine(shadow), "Would choose Codex · gpt-6.1-sol · medium · Weighted")
        XCTAssertEqual(RouteFormatter.disagreementNote(shadow), "Legacy chose Claude")
        XCTAssertEqual(
            RouteFormatter.verdictParagraph(shadow),
            "The router would have chosen Codex (gpt-6.1-sol, medium) because it won the weighted draw among open candidates. "
                + "Shadow only: the router did not change the launch. Legacy chose Claude."
        )
        XCTAssertNil(RouteFormatter.disagreementNote(RouteDecisionFixtures.matchingShadow()))

        let enforced = RouteDecisionFixtures.weighted(mode: "enforce")
        XCTAssertEqual(RouteFormatter.summaryLine(enforced), "Codex · gpt-6.1-sol · medium · Weighted")
        XCTAssertEqual(RouteFormatter.disagreementNote(enforced), "Legacy would have used Claude")
        XCTAssertEqual(
            RouteFormatter.verdictParagraph(enforced),
            "Chose Codex (gpt-6.1-sol, medium) because it won the weighted draw among open candidates. Legacy would have used Claude."
        )
    }

    func testWaitIsWordedByMode() {
        var shadow = RouteDecisionFixtures.wait()
        shadow.legacyDriver = "claude"
        XCTAssertTrue(RouteFormatter.summaryLine(shadow).hasPrefix("Would wait: quota held until "))
        XCTAssertEqual(RouteFormatter.disagreementNote(shadow), "Legacy chose Claude")
        let shadowVerdict = RouteFormatter.verdictParagraph(shadow)
        XCTAssertTrue(shadowVerdict.hasPrefix("Nothing was admissible. The router would have waited: quota held."))
        XCTAssertTrue(shadowVerdict.hasSuffix("Shadow only: the router did not hold the launch. Legacy chose Claude."))

        var enforced = shadow
        enforced.mode = "enforce"
        XCTAssertTrue(RouteFormatter.summaryLine(enforced).hasPrefix("Waiting: quota held until "))
        XCTAssertNil(RouteFormatter.disagreementNote(enforced))
        let enforcedVerdict = RouteFormatter.verdictParagraph(enforced)
        XCTAssertTrue(enforcedVerdict.hasPrefix("Nothing was admissible. Waiting: quota held."))
        XCTAssertFalse(enforcedVerdict.contains("Shadow"))
    }

    func testTruncationNoteAppearsOnlyAtTheRequestLimit() {
        let limit = Int(RouteFormatter.listLimit)
        let row = RouteDecisionFixtures.weighted()
        XCTAssertNil(RouteFormatter.disagreementTruncationNote(Array(repeating: row, count: limit - 1)))
        XCTAssertNotNil(RouteFormatter.disagreementTruncationNote(Array(repeating: row, count: limit)))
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

    @MainActor
    func testWorkItemLineNamesTheExecutionKindAndShadow() throws {
        let execution = ExecutionVM(
            id: "execution-0", workItemId: "item", kind: "ci_remediation", status: "completed",
            driver: "claude", model: nil, effortLevel: nil, runId: nil, startedAt: nil, endedAt: nil,
            startedDate: nil, endedDate: nil
        )
        func lines(_ decision: RouteDecision) -> [WorkItemRouteLine] {
            var session = RouteDecisionSessionState()
            session.report = [decision]
            return WorkItemRouteLine.lines(executions: [execution], routes: ["execution-0": session])
        }

        let shadow = try XCTUnwrap(lines(RouteDecisionFixtures.weighted()).first)
        XCTAssertEqual(shadow.text, "CI Remediation (shadow, not applied): Would choose Codex · gpt-6.1-sol · medium · Weighted")
        XCTAssertEqual(shadow.note, "Legacy chose Claude")
        XCTAssertEqual(
            WorkItemRouteLine.collapsedSummary([shadow, shadow]),
            "2 executions · shadow, not applied"
        )

        let enforced = try XCTUnwrap(lines(RouteDecisionFixtures.weighted(mode: "enforce")).first)
        XCTAssertEqual(enforced.text, "CI Remediation: Codex · gpt-6.1-sol · medium · Weighted")
        XCTAssertEqual(enforced.note, "Legacy would have used Claude")
        XCTAssertEqual(
            WorkItemRouteLine.collapsedSummary([shadow, enforced]),
            "2 executions · 1 shadow, not applied"
        )
        XCTAssertEqual(WorkItemRouteLine.collapsedSummary([enforced, enforced]), "2 executions")
        XCTAssertEqual(execution.kindLabel, "CI Remediation")
        let wait = RouteDecisionFixtures.wait(executionId: execution.id)
        XCTAssertEqual(try XCTUnwrap(lines(wait).first).nextEligibleAt, wait.nextEligibleAt)
    }
}
