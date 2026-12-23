import SwiftUI

/// The Experiments tab: Treatment vs Control comparison card for one selected
/// experiment (or the Sol vs Astra Codex comparison). Every figure and delta is
/// engine-computed; this view only formats and lays out `ExperimentComparisonSnapshot`.
struct TokenUsageExperimentsView: View {
    let snapshot: ExperimentComparisonSnapshot?
    let loading: Bool
    let connected: Bool
    let onDrillDown: (String, String) -> Void
    let onJumpToOverTime: (String) -> Void
    let initialHealthExpanded: Bool

    @State private var splitByDriver: Bool

    init(
        snapshot: ExperimentComparisonSnapshot?,
        loading: Bool,
        connected: Bool,
        initialSplitByDriver: Bool = false,
        initialHealthExpanded: Bool = false,
        onDrillDown: @escaping (String, String) -> Void,
        onJumpToOverTime: @escaping (String) -> Void
    ) {
        self.snapshot = snapshot
        self.loading = loading
        self.connected = connected
        self.initialHealthExpanded = initialHealthExpanded
        _splitByDriver = State(initialValue: initialSplitByDriver)
        self.onDrillDown = onDrillDown
        self.onJumpToOverTime = onJumpToOverTime
    }

    var body: some View {
        if let snapshot {
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    if loading {
                        ProgressView("Updating comparison…")
                            .font(.callout)
                    }
                    headerCard(snapshot)
                    if let health = snapshot.health {
                        TokenUsageExperimentHealthView(health: health, selectedDriver: snapshot.selectedDriverFilter,
                            applicableDrivers: snapshot.applicableDrivers, initiallyExpanded: initialHealthExpanded)
                            .id(snapshot.target.experimentKey)
                    }
                    if let balance = snapshot.health?.balance {
                        TokenUsageExperimentBalanceView(balance: balance)
                    }
                    if let readout = snapshot.readout {
                        TokenUsageExperimentReadoutView(readout: readout)
                        if let whole = snapshot.wholeFamilyReadout {
                            TokenUsageExperimentReadoutView(readout: whole)
                        }
                    }
                    usageCard(snapshot)
                    outcomeCard(snapshot)
                    if snapshot.target.experimentKey != nil {
                        TokenUsageExperimentDurationView(availability: snapshot.executionDurationsState)
                    }
                    if !snapshot.notes.isEmpty {
                        notesBlock(snapshot)
                    }
                }
                .padding(14)
            }
            .accessibilityIdentifier("token-usage-experiments")
        } else if loading {
            VStack(spacing: 12) {
                ProgressView("Loading experiment comparison…")
                Text("Comparing token usage and outcomes for enrolled families.")
                    .font(.callout)
                Text("The comparison includes enrolled families, revisions, reviews, and CI repairs. You can change the experiment, cohort, driver, or date range above while it loads.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: 440)
            }
            .padding()
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            Text(connected ? "Select an experiment to compare Treatment vs Control." : "Waiting for engine connection…")
                .font(.callout)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    // MARK: - Header card

    private func headerCard(_ snapshot: ExperimentComparisonSnapshot) -> some View {
        ExperimentSectionCard {
            VStack(alignment: .leading, spacing: 8) {
                HStack(alignment: .center, spacing: 10) {
                    Text(snapshot.title)
                        .font(.title3.weight(.semibold))
                    stateBadge(snapshot.stateLabel, tone: snapshot.stateTone)
                    Spacer()
                    if snapshot.supportsOverTimeTrend, let key = snapshot.target.experimentKey {
                        Button {
                            onJumpToOverTime(key)
                        } label: {
                            Label("View trend over time", systemImage: "chart.xyaxis.line")
                        }
                        .controlSize(.small)
                        .help("Open Over time grouped by experiment arm for \(key)")
                    }
                }

                if let description = snapshot.experimentDescription, !description.isEmpty {
                    Text(description).font(.callout).textSelection(.enabled)
                }
                if let timing = snapshot.timing {
                    TokenUsageExperimentTimingView(timing: timing)
                }

                if snapshot.target.experimentKey != nil {
                    if let verdict = snapshot.selectedHealthCohort?.verdict {
                        TokenUsageExperimentVerdictView(verdict: verdict)
                    } else {
                        Text(snapshot.readout == nil ? "Verdict unavailable in this report" : "Experiment health unavailable in this report")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                    if let cohort = snapshot.selectedHealthCohort {
                        TokenUsageExperimentProgressView(cohort: cohort)
                    }
                }

                if snapshot.masterSwitchOff {
                    HStack(spacing: 6) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(.orange)
                        Text("Master switch `token_experiments` is off: every experiment currently resolves to off.")
                            .font(.caption)
                            .foregroundStyle(.orange)
                    }
                }

                HStack(spacing: 16) {
                    familyCountPill(
                        title: snapshot.treatmentColumnTitle,
                        count: snapshot.treatmentFamilies,
                        enrolled: snapshot.treatmentEnrolledFamilies,
                        qualifying: snapshot.treatmentQualifyingFamilies,
                        reachedStage: snapshot.reachedStage,
                        primaryStage: snapshot.primaryStage
                    )
                    familyCountPill(
                        title: snapshot.controlColumnTitle,
                        count: snapshot.controlFamilies,
                        enrolled: snapshot.controlEnrolledFamilies,
                        qualifying: snapshot.controlQualifyingFamilies,
                        reachedStage: snapshot.reachedStage,
                        primaryStage: snapshot.primaryStage
                    )
                    Spacer()
                }

                if let excluded = snapshot.excluded {
                    HStack(spacing: 10) {
                        Text(snapshot.selectedDriverFilter == nil ? "Excluded:" : "Excluded (all drivers):")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                        excludedChip("stopped", count: excluded.stopped)
                        excludedChip("not enrolled", count: excluded.notEnrolled)
                        excludedChip("not applicable", count: excluded.notApplicable)
                        excludedChip("not eligible", count: excluded.notEligible)
                        excludedChip("unsplit", count: excluded.unsplit)
                        excludedChip("not recorded", count: excluded.notRecorded)
                        excludedChip("mixed", count: excluded.mixed)
                    }
                } else if let reason = snapshot.excludedNotApplicableReason {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text("Excluded:")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                        Text("Not applicable — \(reason)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    private func stateBadge(_ text: String, tone: ExperimentStateTone) -> some View {
        let color: Color
        switch tone {
        case .active: color = .green
        case .warning: color = .orange
        case .inactive: color = .secondary
        }
        return Text(text)
            .font(.caption.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(color.opacity(0.14), in: Capsule())
    }

    private func familyCountPill(
        title: String,
        count: UInt64?,
        enrolled: UInt64? = nil,
        qualifying: UInt64? = nil,
        reachedStage: Bool = false,
        primaryStage: String? = nil
    ) -> some View {
        let countText: String
        if let count {
            if reachedStage, let enrolled {
                countText = "\(TokenUsageFormatter.grouped(Int64(count))) of \(TokenUsageFormatter.grouped(Int64(enrolled))) enrolled \(enrolled == 1 ? "family" : "families")"
            } else if !reachedStage, let qualifying {
                let stageSuffix = primaryStage.map { "reached \($0)" } ?? "qualifying"
                countText = "\(TokenUsageFormatter.grouped(Int64(count))) \(count == 1 ? "family" : "families") (\(TokenUsageFormatter.grouped(Int64(qualifying))) \(stageSuffix))"
            } else {
                countText = "\(TokenUsageFormatter.grouped(Int64(count))) \(count == 1 ? "family" : "families")"
            }
        } else {
            countText = "families unknown"
        }
        return HStack(spacing: 5) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text(countText)
                .font(.callout.monospacedDigit().weight(.medium))
        }
    }

    private func excludedChip(_ label: String, count: UInt64) -> some View {
        Text("\(TokenUsageFormatter.grouped(Int64(count))) \(label)")
            .font(.caption.monospacedDigit())
            .foregroundStyle(count > 0 ? .primary : .secondary)
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .background(Color.secondary.opacity(count > 0 ? 0.14 : 0.08), in: Capsule())
    }

    // MARK: - Usage section

    private func usageCard(_ snapshot: ExperimentComparisonSnapshot) -> some View {
        ExperimentSectionCard {
            VStack(alignment: .leading, spacing: 8) {
                HStack(alignment: .firstTextBaseline) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Usage")
                            .font(.headline)
                        Text(snapshot.usageSubtitle)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                }

                ForEach(Array(snapshot.usageWarnings.enumerated()), id: \.offset) { _, warning in
                    HStack(alignment: .top, spacing: 6) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .font(.caption)
                            .foregroundStyle(.orange)
                        Text(warning)
                            .help(FriendlyDate.absolute(epochSeconds: snapshot.captureStartEpochS) ?? "")
                            .font(.caption)
                            .foregroundStyle(.orange)
                    }
                }

                comparisonTable(
                    rows: snapshot.usageRows,
                    treatmentTitle: snapshot.treatmentColumnTitle,
                    controlTitle: snapshot.controlColumnTitle,
                    showDelta: false,
                    experimentKey: snapshot.target.experimentKey
                )
            }
        }
    }

    // MARK: - Outcome section

    private func outcomeCard(_ snapshot: ExperimentComparisonSnapshot) -> some View {
        ExperimentSectionCard {
            VStack(alignment: .leading, spacing: 10) {
                HStack(alignment: .center) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(snapshot.readout == nil ? "PR Family Outcomes" : "Additional family statistics · descriptive deltas")
                            .font(.headline)
                        Text((snapshot.readout == nil ? "" : (snapshot.reachedStage ? "Population: families that reached the affected stage. " : "Population: whole families · every enrolled family. ")) + snapshot.outcomeSubtitle)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    if snapshot.supportsDriverSplit {
                        Toggle("Split by first driver", isOn: $splitByDriver)
                            .toggleStyle(.checkbox)
                    }
                }

                if let reason = snapshot.notComparableReason, !snapshot.comparable {
                    HStack(alignment: .top, spacing: 8) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(.orange)
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Too few families to compare")
                                .font(.callout.weight(.semibold))
                            Text(reason)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                    }
                    .padding(10)
                    .background(Color.orange.opacity(0.11), in: RoundedRectangle(cornerRadius: 6))
                    .overlay(RoundedRectangle(cornerRadius: 6).stroke(Color.orange.opacity(0.3)))
                }

                if let asOf = snapshot.pricingTableAsOf {
                    let friendlyAsOf = FriendlyDate.dateOnly(calendarDate: asOf) ?? asOf
                    Text("Estimated cost is API-equivalent list price from the engine pricing table (as of \(friendlyAsOf)), not billing.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }

                if let reason = snapshot.estimatedUsdNotComparableReason {
                    HStack(alignment: .top, spacing: 8) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(.orange)
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Cost delta not comparable")
                                .font(.callout.weight(.semibold))
                            Text(reason)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                    }
                    .padding(10)
                    .background(Color.orange.opacity(0.11), in: RoundedRectangle(cornerRadius: 6))
                    .overlay(RoundedRectangle(cornerRadius: 6).stroke(Color.orange.opacity(0.3)))
                }

                if !snapshot.affectedStageRunRows.isEmpty {
                    affectedStageRunSection(
                        title: snapshot.affectedStageRunTitle,
                        rows: snapshot.affectedStageRunRows,
                        subtitle: snapshot.affectedStageRunSubtitle,
                        costNotComparableReason: snapshot.affectedStageRunCostNotComparableReason,
                        treatmentTitle: snapshot.treatmentColumnTitle,
                        controlTitle: snapshot.controlColumnTitle,
                        showDelta: snapshot.showDeltaColumn,
                        headingFont: .subheadline.weight(.semibold)
                    )
                }

                comparisonTable(
                    rows: snapshot.outcomeRows,
                    treatmentTitle: snapshot.treatmentColumnTitle,
                    controlTitle: snapshot.controlColumnTitle,
                    showDelta: snapshot.showDeltaColumn,
                    experimentKey: nil
                )

                if snapshot.target.experimentKey != nil && snapshot.selectedDriverFilter == nil {
                    ExperimentDriverDeltaSummary(snapshot: snapshot)
                }

                if !snapshot.quotaShareRows.isEmpty {
                    Divider()
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Estimated weekly quota share")
                            .font(.subheadline.weight(.semibold))
                        if let subtitle = snapshot.quotaShareSubtitle {
                            Text(subtitle)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        comparisonTable(
                            rows: snapshot.quotaShareRows,
                            treatmentTitle: snapshot.treatmentColumnTitle,
                            controlTitle: snapshot.controlColumnTitle,
                            showDelta: snapshot.quotaShareRows.contains { $0.delta != nil },
                            experimentKey: nil
                        )
                    }
                }

                if splitByDriver && snapshot.supportsDriverSplit {
                    Divider()
                    driverSplitSection(snapshot)
                }
            }
        }
    }

    private func affectedStageRunSection(
        title: String,
        rows: [ExperimentComparisonRow],
        subtitle: String?,
        costNotComparableReason: String?,
        treatmentTitle: String,
        controlTitle: String,
        showDelta: Bool,
        headingFont: Font
    ) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title)
                .font(headingFont)
            if let subtitle {
                Text(subtitle)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if let reason = costNotComparableReason {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("\(title.replacingOccurrences(of: " per-run figures", with: "")) cost delta not comparable")
                            .font(.callout.weight(.semibold))
                        Text(reason)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                }
                .padding(10)
                .background(Color.orange.opacity(0.11), in: RoundedRectangle(cornerRadius: 6))
                .overlay(RoundedRectangle(cornerRadius: 6).stroke(Color.orange.opacity(0.3)))
            }
            comparisonTable(
                rows: rows,
                treatmentTitle: treatmentTitle,
                controlTitle: controlTitle,
                showDelta: showDelta,
                experimentKey: nil
            )
        }
    }

    @ViewBuilder
    private func driverSplitSection(_ snapshot: ExperimentComparisonSnapshot) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("Outcomes by first launched driver")
                .font(.subheadline.weight(.semibold))
            if snapshot.driverBreakdowns.isEmpty {
                Text("No PR families with outcome data in this range.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(snapshot.driverBreakdowns) { breakdown in
                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 10) {
                            Text(breakdown.label)
                                .font(.callout.weight(.semibold))
                            Text("\(snapshot.treatmentColumnTitle): \(breakdown.treatmentFamilies) · \(snapshot.controlColumnTitle): \(breakdown.controlFamilies)")
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                            if let reason = breakdown.notComparableReason, !breakdown.showDeltaColumn {
                                Text("· \(reason)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                            if let reason = breakdown.estimatedUsdNotComparableReason {
                                Text("· cost: \(reason)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        if !breakdown.affectedStageRunRows.isEmpty {
                            affectedStageRunSection(
                                title: breakdown.affectedStageRunTitle,
                                rows: breakdown.affectedStageRunRows,
                                subtitle: breakdown.affectedStageRunSubtitle,
                                costNotComparableReason: breakdown.affectedStageRunCostNotComparableReason,
                                treatmentTitle: snapshot.treatmentColumnTitle,
                                controlTitle: snapshot.controlColumnTitle,
                                showDelta: breakdown.showDeltaColumn,
                                headingFont: .caption.weight(.semibold)
                            )
                        }
                        comparisonTable(
                            rows: breakdown.rows,
                            treatmentTitle: snapshot.treatmentColumnTitle,
                            controlTitle: snapshot.controlColumnTitle,
                            showDelta: breakdown.showDeltaColumn,
                            experimentKey: nil
                        )
                    }
                    .padding(10)
                    .background(Color(nsColor: .windowBackgroundColor).opacity(0.6), in: RoundedRectangle(cornerRadius: 6))
                    .overlay(RoundedRectangle(cornerRadius: 6).stroke(Color.secondary.opacity(0.15)))
                }
            }
        }
    }

    // MARK: - Two/three-column table

    private func comparisonTable(
        rows: [ExperimentComparisonRow],
        treatmentTitle: String,
        controlTitle: String,
        showDelta: Bool,
        experimentKey: String?
    ) -> some View {
        VStack(spacing: 0) {
            HStack(spacing: 12) {
                Text("Metric")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                Text(treatmentTitle)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .frame(width: 220, alignment: .trailing)
                Text(controlTitle)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .frame(width: 220, alignment: .trailing)
                if showDelta {
                    Text("Delta (T − C)")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .frame(width: 120, alignment: .trailing)
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(Color.secondary.opacity(0.08))

            Divider()

            ForEach(Array(rows.enumerated()), id: \.element.id) { index, row in
                HStack(spacing: 12) {
                    VStack(alignment: .leading, spacing: 1) {
                        Text(row.metric)
                            .font(.callout)
                        if let detail = row.detail {
                            Text(detail)
                                .help(FriendlyDate.absolute(epochSeconds: row.detailEpochS) ?? "")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)

                    metricCell(
                        figure: row.treatment,
                        drillDownExperiment: experimentKey,
                        drillDownArm: row.treatmentDrillDownArm
                    )
                    .frame(width: 220, alignment: .trailing)

                    metricCell(
                        figure: row.control,
                        drillDownExperiment: experimentKey,
                        drillDownArm: row.controlDrillDownArm
                    )
                    .frame(width: 220, alignment: .trailing)

                    if showDelta {
                        let deltaFigure = row.delta ?? .unknown("unknown")
                        let tone: OutcomeDeltaTone = snapshot?.readout == nil ? row.displayedDeltaTone : .neutral
                        figureLabel(deltaFigure, tone: tone)
                            .frame(width: 120, alignment: .trailing)
                            .accessibilityLabel(deltaAccessibilityLabel(figure: deltaFigure, tone: tone))
                    }
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 7)
                .background(index.isMultiple(of: 2) ? Color.clear : Color.secondary.opacity(0.04))

                if index < rows.count - 1 {
                    Divider()
                }
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: 6))
        .overlay(RoundedRectangle(cornerRadius: 6).stroke(Color.secondary.opacity(0.2)))
    }

    @ViewBuilder
    private func metricCell(
        figure: TokenUsageFormatter.Figure,
        drillDownExperiment: String?,
        drillDownArm: String?
    ) -> some View {
        if let experiment = drillDownExperiment, let arm = drillDownArm {
            Button {
                onDrillDown(experiment, arm)
            } label: {
                HStack(spacing: 4) {
                    figureLabel(figure, accentWhenKnown: true)
                    Image(systemName: "arrow.up.right.square")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help("Open Breakdown filtered to \(arm) for \(experiment)")
        } else {
            figureLabel(figure)
        }
    }

    private func figureLabel(
        _ figure: TokenUsageFormatter.Figure,
        accentWhenKnown: Bool = false,
        tone: OutcomeDeltaTone = .neutral
    ) -> some View {
        HStack(spacing: 4) {
            Text(figure.text)
                .font(.callout.monospacedDigit())
                .foregroundStyle(figureColor(figure, accentWhenKnown: accentWhenKnown, tone: tone))
            if let annotation = figure.annotation, !annotation.isEmpty {
                Text(annotation)
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
        }
        .help(figure.annotation ?? "")
    }

    /// Semantic success / failure colours (`systemGreen` / `systemRed`) so
    /// better/worse deltas read in both light and dark mode.
    private func figureColor(
        _ figure: TokenUsageFormatter.Figure,
        accentWhenKnown: Bool,
        tone: OutcomeDeltaTone
    ) -> Color {
        if figure.isUnknown {
            return .secondary
        }
        switch tone {
        case .better:
            return Color(nsColor: .systemGreen)
        case .worse:
            return Color(nsColor: .systemRed)
        case .neutral:
            return accentWhenKnown ? Color.accentColor : Color.primary
        }
    }

    private func deltaAccessibilityLabel(
        figure: TokenUsageFormatter.Figure,
        tone: OutcomeDeltaTone
    ) -> String {
        if let word = tone.accessibilityWord {
            return "\(figure.display), \(word)"
        }
        return figure.display
    }

    // MARK: - Notes

    private func notesBlock(_ snapshot: ExperimentComparisonSnapshot) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(snapshot.notes.enumerated()), id: \.offset) { _, note in
                let prose = FriendlyDateProse(note)
                Text(prose.text)
                    .help(prose.help)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 2)
    }
}

struct ExperimentSectionCard<Content: View>: View {
    @ViewBuilder var content: () -> Content

    var body: some View {
        content()
            .padding(12)
            .frame(maxWidth: .infinity, alignment: .topLeading)
            .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 8))
            .overlay(RoundedRectangle(cornerRadius: 8).stroke(Color.secondary.opacity(0.2)))
    }
}
