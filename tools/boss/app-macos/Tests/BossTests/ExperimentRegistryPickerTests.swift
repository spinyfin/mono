import XCTest
@testable import Boss

@MainActor
final class ExperimentRegistryPickerTests: XCTestCase {
    private var model: ChatViewModel!
    private var sent: [[String: Any]] = []

    private let observed = [
        UsageObservedExperiment(experiment: "delta_rereview", arms: []),
        UsageObservedExperiment(experiment: "batched_search", arms: []),
    ]

    override func setUp() {
        super.setUp()
        model = ChatViewModel(socketPath: "/tmp/boss-exp-picker-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { [weak self] in self?.sent.append($0) }
    }

    override func tearDown() {
        model.applyEventForTest(.disconnected)
        model.engine.outboundRecorder = nil
        model = nil
        sent = []
        super.tearDown()
    }

    private func lastRequestId() throws -> String {
        try XCTUnwrap(model.experimentOutcomes.pendingRequestId)
    }

    private func decodeWireReport(_ json: String) throws -> ExperimentOutcomesReport {
        try XCTUnwrap(ExperimentOutcomesReport.parse(data: Data(json.utf8)))
    }

    func testCompactBuildReportKeepsStageAndActualUseSeparateFromAssignment() throws {
        let report = try decodeWireReport(#"""
        {
          "master_switch_on": true,
          "experiments": [{"key":"compact_build_output_v1","state":"off","splits":true,
            "primary_stage":"filed_work","applicable_drivers":["claude","codex"]}],
          "outcomes": {"experiment":"compact_build_output_v1","primary_stage":"filed_work",
            "arms":[],"notes":["Compact build actual use: 2 invocations; 1 full-log read."]}
        }
        """#)
        let options = ExperimentComparisonBuilder.pickerOptions(registered: report.experiments, observed: [])
        XCTAssertTrue(options.contains { $0.target == .experiment("compact_build_output_v1") })
        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "compact_build_output_v1", usageReport: nil, outcomesReport: report, estimateUsd: false
        )
        XCTAssertEqual(snapshot.primaryStage, "filed_work")
        XCTAssertTrue(snapshot.notes.contains("Compact build actual use: 2 invocations; 1 full-log read."))
    }

    func testMissingRegistryDoesNotClassifyObservedLiveExperimentAsHistorical() throws {
        XCTAssertTrue(model.experimentPickerOptions(observed: observed).isEmpty)
        XCTAssertNil(model.experimentRegistry.error)

        model.requestExperimentOutcomes(ExperimentOutcomesQuery(experiment: nil))
        let reqId = try lastRequestId()
        XCTAssertTrue(model.experimentPickerOptions(observed: observed).isEmpty)
        XCTAssertNil(model.experimentRegistry.error)

        XCTAssertTrue(model.receiveTokenUsageError(message: "Registry request failed", requestId: reqId))
        XCTAssertTrue(model.experimentPickerOptions(observed: observed).isEmpty)
        XCTAssertEqual(model.experimentOutcomes.error, "Registry request failed")
        XCTAssertEqual(model.experimentRegistry.error, "Registry request failed")
    }

    func testDismissingRosterFailureReRequestsRegistryWhenNoneHeld() throws {
        model.requestExperimentOutcomes(ExperimentOutcomesQuery(experiment: nil))
        let reqId = try lastRequestId()
        XCTAssertTrue(model.receiveTokenUsageError(message: "Registry request failed", requestId: reqId))
        XCTAssertEqual(model.experimentRegistry.error, "Registry request failed")

        let countBeforeDismiss = sent.count
        model.dismissExperimentComparisonError()

        XCTAssertNil(model.experimentRegistry.error)
        XCTAssertNil(model.experimentOutcomes.error)
        XCTAssertTrue(model.experimentOutcomes.loading)
        XCTAssertEqual(sent.count, countBeforeDismiss + 1)
        XCTAssertEqual(sent.last?["type"] as? String, "get_experiment_outcomes")
        XCTAssertNil(sent.last?["experiment"])
    }

    func testWireRegistryListsLiveExperimentsAheadOfOffHeldAndWaiting() throws {
        // Interleaved engine registration order: off, held, split, waiting, all.
        let report = try decodeWireReport(#"""
        {
          "master_switch_on": true,
          "experiments": [
            {"key":"ci_as_checkleft","state":"off","splits":true},
            {"key":"revision_gate_bar","state":"held","splits":true,
             "lane":"pre_merge_review","held_by":"delta_rereview"},
            {"key":"delta_rereview","state":"split","splits":true},
            {"key":"deferred_rollout","state":"waiting","splits":true,
             "waiting_on":["parent_flag"]},
            {"key":"supervisor_standard_tier","state":"all","splits":true}
          ],
          "outcomes": {"experiment":null,"arms":[]}
        }
        """#)

        model.requestExperimentOutcomes(ExperimentOutcomesQuery(experiment: nil))
        let reqId = try lastRequestId()
        model.receiveExperimentOutcomes(report, requestId: reqId)

        XCTAssertEqual(model.experimentPickerOptions(observed: observed).map(\.label), [
            "delta_rereview (split)",
            "supervisor_standard_tier (all)",
            "ci_as_checkleft (off)",
            "revision_gate_bar (held by delta_rereview)",
            "deferred_rollout (waiting on parent_flag)",
            "batched_search (historical)",
            "Sol vs Astra (Codex)",
        ])
    }

    func testPerExperimentRequestInvalidationAndFailureRetainRegistryRoster() throws {
        let report = try decodeWireReport(#"""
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
        """#)
        let expectedLabels = [
            "delta_rereview (split)",
            "supervisor_standard_tier (all)",
            "ci_as_checkleft (off)",
            "revision_gate_bar (held by delta_rereview)",
            "batched_search (historical)",
            "Sol vs Astra (Codex)",
        ]

        model.requestExperimentOutcomes(ExperimentOutcomesQuery(experiment: nil))
        let rosterReqId = try lastRequestId()
        model.receiveExperimentOutcomes(report, requestId: rosterReqId)
        XCTAssertEqual(model.experimentPickerOptions(observed: observed).map(\.label), expectedLabels)

        // Debounced toolbar invalidation clears per-experiment outcomes, not the roster.
        model.invalidatePendingExperimentComparison()
        XCTAssertNil(model.experimentOutcomes.report)
        XCTAssertNil(model.experimentRegistry.error)
        XCTAssertEqual(model.experimentPickerOptions(observed: observed).map(\.label), expectedLabels)

        // Selecting an experiment clears per-experiment outcomes, not the roster.
        model.requestExperimentOutcomes(ExperimentOutcomesQuery(experiment: "delta_rereview"))
        let perKeyReqId = try lastRequestId()
        XCTAssertNil(model.experimentOutcomes.report)
        XCTAssertEqual(model.experimentPickerOptions(observed: observed).map(\.label), expectedLabels)

        // Stale reply from the earlier request is ignored.
        model.receiveExperimentOutcomes(report, requestId: rosterReqId)
        XCTAssertNil(model.experimentOutcomes.report)

        // Per-key outcomes failure sets outcomes error, keeps the roster populated and enabled.
        XCTAssertTrue(model.receiveTokenUsageError(message: "Outcomes query failed", requestId: perKeyReqId))
        XCTAssertEqual(model.experimentOutcomes.error, "Outcomes query failed")
        XCTAssertNil(model.experimentRegistry.error)
        XCTAssertEqual(model.experimentPickerOptions(observed: observed).map(\.label), expectedLabels)

        // Building a comparison card while outcomes are absent still uses the held registry state.
        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "delta_rereview",
            usageReport: nil,
            outcomesReport: nil,
            registryEntries: model.experimentRegistry.entries,
            masterSwitchOn: model.experimentRegistry.masterSwitchOn,
            estimateUsd: false
        )
        XCTAssertEqual(snapshot.stateLabel, "split (50/50) · no lane")

        // Dismissing the per-key error banner does not clear the roster or fire a redundant roster fetch.
        let countBeforeDismiss = sent.count
        model.dismissExperimentComparisonError()
        XCTAssertNil(model.experimentOutcomes.error)
        XCTAssertNil(model.experimentRegistry.error)
        XCTAssertEqual(sent.count, countBeforeDismiss)
        XCTAssertEqual(model.experimentPickerOptions(observed: observed).map(\.label), expectedLabels)

        // Disconnect during an in-flight per-key request also retains the held roster.
        model.requestExperimentOutcomes(ExperimentOutcomesQuery(experiment: "ci_as_checkleft"))
        model.failTokenUsageOnDisconnect()
        XCTAssertNotNil(model.experimentOutcomes.error)
        XCTAssertNil(model.experimentRegistry.error)
        XCTAssertEqual(model.experimentPickerOptions(observed: observed).map(\.label), expectedLabels)
    }

    func testMalformedRegistryIsNotAcceptedAsAnEmptyRegistry() {
        let wire = Data(#"{"master_switch_on":true,"experiments":[{"key":"delta_rereview"}],"outcomes":{}}"#.utf8)
        XCTAssertNil(ExperimentOutcomesReport.parse(data: wire))
    }
}
