import XCTest
@testable import Boss

final class TokenUsageSeriesMapperTests: XCTestCase {
    func testBedrockSeriesPreservesMeteredUsdAndAllFourClasses() {
        let mapper = makeMapper(TokenUsageBedrockCapture.series())
        XCTAssertEqual(mapper.groupLabels, ["Bedrock"])
        XCTAssertEqual(mapper.tokenBarsByGroup().first?.value, 12_500_000)
        XCTAssertEqual(mapper.usdBars().first?.value, 3.10)
        XCTAssertEqual(mapper.hoverUsd(0).rows.first?.value, "est. $3.10")
        XCTAssertTrue(mapper.usdFlags().isEmpty)
        XCTAssertTrue(mapper.usdCaption(.total).contains("metered token rates"))
        let measurement = TokenUsageBedrockCapture.measurement()
        XCTAssertEqual(UsageTokenClass.input.tokens(measurement), 2_000_000)
        XCTAssertEqual(UsageTokenClass.cacheWrite.tokens(measurement), 400_000)
        XCTAssertEqual(UsageTokenClass.cacheRead.tokens(measurement), 10_000_000)
        XCTAssertEqual(UsageTokenClass.output.tokens(measurement), 100_000)
        let models = makeMapper(TokenUsageBedrockCapture.series(byModel: true, multiple: true))
        XCTAssertEqual(models.groupLabels, ["global.amazon.ergo-1.0", "us.amazon.ergo-1.0"])
        XCTAssertEqual(models.usdBars().map(\.value), [3.10, 3.41])
        XCTAssertTrue(models.usdCaption(.total).contains("30-minute"))
    }

    // 2026-11-02T00:00:00Z, a Monday; a day is 86_400 s.
    private let day0: Int64 = 1_793_577_600
    private let day: Int64 = 86_400

    func testBoundaryBucketTitlesAndTicksShareChartCalendar() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let now = try XCTUnwrap(FriendlyDate.parse("2026-12-14T18:00:00Z"))
        for (width, raw, zone, title, tick) in [
            (UsageBucketWidth.hour, "2026-11-02T00:00:00Z", nil, "Nov 1, 6 PM", "Nov 1, 6 PM"),
            (.week, "2026-11-02T00:00:00Z", nil, "Week of Nov 2", "Nov 2"),
            (.month, "2026-11-01T00:00:00Z", nil, "November", "Nov"),
            (.day, "2026-11-02T00:00:00Z", nil, "Nov 2", "Nov 2"),
            (.day, "2026-11-02T06:00:00Z", "America/Chicago", "Nov 2", "Nov 2"),
        ] as [(UsageBucketWidth, String, String?, String, String)] {
            let epoch = Int64(try XCTUnwrap(FriendlyDate.parse(raw)).timeIntervalSince1970)
            var data = report(buckets: [(epoch, [cell()])], width: width, until: epoch + day,
                              spansCapture: true, captureStart: epoch + 3600)
            data.timeZone = zone
            let mapper = UsageSeriesMapper(report: data, plotCalendar: calendar)
            XCTAssertEqual(mapper.title(forBucket: 0, now: now), title)
            XCTAssertEqual(UsageSeriesGeometry.axisTickLabel(mapper.plotSpans[0].start, width: width, now: now, calendar: calendar), tick)
            let shade = try XCTUnwrap(mapper.shades(includeCompletedTask: false).first)
            XCTAssertEqual(shade.label, "No token data before \(FriendlyDate.dateOnly(shade.to, calendar: calendar))")
            XCTAssertEqual(shade.boundary.timeIntervalSince1970, Double(epoch + 3600))
        }
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "Asia/Kolkata"))
        let mapper = UsageSeriesMapper(report: report(buckets: [(day0, [cell()])], width: .hour), plotCalendar: calendar)
        XCTAssertEqual(mapper.plotSpans[0].start, Date(timeIntervalSince1970: Double(day0)))
        XCTAssertEqual(calendar.component(.minute, from: mapper.plotSpans[0].start), 30)
        XCTAssertEqual(mapper.plotSpans[0].end.timeIntervalSince(mapper.plotSpans[0].start), 3600)
    }

    func testHourBarExtentsStackAndGroupInsideRealBucket() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "Asia/Kolkata"))
        let mapper = UsageSeriesMapper(report: report(buckets: [(day0, [cell()])], width: .hour), plotCalendar: calendar)
        let span = mapper.plotSpans[0]
        let bars = [
            UsageBarPoint(bucketIndex: 0, seriesKey: "a", series: "A", x: span.start, value: 30),
            UsageBarPoint(bucketIndex: 0, seriesKey: "b", series: "B", x: span.start, value: 70)
        ]
        let stacked = UsageSeriesGeometry.barRectangles(bars, spans: mapper.plotSpans, sideBySide: false)
        XCTAssertEqual(stacked[0].span.mid, span.mid)
        XCTAssertEqual(stacked[1].span, stacked[0].span)
        XCTAssertEqual(stacked[1].baseline, 30)
        XCTAssertEqual(stacked[1].baseline + stacked[1].bar.value, 100)
        XCTAssertGreaterThan(stacked[0].span.start, span.start)
        XCTAssertLessThan(stacked[0].span.end, span.end)
        let grouped = UsageSeriesGeometry.barRectangles(bars, spans: mapper.plotSpans, sideBySide: true)
        XCTAssertEqual(grouped[0].span.end, grouped[1].span.start)
        XCTAssertEqual(grouped[0].baseline, 0)
        XCTAssertEqual(grouped[1].baseline, 0)
        XCTAssertLessThan(grouped[0].span.mid, span.mid)
        XCTAssertGreaterThan(grouped[1].span.mid, span.mid)
    }

    // MARK: - Fixtures

    private var utcCalendar: Calendar {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(secondsFromGMT: 0)!
        return calendar
    }

    /// Chart space is UTC here so expectations do not depend on the host zone.
    private func makeMapper(_ report: TokenUsageSeriesReport) -> UsageSeriesMapper {
        UsageSeriesMapper(report: report, plotCalendar: utcCalendar)
    }

    private func measurement(
        measured: UInt32 = 2,
        total: UInt32 = 2,
        tokens: Int64 = 1_000,
        input: Int64? = 400,
        output: Int64? = 300,
        cacheWrite: Int64? = 100,
        cacheRead: Int64? = 200,
        partial: Bool = false,
        usd: Double? = nil,
        usdPartial: Bool = false
    ) -> CostMeasurement {
        CostMeasurement(
            usageUnavailable: [],
            tokensPartial: partial,
            agentActiveMs: 0,
            cacheCreationTokens: cacheWrite,
            cacheReadTokens: cacheRead,
            estimatedUsdPartial: usdPartial,
            inputTokens: input,
            outputTokens: output,
            runsMeasured: measured,
            runsTotal: total,
            runsUnmeasured: total - measured,
            runsZero: 0,
            totalTokens: tokens,
            estimatedUsd: usd
        )
    }

    private func cell(
        _ group: String = "(all)",
        measurement: CostMeasurement? = nil,
        ratios: UsageRatios = UsageRatios(),
        share: Double? = nil,
        executions: UInt32 = 1,
        tasks: UInt32 = 0,
        prs: UInt32 = 0
    ) -> UsageCell {
        UsageCell(
            distinctPrs: prs,
            executionsCompleted: executions,
            group: group,
            measurement: measurement ?? self.measurement(),
            ratios: ratios,
            tasksCompleted: tasks,
            tasksCompletedCost: .empty,
            shareOfBucketTotalTokens: share
        )
    }

    private func report(
        buckets: [(Int64, [UsageCell])],
        groups: [String] = ["(all)"],
        groupBy: UsageDimension? = nil,
        labels: [String: String] = [:],
        width: UsageBucketWidth = .day,
        since: Int64? = nil,
        until: Int64? = nil,
        notes: [UsageSeriesNote] = [],
        spansCapture: Bool = false,
        captureStart: Int64 = 0,
        dimensionFrom: Int64? = nil,
        excludedFromActiveHour: UInt32 = 0
    ) -> TokenUsageSeriesReport {
        TokenUsageSeriesReport(
            bucketSecs: width == .day ? 86_400 : (width == .hour ? 3_600 : (width == .week ? 604_800 : 2_592_000)),
            bucketWidth: width,
            captureStartEpochS: captureStart,
            coverage: UsageSeriesCoverage(
                byCaveat: [],
                notes: notes,
                runsExcludedFromActiveHour: excludedFromActiveHour,
                dataFromEpochS: nil,
                dimensionFromEpochS: dimensionFrom
            ),
            generatedAtEpochS: until ?? day0 + 10 * day,
            sinceEpochS: since ?? day0,
            spansCaptureBoundary: spansCapture,
            untilEpochS: until ?? day0 + 10 * day,
            buckets: buckets.map { UsageBucket(startEpochS: $0.0, cells: $0.1) },
            groups: groups,
            pricingGaps: [],
            groupBy: groupBy,
            groupLabels: labels
        )
    }

    func testCoordinatorSlicesAreDisclosedAndExcludedFromPerRunChart() {
        let worker = cell("task", ratios: UsageRatios(tokensPerRun: 500))
        let coordinator = cell("coordinator", measurement: measurement(measured: 3, total: 4))
        let background = cell("bg_coordinator", measurement: measurement(measured: 1, total: 2))
        let mapper = makeMapper(report(
            buckets: [(day0, [worker, coordinator, background])],
            groups: ["task", "coordinator", "bg_coordinator"],
            groupBy: .executionKind,
            labels: [
                "task": "Task",
                "coordinator": "Coordinator",
                "bg_coordinator": "Background Coordinator",
            ]
        ))
        XCTAssertEqual(mapper.normalizedSegments(.perRun).map(\.series), ["Task"])
        XCTAssertEqual(mapper.workBars(metric: .runs).map(\.value), [2, 4, 2])
        XCTAssertEqual(UsageWorkMetric.runs.title, "Runs + slices")
        XCTAssertEqual(
            mapper.normalizerCaption(.perRun),
            "Measured worker tokens divided by measured worker runs in the bucket. Coordinator and Background Coordinator hourly/model slices are excluded."
        )
        for metric: UsageWorkMetric? in [nil, .runs] {
            XCTAssertTrue(
                mapper.workCaption(metric: metric)
                    .contains("worker runs and Coordinator / Background Coordinator hourly/model slices")
            )
        }
        XCTAssertFalse(mapper.workCaption(metric: .tasksCompleted).contains("slices"))
    }

    // MARK: - Decoding

    func testParseKeepsGroupLabelKeysVerbatimAndNullRatiosNil() throws {
        let json = """
        {
          "bucket_secs": 86400, "bucket_width": "day", "capture_start_epoch_s": 5,
          "coverage": {"by_caveat": [{"code": "gross_input", "runs": 2}],
                       "notes": [{"code": "capture_started", "epoch_s": 5, "detail": "d"}],
                       "runs_excluded_from_active_hour": 3,
                       "data_from_epoch_s": 5, "dimension_from_epoch_s": null},
          "generated_at_epoch_s": 9, "since_epoch_s": 1, "spans_capture_boundary": true,
          "until_epoch_s": 9, "group_by": "task_kind",
          "groups": ["chore_implementation"], "pricing_gaps": [],
          "group_labels": {"chore_implementation": "Chore implementation"},
          "buckets": [{"start_epoch_s": 0, "cells": [{
            "distinct_prs": 1, "executions_completed": 2, "group": "chore_implementation",
            "measurement": {"usage_unavailable": [], "tokens_partial": false, "agent_active_ms": 0,
              "cache_creation_tokens": null, "cache_read_tokens": null, "estimated_usd_partial": false,
              "input_tokens": null, "output_tokens": null, "runs_measured": 0, "runs_total": 3,
              "runs_unmeasured": 3, "runs_zero": 0, "total_tokens": 0, "estimated_usd": null},
            "ratios": {"tokens_per_active_hour": null, "tokens_per_completed_execution": null,
              "tokens_per_completed_task": null, "tokens_per_pr": null, "tokens_per_run": 12.5},
            "tasks_completed": 0, "tasks_completed_cost": {"usage_unavailable": [], "tokens_partial": false,
              "agent_active_ms": 0, "cache_creation_tokens": null, "cache_read_tokens": null,
              "estimated_usd_partial": false, "input_tokens": null, "output_tokens": null, "runs_measured": 0,
              "runs_total": 0, "runs_unmeasured": 0, "runs_zero": 0, "total_tokens": 0, "estimated_usd": null},
            "share_of_bucket_total_tokens": null}]}]
        }
        """
        let object = try JSONSerialization.jsonObject(with: Data(json.utf8))
        let parsed = try XCTUnwrap(TokenUsageSeriesReport.parse(object))
        XCTAssertEqual(parsed.groupBy, .taskKind)
        XCTAssertEqual(parsed.groupLabels["chore_implementation"], "Chore implementation")
        XCTAssertEqual(parsed.coverage.runsExcludedFromActiveHour, 3)
        let decoded = try XCTUnwrap(parsed.buckets.first?.cells.first)
        XCTAssertNil(decoded.ratios.tokensPerActiveHour)
        XCTAssertEqual(decoded.ratios.tokensPerRun, 12.5)
        XCTAssertNil(decoded.shareOfBucketTotalTokens)
        XCTAssertNil(decoded.measurement.inputTokens, "an unreported class stays nil, never 0")
    }

    private func emptySeriesJSON(extra: String = "") -> String {
        """
        {
          "bucket_secs": 86400, "bucket_width": "day", "capture_start_epoch_s": 5,
          "coverage": {"by_caveat": [], "notes": [], "runs_excluded_from_active_hour": 0,
                       "data_from_epoch_s": null, "dimension_from_epoch_s": null},
          "generated_at_epoch_s": 9, "since_epoch_s": 1, "spans_capture_boundary": false,
          "until_epoch_s": 9, "group_by": "experiment_arm", "groups": ["control", "treatment"],
          "pricing_gaps": [], "group_labels": {"control": "control", "treatment": "treatment"},
          "buckets": []\(extra)
        }
        """
    }

    func testParseReadsObservedExperimentsAndTheirArmCounts() throws {
        let extra = """
        , "observed_experiments": [
          {"experiment": "batched_search", "arms": [
            {"arm": "control", "runs": 7, "families": 3},
            {"arm": "treatment", "runs": 9, "families": 4}]}]
        """
        let object = try JSONSerialization.jsonObject(with: Data(emptySeriesJSON(extra: extra).utf8))
        let parsed = try XCTUnwrap(TokenUsageSeriesReport.parse(object))
        XCTAssertEqual(parsed.groupBy, .experimentArm)
        XCTAssertEqual(parsed.groups, ["control", "treatment"])
        XCTAssertEqual(parsed.observedExperiments.map(\.experiment), ["batched_search"])
        XCTAssertEqual(parsed.observedExperiments.first?.arms.map(\.arm), ["control", "treatment"])
        XCTAssertEqual(parsed.observedExperiments.first?.arms.map(\.runs), [7, 9])
    }

    func testParseOfAReplyWithoutObservedExperimentsStillDecodes() throws {
        let object = try JSONSerialization.jsonObject(with: Data(emptySeriesJSON().utf8))
        let parsed = try XCTUnwrap(TokenUsageSeriesReport.parse(object))
        XCTAssertEqual(parsed.observedExperiments, [])
        XCTAssertEqual(parsed.groupLabels["treatment"], "treatment")
    }

    func testExperimentArmGroupsUseTheEngineLabelsAndKeepTheMissingArmAsAGap() {
        let treatment = cell("treatment", ratios: UsageRatios(tokensPerRun: 300))
        let control = cell("control", ratios: UsageRatios())
        let mapper = makeMapper(report(
            buckets: [(day0, [treatment, control]), (day0 + day, [treatment])],
            groups: ["treatment", "control"],
            groupBy: .experimentArm,
            labels: ["treatment": "treatment", "control": "control"]
        ))
        XCTAssertEqual(mapper.groupLabels, ["treatment", "control"])
        // Only the cells the engine measured are drawn: no zero is invented
        // for the control arm's missing ratio or its absent second bucket.
        let segments = mapper.normalizedSegments(.perRun)
        XCTAssertEqual(segments.map(\.series), ["treatment"])
        XCTAssertEqual(segments.first?.points.count, 2)
    }

    func testGroupingByExperimentArmDefaultsTheNormalizerToPerRunOnly() {
        XCTAssertEqual(UsageNormalizer.defaultNormalizer(groupingBy: .experimentArm, current: .perActiveHour), .perRun)
        XCTAssertEqual(UsageNormalizer.defaultNormalizer(groupingBy: .experimentArm, current: .perPr), .perRun)
        XCTAssertEqual(UsageNormalizer.defaultNormalizer(groupingBy: .pipelineStage, current: .perActiveHour), .perActiveHour)
        XCTAssertEqual(UsageNormalizer.defaultNormalizer(groupingBy: nil, current: .perCompletedTask), .perCompletedTask)
    }

    func testParseRejectsAPayloadThatIsNotAnObject() {
        XCTAssertNil(TokenUsageSeriesReport.parse([1, 2, 3]))
    }

    // MARK: - Geometry

    func testDayBucketsSpanOneDayAndMonthBucketsFollowTheCalendar() {
        let dayMapper = makeMapper(report(buckets: [(day0, [cell()])]))
        XCTAssertEqual(dayMapper.spans[0].end.timeIntervalSince(dayMapper.spans[0].start), 86_400)
        // 2026-02-01T00:00:00Z is 1_769_904_000; February 2026 has 28 days.
        let monthMapper = makeMapper(report(buckets: [(1_769_904_000, [cell()])], width: .month))
        XCTAssertEqual(monthMapper.spans[0].end.timeIntervalSince(monthMapper.spans[0].start), 28 * 86_400)
    }

    func testDomainStartsAtTheFirstBucketNotTheRequestedEpochAndReachesUntil() throws {
        let mapper = makeMapper(report(
            buckets: [(day0, [cell()]), (day0 + 2 * day, [cell()])],
            since: 0,
            until: day0 + 9 * day
        ))
        let domain = try XCTUnwrap(mapper.domain)
        XCTAssertEqual(domain.lowerBound, UsageSeriesGeometry.date(day0))
        XCTAssertEqual(domain.upperBound, UsageSeriesGeometry.date(day0 + 9 * day))
    }

    // MARK: - Tokens card

    func testUnmeasuredBucketIsFlaggedNoDataAndNeverDrawnAsAZeroBar() {
        let unmeasured = measurement(measured: 0, total: 3, tokens: 0, input: nil, output: nil, cacheWrite: nil, cacheRead: nil)
        let mapper = makeMapper(report(buckets: [
            (day0, [cell(measurement: unmeasured)]),
            (day0 + day, [cell()]),
        ]))
        XCTAssertEqual(mapper.tokenBarsByGroup().map(\.bucketIndex), [1])
        XCTAssertTrue(mapper.tokenBarsByClass().allSatisfy { $0.bucketIndex == 1 })
        let flags = mapper.tokenFlags(byClass: false)
        XCTAssertEqual(flags.map(\.kind), [.noData])
        XCTAssertEqual(flags.first?.bucketIndex, 0)
        XCTAssertTrue(flags.first?.detail.contains("not zero") == true)
    }

    func testMeasuredZeroIsDrawnAsAZeroBarNotFlagged() {
        let zero = measurement(measured: 1, total: 1, tokens: 0, input: 0, output: 0, cacheWrite: 0, cacheRead: 0)
        let mapper = makeMapper(report(buckets: [(day0, [cell(measurement: zero)])]))
        XCTAssertEqual(mapper.tokenBarsByGroup().map(\.value), [0])
        XCTAssertTrue(mapper.tokenFlags(byClass: false).isEmpty)
    }

    func testPartialBucketKeepsItsBarAsAFloorAndNamesTheMissingClass() {
        let partial = measurement(cacheWrite: nil, partial: true)
        let mapper = makeMapper(report(buckets: [(day0, [cell(measurement: partial)])]))
        XCTAssertEqual(mapper.tokenBarsByGroup().map(\.value), [1_000])
        let byClass = mapper.tokenBarsByClass()
        XCTAssertEqual(Set(byClass.map(\.series)), ["Input", "Output", "Cache read"], "cache write is unknown, so it has no segment")
        let flag = mapper.tokenFlags(byClass: true).first
        XCTAssertEqual(flag?.kind, .floor)
        XCTAssertTrue(flag?.detail.contains("cache write") == true)
        XCTAssertEqual(mapper.hoverTokensByClass(0).rows.first { $0.label == "Cache write" }?.value, "unknown")
    }

    func testMixedMeasuredAndUnmeasuredRunsFlagAFloor() {
        let mixed = measurement(measured: 2, total: 5)
        let mapper = makeMapper(report(buckets: [(day0, [cell(measurement: mixed)])]))
        let flag = mapper.tokenFlags(byClass: false).first
        XCTAssertEqual(flag?.kind, .floor)
        XCTAssertTrue(flag?.detail.contains("3 of 5 runs") == true)
    }

    func testAntigravityDriverGroupGetsItsDisplayNameEvenWithoutAnEngineLabel() {
        let mapper = makeMapper(report(
            buckets: [(day0, [cell("agy")])],
            groups: ["agy"],
            groupBy: .driver
        ))
        XCTAssertEqual(mapper.groupLabels, ["Antigravity"])
    }

    func testAgy3pDriverGroupGetsItsOwnLabelSeriesAndSubscriptionUsdNote() {
        let priced = measurement(usd: 1.5, usdPartial: false)
        var agy3p = measurement(tokens: 800, cacheWrite: nil, partial: true, usd: 0.8, usdPartial: false)
        agy3p.subscriptionEstimatedUsd = 0.8
        let mapper = makeMapper(report(
            buckets: [(day0, [cell("claude", measurement: priced), cell("agy-3p", measurement: agy3p)])],
            groups: ["claude", "agy-3p"],
            groupBy: .driver,
            labels: ["claude": "claude", "agy-3p": "agy-3p"]
        ))
        XCTAssertEqual(mapper.groupLabels, ["Claude", "Antigravity (Claude)"])
        XCTAssertEqual(mapper.tokenBarsByGroup().map(\.series), ["Claude", "Antigravity (Claude)"])
        XCTAssertEqual(mapper.tokenBarsByGroup().map(\.seriesKey), ["claude", "agy-3p"])
        XCTAssertEqual(mapper.usdBars().map(\.seriesKey), ["claude", "agy-3p"])
        XCTAssertTrue(mapper.usdFlags().isEmpty, "a subscription estimate with unreported cache writes is still priced")
        XCTAssertEqual(
            mapper.hoverUsd(0).rows.map(\.value),
            ["est. $1.50", "est. $0.80 (of which $0.80 API-equivalent for subscription drivers)"]
        )
        XCTAssertEqual(
            mapper.hoverUsd(0).rows.map(\.label),
            ["Claude", "Antigravity (Claude)"]
        )

        let fixture = makeMapper(TokenUsageCapture.agy3pFixtureReport())
        XCTAssertEqual(fixture.groupLabels, ["Claude", "Antigravity (Claude)"])
        XCTAssertEqual(fixture.hoverUsd(0).rows.last?.value, "est. $0.80 (of which $0.80 API-equivalent for subscription drivers)")
    }

    func testUnrecordedDriverGroupUsesEngineNotRecordedLabel() {
        let withEngineLabels = makeMapper(report(
            buckets: [(day0, [cell("claude"), cell("(none)")])],
            groups: ["claude", "(none)"],
            groupBy: .driver,
            labels: ["claude": "claude", "(none)": "not recorded"]
        ))
        XCTAssertEqual(withEngineLabels.groupLabels, ["Claude", "not recorded"])
        XCTAssertEqual(withEngineLabels.tokenBarsByGroup().map(\.series), ["Claude", "not recorded"])
        XCTAssertEqual(withEngineLabels.tokenBarsByGroup().map(\.seriesKey), ["claude", "(none)"])

        let withoutEngineLabels = makeMapper(report(
            buckets: [(day0, [cell("(none)")])],
            groups: ["(none)"],
            groupBy: .driver
        ))
        XCTAssertEqual(withoutEngineLabels.groupLabels, ["not recorded"])
    }

    func testDuplicateGroupLabelsKeepDistinctSeriesIdentityAndDisambiguateDisplay() {
        let ratiosA = UsageRatios(tokensPerRun: 100)
        let ratiosB = UsageRatios(tokensPerRun: 200)
        let mapper = makeMapper(report(
            buckets: [
                (day0, [cell("proj-a", ratios: ratiosA), cell("proj-b", ratios: ratiosB)]),
                (day0 + day, [cell("proj-a", ratios: ratiosA), cell("proj-b", ratios: ratiosB)]),
            ],
            groups: ["proj-a", "proj-b"],
            groupBy: .project,
            labels: ["proj-a": "Core", "proj-b": "Core"]
        ))
        XCTAssertEqual(mapper.groupLabels, ["Core (proj-a)", "Core (proj-b)"])

        let bars = mapper.tokenBarsByGroup().filter { $0.bucketIndex == 0 }
        XCTAssertEqual(bars.map(\.seriesKey), ["proj-a", "proj-b"])
        XCTAssertEqual(bars.map(\.series), ["Core (proj-a)", "Core (proj-b)"])
        XCTAssertEqual(Set(bars.map(\.id)).count, 2)

        let segments = mapper.normalizedSegments(.perRun)
        XCTAssertEqual(segments.map(\.seriesKey), ["proj-a", "proj-b"])
        XCTAssertEqual(segments.map(\.series), ["Core (proj-a)", "Core (proj-b)"])
        XCTAssertEqual(Set(segments.map(\.id)).count, 2)
        XCTAssertEqual(segments.map { $0.points.map(\.y) }, [[100, 100], [200, 200]])

        let hoverRows = mapper.hoverTokensByGroup(0).rows
        XCTAssertEqual(hoverRows.map(\.seriesKey), ["proj-a", "proj-b"])
        XCTAssertEqual(hoverRows.map(\.label), ["Core (proj-a)", "Core (proj-b)"])
    }

    func testGroupedTokensAndClassModeIsUnavailable() {
        let mapper = makeMapper(report(
            buckets: [(day0, [cell("claude"), cell("agy", measurement: measurement(tokens: 50, cacheWrite: nil, partial: true))])],
            groups: ["claude", "agy"],
            groupBy: .driver,
            labels: ["claude": "Claude", "agy": "Antigravity"]
        ))
        XCTAssertEqual(mapper.tokenBarsByGroup().map(\.series), ["Claude", "Antigravity"])
        XCTAssertTrue(mapper.tokenBarsByClass().isEmpty)
        XCTAssertEqual(mapper.groupLabels, ["Claude", "Antigravity"])
    }

    func testAGroupWithNoMeasuredRunsInAMeasuredBucketFlagsAFloorWithItsLabel() {
        let none = measurement(measured: 0, total: 1, tokens: 0, input: nil, output: nil, cacheWrite: nil, cacheRead: nil)
        let mapper = makeMapper(report(
            buckets: [(day0, [cell("claude"), cell("grok", measurement: none)])],
            groups: ["claude", "grok"],
            groupBy: .driver,
            labels: ["claude": "Claude", "grok": "Grok"]
        ))
        XCTAssertEqual(mapper.tokenBarsByGroup().map(\.series), ["Claude"])
        let flag = mapper.tokenFlags(byClass: false).first
        XCTAssertEqual(flag?.kind, .floor)
        XCTAssertTrue(flag?.detail.contains("Grok") == true)
    }

    // MARK: - Work volume

    func testUngroupedWorkOverviewHasOneBarPerCountAtTheBucketStart() {
        let mapper = makeMapper(report(buckets: [(day0, [cell(executions: 3, tasks: 2, prs: 1)])]))
        let bars = mapper.workBars(metric: nil)
        XCTAssertEqual(bars.map(\.series), UsageWorkMetric.allCases.map(\.title))
        XCTAssertEqual(bars.map(\.value), [2, 3, 2, 1])
        XCTAssertTrue(bars.allSatisfy { $0.x == mapper.spans[0].start })
    }

    func testGroupedWorkUsesOneBarPerGroupForTheChosenMetric() {
        let mapper = makeMapper(report(
            buckets: [(day0, [cell("claude", executions: 4), cell("codex", executions: 1)])],
            groups: ["claude", "codex"],
            groupBy: .driver
        ))
        let bars = mapper.workBars(metric: .executionsCompleted)
        XCTAssertEqual(bars.map(\.series), ["Claude", "Codex"], "driver slugs get their display names")
        XCTAssertEqual(bars.map(\.value), [4, 1])
        XCTAssertEqual(bars[0].x, bars[1].x, "groups stack at the same bucket")
    }

    // MARK: - Normalized

    func testAbsentBucketAndNilRatioBreakTheLineIntoSegments() {
        func ratios(_ perRun: Double?) -> UsageRatios { UsageRatios(tokensPerRun: perRun) }
        let mapper = makeMapper(report(buckets: [
            (day0, [cell(ratios: ratios(10))]),
            (day0 + day, [cell(ratios: ratios(20))]),
            // day 2 absent: no activity
            (day0 + 3 * day, [cell(ratios: ratios(30))]),
            (day0 + 4 * day, [cell(ratios: ratios(nil))]),
            (day0 + 5 * day, [cell(ratios: ratios(50))]),
        ]))
        let segments = mapper.normalizedSegments(.perRun)
        XCTAssertEqual(segments.map { $0.points.map(\.y) }, [[10, 20], [30], [50]])
        XCTAssertEqual(segments.map(\.index), [0, 1, 2])
        XCTAssertEqual(Set(segments.map(\.id)).count, 3)
    }

    func testEachNormalizerReadsItsOwnEngineRatio() {
        let ratios = UsageRatios(
            tokensPerActiveHour: 1,
            tokensPerCompletedExecution: 2,
            tokensPerCompletedTask: 3,
            tokensPerPr: 4,
            tokensPerRun: 5
        )
        let mapper = makeMapper(report(buckets: [(day0, [cell(ratios: ratios)])]))
        let values = UsageNormalizer.allCases.map { mapper.normalizedSegments($0).first?.points.first?.y }
        XCTAssertEqual(values, [5, 2, 1, 3, 4])
    }

    func testGroupedLinesAreSeparatePerGroupInRenderOrder() {
        let mapper = makeMapper(report(
            buckets: [(day0, [cell("a", ratios: UsageRatios(tokensPerRun: 1)), cell("b", ratios: UsageRatios(tokensPerRun: 2))])],
            groups: ["b", "a"],
            groupBy: .model,
            labels: ["a": "A", "b": "B"]
        ))
        XCTAssertEqual(mapper.normalizedSegments(.perRun).map(\.series), ["B", "A"])
    }

    func testActiveHourCaptionStatesHowManyRunsWereLeftOut() {
        let mapper = makeMapper(report(buckets: [(day0, [cell()])], excludedFromActiveHour: 4))
        XCTAssertTrue(mapper.normalizerCaption(.perActiveHour).contains("4 measured runs"))
        let none = makeMapper(report(buckets: [(day0, [cell()])]))
        XCTAssertFalse(none.normalizerCaption(.perActiveHour).contains("measured run"))
        XCTAssertTrue(none.normalizerCaption(.perCompletedTask).contains("Does not add up"))
    }

    // MARK: - Mix and USD

    func testMixNeedsGroupingAndOmitsGroupsWithoutAShare() {
        let ungrouped = makeMapper(report(buckets: [(day0, [cell(share: 1)])]))
        XCTAssertTrue(ungrouped.mixBars().isEmpty)
        let grouped = makeMapper(report(
            buckets: [(day0, [cell("a", share: 0.75), cell("b", share: 0.25), cell("c", share: nil)])],
            groups: ["a", "b", "c"],
            groupBy: .model
        ))
        XCTAssertEqual(grouped.mixBars().map(\.value), [0.75, 0.25])
        XCTAssertEqual(grouped.mixFlags().first?.kind, .floor)
        XCTAssertEqual(grouped.hoverMix(0).rows.last?.value, "no measured runs")
    }

    func testUnpricedBucketsAreFlaggedNotDrawnAsZeroDollars() {
        let priced = measurement(usd: 1.5, usdPartial: true)
        let unpriceable = measurement(usd: nil, usdPartial: true)
        let unmeasured = measurement(measured: 0, total: 2, tokens: 0, input: nil, output: nil, cacheWrite: nil, cacheRead: nil, usd: nil)
        let mapper = makeMapper(report(buckets: [
            (day0, [cell(measurement: priced)]),
            (day0 + day, [cell(measurement: unpriceable)]),
            (day0 + 2 * day, [cell(measurement: unmeasured)]),
        ]))
        XCTAssertEqual(mapper.usdBars().map(\.value), [1.5])
        let flags = mapper.usdFlags()
        XCTAssertEqual(flags.map(\.kind), [.floor, .noData, .noData])
        XCTAssertFalse(flags[0].detail.contains("subscription"), "subscription billing never sets estimated_usd_partial")
        XCTAssertEqual(mapper.hoverUsd(1).rows.first?.value, "not priced")
        XCTAssertEqual(mapper.hoverUsd(2).rows.first?.value, "not priced")
        XCTAssertEqual(mapper.hoverUsd(0).rows.first?.value, "≥ est. $1.50 (some usage not priced)")
    }

    func testPerPrUsdUsesEngineRatioAndKeepsFloorAndGaps() {
        let normal = measurement(usd: 6, usdPartial: false)
        let floor = measurement(usd: 4, usdPartial: true)
        let zeroPr = measurement(usd: 3, usdPartial: false)
        let mapper = makeMapper(report(buckets: [
            (day0, [cell(measurement: normal, ratios: UsageRatios(usdPerPr: 2), prs: 3)]),
            (day0 + day, [cell(measurement: floor, ratios: UsageRatios(usdPerPr: 4), prs: 1)]),
            (day0 + 2 * day, [cell(measurement: zeroPr, ratios: UsageRatios(), prs: 0)]),
        ]))
        XCTAssertEqual(mapper.usdBars(.total).map(\.value), [6, 4, 3])
        XCTAssertEqual(mapper.usdBars(.perPr).map(\.value), [2, 4], "zero-PR bucket draws no bar, not $0")
        let flags = mapper.usdFlags(.perPr)
        XCTAssertEqual(flags.map(\.bucketIndex), [1])
        XCTAssertEqual(flags.map(\.kind), [.floor])
        XCTAssertEqual(mapper.hoverUsd(0, normalizer: .perPr).rows.first?.value, "est. $2.00 / PR")
        XCTAssertEqual(mapper.hoverUsd(1, normalizer: .perPr).rows.first?.value, "≥ est. $4.00 / PR (some usage not priced)")
        XCTAssertEqual(mapper.hoverUsd(2, normalizer: .perPr).rows.first?.value, "no value (zero denominator or not priced)")
    }

    func testUsdNormalizerMatchesTokenDefaultAndCaptionKeepsEstimateWording() {
        XCTAssertEqual(TokenUsageOverTimeInitial().usdNormalizer.rawValue, TokenUsageOverTimeInitial().normalizer.rawValue)
        XCTAssertEqual(UsageUsdNormalizer.allCases.map(\.title), UsageNormalizer.allCases.map(\.title) + ["Total"])
        XCTAssertTrue(UsageUsdNormalizer.perPr.caption.hasPrefix("ESTIMATE, not billing truth."))
        XCTAssertTrue(UsageUsdNormalizer.perPr.caption.contains("distinct PRs"))
    }

    func testGroupedUsdRatiosStaySeparateAndZeroPrDoesNotMarkFloor() {
        let mapper = makeMapper(report(
            buckets: [(day0, [
                cell("a", measurement: measurement(usd: 20), ratios: UsageRatios(usdPerPr: 10), prs: 2),
                cell("b", measurement: measurement(usd: 30), ratios: UsageRatios(usdPerPr: 10), prs: 3),
                cell("c", measurement: measurement(usd: 5), prs: 0),
            ])],
            groups: ["a", "b", "c"],
            groupBy: .model
        ))
        XCTAssertEqual(mapper.usdBars(.perPr).map(\.value), [10, 10])
        XCTAssertTrue(mapper.usdFlags(.perPr).isEmpty)
        XCTAssertTrue(UsageUsdNormalizer.allCases.filter { $0 != .total }.allSatisfy(\.sideBySide))
        XCTAssertFalse(UsageUsdNormalizer.total.sideBySide)
    }

    func testAllDollarNormalizersReadEngineValues() {
        let ratios = UsageRatios(usdPerPr: 5, usdPerRun: 1, usdPerCompletedExecution: 2,
                                usdPerActiveHour: 3, usdPerCompletedTask: 4)
        let mapper = makeMapper(report(buckets: [(day0, [cell(measurement: measurement(usd: 6), ratios: ratios)])]))
        XCTAssertEqual(UsageUsdNormalizer.allCases.map { mapper.usdBars($0).first?.value }, [1, 2, 3, 4, 5, 6])
    }

    func testPerPrHoverRetainsSubscriptionAndCreditQualifiers() {
        var cost = measurement(usd: 20)
        cost.subscriptionEstimatedUsd = 10
        cost.unpricedCauses = [UnpricedCauseCount(cause: "credit_billed_unpriced", runs: 1)]
        let mapper = makeMapper(report(buckets: [(day0, [
            cell(measurement: cost, ratios: UsageRatios(usdPerPr: 5), prs: 4),
        ])]))
        let hover = mapper.hoverUsd(0, normalizer: .perPr).rows.first?.value ?? ""
        XCTAssertTrue(hover.contains("est. $5.00 / PR"))
        XCTAssertTrue(hover.contains("API-equivalent estimates for subscription drivers"))
        XCTAssertTrue(hover.contains("excl. 1 credit-billed run"))
        XCTAssertTrue(UsageUsdNormalizer.perPr.caption.contains("coordinator spend is included"))
    }

    func testSubscriptionEstimateCellIsDrawnAndNamedInHover() {
        var grokOnly = measurement(measured: 2, total: 2, tokens: 800, cacheWrite: nil, partial: true, usd: 0.40, usdPartial: false)
        grokOnly.subscriptionEstimatedUsd = 0.40
        let ungrouped = makeMapper(report(buckets: [(day0, [cell(measurement: grokOnly)])]))
        XCTAssertEqual(ungrouped.usdBars().map(\.value), [0.40])
        XCTAssertTrue(ungrouped.usdFlags().isEmpty)
        XCTAssertEqual(
            ungrouped.hoverUsd(0).rows.first?.value,
            "est. $0.40 (of which $0.40 API-equivalent for subscription drivers)"
        )

        let claudePriced = measurement(measured: 2, total: 2, tokens: 1_000, usd: 1.5, usdPartial: false)
        let groupedWithClaude = makeMapper(report(
            buckets: [(day0, [cell("claude", measurement: claudePriced), cell("grok", measurement: grokOnly)])],
            groups: ["claude", "grok"],
            groupBy: .driver
        ))
        XCTAssertEqual(groupedWithClaude.usdBars().map(\.seriesKey), ["claude", "grok"])
        XCTAssertEqual(groupedWithClaude.usdBars().map(\.value), [1.5, 0.40])
        XCTAssertTrue(groupedWithClaude.usdFlags().isEmpty)
        XCTAssertEqual(
            groupedWithClaude.hoverUsd(0).rows.map(\.value),
            [
                "est. $1.50",
                "est. $0.40 (of which $0.40 API-equivalent for subscription drivers)",
            ]
        )

        let codexUnpriceable = measurement(measured: 1, total: 1, tokens: 500, usd: nil, usdPartial: true)
        let groupedWithCodex = makeMapper(report(
            buckets: [(day0, [cell("codex", measurement: codexUnpriceable), cell("grok", measurement: grokOnly)])],
            groups: ["codex", "grok"],
            groupBy: .driver
        ))
        XCTAssertEqual(groupedWithCodex.usdBars().map(\.seriesKey), ["grok"])
        XCTAssertEqual(groupedWithCodex.usdFlags().map(\.kind), [.floor])
        XCTAssertEqual(
            groupedWithCodex.hoverUsd(0).rows.map(\.value),
            [
                "not priced",
                "est. $0.40 (of which $0.40 API-equivalent for subscription drivers)",
            ]
        )

        var grokWithCauses = grokOnly
        grokWithCauses.estimatedUsd = nil
        grokWithCauses.subscriptionEstimatedUsd = nil
        grokWithCauses.unpricedCauses = [UnpricedCauseCount(cause: "subscription_unpriced", runs: 2)]
        let grokEngineShaped = makeMapper(report(buckets: [(day0, [cell(measurement: grokWithCauses)])]))
        XCTAssertEqual(grokEngineShaped.hoverUsd(0).rows.first?.value, "unpriced (subscription)")

        var mixedPricedAndKiro = claudePriced
        mixedPricedAndKiro.unpricedCauses = [UnpricedCauseCount(cause: "credit_billed_unpriced", runs: 1)]
        let mixedMapper = makeMapper(report(buckets: [(day0, [cell(measurement: mixedPricedAndKiro)])]))
        XCTAssertEqual(
            mixedMapper.hoverUsd(0).rows.first?.value,
            "est. $1.50 (excl. 1 credit-billed run)"
        )

        var mixedPricedAndGrok = claudePriced
        mixedPricedAndGrok.unpricedCauses = [UnpricedCauseCount(cause: "subscription_unpriced", runs: 2)]
        let mixedGrokMapper = makeMapper(report(buckets: [(day0, [cell(measurement: mixedPricedAndGrok)])]))
        XCTAssertEqual(mixedGrokMapper.hoverUsd(0).rows.first?.value, "est. $1.50")
    }

    // MARK: - Shading

    func testCaptureBoundaryShadesFromTheDomainStartToTheNoteEpoch() throws {
        let mapper = makeMapper(report(
            buckets: [(day0, [cell()]), (day0 + 5 * day, [cell()])],
            since: 0,
            notes: [UsageSeriesNote(code: "capture_started", epochS: day0 + 2 * day, detail: "x")],
            spansCapture: true,
            captureStart: day0 + 2 * day
        ))
        let shade = try XCTUnwrap(mapper.shades(includeCompletedTask: false).first)
        XCTAssertEqual(shade.from, UsageSeriesGeometry.date(day0))
        XCTAssertEqual(shade.to, UsageSeriesGeometry.date(day0 + 2 * day))
        XCTAssertTrue(shade.label.hasPrefix("No token data before"))
    }

    func testNoShadeWhenTheRangeStartsAfterCapture() {
        let mapper = makeMapper(report(buckets: [(day0, [cell()])], captureStart: day0 - day))
        XCTAssertTrue(mapper.shades(includeCompletedTask: true).isEmpty)
    }

    func testDimensionAndCompletedTaskNotesAreToldApartByTheDimensionEpoch() {
        let notes = [
            UsageSeriesNote(code: "dimension_started", epochS: day0 + 3 * day, detail: "completed_at migration"),
            UsageSeriesNote(code: "dimension_started", epochS: day0 + day, detail: "driver coverage"),
        ]
        let mapper = makeMapper(report(
            buckets: [(day0, [cell()]), (day0 + 6 * day, [cell()])],
            groupBy: .driver,
            notes: notes,
            dimensionFrom: day0 + day
        ))
        let without = mapper.shades(includeCompletedTask: false)
        XCTAssertEqual(without.count, 1)
        XCTAssertTrue(without[0].label.hasPrefix("Driver not recorded before"))
        let with = mapper.shades(includeCompletedTask: true)
        XCTAssertEqual(with.count, 2)
        XCTAssertTrue(with[1].label.hasPrefix("Completed-task times backfilled"))
        XCTAssertEqual(with[1].to, UsageSeriesGeometry.date(day0 + 3 * day))
    }

    func testAShadeBeyondTheDomainIsClippedToIt() throws {
        let mapper = makeMapper(report(
            buckets: [(day0, [cell()])],
            until: day0 + day,
            notes: [UsageSeriesNote(code: "capture_started", epochS: day0 + 100 * day, detail: "x")],
            spansCapture: true,
            captureStart: day0 + 100 * day
        ))
        let shade = try XCTUnwrap(mapper.shades(includeCompletedTask: false).first)
        XCTAssertEqual(shade.to, mapper.domain?.upperBound)
    }

    // MARK: - Hover

    func testBucketIndexPicksTheContainingBucketThenTheNearest() {
        let mapper = makeMapper(report(buckets: [(day0, [cell()]), (day0 + 5 * day, [cell()])]))
        XCTAssertEqual(mapper.bucketIndex(nearest: UsageSeriesGeometry.date(day0 + 3_600)), 0)
        XCTAssertEqual(mapper.bucketIndex(nearest: UsageSeriesGeometry.date(day0 + 4 * day)), 1, "a gap resolves to the nearest bucket")
        XCTAssertNil(makeMapper(report(buckets: [])).bucketIndex(nearest: Date()))
    }

    func testHoverReadoutsShowExactFiguresUnknownsAndNoValue() {
        let unmeasured = measurement(measured: 0, total: 2, tokens: 0, input: nil, output: nil, cacheWrite: nil, cacheRead: nil)
        let mapper = makeMapper(report(
            buckets: [(day0, [cell("a", measurement: measurement(tokens: 1_234_567)), cell("b", measurement: unmeasured)])],
            groups: ["a", "b"],
            groupBy: .driver
        ))
        let rows = mapper.hoverTokensByGroup(0).rows
        XCTAssertEqual(rows.map(\.value), ["1,234,567", "no token data"])
        XCTAssertEqual(mapper.hoverNormalized(0, normalizer: .perRun).rows.map(\.value), ["no value", "no value"])
        let title = mapper.hoverTokensByGroup(0).title
        XCTAssertTrue(title.contains("Nov 2"), "expected friendly local date in \(title)")
        XCTAssertFalse(title.contains("UTC"), "hover title must not show UTC: \(title)")
    }

    func testChartCalendarAlignsUnitsToEngineBuckets() throws {
        XCTAssertEqual(UsageSeriesGeometry.unit(.week), .weekOfYear)
        // Engine week buckets start on Monday 00:00:00 UTC (`WEEK_EPOCH_OFFSET_S = 4 * 86_400`).
        let calendar = UsageSeriesGeometry.chartCalendar(.week, base: utcCalendar)
        XCTAssertEqual(calendar.firstWeekday, 2)
        XCTAssertEqual(UsageSeriesGeometry.chartCalendar(.day, base: utcCalendar).firstWeekday, utcCalendar.firstWeekday)
        let mondayStart: Int64 = 4 * 86_400 + 604_800 * 2_965
        let mapper = makeMapper(report(buckets: [(mondayStart, [cell()])], width: .week))
        let interval = try XCTUnwrap(calendar.dateInterval(of: .weekOfYear, for: mapper.plotSpans[0].start))
        XCTAssertEqual(interval.start, mapper.plotSpans[0].start)
        XCTAssertEqual(interval.end, mapper.plotSpans[0].end)
    }

    func testPlotSpaceKeepsTheUtcWallClockInTheViewersTimeZone() throws {
        var pacific = Calendar(identifier: .gregorian)
        pacific.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Los_Angeles"))
        let mapper = UsageSeriesMapper(
            report: report(buckets: [(day0, [cell(ratios: UsageRatios(tokensPerRun: 1))])]),
            plotCalendar: pacific
        )
        // 2026-11-02T00:00Z must read as midnight Nov 2 on the viewer's calendar,
        // or a calendar-unit bar would land on Nov 1.
        let components = pacific.dateComponents([.year, .month, .day, .hour], from: mapper.plotSpans[0].start)
        XCTAssertEqual([components.year, components.month, components.day, components.hour], [2026, 11, 2, 0])
        XCTAssertEqual(mapper.tokenBarsByGroup().first?.x, mapper.plotSpans[0].start)
        XCTAssertEqual(mapper.normalizedSegments(.perRun).first?.points.first?.x, mapper.plotSpans[0].mid)
        // Real time is untouched, and a selection in chart space maps back to its bucket.
        XCTAssertEqual(mapper.spans[0].start, UsageSeriesGeometry.date(day0))
        XCTAssertEqual(mapper.bucketIndex(nearest: mapper.plotSpans[0].mid), 0)
    }

    func testCompactNumbersForAxes() {
        XCTAssertEqual(UsageSeriesNumber.compact(950), "950")
        XCTAssertEqual(UsageSeriesNumber.compact(1_500), "1.5k")
        XCTAssertEqual(UsageSeriesNumber.compact(2_000_000), "2M")
        XCTAssertEqual(UsageSeriesNumber.compact(12_400_000_000), "12.4B")
        XCTAssertEqual(UsageSeriesNumber.percent(0.256), "26%")
    }

    // MARK: - Request state and capture scenes

    func testSeriesRequestStateDropsStaleAndUntaggedReplies() {
        var state = TokenUsageSeriesSessionState()
        let current = report(buckets: [(day0, [cell()])])
        XCTAssertNotNil(state.beginRequest(requestId: "req-1"))
        XCTAssertFalse(state.receive(current, requestId: nil))
        XCTAssertNotNil(state.beginRequest(requestId: "req-2"))
        XCTAssertFalse(state.receive(current, requestId: "req-1"), "a superseded request's reply is dropped")
        XCTAssertTrue(state.receive(current, requestId: "req-2"))
        XCTAssertEqual(state.report, current)
    }

    func testInvalidatingASeriesRequestRejectsItsReply() {
        var state = TokenUsageSeriesSessionState()
        _ = state.beginRequest(requestId: "req-1")
        state.invalidatePending()
        XCTAssertFalse(state.receive(report(buckets: []), requestId: "req-1"))
    }

    func testOverTimeCaptureScenesParse() {
        for scene in ["over-time", "over-time-grouped", "over-time-all", "over-time-hover", "over-time-agy-3p"] {
            let parsed = TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=\(scene)"])
            XCTAssertEqual(parsed?.rawValue, scene)
            XCTAssertEqual(parsed?.isOverTime, true)
        }
        XCTAssertEqual(TokenUsageCaptureScene.tree.isOverTime, false)
    }

    func testCreditRowCaptureSceneParsesOntoBreakdown() {
        let parsed = TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=credit-row"])
        XCTAssertEqual(parsed, .creditRow)
        XCTAssertEqual(parsed?.initialTab, .breakdown)
        XCTAssertEqual(parsed?.isOverTime, false)
    }

    func testSeriesCoverageDecodesCreditExclusionsAndLeftOutSentence() throws {
        let json = """
        {
          "bucket_secs": 86400, "bucket_width": "day", "capture_start_epoch_s": 5,
          "coverage": {
            "by_caveat": [], "notes": [], "runs_excluded_from_active_hour": 0,
            "runs_excluded_credit_billed": 2,
            "executions_excluded_credit_billed": 1,
            "tasks_excluded_credit_billed": 1,
            "excluded_credit_totals": [{
              "unit": "kiro_credit", "runs_with_credits": 2, "main": 0.1, "runs_with_main": 2
            }],
            "data_from_epoch_s": null, "dimension_from_epoch_s": null
          },
          "generated_at_epoch_s": 9, "since_epoch_s": 1, "spans_capture_boundary": false,
          "until_epoch_s": 9, "groups": [], "pricing_gaps": [], "buckets": []
        }
        """
        let object = try JSONSerialization.jsonObject(with: Data(json.utf8))
        let parsed = try XCTUnwrap(TokenUsageSeriesReport.parse(object))
        XCTAssertEqual(parsed.coverage.runsExcludedCreditBilled, 2)
        XCTAssertEqual(parsed.coverage.executionsExcludedCreditBilled, 1)
        XCTAssertEqual(parsed.coverage.tasksExcludedCreditBilled, 1)
        XCTAssertEqual(parsed.coverage.excludedCreditTotals.first?.unit, "kiro_credit")
        let mapper = UsageSeriesMapper(report: parsed)
        XCTAssertTrue(mapper.noteDetails.contains { $0.contains("2 runs") && $0.contains("credit-billed") })
        XCTAssertTrue(mapper.noteDetails.contains { $0.contains("Credits:") && $0.contains("kiro_credit") })
    }

    func testLocalDaySpansAndLabelsAcrossDST() throws {
        let zone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = zone
        let iso = ISO8601DateFormatter()
        let nowSameYear = try XCTUnwrap(iso.date(from: "2026-12-14T15:00:00Z"))
        let nowNextYear = try XCTUnwrap(iso.date(from: "2027-01-15T15:00:00Z"))
        for (startText, hours, sameYearText, diffYearText) in [
            ("2026-03-08T06:00:00Z", 23, "Mar 8", "Mar 8, 2026"),
            ("2026-11-01T05:00:00Z", 25, "Nov 1", "Nov 1, 2026")
        ] {
            let start = try XCTUnwrap(iso.date(from: startText))
            var value = report(buckets: [(Int64(start.timeIntervalSince1970), [cell()])])
            value.timeZone = zone.identifier
            value.untilEpochS = Int64(start.timeIntervalSince1970) + Int64(hours * 3600) - 1
            let mapper = UsageSeriesMapper(report: value, plotCalendar: calendar)
            XCTAssertEqual(mapper.spans[0].end.timeIntervalSince(start), Double(hours * 3600))
            XCTAssertEqual(mapper.plotSpans[0].start, start)
            XCTAssertEqual(mapper.plotSpans[0].end, mapper.spans[0].end)
            XCTAssertEqual(mapper.domain?.lowerBound, start)
            XCTAssertEqual(mapper.domain?.upperBound, mapper.spans[0].end)
            XCTAssertEqual(UsageSeriesGeometry.bucketLabel(start, width: .day, now: nowSameYear, calendar: calendar), sameYearText)
            XCTAssertEqual(UsageSeriesGeometry.bucketLabel(start, width: .day, now: nowNextYear, calendar: calendar), diffYearText)
        }
    }

    func testBucketAndAxisLabelsUseLocalFriendlyFormattingWithoutUtc() throws {
        let zone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = zone
        let iso = ISO8601DateFormatter()
        let now = try XCTUnwrap(iso.date(from: "2026-12-14T15:00:00Z"))
        let sameYear = try XCTUnwrap(iso.date(from: "2026-11-02T18:00:00Z")) // Nov 2, 12 PM CST
        let nextYear = try XCTUnwrap(iso.date(from: "2027-01-05T18:00:00Z")) // Jan 5, 2027, 12 PM CST

        XCTAssertEqual(UsageSeriesGeometry.bucketLabel(sameYear, width: .hour, now: now, calendar: calendar), "Nov 2, 12 PM")
        XCTAssertEqual(UsageSeriesGeometry.bucketLabel(sameYear, width: .day, now: now, calendar: calendar), "Nov 2")
        XCTAssertEqual(UsageSeriesGeometry.bucketLabel(sameYear, width: .week, now: now, calendar: calendar), "Week of Nov 2")
        XCTAssertEqual(UsageSeriesGeometry.bucketLabel(sameYear, width: .month, now: now, calendar: calendar), "November")

        XCTAssertEqual(UsageSeriesGeometry.bucketLabel(nextYear, width: .day, now: now, calendar: calendar), "Jan 5, 2027")
        XCTAssertEqual(UsageSeriesGeometry.bucketLabel(nextYear, width: .week, now: now, calendar: calendar), "Week of Jan 5, 2027")
        XCTAssertEqual(UsageSeriesGeometry.bucketLabel(nextYear, width: .month, now: now, calendar: calendar), "January 2027")

        XCTAssertEqual(UsageSeriesGeometry.axisTickLabel(sameYear, width: .day, now: now, calendar: calendar), "Nov 2")
        XCTAssertEqual(UsageSeriesGeometry.axisTickLabel(sameYear, width: .month, now: now, calendar: calendar), "Nov")
        XCTAssertEqual(UsageSeriesGeometry.axisTickLabel(nextYear, width: .month, now: now, calendar: calendar), "Jan 2027")

        for width in UsageBucketWidth.allCases {
            let label = UsageSeriesGeometry.bucketLabel(sameYear, width: width, now: now, calendar: calendar)
            XCTAssertFalse(label.contains("UTC"), "bucketLabel(\(width)) must not contain UTC: \(label)")
            XCTAssertFalse(label.contains("2026"), "bucketLabel(\(width)) must omit current year: \(label)")
        }
    }

    func testKiroDerivedSeriesNormalizesHoverAndSwitchesCaption() {
        let absent = makeMapper(report(buckets: [(day0, [cell(measurement: measurement(usd: 2.0))])]))
        XCTAssertFalse(absent.hasCreditDerivedUsd)
        XCTAssertTrue(absent.usdCaption(.total).contains("Unpriceable and credit-billed runs are not priced."))
        XCTAssertEqual(absent.hoverUsd(0).rows.first?.value, "est. $2.00")

        // Credit-only runs have no measured worker-run or active-hour divisor.
        var kiro = measurement(measured: 0, total: 4, tokens: 0, input: nil, output: nil, cacheWrite: nil, cacheRead: nil, usd: 0.64)
        kiro.agentActiveMs = nil
        kiro.runsWithActiveTime = 0
        kiro.runsExcludedCreditBilled = 4
        kiro.creditDerivedUsd = [CreditUsdDerivation(unit: "kiro_credit", credits: 16, usdPerCredit: 0.04, usd: 0.64)]
        let mapper = makeMapper(report(buckets: [(day0, [
            cell("kiro", measurement: kiro, ratios: UsageRatios(usdPerPr: 0.32), prs: 2),
        ])]))
        XCTAssertTrue(mapper.hasCreditDerivedUsd)
        XCTAssertTrue(mapper.usdCaption(.total).contains("Kiro runs with recorded credits are included in dollars as a derived value"))
        XCTAssertTrue(mapper.usdCaption(.total).contains("runs without recorded credits are not priced"))
        XCTAssertEqual(mapper.hoverUsd(0).rows.first?.value, "≈ $0.64 (16 credits at $0.04/credit)")
        XCTAssertEqual(mapper.hoverUsd(0, normalizer: .perPr).rows.first?.value, "≈ $0.32 (8 credits at $0.04/credit) / PR")
        for normalizer in [UsageUsdNormalizer.perRun, .perActiveHour] {
            XCTAssertEqual(mapper.hoverUsd(0, normalizer: normalizer).rows.first?.value, "no value (zero denominator or not priced)")
        }
        kiro.estimatedUsdPartial = true
        let partial = makeMapper(report(buckets: [(day0, [cell("kiro", measurement: kiro, ratios: UsageRatios(usdPerPr: 0.32), prs: 2)])]))
        XCTAssertEqual(partial.hoverUsd(0, normalizer: .perPr).rows.first?.value, "≥ ≈ $0.32 (8 credits at $0.04/credit) / PR (some usage not priced)")
    }

    func testWorkerNormalizersExcludeCoordinatorSpendFromDerivedScaling() {
        // $4 measured worker + $1 Kiro + $5 coordinator; only the measured worker has one active hour.
        var mixed = measurement(measured: 2, total: 3, tokens: 10_000, usd: 10)
        mixed.agentActiveMs = 3_600_000
        mixed.runsWithActiveTime = 1
        mixed.runsExcludedCreditBilled = 1
        mixed.creditDerivedUsd = [CreditUsdDerivation(unit: "kiro_credit", credits: 25, usdPerCredit: 0.04, usd: 1)]
        let mapper = makeMapper(report(buckets: [(day0, [
            cell(measurement: mixed, ratios: UsageRatios(usdPerPr: 5, usdPerRun: 5, usdPerCompletedExecution: 2.5, usdPerActiveHour: 4), executions: 2, prs: 2),
        ])]))
        XCTAssertEqual(mapper.hoverUsd(0).rows.first?.value, "est. $10.00 (includes derived: ≈ $1.00 (25 credits at $0.04/credit))")
        XCTAssertEqual(mapper.hoverUsd(0, normalizer: .perPr).rows.first?.value, "est. $5.00 / PR (includes derived: ≈ $0.50 (12.5 credits at $0.04/credit))")
        XCTAssertEqual(mapper.hoverUsd(0, normalizer: .perCompletedExecution).rows.first?.value, "est. $2.50 / execution (includes derived: ≈ $0.50 (12.5 credits at $0.04/credit))")
        XCTAssertEqual(mapper.hoverUsd(0, normalizer: .perRun).rows.first?.value, "est. $5.00 / run (includes derived Kiro dollars)")
        XCTAssertEqual(mapper.hoverUsd(0, normalizer: .perActiveHour).rows.first?.value, "est. $4.00 / active hour")
        XCTAssertTrue(mapper.usdCaption(.perActiveHour).contains("included in dollars"))
        XCTAssertTrue(mapper.usdCaption(.perRun).contains("Kiro runs with recorded credits"))
        XCTAssertFalse(mapper.usdCaption(.perRun).contains("measured or credit-billed"))
        XCTAssertTrue(mapper.usdCaption(.perActiveHour).contains("Kiro runs with recorded credits"))
        XCTAssertFalse(mapper.usdCaption(.perActiveHour).contains("measured or credit-billed"))
        XCTAssertTrue(mapper.usdCaption(.perActiveHour).contains("runs without active time are excluded from both sides"))
    }

    func testCompletedTaskDerivedHoverUsesCompletedChainCost() {
        var chain = measurement(usd: 6)
        chain.creditDerivedUsd = [CreditUsdDerivation(unit: "kiro_credit", credits: 50, usdPerCredit: 0.04, usd: 2)]
        var completed = cell(measurement: measurement(usd: 100), ratios: UsageRatios(usdPerCompletedTask: 3), tasks: 2)
        completed.tasksCompletedCost = chain
        let mapper = makeMapper(report(buckets: [(day0, [completed])]))
        XCTAssertEqual(mapper.hoverUsd(0, normalizer: .perCompletedTask).rows.first?.value, "est. $3.00 / task (includes derived: ≈ $1.00 (25 credits at $0.04/credit))")
    }
    func testDollarDenominatorsIncludeKiroWithoutChangingTokenCounts() throws {
        for tokenUsd in [0.0, 4.0] {
            var spend = measurement(measured: tokenUsd == 0 ? 0 : 1, total: 2, usd: tokenUsd + 1)
            spend.creditDerivedUsd = [CreditUsdDerivation(unit: "kiro_credit", credits: 25, usdPerCredit: 0.04, usd: 1)]
            var value = cell(measurement: spend, ratios: UsageRatios(
                usdPerPr: (tokenUsd + 1) / 2, usdPerRun: (tokenUsd + 1) / 2,
                usdPerCompletedExecution: (tokenUsd + 1) / 2,
                usdPerActiveHour: (tokenUsd + 1) / 2, usdPerCompletedTask: (tokenUsd + 1) / 2
            ), executions: 0, tasks: 0, prs: 0)
            value.workerUsdRuns = 2
            value.executionsCompletedUsd = 2
            value.distinctPrsUsd = 2
            value.tasksCompletedUsd = 2
            value.tasksCompletedUsdCost = spend
            value.activeUsdMs = 7_200_000
            value.activeUsdCost = spend
            let encoder = JSONEncoder()
            encoder.keyEncodingStrategy = .convertToSnakeCase
            let decoder = JSONDecoder()
            decoder.keyDecodingStrategy = .convertFromSnakeCase
            let decoded = try decoder.decode(UsageCell.self, from: encoder.encode(value))
            XCTAssertEqual(decoded, value)
            XCTAssertEqual(decoded.executionsCompleted, 0)
            let mapper = makeMapper(report(buckets: [(day0, [decoded])]))
            for normalizer in [UsageUsdNormalizer.perPr, .perRun, .perCompletedExecution, .perCompletedTask, .perActiveHour] {
                let text = try XCTUnwrap(mapper.hoverUsd(0, normalizer: normalizer).rows.first?.value)
                XCTAssertTrue(text.contains("≈ $0.50 (12.5 credits at $0.04/credit)"), text)
                XCTAssertFalse(text.contains("includes derived Kiro dollars"), text)
                XCTAssertTrue(mapper.usdFlags(normalizer).isEmpty)
            }
            var legacy = try XCTUnwrap(JSONSerialization.jsonObject(with: encoder.encode(value)) as? [String: Any])
            for key in ["worker_usd_runs", "executions_completed_usd", "distinct_prs_usd", "tasks_completed_usd", "tasks_completed_usd_cost", "active_usd_ms", "active_usd_cost"] {
                legacy.removeValue(forKey: key)
            }
            let old = try decoder.decode(UsageCell.self, from: JSONSerialization.data(withJSONObject: legacy))
            XCTAssertNil(old.executionsCompletedUsd)
            XCTAssertNil(old.activeUsdCost)
            let oldMapper = makeMapper(report(buckets: [(day0, [old])]))
            XCTAssertTrue(try XCTUnwrap(oldMapper.hoverUsd(0, normalizer: .perRun).rows.first?.value).contains("includes derived Kiro dollars"))
        }
    }

}
