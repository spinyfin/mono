import SwiftUI

/// Deliberately opened CI / host health surface for the engine's live
/// operational conditions.
///
/// This is a context surface, not a notification surface. Conditions that the
/// engine marks `owner_action_required` also appear in the main-window health
/// banner; everything else — including infrastructure-classified CI failures
/// that are retrying on their own — is visible only here and on the affected
/// work items' cards. Settings never renders live conditions.
struct CIHealthView: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    @AppStorage("boss.ciHealth.visible", store: BossDefaults.store) private var isOpen = false

    struct ConditionGroup: Identifiable {
        let id: String
        let title: String
        let conditions: [EngineCondition]
    }

    private var groups: [ConditionGroup] { Self.groups(for: chatModel.engineConditions) }

    static func groups(for conditions: [EngineCondition]) -> [ConditionGroup] {
        let ciInfra = conditions.filter { $0.kind == "ci_infrastructure_failure" }
        let others = conditions.filter { $0.kind != "ci_infrastructure_failure" }
        var result: [ConditionGroup] = []
        let byScope = Dictionary(grouping: ciInfra, by: \.scopeBadge)
        for scope in byScope.keys.sorted() {
            result.append(ConditionGroup(
                id: scope,
                title: scope,
                conditions: byScope[scope] ?? []
            ))
        }
        if !others.isEmpty {
            result.append(ConditionGroup(id: "other", title: "Other conditions", conditions: others))
        }
        return result
    }

    var body: some View {
        Form {
            Section("Current conditions") {
                if !chatModel.engineConditionsEnabled {
                    Label("Conditions feed disabled", systemImage: "pause.circle")
                } else if chatModel.engineConditions.isEmpty {
                    Label("No active CI or host conditions", systemImage: "checkmark.circle")
                }
                ForEach(groups) { group in
                    VStack(alignment: .leading, spacing: 8) {
                        Text(group.title).font(.headline)
                        ForEach(group.conditions) { condition in
                            OperationalConditionRow(condition: condition)
                        }
                    }
                }
            }
            if !chatModel.engineHealthIssues.isEmpty {
                Section("Health issues") {
                    ForEach(Array(chatModel.engineHealthIssues.enumerated()), id: \.offset) { _, issue in
                        VStack(alignment: .leading, spacing: 4) {
                            Text(issue.title).font(.headline)
                            EngineText(issue.body).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
            }
            DriverQuotaSection()
        }
        .formStyle(.grouped)
        .frame(minWidth: 560, minHeight: 360)
        .onAppear {
            isOpen = true
            chatModel.refreshEngineHealth()
            chatModel.refreshDriverQuota()
        }
        .onDisappear { isOpen = false }
    }
}

/// One engine condition rendered as a compact one-line summary with its
/// evidence, background-coordinator explanation, and recommended handling
/// behind a disclosure. The engine owns both the wording and the lifetime of
/// the condition; this view only renders the latest health snapshot.
struct OperationalConditionRow: View {
    let condition: EngineCondition
    @State private var showingDetails = false

    init(condition: EngineCondition, detailsExpanded: Bool = false) {
        self.condition = condition
        _showingDetails = State(initialValue: detailsExpanded)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Image(systemName: condition.isErrorSeverity
                      ? "exclamationmark.octagon.fill"
                      : "exclamationmark.triangle.fill")
                    .foregroundStyle(condition.isErrorSeverity ? .red : .orange)
                VStack(alignment: .leading, spacing: 2) {
                    Text(condition.noticeTitle())
                        .font(.body.weight(.medium))
                        .fixedSize(horizontal: false, vertical: true)
                    if !condition.handlingSummary.isEmpty {
                        EngineText(condition.handlingSummary)
                            .font(.caption)
                            .foregroundStyle(condition.ownerActionRequired ? .primary : .secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                Spacer(minLength: 0)
            }
            DisclosureGroup("Details", isExpanded: $showingDetails) {
                VStack(alignment: .leading, spacing: 6) {
                    EngineText(condition.evidence)
                    if let coordinator = condition.coordinatorExplanation, !coordinator.isEmpty {
                        EngineText("Background coordinator: \(coordinator)")
                    }
                    EngineText("Recommended: \(condition.recommendedHandling)")
                }
                .font(.caption)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.top, 4)
            }
            .font(.caption)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.secondary.opacity(0.08))
        )
        .accessibilityElement(children: .contain)
    }
}
