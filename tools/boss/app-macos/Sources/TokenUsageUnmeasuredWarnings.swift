import SwiftUI

struct UnmeasuredCoordinatorGroup: Identifiable, Equatable {
    let id: String
    let rows: [CostUnmeasuredCoordinatorRow]

    var summary: String {
        let noun = id == TokenUsageTree.bgCoordinatorKind ? "background-coordinator" : "coordinator"
        let reasons = Set(rows.map { row in
            guard let reason = row.reason, !reason.isEmpty else { return "capture unavailable" }
            if reason.hasPrefix("Coordinator transcript not found")
                || reason.hasPrefix("Coordinator transcript directory not found") {
                return "transcript not found"
            }
            return Self.stripUsageUnknownSuffix(reason)
        })
        let reason = reasons.count == 1 ? (reasons.first ?? "capture unavailable") : "multiple capture issues"
        return "\(rows.count) \(noun) \(rows.count == 1 ? "session" : "sessions") unmeasured: \(reason). Usage unknown, not ranked."
    }

    static func groups(_ report: TopCostReport) -> [Self] {
        let groups = Dictionary(grouping: report.unmeasuredCoordinator) { row in
            row.executionId.hasPrefix(TokenUsageTree.bgCoordinatorSessionPrefix)
                ? TokenUsageTree.bgCoordinatorKind : TokenUsageTree.coordinatorKind
        }
        return groups.keys.sorted().map { Self(id: $0, rows: groups[$0] ?? []) }
    }

    static func detail(_ row: CostUnmeasuredCoordinatorRow) -> String {
        var sentence = "\(row.label) (\(row.status)): usage unknown, not ranked"
        if let reason = row.reason, !reason.isEmpty {
            sentence += " — \(stripUsageUnknownSuffix(reason))"
        }
        return sentence
    }

    /// Journal-capture reasons used to end in "; usage unknown", which then
    /// collided with the disclosure's own "Usage unknown, not ranked." clause.
    static func stripUsageUnknownSuffix(_ reason: String) -> String {
        let suffix = "; usage unknown"
        guard reason.lowercased().hasSuffix(suffix) else { return reason }
        return String(reason.dropLast(suffix.count)).trimmingCharacters(in: .whitespaces)
    }
}

/// Keep diagnostic volume independent of the ranking's available height.
struct TokenUsageUnmeasuredWarning: View {
    let group: UnmeasuredCoordinatorGroup
    var initiallyExpanded = false
    @State private var expanded = false

    var body: some View {
        DisclosureGroup(isExpanded: $expanded) {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 6) {
                    ForEach(group.rows, id: \.executionId) { row in
                        Text(UnmeasuredCoordinatorGroup.detail(row))
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
            }
            .frame(height: min(CGFloat(group.rows.count) * 44, 160))
            .accessibilityIdentifier("token-usage-unmeasured-details-\(group.id)")
        } label: {
            Label(group.summary, systemImage: "exclamationmark.triangle")
                .lineLimit(2)
        }
        .disclosureGroupStyle(.fullRow)
        .font(.caption)
        .foregroundStyle(.orange)
        .accessibilityIdentifier("token-usage-unmeasured-summary-\(group.id)")
        .onAppear { expanded = initiallyExpanded }
    }
}
