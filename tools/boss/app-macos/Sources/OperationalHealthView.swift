import SwiftUI

/// Deliberately opened operational view for live engine conditions. Settings is
/// configuration-only; retry/wait CI conditions live here and on their affected
/// work-item cards, and only owner-action conditions also reach the chrome
/// health banner.
struct OperationalHealthView: View {
    @EnvironmentObject private var chatModel: ChatViewModel

    var body: some View {
        Form {
            DriverQuotaSection()
            CurrentConditionsSection(
                conditions: chatModel.engineConditions,
                enabled: chatModel.engineConditionsEnabled
            )
        }
        .formStyle(.grouped)
        .padding()
        .frame(minWidth: 680, minHeight: 420)
        .navigationTitle("Operational Health")
        .onAppear {
            chatModel.refreshEngineHealth()
            chatModel.refreshDriverQuota()
        }
    }
}

/// Live engine conditions grouped by the engine (`bossctl conditions`).
struct CurrentConditionsSection: View {
    let conditions: [EngineCondition]
    let enabled: Bool

    var body: some View {
        Section {
            if !enabled {
                Label("Current conditions feed disabled", systemImage: "pause.circle")
                    .foregroundStyle(.secondary)
            } else if conditions.isEmpty {
                HStack(spacing: 6) {
                    Image(systemName: "info.circle")
                        .foregroundStyle(.secondary)
                    Text("No active conditions reported")
                        .foregroundStyle(.secondary)
                }
            } else {
                ForEach(conditions) { condition in
                    conditionRow(condition)
                }
            }
        } header: {
            Text("Live Conditions")
        } footer: {
            Text("Live operational state reported by the engine; entries clear automatically when the engine clears them. Retry/wait CI failures are context here and on the affected PR cards — they do not interrupt the owner. Only retries-exhausted, host-repair, or sustained multi-PR conditions reach the main health banner.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    @ViewBuilder
    private func conditionRow(_ condition: EngineCondition) -> some View {
        DisclosureGroup {
            VStack(alignment: .leading, spacing: 8) {
                if let explanation = condition.explanation, !explanation.isEmpty {
                    Text(explanation)
                        .font(.caption)
                        .foregroundStyle(.primary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Text(condition.evidence)
                    .font(.caption)
                    .foregroundStyle(.primary)
                    .fixedSize(horizontal: false, vertical: true)
                Text("Recommended: \(condition.recommendedHandling)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .padding(.top, 4)
            .frame(maxWidth: .infinity, alignment: .leading)
        } label: {
            conditionLabel(condition)
        }
        .padding(.vertical, 2)
    }

    @ViewBuilder
    private func conditionLabel(_ condition: EngineCondition) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: symbolName(for: condition))
                .foregroundStyle(tint(for: condition))
            if condition.summary.isEmpty {
                Text(condition.kindTitle)
                    .font(.body.weight(.medium))
                Text(condition.scopeBadge)
                    .font(.caption.monospaced())
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2)
                    .background(Color.secondary.opacity(0.15), in: Capsule())
                Spacer(minLength: 8)
                Text(Self.timingPhrase(for: condition))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                VStack(alignment: .leading, spacing: 2) {
                    Text(condition.summary)
                        .font(.body.weight(.medium))
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .help(condition.summary)
                    HStack(spacing: 4) {
                        Text(Self.sincePhrase(for: condition))
                        if !condition.handlingSummary.isEmpty {
                            Text("·")
                            Text(condition.handlingSummary)
                        }
                    }
                    .font(.caption)
                    .foregroundStyle(condition.ownerActionRequired ? Color.red : Color.secondary)
                    .lineLimit(1)
                    .truncationMode(.tail)
                }
            }
        }
    }

    private func symbolName(for condition: EngineCondition) -> String {
        if condition.kind == "ci_infrastructure_failure", !condition.ownerActionRequired {
            return "arrow.triangle.2.circlepath"
        }
        return condition.isErrorSeverity ? "exclamationmark.octagon.fill" : "exclamationmark.triangle.fill"
    }

    private func tint(for condition: EngineCondition) -> Color {
        if condition.kind == "ci_infrastructure_failure", !condition.ownerActionRequired {
            return .orange
        }
        return condition.isErrorSeverity ? .red : .orange
    }

    static func timingPhrase(for condition: EngineCondition, now: Date = Date()) -> String {
        let formatter = RelativeDateTimeFormatter()
        formatter.unitsStyle = .abbreviated
        let sinceDate = Date(timeIntervalSince1970: TimeInterval(condition.sinceEpochS))
        let since = formatter.localizedString(for: sinceDate, relativeTo: now)
        if condition.lastSeenEpochS > condition.sinceEpochS {
            let seenDate = Date(timeIntervalSince1970: TimeInterval(condition.lastSeenEpochS))
            let seen = formatter.localizedString(for: seenDate, relativeTo: now)
            return "since \(since), last seen \(seen)"
        }
        return "since \(since)"
    }

    static func sincePhrase(for condition: EngineCondition, now: Date = Date()) -> String {
        let formatter = RelativeDateTimeFormatter()
        formatter.unitsStyle = .abbreviated
        let sinceDate = Date(timeIntervalSince1970: TimeInterval(condition.sinceEpochS))
        return "since \(formatter.localizedString(for: sinceDate, relativeTo: now))"
    }
}
