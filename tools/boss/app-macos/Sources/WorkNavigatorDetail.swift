import SwiftUI

/// Bodies register against stable slots. Their identity follows root + slot,
/// never section, reason or execution; richer integrations can own local drafts.
struct NavigatorDetailContext {
    let model: ChatViewModel
    let root: WorkTask
    let ask: WorkTask?
    let isReadOnly: Bool

    /// Inline guide comments are read-only only for durable conditions. A
    /// connection blip must not close an in-progress composer; offline comments
    /// ride the engine's outbound retry ledger, as in the standalone reader.
    @MainActor var isCommentsReadOnly: Bool {
        root.deletedAt != nil || root.status == "archived" || model.task(withID: root.id) == nil
    }
}

struct NavigatorDetailRegistry {
    typealias Body = @MainActor (NavigatorDetailContext) -> AnyView
    var bodies: [NavigatorDetailSlot: Body] = [:]

    mutating func register(_ slot: NavigatorDetailSlot, body: @escaping Body) {
        bodies[slot] = body
    }
}

struct WorkNavigatorDetail: View {
    @ObservedObject var model: ChatViewModel
    var registry = NavigatorDetailRegistry()

    var body: some View {
        if let root = model.navigatorSelectedTask {
            VStack(alignment: .leading, spacing: 8) {
                header(for: root)
                if let notice = model.navigatorSelectionNotice {
                    HStack(spacing: 8) {
                        Text(notice).font(.caption).foregroundStyle(.secondary)
                        if model.task(withID: root.id) != nil, root.deletedAt == nil, root.status != "archived" {
                            Button("Reveal") { model.revealNavigatorSelection() }
                                .controlSize(.small)
                        }
                    }
                }
                // Count what the Attention slot can actually render, not raw engine actions.
                let actionCount = WorkNavigatorAttention.entries(model: model, root: root).count
                let visibleTabs = Self.visibleTabs(model: model)
                NavigatorDetailTabBar(
                    tabs: visibleTabs,
                    selection: $model.navigator.tab,
                    actionCount: actionCount
                )
                // Keep every registered body mounted while switching tabs.
                ZStack(alignment: .topLeading) {
                    ForEach(visibleTabs) { slot in
                        slotBody(slot, root: root)
                            .opacity(model.navigator.tab == slot ? 1 : 0)
                            .allowsHitTesting(model.navigator.tab == slot)
                            .disabled(model.navigator.tab != slot)
                            .accessibilityHidden(model.navigator.tab != slot)
                    }
                }
                .id(root.id)
            }
            .padding(12)
        } else {
            ContentUnavailableView("Select a task", systemImage: "sidebar.left",
                                   description: Text("See its brief, activity and review here."))
        }
    }

    @ViewBuilder
    private func header(for root: WorkTask) -> some View {
        let project = model.projectName(for: root.projectID).flatMap { $0.isEmpty ? nil : $0 }
        let prURL = root.prURL.flatMap(URL.init(string:))
        let mergeText = root.navigator?.root?.mergeEvidence.map { evidence in
            evidence.mergedAt.map { "Merged: \($0)" } ?? "Merge observed: \(evidence.observedAt)"
        }
        let healthText: String? = root.navigator?.root.flatMap { projection in
            let facts = NavigatorRowPresentation(
                row: NavigatorRow(task: root, projection: projection, matchingAskID: nil),
                project: nil,
                width: 520
            ).healthFacts
            return facts.isEmpty ? nil : facts.joined(separator: " · ")
        }
        let hasMetadata = project != nil || prURL != nil || mergeText != nil || healthText != nil

        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(root.name)
                    .font(.title3.weight(.semibold))
                    .lineLimit(2)
                    .textSelection(.enabled)
                if let status = root.navigator?.root?.reasonLabel {
                    Text(status)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 2)
                        .background(Capsule().fill(Color.secondary.opacity(0.15)))
                        .fixedSize()
                        .accessibilityIdentifier("navigator-status-pill")
                }
                if let shortID = root.shortID {
                    Text("T" + String(shortID))
                        .font(.system(.caption, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .fixedSize()
                        .accessibilityIdentifier("navigator-task-id")
                }
            }
            if hasMetadata {
                headerMetadataRow(
                    project: project,
                    prURL: prURL,
                    mergeText: mergeText,
                    healthText: healthText
                )
            }
        }
    }

    @ViewBuilder
    private func headerMetadataRow(
        project: String?,
        prURL: URL?,
        mergeText: String?,
        healthText: String?
    ) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            if let project {
                Text(project)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.tail)
            }
            if let prURL {
                if project != nil { metadataSeparator }
                Link("Open pull request", destination: prURL)
                    .fixedSize()
            }
            if let mergeText {
                if project != nil || prURL != nil { metadataSeparator }
                Text(mergeText)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            if let healthText {
                if project != nil || prURL != nil || mergeText != nil { metadataSeparator }
                Text(healthText)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.tail)
            }
        }
        .font(.caption)
        .accessibilityIdentifier("navigator-header-metadata")
    }

    private var metadataSeparator: some View {
        Text("·")
            .foregroundStyle(.tertiary)
            .accessibilityHidden(true)
    }

    /// Slots follow the registered tab set for the selected root. Attention
    /// stays listed after its last entry resolves so the empty state remains
    /// reachable and every registered body stays mounted.
    static func visibleTabs(
        model: ChatViewModel
    ) -> [NavigatorDetailSlot] {
        // Presence is the registered tab set on the selection, not the
        // current entry list, so an empty Attention slot stays mounted.
        NavigatorDetailSlot.allCases.filter { model.navigator.tabs.contains($0) }
    }

    @ViewBuilder
    private func slotBody(_ slot: NavigatorDetailSlot, root: WorkTask) -> some View {
        let readOnly = !model.isConnected || root.deletedAt != nil || root.status == "archived"
            || model.task(withID: root.id) == nil
        let ask = model.navigator.askID.flatMap { model.task(withID: $0) }
        let context = NavigatorDetailContext(model: model, root: root, ask: ask, isReadOnly: readOnly)
        if let body = registry.bodies[slot] {
            body(context).disabled(readOnly && slot != .review && slot != .history)
        } else {
            NavigatorFallbackDetail(slot: slot, context: context)
        }
    }
}

private struct NavigatorFallbackDetail: View {
    let slot: NavigatorDetailSlot
    let context: NavigatorDetailContext
    @Environment(\.openWindow) private var openWindow

    private var unavailable: String {
        switch slot {
        case .activity: "Inline brief editing and agent terminal are not available in Navigator yet."
        case .attention: "Inline question answers are not available in Navigator yet. Use Kanban for worker questions or open Notifications for project questions."
        case .review: "Inline review guide is not available in Navigator yet. Diff viewer is a placeholder."
        case .history: "Revision and execution history is not available in Navigator yet."
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label(unavailable, systemImage: "info.circle").font(.callout).foregroundStyle(.secondary)
            if slot == .attention {
                HStack {
                    Button("Use Kanban") { context.model.setWorkViewMode(.kanban) }
                    Button("Open Notifications") { openWindow(id: "attentions") }
                }
            }
            if let ask = context.ask, ask.id != context.root.id {
                Text("Current ask: \(ask.name)").font(.headline)
                Text(ask.description).textSelection(.enabled).lineLimit(6)
            }
            MarkdownDocumentChrome(
                title: "Original brief",
                source: context.root.description,
                commentsEnabled: false,
                collapsedByDefaultHeadings: RevisionBriefCollapsibleHeadings.collapsedByDefault(
                    in: context.root.description
                )
            )
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}

/// Compact segmented-style tab strip for the Navigator detail panel.
/// Renders a prominent colored count pill on the Attention tab when open items
/// exist, replacing the separate "Attention needed (N)" button.
private struct NavigatorDetailTabBar: View {
    let tabs: [NavigatorDetailSlot]
    @Binding var selection: NavigatorDetailSlot
    let actionCount: Int

    var body: some View {
        HStack(spacing: 2) {
            ForEach(tabs) { slot in
                let isSelected = selection == slot
                Button {
                    selection = slot
                } label: {
                    HStack(spacing: 5) {
                        Text(slot.title)
                            .font(.subheadline.weight(isSelected ? .semibold : .regular))
                            .foregroundStyle(isSelected ? .primary : .secondary)
                        if slot == .attention, actionCount > 0 {
                            Text("\(actionCount)")
                                .font(.caption2.weight(.bold).monospacedDigit())
                                .foregroundStyle(.white)
                                .padding(.horizontal, 5)
                                .padding(.vertical, 1)
                                .background(Capsule().fill(Color.orange))
                                .accessibilityHidden(true)
                        }
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 4)
                    .background(
                        RoundedRectangle(cornerRadius: 5)
                            .fill(isSelected ? Color(nsColor: .controlBackgroundColor) : Color.clear)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 5)
                            .strokeBorder(
                                isSelected ? Color(nsColor: .separatorColor).opacity(0.6) : Color.clear,
                                lineWidth: 0.5
                            )
                    )
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(slot.title(actionCount: actionCount))
                .accessibilityAddTraits(isSelected ? [.isSelected] : [])
                .accessibilityIdentifier("navigator-tab-\(slot.rawValue)")
            }
        }
        .padding(2)
        .background(
            RoundedRectangle(cornerRadius: 7)
                .fill(Color.primary.opacity(0.06))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 7)
                .strokeBorder(Color(nsColor: .separatorColor).opacity(0.35), lineWidth: 0.5)
        )
        .fixedSize(horizontal: true, vertical: false)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("navigator-detail-tabs")
    }
}
