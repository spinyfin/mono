import XCTest
@testable import Boss

final class TokenUsageQuotaTests: XCTestCase {
    private func bucket(driver: String = "claude", limit: String? = nil, start: Int64 = 0) -> UsageQuotaBucket {
        UsageQuotaBucket(driver: driver, limitId: limit, window: .init(kind: "weekly"), startEpochS: start,
                         usedPercentChange: 2.5, crossedReset: false, hasGap: false, observedSeconds: 900,
                         inputTokens: 100, outputTokens: 20, cacheReadTokens: 300)
    }

    func testSelectionKeepsDriversAndAllowancesSeparateAndFallsBackAfterRangeChange() {
        let weekly = bucket()
        let session = bucket(limit: "session")
        let codex = bucket(driver: "codex")
        let mapper = UsageQuotaMapper(buckets: [weekly, session, codex, bucket(start: 3600)])
        XCTAssertEqual(mapper.selected(session.series), [session])
        XCTAssertEqual(mapper.selected(codex.series), [codex])
        XCTAssertEqual(mapper.selected(nil).map(\.startEpochS), [0, 3600])
        XCTAssertEqual(UsageQuotaMapper(buckets: [weekly]).selected(codex.series), [weekly])
        XCTAssertTrue(UsageQuotaMapper(buckets: []).selected(session.series).isEmpty)
        XCTAssertEqual(mapper.matching(driver: "codex", limitId: nil), codex.series)
        XCTAssertEqual(mapper.matching(driver: "claude", limitId: "session"), session.series)
        XCTAssertNil(UsageQuotaMapper(buckets: []).matching(driver: "claude", limitId: nil))
    }

    func testBucketIdentityDistinguishesSeriesAndStartEpoch() {
        let base = bucket(driver: "claude", limit: "session", start: 3_600)
        var duplicateWithDifferentMetrics = base
        duplicateWithDifferentMetrics.usedPercentChange = 9.0
        duplicateWithDifferentMetrics.inputTokens = 999
        XCTAssertEqual(base.id, duplicateWithDifferentMetrics.id)
        XCTAssertNotEqual(base.id, bucket(driver: "claude", limit: "session", start: 7_200).id)
        XCTAssertNotEqual(base.id, bucket(driver: "claude", limit: nil, start: 3_600).id)
        XCTAssertNotEqual(base.id, bucket(driver: "codex", limit: "session", start: 3_600).id)
        var differentWindow = base
        differentWindow.window = .init(kind: "other", minutes: 300)
        XCTAssertNotEqual(base.id, differentWindow.id)
    }

    func testUnalignedRangeIncludesWholeBoundaryBucketsAndTheirMarkers() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = .gmt
        let since: Int64 = 2700
        let until: Int64 = 4500
        let buckets = [bucket(start: 0), bucket(start: 3600)]
        let spans = buckets.map {
            UsageBucketSpan(start: UsageSeriesGeometry.date($0.startEpochS),
                            end: UsageSeriesGeometry.bucketEnd(startEpochS: $0.startEpochS, width: .hour, bucketSecs: 3600))
        }
        let domain = try XCTUnwrap(UsageSeriesGeometry.domain(
            spans: spans, until: UsageSeriesGeometry.date(until),
            plot: { UsageSeriesGeometry.plotDate($0, in: calendar) }
        ))
        XCTAssertEqual(domain.lowerBound, UsageSeriesGeometry.date(0))
        XCTAssertLessThan(domain.lowerBound, UsageSeriesGeometry.date(since))
        XCTAssertEqual(domain.upperBound, UsageSeriesGeometry.date(7200))
        let firstMid = UsageSeriesGeometry.plotMid(startEpochS: 0, width: .hour, bucketSecs: 3600, calendar: calendar)
        XCTAssertTrue(domain.contains(firstMid))
        XCTAssertEqual(firstMid, UsageSeriesGeometry.date(1800))
        let extended = try XCTUnwrap(UsageSeriesGeometry.domain(
            spans: spans, until: UsageSeriesGeometry.date(9000),
            plot: { UsageSeriesGeometry.plotDate($0, in: calendar) }
        ))
        XCTAssertEqual(extended.upperBound, UsageSeriesGeometry.date(9000))
    }

    func testFormatterDistinguishesZeroMissingResetAndGap() {
        var value = bucket()
        XCTAssertEqual(UsageQuotaMapper.change(value), "+2.50 pp")
        value.usedPercentChange = 0
        XCTAssertEqual(UsageQuotaMapper.change(value), "+0.00 pp")
        value.usedPercentChange = nil
        XCTAssertEqual(UsageQuotaMapper.change(value), "Unknown · needs two snapshots")
        value.crossedReset = true
        XCTAssertEqual(UsageQuotaMapper.change(value), "Reset · change unknown")
        value.hasGap = true
        XCTAssertEqual(UsageQuotaMapper.change(value), "Reset · snapshot gap")
        XCTAssertEqual(UsageQuotaMapper.tokens(nil), "unknown")
        XCTAssertEqual(UsageQuotaMapper.tokens(0), "0")
        XCTAssertEqual(UsageQuotaMapper.tokens(1_500), "1,500")
        value.hasGap = false
        value.crossedReset = false
        value.usedPercentChange = 2.5
        value.hasGap = true
        XCTAssertEqual(UsageQuotaMapper.change(value), "+2.50 pp · snapshot gap")
        value.crossedReset = true
        XCTAssertEqual(UsageQuotaMapper.change(value), "+2.50 pp · reset and snapshot gap")
        value.hasGap = false
        XCTAssertEqual(UsageQuotaMapper.change(value), "+2.50 pp · reset")
        XCTAssertEqual(UsageQuotaMarker.of(value), .reset)
        value.hasGap = true
        XCTAssertEqual(UsageQuotaMarker.of(value), .resetAndGap)
        value.crossedReset = false
        value.usedPercentChange = nil
        XCTAssertEqual(UsageQuotaMarker.of(value), .gap)
        XCTAssertEqual(UsageQuotaMapper.gapCaption(maxGapSeconds: 1_800), "30 minutes")
        XCTAssertEqual(UsageQuotaMapper.retentionCaption(days: 30), "30 days")
        XCTAssertEqual(UsageQuotaMapper.retentionCaption(days: 1), "1 day")
    }

    func testBoundaryCaptionSaysWhereUTCAlignedBucketsBeginLocally() {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        let now = Date(timeIntervalSince1970: 1_797_357_600) // 2026-12-15T18:00:00Z
        func caption(_ width: UsageBucketWidth, _ start: Int64?) -> String {
            UsageQuotaMapper.boundaryCaption(
                width: width, reportTimeZone: "America/Chicago", latestStartEpochS: start,
                now: now, calendar: calendar)
        }
        // Monday 2026-12-14 00:00 UTC is Sunday evening in Chicago.
        XCTAssertEqual(
            caption(.week, 1_797_206_400),
            " (weeks are not aligned to local midnight; the latest began Sunday 6 PM your time)")
        XCTAssertEqual(
            caption(.month, 1_796_083_200),
            " (months are not aligned to local midnight; the latest began Nov 30, 6 PM your time)")
        XCTAssertEqual(caption(.day, 1_797_206_400), " (America/Chicago)")
        XCTAssertEqual(caption(.hour, 1_797_206_400), "")
        XCTAssertEqual(caption(.week, nil), "")
    }

    func testWireDecodingPreservesEngineValuesAndNulls() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let json = """
        {"driver":"codex","window":{"kind":"other","minutes":300},
         "limit_id":"primary","limit_label":"Session","start_epoch_s":3600,
         "used_percent_change":1.25,"crossed_reset":false,"has_gap":false,
         "observed_seconds":901,"input_tokens":87,"output_tokens":0,
         "cache_creation_tokens":null,"cache_read_tokens":123}
        """
        let value = try decoder.decode(UsageQuotaBucket.self, from: Data(json.utf8))
        XCTAssertEqual(value.label, "codex · Session")
        XCTAssertEqual(value.usedPercentChange, 1.25)
        XCTAssertEqual(value.tokens(.input), 87)
        XCTAssertEqual(value.tokens(.output), 0)
        XCTAssertNil(value.tokens(.cacheWrite))
        XCTAssertEqual(value.tokens(.cacheRead), 123)
    }

    func testSeriesReplyDecodesQuotaHistoryErrorAndThresholds() throws {
        let extra = """
        , "quota_history_error": "quota tables could not be read",
          "max_gap_seconds": 1800, "retention_days": 30
        """
        let json = """
        {
          "bucket_secs": 86400, "bucket_width": "day", "capture_start_epoch_s": 5,
          "coverage": {"by_caveat": [], "notes": [], "runs_excluded_from_active_hour": 0,
                       "data_from_epoch_s": null, "dimension_from_epoch_s": null},
          "generated_at_epoch_s": 9, "since_epoch_s": 1, "spans_capture_boundary": false,
          "until_epoch_s": 9, "groups": ["(all)"], "pricing_gaps": [], "buckets": []
          \(extra)
        }
        """
        let parsed = try XCTUnwrap(TokenUsageSeriesReport.parse(JSONSerialization.jsonObject(with: Data(json.utf8))))
        XCTAssertEqual(parsed.quotaHistoryError, "quota tables could not be read")
        XCTAssertEqual(parsed.maxGapSeconds, 1_800)
        XCTAssertEqual(parsed.retentionDays, 30)
        XCTAssertTrue(parsed.quotaBuckets.isEmpty)
    }

    func testLocalDayQuotaGeometryUsesReportTimeZone() throws {
        let zone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let iso = ISO8601DateFormatter()
        let start = try XCTUnwrap(iso.date(from: "2026-03-08T06:00:00Z"))
        let startEpoch = Int64(start.timeIntervalSince1970)
        let quota = bucket(start: startEpoch)
        let report = TokenUsageSeriesReport(
            bucketSecs: 86_400,
            bucketWidth: .day,
            captureStartEpochS: 0,
            coverage: UsageSeriesCoverage(byCaveat: [], notes: [], runsExcludedFromActiveHour: 0),
            generatedAtEpochS: startEpoch + 23 * 3600,
            sinceEpochS: startEpoch - 3600,
            spansCaptureBoundary: false,
            untilEpochS: startEpoch + 23 * 3600 - 1,
            buckets: [],
            groups: [],
            pricingGaps: [],
            groupBy: nil,
            timeZone: zone.identifier,
            quotaBuckets: [quota],
            retentionDays: 30
        )
        let view = TokenUsageQuotaView(report: report)
        let end = view.bucketEnd(quota)
        XCTAssertEqual(end.timeIntervalSince(start), 23 * 3600, "the spring-forward local day is 23 hours")

        let startParts = view.calendar.dateComponents([.year, .month, .day, .hour], from: view.plot(startEpoch))
        XCTAssertEqual([startParts.year, startParts.month, startParts.day, startParts.hour], [2026, 3, 8, 0])
        let endParts = view.calendar.dateComponents([.year, .month, .day, .hour], from: view.plotDate(end))
        XCTAssertEqual([endParts.year, endParts.month, endParts.day, endParts.hour], [2026, 3, 9, 0])

        XCTAssertEqual(view.domain.lowerBound, view.plot(startEpoch))
        XCTAssertEqual(view.domain.upperBound, view.plotDate(end))
        XCTAssertEqual(
            view.mid(quota),
            UsageBucketSpan(start: view.plot(startEpoch), end: view.plotDate(end)).mid
        )
        XCTAssertEqual(
            UsageSeriesGeometry.bucketLabel(start, width: .day, timeZone: view.timeZone, now: start),
            "Mar 8"
        )
    }
}
