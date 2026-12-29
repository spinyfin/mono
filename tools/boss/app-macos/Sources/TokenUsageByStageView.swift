import Foundation
import SwiftUI

/// What the By stage tab says about the runs behind its figures. Every field
/// comes from the engine's coverage and measurement; nothing is recomputed.
struct TokenUsageStageCoverageNote: Equatable {
    /// Reasons the figures are incomplete. Empty only when every run in the
    /// range that can carry tokens was measured and the engine did not stop early.
    var partialReasons: [String]
    /// What is left out of every figure, stated even when the count is zero.
    var exclusions: String
    var footnotes: [String]

    var isPartial: Bool { !partialReasons.isEmpty }
}

enum TokenUsageStageFormatter {
    /// By stage hides when there is nothing to show. A Kiro-only window has
    /// no measured token runs, but with USD estimates on and derived dollars
    /// it still has labelled amounts.
    static func showsStageContent(
        _ report: TokenUsageStageBreakdownReport,
        estimateUsd: Bool
    ) -> Bool {
        guard !report.stages.isEmpty else { return false }
        if report.overall.runsMeasured > 0 { return true }
        return estimateUsd && hasCreditDerivedUsd(report)
    }

    static func hasCreditDerivedUsd(_ report: TokenUsageStageBreakdownReport) -> Bool {
        !report.overall.creditDerivedUsd.isEmpty
            || report.buckets.contains { !$0.measurement.creditDerivedUsd.isEmpty }
            || report.stages.contains {
                !$0.measurement.creditDerivedUsd.isEmpty
                    || $0.drivers.contains { !$0.measurement.creditDerivedUsd.isEmpty }
            }
            || (report.waste.map(wasteHasCreditDerivedUsd) ?? false)
    }

    static func wasteHasCreditDerivedUsd(_ waste: UsageWasteBreakdown) -> Bool {
        !waste.total.creditDerivedUsd.isEmpty
            || waste.categories.contains {
                !$0.measurement.creditDerivedUsd.isEmpty
                    || $0.endReasons.contains { !$0.measurement.creditDerivedUsd.isEmpty }
                    || $0.items.contains { !$0.measurement.creditDerivedUsd.isEmpty }
            }
    }

    static func coverageNote(
        _ report: TokenUsageStageBreakdownReport,
        estimateRequested: Bool
    ) -> TokenUsageStageCoverageNote {
        let unmeasured = report.coverage.runsUnmeasured
        let credit = report.coverage.runsExcludedCreditBilled
        let hasDerived = hasCreditDerivedUsd(report)
        var reasons: [String] = []
        if report.truncated {
            reasons.append("The engine stopped aggregating before the end of this range, so more runs exist than are counted here.")
        }
        if unmeasured > 0 {
            let runs = unmeasured == 1 ? "1 run has" : "\(unmeasured) runs have"
            let verb = unmeasured == 1 ? "is" : "are"
            reasons.append("\(runs) no recorded tokens and \(verb) left out. Unmeasured runs are unknown, never counted as zero.")
        }
        if report.spansCaptureBoundary,
           let captureStart = FriendlyDate.dateOnly(epochSeconds: report.captureStartEpochS) {
            reasons.append("This range starts before token capture began on \(captureStart). Earlier runs have no token data, so these figures are floors.")
        }
        if report.overall.tokensPartial {
            reasons.append("Some runs recorded only some token classes, so their totals are floors.")
        }
        let exclusions = hasDerived
            ? "Excluded from every figure: \(countPhrase(unmeasured, "unmeasured run")) (no recorded tokens). Credit-billed (Kiro) runs: \(credit), excluded from token figures. Those with recorded credits are included in dollars as a derived value; those without are not priced."
            : "Excluded from every figure: \(countPhrase(unmeasured, "unmeasured run")) (no recorded tokens) and \(countPhrase(credit, "credit-billed (Kiro) run")) (billed in credits, not tokens)."
        var footnotes: [String] = []
        if estimateRequested {
            footnotes.append("USD figures are estimates from a rate table, not billing.")
            if hasDerived {
                footnotes.append("Kiro credits are valued at a configured per-credit rate as a derived view, not billing truth or token list pricing.")
            }
            // The per-model notice says this in more detail when it can.
            if !report.pricingGaps.isEmpty && TokenUsageUnpricedNotice.lines(report.coverage.byDriver).isEmpty {
                footnotes.append("USD estimate leaves out runs on: \(report.pricingGaps.joined(separator: ", ")) (no complete price).")
            }
        }
        return TokenUsageStageCoverageNote(partialReasons: reasons, exclusions: exclusions, footnotes: footnotes)
    }

    private static func countPhrase(_ count: UInt32, _ noun: String) -> String {
        count == 1 ? "1 \(noun)" : "\(count) \(noun)s"
    }

    static func shareText(_ share: Double?) -> String {
        guard let share else { return "—" }
        if share > 0 && share < 0.001 { return "<0.1%" }
        return String(format: "%.1f%%", share * 100)
    }

    /// A stage with no measured run has unknown tokens, never a displayed zero.
    static func tokensText(_ measurement: CostMeasurement) -> String {
        guard measurement.runsMeasured > 0 else { return "—" }
        let grouped = TokenUsageFormatter.grouped(measurement.totalTokens)
        return measurement.tokensPartial ? "≥ \(grouped)" : grouped
    }

    /// Compact form for table cells: a total that leaves usage out reads as a
    /// minimum, with the excluded share of its tokens. `spelledOut` says what
    /// the share is of, for places with room.
    static func usdText(_ measurement: CostMeasurement, spelledOut: Bool = false) -> String {
        let share = measurement.unpricedTokenShare.map(TokenUsageFormatter.tokenShareText)
        guard let estimated = measurement.estimatedUsd else {
            guard measurement.estimatedUsdPartial else { return "—" }
            return share.map { "not priced (\($0))" } ?? "not priced"
        }
        let amount = TokenUsageFormatter.applyCreditDerivedLabel(
            base: TokenUsageFormatter.usdAmount(estimated),
            estimated: estimated,
            creditDerived: measurement.creditDerivedUsd
        )
        guard measurement.estimatedUsdPartial else { return amount }
        let unit = spelledOut ? " of tokens" : ""
        return share.map { "≥ \(amount) (excl. \($0)\(unit))" } ?? "≥ \(amount)"
    }
}

/// Stable colors for the driver split, keyed by driver slug.
enum TokenUsageDriverPalette {
    static func color(for driver: String) -> Color {
        switch driver {
        case "codex": return Color(red: 0.25, green: 0.52, blue: 0.96)
        case "agy": return Color(red: 0.62, green: 0.40, blue: 0.86)
        case "claude": return Color(red: 0.90, green: 0.52, blue: 0.24)
        case "grok": return Color(red: 0.20, green: 0.70, blue: 0.55)
        case "kiro": return Color(red: 0.85, green: 0.35, blue: 0.55)
        case "agy-3p": return Color(red: 0.80, green: 0.26, blue: 0.22)
        case "bedrock": return Color(red: 0.82, green: 0.68, blue: 0.12)
        // The engine's value for a run that recorded no driver.
        case "(none)": return Color.gray
        default: return Color.brown
        }
    }
}

/// The By stage tab: spend per pipeline stage, grouped into readable buckets
/// with the raw stage names kept visible, and each stage's split by driver.
/// Every figure is from `get_token_usage_stage_breakdown`.
struct TokenUsageByStageView: View {
    let report: TokenUsageStageBreakdownReport?
    let loading: Bool
    let estimateUsd: Bool
    let connected: Bool
    var initiallyExpanded: Set<String> = []

    @State private var expanded: Set<String>

    init(
        report: TokenUsageStageBreakdownReport?,
        loading: Bool,
        estimateUsd: Bool,
        connected: Bool,
        initiallyExpanded: Set<String> = []
    ) {
        self.report = report
        self.loading = loading
        self.estimateUsd = estimateUsd
        self.connected = connected
        self.initiallyExpanded = initiallyExpanded
        _expanded = State(initialValue: initiallyExpanded)
    }

    private var usdWidth: CGFloat {
        if let report, TokenUsageStageFormatter.hasCreditDerivedUsd(report) {
            return Column.usdDerived
        }
        return report?.overall.estimatedUsdPartial == true ? Column.usdMinimum : Column.usd
    }

    private enum Column {
        static let name: CGFloat = 230
        static let tokens: CGFloat = 130
        static let share: CGFloat = 72
        static let usd: CGFloat = 112
        /// Room for the "≥" mark and the excluded share.
        static let usdMinimum: CGFloat = 196
        /// Room for derived Kiro credit-to-dollar labels alongside estimates.
        static let usdDerived: CGFloat = 320
    }

    var body: some View {
        VStack(spacing: 0) {
            if let report {
                let note = TokenUsageStageFormatter.coverageNote(report, estimateRequested: estimateUsd)
                if note.isPartial {
                    partialBanner(note)
                }
                if TokenUsageStageFormatter.showsStageContent(report, estimateUsd: estimateUsd) {
                    content(report)
                } else {
                    emptyState()
                }
                Divider()
                footer(note, drivers: report.coverage.byDriver)
            } else {
                placeholder
            }
        }
        .accessibilityIdentifier("token-usage-by-stage")
    }

    // MARK: - Content

    private func content(_ report: TokenUsageStageBreakdownReport) -> some View {
        let sections = TokenUsageStageBreakdownLayout.sections(report)
        let maxStageTokens = report.stages.map(\.measurement.totalTokens).max() ?? 0
        return ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                summaryHeader(report)
                driverLegend(report)
                columnHeader
                ForEach(sections) { section in
                    bucketHeader(section)
                    ForEach(section.rows) { row in
                        stageRow(row, maxTokens: maxStageTokens)
                        if expanded.contains(row.stage) {
                            ForEach(row.drivers) { driver in
                                driverRow(driver, stage: row)
                            }
                        }
                    }
                }
            }
            .padding(.bottom, 8)
        }
    }

    private func summaryHeader(_ report: TokenUsageStageBreakdownReport) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            Text(TokenUsageStageFormatter.tokensText(report.overall) + " tokens")
                .font(.title3.weight(.semibold).monospacedDigit())
            if estimateUsd {
                Text(TokenUsageStageFormatter.usdText(report.overall, spelledOut: true) + " (estimate)")
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
            Text("\(report.overall.runsMeasured) measured of \(report.overall.runsTotal) runs")
                .font(.callout)
                .foregroundStyle(.secondary)
            Spacer()
        }
        .padding(.horizontal, 14)
        .padding(.top, 12)
        .padding(.bottom, 4)
    }

    private func driverLegend(_ report: TokenUsageStageBreakdownReport) -> some View {
        var seen: [UsageStageDriverRow] = []
        for driver in report.stages.flatMap(\.drivers) where !seen.contains(where: { $0.driver == driver.driver }) {
            seen.append(driver)
        }
        return HStack(spacing: 12) {
            ForEach(seen) { driver in
                HStack(spacing: 4) {
                    Circle()
                        .fill(TokenUsageDriverPalette.color(for: driver.driver))
                        .frame(width: 8, height: 8)
                    Text(driver.label)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            Spacer()
        }
        .padding(.horizontal, 14)
        .padding(.bottom, 6)
    }

    private var columnHeader: some View {
        HStack(spacing: 8) {
            Text("Stage")
                .frame(width: Column.name, alignment: .leading)
            Text("Split by driver")
                .frame(maxWidth: .infinity, alignment: .leading)
            Text("Tokens")
                .frame(width: Column.tokens, alignment: .trailing)
            Text("Share")
                .frame(width: Column.share, alignment: .trailing)
            if estimateUsd {
                Text("Est. USD")
                    .frame(width: usdWidth, alignment: .trailing)
                    .help("Estimated from a rate table, not billing")
            }
        }
        .font(.caption.weight(.semibold))
        .foregroundStyle(.secondary)
        .padding(.horizontal, 14)
        .padding(.vertical, 4)
    }

    private func bucketHeader(_ section: UsageStageBucketSection) -> some View {
        HStack(spacing: 8) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(section.bucket.title)
                    .font(.callout.weight(.semibold))
                Text(section.bucket.detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            Text(TokenUsageStageFormatter.tokensText(section.measurement))
                .frame(width: Column.tokens, alignment: .trailing)
                .help(tokensHelp(section.measurement))
            Text(TokenUsageStageFormatter.shareText(section.shareOfTotalTokens))
                .frame(width: Column.share, alignment: .trailing)
            if estimateUsd {
                Text(TokenUsageStageFormatter.usdText(section.measurement))
                    .frame(width: usdWidth, alignment: .trailing)
            }
        }
        .font(.callout.weight(.semibold).monospacedDigit())
        .padding(.horizontal, 14)
        .padding(.vertical, 6)
        .background(Color.secondary.opacity(0.08))
        .padding(.top, 8)
        .accessibilityIdentifier("token-usage-bucket-\(section.id)")
    }

    private func stageRow(_ row: UsageStageRow, maxTokens: Int64) -> some View {
        let isExpanded = expanded.contains(row.stage)
        return HStack(spacing: 8) {
            Button {
                if isExpanded { expanded.remove(row.stage) } else { expanded.insert(row.stage) }
            } label: {
                HStack(spacing: 4) {
                    Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                        .font(.caption2.weight(.bold))
                        .frame(width: 12)
                        .opacity(row.drivers.isEmpty ? 0 : 1)
                    Text(row.stage)
                        .font(.system(.callout, design: .monospaced))
                        .lineLimit(1)
                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(row.drivers.isEmpty)
            .frame(width: Column.name, alignment: .leading)
            .padding(.leading, 12)
            .help(isExpanded ? "Hide the driver split" : "Show the driver split")
            .accessibilityIdentifier("token-usage-stage-\(row.stage)")
            driverBar(row, maxTokens: maxTokens)
                .frame(maxWidth: .infinity)
            Text(TokenUsageStageFormatter.tokensText(row.measurement))
                .frame(width: Column.tokens, alignment: .trailing)
                .help(tokensHelp(row.measurement))
            Text(TokenUsageStageFormatter.shareText(row.shareOfTotalTokens))
                .frame(width: Column.share, alignment: .trailing)
            if estimateUsd {
                Text(TokenUsageStageFormatter.usdText(row.measurement))
                    .frame(width: usdWidth, alignment: .trailing)
                    .help("Estimate from a rate table, not billing")
            }
        }
        .font(.callout.monospacedDigit())
        .padding(.horizontal, 14)
        .padding(.vertical, 3)
    }

    private func tokensHelp(_ measurement: CostMeasurement) -> String {
        var parts = ["\(measurement.runsMeasured) measured of \(measurement.runsTotal) runs"]
        if measurement.runsUnmeasured > 0 {
            parts.append("\(measurement.runsUnmeasured) unmeasured (not counted as zero)")
        }
        if measurement.runsExcludedCreditBilled > 0 {
            parts.append("\(measurement.runsExcludedCreditBilled) credit-billed (excluded)")
        }
        if measurement.tokensPartial {
            parts.append("some runs recorded only some token classes, so this is a floor")
        }
        return parts.joined(separator: " · ")
    }

    /// Stacked bar: its length is the stage's tokens relative to the largest
    /// stage, and its segments are the drivers' shares of the stage.
    private func driverBar(_ row: UsageStageRow, maxTokens: Int64) -> some View {
        GeometryReader { proxy in
            let stageTokens = max(row.measurement.totalTokens, 0)
            let scale = maxTokens > 0 ? CGFloat(stageTokens) / CGFloat(maxTokens) : 0
            let barWidth = proxy.size.width * scale
            HStack(spacing: 0) {
                ForEach(row.drivers) { driver in
                    let fraction = stageTokens > 0
                        ? CGFloat(max(driver.measurement.totalTokens, 0)) / CGFloat(stageTokens)
                        : 0
                    Rectangle()
                        .fill(TokenUsageDriverPalette.color(for: driver.driver))
                        .frame(width: barWidth * fraction)
                        .help("\(driver.label): \(TokenUsageStageFormatter.tokensText(driver.measurement)) tokens")
                }
                Spacer(minLength: 0)
            }
            .frame(height: 10)
            .clipShape(RoundedRectangle(cornerRadius: 2))
            .frame(maxHeight: .infinity, alignment: .center)
        }
        .frame(height: 14)
    }

    private func driverRow(_ driver: UsageStageDriverRow, stage: UsageStageRow) -> some View {
        HStack(spacing: 8) {
            HStack(spacing: 6) {
                Circle()
                    .fill(TokenUsageDriverPalette.color(for: driver.driver))
                    .frame(width: 8, height: 8)
                Text(driver.label)
                    .lineLimit(1)
                Spacer(minLength: 0)
            }
            .frame(width: Column.name, alignment: .leading)
            .padding(.leading, 40)
            Spacer()
                .frame(maxWidth: .infinity)
            Text(TokenUsageStageFormatter.tokensText(driver.measurement))
                .frame(width: Column.tokens, alignment: .trailing)
                .help(tokensHelp(driver.measurement))
            // A driver's share is of its stage, so the column reads as the split.
            Text(TokenUsageStageFormatter.shareText(driver.shareOfStageTokens))
                .frame(width: Column.share, alignment: .trailing)
                .help("Share of \(stage.stage)")
            if estimateUsd {
                Text(TokenUsageStageFormatter.usdText(driver.measurement))
                    .frame(width: usdWidth, alignment: .trailing)
            }
        }
        .font(.caption.monospacedDigit())
        .foregroundStyle(.secondary)
        .padding(.horizontal, 14)
        .padding(.vertical, 1)
        .accessibilityIdentifier("token-usage-stage-driver-\(stage.stage)-\(driver.driver)")
    }

    // MARK: - Coverage

    private func partialBanner(_ note: TokenUsageStageCoverageNote) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Label("Partial data: these figures are not complete.", systemImage: "exclamationmark.triangle.fill")
                .font(.callout.weight(.semibold))
                .foregroundStyle(.orange)
            ForEach(note.partialReasons, id: \.self) { reason in
                Text(reason)
                    .font(.caption)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.orange.opacity(0.12))
        .accessibilityIdentifier("token-usage-by-stage-partial")
    }

    private func footer(_ note: TokenUsageStageCoverageNote, drivers: [DriverUsageCoverage]) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            if estimateUsd {
                TokenUsageUnpricedNotice(drivers: drivers)
            }
            Text(note.exclusions)
                .font(.caption)
            ForEach(note.footnotes, id: \.self) { line in
                Text(line)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if !note.isPartial {
                Text("Every run in this range that can carry tokens was measured, and the engine counted all of them (no run cap).")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityIdentifier("token-usage-by-stage-footer")
    }

    // MARK: - States

    private func emptyState() -> some View {
        VStack(spacing: 6) {
            Text("No measured token runs in this range")
                .font(.headline)
            Text("Runs with no recorded tokens are not shown; they are unknown, not zero. Credit-billed (Kiro) runs are never scored as zero tokens.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("token-usage-by-stage-empty")
    }

    @ViewBuilder
    private var placeholder: some View {
        if loading {
            ProgressView("Loading stage breakdown…")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if !connected {
            Text("Waiting for engine connection…")
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            Text("No stage breakdown loaded yet.")
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }
}

// MARK: - Engine report models

/// One driver's share of a pipeline stage, as the engine computed it.
struct UsageStageDriverRow: Codable, Equatable, Hashable, Sendable, Identifiable {
    var driver: String
    var label: String
    var measurement: CostMeasurement
    var shareOfStageTokens: Double?

    var id: String { driver }
}

/// One pipeline stage with its engine-computed totals and per-driver split.
struct UsageStageRow: Codable, Equatable, Hashable, Sendable, Identifiable {
    var stage: String
    var measurement: CostMeasurement
    var drivers: [UsageStageDriverRow]
    var shareOfTotalTokens: Double?

    var id: String { stage }
}

/// One bucket of stages, folded and shared by the engine.
struct UsageStageBucketRow: Codable, Equatable, Hashable, Sendable {
    var bucket: String
    var stages: [String]
    var measurement: CostMeasurement
    var shareOfTotalTokens: Double?
}

/// Reply to `get_token_usage_stage_breakdown`. The engine builds it from the
/// same run classification, fold and pricing as the rows report, but without
/// the rows report's run cap. Totals, buckets and shares all come from the
/// engine; the app only arranges, formats and draws them.
struct TokenUsageStageBreakdownReport: Codable, Equatable, Hashable, Sendable {
    var captureStartEpochS: Int64
    var coverage: UsageCoverage
    var generatedAtEpochS: Int64
    var overall: CostMeasurement
    var sinceEpochS: Int64
    var spansCaptureBoundary: Bool
    /// True when the engine stopped aggregating early. The view must then
    /// present the figures as partial. Today's engine never caps this query.
    var truncated: Bool
    var untilEpochS: Int64
    var pricingGaps: [String]
    var stages: [UsageStageRow]
    var buckets: [UsageStageBucketRow]
    /// Absent from an engine that predates the Waste tab.
    var waste: UsageWasteBreakdown? = nil

    static func parse(_ value: Any) -> TokenUsageStageBreakdownReport? {
        guard JSONSerialization.isValidJSONObject(value),
              let data = try? JSONSerialization.data(withJSONObject: value)
        else { return nil }
        return parse(data: data)
    }

    static func parse(data: Data) -> TokenUsageStageBreakdownReport? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(TokenUsageStageBreakdownReport.self, from: data)
    }
}

typealias TokenUsageStageBreakdownSessionState = UsageRequestState<TokenUsageStageBreakdownReport>

/// Display names for the engine's stage buckets. The engine decides which
/// stages belong to which bucket; the raw stage names stay visible under each.
enum UsageStageBucket: String, Identifiable, Sendable {
    case implementation
    case revisions
    case review
    case coordinator
    case postMergeFollowUps = "post-merge-follow-ups"
    case utilityCalls = "utility-calls"
    case other

    var id: String { rawValue }

    var title: String {
        switch self {
        case .implementation: return "Implementation"
        case .revisions: return "Revisions"
        case .review: return "Review"
        case .coordinator: return "Coordinator"
        case .postMergeFollowUps: return "Post-merge follow-ups"
        case .utilityCalls: return "Utility calls"
        case .other: return "Other stages"
        }
    }

    /// A short description of the stages in the group, shown beside its title.
    var detail: String {
        switch self {
        case .implementation: return "work filed and minted by the pipeline"
        case .revisions: return "review findings, conflicts and CI fixes"
        case .review: return "pre-merge, post-merge, guide and supervisor"
        case .coordinator: return "coordinator sessions"
        case .postMergeFollowUps: return "work after a merge"
        case .utilityCalls: return "direct engine model calls, review guides excepted"
        case .other: return "stages not in a named group"
        }
    }
}

/// One bucket with its stage rows and the engine's folded figures for it.
struct UsageStageBucketSection: Equatable, Identifiable, Sendable {
    var id: String
    var bucket: UsageStageBucket
    var rows: [UsageStageRow]
    var measurement: CostMeasurement
    var shareOfTotalTokens: Double?
}

enum TokenUsageStageBreakdownLayout {
    /// The engine's buckets in its order, each joined to its stage rows. A
    /// bucket id from a newer engine is shown as "Other stages".
    static func sections(_ report: TokenUsageStageBreakdownReport) -> [UsageStageBucketSection] {
        let rows = Dictionary(report.stages.map { ($0.stage, $0) }, uniquingKeysWith: { first, _ in first })
        return report.buckets.map { bucket in
            UsageStageBucketSection(
                id: bucket.bucket,
                bucket: UsageStageBucket(rawValue: bucket.bucket) ?? .other,
                rows: bucket.stages.compactMap { rows[$0] },
                measurement: bucket.measurement,
                shareOfTotalTokens: bucket.shareOfTotalTokens
            )
        }
    }
}
