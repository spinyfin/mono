import BossClientProtocol
import SwiftUI

/// Compact read-only sheet showing `GetWorkItem` details, a Safari PR link,
/// and a one-tap "Ask Coordinator" shortcut.
struct WorkItemDetailSheet: View {
    let card: Boss_Client_V1_NavigatorCard
    let board: WorkBoardViewModel
    let onAskCoordinator: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var workItem: Boss_Client_V1_WorkItem?
    @State private var isLoading = true
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            List {
                headerSection
                statusSection
                if !displayActivities.isEmpty {
                    activitiesSection
                }
                briefSection
                actionsSection
            }
#if os(iOS)
            .listStyle(.insetGrouped)
#endif
            .navigationTitle(navigationTitle)
#if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
#endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        .task(id: card.rootID) {
            await load()
        }
    }

    private var displayCard: Boss_Client_V1_NavigatorCard {
        if let workItem, workItem.hasCard {
            return workItem.card
        }
        return card
    }

    private var displayTitle: String {
        if let workItem, !workItem.title.isEmpty { return workItem.title }
        return card.title.isEmpty ? "Untitled" : card.title
    }

    private var displayShortID: UInt64? {
        if let workItem, workItem.hasShortID { return workItem.shortID }
        return displayCard.hasShortID ? displayCard.shortID : nil
    }

    private var displayActivities: [Boss_Client_V1_NavigatorActivity] {
        displayCard.activities
    }

    private var navigationTitle: String {
        WorkPresentation.shortIDLabel(displayShortID) ?? "Work item"
    }

    private var headerSection: some View {
        Section {
            VStack(alignment: .leading, spacing: 6) {
                if let shortID = WorkPresentation.shortIDLabel(displayShortID) {
                    Text(shortID)
                        .font(.caption.monospacedDigit().weight(.semibold))
                        .foregroundStyle(.secondary)
                }
                Text(displayTitle)
                    .font(.title3.weight(.semibold))
                    .textSelection(.enabled)
                if !displayCard.reasonLabel.isEmpty {
                    Text(displayCard.reasonLabel)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
            }
            .padding(.vertical, 4)
        }
    }

    private var statusSection: some View {
        Section("Status") {
            if let section = WorkPresentation.sectionLabel(displayCard.section) {
                labeledRow("Section", section)
            }
            if let status = workItem?.status, !status.isEmpty {
                labeledRow("Item status", status)
            }
            if let ciBadge = WorkPresentation.ciBadge(displayCard.ciStatus) {
                HStack {
                    Text("CI")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    Spacer()
                    StatusBadgeView(badge: ciBadge, forceLabel: true)
                }
            }
            if let mergeBadge = WorkPresentation.mergeBadge(
                displayCard.mergeReadiness,
                tone: displayCard.mergeReadinessTone
            ) {
                HStack {
                    Text("Merge readiness")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    Spacer()
                    StatusBadgeView(badge: mergeBadge, forceLabel: true)
                }
            }
            if let prURL = WorkPresentation.safeWebURL(displayCard.prURL) {
                Link(destination: prURL) {
                    HStack {
                        Label(WorkPresentation.prLinkLabel(displayCard.prURL), systemImage: "safari")
                        Spacer()
                        Image(systemName: "arrow.up.right")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    private var activitiesSection: some View {
        Section("Activity") {
            ForEach(displayActivities, id: \.executionID) { activity in
                HStack(alignment: .firstTextBaseline) {
                    Text(activity.label.isEmpty ? "Active" : activity.label)
                        .font(.subheadline)
                    Spacer()
                    ElapsedTimelineView(startedAtMs: activity.startedAtMs) { elapsed in
                        if let elapsed {
                            Text(elapsed)
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                        }
                    }
                }
            }
        }
    }

    private var briefSection: some View {
        Section("Brief") {
            if isLoading && workItem == nil {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Loading brief…")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                .padding(.vertical, 4)
            } else if let errorMessage, workItem == nil {
                VStack(alignment: .leading, spacing: 8) {
                    Text(errorMessage)
                        .font(.subheadline)
                        .foregroundStyle(.red)
                    Button("Retry") {
                        Task { await load() }
                    }
                }
                .padding(.vertical, 4)
            } else if let markdown = workItem?.descriptionMarkdown,
                !markdown.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            {
                ChatMarkdownText(text: markdown)
                    .padding(.vertical, 4)
            } else {
                Text("No brief provided.")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private var actionsSection: some View {
        Section {
            Button {
                let prompt = WorkPresentation.askCoordinatorPrompt(
                    title: displayTitle,
                    shortID: displayShortID,
                    workItemID: workItem?.workItemID ?? card.rootID,
                    prURL: displayCard.prURL
                )
                onAskCoordinator(prompt)
            } label: {
                Label("Ask Coordinator", systemImage: "bubble.left.and.text.bubble.right.fill")
                    .font(.body.weight(.medium))
                    .frame(maxWidth: .infinity, alignment: .center)
            }
        }
    }

    private func labeledRow(_ label: String, _ value: String) -> some View {
        HStack {
            Text(label)
                .font(.subheadline)
                .foregroundStyle(.secondary)
            Spacer()
            Text(value)
                .font(.subheadline)
                .textSelection(.enabled)
        }
    }

    private func load() async {
        isLoading = true
        errorMessage = nil
        do {
            workItem = try await board.loadWorkItem(workItemID: card.rootID)
        } catch {
            errorMessage = WorkPresentation.describe(error)
        }
        isLoading = false
    }
}
