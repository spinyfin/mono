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

struct TopCreditRunTableRow: Identifiable, Equatable {
    let rank: Int
    let row: CostCreditTopRow

    var id: String { "credit:\(row.runId)" }

    static func rows(_ report: TopCostReport) -> [TopCreditRunTableRow] {
        report.creditRows.enumerated().map { TopCreditRunTableRow(rank: $0.offset + 1, row: $0.element) }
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
    var expandWarningsOnLoad = false
    /// Asked to fetch a ranked run the Breakdown has not loaded.
    var onSelectRun: ((String) -> Void)? = nil

    static func creditUsdColumnWidth(rows: [CostCreditTopRow], estimateUsd: Bool) -> (min: CGFloat, ideal: CGFloat) {
        guard estimateUsd else { return (1, 1) }
        return rows.contains { $0.creditDerivedUsd != nil } ? (220, 280) : (90, 160)
    }

    private var creditUsdColumnWidth: (min: CGFloat, ideal: CGFloat) {
        Self.creditUsdColumnWidth(rows: report?.creditRows ?? [], estimateUsd: estimateUsd)
    }

    @State private var selection: Set<String> = []

    var body: some View {
        VStack(spacing: 0) {
            if let report {
                Group {
                    if report.rows.isEmpty && report.creditRows.isEmpty {
                        emptyRanking(report)
                    } else {
                        HSplitView {
                            rankingTables(report)
                            if selectedRow(report) != nil || selectedCreditRow(report) != nil {
                                selectedInspector(report)
                                    .frame(minWidth: 280, idealWidth: 320, maxWidth: 420)
                            }
                        }
                    }
                }
                .frame(minHeight: 160, maxHeight: .infinity)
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

    private func rankingTables(_ report: TopCostReport) -> some View {
        VStack(spacing: 0) {
            if !report.rows.isEmpty {
                table(report)
            } else {
                emptyRanking(report)
                    .frame(minHeight: 80)
            }
            if !report.creditRows.isEmpty || !report.creditTotals.isEmpty {
                Divider()
                creditSection(report)
            }
        }
    }

    private func table(_ report: TopCostReport) -> some View {
        Table(TopRunTableRow.rows(report), selection: $selection) {
            identityColumns
            detailColumns
        }
        .accessibilityIdentifier("token-usage-top-runs-table")
    }

    private func creditSection(_ report: TopCostReport) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            if let headline = TokenUsageFormatter.topCreditRunsHeadline(report) {
                Text(headline)
                    .font(.callout.weight(.semibold))
                    .padding(.horizontal, 14)
                    .padding(.top, 8)
            }
            ForEach(TokenUsageFormatter.creditTotalsSummary(report.creditTotals), id: \.self) { line in
                Text(line)
                    .font(.caption.monospacedDigit())
                    .padding(.horizontal, 14)
            }
            if !report.creditRows.isEmpty {
                Table(TopCreditRunTableRow.rows(report), selection: $selection) {
                    creditIdentityColumns
                }
                .accessibilityIdentifier("token-usage-top-credit-runs-table")
            }
            if let truncated = TokenUsageFormatter.topCreditRunsTruncationNote(report) {
                Text(truncated)
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .padding(.horizontal, 14)
                    .padding(.bottom, 6)
            }
        }
    }

    @TableColumnBuilder<TopCreditRunTableRow, Never>
    private var creditIdentityColumns: some TableColumnContent<TopCreditRunTableRow, Never> {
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
            Text(TokenUsageFormatter.driverLabel(item.row.driver))
                .foregroundStyle(item.row.driver == nil ? .secondary : .primary)
        }
        .width(min: 60, ideal: 70)
        TableColumn("Model") { item in
            Text(item.row.model ?? "—")
                .foregroundStyle(item.row.model == nil ? .secondary : .primary)
                .lineLimit(1)
        }
        .width(min: 90, ideal: 110)
        TableColumn("Credits") { item in
            Text(TokenUsageFormatter.runCreditsCell(item.row.providerCredits, creditBilled: true))
                .fontWeight(.semibold)
                .monospacedDigit()
        }
        .width(min: 120, ideal: 180)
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
        TableColumn("Est. USD") { item in
            if let figure = TokenUsageFormatter.topCreditRunUsd(item.row, requested: estimateUsd) {
                Text(figure.display)
                    .foregroundStyle(figure.isUnknown ? .secondary : .primary)
                    .monospacedDigit()
            } else {
                EmptyView()
            }
        }
        .width(min: creditUsdColumnWidth.min, ideal: creditUsdColumnWidth.ideal)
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
            Text(FriendlyDate.format(epochSeconds: item.row.startedAtEpochS) ?? "—")
                .font(.caption.monospacedDigit())
                .foregroundStyle(item.row.startedAtEpochS == nil ? .secondary : .primary)
                .help(FriendlyDate.absolute(epochSeconds: item.row.startedAtEpochS) ?? "")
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

    private func selectedCreditRow(_ report: TopCostReport) -> CostCreditTopRow? {
        guard let id = selection.first else { return nil }
        let runId = id.hasPrefix("credit:") ? String(id.dropFirst("credit:".count)) : id
        return report.creditRows.first { $0.runId == runId }
    }

    @ViewBuilder
    private func selectedInspector(_ report: TopCostReport) -> some View {
        if let row = selectedRow(report) {
            inspector(for: row)
        } else if let credit = selectedCreditRow(report) {
            creditInspector(for: credit)
        }
    }

    @ViewBuilder
    private func inspector(for row: CostTopRow) -> some View {
        if let node = TokenUsageTree.runNode(runId: row.runId, in: roots) {
            TokenUsageInspector(node: node, spansCaptureBoundary: spansCaptureBoundary) {}
        } else {
            TopRunSummaryInspector(row: row, estimateUsd: estimateUsd)
                .id(row.runId)
                .onAppear { onSelectRun?(row.runId) }
        }
    }

    @ViewBuilder
    private func creditInspector(for row: CostCreditTopRow) -> some View {
        if let node = TokenUsageTree.runNode(runId: row.runId, in: roots) {
            TokenUsageInspector(node: node, spansCaptureBoundary: spansCaptureBoundary) {}
        } else {
            TopCreditRunSummaryInspector(row: row, estimateUsd: estimateUsd)
                .id(row.runId)
                .onAppear { onSelectRun?(row.runId) }
        }
    }

    // MARK: - States

    private func emptyRanking(_ report: TopCostReport) -> some View {
        VStack(spacing: 6) {
            Text("No measured token runs in this range")
                .font(.headline)
            Text("Runs with no recorded tokens are not ranked; they are unknown, not zero. Credit-billed runs are listed separately and are never scored as zero tokens.")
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
                .help("\(FriendlyDate.absolute(Date(timeIntervalSince1970: TimeInterval(report.sinceEpochS)))) to \(FriendlyDate.absolute(Date(timeIntervalSince1970: TimeInterval(report.untilEpochS))))")
            if estimateUsd {
                TokenUsageUnpricedNotice(drivers: report.driverCoverage)
            }
            ForEach(TokenUsageFormatter.topRunsNotes(report, estimateRequested: estimateUsd), id: \.self) { note in
                Text(note)
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            ForEach(UnmeasuredCoordinatorGroup.groups(report)) { group in
                TokenUsageUnmeasuredWarning(group: group, initiallyExpanded: expandWarningsOnLoad)
            }
            if let mixed = TokenUsageFormatter.topRunsMixedConventionNote(report) {
                Text(mixed)
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            let hasDerivedCredits = report.creditRows.contains { $0.creditDerivedUsd != nil }
            if estimateUsd, report.rows.contains(where: { $0.estimatedUsd != nil }) || hasDerivedCredits {
                Text("USD figures are estimates from a rate table, not billing.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if estimateUsd, hasDerivedCredits {
                Text("Kiro credits are valued at a configured per-credit rate as a derived view, not billing truth or token list pricing.")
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
        let tokenIds = Set(report.rows.map(\.runId))
        let creditIds = Set(report.creditRows.map { "credit:\($0.runId)" })
        if let id = selection.first, !tokenIds.contains(id) && !creditIds.contains(id) {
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
                labeled(
                    "Started",
                    FriendlyDate.format(epochSeconds: row.startedAtEpochS) ?? "not recorded",
                    help: FriendlyDate.absolute(epochSeconds: row.startedAtEpochS)
                )
                Text("Token classes")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                classRow("Total", TokenUsageFormatter.topRunTotal(row))
                classRow("Input", TokenUsageFormatter.topRunClass(row.inputTokens))
                classRow("Output", TokenUsageFormatter.topRunClass(row.outputTokens))
                classRow(TokenUsageFormatter.cacheWriteTitle(models: row.model.map { [$0] } ?? []), TokenUsageFormatter.topRunClass(row.cacheCreationTokens))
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

    private func labeled(_ title: String, _ value: String, help: String? = nil) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text(value)
                .font(.callout)
                .textSelection(.enabled)
                .help(help ?? "")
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

/// Inspector for a credit-billed run the Breakdown does not hold.
private struct TopCreditRunSummaryInspector: View {
    let row: CostCreditTopRow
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
                labeled("Driver", TokenUsageFormatter.driverLabel(row.driver))
                labeled("Model", row.model ?? "not recorded")
                labeled("Effort", row.effortLevel ?? "not recorded")
                labeled(
                    "Started",
                    FriendlyDate.format(epochSeconds: row.startedAtEpochS) ?? "not recorded",
                    help: FriendlyDate.absolute(epochSeconds: row.startedAtEpochS)
                )
                Text("Credits")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Text(TokenUsageFormatter.runCreditsCell(row.providerCredits, creditBilled: true))
                    .font(.callout.monospacedDigit())
                labeled("Tokens", TokenUsageFormatter.Figure.unknown("(credit-billed)").display)
                if let usd = TokenUsageFormatter.topCreditRunUsd(row, requested: estimateUsd) {
                    labeled("Estimated USD", usd.display)
                }
                Text("Credit-billed runs are ranked separately from token totals and are never scored as zero tokens.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(Color(nsColor: .windowBackgroundColor))
        .accessibilityIdentifier("token-usage-top-credit-run-summary")
    }

    private func labeled(_ title: String, _ value: String, help: String? = nil) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text(value)
                .font(.callout)
                .textSelection(.enabled)
                .help(help ?? "")
        }
    }
}
