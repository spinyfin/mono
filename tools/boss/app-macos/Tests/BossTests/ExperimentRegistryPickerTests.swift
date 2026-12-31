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

    func testExperimentsReadTheWholeExperimentUnlessTheWindowRangeIsChosen() {
        let rows = TokenUsageQuery(sinceEpochS: 1_000, untilEpochS: 2_000, filters: [], groupBy: [],
            rollUpRevisions: false, estimateUsd: false)
        let now = Date(timeIntervalSince1970: 5_000)
        let everything = ExperimentPeriod.Bounds(since: nil, until: nil, usageSince: 0, usageUntil: 5_000)
        XCTAssertEqual(ExperimentPeriod.wholeLife.bounds(range: .d7, rows: rows, now: now), everything)
        XCTAssertEqual(ExperimentPeriod.windowRange.bounds(range: .all, rows: rows, now: now), everything)
        XCTAssertEqual(
            ExperimentPeriod.windowRange.bounds(range: .d7, rows: rows, now: now),
            ExperimentPeriod.Bounds(since: 1_000, until: 2_000, usageSince: 1_000, usageUntil: 2_000))
    }

    func testFinishedExperimentsStayInThePickerWithoutRunsInTheWindow() throws {
        let report = try decodeWireReport(#"""
        {
          "master_switch_on": true,
          "experiments": [{"key":"investigation_routing","state":"split","splits":true}],
          "finished_experiments": [{"key":"post_merge_review_sonnet","state":"finished","splits":false}],
          "outcomes": {"experiment":"investigation_routing","arms":[],"notes":[]}
        }
        """#)
        let options = ExperimentComparisonBuilder.pickerOptions(
            registered: report.experiments, finished: report.finishedExperiments ?? [], observed: [])
        let finished = try XCTUnwrap(options.first { $0.target == .experiment("post_merge_review_sonnet") })
        XCTAssertEqual(finished.label, "post_merge_review_sonnet (finished)")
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

    func testTokenUsageExposesReviewFixEvidenceV1AndReviewFindingRevisionPrimaryStage() throws {
        var report = try decodeWireReport(#"""
        {
          "master_switch_on": true,
          "experiments": [
            {"key":"review_fix_evidence_v1","state":"off","lane":"worker_prompt","splits":true,
             "primary_stage":"review_finding_revision",
             "description":"Treatment review-finding revisions start with compact findings anchors, affected diff hunks, and recorded test outcomes pinned to the reviewed commit; control revisions get today's prompt."}
          ],
          "outcomes": {"experiment":"review_fix_evidence_v1","primary_stage":"review_finding_revision","arms":[]}
        }
        """#)
        report.outcomes.comparable = true
        report.outcomes.arms = [
            ArmOutcomes(
                arm: "treatment",
                outcomes: FamilyOutcomeMetrics(
                    families: 20,
                    mergedFamilies: 18,
                    mergeRate: 0.9,
                    firstAttemptCiPassRate: 0.85,
                    revisionsPerFamily: 1.1,
                    reviewFindingsPerPr: 1.4,
                    tokensPerMergedFamily: 3_200_000,
                    stageTokens: [
                        StageTokens(
                            stage: "review_finding_revision",
                            totalTokens: 16_200_000,
                            meanTokensPerMergedFamily: 900_000,
                            medianTokensPerMergedFamily: 800_000
                        )
                    ]
                ),
                byDriver: []
            ),
            ArmOutcomes(
                arm: "control",
                outcomes: FamilyOutcomeMetrics(
                    families: 20,
                    mergedFamilies: 18,
                    mergeRate: 0.9,
                    firstAttemptCiPassRate: 0.83,
                    revisionsPerFamily: 1.2,
                    reviewFindingsPerPr: 1.5,
                    tokensPerMergedFamily: 3_600_000,
                    stageTokens: [
                        StageTokens(
                            stage: "review_finding_revision",
                            totalTokens: 23_400_000,
                            meanTokensPerMergedFamily: 1_300_000,
                            medianTokensPerMergedFamily: 1_150_000
                        )
                    ]
                ),
                byDriver: []
            ),
        ]
        report.outcomes.deltas = ExperimentOutcomeDeltas(
            firstAttemptCiPassRate: 0.02,
            medianTimeToMergeSecs: -120,
            revisionsPerFamily: -0.1,
            reviewFindingsPerPr: -0.1,
            tokensPerMergedFamily: -400_000,
            stageTokens: [
                StageTokens(
                    stage: "review_finding_revision",
                    totalTokens: nil,
                    meanTokensPerMergedFamily: -400_000,
                    medianTokensPerMergedFamily: -350_000
                )
            ]
        )

        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        let roundTripped = try XCTUnwrap(ExperimentOutcomesReport.parse(data: try encoder.encode(report)))

        model.requestExperimentOutcomes(ExperimentOutcomesQuery(experiment: "review_fix_evidence_v1"))
        let reqId = try lastRequestId()
        model.receiveExperimentOutcomes(roundTripped, requestId: reqId)

        let options = model.experimentPickerOptions(observed: [])
        XCTAssertTrue(options.contains(where: { $0.label == "review_fix_evidence_v1 (off)" }))

        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "review_fix_evidence_v1",
            usageReport: nil,
            outcomesReport: roundTripped,
            registryEntries: model.experimentRegistry.entries,
            masterSwitchOn: model.experimentRegistry.masterSwitchOn,
            estimateUsd: false
        )
        XCTAssertEqual(snapshot.primaryStage, "review_finding_revision")
        XCTAssertEqual(snapshot.stateLabel, "off · lane worker_prompt")
        let stageRow = try XCTUnwrap(snapshot.outcomeRows.first(where: { $0.id == "outcome-stage-review_finding_revision" }))
        XCTAssertEqual(stageRow.detail, "Primary stage; mean over fully measured merged families")
    }
}
