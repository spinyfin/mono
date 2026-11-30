import SwiftUI

/// One ranked run with its position, so the table can show rank without the
/// view counting.
struct TopRunTableRow: Identifiable, Equatable {
    let rank: Int
    let row: CostTopRow

    var id: String { row.runId }

    static func rows(_ report: TopCostReport) -> [TopRunTableRow] {
        report.rows.enumerated().map { TopRunTableRow(rank: $0.offset + 1, row: $0.element) }
    }
}

/// The Top runs tab: a flat ranking of the highest-token runs in the window's
/// range, straight from `get_top_cost_consumers`. Selecting a row opens the
/// run's inspector, the same one the Breakdown tab shows, when the Breakdown
/// holds that run; otherwise a summary built from the ranking's own figures.
struct TokenUsageTopRunsView: View {
    let report: TopCostReport?
    let loading: Bool
    let estimateUsd: Bool
    let connected: Bool
    /// The Breakdown tab's current tree, searched for the selected run.
    let roots: [TokenUsageTableNode]
    let spansCaptureBoundary: Bool
    var selectFirstOnLoad = false

    @State private var selection: Set<String> = []

    var body: some View {
        VStack(spacing: 0) {
            if let report {
                if report.rows.isEmpty {
                    emptyRanking(report)
                } else {
                    HSplitView {
                        table(report)
                        if let row = selectedRow(report) {
                            inspector(for: row)
                                .frame(minWidth: 280, idealWidth: 320, maxWidth: 420)
                        }
                    }
                }
                Divider()
                footer(report)
            } else {
                placeholder
            }
        }
        .onAppear { reconcileSelection() }
        .onChange(of: report) { _, _ in reconcileSelection() }
    }

    // MARK: - Table

    private func table(_ report: TopCostReport) -> some View {
        Table(TopRunTableRow.rows(report), selection: $selection) {
            identityColumns
            detailColumns
        }
        .accessibilityIdentifier("token-usage-top-runs-table")
    }

    // The columns that answer "what was it and what did it cost" come first, so
    // they stay on screen beside the inspector; the class split and run
    // metadata follow.
    @TableColumnBuilder<TopRunTableRow, Never>
    private var identityColumns: some TableColumnContent<TopRunTableRow, Never> {
        TableColumn("#") { item in
            Text("\(item.rank)")
                .monospacedDigit()
                .foregroundStyle(.secondary)
        }
        .width(min: 28, ideal: 32)
        TableColumn("Work item") { item in
            Text(TokenUsageFormatter.workItemLabel(
                shortId: item.row.shortId,
                workItemId: item.row.workItemId,
                name: item.row.name
            ))
            .lineLimit(1)
            .help(item.row.workItemId)
        }
        .width(min: 140, ideal: 175)
        TableColumn("Driver") { item in
            Text(TokenUsageFormatter.topRunDriver(item.row))
                .foregroundStyle(item.row.driver == nil ? .secondary : .primary)
        }
        .width(min: 60, ideal: 70)
        TableColumn("Model") { item in
            Text(item.row.model ?? "—")
                .foregroundStyle(item.row.model == nil ? .secondary : .primary)
                .lineLimit(1)
                .help(item.row.model == nil ? "Model not recorded" : "")
        }
        .width(min: 90, ideal: 110)
        TableColumn("Total") { item in
            Text(TokenUsageFormatter.topRunTotal(item.row).display)
                .fontWeight(.semibold)
                .monospacedDigit()
        }
        .width(min: 80, ideal: 95)
        TableColumn("Caveats") { item in
            caveatCell(item.row)
        }
        .width(min: 50, ideal: 56)
        TableColumn("Est. USD") { item in
            if let figure = TokenUsageFormatter.topRunUsd(item.row, requested: estimateUsd) {
                Text(figure.display)
                    .foregroundStyle(figure.isUnknown ? .secondary : .primary)
                    .monospacedDigit()
            } else {
                EmptyView()
            }
        }
        .width(min: estimateUsd ? 90 : 1, ideal: estimateUsd ? 130 : 1)
    }

    @TableColumnBuilder<TopRunTableRow, Never>
    private var detailColumns: some TableColumnContent<TopRunTableRow, Never> {
        TableColumn("Input") { item in
            classCell(item.row.inputTokens)
        }
        .width(min: 70, ideal: 85)
        TableColumn("Output") { item in
            classCell(item.row.outputTokens)
        }
        .width(min: 70, ideal: 85)
        TableColumn("Cache write") { item in
            classCell(item.row.cacheCreationTokens)
        }
        .width(min: 80, ideal: 95)
        TableColumn("Cache read") { item in
            classCell(item.row.cacheReadTokens)
        }
        .width(min: 80, ideal: 95)
        TableColumn("Kind") { item in
            Text(item.row.kind)
                .font(.caption)
                .lineLimit(1)
        }
        .width(min: 110, ideal: 150)
        TableColumn("Status") { item in
            Text(item.row.status)
        }
        .width(min: 70, ideal: 90)
        TableColumn("Started") { item in
            Text(item.row.startedAtEpochS.map(TokenUsageFormatter.utcTimestampString(epochS:)) ?? "—")
                .font(.caption.monospacedDigit())
                .foregroundStyle(item.row.startedAtEpochS == nil ? .secondary : .primary)
        }
        .width(min: 120, ideal: 140)
    }

    private func classCell(_ value: Int64?) -> some View {
        let figure = TokenUsageFormatter.topRunClass(value)
        return Text(figure.display)
            .foregroundStyle(figure.isUnknown ? .secondary : .primary)
            .monospacedDigit()
    }

    private func caveatCell(_ row: CostTopRow) -> some View {
        let caveats = TokenUsageFormatter.topRunCaveats(row, estimateRequested: estimateUsd)
        return HStack(spacing: 4) {
            ForEach(caveats, id: \.code) { caveat in
                Image(systemName: TokenUsageFormatter.caveatSymbol(caveat.code))
                    .foregroundStyle(.orange)
                    .help(TokenUsageFormatter.caveatSentence(caveat))
            }
        }
        .help(TokenUsageFormatter.caveatColumnTooltip(for: caveats))
    }

    // MARK: - Inspector

    private func selectedRow(_ report: TopCostReport) -> CostTopRow? {
        guard let id = selection.first else { return nil }
        return report.rows.first { $0.runId == id }
    }

    @ViewBuilder
    private func inspector(for row: CostTopRow) -> some View {
        if let node = TokenUsageTree.runNode(runId: row.runId, in: roots) {
            TokenUsageInspector(node: node, spansCaptureBoundary: spansCaptureBoundary) {}
        } else {
            TopRunSummaryInspector(row: row, estimateUsd: estimateUsd)
        }
    }

    // MARK: - States

    private func emptyRanking(_ report: TopCostReport) -> some View {
        VStack(spacing: 6) {
            Text("No measured runs in this range")
                .font(.headline)
            Text("Runs with no recorded tokens are not ranked; they are unknown, not zero.")
                .font(.callout)
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    @ViewBuilder
    private var placeholder: some View {
        if loading {
            ProgressView("Loading top runs…")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if !connected {
            Text("Waiting for engine connection…")
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            Text("No top runs loaded yet.")
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private func footer(_ report: TopCostReport) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(TokenUsageFormatter.topRunsHeadline(report))
                .font(.callout.monospacedDigit())
            ForEach(TokenUsageFormatter.topRunsNotes(report, estimateRequested: estimateUsd), id: \.self) { note in
                Text(note)
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            if let mixed = TokenUsageFormatter.topRunsMixedConventionNote(report) {
                Text(mixed)
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            if estimateUsd, report.rows.contains(where: { $0.estimatedUsd != nil }) {
                Text("USD figures are estimates from a rate table, not billing.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    // MARK: - Selection

    /// Keep the selection on a row that is still ranked. A capture scene opens
    /// on the first row so the screenshot shows the inspector.
    private func reconcileSelection() {
        guard let report else {
            selection = []
            return
        }
        if let id = selection.first, !report.rows.contains(where: { $0.runId == id }) {
            selection = []
        }
        if selectFirstOnLoad, selection.isEmpty, let first = report.rows.first {
            selection = [first.runId]
        }
    }
}

/// The inspector for a ranked run the Breakdown does not hold (a filter, a
/// grouping or the Breakdown's run cap left it out): the ranking's own figures.
private struct TopRunSummaryInspector: View {
    let row: CostTopRow
    let estimateUsd: Bool

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                Text("Run \(String(row.runId.prefix(8)))")
                    .font(.headline)
                labeled("Work item", TokenUsageFormatter.workItemLabel(
                    shortId: row.shortId,
                    workItemId: row.workItemId,
                    name: row.name
                ))
                labeled("Execution kind", row.kind)
                labeled("Status", row.status)
                labeled("Driver", TokenUsageFormatter.topRunDriver(row))
                labeled("Model", row.model ?? "not recorded")
                labeled("Effort", row.effortLevel ?? "not recorded")
                labeled("Started", row.startedAtEpochS.map(TokenUsageFormatter.utcTimestampString(epochS:)) ?? "not recorded")
                Text("Token classes")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                classRow("Total", TokenUsageFormatter.topRunTotal(row))
                classRow("Input", TokenUsageFormatter.topRunClass(row.inputTokens))
                classRow("Output", TokenUsageFormatter.topRunClass(row.outputTokens))
                classRow("Cache write", TokenUsageFormatter.topRunClass(row.cacheCreationTokens))
                classRow("Cache read", TokenUsageFormatter.topRunClass(row.cacheReadTokens))
                if let usd = TokenUsageFormatter.topRunUsd(row, requested: estimateUsd) {
                    classRow("Estimated USD", usd)
                }
                let caveats = TokenUsageFormatter.topRunCaveats(row, estimateRequested: estimateUsd)
                if !caveats.isEmpty {
                    Text("Caveats")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    ForEach(caveats, id: \.code) { caveat in
                        Text(TokenUsageFormatter.caveatSentence(caveat))
                            .font(.callout)
                    }
                }
                Text("This run is not in the Breakdown's current rows (a filter, a grouping or its run cap left it out), so only the ranking's own figures are shown.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(Color(nsColor: .windowBackgroundColor))
        .accessibilityIdentifier("token-usage-top-run-summary")
    }

    private func labeled(_ title: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text(value)
                .font(.callout)
                .textSelection(.enabled)
        }
    }

    private func classRow(_ title: String, _ figure: TokenUsageFormatter.Figure) -> some View {
        HStack {
            Text(title)
            Spacer()
            Text(figure.display)
                .foregroundStyle(figure.isUnknown ? .secondary : .primary)
                .monospacedDigit()
        }
    }
}
