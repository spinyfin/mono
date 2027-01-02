import SwiftUI
import XCTest
@testable import Boss

final class TokenUsageTreeBuilderTests: XCTestCase {

    func testActiveCoverageReachesGroupsTasksExecutionsAndRunInspector() throws {
        var task = sampleChainRoot()
        task.direct.agentActiveMs = 1000
        task.direct.runsWithActiveTime = 1
        task.direct.runsTotal = 2
        task.executions[0].measurement = task.direct
        task.executions[0].runs[0].agentActiveMs = nil
        var group = sampleGroup(dimension: .driver, value: "codex", label: "Codex", tasks: [task])
        group.measurement = task.direct
        let roots = TokenUsageTree.build(sampleReport(tasks: [], groups: [group]))
        for kind in [TokenUsageTableNode.Kind.group, .task, .execution] {
            let node = try XCTUnwrap(TokenUsageTree.firstNode(in: roots, where: { $0.kind == kind }))
            XCTAssertEqual(node.activeTimeDisplay, "1s (1/2 runs)")
        }
        let run = try XCTUnwrap(TokenUsageTree.firstNode(in: roots, where: { $0.kind == .run }))
        XCTAssertEqual(run.activeTimeDisplay, "— (0/1 runs)")
    }

    func testActiveCoverageDecodesUnknownWithoutInventingLegacyCoverage() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        var wire = try XCTUnwrap(JSONSerialization.jsonObject(with: encoder.encode(CostMeasurement.empty)) as? [String: Any])
        wire["agent_active_ms"] = NSNull()
        wire["runs_with_active_time"] = 0
        let unknown = try decoder.decode(CostMeasurement.self, from: JSONSerialization.data(withJSONObject: wire))
        XCTAssertNil(unknown.agentActiveMs)
        XCTAssertEqual(unknown.runsWithActiveTime, 0)
        wire.removeValue(forKey: "runs_with_active_time")
        wire["agent_active_ms"] = 1000
        let legacy = try decoder.decode(CostMeasurement.self, from: JSONSerialization.data(withJSONObject: wire))
        XCTAssertEqual(legacy.agentActiveMs, 1000)
        XCTAssertNil(legacy.runsWithActiveTime)
    }

    func testToolCallMeasurementsDecodeAndReachEveryTreeLevel() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let averages = try decoder.decode(ToolCallStats.self, from: Data(#"{"file_read":{"calls":100,"calls_per_run":2.5,"result_bytes_per_run":720.25},"wait":{"calls_per_run":0},"shell_classes_approximate":true,"poll_requested_yield_ms_per_run":1500,"poll_wall_gap_ms_per_run":1250,"wait_wall_gap_ms_per_run":0}"#.utf8))
        let captured = try decoder.decode(RunToolCalls.self, from: Data(#"{"file_read":{"calls":7,"result_bytes":2048},"search":{"calls":0,"result_bytes":0},"shell_classes_approximate":true,"poll_requested_yield_ms":30000,"poll_wall_gap_ms":12400,"wait_wall_gap_ms":5000}"#.utf8))
        var task = sampleChainRoot()
        task.toolCalls = averages
        task.executions[0].toolCalls = averages
        task.executions[0].runs[0].toolCalls = captured
        var group = sampleGroup(dimension: .driver, value: "codex", label: "Codex", tasks: [task])
        group.toolCalls = averages
        var report = sampleReport(tasks: [], groups: [group])
        report.overallToolCalls = averages
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        let decoded = try XCTUnwrap(TokenUsageRowsReport.parse(data: encoder.encode(report)))
        XCTAssertEqual(decoded.overallToolCalls, averages)
        var unknown = try XCTUnwrap(JSONSerialization.jsonObject(with: encoder.encode(report)) as? [String: Any])
        unknown["overall_tool_calls"] = NSNull()
        XCTAssertNil(try XCTUnwrap(TokenUsageRowsReport.parse(unknown)).overallToolCalls)
        let roots = TokenUsageTree.build(decoded)
        for kind in [TokenUsageTableNode.Kind.group, .task, .execution] {
            let node = try XCTUnwrap(TokenUsageTree.firstNode(in: roots, where: { $0.kind == kind }))
            XCTAssertEqual(node.toolValue(.fileRead, bytes: false), 2.5)
            XCTAssertEqual(node.toolValue(.fileRead, bytes: true), 720.25)
            XCTAssertEqual(node.toolValue(.wait, bytes: false), 0)
            XCTAssertNil(node.toolValue(.search, bytes: false))
            XCTAssertEqual(node.toolPollYield, 1500)
            XCTAssertEqual(node.toolPollGap, 1250)
            XCTAssertEqual(node.toolWaitGap, 0)
            XCTAssertTrue(node.toolClassesApproximate)
        }
        let run = try XCTUnwrap(TokenUsageTree.firstNode(in: roots, where: { $0.kind == .run }))
        XCTAssertEqual(run.runToolCalls, captured)
        XCTAssertEqual(run.toolValue(.fileRead, bytes: false), 7)
        XCTAssertEqual(run.toolValue(.fileRead, bytes: true), 2048)
        XCTAssertEqual(run.toolValue(.search, bytes: false), 0)
        XCTAssertEqual(run.toolPollYield, 30000)
        XCTAssertEqual(run.toolPollGap, 12400)
        XCTAssertEqual(run.toolWaitGap, 5000)
        let missing = try XCTUnwrap(TokenUsageTree.firstNode(in: TokenUsageTree.build(sampleReport(tasks: [sampleChainRoot()])), where: { $0.kind == .run }))
        XCTAssertNil(missing.runToolCalls)
        XCTAssertNil(missing.toolValue(.fileRead, bytes: false))
        XCTAssertNil(missing.toolWaitGap)
    }

    func testCacheDurationClassesDecodeFromEngineWireKeys() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let data = Data(#"{"cache_creation_5m": 123, "cache_creation_1h": 456}"#.utf8)
        let tokens = try decoder.decode(TokenClasses.self, from: data)
        XCTAssertEqual(tokens.cacheCreation5m, 123)
        XCTAssertEqual(tokens.cacheCreation1h, 456)
    }

    func testUnknownDimensionsDoNotDropTheReply() throws {
        let original = sampleReport(tasks: [sampleChainRoot()])
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        var json = try XCTUnwrap(JSONSerialization.jsonObject(with: encoder.encode(original)) as? [String: Any])
        json["dimension_values"] = [
            ["dimension": "future_dimension", "values": [["future_shape": true]]],
            ["dimension": "driver", "values": [["value": "claude", "label": "Claude", "runs": 1]]],
            ["dimension": "experiment_arm", "values": []],
            ["dimension": "pipeline_stage", "values": [["value": "filed_work", "label": "filed_work", "runs": 2]]],
        ]
        json["group_by"] = ["future_dimension", "driver", "pipeline_stage"]
        let report = try XCTUnwrap(TokenUsageRowsReport.parse(json))
        XCTAssertEqual(report.dimensionValues.map(\.dimension), [.driver, .experimentArm, .pipelineStage])
        XCTAssertEqual(report.groupBy, [.driver, .pipelineStage])
        XCTAssertEqual(report.tasks, original.tasks)
        XCTAssertEqual(report.overall, original.overall)
        json["dimension_values"] = [["dimension": "driver", "values": [["runs": "broken"]]]]
        XCTAssertNil(TokenUsageRowsReport.parse(json), "known malformed data must still fail")
    }

    func testObservedExperimentsAndCallStatsDecodeAndReachTheTree() throws {
        let original = sampleReport(tasks: [sampleChainRoot()])
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        var json = try XCTUnwrap(JSONSerialization.jsonObject(with: encoder.encode(original)) as? [String: Any])
        json["observed_experiments"] = [
            [
                "experiment": "batched_search",
                "arms": [
                    ["arm": "treatment", "runs": 4, "families": 2],
                    ["arm": "control", "runs": 3, "families": 2],
                ],
            ],
        ]
        json["overall_calls"] = [
            "runs_with_rounds": 2,
            "rounds": 10,
            "rounds_per_run": 5.0,
            "tokens_per_round": 100.0,
            "runs_with_first_call_context": 2,
            "median_first_call_context": 1_200.0,
            "runs_with_peak_context": 2,
            "median_peak_context": 8_000.0,
            "max_peak_context": 12_000,
            "runs_with_compactions_recorded": 2,
            "runs_compacted": 1,
        ]
        var tasks = try XCTUnwrap(json["tasks"] as? [[String: Any]])
        var task = tasks[0]
        task["calls"] = json["overall_calls"]
        var executions = try XCTUnwrap(task["executions"] as? [[String: Any]])
        var execution = executions[0]
        execution["experiment_arms"] = "{\"batched_search\":\"treatment\"}"
        execution["calls"] = json["overall_calls"]
        var runs = try XCTUnwrap(execution["runs"] as? [[String: Any]])
        var run = runs[0]
        run["peak_context_tokens"] = 12_000
        run["first_call_context_tokens"] = 1_200
        run["compactions"] = 1
        runs[0] = run
        execution["runs"] = runs
        executions[0] = execution
        task["executions"] = executions
        tasks[0] = task
        json["tasks"] = tasks

        let report = try XCTUnwrap(TokenUsageRowsReport.parse(json))
        XCTAssertEqual(report.observedExperiments.map(\.experiment), ["batched_search"])
        XCTAssertEqual(report.observedExperiments[0].arms.map(\.arm), ["treatment", "control"])
        XCTAssertEqual(report.overallCalls.roundsPerRun, 5.0)
        XCTAssertEqual(report.overallCalls.maxPeakContext, 12_000)
        XCTAssertEqual(report.overallCalls.runsCompacted, 1)

        let nodes = TokenUsageTree.build(report)
        let taskNode = try XCTUnwrap(nodes.first)
        XCTAssertEqual(taskNode.calls?.roundsPerRun, 5.0)
        let execNode = try XCTUnwrap(taskNode.children?.first { $0.kind == .execution })
        XCTAssertEqual(execNode.experimentArms, "{\"batched_search\":\"treatment\"}")
        let runNode = try XCTUnwrap(execNode.children?.first)
        XCTAssertEqual(runNode.peakContextTokens, 12_000)
        XCTAssertEqual(runNode.compactions, 1)
        XCTAssertEqual(runNode.experimentArms, "{\"batched_search\":\"treatment\"}")
        XCTAssertEqual(TokenUsageFormatter.experimentArms(runNode.experimentArms), "{\"batched_search\":\"treatment\"}")
    }

    func testMissingCallStatsDecodeAsEmpty() throws {
        let original = sampleReport(tasks: [sampleChainRoot()])
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        var json = try XCTUnwrap(JSONSerialization.jsonObject(with: encoder.encode(original)) as? [String: Any])
        json.removeValue(forKey: "overall_calls")
        json.removeValue(forKey: "observed_experiments")
        let report = try XCTUnwrap(TokenUsageRowsReport.parse(json))
        XCTAssertEqual(report.overallCalls, .empty)
        XCTAssertEqual(report.observedExperiments, [])
    }

    func testGroupedTreeCarriesEngineCallStatsOnTheGroupNode() throws {
        var group = sampleGroup(dimension: .experimentArm, value: "treatment", label: "treatment", tasks: [sampleChainRoot()])
        group.calls = CallStats(
            runsWithRounds: 2,
            rounds: 8,
            roundsPerRun: 4.0,
            tokensPerRound: 1_500.0,
            runsWithFirstCallContext: 2,
            medianFirstCallContext: 18_000.0,
            runsWithPeakContext: 2,
            medianPeakContext: 7_500.0,
            maxPeakContext: 9_000,
            runsWithCompactionsRecorded: 2,
            runsCompacted: 1
        )
        let report = sampleReport(tasks: [], groups: [group])
        let nodes = TokenUsageTree.build(report)
        XCTAssertEqual(nodes.map(\.name), ["treatment"])
        XCTAssertEqual(nodes[0].kindLabel, "Experiment arm")
        let calls = try XCTUnwrap(nodes[0].calls)
        XCTAssertEqual(calls.roundsPerRun, 4.0)
        XCTAssertEqual(calls.maxPeakContext, 9_000)
        XCTAssertEqual(TokenUsageFormatter.roundsPerRun(calls).text, "4.0/run")
        XCTAssertEqual(TokenUsageFormatter.tokensPerRound(calls).text, "1,500")
        XCTAssertEqual(TokenUsageFormatter.medianFirstCallContext(calls).text, "med 18,000")
        XCTAssertEqual(TokenUsageFormatter.medianPeakContext(calls).text, "med 7,500")
        XCTAssertEqual(TokenUsageFormatter.maxPeakContext(calls).text, "max 9,000")
        XCTAssertEqual(TokenUsageFormatter.compactedRuns(calls).text, "1/2")
    }

    func testCallStatSortingMatchesDisplayedValues() {
        // High total rounds (100) / low rounds per run (1.0), high raw compactions (2) / low fraction (2/10 = 0.2)
        var manyRuns = sampleGroup(dimension: .experimentArm, value: "control", label: "control", tasks: [sampleChainRoot()])
        manyRuns.calls = CallStats(
            runsWithRounds: 100,
            rounds: 100,
            roundsPerRun: 1.0,
            tokensPerRound: 3_000.0,
            runsWithFirstCallContext: 10,
            medianFirstCallContext: 25_000.0,
            runsWithPeakContext: 10,
            medianPeakContext: 40_000.0,
            maxPeakContext: 80_000,
            runsWithCompactionsRecorded: 10,
            runsCompacted: 2
        )
        // Low total rounds (20) / high rounds per run (10.0), low raw compactions (1) / high fraction (1/2 = 0.5)
        var fewRuns = sampleGroup(dimension: .experimentArm, value: "treatment", label: "treatment", tasks: [sampleChainRoot()])
        fewRuns.calls = CallStats(
            runsWithRounds: 2,
            rounds: 20,
            roundsPerRun: 10.0,
            tokensPerRound: 1_200.0,
            runsWithFirstCallContext: 2,
            medianFirstCallContext: 15_000.0,
            runsWithPeakContext: 2,
            medianPeakContext: 90_000.0,
            maxPeakContext: 120_000,
            runsWithCompactionsRecorded: 2,
            runsCompacted: 1
        )
        // Missing call stats sort below recorded values.
        let unrecorded = sampleGroup(dimension: .experimentArm, value: "not_recorded", label: "not_recorded", tasks: [sampleChainRoot()])

        let nodes = TokenUsageTree.build(sampleReport(tasks: [], groups: [manyRuns, fewRuns, unrecorded]))

        let byRoundsDesc = TokenUsageTree.sort(nodes, by: [KeyPathComparator(\.sortRounds, order: .reverse)])
        XCTAssertEqual(byRoundsDesc.map(\.name), ["treatment", "control", "not_recorded"])

        let byCompactDesc = TokenUsageTree.sort(nodes, by: [KeyPathComparator(\.sortCompactions, order: .reverse)])
        XCTAssertEqual(byCompactDesc.map(\.name), ["treatment", "control", "not_recorded"])

        let byTokensPerRoundDesc = TokenUsageTree.sort(nodes, by: [KeyPathComparator(\.sortTokensPerRound, order: .reverse)])
        XCTAssertEqual(byTokensPerRoundDesc.map(\.name), ["control", "treatment", "not_recorded"])

        let byFirstCtxDesc = TokenUsageTree.sort(nodes, by: [KeyPathComparator(\.sortFirstCallContext, order: .reverse)])
        XCTAssertEqual(byFirstCtxDesc.map(\.name), ["control", "treatment", "not_recorded"])

        let byMedPeakDesc = TokenUsageTree.sort(nodes, by: [KeyPathComparator(\.sortMedianPeakContext, order: .reverse)])
        XCTAssertEqual(byMedPeakDesc.map(\.name), ["treatment", "control", "not_recorded"])
    }

    func testExperimentSelectionReconcilesAndClearsArmFilterOnChange() {
        let alpha = UsageObservedExperiment(experiment: "alpha", arms: [])
        let beta = UsageObservedExperiment(experiment: "beta", arms: [])

        XCTAssertEqual(TokenUsageTree.reconciledExperiment(selected: "alpha", observed: [alpha, beta]), "alpha")
        XCTAssertNil(TokenUsageTree.reconciledExperiment(selected: "alpha", observed: [beta]))
        XCTAssertNil(TokenUsageTree.reconciledExperiment(selected: "alpha", observed: []))
        XCTAssertNil(TokenUsageTree.reconciledExperiment(selected: nil, observed: [alpha]))

        // Each tab's picker lists its own reply, and an empty list hides it.
        let rowsOnly = [alpha]
        let seriesOnly = [beta]
        XCTAssertEqual(
            TokenUsageTree.toolbarExperiments(overTime: false, rows: rowsOnly, series: seriesOnly), rowsOnly
        )
        XCTAssertEqual(
            TokenUsageTree.toolbarExperiments(overTime: true, rows: rowsOnly, series: seriesOnly), seriesOnly
        )
        XCTAssertTrue(TokenUsageTree.toolbarExperiments(overTime: true, rows: rowsOnly, series: []).isEmpty)
        // A selection the Over time reply no longer observes resets; one it still observes stays.
        XCTAssertNil(TokenUsageTree.reconciledExperiment(selected: "alpha", observed: seriesOnly))
        XCTAssertEqual(TokenUsageTree.reconciledExperiment(selected: "beta", observed: seriesOnly), "beta")

        let filters: [UsageDimension: Set<String>] = [
            .experimentArm: ["treatment"],
            .driver: ["claude"],
        ]
        let cleared = TokenUsageTree.filtersAfterExperimentChange(filters)
        XCTAssertNil(cleared[.experimentArm])
        XCTAssertEqual(cleared[.driver], ["claude"])
    }

    func testUngroupedTreeNestsRevisionsUnderTheRootAndTasklessUnderOverhead() {
        let root = sampleChainRoot()
        let report = sampleReport(tasks: [root], taskless: [sampleTasklessExecution()])
        let nodes = TokenUsageTree.build(report)
        XCTAssertEqual(nodes.map(\.kind), [.task, .tasklessHeader])
        XCTAssertEqual(nodes[0].name, "T12  Add dark mode (seed)")
        XCTAssertEqual(nodes[0].inclusive?.totalTokens, 70)
        XCTAssertEqual(nodes[0].measurement?.totalTokens, 40)
        let kinds = nodes[0].children?.map(\.kind) ?? []
        XCTAssertTrue(kinds.contains(.execution))
        XCTAssertTrue(kinds.contains(.revision))
        let revision = nodes[0].children?.first { $0.kind == .revision }
        XCTAssertEqual(revision?.name, "T13  Address review comments (seed)")
        XCTAssertEqual(nodes[1].name, TokenUsageTree.tasklessHeaderName)
        XCTAssertNil(nodes[1].totalTokens, "taskless header must not sum executions")
        XCTAssertEqual(nodes[1].children?.first?.name, "answer_agent")
    }

    func testGroupedTreeRestrictsEachGroupToItsOwnChildren() {
        let report = sampleReport(
            tasks: [],
            groups: [
                sampleGroup(dimension: .driver, value: "claude", label: "Claude", tasks: [sampleChainRoot()]),
                sampleGroup(dimension: .driver, value: "agy", label: "Antigravity", tasks: [sampleGrokLikeTask(id: "task_agy", driver: "agy")]),
            ]
        )
        let nodes = TokenUsageTree.build(report)
        XCTAssertEqual(nodes.map(\.name), ["Claude", "Antigravity"])
        XCTAssertEqual(nodes[0].kind, .group)
        XCTAssertEqual(nodes[0].children?.first?.kind, .task)
        XCTAssertEqual(nodes[1].name, "Antigravity")
    }

    func testAgy3pGroupUsesShareLabelWhenEngineLabelIsTheSlug() {
        let report = sampleReport(
            tasks: [],
            groups: [
                sampleGroup(
                    dimension: .driver,
                    value: "agy-3p",
                    label: "agy-3p",
                    tasks: [sampleGrokLikeTask(id: "task_agy3p", driver: "agy-3p")]
                ),
            ]
        )
        let nodes = TokenUsageTree.build(report)
        XCTAssertEqual(nodes.map(\.name), ["Antigravity (Claude)"])
        let execution = nodes[0].children?.first?.children?.first
        XCTAssertEqual(execution?.driver, "Antigravity (Claude)")
    }

    func testEndReasonDimensionDecodesAndBuildsHumanReadableGroupsWithOverlapCaveats() throws {
        var overlapTask = sampleGrokLikeTask(id: "task_ov", driver: "claude", name: "Overlapping work", total: 40)
        let overlapCaveat = UsageCaveat(code: "overlapping_execution", detail: "exec_peer")
        overlapTask.executions[0].runs[0].caveats = [overlapCaveat]
        let report = TokenUsageRowsReport(
            captureStartEpochS: 1,
            coverage: UsageCoverage(
                runsComplete: 2,
                runsPartial: 0,
                runsTotal: 2,
                runsUnmeasured: 0,
                runsZero: 0,
                byCaveat: [UsageCaveatCount(code: "overlapping_execution", runs: 2)],
                notes: [],
                runsPriceable: nil
            ),
            generatedAtEpochS: 100,
            overall: measurement(measured: 2, totalTokens: 80),
            runCap: 5_000,
            sinceEpochS: 1,
            spansCaptureBoundary: false,
            truncated: false,
            untilEpochS: 100,
            dimensionValues: [
                UsageDimensionValues(
                    dimension: .endReason,
                    values: [
                        UsageDimensionValue(value: "orphaned:stale_worker_reconcile", label: "Orphaned: stale worker reconcile", runs: 1),
                        UsageDimensionValue(value: "failed:declared_blocked", label: "Failed: declared blocked", runs: 1),
                    ]
                ),
            ],
            groupBy: [.endReason],
            groups: [
                sampleGroup(
                    dimension: .endReason,
                    value: "orphaned:stale_worker_reconcile",
                    label: "Orphaned: stale worker reconcile",
                    tasks: [overlapTask]
                ),
                sampleGroup(
                    dimension: .endReason,
                    value: "failed:declared_blocked",
                    label: "Failed: declared blocked",
                    tasks: [sampleGrokLikeTask(id: "task_blk", driver: "claude", name: "Blocked work", total: 40)]
                ),
            ],
            pricingGaps: [],
            taskless: [],
            tasks: []
        )

        // Round-trip through JSON to exercise custom Decodable handling for `end_reason`.
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        let decoded = try XCTUnwrap(TokenUsageRowsReport.parse(data: encoder.encode(report)))
        XCTAssertEqual(decoded.groupBy, [.endReason])
        XCTAssertEqual(decoded.dimensionValues.map(\.dimension), [.endReason])

        let nodes = TokenUsageTree.build(decoded)
        XCTAssertEqual(nodes.map(\.name), ["Orphaned: stale worker reconcile", "Failed: declared blocked"])
        XCTAssertEqual(nodes.map(\.kindLabel), ["End reason", "End reason"])

        let execNode = try XCTUnwrap(nodes[0].children?.first?.children?.first)
        let runNode = try XCTUnwrap(execNode.children?.first)
        XCTAssertEqual(execNode.caveats, [overlapCaveat])
        XCTAssertEqual(runNode.caveats, [overlapCaveat])
        XCTAssertEqual(
            TokenUsageFormatter.overlappingExecutionFooterSentence(for: decoded.coverage),
            "2 runs belonged to implementation executions whose active intervals overlapped another live implementation execution on the same work item."
        )
    }

    func testSortingAppliesWithinEachSiblingSet() {
        let a = sampleGrokLikeTask(id: "task_a", driver: "claude", name: "Alpha", total: 10)
        let b = sampleGrokLikeTask(id: "task_b", driver: "claude", name: "Beta", total: 50)
        let report = sampleReport(tasks: [a, b])
        let unsorted = TokenUsageTree.build(report)
        let sorted = TokenUsageTree.sort(unsorted, by: [KeyPathComparator(\.sortTotal, order: .reverse)])
        XCTAssertEqual(sorted.map(\.name), ["T50  Beta", "T10  Alpha"])
        let children = sorted[0].children ?? []
        XCTAssertFalse(children.isEmpty)
    }

    func testDimensionValuesPassThroughAllFiveDrivers() {
        let values = UsageDimensionValues(
            dimension: .driver,
            values: [
                UsageDimensionValue(value: "claude", label: "Claude", runs: 8),
                UsageDimensionValue(value: "codex", label: "Codex", runs: 3),
                UsageDimensionValue(value: "grok", label: "Grok", runs: 1),
                UsageDimensionValue(value: "agy", label: "Antigravity", runs: 1),
                UsageDimensionValue(value: "agy-3p", label: "agy-3p", runs: 1),
            ]
        )
        XCTAssertEqual(values.values.map(\.value), ["claude", "codex", "grok", "agy", "agy-3p"])
        XCTAssertEqual(Set(values.values.map { TokenUsageFormatter.driverLabel($0.value) }), [
            "Claude", "Codex", "Grok", "Antigravity", "Antigravity (Claude)",
        ])
        XCTAssertEqual(
            TokenUsageFormatter.driverGroupLabel(value: "agy-3p", engineLabel: "agy-3p"),
            "Antigravity (Claude)"
        )
    }

    func testParseKeepsNullTokenClassesAndUsageUnavailable() throws {
        let json = """
        {
          "capture_start_epoch_s": 1785144180,
          "coverage": {
            "runs_complete": 1,
            "runs_partial": 1,
            "runs_total": 3,
            "runs_unmeasured": 1,
            "runs_zero": 0,
            "by_caveat": [],
            "notes": []
          },
          "generated_at_epoch_s": 1790000000,
          "overall": {
            "usage_unavailable": ["No provider token usage observed"],
            "tokens_partial": true,
            "agent_active_ms": 1000,
            "cache_creation_tokens": null,
            "cache_read_tokens": 24576,
            "estimated_usd_partial": false,
            "input_tokens": 2486,
            "output_tokens": 115,
            "runs_measured": 2,
            "runs_total": 3,
            "runs_unmeasured": 1,
            "runs_zero": 0,
            "total_tokens": 27177
          },
          "run_cap": 5000,
          "since_epoch_s": 1,
          "spans_capture_boundary": false,
          "truncated": false,
          "until_epoch_s": 2,
          "dimension_values": [
            {
              "dimension": "driver",
              "values": [
                {"value": "claude", "label": "Claude", "runs": 1},
                {"value": "agy", "label": "Antigravity", "runs": 1}
              ]
            }
          ],
          "group_by": [],
          "groups": [],
          "pricing_gaps": [],
          "taskless": [],
          "tasks": [
            {
              "task_id": "task_e",
              "chain_root_id": "task_e",
              "direct": {
                "usage_unavailable": [],
                "tokens_partial": true,
                "agent_active_ms": 0,
                "cache_creation_tokens": null,
                "cache_read_tokens": 24576,
                "estimated_usd_partial": true,
                "input_tokens": 2486,
                "output_tokens": 115,
                "runs_measured": 1,
                "runs_total": 1,
                "runs_unmeasured": 0,
                "runs_zero": 0,
                "total_tokens": 27177
              },
              "is_chain_root": true,
              "kind": "chore",
              "name": "Document the sync API (seed)",
              "product_id": "prod",
              "runs_outside_window": 0,
              "status": "done",
              "by_spend_class": [],
              "executions": [
                {
                  "execution_id": "exec_e",
                  "work_item_id": "task_e",
                  "created_at_epoch_s": 10,
                  "driver_source": "launch_tuple",
                  "kind": "chore_implementation",
                  "measurement": {
                    "usage_unavailable": [],
                    "tokens_partial": true,
                    "agent_active_ms": 0,
                    "cache_creation_tokens": null,
                    "cache_read_tokens": 24576,
                    "estimated_usd_partial": true,
                    "input_tokens": 2486,
                    "output_tokens": 115,
                    "runs_measured": 1,
                    "runs_total": 1,
                    "runs_unmeasured": 0,
                    "runs_zero": 0,
                    "total_tokens": 27177
                  },
                  "spend_class": "implementation",
                  "status": "completed",
                  "runs": [
                    {
                      "run_id": "run_e",
                      "coverage": "partial",
                      "created_at_epoch_s": 10,
                      "host_id": "local",
                      "input_convention": "net",
                      "status": "completed",
                      "caveats": [
                        {"code": "tokens_partial", "detail": "cache_creation"},
                        {"code": "subscription_estimate", "detail": "API-equivalent estimate (subscription driver)"},
                        {"code": "unreported_cache_write", "detail": "cache writes were not reported by the provider"}
                      ],
                      "models": [{"model": "grok-4.5-build", "tokens": {
                        "input": 2486, "output": 115, "cache_creation": null,
                        "cache_creation_5m": null, "cache_creation_1h": null, "cache_read": 24576
                      }}],
                      "tokens": {
                        "input": 2486, "output": 115, "cache_creation": null,
                        "cache_creation_5m": null, "cache_creation_1h": null, "cache_read": 24576
                      },
                      "agent_active_ms": null,
                      "finished_at_epoch_s": 11,
                      "model_observed": "grok-4.5-build",
                      "rounds": 2,
                      "started_at_epoch_s": 10,
                      "total_tokens": 27177,
                      "usage_unavailable": null,
                      "estimated_usd": 0.02,
                      "unpriceable_cause": null
                    }
                  ],
                  "driver": "grok",
                  "effort_launched": "high",
                  "finished_at_epoch_s": 11,
                  "host_id": "local",
                  "model_launched": "grok-4.5-build",
                  "pr_url": null,
                  "started_at_epoch_s": 10
                }
              ],
              "revisions": [],
              "completed_at_epoch_s": 11,
              "effort_current": "high",
              "inclusive": null,
              "pr_url": null,
              "project_id": null,
              "reasoning_current": "standard",
              "short_id": 108
            }
          ]
        }
        """.data(using: .utf8)!
        let report = try XCTUnwrap(TokenUsageRowsReport.parse(data: json))
        XCTAssertNil(report.overall.cacheCreationTokens)
        XCTAssertEqual(report.overall.inputTokens, 2486)
        let nodes = TokenUsageTree.build(report)
        let run = try XCTUnwrap(
            TokenUsageTree.firstNode(in: nodes, where: { $0.kind == .run })
        )
        XCTAssertEqual(run.coverage, .partial)
        XCTAssertNil(run.cacheCreationTokens)
        XCTAssertEqual(run.inputTokens, 2486)
        XCTAssertNil(run.unpriceableCause)
        XCTAssertEqual(run.estimatedUsd, 0.02)
        XCTAssertTrue(run.caveats.contains(where: { $0.code == "subscription_estimate" }))
        XCTAssertEqual(run.driver, "Grok")
        let drivers = report.dimensionValues.first { $0.dimension == .driver }?.values.map(\.value) ?? []
        XCTAssertTrue(drivers.contains("agy"))
    }

    func testMixesInputConventionsWhenGrossAndNetShareTheTree() {
        let claude = sampleGrokLikeTask(id: "t1", driver: "claude", total: 10)
        let codex = sampleCodexTask()
        let nodes = TokenUsageTree.build(sampleReport(tasks: [claude, codex]))
        XCTAssertTrue(TokenUsageTree.mixesInputConventions(nodes))
    }

    func testCodexOnlyNodesSetContainsGrossWithoutMixingAndMixedNodesMixConventions() throws {
        let codex = sampleCodexTask()
        let codexGroup = sampleGroup(dimension: .driver, value: "codex", label: "Codex", tasks: [codex])
        let groupedNodes = TokenUsageTree.build(sampleReport(tasks: [], groups: [codexGroup]))
        let group = try XCTUnwrap(groupedNodes.first)
        let task = try XCTUnwrap(group.children?.first)
        let execution = try XCTUnwrap(task.children?.first)
        let run = try XCTUnwrap(execution.children?.first)

        XCTAssertTrue(run.containsGross)
        XCTAssertTrue(execution.containsGross)
        XCTAssertTrue(task.containsGross)
        XCTAssertTrue(group.containsGross)
        XCTAssertTrue(TokenUsageTree.containsGrossInput(groupedNodes))
        XCTAssertFalse(TokenUsageTree.mixesInputConventions(groupedNodes))

        let claude = sampleGrokLikeTask(id: "t_claude", driver: "claude", total: 10)
        let mixedGroup = sampleGroup(dimension: .project, value: "proj", label: "Proj", tasks: [claude, codex])
        let mixedNodes = TokenUsageTree.build(sampleReport(tasks: [], groups: [mixedGroup]))
        let mixed = try XCTUnwrap(mixedNodes.first)
        XCTAssertTrue(mixed.containsGross)
        XCTAssertTrue(TokenUsageTree.containsGrossInput(mixedNodes))
        XCTAssertTrue(TokenUsageTree.mixesInputConventions(mixedNodes))
    }

    func testSubscriptionEstimateDoesNotBubbleAsUnpriceableCause() throws {
        var grokTask = sampleGrokLikeTask(id: "t_grok", driver: "grok", name: "Grok work", total: 20)
        grokTask.executions[0].runs[0].estimatedUsd = 0.04
        grokTask.executions[0].runs[0].caveats = [
            UsageCaveat(code: "subscription_estimate", detail: "API-equivalent estimate (subscription driver)")
        ]
        grokTask.direct.estimatedUsd = 0.04
        grokTask.direct.subscriptionEstimatedUsd = 0.04
        var grokGroup = sampleGroup(dimension: .driver, value: "grok", label: "Grok", tasks: [grokTask])
        grokGroup.measurement.estimatedUsd = 0.04
        grokGroup.measurement.subscriptionEstimatedUsd = 0.04
        let grokNodes = TokenUsageTree.build(sampleReport(tasks: [], groups: [grokGroup]))
        let group = try XCTUnwrap(grokNodes.first)
        let task = try XCTUnwrap(group.children?.first)
        let execution = try XCTUnwrap(task.children?.first)

        XCTAssertNil(execution.unpriceableCause)
        XCTAssertNil(task.unpriceableCause)
        XCTAssertNil(group.unpriceableCause)
        let run = try XCTUnwrap(execution.children?.first)
        for node in [task, run] {
            XCTAssertEqual(
                TokenUsageFormatter.usd(node: node)?.display,
                "est. $0.04 (of which $0.04 API-equivalent for subscription drivers)"
            )
        }
        XCTAssertEqual(
            TokenUsageFormatter.usd(measurement: grokGroup.measurement)?.display,
            TokenUsageFormatter.usd(node: group)?.display
        )
        let formatted = TokenUsageFormatter.usd(node: group)
        XCTAssertEqual(
            formatted?.display,
            "est. $0.04 (of which $0.04 API-equivalent for subscription drivers)"
        )
    }

    func testAllPreCaptureAggregateSetsDominantCaveat() throws {
        var unmeasured = CostMeasurement.empty
        unmeasured.runsTotal = 1
        unmeasured.runsUnmeasured = 1
        let preRun = RunUsageRow(
            runId: "run-pre",
            coverage: .unmeasured,
            createdAtEpochS: 10,
            hostId: "local",
            inputConvention: .unknown,
            status: "completed",
            caveats: [
                UsageCaveat(code: "driver_not_recorded", detail: nil),
                UsageCaveat(code: "pre_capture", detail: nil),
            ],
            models: [],
            tokens: nil,
            agentActiveMs: nil,
            finishedAtEpochS: 11,
            modelObserved: nil,
            rounds: nil,
            startedAtEpochS: 10,
            totalTokens: nil,
            usageUnavailable: nil,
            estimatedUsd: nil,
            unpriceableCause: nil
        )
        let exec = ExecutionUsageNode(
            executionId: "exec-pre",
            workItemId: "task-pre",
            createdAtEpochS: 10,
            driverSource: .unknown,
            kind: "chore_implementation",
            measurement: unmeasured,
            spendClass: .implementation,
            status: "completed",
            runs: [preRun],
            driver: nil,
            effortLaunched: nil,
            finishedAtEpochS: 11,
            hostId: "local",
            modelLaunched: nil,
            prUrl: nil,
            startedAtEpochS: 10
        )
        let task = TaskUsageNode(
            taskId: "task-pre",
            chainRootId: "task-pre",
            direct: unmeasured,
            isChainRoot: true,
            kind: "chore",
            name: "Pre-capture task",
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [exec],
            revisions: [],
            completedAtEpochS: 11,
            effortCurrent: nil,
            inclusive: nil,
            prUrl: nil,
            projectId: nil,
            reasoningCurrent: nil,
            shortId: 4
        )
        let nodes = TokenUsageTree.build(sampleReport(tasks: [task]))
        let taskNode = try XCTUnwrap(nodes.first)
        let execNode = try XCTUnwrap(taskNode.children?.first)
        XCTAssertEqual(execNode.dominantCaveat, "pre_capture")
        XCTAssertEqual(taskNode.dominantCaveat, "pre_capture")
        XCTAssertEqual(
            TokenUsageFormatter.measurementTotal(unmeasured, dominantCaveat: taskNode.dominantCaveat).display,
            "— not instrumented"
        )
        XCTAssertEqual(
            TokenUsageFormatter.measurementClass(nil, measurement: unmeasured, dominantCaveat: taskNode.dominantCaveat).display,
            "— not instrumented"
        )
    }

    func testExecutionReasoningUsesLaunchValueInsteadOfTaskCurrent() throws {
        var root = sampleChainRoot()
        root.reasoningCurrent = "standard"
        root.executions[0].reasoningLaunched = "investigation"
        let nodes = TokenUsageTree.build(sampleReport(tasks: [root]))
        let taskNode = try XCTUnwrap(nodes.first)
        let execNode = try XCTUnwrap(taskNode.children?.first { $0.kind == .execution })
        XCTAssertEqual(execNode.reasoning, "investigation")
        XCTAssertEqual(taskNode.reasoning, "standard")
    }

    func testSessionStateRejectsUntaggedErrorsAndClearsPendingOnTimeout() {
        var state = TokenUsageSessionState()
        let gen = state.beginRequest(requestId: "req-1")
        XCTAssertEqual(gen, 1)
        XCTAssertTrue(state.loading)
        XCTAssertEqual(state.pendingRequestId, "req-1")

        // Untagged app error must not be claimed by Token Usage.
        XCTAssertFalse(state.receiveError(message: "unrelated decode error", requestId: nil))
        XCTAssertTrue(state.loading)
        XCTAssertNil(state.error)
        XCTAssertEqual(state.pendingRequestId, "req-1")

        // Error tagged for a different request must not be claimed either.
        XCTAssertFalse(state.receiveError(message: "other rpc error", requestId: "req-other"))
        XCTAssertEqual(state.pendingRequestId, "req-1")

        // Timeout clears both loading and pendingRequestId.
        XCTAssertTrue(state.failOnTimeout(generation: 1))
        XCTAssertFalse(state.loading)
        XCTAssertNil(state.pendingRequestId)
        XCTAssertEqual(state.error, "The engine did not answer in time.")

        // Encode failure (nil requestId) surfaces inline without leaving a pending id.
        XCTAssertNil(state.beginRequest(requestId: nil))
        XCTAssertFalse(state.loading)
        XCTAssertNil(state.pendingRequestId)
        XCTAssertNil(state.expectedRequestId)
        XCTAssertNotNil(state.error)
    }

    func testSessionStateRejectsSupersededAndMissingIdReplies() {
        var state = TokenUsageSessionState()
        let reportA = sampleReport(tasks: [sampleGrokLikeTask(id: "a", driver: "claude", name: "A", total: 10)])
        let reportB = sampleReport(tasks: [sampleGrokLikeTask(id: "b", driver: "claude", name: "B", total: 20)])

        _ = state.beginRequest(requestId: "req-A")
        _ = state.beginRequest(requestId: "req-B")

        // Missing requestId is rejected.
        XCTAssertFalse(state.receiveRows(reportA, requestId: nil))
        XCTAssertNil(state.report)

        // Newer reply B settles normally.
        XCTAssertTrue(state.receiveRows(reportB, requestId: "req-B"))
        XCTAssertEqual(state.report, reportB)
        XCTAssertNil(state.pendingRequestId)
        XCTAssertEqual(state.expectedRequestId, "req-B")

        // Late reply A arriving after B settled is still rejected.
        XCTAssertFalse(state.receiveRows(reportA, requestId: "req-A"))
        XCTAssertEqual(state.report, reportB)

        // Late reply A arriving after a newer request errored cannot clear the error.
        _ = state.beginRequest(requestId: "req-C")
        XCTAssertTrue(state.receiveError(message: "engine busy", requestId: "req-C"))
        XCTAssertEqual(state.error, "engine busy")
        XCTAssertFalse(state.receiveRows(reportA, requestId: "req-A"))
        XCTAssertEqual(state.error, "engine busy")

        // In-flight reply arriving during debounce after invalidatePending() is rejected.
        _ = state.beginRequest(requestId: "req-D")
        state.invalidatePending()
        XCTAssertFalse(state.receiveRows(reportA, requestId: "req-D"))
    }

    func testFooterNotesPreservesPricingGapsNoteSentByEngine() {
        // Engine tests in engine/usage-report own the guarantee that priced
        // subscription estimates neither set estimated_usd_partial nor emit
        // pricing_gaps; the app footer must faithfully render whatever
        // pricing_gaps note the engine sends while dropping capture_started
        // when the capture-boundary banner is shown.
        var report = sampleReport(tasks: [])
        report.spansCaptureBoundary = true
        report.pricingGaps = ["unknown-model"]
        report.coverage.notes = [
            UsageNote(code: "capture_started", detail: "epoch 1785144180"),
            UsageNote(code: "pricing_gaps", detail: "unknown-model"),
        ]
        let notes = TokenUsageFormatter.footerNotes(for: report)
        XCTAssertEqual(notes.map(\.code), ["pricing_gaps"])
        XCTAssertEqual(notes.first?.detail, "unknown-model")
    }

    func testInclusiveMetadataCapturesGrossRevisionOnNetInputRoot() throws {
        let codexRevision = TaskUsageNode(
            taskId: "task_codex_rev",
            chainRootId: "task_net_root",
            direct: measurement(measured: 1, totalTokens: 95_000),
            isChainRoot: false,
            kind: "revision",
            name: "Codex revision",
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [sampleExecution(id: "exec_codex_rev", driver: "codex", total: 95_000)],
            revisions: [],
            completedAtEpochS: 20,
            effortCurrent: "high",
            inclusive: nil,
            prUrl: nil,
            projectId: "proj",
            reasoningCurrent: "high",
            shortId: 21
        )
        let netRoot = TaskUsageNode(
            taskId: "task_net_root",
            chainRootId: "task_net_root",
            direct: measurement(measured: 1, totalTokens: 40_000),
            isChainRoot: true,
            kind: "chore",
            name: "Claude root with Codex revision",
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [sampleExecution(id: "exec_net_root", driver: "claude", total: 40_000)],
            revisions: [codexRevision],
            completedAtEpochS: 20,
            effortCurrent: "medium",
            inclusive: measurement(measured: 2, totalTokens: 135_000),
            prUrl: nil,
            projectId: "proj",
            reasoningCurrent: "standard",
            shortId: 20
        )

        let rootNode = try XCTUnwrap(TokenUsageTree.build(sampleReport(tasks: [netRoot])).first)
        XCTAssertFalse(rootNode.containsGross)
        XCTAssertTrue(rootNode.inclusiveContainsGross)
        XCTAssertEqual(
            TokenUsageFormatter.measurementTotal(
                rootNode.measurement!,
                containsGross: rootNode.containsGross,
                dominantCaveat: rootNode.dominantCaveat
            ).display,
            "40,000"
        )
        XCTAssertEqual(
            TokenUsageFormatter.measurementTotal(
                rootNode.inclusive!,
                containsGross: rootNode.inclusiveContainsGross,
                dominantCaveat: rootNode.inclusiveDominantCaveat
            ).display,
            "135,000 gross"
        )
    }

    func testInclusiveMetadataCapturesPreCaptureDominantCaveatOnEmptyRoot() throws {
        var unmeasured = CostMeasurement.empty
        unmeasured.runsTotal = 1
        unmeasured.runsUnmeasured = 1
        let preRun = RunUsageRow(
            runId: "run-pre-rev",
            coverage: .unmeasured,
            createdAtEpochS: 10,
            hostId: "local",
            inputConvention: .unknown,
            status: "completed",
            caveats: [
                UsageCaveat(code: "driver_not_recorded", detail: nil),
                UsageCaveat(code: "pre_capture", detail: nil),
            ],
            models: [],
            tokens: nil,
            agentActiveMs: nil,
            finishedAtEpochS: 11,
            modelObserved: nil,
            rounds: nil,
            startedAtEpochS: 10,
            totalTokens: nil,
            usageUnavailable: nil,
            estimatedUsd: nil,
            unpriceableCause: nil
        )
        let preExec = ExecutionUsageNode(
            executionId: "exec-pre-rev",
            workItemId: "task-pre-rev",
            createdAtEpochS: 10,
            driverSource: .unknown,
            kind: "revision_implementation",
            measurement: unmeasured,
            spendClass: .implementation,
            status: "completed",
            runs: [preRun],
            driver: nil,
            effortLaunched: nil,
            finishedAtEpochS: 11,
            hostId: "local",
            modelLaunched: nil,
            prUrl: nil,
            startedAtEpochS: 10
        )
        let preRevision = TaskUsageNode(
            taskId: "task-pre-rev",
            chainRootId: "task-empty-root",
            direct: unmeasured,
            isChainRoot: false,
            kind: "revision",
            name: "Pre-capture revision",
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [preExec],
            revisions: [],
            completedAtEpochS: 11,
            effortCurrent: nil,
            inclusive: nil,
            prUrl: nil,
            projectId: "proj",
            reasoningCurrent: nil,
            shortId: 23
        )
        let emptyRoot = TaskUsageNode(
            taskId: "task-empty-root",
            chainRootId: "task-empty-root",
            direct: CostMeasurement.empty,
            isChainRoot: true,
            kind: "chore",
            name: "Empty root with pre-capture revision",
            productId: "prod",
            runsOutsideWindow: 1,
            status: "done",
            bySpendClass: [],
            executions: [],
            revisions: [preRevision],
            completedAtEpochS: 10,
            effortCurrent: nil,
            inclusive: unmeasured,
            prUrl: nil,
            projectId: "proj",
            reasoningCurrent: nil,
            shortId: 22
        )

        let rootNode = try XCTUnwrap(TokenUsageTree.build(sampleReport(tasks: [emptyRoot])).first)
        XCTAssertNil(rootNode.dominantCaveat)
        XCTAssertEqual(rootNode.inclusiveDominantCaveat, "pre_capture")
        XCTAssertEqual(
            TokenUsageFormatter.measurementTotal(
                rootNode.measurement!,
                containsGross: rootNode.containsGross,
                dominantCaveat: rootNode.dominantCaveat
            ).display,
            "— no runs"
        )
        XCTAssertEqual(
            TokenUsageFormatter.measurementTotal(
                rootNode.inclusive!,
                containsGross: rootNode.inclusiveContainsGross,
                dominantCaveat: rootNode.inclusiveDominantCaveat
            ).display,
            "— not instrumented"
        )
    }

    func testChainRootWithNoOwnRunsDoesNotInheritRevisionCaveatOrUnpriceableCause() throws {
        var revExec = sampleExecution(id: "exec_rev", driver: "claude", total: 30)
        revExec.runs[0].caveats = [UsageCaveat(code: "subagents_excluded", detail: nil)]
        let claudeRevision = TaskUsageNode(
            taskId: "task_rev",
            chainRootId: "task_root",
            direct: measurement(measured: 1, totalTokens: 30),
            isChainRoot: false,
            kind: "revision",
            name: "Revision with Claude run",
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [revExec],
            revisions: [],
            completedAtEpochS: 20,
            effortCurrent: "medium",
            inclusive: nil,
            prUrl: nil,
            projectId: "proj",
            reasoningCurrent: "standard",
            shortId: 13
        )
        let rootWithNoRuns = TaskUsageNode(
            taskId: "task_root",
            chainRootId: "task_root",
            direct: CostMeasurement.empty,
            isChainRoot: true,
            kind: "chore",
            name: "Root ran last week",
            productId: "prod",
            runsOutsideWindow: 2,
            status: "done",
            bySpendClass: [],
            executions: [],
            revisions: [claudeRevision],
            completedAtEpochS: 10,
            effortCurrent: "large",
            inclusive: measurement(measured: 1, totalTokens: 30),
            prUrl: nil,
            projectId: "proj",
            reasoningCurrent: "standard",
            shortId: 12
        )
        let nodes = TokenUsageTree.build(sampleReport(tasks: [rootWithNoRuns]))
        let rootNode = try XCTUnwrap(nodes.first)
        XCTAssertNil(rootNode.dominantCaveat)
        XCTAssertNil(rootNode.unpriceableCause)
        XCTAssertEqual(
            TokenUsageFormatter.measurementTotal(rootNode.measurement!, dominantCaveat: rootNode.dominantCaveat).display,
            "— no runs"
        )
        XCTAssertEqual(
            TokenUsageFormatter.measurementClass(nil, measurement: rootNode.measurement!, dominantCaveat: rootNode.dominantCaveat).display,
            "— no runs"
        )

        // Root with own priced Grok run and a priced Claude revision does not
        // invent an unpriceable cause for its direct USD cell.
        var grokExec = sampleExecution(id: "exec_grok_root", driver: "grok", total: 15)
        grokExec.runs[0].estimatedUsd = 0.03
        grokExec.runs[0].caveats = [
            UsageCaveat(code: "subscription_estimate", detail: "API-equivalent estimate (subscription driver)")
        ]
        var grokDirect = measurement(measured: 1, totalTokens: 15)
        grokDirect.estimatedUsd = 0.03
        grokDirect.subscriptionEstimatedUsd = 0.03
        let grokRootWithClaudeRev = TaskUsageNode(
            taskId: "task_grok_root",
            chainRootId: "task_grok_root",
            direct: grokDirect,
            isChainRoot: true,
            kind: "chore",
            name: "Grok root with Claude revision",
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [grokExec],
            revisions: [claudeRevision],
            completedAtEpochS: 20,
            effortCurrent: "medium",
            inclusive: measurement(measured: 2, totalTokens: 45),
            prUrl: nil,
            projectId: "proj",
            reasoningCurrent: "standard",
            shortId: 14
        )
        let grokRootNode = try XCTUnwrap(TokenUsageTree.build(sampleReport(tasks: [grokRootWithClaudeRev])).first)
        XCTAssertNil(grokRootNode.unpriceableCause)
        XCTAssertEqual(
            TokenUsageFormatter.usd(node: grokRootNode)?.display,
            "est. $0.03 (of which $0.03 API-equivalent for subscription drivers)"
        )
    }

    func testSyntheticModelIsKeptWithWarningFlagAndLaunchedModel() throws {
        var exec = sampleExecution(id: "exec_synth", driver: "claude", total: 100)
        exec.modelLaunched = "opus"
        exec.runs = [
            sampleRun(id: "run_synth", coverage: .measured, total: 100, convention: .net, model: "<synthetic>"),
        ]
        let task = TaskUsageNode(
            taskId: "task_synth",
            chainRootId: "task_synth",
            direct: measurement(measured: 1, totalTokens: 100),
            isChainRoot: true,
            kind: "chore",
            name: "Synthetic model task",
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [exec],
            revisions: [],
            completedAtEpochS: 20,
            effortCurrent: "medium",
            inclusive: nil,
            prUrl: nil,
            projectId: nil,
            reasoningCurrent: "standard",
            shortId: 99
        )
        let nodes = TokenUsageTree.build(sampleReport(tasks: [task]))
        let execNode = try XCTUnwrap(nodes.first?.children?.first)
        let runNode = try XCTUnwrap(execNode.children?.first)

        XCTAssertEqual(runNode.model, "<synthetic>")
        XCTAssertTrue(runNode.modelIsSynthetic)
        XCTAssertEqual(runNode.launchedModel, "opus")

        XCTAssertEqual(execNode.model, "<synthetic>")
        XCTAssertTrue(execNode.modelIsSynthetic)
        XCTAssertEqual(execNode.launchedModel, "opus")
    }

    @MainActor
    func testDisconnectedTokenUsageRequestsAreNotQueuedAndReconnectSendsFreshRequest() async {
        let query1 = TokenUsageQuery(
            sinceEpochS: 100, untilEpochS: 200,
            filters: [], groupBy: [], rollUpRevisions: true, estimateUsd: false
        )
        let query2 = TokenUsageQuery(
            sinceEpochS: 160, untilEpochS: 260,
            filters: [], groupBy: [], rollUpRevisions: true, estimateUsd: false
        )

        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var events: [EngineEvent] = []
        client.onEvent = { events.append($0) }

        XCTAssertNil(client.sendGetTokenUsageRows(query1))
        XCTAssertNil(client.sendGetTokenUsageRows(query2))
        XCTAssertEqual(client.queuedReadCountForTesting, 0, "token usage reads must not queue while disconnected")
        try? await Task.sleep(nanoseconds: 100_000_000)
        XCTAssertTrue(events.isEmpty, "skipped disconnected token usage reads must not emit .notConnected")

        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.isConnected = false
        model.requestTokenUsage(query1)
        XCTAssertFalse(model.tokenUsage.loading)
        XCTAssertNil(model.tokenUsage.pendingRequestId)
        XCTAssertNil(model.tokenUsage.error)
        XCTAssertEqual(model.engine.queuedReadCountForTesting, 0)

        model.engine.simulateConnectedForTesting = true
        model.isConnected = true
        model.requestTokenUsage(query2)
        XCTAssertTrue(model.tokenUsage.loading)
        XCTAssertNotNil(model.tokenUsage.pendingRequestId)
        XCTAssertNil(model.tokenUsage.error)
    }

    func testCoordinatorSessionsRenderAsTopLevelRowSeparateFromEngineOverhead() throws {
        var coordExec = sampleExecution(
            id: "coord_sess_abcd1234-5678-90ab-cdef-1234567890ab",
            driver: "claude",
            total: 120_000,
            kind: TokenUsageTree.coordinatorKind
        )
        coordExec.spendClass = .overhead
        coordExec.status = "active"
        coordExec.displayLabel = "Coordinator session abcd1234"
        coordExec.runs = [
            sampleRun(
                id: "coord_run_1",
                coverage: .measured,
                total: 100_000,
                convention: .net,
                model: "claude-opus-5-5"
            ),
            sampleRun(
                id: "coord_run_2",
                coverage: .measured,
                total: 20_000,
                convention: .net,
                model: "claude-haiku-5-5"
            ),
        ]
        let coordMeasurement = measurement(measured: 2, totalTokens: 120_000)
        var report = sampleReport(
            tasks: [sampleChainRoot()],
            taskless: [coordExec, sampleTasklessExecution()]
        )
        report.coordinatorMeasurement = coordMeasurement

        let nodes = TokenUsageTree.build(report)
        XCTAssertEqual(nodes.map(\.kind), [.coordinator, .task, .tasklessHeader])
        let coordNode = try XCTUnwrap(nodes.first)
        XCTAssertEqual(coordNode.name, "Coordinator")
        XCTAssertEqual(coordNode.kindLabel, "coordinator")
        XCTAssertEqual(coordNode.driver, "Claude")
        XCTAssertEqual(coordNode.status, "active")
        XCTAssertEqual(coordNode.totalTokens, 120_000)
        XCTAssertEqual(coordNode.children?.count, 1)
        XCTAssertEqual(coordNode.children?.first?.name, "Coordinator session abcd1234")
        XCTAssertEqual(coordNode.children?.first?.model, "mixed")
        XCTAssertEqual(nodes[2].children?.map(\.name), ["answer_agent"])
    }

    func testBackgroundCoordinatorSessionsRenderAsADistinctTopLevelRow() throws {
        var coordExec = sampleExecution(
            id: "coord_sess_abcd1234-5678-90ab-cdef-1234567890ab",
            driver: "claude",
            total: 120_000,
            kind: TokenUsageTree.coordinatorKind
        )
        coordExec.spendClass = .overhead
        coordExec.displayLabel = "Coordinator session abcd1234"
        var bgExec = sampleExecution(
            id: "bg_coord_sess_bbbbbbbb-5678-90ab-cdef-1234567890ab",
            driver: "claude",
            total: 48,
            kind: TokenUsageTree.bgCoordinatorKind
        )
        bgExec.spendClass = .overhead
        bgExec.displayLabel = "Background coordinator session bbbbbbbb"
        var bgSlice = sampleRun(
            id: "bg_coord_run_1",
            coverage: .measured,
            total: 48,
            convention: .net,
            model: "claude-opus-5-5"
        )
        bgSlice.inboundTurns = 3
        bgExec.runs = [bgSlice]
        bgExec.coordinatorContext = CoordinatorContextSummary(
            peakContextTokens: 40,
            compactions: 1,
            inboundTurns: 3,
            sessions: 1
        )
        var report = sampleReport(
            tasks: [sampleChainRoot()],
            taskless: [coordExec, bgExec, sampleTasklessExecution()]
        )
        report.coordinatorMeasurement = measurement(measured: 1, totalTokens: 120_000)
        report.bgCoordinatorMeasurement = measurement(measured: 1, totalTokens: 48)
        report.bgCoordinatorContext = CoordinatorContextSummary(
            peakContextTokens: 40,
            compactions: 1,
            inboundTurns: 3,
            sessions: 1
        )

        let nodes = TokenUsageTree.build(report)
        XCTAssertEqual(nodes.map(\.kind), [.coordinator, .coordinator, .task, .tasklessHeader])
        XCTAssertEqual(nodes[0].name, "Coordinator")
        let bgNode = nodes[1]
        XCTAssertEqual(bgNode.name, "Background Coordinator")
        XCTAssertEqual(bgNode.kindLabel, TokenUsageTree.bgCoordinatorKind)
        XCTAssertEqual(bgNode.totalTokens, 48)
        XCTAssertEqual(bgNode.coordinatorContext?.inboundTurns, 3)
        XCTAssertEqual(bgNode.coordinatorContext?.usageKind, TokenUsageTree.bgCoordinatorKind)
        XCTAssertEqual(bgNode.children?.first?.name, "Background coordinator session bbbbbbbb")
        XCTAssertEqual(
            TokenUsageFormatter.inboundTurnsInspectorLabel(
                usageKind: bgNode.coordinatorContext?.usageKind ?? ""
            ),
            "Resolved questions"
        )
        let bgRun = try XCTUnwrap(bgNode.children?.first?.children?.first)
        XCTAssertEqual(bgRun.coordinatorContext?.inboundTurns, 3)
        XCTAssertEqual(bgRun.coordinatorContext?.usageKind, TokenUsageTree.bgCoordinatorKind)
        XCTAssertEqual(nodes[3].children?.map(\.name), ["answer_agent"])
    }

    func testCoordinatorRowsCarryTheEnginesContextFiguresWithoutReducingThem() throws {
        var coordExec = sampleExecution(
            id: "coord_sess_abcd1234-5678-90ab-cdef-1234567890ab",
            driver: "claude",
            total: 120_000,
            kind: TokenUsageTree.coordinatorKind
        )
        var slice = sampleRun(
            id: "coord_run_1",
            coverage: .measured,
            total: 120_000,
            convention: .net,
            model: "claude-opus-5-5"
        )
        slice.peakContextTokens = 173_801
        slice.compactions = 2
        slice.inboundTurns = 5
        coordExec.runs = [slice]
        coordExec.coordinatorDays = [
            CoordinatorDayUsage(
                dayStartEpochS: 1_795_478_400,
                peakContextTokens: 173_801,
                compactions: 2,
                inboundTurns: nil,
                experimentArms: "{}"
            ),
        ]
        coordExec.coordinatorContext = CoordinatorContextSummary(
            peakContextTokens: 173_801,
            compactions: 2,
            inboundTurns: nil,
            sessions: 1
        )
        var report = sampleReport(tasks: [], taskless: [coordExec])
        report.coordinatorMeasurement = measurement(measured: 1, totalTokens: 120_000)
        report.coordinatorContext = CoordinatorContextSummary(
            peakContextTokens: 173_801,
            compactions: nil,
            inboundTurns: 5,
            sessions: 1
        )

        let coordNode = try XCTUnwrap(TokenUsageTree.build(report).first)
        let summary = try XCTUnwrap(coordNode.coordinatorContext)
        XCTAssertEqual(summary.peakContextTokens, 173_801)
        XCTAssertNil(summary.compactions, "a count the engine could not total stays unknown, not zero")
        XCTAssertEqual(summary.inboundTurns, 5)
        XCTAssertEqual(summary.sessions, 1)
        XCTAssertEqual(TokenUsageFormatter.peakContextCell(for: coordNode)?.display, "max 173,801")
        XCTAssertEqual(TokenUsageFormatter.compactionsCell(for: coordNode)?.display, "— not recorded")
        XCTAssertEqual(TokenUsageFormatter.inboundTurnsCell(for: coordNode)?.display, "5")
        XCTAssertEqual(coordNode.sortPeakContext, 173_801)
        XCTAssertEqual(coordNode.sortCompactions, -1)
        XCTAssertEqual(coordNode.sortInboundTurns, 5)

        let session = try XCTUnwrap(coordNode.children?.first)
        XCTAssertEqual(session.coordinatorContext?.days.count, 1)
        XCTAssertEqual(session.coordinatorContext?.peakContextTokens, 173_801)
        XCTAssertEqual(session.coordinatorContext?.compactions, 2)
        XCTAssertNil(session.coordinatorContext?.inboundTurns)
        XCTAssertEqual(TokenUsageFormatter.peakContextCell(for: session)?.display, "max 173,801")
        XCTAssertEqual(TokenUsageFormatter.compactionsCell(for: session)?.display, "2")
        XCTAssertEqual(TokenUsageFormatter.inboundTurnsCell(for: session)?.display, "— not recorded")
        XCTAssertEqual(session.sortPeakContext, 173_801)
        XCTAssertEqual(session.sortCompactions, 2)
        XCTAssertEqual(session.sortInboundTurns, Int64.min)

        let run = try XCTUnwrap(session.children?.first)
        XCTAssertFalse(run.name.contains("UTC"), "coordinator run label must not contain UTC: \(run.name)")
        XCTAssertFalse(run.name.contains("2026-"), "coordinator run label must not be ISO-8601: \(run.name)")
        XCTAssertEqual(run.coordinatorContext?.peakContextTokens, 173_801)
        XCTAssertEqual(run.coordinatorContext?.compactions, 2)
        XCTAssertEqual(run.coordinatorContext?.inboundTurns, 5)
        XCTAssertEqual(TokenUsageFormatter.peakContextCell(for: run)?.display, "173,801")
        XCTAssertEqual(TokenUsageFormatter.compactionsCell(for: run)?.display, "2")
        XCTAssertEqual(TokenUsageFormatter.inboundTurnsCell(for: run)?.display, "5")
        XCTAssertEqual(run.sortInboundTurns, 5)

        // Worker rows leave the Inbound column blank rather than showing "not recorded".
        let workerReport = sampleReport(tasks: [sampleGrokLikeTask(id: "t1", driver: "claude")], taskless: [])
        let workerTask = try XCTUnwrap(TokenUsageTree.build(workerReport).first)
        XCTAssertNil(TokenUsageFormatter.inboundTurnsCell(for: workerTask))
        XCTAssertEqual(workerTask.sortInboundTurns, Int64.min)
    }

    func testCoordinatorContextDecodesFromTheEngineReplyAndOlderRepliesStillDecode() throws {
        let withContext = """
        {"coordinator_context": {"peak_context_tokens": 90000, "compactions": 1, "inbound_turns": 3, "sessions": 2}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let decoded = try decoder.decode([String: CoordinatorContextSummary].self, from: Data(withContext.utf8))
        XCTAssertEqual(decoded["coordinator_context"]?.compactions, 1)
        XCTAssertEqual(decoded["coordinator_context"]?.sessions, 2)

        let withBgContext = """
        {"bg_coordinator_context": {"peak_context_tokens": 40, "compactions": 0, "inbound_turns": 3, "sessions": 1}}
        """
        let decodedBg = try decoder.decode(
            [String: CoordinatorContextSummary].self,
            from: Data(withBgContext.utf8)
        )
        XCTAssertEqual(decodedBg["bg_coordinator_context"]?.inboundTurns, 3)
        XCTAssertEqual(decodedBg["bg_coordinator_context"]?.sessions, 1)

        let day = try decoder.decode(
            CoordinatorDayUsage.self,
            from: Data(#"{"day_start_epoch_s": 0, "peak_context_tokens": null, "compactions": 0, "inbound_turns": null}"#.utf8)
        )
        XCTAssertNil(day.peakContextTokens)
        XCTAssertEqual(day.compactions, 0)
        XCTAssertNil(day.experimentArms)
    }

    func testUnmeasuredCoordinatorMeasurementRendersUnknownNeverZero() throws {
        var unmeasured = CostMeasurement.empty
        unmeasured.runsTotal = 1
        unmeasured.runsUnmeasured = 1
        unmeasured.usageUnavailable = ["Coordinator transcript unreadable"]
        let unmeasuredRun = RunUsageRow(
            runId: "coord_run_bad",
            coverage: .unmeasured,
            createdAtEpochS: 1_795_514_400,
            hostId: "local",
            inputConvention: .net,
            status: "completed",
            caveats: [UsageCaveat(code: "usage_unavailable", detail: "Coordinator transcript unreadable")],
            models: [],
            tokens: nil,
            agentActiveMs: nil,
            finishedAtEpochS: 1_795_514_400,
            modelObserved: nil,
            rounds: nil,
            startedAtEpochS: 1_795_514_400,
            totalTokens: nil,
            usageUnavailable: "Coordinator transcript unreadable",
            estimatedUsd: nil,
            unpriceableCause: nil
        )
        let coordExec = ExecutionUsageNode(
            executionId: "coord_sess_bad",
            workItemId: "coordinator:bad",
            createdAtEpochS: 1_795_514_400,
            driverSource: .launchTuple,
            kind: TokenUsageTree.coordinatorKind,
            measurement: unmeasured,
            spendClass: .overhead,
            status: "completed",
            runs: [unmeasuredRun],
            driver: "claude",
            effortLaunched: nil,
            finishedAtEpochS: 1_795_514_400,
            hostId: "local",
            modelLaunched: "opus",
            prUrl: nil,
            startedAtEpochS: 1_795_514_400
        )
        var report = sampleReport(tasks: [], taskless: [coordExec])
        report.coordinatorMeasurement = unmeasured

        let coordNode = try XCTUnwrap(TokenUsageTree.build(report).first)
        XCTAssertNil(coordNode.totalTokens)
        let formatted = TokenUsageFormatter.measurementTotal(
            try XCTUnwrap(coordNode.measurement),
            dominantCaveat: coordNode.dominantCaveat
        )
        XCTAssertTrue(formatted.isUnknown)
        XCTAssertEqual(formatted.display, "— Coordinator transcript unreadable")
    }

    func testCreditBilledRunShowsCreditsAndNeverZeroTokens() throws {
        var kiro = sampleGrokLikeTask(id: "task_kiro", driver: "kiro", name: "Kiro work", total: 0)
        kiro.direct = CostMeasurement(
            usageUnavailable: [],
            tokensPartial: false,
            agentActiveMs: nil,
            cacheCreationTokens: nil,
            cacheReadTokens: nil,
            estimatedUsdPartial: false,
            inputTokens: nil,
            outputTokens: nil,
            runsMeasured: 0,
            runsTotal: 1,
            runsUnmeasured: 0,
            runsZero: 0,
            totalTokens: 0,
            estimatedUsd: nil,
            runsExcludedCreditBilled: 1,
            providerCredits: [
                ProviderCreditTotals(unit: "kiro_credit", runsWithCredits: 1, main: 0.089119, runsWithMain: 1),
            ],
            unpricedCauses: [UnpricedCauseCount(cause: "credit_billed_unpriced", runs: 1)]
        )
        kiro.executions[0].driver = "kiro"
        kiro.executions[0].measurement = kiro.direct
        kiro.executions[0].runs[0].coverage = .unmeasured
        kiro.executions[0].runs[0].tokens = nil
        kiro.executions[0].runs[0].totalTokens = nil
        kiro.executions[0].runs[0].caveats = [UsageCaveat(code: "credit_billed", detail: "kiro_credit")]
        kiro.executions[0].runs[0].unpriceableCause = "credit_billed_unpriced"
        kiro.executions[0].runs[0].providerCredits = RunProviderCredits(
            unit: "kiro_credit",
            main: 0.089119,
            auxiliary: 0.005845,
            delegated: nil,
            basis: "session_cumulative"
        )
        let group = sampleGroup(dimension: .driver, value: "kiro", label: "Kiro", tasks: [kiro])
        var grouped = group
        grouped.measurement = kiro.direct
        let roots = TokenUsageTree.build(sampleReport(tasks: [], groups: [grouped]))
        XCTAssertTrue(TokenUsageTree.containsCredits(roots))
        let run = try XCTUnwrap(TokenUsageTree.firstNode(in: roots, where: { $0.kind == .run }))
        XCTAssertEqual(run.driver, "Kiro")
        XCTAssertTrue(run.creditBilled)
        XCTAssertEqual(TokenUsageFormatter.creditsCell(for: run), "0.089119 kiro_credit (aux 0.005845, session_cumulative)")
        XCTAssertEqual(
            TokenUsageFormatter.runTotal(
                tokens: run.totalTokens,
                coverage: run.coverage ?? .unmeasured,
                caveats: run.caveats,
                inputConvention: run.inputConvention ?? .unknown,
                creditBilled: run.creditBilled
            ).display,
            "— (credit-billed)"
        )
        let usd = TokenUsageFormatter.usd(
            estimated: run.estimatedUsd,
            partial: run.estimatedUsdPartial,
            unpriceableCause: run.unpriceableCause
        )
        XCTAssertEqual(usd?.display, "— unpriced (billed in credits)")

        let claude = sampleGrokLikeTask(id: "task_claude", driver: "claude", name: "Claude work", total: 40)
        var mixed = sampleGroup(dimension: .project, value: "proj", label: "Proj", tasks: [claude, kiro])
        mixed.measurement = CostMeasurement(
            usageUnavailable: [],
            tokensPartial: false,
            agentActiveMs: nil,
            cacheCreationTokens: 0,
            cacheReadTokens: 0,
            estimatedUsdPartial: false,
            inputTokens: 25,
            outputTokens: 15,
            runsMeasured: 1,
            runsTotal: 2,
            runsUnmeasured: 0,
            runsZero: 0,
            totalTokens: 40,
            estimatedUsd: 1.25,
            runsExcludedCreditBilled: 1,
            providerCredits: kiro.direct.providerCredits,
            unpricedCauses: [UnpricedCauseCount(cause: "credit_billed_unpriced", runs: 1)]
        )
        let mixedRoots = TokenUsageTree.build(sampleReport(tasks: [], groups: [mixed]))
        let mixedGroup = try XCTUnwrap(mixedRoots.first)
        XCTAssertNil(mixedGroup.unpriceableCause, "mixed priced and credit-billed runs must not tag the group credit_billed_unpriced")
        XCTAssertEqual(
            TokenUsageFormatter.usd(
                estimated: mixedGroup.estimatedUsd,
                partial: mixedGroup.estimatedUsdPartial,
                unpriceableCause: mixedGroup.unpriceableCause,
                unpricedCauses: mixedGroup.unpricedCauses
            )?.display,
            "est. $1.25 (excl. 1 credit-billed run)"
        )
        XCTAssertEqual(TokenUsageFormatter.measurementTotal(mixed.measurement).annotation, nil)
        XCTAssertEqual(TokenUsageFormatter.coverageBadge(measurement: mixed.measurement), "complete")
        XCTAssertTrue(TokenUsageTree.containsCredits(mixedRoots))
        let mixedClaude = try XCTUnwrap(TokenUsageTree.firstNode(in: mixedRoots, where: {
            $0.kind == .run && $0.driver == "Claude"
        }))
        XCTAssertFalse(mixedClaude.creditBilled)
        XCTAssertEqual(TokenUsageFormatter.creditsCell(for: mixedClaude), "—")
    }

    func testEngineShapedGrokMeasurementKeepsSubscriptionLabel() throws {
        var grok = sampleGrokLikeTask(id: "task_grok", driver: "grok", name: "Grok work", total: 500)
        grok.direct.runsTotal = 2
        grok.direct.runsMeasured = 2
        grok.direct.estimatedUsd = nil
        grok.direct.unpricedCauses = [UnpricedCauseCount(cause: "subscription_unpriced", runs: 2)]
        grok.executions[0].measurement = grok.direct
        grok.executions[0].runs[0].unpriceableCause = "subscription_unpriced"
        var group = sampleGroup(dimension: .driver, value: "grok", label: "Grok", tasks: [grok])
        group.measurement = grok.direct
        let roots = TokenUsageTree.build(sampleReport(tasks: [], groups: [group]))
        let groupNode = try XCTUnwrap(roots.first)
        XCTAssertEqual(groupNode.unpriceableCause, "subscription_unpriced")
        XCTAssertEqual(
            TokenUsageFormatter.usd(
                estimated: groupNode.estimatedUsd,
                partial: groupNode.estimatedUsdPartial,
                unpriceableCause: groupNode.unpriceableCause,
                unpricedCauses: groupNode.unpricedCauses
            )?.display,
            "— unpriced (subscription)"
        )
    }

    func testEngineShapedClaudePlusGrokMeasurementKeepsPlainDollarEstimate() throws {
        let claude = sampleGrokLikeTask(id: "task_claude", driver: "claude", name: "Claude work", total: 40)
        var grok = sampleGrokLikeTask(id: "task_grok", driver: "grok", name: "Grok work", total: 500)
        grok.direct.estimatedUsd = nil
        grok.direct.unpricedCauses = [UnpricedCauseCount(cause: "subscription_unpriced", runs: 1)]
        grok.executions[0].measurement = grok.direct
        grok.executions[0].runs[0].unpriceableCause = "subscription_unpriced"
        var mixed = sampleGroup(dimension: .project, value: "proj", label: "Proj", tasks: [claude, grok])
        mixed.measurement = CostMeasurement(
            usageUnavailable: [],
            tokensPartial: false,
            agentActiveMs: nil,
            cacheCreationTokens: 0,
            cacheReadTokens: 0,
            estimatedUsdPartial: false,
            inputTokens: 25,
            outputTokens: 15,
            runsMeasured: 2,
            runsTotal: 2,
            runsUnmeasured: 0,
            runsZero: 0,
            totalTokens: 540,
            estimatedUsd: 1.25,
            unpricedCauses: [UnpricedCauseCount(cause: "subscription_unpriced", runs: 1)]
        )
        let mixedRoots = TokenUsageTree.build(sampleReport(tasks: [], groups: [mixed]))
        let mixedGroup = try XCTUnwrap(mixedRoots.first)
        XCTAssertNil(
            mixedGroup.unpriceableCause,
            "priced Claude plus Grok must not tag the group subscription_unpriced"
        )
        XCTAssertEqual(
            TokenUsageFormatter.usd(
                estimated: mixedGroup.estimatedUsd,
                partial: mixedGroup.estimatedUsdPartial,
                unpriceableCause: mixedGroup.unpriceableCause,
                unpricedCauses: mixedGroup.unpricedCauses
            )?.display,
            "est. $1.25"
        )
    }

    func testRunWithRecordedCreditsAndMeasuredTokensIsNotMaskedAsCreditBilled() throws {
        var task = sampleGrokLikeTask(id: "task_hybrid", driver: "claude", name: "Hybrid run", total: 1_200)
        task.executions[0].runs[0].coverage = .measured
        task.executions[0].runs[0].totalTokens = 1_200
        task.executions[0].runs[0].tokens = TokenClasses(input: 800, output: 400, cacheCreation: 0, cacheRead: 0)
        task.executions[0].runs[0].caveats = []
        task.executions[0].runs[0].providerCredits = RunProviderCredits(
            unit: "provider_credit",
            main: 0.25,
            auxiliary: nil,
            delegated: nil,
            basis: nil
        )
        let roots = TokenUsageTree.build(sampleReport(tasks: [task]))
        let run = try XCTUnwrap(TokenUsageTree.firstNode(in: roots, where: { $0.kind == .run }))
        XCTAssertFalse(run.creditBilled, "without the engine credit_billed caveat, measured tokens must not be masked")
        XCTAssertTrue(run.hasCredits)
        XCTAssertEqual(TokenUsageFormatter.creditsCell(for: run), "0.25 provider_credit")
        XCTAssertEqual(
            TokenUsageFormatter.runTotal(
                tokens: run.totalTokens,
                coverage: run.coverage ?? .unmeasured,
                caveats: run.caveats,
                inputConvention: run.inputConvention ?? .unknown,
                creditBilled: run.creditBilled
            ).display,
            "1,200"
        )
    }

    func testCreditFieldsDecodeWhenOmittedOnTheWire() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        var wire = try XCTUnwrap(JSONSerialization.jsonObject(with: encoder.encode(CostMeasurement.empty)) as? [String: Any])
        wire.removeValue(forKey: "runs_excluded_credit_billed")
        wire.removeValue(forKey: "provider_credits")
        wire.removeValue(forKey: "unpriced_causes")
        let decoded = try decoder.decode(CostMeasurement.self, from: JSONSerialization.data(withJSONObject: wire))
        XCTAssertEqual(decoded.runsExcludedCreditBilled, 0)
        XCTAssertTrue(decoded.providerCredits.isEmpty)
        XCTAssertTrue(decoded.unpricedCauses.isEmpty)
    }

    // MARK: - Fixtures

    private func sampleReport(
        tasks: [TaskUsageNode],
        taskless: [ExecutionUsageNode] = [],
        groups: [UsageGroup] = []
    ) -> TokenUsageRowsReport {
        TokenUsageRowsReport(
            captureStartEpochS: 1_785_144_180,
            coverage: UsageCoverage(
                runsComplete: 1, runsPartial: 0, runsTotal: 2,
                runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [], runsPriceable: nil
            ),
            generatedAtEpochS: 1_790_000_000,
            overall: measurement(measured: 2, totalTokens: 50),
            runCap: 5_000,
            sinceEpochS: 1,
            spansCaptureBoundary: false,
            truncated: false,
            untilEpochS: 2,
            dimensionValues: [],
            groupBy: groups.isEmpty ? [] : [.driver],
            groups: groups,
            pricingGaps: [],
            taskless: taskless,
            tasks: tasks
        )
    }

    private func sampleChainRoot() -> TaskUsageNode {
        let revision = TaskUsageNode(
            taskId: "task_rev",
            chainRootId: "task_root",
            direct: measurement(measured: 1, totalTokens: 30),
            isChainRoot: false,
            kind: "revision",
            name: "Address review comments (seed)",
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [sampleExecution(id: "exec_rev", driver: "claude", total: 30)],
            revisions: [],
            completedAtEpochS: 20,
            effortCurrent: "medium",
            inclusive: nil,
            prUrl: nil,
            projectId: "proj",
            reasoningCurrent: "standard",
            shortId: 13
        )
        return TaskUsageNode(
            taskId: "task_root",
            chainRootId: "task_root",
            direct: measurement(measured: 1, totalTokens: 40),
            isChainRoot: true,
            kind: "chore",
            name: "Add dark mode (seed)",
            productId: "prod",
            runsOutsideWindow: 3,
            status: "done",
            bySpendClass: [],
            executions: [sampleExecution(id: "exec_root", driver: "claude", total: 40)],
            revisions: [revision],
            completedAtEpochS: 20,
            effortCurrent: "large",
            inclusive: measurement(measured: 2, totalTokens: 70),
            prUrl: "https://github.com/example/boss/pull/102",
            projectId: "proj",
            reasoningCurrent: "standard",
            shortId: 12
        )
    }

    private func sampleGrokLikeTask(id: String, driver: String, name: String = "Task", total: Int64 = 10) -> TaskUsageNode {
        TaskUsageNode(
            taskId: id,
            chainRootId: id,
            direct: measurement(measured: 1, totalTokens: total),
            isChainRoot: true,
            kind: "chore",
            name: name,
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [sampleExecution(id: "exec-\(id)", driver: driver, total: total)],
            revisions: [],
            completedAtEpochS: 20,
            effortCurrent: "medium",
            inclusive: nil,
            prUrl: nil,
            projectId: nil,
            reasoningCurrent: "standard",
            shortId: total
        )
    }

    private func sampleCodexTask() -> TaskUsageNode {
        var exec = sampleExecution(id: "exec-codex", driver: "codex", total: 95_000)
        exec.runs = [sampleRun(id: "run-codex", coverage: .measured, total: 95_000, convention: .gross, model: "gpt-6-sol")]
        return TaskUsageNode(
            taskId: "task_codex",
            chainRootId: "task_codex",
            direct: measurement(measured: 1, totalTokens: 95_000),
            isChainRoot: true,
            kind: "chore",
            name: "Port parser",
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [exec],
            revisions: [],
            completedAtEpochS: 20,
            effortCurrent: "xhigh",
            inclusive: nil,
            prUrl: nil,
            projectId: nil,
            reasoningCurrent: "high",
            shortId: 7
        )
    }

    private func sampleTasklessExecution() -> ExecutionUsageNode {
        sampleExecution(id: "exec_answer", driver: "claude", total: 5, kind: "answer_agent")
    }

    private func sampleGroup(
        dimension: UsageDimension, value: String, label: String, tasks: [TaskUsageNode]
    ) -> UsageGroup {
        UsageGroup(
            key: [UsageGroupKey(dimension: dimension, value: value, label: label)],
            measurement: measurement(measured: 1, totalTokens: 10),
            subgroups: [],
            tasks: tasks,
            taskless: []
        )
    }

    private func sampleExecution(id: String, driver: String, total: Int64, kind: String = "chore_implementation") -> ExecutionUsageNode {
        ExecutionUsageNode(
            executionId: id,
            workItemId: "task",
            createdAtEpochS: 10,
            driverSource: .launchTuple,
            kind: kind,
            measurement: measurement(measured: 1, totalTokens: total),
            spendClass: .implementation,
            status: "completed",
            runs: [sampleRun(id: "run-\(id)", coverage: .measured, total: total, convention: driver == "codex" ? .gross : .net, model: "model")],
            driver: driver,
            effortLaunched: "medium",
            finishedAtEpochS: 11,
            hostId: "local",
            modelLaunched: "opus",
            prUrl: nil,
            startedAtEpochS: 10
        )
    }

    private func sampleRun(
        id: String, coverage: RunCoverage, total: Int64, convention: InputConvention, model: String
    ) -> RunUsageRow {
        RunUsageRow(
            runId: id,
            coverage: coverage,
            createdAtEpochS: 10,
            hostId: "local",
            inputConvention: convention,
            status: "completed",
            caveats: convention == .gross ? [UsageCaveat(code: "gross_input", detail: nil)] : [],
            models: [ModelUsage(model: model, tokens: TokenClasses(input: total, output: 0, cacheCreation: 0, cacheCreation5m: 0, cacheCreation1h: 0, cacheRead: 0))],
            tokens: TokenClasses(input: total, output: 0, cacheCreation: 0, cacheCreation5m: 0, cacheCreation1h: 0, cacheRead: 0),
            agentActiveMs: 1_000,
            finishedAtEpochS: 11,
            modelObserved: model,
            rounds: 1,
            startedAtEpochS: 10,
            totalTokens: total,
            usageUnavailable: nil,
            estimatedUsd: nil,
            unpriceableCause: nil
        )
    }

    private func measurement(measured: UInt32, totalTokens: Int64) -> CostMeasurement {
        CostMeasurement(
            usageUnavailable: [],
            tokensPartial: false,
            agentActiveMs: 1_000,
            cacheCreationTokens: 0,
            cacheReadTokens: 0,
            estimatedUsdPartial: false,
            inputTokens: totalTokens,
            outputTokens: 0,
            runsMeasured: measured,
            runsTotal: measured,
            runsUnmeasured: 0,
            runsZero: 0,
            totalTokens: totalTokens,
            estimatedUsd: nil
        )
    }
}

// The "By stage" tab lives here rather than in its own file: a new test file
// reshuffles the catch-all shard partition (see test_shards.bzl), which pushed
// one shard past its time budget.
final class TokenUsageByStageTests: XCTestCase {
    func testSectionsShowTheEngineBucketsWithTheirOwnFigures() {
        var report = TokenUsageByStageFixtures.report(.complete)
        // A figure the stage rows could not add up to: the app must show it as sent.
        report.buckets[0].measurement.totalTokens = 7
        report.buckets[0].shareOfTotalTokens = 0.125
        let sections = TokenUsageStageBreakdownLayout.sections(report)
        XCTAssertEqual(sections.map(\.id), report.buckets.map(\.bucket))
        XCTAssertEqual(sections[0].measurement.totalTokens, 7)
        XCTAssertEqual(sections[0].shareOfTotalTokens, 0.125)
        XCTAssertEqual(sections[0].rows.map(\.stage), report.buckets[0].stages)
    }

    func testABucketFromANewerEngineIsShownAsOtherStages() {
        var report = TokenUsageByStageFixtures.report(.complete)
        report.buckets[0].bucket = "a_bucket_from_a_newer_engine"
        XCTAssertEqual(TokenUsageStageBreakdownLayout.sections(report)[0].bucket, .other)
    }

    func testShareTextMarksUnknownAndTinyShares() {
        XCTAssertEqual(TokenUsageStageFormatter.shareText(nil), "—")
        XCTAssertEqual(TokenUsageStageFormatter.shareText(0.0004), "<0.1%")
        XCTAssertEqual(TokenUsageStageFormatter.shareText(0), "0.0%")
    }

    func testUnmeasuredAndCreditOnlyTotalsAreUnknownNotZero() {
        let report = TokenUsageByStageFixtures.report(.unmeasured)
        XCTAssertEqual(TokenUsageStageFormatter.tokensText(report.overall), "—")
        XCTAssertEqual(TokenUsageStageFormatter.tokensText(report.buckets[0].measurement), "—")
        let creditOnly = TokenUsageByStageFixtures.measurement(tokens: 0, runs: 0, creditBilled: 3)
        XCTAssertEqual(TokenUsageStageFormatter.tokensText(creditOnly), "—")
        let note = TokenUsageStageFormatter.coverageNote(report, estimateRequested: false)
        XCTAssertTrue(note.exclusions.contains("5 unmeasured runs"))
        XCTAssertTrue(note.exclusions.contains("7 credit-billed (Kiro) runs"))
    }

    func testPartialClassTotalsKeepTheFloorMarkerAndMeasuredZeroStaysZero() {
        let floor = TokenUsageByStageFixtures.measurement(tokens: 900, runs: 1, partialTokens: true)
        XCTAssertEqual(TokenUsageStageFormatter.tokensText(floor), "≥ 900")
        let zero = TokenUsageByStageFixtures.measurement(tokens: 0, runs: 2)
        XCTAssertEqual(TokenUsageStageFormatter.tokensText(zero), "0")
    }

    func testARangeStartingBeforeTokenCaptureNamesTheCaptureDate() throws {
        let report = TokenUsageByStageFixtures.report(.early)
        let captureDate = try XCTUnwrap(FriendlyDate.dateOnly(epochSeconds: report.captureStartEpochS))
        let note = TokenUsageStageFormatter.coverageNote(report, estimateRequested: false)
        XCTAssertTrue(note.isPartial)
        XCTAssertTrue(note.partialReasons.contains { $0.contains(captureDate) })
    }

    func testUnrecordedAndEveryNamedDriverHaveDistinctColors() {
        let drivers = ["codex", "agy", "agy-3p", "bedrock", "claude", "grok", "kiro", "(none)"]
        let colors = drivers.map { TokenUsageDriverPalette.color(for: $0) }
        XCTAssertEqual(Set(colors).count, drivers.count)
    }

    func testStageWithNoMeasuredRunShowsUnknownTokensNotZero() {
        let unmeasured = TokenUsageByStageFixtures.measurement(tokens: 0, runs: 0, unmeasured: 4)
        XCTAssertEqual(TokenUsageStageFormatter.tokensText(unmeasured), "—")
    }

    func testCompleteReportIsNotMarkedPartialAndStillStatesExclusions() {
        let note = TokenUsageStageFormatter.coverageNote(
            TokenUsageByStageFixtures.report(.complete), estimateRequested: true
        )
        XCTAssertFalse(note.isPartial)
        XCTAssertTrue(note.exclusions.contains("0 unmeasured runs"))
        XCTAssertTrue(note.exclusions.contains("credit-billed (Kiro)"))
        XCTAssertTrue(note.footnotes.contains { $0.contains("estimates") })
    }

    func testUnmeasuredAndCreditBilledRunsAreReportedAsPartialAndExcluded() {
        let report = TokenUsageByStageFixtures.report(.partial)
        let note = TokenUsageStageFormatter.coverageNote(report, estimateRequested: false)
        XCTAssertTrue(note.isPartial)
        XCTAssertTrue(note.exclusions.contains("\(report.coverage.runsUnmeasured) unmeasured runs"))
        XCTAssertTrue(note.exclusions.contains("\(report.coverage.runsExcludedCreditBilled) credit-billed (Kiro) runs"))
        XCTAssertTrue(note.footnotes.isEmpty)
    }

    func testTruncatedReportIsAlwaysPartial() {
        var report = TokenUsageByStageFixtures.report(.complete)
        report.truncated = true
        XCTAssertTrue(TokenUsageStageFormatter.coverageNote(report, estimateRequested: false).isPartial)
    }

    func testParsesTheEngineWireShape() throws {
        let measurement: [String: Any] = [
            "runs_measured": 2, "runs_total": 3, "runs_unmeasured": 1, "runs_zero": 0,
            "total_tokens": 900, "estimated_usd": 1.5,
        ]
        let json: [String: Any] = [
            "capture_start_epoch_s": 100,
            "coverage": [
                "runs_complete": 2, "runs_partial": 0, "runs_total": 3,
                "runs_unmeasured": 1, "runs_zero": 0,
            ],
            "generated_at_epoch_s": 300,
            "overall": measurement,
            "since_epoch_s": 200,
            "spans_capture_boundary": false,
            "truncated": false,
            "until_epoch_s": 300,
            "pricing_gaps": [],
            "stages": [[
                "stage": "filed_work",
                "measurement": measurement,
                "share_of_total_tokens": 1.0,
                "drivers": [[
                    "driver": "codex", "label": "Codex", "measurement": measurement,
                    "share_of_stage_tokens": 1.0,
                ]],
            ]],
            "buckets": [[
                "bucket": "implementation", "stages": ["filed_work"],
                "measurement": measurement, "share_of_total_tokens": 1.0,
            ]],
        ]
        let report = try XCTUnwrap(TokenUsageStageBreakdownReport.parse(json))
        XCTAssertEqual(report.stages.map(\.stage), ["filed_work"])
        XCTAssertEqual(report.stages[0].drivers.map(\.driver), ["codex"])
        XCTAssertEqual(report.overall.totalTokens, 900)
        XCTAssertEqual(report.stages[0].drivers[0].shareOfStageTokens, 1.0)
        XCTAssertEqual(report.buckets.map(\.shareOfTotalTokens), [1.0])
        XCTAssertEqual(report.coverage.runsUnmeasured, 1)
        XCTAssertFalse(report.truncated)
    }

    func testByStageDerivedKiroUsdLabelsPartialMarkerAndCoverageNote() {
        // Without creditDerivedUsd, today's wording is preserved.
        let absentReport = TokenUsageByStageFixtures.report(.partial)
        let absentNote = TokenUsageStageFormatter.coverageNote(absentReport, estimateRequested: true)
        XCTAssertTrue(absentNote.exclusions.hasPrefix("Excluded from every figure:"))
        XCTAssertTrue(absentNote.exclusions.contains("and 12 credit-billed (Kiro) runs (billed in credits, not tokens)."))

        let derived = CreditUsdDerivation(unit: "kiro_credit", credits: 4, usdPerCredit: 0.04, usd: 0.16)
        var kiroOnly = TokenUsageByStageFixtures.measurement(tokens: 0, runs: 0, creditBilled: 1)
        kiroOnly.estimatedUsd = 0.16
        kiroOnly.creditDerivedUsd = [derived]
        XCTAssertEqual(TokenUsageStageFormatter.usdText(kiroOnly), "≈ $0.16 (4 credits at $0.04/credit)")

        kiroOnly.estimatedUsdPartial = true
        XCTAssertEqual(TokenUsageStageFormatter.usdText(kiroOnly), "≥ ≈ $0.16 (4 credits at $0.04/credit)")

        var mixed = TokenUsageByStageFixtures.measurement(tokens: 1_000_000, runs: 2, creditBilled: 1)
        mixed.estimatedUsd = 3.36
        mixed.creditDerivedUsd = [derived]
        XCTAssertEqual(
            TokenUsageStageFormatter.usdText(mixed),
            "est. $3.36 (includes derived: ≈ $0.16 (4 credits at $0.04/credit))"
        )

        var derivedReport = TokenUsageByStageFixtures.report(.partial)
        derivedReport.overall.creditDerivedUsd = [derived]
        let derivedNote = TokenUsageStageFormatter.coverageNote(derivedReport, estimateRequested: true)
        XCTAssertTrue(derivedNote.exclusions.hasPrefix(
            "Excluded from every figure: \(derivedReport.coverage.runsUnmeasured) unmeasured runs (no recorded tokens)."
        ))
        XCTAssertTrue(derivedNote.exclusions.contains(
            "Credit-billed (Kiro) runs: \(derivedReport.coverage.runsExcludedCreditBilled), excluded from token figures."
        ))
        XCTAssertTrue(derivedNote.exclusions.contains("Those with recorded credits are included in dollars as a derived value; those without are not priced."))
        XCTAssertFalse(derivedNote.exclusions.contains("(billed in credits, not tokens): excluded from tokens"))
        XCTAssertTrue(derivedNote.footnotes.contains { $0.contains("configured per-credit rate as a derived view") })
    }

    func testKiroOnlyWindowShowsStageContentWhenUsdEstimatesIncludeDerivedDollars() {
        var report = TokenUsageByStageFixtures.report(.unmeasured)
        XCTAssertEqual(report.overall.runsMeasured, 0)
        XCTAssertFalse(report.stages.isEmpty)
        XCTAssertFalse(TokenUsageStageFormatter.showsStageContent(report, estimateUsd: true))
        XCTAssertFalse(TokenUsageStageFormatter.showsStageContent(report, estimateUsd: false))

        let derived = CreditUsdDerivation(unit: "kiro_credit", credits: 4, usdPerCredit: 0.04, usd: 0.16)
        report.overall.creditDerivedUsd = [derived]
        report.overall.estimatedUsd = 0.16
        XCTAssertTrue(TokenUsageStageFormatter.showsStageContent(report, estimateUsd: true))
        XCTAssertFalse(TokenUsageStageFormatter.showsStageContent(report, estimateUsd: false))

        XCTAssertTrue(TokenUsageStageFormatter.showsStageContent(
            TokenUsageByStageFixtures.report(.complete), estimateUsd: false
        ))
        var empty = TokenUsageByStageFixtures.report(.empty)
        empty.overall.creditDerivedUsd = [derived]
        XCTAssertFalse(TokenUsageStageFormatter.showsStageContent(empty, estimateUsd: true))
    }
}

// Paged replies. Here rather than in their own file for the same shard reason.
extension TokenUsageTreeBuilderTests {
    private func pagedQuery(sort: UsageSortColumn = .name) -> TokenUsageQuery {
        TokenUsageQuery(
            sinceEpochS: 1, untilEpochS: 2, filters: [], groupBy: [], rollUpRevisions: true,
            estimateUsd: false, page: UsagePageRequest(limit: 50, sort: sort, ascending: false)
        )
    }

    /// What an engine sends for one task's row: the row without its executions.
    private func listed(_ task: TaskUsageNode) -> TaskUsageNode {
        var row = task
        row.detail = UsageRowDigest(
            drivers: [UsageDriverRef(driver: "claude", source: .launchTuple)],
            models: ["model", "opus"]
        )
        row.executions = []
        row.revisions = []
        return row
    }

    private func overview(of tasks: [TaskUsageNode], total: UInt32) -> TokenUsageRowsReport {
        var report = sampleReport(tasks: tasks.map(listed))
        report.listing = UsageListing(tasksTotal: total, digest: UsageRowDigest())
        return report
    }

    private func rowValues(_ nodes: [TokenUsageTableNode]) -> [String] {
        nodes.flatMap { node -> [String] in
            let line = [
                "\(node.kind)", node.name, node.sortDriver, node.sortModel,
                "\(node.sortTotal)", "\(node.sortInput)", node.activeTimeDisplay,
            ].joined(separator: "|")
            return [line] + rowValues(node.children ?? [])
        }
    }

    private func executionsRead(_ state: inout TokenUsageSessionState, task: TaskUsageNode, requestId: String) throws {
        let node = UsageNodeRef.executions(group: [], taskId: task.taskId)
        state.paging.want(node)
        let query = try XCTUnwrap(state.paging.request(for: node, base: 0, refreshing: false))
        XCTAssertEqual(query.page?.node, node)
        state.paging.sent(node, requestId: requestId)
        var reply = sampleReport(tasks: [])
        reply.page = UsagePage(
            node: node, offset: 0, total: UInt32(task.executions.count), executions: task.executions
        )
        XCTAssertTrue(state.receiveRows(reply, requestId: requestId))
    }

    func testFetchedDetailBuildsTheSameRowsAsTheFullReply() throws {
        var task = sampleChainRoot()
        task.revisions = []
        var state = TokenUsageSessionState()
        state.paging.overviewIssued(pagedQuery())
        _ = state.beginRequest(requestId: "overview")
        XCTAssertTrue(state.receiveRows(overview(of: [task], total: 1), requestId: "overview"))

        let report = try XCTUnwrap(state.report)
        let before = try XCTUnwrap(TokenUsageTree.build(report, paging: state.paging).first)
        XCTAssertEqual(before.children?.map(\.kind), [.placeholder])
        let full = try XCTUnwrap(TokenUsageTree.build(sampleReport(tasks: [task])).first)
        XCTAssertEqual(before.sortTotal, full.sortTotal)
        XCTAssertEqual(before.sortDriver, full.sortDriver)

        try executionsRead(&state, task: task, requestId: "page")
        let after = TokenUsageTree.build(report, paging: state.paging)
        XCTAssertEqual(rowValues(after), rowValues(TokenUsageTree.build(sampleReport(tasks: [task]))))
        XCTAssertEqual(state.report, report, "a page leaves the overview as it was")
    }

    func testUnfetchedTaskRowsAreStoodForByAPlaceholder() throws {
        var state = TokenUsageSessionState()
        state.paging.overviewIssued(pagedQuery())
        _ = state.beginRequest(requestId: "overview")
        XCTAssertTrue(state.receiveRows(overview(of: [sampleChainRoot()], total: 3), requestId: "overview"))
        let roots = TokenUsageTree.build(try XCTUnwrap(state.report), paging: state.paging)
        XCTAssertEqual(roots.map(\.kind), [.task, .placeholder])
        XCTAssertEqual(roots.last?.pageRequest, .tasks(group: []))
    }

    func testPagingKeepsRowsAcrossARefreshAndDropsThemForANewQuery() throws {
        let task = sampleChainRoot()
        let node = UsageNodeRef.executions(group: [], taskId: task.taskId)
        var state = TokenUsageSessionState()
        XCTAssertNil(state.paging.request(for: node, base: 0, refreshing: false), "no overview yet")

        state.paging.overviewIssued(pagedQuery())
        state.paging.overviewAccepted(paged: true)
        try executionsRead(&state, task: task, requestId: "page")

        // The same query again: rows stay on screen and are re-read in place.
        state.paging.overviewIssued(pagedQuery())
        state.paging.overviewAccepted(paged: true)
        XCTAssertNotNil(state.paging.loaded[node])
        let reread = try XCTUnwrap(state.paging.request(for: node, base: 0, refreshing: true))
        XCTAssertEqual(reread.page?.offset, 0)
        XCTAssertEqual(reread.page?.sort, .name)

        // A request still in flight is not repeated, and a stale reply is ignored.
        state.paging.sent(node, requestId: "reread")
        XCTAssertNil(state.paging.request(for: node, base: 0, refreshing: false))
        let stale = UsagePage(node: node, offset: 0, total: 9)
        XCTAssertFalse(state.paging.receive(stale, requestId: "page"))

        XCTAssertTrue(state.paging.fail(requestId: "reread"))
        XCTAssertTrue(state.paging.failed.contains(node))
        state.paging.want(node)
        XCTAssertFalse(state.paging.failed.contains(node), "asking again clears the failure")

        state.paging.queryChanged()
        XCTAssertNil(state.paging.request(for: node, base: 0, refreshing: false))
        state.paging.overviewIssued(pagedQuery(sort: .total))
        state.paging.overviewAccepted(paged: true)
        XCTAssertTrue(state.paging.loaded.isEmpty)
    }

    func testAFullReplyTurnsPagingOff() {
        var state = TokenUsageSessionState()
        state.paging.overviewIssued(pagedQuery())
        _ = state.beginRequest(requestId: "overview")
        XCTAssertTrue(state.receiveRows(sampleReport(tasks: [sampleChainRoot()]), requestId: "overview"))
        XCTAssertNil(state.paging.request(for: .tasks(group: []), base: 0, refreshing: false))
    }

    func testInvalidationRefreshWaitsForTheWindowAndSpacesReads() {
        let start = Date(timeIntervalSince1970: 1_000)
        var gate = TokenUsageRefreshGate()
        XCTAssertNil(gate.delay(visible: true, inFlight: false, now: start), "nothing changed")
        gate.read(now: start)
        gate.invalidated()
        XCTAssertNil(gate.delay(visible: false, inFlight: false, now: start))
        XCTAssertNil(gate.delay(visible: true, inFlight: true, now: start))
        XCTAssertEqual(gate.delay(visible: true, inFlight: false, now: start.addingTimeInterval(15)), 45)
        XCTAssertEqual(gate.delay(visible: true, inFlight: false, now: start.addingTimeInterval(600)), 0)
        gate.read(now: start.addingTimeInterval(600))
        XCTAssertNil(gate.delay(visible: true, inFlight: false, now: start.addingTimeInterval(900)))
    }

    @MainActor
    func testUsageChangedEventIsCounted() {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.applyEventForTest(.workInvalidated(topic: "token.usage", productId: nil, itemIds: []))
        XCTAssertEqual(model.tokenUsage.invalidations, 1)
    }

    func testPagedShapesDecodeFromEngineWireKeys() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let listing = try decoder.decode(UsageListing.self, from: Data(#"""
        {"tasks_total": 7, "digest": {"drivers": [{"driver": "codex", "source": "launch_tuple"}], "models": ["m"],
         "input_convention": "gross", "conventions": ["gross"], "contains_gross": true, "has_credits": true,
         "caveat_runs": [{"code": "gross_input", "runs": 2}], "run_causes": [""]},
         "kinds": [{"kind": "pr_review", "total": 3, "active": true, "digest": {"drivers": [], "models": [],
         "input_convention": null, "conventions": [], "contains_gross": false, "has_credits": false,
         "caveat_runs": [], "run_causes": []}}]}
        """#.utf8))
        XCTAssertEqual(listing.tasksTotal, 7)
        XCTAssertTrue(listing.digest.containsGross)
        XCTAssertTrue(listing.digest.hasCredits)
        XCTAssertEqual(listing.kinds.map(\.total), [3])
        let node = try decoder.decode(
            UsageNodeRef.self,
            from: Data(#"{"type": "executions", "group": ["codex"], "task_id": "task_1"}"#.utf8)
        )
        XCTAssertEqual(node, .executions(group: ["codex"], taskId: "task_1"))
        XCTAssertEqual(node.wireValue["task_id"] as? String, "task_1")
    }
}

extension TokenUsageTreeBuilderTests {
    private func acceptedState(snapshot: UInt64, task: TaskUsageNode) -> TokenUsageSessionState {
        var state = TokenUsageSessionState()
        state.paging.overviewIssued(pagedQuery())
        _ = state.beginRequest(requestId: "overview")
        var report = overview(of: [task], total: 1)
        report.listing?.snapshot = snapshot
        _ = state.receiveRows(report, requestId: "overview")
        return state
    }

    func testAnOverviewLandingInAHiddenWindowReadsNoRowsUntilItIsSeen() {
        let task = sampleChainRoot()
        let node = UsageNodeRef.executions(group: [], taskId: task.taskId)
        var state = acceptedState(snapshot: 1, task: task)
        state.paging.want(node)

        state.paging.overviewIssued(pagedQuery())
        _ = state.paging.setVisible(false)
        state.paging.overviewAccepted(paged: true, snapshot: 2)
        XCTAssertNil(state.paging.request(for: node, base: 0, refreshing: true))

        XCTAssertEqual(state.paging.setVisible(true), [node: true])
        XCTAssertNotNil(state.paging.request(for: node, base: 0, refreshing: true))
        XCTAssertEqual(state.paging.setVisible(true), [:], "nothing is owed twice")
    }

    func testAPageFromAnotherBuildReadsTheOverviewAgainOnce() throws {
        let task = sampleChainRoot()
        let node = UsageNodeRef.executions(group: [], taskId: task.taskId)
        var state = acceptedState(snapshot: 1, task: task)

        func reply(_ requestId: String) throws {
            state.paging.want(node)
            XCTAssertNotNil(state.paging.request(for: node, base: 0, refreshing: true))
            state.paging.sent(node, requestId: requestId)
            var page = UsagePage(node: node, offset: 0, total: UInt32(task.executions.count), executions: task.executions)
            page.snapshot = 9
            XCTAssertTrue(state.paging.receive(page, requestId: requestId))
        }

        try reply("first")
        XCTAssertNil(state.paging.loaded[node], "rows of another build are not shown")
        let reload = try XCTUnwrap(state.paging.takeReload())
        XCTAssertNil(reload.page?.snapshot)
        XCTAssertNil(state.paging.takeReload())

        state.paging.overviewIssued(reload)
        state.paging.overviewAccepted(paged: true, snapshot: 2)
        try reply("second")
        XCTAssertNil(state.paging.takeReload(), "a build that keeps changing cannot loop the reload")
        XCTAssertNotNil(state.paging.loaded[node])
    }

    func testAReSortAsksForTheBuildOnScreenWithItsOwnRange() {
        var issued = pagedQuery()
        issued.sinceEpochS = 100
        var current = pagedQuery(sort: .total)
        current.sinceEpochS = 160

        let resort = TokenUsagePaging.resortQuery(issued: issued, current: current, snapshot: 7)
        XCTAssertEqual(resort.sinceEpochS, 100)
        XCTAssertEqual(resort.page?.sort, .total)
        XCTAssertEqual(resort.page?.snapshot, 7)
        XCTAssertEqual(resort.page?.wireValue["snapshot"] as? UInt64, 7)
        XCTAssertEqual(TokenUsagePaging.resortQuery(issued: nil, current: current, snapshot: 7), current)
    }

    /// The engine announces a change at most every five seconds; with usage
    /// written the whole time the window still reads at most once a minute.
    func testAnHourOfChangeNoticesReadsAtMostOnceAMinute() {
        var gate = TokenUsageRefreshGate()
        let start = Date(timeIntervalSince1970: 0)
        gate.read(now: start)
        var reads = 0
        for second in 1...3_600 {
            let now = start.addingTimeInterval(TimeInterval(second))
            if second % 5 == 0 { gate.invalidated() }
            if gate.delay(visible: true, inFlight: false, now: now) == 0 {
                gate.read(now: now)
                reads += 1
            }
        }
        XCTAssertEqual(reads, 60)
    }

    func testTheQueryAfterACompletedJumpStillNamesTheItem() throws {
        let task = sampleChainRoot()
        let roots = TokenUsageTree.build(overview(of: [task], total: 80), paging: TokenUsagePaging())
        let row = try XCTUnwrap(TokenUsageTree.workItemNode(workItemId: task.taskId, in: roots))
        let jump = TokenUsageFocusRequest(workItemId: task.taskId)

        XCTAssertEqual(TokenUsageFocus.workItemId(pending: jump, selection: []), task.taskId)
        XCTAssertEqual(TokenUsageFocus.workItemId(pending: nil, selection: [row.id]), task.taskId)
        let child = try XCTUnwrap(row.children?.first)
        XCTAssertEqual(TokenUsageFocus.workItemId(pending: nil, selection: [child.id]), task.taskId)
        XCTAssertNil(TokenUsageFocus.workItemId(pending: nil, selection: []))
    }

    func testAJumpReadsAgainWhenAPagedReportWasNotAskedForTheItem() {
        let report = overview(of: [], total: 80)
        func outcome(named: Bool) -> TokenUsageFocusOutcome {
            TokenUsageFocus.outcome(
                itemPresent: false, report: report, matchesIntendedQuery: true, requestNamedItem: named
            )
        }
        XCTAssertEqual(outcome(named: false), .read)
        XCTAssertEqual(outcome(named: true), .drop)
    }

    func testAReloadNamesTheSelectedItem() throws {
        let task = sampleChainRoot()
        let node = UsageNodeRef.executions(group: [], taskId: task.taskId)
        var state = acceptedState(snapshot: 1, task: task)
        state.paging.focus(task.taskId)
        state.paging.want(node)
        XCTAssertNotNil(state.paging.request(for: node, base: 0, refreshing: true))
        state.paging.sent(node, requestId: "page", refreshing: true)
        var page = UsagePage(node: node, offset: 0, total: 1, executions: task.executions)
        page.snapshot = 2
        state.paging.receive(page, requestId: "page")
        XCTAssertEqual(try XCTUnwrap(state.paging.takeReload()).page?.focusWorkItemId, task.taskId)
    }

    func testAFailedReadLeavesTheGateDirtyAndSpacesTheRetry() throws {
        let start = Date(timeIntervalSince1970: 1_000)
        var gate = TokenUsageRefreshGate()
        var state = TokenUsageSessionState()
        gate.read(now: start)
        _ = state.beginRequest(requestId: "a")
        XCTAssertTrue(state.receiveError(message: "boom", requestId: "a"))
        XCTAssertEqual(state.failures, 1)
        gate.failed(now: start)
        XCTAssertEqual(gate.delay(visible: true, inFlight: false, now: start), 60)

        let generation = try XCTUnwrap(state.beginRequest(requestId: "b"))
        XCTAssertTrue(state.lastReadFailed, "old figures stay marked while the retry is out")
        XCTAssertTrue(state.failOnTimeout(generation: generation))
        XCTAssertEqual(state.failures, 2)
        _ = state.beginRequest(requestId: "c")
        XCTAssertTrue(state.receive(sampleReport(tasks: []), requestId: "c"))
        XCTAssertFalse(state.lastReadFailed)
    }

    /// A state holding `count` executions under one node.
    private func holding(_ count: Int, of total: Int) throws -> (TokenUsageSessionState, UsageNodeRef) {
        let task = sampleChainRoot()
        let node = UsageNodeRef.executions(group: [], taskId: task.taskId)
        var state = acceptedState(snapshot: 1, task: task)
        state.paging.want(node)
        for offset in stride(from: 0, to: count, by: TokenUsagePaging.pageSize) {
            _ = try XCTUnwrap(state.paging.request(for: node, base: 0, refreshing: false))
            state.paging.sent(node, requestId: "page-\(offset)")
            state.paging.receive(try page(node, offset, TokenUsagePaging.pageSize, total), requestId: "page-\(offset)")
        }
        return (state, node)
    }

    private func page(_ node: UsageNodeRef, _ offset: Int, _ rows: Int, _ total: Int) throws -> UsagePage {
        let execution = try XCTUnwrap(sampleChainRoot().executions.first)
        return UsagePage(
            node: node, offset: UInt32(offset), total: UInt32(total),
            executions: Array(repeating: execution, count: rows)
        )
    }

    func testANextPageAskedForDuringAReReadFollowsIt() throws {
        var (state, node) = try holding(50, of: 200)
        _ = try XCTUnwrap(state.paging.request(for: node, base: 0, refreshing: true))
        state.paging.sent(node, requestId: "reread", refreshing: true)
        state.paging.askedForNext(node)
        XCTAssertNil(state.paging.request(for: node, base: 0, refreshing: false))

        state.paging.receive(try page(node, 0, 50, 200), requestId: "reread")
        XCTAssertEqual(state.paging.followUp(for: node), false)
        let next = try XCTUnwrap(state.paging.request(for: node, base: 0, refreshing: false))
        XCTAssertEqual(next.page?.offset, 50)
        state.paging.sent(node, requestId: "next")
        state.paging.askedForNext(node)
        state.paging.receive(try page(node, 50, 50, 200), requestId: "next")
        XCTAssertNil(state.paging.followUp(for: node), "a page in flight is not owed again")
    }

    func testAReReadPastOneRequestKeepsEveryRowHeld() throws {
        var (state, node) = try holding(600, of: 700)
        let first = try XCTUnwrap(state.paging.request(for: node, base: 0, refreshing: true))
        XCTAssertEqual(first.page?.limit, 500)
        state.paging.sent(node, requestId: "first", refreshing: true)
        state.paging.receive(try page(node, 0, 500, 700), requestId: "first")
        XCTAssertEqual(state.paging.loaded[node]?.count, 600, "the held rows stay until the re-read covers them")
        XCTAssertEqual(state.paging.followUp(for: node), true)

        let rest = try XCTUnwrap(state.paging.request(for: node, base: 0, refreshing: true))
        XCTAssertEqual(rest.page?.offset, 500)
        XCTAssertEqual(rest.page?.limit, 100)
        state.paging.sent(node, requestId: "rest", refreshing: true)
        state.paging.receive(try page(node, 500, 100, 700), requestId: "rest")
        XCTAssertEqual(state.paging.loaded[node]?.count, 600)
        XCTAssertNil(state.paging.followUp(for: node))
    }

    func testBreakdownTreePropagatesCreditDerivedUsdForRunsAndMeasurements() throws {
        let derived = CreditUsdDerivation(unit: "kiro_credit", credits: 4, usdPerCredit: 0.04, usd: 0.16)
        var task = sampleChainRoot()
        task.revisions = []
        task.direct.estimatedUsd = 2.16
        task.direct.creditDerivedUsd = [derived]
        task.executions[0].measurement.estimatedUsd = 0.16
        task.executions[0].measurement.creditDerivedUsd = [derived]
        task.executions[0].runs[0].estimatedUsd = 0.16
        task.executions[0].runs[0].creditDerivedUsd = derived
        let nodes = TokenUsageTree.build(sampleReport(tasks: [task]))
        let taskNode = try XCTUnwrap(nodes.first)
        XCTAssertEqual(taskNode.creditDerivedUsd, [derived])
        XCTAssertEqual(
            TokenUsageFormatter.usd(node: taskNode)?.display,
            "est. $2.16 (includes derived: ≈ $0.16 (4 credits at $0.04/credit))"
        )
        let runNode = try XCTUnwrap(taskNode.children?.first?.children?.first)
        XCTAssertEqual(runNode.creditDerivedUsd, [derived])
        XCTAssertEqual(
            TokenUsageFormatter.usd(node: runNode)?.display,
            "≈ $0.16 (4 credits at $0.04/credit)"
        )
    }
}
