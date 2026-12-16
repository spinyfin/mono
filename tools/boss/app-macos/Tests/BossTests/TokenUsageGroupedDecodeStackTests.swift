import XCTest
@testable import Boss

/// The engine client decodes replies on a Dispatch worker thread, whose stack
/// is 512 KiB. Unoptimized builds give the recursive Token Usage decoders very
/// large frames, so a grouped reply used to overflow that stack.
final class TokenUsageGroupedDecodeStackTests: XCTestCase {
    private static let dispatchWorkerStackBytes = 512 * 1024

    func testGroupedReplyWithThreeLevelsDecodesOnDispatchWorkerStack() throws {
        let report = Self.groupedReport(levels: 3, fanout: 3, tasksPerLeaf: 4)
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        let data = try encoder.encode(report)

        let decoded = Self.runOnThread(stackBytes: Self.dispatchWorkerStackBytes) {
            TokenUsageRowsReport.parse(data: data)
        }
        XCTAssertEqual(try XCTUnwrap(decoded), report)
    }

    func testGroupedReplyDecodesAtEverySupportedGroupByDepth() throws {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        for levels in 1...UsageDimension.allCases.count {
            let report = Self.groupedReport(levels: levels, fanout: levels > 4 ? 1 : 2, tasksPerLeaf: 2)
            let data = try encoder.encode(report)
            let decoded = Self.runOnThread(stackBytes: Self.dispatchWorkerStackBytes) {
                TokenUsageRowsReport.parse(data: data)
            }
            XCTAssertEqual(decoded, report, "group-by depth \(levels)")
        }
    }

    private static func runOnThread<T>(stackBytes: Int, _ body: @escaping () -> T) -> T {
        var result: T?
        let done = DispatchSemaphore(value: 0)
        let thread = Thread {
            result = body()
            done.signal()
        }
        thread.stackSize = stackBytes
        thread.start()
        done.wait()
        return result!
    }

    private static func groupedReport(levels: Int, fanout: Int, tasksPerLeaf: Int) -> TokenUsageRowsReport {
        let dimensions = Array(UsageDimension.allCases.prefix(levels))
        func group(depth: Int, key: [UsageGroupKey]) -> UsageGroup {
            let isLeaf = depth == dimensions.count
            return UsageGroup(
                key: key,
                measurement: measurement(),
                subgroups: isLeaf ? [] : (0..<fanout).map { index in
                    group(
                        depth: depth + 1,
                        key: key + [UsageGroupKey(dimension: dimensions[depth], value: "v\(index)", label: "V\(index)")]
                    )
                },
                tasks: isLeaf ? (0..<tasksPerLeaf).map { task(id: "task-\(key.count)-\($0)") } : [],
                taskless: []
            )
        }
        let groups = (0..<fanout).map { index in
            group(depth: 1, key: [UsageGroupKey(dimension: dimensions[0], value: "v\(index)", label: "V\(index)")])
        }
        return TokenUsageRowsReport(
            captureStartEpochS: 1,
            coverage: UsageCoverage(
                runsComplete: 1, runsPartial: 0, runsTotal: 1,
                runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [], runsPriceable: nil
            ),
            generatedAtEpochS: 2,
            overall: measurement(),
            runCap: 5_000,
            sinceEpochS: 1,
            spansCaptureBoundary: false,
            truncated: false,
            untilEpochS: 2,
            dimensionValues: [],
            groupBy: dimensions,
            groups: groups,
            pricingGaps: [],
            taskless: [],
            tasks: []
        )
    }

    private static func measurement() -> CostMeasurement {
        CostMeasurement(
            usageUnavailable: [], tokensPartial: false, agentActiveMs: 1_000,
            cacheCreationTokens: 1, cacheReadTokens: 2, estimatedUsdPartial: false,
            inputTokens: 3, outputTokens: 4, runsMeasured: 1, runsTotal: 1,
            runsUnmeasured: 0, runsZero: 0, totalTokens: 10, estimatedUsd: 0.5
        )
    }

    private static func task(id: String) -> TaskUsageNode {
        TaskUsageNode(
            taskId: id, chainRootId: id, direct: measurement(), isChainRoot: true,
            kind: "chore", name: "Task \(id)", productId: "prod", runsOutsideWindow: 0,
            status: "done", bySpendClass: [CostBucket(label: "implementation", measurement: measurement())],
            executions: [execution(id: "exec-\(id)")],
            revisions: [], completedAtEpochS: 20, effortCurrent: "medium", inclusive: measurement(),
            prUrl: nil, projectId: "proj", reasoningCurrent: nil, shortId: 1
        )
    }

    private static func execution(id: String) -> ExecutionUsageNode {
        ExecutionUsageNode(
            executionId: id, workItemId: "task", createdAtEpochS: 10, driverSource: .launchTuple,
            kind: "chore_implementation", measurement: measurement(), spendClass: .implementation,
            status: "completed", runs: [run(id: "run-\(id)")], driver: "claude",
            effortLaunched: "medium", finishedAtEpochS: 11, hostId: "local",
            modelLaunched: "opus", prUrl: nil, startedAtEpochS: 10
        )
    }

    private static func run(id: String) -> RunUsageRow {
        let tokens = TokenClasses(
            input: 10, output: 0, cacheCreation: 0, cacheCreation5m: 0, cacheCreation1h: 0, cacheRead: 0
        )
        return RunUsageRow(
            runId: id, coverage: .measured, createdAtEpochS: 10, hostId: "local",
            inputConvention: .net, status: "completed", caveats: [],
            models: [ModelUsage(model: "model", tokens: tokens)], tokens: tokens,
            agentActiveMs: 1_000, finishedAtEpochS: 11, modelObserved: "model", rounds: 1,
            startedAtEpochS: 10, totalTokens: 10, usageUnavailable: nil, estimatedUsd: nil,
            unpriceableCause: nil
        )
    }
}
