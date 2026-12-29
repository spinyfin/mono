import Foundation
import SwiftUI

/// The Waste tab: the window's spend sorted by the engine into categories that
/// never overlap. Arrives on the stage breakdown reply; this view only lays it
/// out.
struct TokenUsageWasteView: View {
    let report: TokenUsageStageBreakdownReport?
    let loading: Bool
    let estimateUsd: Bool
    let connected: Bool
    let openCard: (_ taskId: String, _ productId: String) -> Void

    @State private var expanded: Set<String>

    init(
        report: TokenUsageStageBreakdownReport?,
        loading: Bool,
        estimateUsd: Bool,
        connected: Bool,
        initiallyExpanded: Set<String> = [],
        openCard: @escaping (_ taskId: String, _ productId: String) -> Void
    ) {
        self.report = report
        self.loading = loading
        self.estimateUsd = estimateUsd
        self.connected = connected
        self.openCard = openCard
        _expanded = State(initialValue: initiallyExpanded)
    }

    private var usdWidth: CGFloat {
        if let report, TokenUsageStageFormatter.hasCreditDerivedUsd(report) {
            return Column.usdDerived
        }
        return report?.overall.estimatedUsdPartial == true ? Column.usdMinimum : Column.usd
    }

    private enum Column {
        static let tokens: CGFloat = 130
        static let share: CGFloat = 90
        static let runs: CGFloat = 60
        static let usd: CGFloat = 112
        /// Room for the "≥" mark and the excluded share.
        static let usdMinimum: CGFloat = 196
        /// Room for derived Kiro credit-to-dollar labels alongside estimates.
        static let usdDerived: CGFloat = 320
    }

    var body: some View {
        VStack(spacing: 0) {
            if let report, let waste = report.waste {
                let note = TokenUsageStageFormatter.coverageNote(report, estimateRequested: estimateUsd)
                if note.isPartial {
                    partialBanner(note)
                }
                if report.overall.runsTotal == 0 {
                    emptyState
                } else {
                    content(report, waste: waste)
                }
                Divider()
                footer(note, report: report, waste: waste)
            } else {
                placeholder
            }
        }
        .accessibilityIdentifier("token-usage-waste")
    }

    // MARK: - Content

    private func content(_ report: TokenUsageStageBreakdownReport, waste: UsageWasteBreakdown) -> some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                summaryHeader(report, waste: waste)
                columnHeader
                ForEach(waste.categories) { category in
                    Divider()
                    categoryRow(category)
                    if expanded.contains(category.id) {
                        categoryDetail(category)
                    }
                }
            }
            .padding(.bottom, 8)
        }
    }

    private func summaryHeader(_ report: TokenUsageStageBreakdownReport, waste: UsageWasteBreakdown) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            Text(TokenUsageWasteFormatter.tokensText(waste.total) + " wasted tokens")
                .font(.title3.weight(.semibold).monospacedDigit())
            if estimateUsd {
                Text(TokenUsageStageFormatter.usdText(waste.total, spelledOut: true) + " (estimate)")
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
            Text("\(TokenUsageStageFormatter.shareText(waste.shareOfTotalTokens)) of \(TokenUsageStageFormatter.tokensText(report.overall)) tokens · \(waste.total.runsTotal) runs")
                .font(.callout.monospacedDigit())
                .foregroundStyle(.secondary)
            Spacer()
        }
        .padding(.horizontal, 14)
        .padding(.top, 12)
        .padding(.bottom, 8)
    }

    private var columnHeader: some View {
        HStack(spacing: 8) {
            Text("Category")
                .frame(maxWidth: .infinity, alignment: .leading)
            Text("Tokens")
                .frame(width: Column.tokens, alignment: .trailing)
            Text("% of total")
                .frame(width: Column.share, alignment: .trailing)
            Text("Runs")
                .frame(width: Column.runs, alignment: .trailing)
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

    private func categoryRow(_ category: UsageWasteCategoryRow) -> some View {
        let isExpanded = expanded.contains(category.id)
        let expandable = category.measurement.runsTotal > 0
        return HStack(alignment: .top, spacing: 8) {
            Button {
                if isExpanded { expanded.remove(category.id) } else { expanded.insert(category.id) }
            } label: {
                HStack(alignment: .firstTextBaseline, spacing: 4) {
                    Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                        .font(.caption2.weight(.bold))
                        .frame(width: 12)
                        .opacity(expandable ? 1 : 0)
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 6) {
                            Text(category.label)
                                .font(.callout.weight(.semibold))
                            if category.soft {
                                softBadge
                            }
                        }
                        Text(category.note)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(!expandable)
            .frame(maxWidth: .infinity, alignment: .leading)
            .help(isExpanded ? "Hide the top cards" : "Show the top cards")
            .accessibilityIdentifier("token-usage-waste-category-\(category.id)")
            figures(category.measurement, share: category.shareOfTotalTokens)
        }
        .font(.callout.monospacedDigit())
        .padding(.horizontal, 14)
        .padding(.vertical, 6)
    }

    private var softBadge: some View {
        Text("soft")
            .font(.caption2.weight(.semibold))
            .foregroundStyle(.orange)
            .padding(.horizontal, 5)
            .padding(.vertical, 1)
            .background(Color.orange.opacity(0.14), in: Capsule())
            .help("This figure includes work that may have been useful")
    }

    @ViewBuilder
    private func figures(_ measurement: CostMeasurement, share: Double?) -> some View {
        Text(TokenUsageWasteFormatter.tokensText(measurement))
            .frame(width: Column.tokens, alignment: .trailing)
        Text(TokenUsageStageFormatter.shareText(share))
            .frame(width: Column.share, alignment: .trailing)
        Text("\(measurement.runsTotal)")
            .frame(width: Column.runs, alignment: .trailing)
        if estimateUsd {
            Text(TokenUsageStageFormatter.usdText(measurement))
                .frame(width: usdWidth, alignment: .trailing)
                .help("Estimate from a rate table, not billing")
        }
    }

    @ViewBuilder
    private func categoryDetail(_ category: UsageWasteCategoryRow) -> some View {
        if !category.endReasons.isEmpty {
            sectionTitle("By end reason")
            ForEach(category.endReasons) { reason in
                detailRow(reason.measurement) {
                    Text(reason.label)
                        .lineLimit(1)
                }
            }
        }
        sectionTitle("Top cards")
        ForEach(category.items) { item in
            detailRow(item.measurement) {
                itemName(item)
            }
        }
        let hidden = Int(category.itemsTotal) - category.items.count
        if hidden > 0 {
            Text("and \(hidden) more")
                .font(.caption)
                .foregroundStyle(.secondary)
                .padding(.leading, 46)
                .padding(.vertical, 2)
        }
    }

    private func sectionTitle(_ title: String) -> some View {
        Text(title)
            .font(.caption.weight(.semibold))
            .foregroundStyle(.secondary)
            .padding(.leading, 30)
            .padding(.top, 4)
    }

    private func detailRow<Name: View>(
        _ measurement: CostMeasurement,
        @ViewBuilder name: () -> Name
    ) -> some View {
        HStack(spacing: 8) {
            name()
                .padding(.leading, 32)
                .frame(maxWidth: .infinity, alignment: .leading)
            // A detail row's share column stays blank: shares are per category.
            Text(TokenUsageWasteFormatter.tokensText(measurement))
                .frame(width: Column.tokens, alignment: .trailing)
            Color.clear
                .frame(width: Column.share, height: 1)
            Text("\(measurement.runsTotal)")
                .frame(width: Column.runs, alignment: .trailing)
            if estimateUsd {
                Text(TokenUsageStageFormatter.usdText(measurement))
                    .frame(width: usdWidth, alignment: .trailing)
            }
        }
        .font(.caption.monospacedDigit())
        .padding(.horizontal, 14)
        .padding(.vertical, 2)
    }

    @ViewBuilder
    private func itemName(_ item: UsageWasteItemRow) -> some View {
        if let target = item.cardTarget {
            Button {
                openCard(target.taskId, target.productId)
            } label: {
                Text(item.title)
                    .lineLimit(1)
                    .foregroundStyle(Color.accentColor)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help("Open this card on the board")
        } else {
            Text(item.title)
                .lineLimit(1)
                .foregroundStyle(.secondary)
        }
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
        .accessibilityIdentifier("token-usage-waste-partial")
    }

    private func footer(
        _ note: TokenUsageStageCoverageNote,
        report: TokenUsageStageBreakdownReport,
        waste: UsageWasteBreakdown
    ) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            if estimateUsd {
                TokenUsageUnpricedNotice(drivers: report.coverage.byDriver)
            }
            Text("Each run is counted in at most one category, taking the first that applies from the top.")
                .font(.caption)
            Text(TokenUsageWasteFormatter.exclusions(
                report.coverage,
                creditDerivedUsd: TokenUsageStageFormatter.hasCreditDerivedUsd(report)
            ))
                .font(.caption)
            ForEach(waste.notes.map(\.detail) + note.footnotes, id: \.self) { line in
                Text(line)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityIdentifier("token-usage-waste-footer")
    }

    // MARK: - States

    private var emptyState: some View {
        VStack(spacing: 6) {
            Text("No runs in this range")
                .font(.headline)
            Text("There is nothing to sort into waste categories. Try a longer range.")
                .font(.callout)
                .foregroundStyle(.secondary)
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("token-usage-waste-empty")
    }

    @ViewBuilder
    private var placeholder: some View {
        Group {
            if loading {
                ProgressView("Loading waste breakdown…")
            } else if report != nil {
                Text("This engine did not send a waste breakdown. Restart it on a current build.")
            } else if !connected {
                Text("Waiting for engine connection…")
            } else {
                Text("No waste breakdown loaded yet.")
            }
        }
        .foregroundStyle(.secondary)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

enum TokenUsageWasteFormatter {
    /// A category with no runs spent nothing; one whose runs have no token
    /// data is unknown, never zero.
    static func tokensText(_ measurement: CostMeasurement) -> String {
        measurement.runsTotal == 0 ? "0" : TokenUsageStageFormatter.tokensText(measurement)
    }

    /// Run counts include the runs that carry no token figure, so say which
    /// columns leave them out.
    static func exclusions(_ coverage: UsageCoverage, creditDerivedUsd: Bool = false) -> String {
        if creditDerivedUsd {
            return "Left out of tokens and shares, though counted under Runs: unmeasured runs (no recorded tokens): \(coverage.runsUnmeasured) (also left out of USD); credit-billed (Kiro) runs: \(coverage.runsExcludedCreditBilled) (excluded from tokens and shares). Kiro runs with recorded credits are included in dollars as a derived value; runs without recorded credits are not priced."
        }
        return "Left out of tokens, shares and USD, though counted under Runs: unmeasured runs (no recorded tokens): \(coverage.runsUnmeasured); credit-billed (Kiro) runs: \(coverage.runsExcludedCreditBilled)."
    }
}

// MARK: - Engine report models

/// Every waste category over one window, as the engine computed it.
struct UsageWasteBreakdown: Codable, Equatable, Hashable, Sendable {
    var total: CostMeasurement
    var shareOfTotalTokens: Double?
    var categories: [UsageWasteCategoryRow]
    var notes: [UsageNote]
}

struct UsageWasteCategoryRow: Codable, Equatable, Hashable, Sendable, Identifiable {
    var id: String
    var label: String
    var note: String
    var soft: Bool
    var measurement: CostMeasurement
    var shareOfTotalTokens: Double?
    var endReasons: [UsageWasteEndReasonRow]
    var items: [UsageWasteItemRow]
    var itemsTotal: UInt32
}

struct UsageWasteEndReasonRow: Codable, Equatable, Hashable, Sendable, Identifiable {
    var value: String
    var label: String
    var measurement: CostMeasurement

    var id: String { value }
}

/// One card's runs within a category.
struct UsageWasteItemRow: Codable, Equatable, Hashable, Sendable, Identifiable {
    var taskId: String?
    var productId: String?
    var shortId: Int64?
    var name: String
    var deleted: Bool
    var measurement: CostMeasurement

    var id: String { taskId ?? "" }

    /// The card to open, if there is one: a deleted card and runs with no work
    /// item have none.
    var cardTarget: (taskId: String, productId: String)? {
        guard !deleted, let taskId, let productId else { return nil }
        return (taskId, productId)
    }

    var title: String {
        let base = shortId.map { "T\($0)  \(name)" } ?? name
        return deleted ? "\(base) (deleted)" : base
    }
}
