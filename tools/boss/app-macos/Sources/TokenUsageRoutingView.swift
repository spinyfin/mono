import SwiftUI

/// The Token Usage window's Routing tab: stored decisions with filters, a
/// shadow-vs-legacy disagreement count, and an expandable plain-language
/// explanation per row.
struct TokenUsageRoutingView: View {
    let decisions: [RouteDecision]
    let loading: Bool
    let error: String?
    let connected: Bool
    @Binding var driver: String?
    @Binding var workClass: String?
    @Binding var basis: String?
    @Binding var mode: String?
    var expandedIDs: Set<Int64> = []

    @State private var expanded: Set<Int64>

    init(
        decisions: [RouteDecision],
        loading: Bool,
        error: String?,
        connected: Bool,
        driver: Binding<String?>,
        workClass: Binding<String?>,
        basis: Binding<String?>,
        mode: Binding<String?>,
        expandedIDs: Set<Int64> = []
    ) {
        self.decisions = decisions
        self.loading = loading
        self.error = error
        self.connected = connected
        self._driver = driver
        self._workClass = workClass
        self._basis = basis
        self._mode = mode
        self.expandedIDs = expandedIDs
        _expanded = State(initialValue: expandedIDs)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            filters
            Divider()
            if let error {
                Label { EngineText(error) } icon: { Image(systemName: "exclamationmark.triangle.fill") }
                    .font(.callout)
                    .foregroundStyle(.orange)
                    .padding(12)
                    .accessibilityIdentifier("token-usage-routing-error")
            }
            if decisions.isEmpty, !loading, error == nil {
                emptyState
            } else if !decisions.isEmpty {
                content
            } else if loading {
                ProgressView()
                    .controlSize(.regular)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .accessibilityIdentifier("token-usage-routing")
        .onChange(of: expandedIDs) { _, ids in
            if !ids.isEmpty { expanded = ids }
        }
    }

    private var filters: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 12) {
                filterMenu("Driver", selection: $driver, options: RouteFormatter.drivers)
                filterMenu("Class", selection: $workClass, options: RouteFormatter.workClasses)
                filterMenu("Basis", selection: $basis, options: RouteFormatter.bases)
                filterMenu("Mode", selection: $mode, options: RouteFormatter.modes)
                Spacer(minLength: 0)
                if loading {
                    ProgressView().controlSize(.small)
                }
            }
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(RouteFormatter.disagreement(decisions).line)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("token-usage-routing-disagreement")
                if let note = RouteFormatter.disagreementTruncationNote(decisions) {
                    EngineText(note)
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .accessibilityIdentifier("token-usage-routing-truncated")
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }

    private func filterMenu(
        _ title: String,
        selection: Binding<String?>,
        options: [(id: String, title: String)]
    ) -> some View {
        Picker(title, selection: selection) {
            Text("All").tag(Optional<String>.none)
            ForEach(options, id: \.id) { option in
                Text(option.title).tag(Optional(option.id))
            }
        }
        .pickerStyle(.menu)
        .fixedSize()
        .accessibilityIdentifier("token-usage-routing-filter-\(title.lowercased())")
    }

    private var emptyState: some View {
        ContentUnavailableView(
            connected ? "No routing decisions" : "Waiting for engine connection",
            systemImage: connected ? "arrow.triangle.branch" : "wifi.slash",
            description: Text(
                connected
                    ? "Decisions appear here after the router records a choice or a wait."
                    : "Reconnect to load routing decisions."
            )
        )
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("token-usage-routing-empty")
    }

    private var content: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(decisions) { decision in
                    Divider()
                    row(decision)
                }
            }
            .padding(.bottom, 12)
        }
        .opacity(error == nil ? 1 : 0.55)
    }

    private func row(_ decision: RouteDecision) -> some View {
        let isExpanded = expanded.contains(decision.id)
        return VStack(alignment: .leading, spacing: 6) {
            FullRowDisclosureHeader(isExpanded: expansionBinding(decision.id)) {
                VStack(alignment: .leading, spacing: 2) {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        EngineText(RouteFormatter.summaryLine(decision), timestamp: decision.nextEligibleAt)
                            .font(.callout.weight(.medium))
                            .lineLimit(1)
                        Spacer(minLength: 8)
                        Text(RouteFormatter.timeLabel(decision.decidedAt))
                            .help(FriendlyDate.absolute(epochSeconds: decision.decidedAt) ?? "")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                    }
                    HStack(spacing: 8) {
                        Text(RouteFormatter.workClassLabel(decision.workClass))
                        Text(RouteFormatter.modeLabel(decision.mode))
                        if let note = RouteFormatter.disagreementNote(decision) {
                            EngineText(note)
                                .foregroundStyle(.orange)
                        }
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                }
            }
            if isExpanded {
                explanation(decision)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .accessibilityIdentifier("token-usage-routing-row-\(decision.id)")
    }

    private func expansionBinding(_ id: Int64) -> Binding<Bool> {
        Binding(
            get: { expanded.contains(id) },
            set: { open in
                if open { expanded.insert(id) } else { expanded.remove(id) }
            }
        )
    }

    private func explanation(_ decision: RouteDecision) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            EngineText(RouteFormatter.verdictParagraph(decision), timestamp: decision.nextEligibleAt)
                .font(.callout)
            if let missing = RouteFormatter.snapshotMissingNote(decision) {
                Text(missing)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            labeledGroup("Inputs") {
                ForEach(RouteFormatter.inputLines(decision)) { line in
                    HStack(alignment: .firstTextBaseline) {
                        Text(line.label)
                            .foregroundStyle(.secondary)
                            .frame(width: 150, alignment: .leading)
                        EngineText(line.value, timestamp: line.timestamp)
                            .textSelection(.enabled)
                        Spacer(minLength: 0)
                    }
                    .font(.callout)
                }
            }
            if let candidates = decision.snapshot?.decision?.candidates, !candidates.isEmpty {
                labeledGroup("Candidates") {
                    ForEach(candidates) { candidate in
                        EngineText(RouteFormatter.candidateLine(candidate), timestamp: candidate.nextEligibleAt)
                            .font(.callout)
                    }
                }
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
        .accessibilityIdentifier("token-usage-routing-detail-\(decision.id)")
    }

    private func labeledGroup<Content: View>(_ title: String, @ViewBuilder content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            content()
        }
    }
}
