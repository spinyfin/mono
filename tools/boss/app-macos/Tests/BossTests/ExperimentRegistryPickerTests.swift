import XCTest
@testable import Boss

final class ExperimentRegistryPickerTests: XCTestCase {
    private let observed = [
        UsageObservedExperiment(experiment: "delta_rereview", arms: []),
        UsageObservedExperiment(experiment: "batched_search", arms: []),
    ]

    func testMissingRegistryDoesNotClassifyObservedLiveExperimentAsHistorical() {
        var state = ExperimentOutcomesSessionState()
        XCTAssertTrue(options(state).isEmpty)
        state.beginRequest(requestId: "roster", clearingReport: true)
        XCTAssertTrue(options(state).isEmpty)
        XCTAssertTrue(state.receiveError(message: "Registry request failed", requestId: "roster"))
        XCTAssertTrue(options(state).isEmpty)
        XCTAssertEqual(state.error, "Registry request failed")
    }

    func testWireRegistryIncludesLiveOffAndHeldExperimentsWithoutOutcomes() throws {
        // Engine wire names, rather than a Swift encoder round trip.
        let wire = Data(#"""
        {
          "master_switch_on": true,
          "experiments": [
            {"key":"delta_rereview","state":"split","splits":true},
            {"key":"supervisor_standard_tier","state":"all","splits":true},
            {"key":"ci_as_checkleft","state":"off","splits":true},
            {"key":"revision_gate_bar","state":"held","splits":true,
             "lane":"pre_merge_review","held_by":"delta_rereview"}
          ],
          "outcomes": {"experiment":null,"arms":[]}
        }
        """#.utf8)
        let report = try XCTUnwrap(ExperimentOutcomesReport.parse(data: wire))
        var state = ExperimentOutcomesSessionState()
        state.beginRequest(requestId: "roster", clearingReport: true)
        XCTAssertTrue(state.receive(report, requestId: "roster"))
        XCTAssertEqual(options(state).map(\.label), [
            "delta_rereview (split)", "supervisor_standard_tier (all)",
            "ci_as_checkleft (off)", "revision_gate_bar (held by delta_rereview)",
            "batched_search (historical)", "Sol vs Astra (Codex)",
        ])
        state.beginRequest(requestId: "refresh", clearingReport: true)
        XCTAssertTrue(options(state).isEmpty)
        XCTAssertFalse(state.receive(report, requestId: "roster"))
        XCTAssertTrue(state.receive(report, requestId: "refresh"))
        XCTAssertEqual(options(state).first?.label, "delta_rereview (split)")
        state.beginRequest(requestId: "retained")
        XCTAssertTrue(state.receiveError(message: "Registry unavailable", requestId: "retained"))
        XCTAssertTrue(options(state).isEmpty)
    }

    func testMalformedRegistryIsNotAcceptedAsAnEmptyRegistry() {
        let wire = Data(#"{"master_switch_on":true,"experiments":[{"key":"delta_rereview"}],"outcomes":{}}"#.utf8)
        XCTAssertNil(ExperimentOutcomesReport.parse(data: wire))
    }

    private func options(_ state: ExperimentOutcomesSessionState) -> [ExperimentPickerOption] {
        ExperimentComparisonBuilder.pickerOptions(registered: state.report?.experiments, error: state.error, observed: observed)
    }
}
