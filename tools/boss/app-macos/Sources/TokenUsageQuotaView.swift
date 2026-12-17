import Charts
import SwiftUI

/// A paired view of provider change and Boss tokens at snapshot boundaries.
struct TokenUsageQuotaView: View {
    let report: TokenUsageSeriesReport
    @State private var selection: UsageQuotaBucket.Series?
    @State private var hovered: Date?

    init(report: TokenUsageSeriesReport, initialDriver: String? = nil, initialLimitId: String? = nil) {
        self.report = report
        let mapper = UsageQuotaMapper(buckets: report.quotaBuckets)
        _selection = State(initialValue: mapper.matching(driver: initialDriver, limitId: initialLimitId))
    }

    private var mapper: UsageQuotaMapper { UsageQuotaMapper(buckets: report.quotaBuckets) }
    private var buckets: [UsageQuotaBucket] { mapper.selected(selection) }
    var timeZone: TimeZone? { report.timeZone.flatMap(TimeZone.init(identifier:)) }
    var calendar: Calendar {
        UsageSeriesGeometry.chartCalendar(report.bucketWidth, base: .current)
    }
    func plotDate(_ date: Date) -> Date {
        UsageSeriesMapper.plotDate(date, report: report, calendar: calendar)
    }
    func plot(_ epoch: Int64) -> Date {
        plotDate(UsageSeriesGeometry.date(epoch))
    }
    func bucketEnd(_ bucket: UsageQuotaBucket) -> Date {
        UsageSeriesGeometry.bucketEnd(
            startEpochS: bucket.startEpochS, width: report.bucketWidth,
            bucketSecs: report.bucketSecs, timeZone: timeZone
        )
    }
    func mid(_ bucket: UsageQuotaBucket) -> Date {
        UsageBucketSpan(start: plot(bucket.startEpochS), end: plotDate(bucketEnd(bucket))).mid
    }
    var domain: ClosedRange<Date> {
        let spans = report.quotaBuckets.map { bucket in
            UsageBucketSpan(
                start: UsageSeriesGeometry.date(bucket.startEpochS),
                end: bucketEnd(bucket)
            )
        }
        return UsageSeriesGeometry.domain(
            spans: spans, until: UsageSeriesGeometry.date(report.untilEpochS),
            plot: plotDate
        ) ?? (plot(report.sinceEpochS)...plot(report.untilEpochS))
    }
    private var tokenClasses: [String] { UsageTokenClass.allCases.map(\.rawValue) }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Provider quota history").font(.headline)
                Spacer()
                if let first = mapper.series.first {
                    Picker("Driver and quota window", selection: Binding(
                        get: { buckets.first?.series ?? first.series }, set: { selection = $0 }
                    )) {
                        ForEach(mapper.series) { item in Text(item.label).tag(item.series) }
                    }
                    .frame(maxWidth: 360)
                }
            }
            Text("Account-wide quota; Boss tokens for the selected driver across all models. Usage filters and experiment selection do not apply here.")
                .font(.caption).foregroundStyle(.secondary)
            if let error = report.quotaHistoryError {
                Text("Quota snapshot history is unavailable (\(error)). Token, USD and ratio cards still use this range.")
                    .foregroundStyle(.orange)
                    .frame(maxWidth: .infinity, minHeight: 100)
            } else if buckets.isEmpty {
                Text("No quota snapshot history in this range. Quota change and matching tokens are unknown.")
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, minHeight: 100)
            } else {
                HStack(alignment: .top, spacing: 12) {
                    UsageChartCard(row: .quota, title: "Observed quota change", subtitle: "Percentage points over observed intervals; resets and gaps are marked") {
                        EmptyView()
                    } content: {
                        quotaChart
                    }
                    UsageChartCard(row: .quota, title: "Tokens in matching intervals", subtitle: "Driver-wide token classes, repeated for each allowance; do not add allowances") {
                        EmptyView()
                    } content: {
                        tokenChart
                    }
                }
                Text("↻ Reset   × Snapshot gap   ↻× Reset and gap · Unknown uses a cross. No interpolation. Pairs more than \(UsageQuotaMapper.gapCaption(maxGapSeconds: report.maxGapSeconds)) apart are gaps.")
                    .font(.caption).foregroundStyle(.secondary)
                Text("Whole snapshot intervals are assigned to the \(report.bucketWidth.label) bucket where they end\(UsageQuotaMapper.boundaryCaption(width: report.bucketWidth, reportTimeZone: report.timeZone, latestStartEpochS: buckets.map(\.startEpochS).max())). Values cover observed intervals only, not the entire bucket; snapshots are retained for \(UsageQuotaMapper.retentionCaption(days: report.retentionDays)).")
                    .font(.caption).foregroundStyle(.secondary)
                if let bucket = selectedBucket {
                    readout(bucket)
                }
            }
        }
        .accessibilityIdentifier("token-usage-quota-history")
    }

    private var quotaChart: some View {
        Chart {
            ForEach(buckets) { bucket in
                if let change = bucket.usedPercentChange {
                    BarMark(x: .value("Bucket", plot(bucket.startEpochS), unit: UsageSeriesGeometry.unit(report.bucketWidth)), y: .value("Percentage points", change))
                        .foregroundStyle(Color.accentColor)
                }
                if let marker = UsageQuotaMarker.of(bucket).symbolShape {
                    PointMark(x: .value("Bucket", mid(bucket)), y: .value("Mark", 0))
                        .symbol(marker)
                        .symbolSize(70)
                        .foregroundStyle(UsageChartPalette.flag)
                        .annotation(position: .top) {
                            if let text = UsageQuotaMarker.of(bucket).annotation {
                                Text(text).foregroundStyle(UsageChartPalette.flag)
                            }
                        }
                }
            }
        }
        .chartXScale(domain: domain)
        .chartXSelection(value: $hovered)
        .environment(\.calendar, calendar)
        .frame(height: 180)
    }

    private var tokenChart: some View {
        Chart {
            ForEach(buckets) { bucket in
                ForEach(UsageTokenClass.allCases, id: \.rawValue) { tokenClass in
                    if let value = bucket.tokens(tokenClass) {
                        BarMark(x: .value("Bucket", plot(bucket.startEpochS), unit: UsageSeriesGeometry.unit(report.bucketWidth)), y: .value("Tokens", value))
                            .foregroundStyle(by: .value("Token class", tokenClass.rawValue))
                    }
                }
                if UsageTokenClass.allCases.contains(where: { bucket.tokens($0) == nil }) {
                    PointMark(x: .value("Bucket", mid(bucket)), y: .value("Unknown classes", 0))
                        .symbol(.cross)
                        .symbolSize(70)
                        .foregroundStyle(UsageChartPalette.flag)
                }
            }
        }
        .chartXScale(domain: domain)
        .chartXSelection(value: $hovered)
        .chartForegroundStyleScale(domain: tokenClasses, range: UsageChartPalette.range(for: tokenClasses, ordered: tokenClasses))
        .environment(\.calendar, calendar)
        .frame(height: 180)
    }

    private var selectedBucket: UsageQuotaBucket? {
        guard let hovered else { return buckets.last }
        return buckets.last {
            let end = bucketEnd($0)
            return plot($0.startEpochS) <= hovered && hovered < plotDate(end)
        }
    }

    private func readout(_ bucket: UsageQuotaBucket) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            Text("\(UsageSeriesGeometry.bucketLabel(UsageSeriesGeometry.date(bucket.startEpochS), width: report.bucketWidth, timeZone: timeZone)) · \(UsageQuotaMapper.change(bucket)) · \(bucket.observedSeconds.formatted()) seconds observed")
            Text(UsageTokenClass.allCases.map { "\($0.rawValue): \(UsageQuotaMapper.tokens(bucket.tokens($0)))" }.joined(separator: " · "))
        }
        .font(.caption).monospacedDigit().textSelection(.enabled)
    }
}

private extension UsageQuotaMarker {
    var symbolShape: BasicChartSymbolShape? {
        switch self {
        case .none: return nil
        case .unknown: return .cross
        case .reset: return .diamond
        case .gap: return .asterisk
        case .resetAndGap: return .plus
        }
    }
}
