import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Decoder and presentation tests for execution duration in Token Usage.
/// Quantiles and coverage counts come from the engine; these tests pin that
/// the app never invents zeros or averages medians.
final class TokenUsageDurationTests: XCTestCase {
    private var decoder: JSONDecoder {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }

    private var encoder: JSONEncoder {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        return encoder
    }

    func testEngineWireDecodesWallExclHostSleepAndDoesNotReadLegacyKey() throws {
        let json = """
        {
          "as_of_epoch_s": 3000,
          "sample_unit": "execution",
          "window_basis": "execution_first_start",
          "complete_active": {
            "metric": "complete_active",
            "coverage": {"measured": 2, "eligible": 3},
            "median_ms": 8000, "p90_ms": 8000, "mean_ms": 8000
          },
          "wall": {
            "metric": "raw_wall",
            "coverage": {"measured": 2, "eligible": 3},
            "median_ms": 60000, "p90_ms": 60000, "mean_ms": 60000
          },
          "censored_age": {
            "metric": "censored_age",
            "coverage": {"measured": 1, "eligible": 1, "censored": 1},
            "median_ms": 120000
          },
          "wall_excl_host_sleep": {
            "metric": "wall_excl_sleep",
            "coverage": {"measured": 1, "eligible": 3},
            "median_ms": 0, "p90_ms": 0, "mean_ms": 0
          },
          "caveats": [{"code": "driver_inferred", "executions": 1}],
          "groups": [{
            "complete_active": {
              "metric": "complete_active",
              "coverage": {"measured": 2, "eligible": 2},
              "median_ms": 8000
            },
            "driver": "claude",
            "driver_source": "launch_tuple",
            "execution_kind": "task_implementation",
            "experiment_arm": "not_recorded",
            "pipeline_stage": "filed_work",
            "wall": {
              "metric": "raw_wall",
              "coverage": {"measured": 2, "eligible": 2},
              "median_ms": 60000
            },
            "wall_excl_host_sleep": {
              "metric": "wall_excl_sleep",
              "coverage": {"measured": 1, "eligible": 2},
              "median_ms": 0
            },
            "driver_label": "claude"
          }]
        }
        """
        let report = try decoder.decode(ExecutionDurationReport.self, from: Data(json.utf8))
        XCTAssertEqual(report.sampleUnit, .execution)
        XCTAssertEqual(report.windowBasis, .executionFirstStart)
        XCTAssertEqual(report.wall.metric, .rawWall)
        XCTAssertEqual(report.wall.medianMs, 60_000)
        XCTAssertEqual(report.completeActive.medianMs, 8_000)
        XCTAssertEqual(report.wallExclHostSleep?.metric, .wallExclSleep)
        XCTAssertEqual(report.wallExclHostSleep?.medianMs, 0)
        XCTAssertNil(report.wallExclSleepAndEngineDown)
        XCTAssertEqual(report.caveats.first?.code, "driver_inferred")
        XCTAssertEqual(report.groups.first?.wallExclHostSleep?.medianMs, 0)
        XCTAssertEqual(report.groups.first?.displayDriver, "claude")

        let encoded = try XCTUnwrap(
            JSONSerialization.jsonObject(with: encoder.encode(report)) as? [String: Any]
        )
        XCTAssertNotNil(encoded["wall_excl_host_sleep"])
        XCTAssertNil(encoded["wall_excl_sleep"])
        let group = try XCTUnwrap(encoded["groups"] as? [[String: Any]]).first
        XCTAssertNotNil(group?["wall_excl_host_sleep"])
        XCTAssertNil(group?["wall_excl_sleep"])

        // The reserved legacy key must not populate the sleep-excluded statistic.
        let legacy = json.replacingOccurrences(
            of: "\"wall_excl_host_sleep\"",
            with: "\"wall_excl_sleep\""
        )
        let ignored = try decoder.decode(ExecutionDurationReport.self, from: Data(legacy.utf8))
        XCTAssertNil(ignored.wallExclHostSleep)
        XCTAssertNil(ignored.groups.first?.wallExclHostSleep)
    }

    func testOlderEngineOmitsDurationOnRowsReport() throws {
        let report = sampleRows(duration: TokenUsageDurationFixtures.mixedDriversReport())
        let encoded = try encoder.encode(report)
        var json = try XCTUnwrap(JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        XCTAssertNotNil(try XCTUnwrap(TokenUsageRowsReport.parse(json)).duration)
        json.removeValue(forKey: "duration")
        let omitted = try XCTUnwrap(TokenUsageRowsReport.parse(json))
        XCTAssertNil(omitted.duration)
        json["duration"] = NSNull()
        XCTAssertNil(try XCTUnwrap(TokenUsageRowsReport.parse(json)).duration)
    }

    func testExperimentExecutionDurationsDecodeAndOlderEngineOmitsThem() throws {
        let outcomes = TokenUsageDurationFixtures.experimentOutcomes()
        let report = ExperimentOutcomesReport(
            masterSwitchOn: true,
            experiments: [ExperimentListEntry(key: "blocking_waits", state: "split")],
            outcomes: ExperimentOutcomes(
                experiment: "blocking_waits",
                comparable: true,
                executionDurations: outcomes
            )
        )
        let encoded = try encoder.encode(report)
        var json = try XCTUnwrap(JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        let decoded = try XCTUnwrap(ExperimentOutcomesReport.parse(json))
        let durations = try XCTUnwrap(decoded.outcomes.executionDurations)
        XCTAssertEqual(durations.basis, outcomes.basis)
        XCTAssertEqual(durations.version, 1)
        XCTAssertEqual(durations.minMeasuredFamilies, 15)
        XCTAssertEqual(durations.groups.count, 2)
        XCTAssertEqual(durations.comparisons.count, 3)
        XCTAssertEqual(durations.groups[0].measuredFamilyCount(for: .rawWall), 18)
        XCTAssertEqual(durations.comparisons[0].medianRelativeChange, 0.25)
        XCTAssertEqual(
            durations.comparisons[2].notComparableReason,
            "treatment has 3 measured families; need 15"
        )

        var outcomesJSON = try XCTUnwrap(json["outcomes"] as? [String: Any])
        outcomesJSON.removeValue(forKey: "execution_durations")
        json["outcomes"] = outcomesJSON
        let old = try XCTUnwrap(ExperimentOutcomesReport.parse(json))
        XCTAssertNil(old.outcomes.executionDurations)
    }

    func testExperimentDurationAvailabilityUsesLoadingFailureAndOlderEngineCorrectly() throws {
        let oldReport = ExperimentOutcomesReport(
            masterSwitchOn: true,
            experiments: [ExperimentListEntry(key: "alpha", state: "split")],
            outcomes: ExperimentOutcomes(experiment: "alpha")
        )
        let old = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha", usageReport: nil, outcomesReport: oldReport, estimateUsd: false
        )
        XCTAssertEqual(old.executionDurationsState, .olderEngine)
        XCTAssertNil(old.executionDurations)

        let loading = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha", usageReport: nil, outcomesReport: nil, estimateUsd: false,
            outcomesLoading: true, outcomesError: nil
        )
        XCTAssertEqual(loading.executionDurationsState, .loading)

        let failed = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha", usageReport: nil, outcomesReport: nil, estimateUsd: false,
            outcomesLoading: false, outcomesError: "engine unavailable"
        )
        XCTAssertEqual(failed.executionDurationsState, .failed("engine unavailable"))

        let outcomes = TokenUsageDurationFixtures.experimentOutcomes()
        let currentReport = ExperimentOutcomesReport(
            masterSwitchOn: true,
            experiments: [ExperimentListEntry(key: "alpha", state: "split")],
            outcomes: ExperimentOutcomes(experiment: "alpha", executionDurations: outcomes)
        )
        let current = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha", usageReport: nil, outcomesReport: currentReport, estimateUsd: false
        )
        XCTAssertEqual(current.executionDurationsState, .reported(outcomes))
        XCTAssertEqual(current.executionDurations, outcomes)

        // Loading or failing must not turn a different experiment's reply into
        // this experiment's older-engine state.
        let otherReport = ExperimentOutcomesReport(
            masterSwitchOn: true,
            experiments: [ExperimentListEntry(key: "beta", state: "split")],
            outcomes: ExperimentOutcomes(experiment: "beta")
        )
        let other = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha", usageReport: nil, outcomesReport: otherReport, estimateUsd: false
        )
        XCTAssertEqual(other.executionDurationsState, .pending)
    }

    func testCollapsedSummaryPairsEachMedianWithItsOwnCoverage() {
        let summary = TokenUsageDurationDetailView.summary(
            for: TokenUsageDurationFixtures.mixedDriversReport()
        )
        XCTAssertEqual(
            summary,
            "Wall median 1d 1h (8/10) · Active median 21m (6/10)"
        )
    }

    func testSnapshotPassesEngineDurationFieldsWithoutRewritingQuantiles() throws {
        let outcomes = TokenUsageDurationFixtures.experimentOutcomes()
        let report = ExperimentOutcomesReport(
            masterSwitchOn: true,
            experiments: [ExperimentListEntry(key: "blocking_waits", state: "split")],
            outcomes: ExperimentOutcomes(
                experiment: "blocking_waits",
                arms: [
                    ArmOutcomes(arm: "treatment", outcomes: FamilyOutcomeMetrics(), byDriver: []),
                    ArmOutcomes(arm: "control", outcomes: FamilyOutcomeMetrics(), byDriver: []),
                ],
                comparable: true,
                executionDurations: outcomes
            )
        )
        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "blocking_waits", usageReport: nil, outcomesReport: report, estimateUsd: false
        )
        XCTAssertEqual(snapshot.executionDurations, outcomes)
        XCTAssertEqual(snapshot.executionDurations?.report.wall.medianMs, outcomes.report.wall.medianMs)
        XCTAssertEqual(snapshot.executionDurations?.comparisons[0].medianMs, 10_000)
        XCTAssertEqual(snapshot.executionDurations?.comparisons[0].medianRelativeChange, 0.25)

        let sol = ExperimentComparisonBuilder.previewSnapshotForDeltaColors()
        // Sol comparison and fixtures without a duration object leave the field nil.
        XCTAssertNil(sol.executionDurations)
    }

    func testFormatterMatchesCLILabelsUnitsAndDoesNotInventZero() {
        XCTAssertEqual(
            TokenUsageFormatter.durationMetricLabel(.rawWall),
            "raw wall (includes sleep)"
        )
        XCTAssertEqual(
            TokenUsageFormatter.durationMetricLabel(.wallExclSleep),
            "wall excluding sleep"
        )
        XCTAssertEqual(
            TokenUsageFormatter.durationMetricLabel(.wallExclSleepAndEngineDown),
            "wall excluding sleep/down (diag)"
        )
        XCTAssertEqual(
            TokenUsageFormatter.durationMetricLabel(.completeActive),
            "complete active (raw)"
        )
        XCTAssertEqual(
            TokenUsageFormatter.durationMetricLabel(.sleepCleanActive),
            "sleep-clean active"
        )
        XCTAssertEqual(
            TokenUsageFormatter.durationMetricLabel(.censoredAge),
            "ongoing age"
        )
        XCTAssertEqual(TokenUsageFormatter.durationWindowBasisLabel(.executionFirstStart), "execution first start")
        XCTAssertEqual(TokenUsageFormatter.durationSampleUnitLabel(.execution), "execution")

        XCTAssertEqual(TokenUsageFormatter.durationMs(0).text, "0s")
        XCTAssertFalse(TokenUsageFormatter.durationMs(0).isUnknown)
        XCTAssertEqual(TokenUsageFormatter.durationMs(45_000).text, "45s")
        XCTAssertEqual(TokenUsageFormatter.durationMs(60_000).text, "1m")
        XCTAssertEqual(TokenUsageFormatter.durationMs(90_000_000).text, "1d 1h")
        XCTAssertTrue(TokenUsageFormatter.durationMs(nil).isUnknown)
        XCTAssertEqual(TokenUsageFormatter.durationMs(nil).text, "—")
        XCTAssertEqual(TokenUsageFormatter.durationMsOrUnknown(nil), "unknown")
        XCTAssertEqual(TokenUsageFormatter.durationMsOrUnknown(0), "0s")

        let empty = TokenUsageDurationFixtures.emptyStatistic(.rawWall, eligible: 4)
        let emptyFigure = TokenUsageFormatter.durationDistribution(empty)
        XCTAssertTrue(emptyFigure.isUnknown)
        XCTAssertEqual(emptyFigure.annotation, "no measured samples")
        XCTAssertNotEqual(emptyFigure.text, "0s")
        XCTAssertFalse(emptyFigure.display.contains("median 0s"))

        let measuredZero = TokenUsageDurationFixtures.measuredStatistic(
            .wallExclSleep, medianMs: 0, p90Ms: 0, meanMs: 0, measured: 1, eligible: 3
        )
        XCTAssertEqual(
            TokenUsageFormatter.durationDistribution(measuredZero).text,
            "median 0s, p90 0s, mean 0s"
        )

        let mixedQuantiles = DurationStatistic(
            coverage: DurationCoverage(eligible: 3, measured: 1),
            metric: .rawWall,
            medianMs: 60_000
        )
        XCTAssertEqual(
            TokenUsageFormatter.durationDistribution(mixedQuantiles).text,
            "median 1m, p90 unknown, mean unknown"
        )

        XCTAssertEqual(TokenUsageFormatter.signedDurationMs(10_000).text, "+10s")
        XCTAssertEqual(TokenUsageFormatter.signedDurationMs(-5_000).text, "-5s")
        XCTAssertEqual(TokenUsageFormatter.signedDurationMs(0).text, "0s")
        XCTAssertTrue(TokenUsageFormatter.signedDurationMs(nil).isUnknown)
        XCTAssertEqual(TokenUsageFormatter.durationRelativeChange(0.25), "+25.0%")
        XCTAssertEqual(
            TokenUsageFormatter.durationRelativeChange(nil),
            "unknown (zero control median)"
        )
        XCTAssertEqual(TokenUsageFormatter.durationShare(0.10).text, "10.0%")
        XCTAssertEqual(TokenUsageFormatter.durationShare(nil).text, "—")

        XCTAssertEqual(
            TokenUsageFormatter.durationCorrection(
                DurationCorrection(quality: .uncertainExit, pointMs: nil, lowerBoundMs: 0, upperBoundMs: 5_000)
            ),
            "uncertain_exit; point unknown ms; bounds [0, 5000] ms"
        )
        XCTAssertEqual(
            TokenUsageFormatter.durationCorrection(
                DurationCorrection(quality: .measured, pointMs: 0, lowerBoundMs: 0, upperBoundMs: 0)
            ),
            "measured; point 0 ms; bounds [0, 0] ms"
        )
    }

    func testSharedActiveTimingAndDiagnosticFormattingMatchesCLI() {
        let summary = ActiveTimingSummary(
            executionsSleepClean: 3,
            executionsSleepOverlapConfirmed: 1,
            executionsSleepOverlapUnknown: 2,
            turnsAbsentBounds: 4,
            turnsPartialSleepBracket: 1
        )
        XCTAssertEqual(
            TokenUsageFormatter.activeTimingSummary(summary),
            "Active timing: 3 sleep-clean, 1 sleep-overlap confirmed (excluded from sleep-clean), 2 sleep-overlap unknown (turns: 4 absent bounds, 1 partial sleep bracket)"
        )

        let timing = ExecutionActiveTiming(
            complete: true,
            sleepClean: true,
            sleepOverlap: .clean,
            turnsMeasured: 2,
            turnsSleepClean: 2,
            rawActiveMs: 5_000
        )
        XCTAssertEqual(
            TokenUsageFormatter.executionActiveTiming(timing),
            "raw 5000 ms; complete; sleep_overlap clean; turns: 2 measured (2 clean, 0 sleep, 0 unknown)"
        )

        XCTAssertEqual(
            TokenUsageFormatter.durationTimingBounds(nil, 5_000),
            "unknown"
        )
        XCTAssertEqual(
            TokenUsageFormatter.durationTimingBounds(0, 5_000),
            "[0, 5000]"
        )
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        let now = Date(timeIntervalSince1970: 1_797_260_400) // Dec 14, 2026 09:00 CST
        let timestamp = TokenUsageFormatter.localTimestampString(epochS: 1_800_000_000, now: now, calendar: calendar)
        XCTAssertEqual(timestamp, "Jan 15, 2027, 2 AM")
        XCTAssertFalse(timestamp.contains("UTC"))
        XCTAssertFalse(timestamp.contains("2027-"))
    }

    func testCoverageStringMatchesCLIAndNamesSleepOverlapExclusions() {
        let coverage = DurationCoverage(
            censored: 1, eligible: 10, excluded: 2, invalid: 0,
            measured: 3, missing: 4, neverStarted: 0, partial: 1, pending: 0, unsupported: 0
        )
        XCTAssertEqual(
            TokenUsageFormatter.durationCoverage(coverage),
            "3 measured / 10 eligible, 2 excluded (sleep overlap); 4 missing, 1 partial, 0 unsupported, 0 invalid; 1 censored, 0 never started, 0 pending"
        )
        let noneExcluded = DurationCoverage(eligible: 3, measured: 1, missing: 2)
        XCTAssertEqual(
            TokenUsageFormatter.durationCoverage(noneExcluded),
            "1 measured / 3 eligible; 2 missing, 0 partial, 0 unsupported, 0 invalid; 0 censored, 0 never started, 0 pending"
        )
        XCTAssertFalse(TokenUsageFormatter.durationCoverage(noneExcluded).contains("excluded"))
    }

    func testFixturesDoNotAverageGroupMediansIntoTheHeadline() {
        let report = TokenUsageDurationFixtures.mixedDriversReport()
        XCTAssertEqual(report.wall.medianMs, 90_000_000)
        XCTAssertEqual(report.groups[0].wall.medianMs, 7_200_000)
        XCTAssertEqual(report.groups[1].wall.medianMs, 90_000_000)
        let averaged = ((report.groups[0].wall.medianMs ?? 0) + (report.groups[1].wall.medianMs ?? 0)) / 2
        XCTAssertNotEqual(report.wall.medianMs, averaged)
        XCTAssertEqual(TokenUsageFormatter.durationMs(report.wall.medianMs).text, "1d 1h")
        XCTAssertEqual(TokenUsageFormatter.durationMs(report.groups[0].wall.medianMs).text, "2h")
        XCTAssertEqual(report.groups[0].statistics.map(\.metric), [
            .rawWall, .completeActive, .wallExclSleep, .sleepCleanActive,
        ])
        XCTAssertEqual(
            TokenUsageFormatter.durationDistribution(report.groups[1].completeActive).annotation,
            "no measured samples"
        )
        XCTAssertNil(report.unavailableReason)

        let empty = TokenUsageDurationFixtures.emptySamplesReport()
        XCTAssertNil(empty.wall.medianMs)
        XCTAssertEqual(empty.wall.coverage.measured, 0)
        XCTAssertEqual(empty.wall.coverage.eligible, 4)

        let unavailable = TokenUsageDurationFixtures.unavailableReport()
        XCTAssertEqual(
            unavailable.unavailableReason,
            "model filter does not define an unambiguous execution cohort"
        )
        XCTAssertNil(unavailable.wall.medianMs)
    }

    func testCaptureScenesParseDurationAndExperimentDuration() {
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=duration"]),
            .duration
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=duration-partial"]),
            .durationPartial
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=duration-unavailable"]),
            .durationUnavailable
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=duration-empty"]),
            .durationEmpty
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=experiments-duration"]),
            .experimentsDuration
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=experiments-duration-unavailable"]),
            .experimentsDurationUnavailable
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=experiments-duration-loading"]),
            .experimentsDurationLoading
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=experiments-duration-failed"]),
            .experimentsDurationFailed
        )
        XCTAssertTrue(TokenUsageCaptureScene.duration.isDurationFixture)
        XCTAssertTrue(TokenUsageCaptureScene.durationUnavailable.isDurationFixture)
        XCTAssertTrue(TokenUsageCaptureScene.experimentsDuration.isExperiments)
        XCTAssertEqual(TokenUsageCaptureScene.duration.initialTab, .breakdown)
        XCTAssertEqual(TokenUsageCaptureScene.experimentsDuration.initialTab, .experiments)
    }

    @MainActor
    func testDurationFixturesRenderVisibleContent() throws {
        let destinations = try outputDirectory()
        let cases: [(String, ExecutionDurationReport?)] = [
            ("mixed", TokenUsageDurationFixtures.mixedDriversReport()),
            ("partial", TokenUsageDurationFixtures.partialCoverageReport()),
            ("empty", TokenUsageDurationFixtures.emptySamplesReport()),
            ("unavailable", TokenUsageDurationFixtures.unavailableReport()),
            ("omitted", nil),
        ]
        for (name, report) in cases {
            let root = TokenUsageDurationDetailView(report: report, initiallyExpanded: true)
                .frame(width: 1180, height: 900)
                .background(Color(nsColor: .windowBackgroundColor))
            let host = NSHostingView(rootView: root)
            host.frame = NSRect(x: 0, y: 0, width: 1180, height: 900)
            host.layoutSubtreeIfNeeded()
            guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else {
                throw XCTSkip("bitmapImageRepForCachingDisplay returned nil")
            }
            host.cacheDisplay(in: host.bounds, to: rep)
            if isUniformlyBlank(rep) {
                throw XCTSkip("render came back uniformly blank; host does not support offscreen SwiftUI rendering")
            }
            let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
            try data.write(to: destinations.appendingPathComponent("duration-\(name).png"))
        }
    }

    @MainActor
    func testExperimentDurationFixtureRendersGuardrailsAndUnavailable() throws {
        var populated = ExperimentComparisonBuilder.previewSnapshotForDeltaColors()
        populated.executionDurationsState = .reported(TokenUsageDurationFixtures.experimentOutcomes())
        var loading = populated
        loading.executionDurationsState = .loading
        var failed = populated
        failed.executionDurationsState = .failed("engine unavailable")
        var omitted = populated
        omitted.executionDurationsState = .olderEngine
        let destinations = try outputDirectory()
        let cases = [
            ("populated", populated),
            ("loading", loading),
            ("failed", failed),
            ("unavailable", omitted),
        ]
        for (name, snapshot) in cases {
            let root = TokenUsageExperimentsView(
                snapshot: snapshot,
                loading: false,
                connected: true,
                onDrillDown: { _, _ in },
                onJumpToOverTime: { _ in }
            )
            .frame(width: 1180, height: 1800)
            .background(Color(nsColor: .windowBackgroundColor))
            let host = NSHostingView(rootView: root)
            host.frame = NSRect(x: 0, y: 0, width: 1180, height: 1800)
            host.layoutSubtreeIfNeeded()
            guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else {
                throw XCTSkip("bitmapImageRepForCachingDisplay returned nil")
            }
            host.cacheDisplay(in: host.bounds, to: rep)
            if isUniformlyBlank(rep) {
                throw XCTSkip("render came back uniformly blank; host does not support offscreen SwiftUI rendering")
            }
            let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
            try data.write(to: destinations.appendingPathComponent("experiments-duration-\(name).png"))
        }
    }

    private func sampleRows(duration: ExecutionDurationReport?) -> TokenUsageRowsReport {
        TokenUsageRowsReport(
            captureStartEpochS: 1,
            coverage: UsageCoverage(
                runsComplete: 0, runsPartial: 0, runsTotal: 0,
                runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [], runsPriceable: nil
            ),
            generatedAtEpochS: 2,
            overall: .empty,
            runCap: 5_000,
            sinceEpochS: 1,
            spansCaptureBoundary: false,
            truncated: false,
            untilEpochS: 2,
            dimensionValues: [],
            groupBy: [],
            groups: [],
            pricingGaps: [],
            taskless: [],
            tasks: [],
            duration: duration
        )
    }

    private func outputDirectory() throws -> URL {
        if let undeclared = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"], !undeclared.isEmpty {
            let url = URL(fileURLWithPath: undeclared, isDirectory: true)
            try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
            return url
        }
        let temporaryDirectory = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        )
        let dest = temporaryDirectory.appendingPathComponent(
            "boss-token-usage-duration-\(UUID().uuidString)",
            isDirectory: true
        )
        try FileManager.default.createDirectory(at: dest, withIntermediateDirectories: true)
        return dest
    }

    private func isUniformlyBlank(_ rep: NSBitmapImageRep) -> Bool {
        guard let bytes = rep.bitmapData, rep.samplesPerPixel >= 3 else { return true }
        var first: [UInt8]?
        for y in stride(from: 0, to: rep.pixelsHigh, by: 8) {
            for x in stride(from: 0, to: rep.pixelsWide, by: 8) {
                let offset = y * rep.bytesPerRow + x * rep.samplesPerPixel
                let pixel = [bytes[offset], bytes[offset + 1], bytes[offset + 2]]
                if let seen = first {
                    if pixel != seen { return false }
                } else {
                    first = pixel
                }
            }
        }
        return true
    }
}
