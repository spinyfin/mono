import SwiftUI

/// Bodies register against stable slots. Their identity follows root + slot,
/// never section, reason or execution; richer integrations can own local drafts.
struct NavigatorDetailContext {
    let model: ChatViewModel
    let root: WorkTask
    let ask: WorkTask?
    let isReadOnly: Bool
    var isActive: Bool? = nil
    var drafts: NavigatorDetailDrafts? = nil

    /// Inline guide comments are read-only only for durable conditions. A
    /// connection blip must not close an in-progress composer; offline comments
    /// ride the engine's outbound retry ledger, as in the standalone reader.
    @MainActor var isCommentsReadOnly: Bool {
        root.deletedAt != nil || root.status == "archived" || model.task(withID: root.id) == nil
    }
}

struct NavigatorDetailRegistry {
    typealias Body = @MainActor (NavigatorDetailContext) -> AnyView
    var id = UUID()
    var bodies: [NavigatorDetailSlot: Body] = [:]

    mutating func register(_ slot: NavigatorDetailSlot, body: @escaping Body) {
        id = UUID()
        bodies[slot] = body
    }
}

struct WorkNavigatorDetail: View, @MainActor Equatable {
    let model: ChatViewModel
    let registry: NavigatorDetailRegistry
    @StateObject private var state: NavigatorDetailState

    init(model: ChatViewModel, registry: NavigatorDetailRegistry = NavigatorDetailRegistry()) {
        self.model = model
        self.registry = registry
        _state = StateObject(wrappedValue: NavigatorDetailState(model: model))
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model && lhs.registry.id == rhs.registry.id
    }

    var body: some View {
        let _ = NavigatorWorkCounters.shared.record(.detailBody)
        let value = state.value
        if let root = value.root {
            VStack(alignment: .leading, spacing: 8) {
                header(for: value, root: root)
                DeferredCandidateNotices(model: model, workItemIDs: value.familyIDs)
                if let notice = value.notice {
                    HStack(spacing: 8) {
                        Text(notice).font(.caption).foregroundStyle(.secondary)
                        if value.canReveal {
                            Button("Reveal") { model.revealNavigatorSelection() }
                                .controlSize(.small)
                        }
                    }
                }
                NavigatorDetailTabBar(
                    tabs: value.tabs,
                    selection: Binding(get: { value.tab }, set: { model.navigator.tab = $0 }),
                    actionCount: value.actionCount
                )
                NavigatorDetailTabs(model: model, rootID: root.id, tab: value.tab, familyIDs: value.familyIDs, registry: registry)
                    .id(root.id)
            }
            .padding(12)
            .sheet(isPresented: Binding(
                get: { model.revisionComposerTaskID == root.id },
                set: { presented in
                    if !presented, model.revisionComposerTaskID == root.id {
                        model.cancelRevisionComposer()
                    }
                }
            )) {
                WorkRevisionComposer(
                    taskName: root.name,
                    onSubmit: { model.submitRevision(parentTaskID: root.id, description: $0) },
                    onCancel: { model.cancelRevisionComposer() }
                )
            }
        } else {
            ContentUnavailableView("Select a task", systemImage: "sidebar.left",
                                   description: Text("See its brief, activity and review here."))
        }
    }

    /// Header revision rows open that revision's activity.
    static func selectRevision(_ revision: WorkCardRevisionRollup, root: WorkTask, model: ChatViewModel) {
        model.selectNavigatorRoot(root.id, askID: revision.id)
        model.navigator.tab = .activity
    }

    @ViewBuilder
    private func header(for value: NavigatorDetailValue, root: WorkTask) -> some View {
        let project = value.projectName.flatMap { $0.isEmpty ? nil : $0 }
        let prURL = root.prURL.flatMap { $0.isEmpty ? nil : $0 }
        let mergeInfo: (text: String, tooltip: String)? = root.navigator?.root?.mergeEvidence.map { evidence in
            let timestamp = evidence.mergedAt ?? evidence.observedAt
            let label = evidence.mergedAt != nil ? "Merged" : "Merge observed"
            return (
                text: "\(label): \(FriendlyDate.display(timestamp))",
                tooltip: FriendlyDate.absolute(timestamp) ?? ""
            )
        }
        let chips = WorkCardChipPresence(task: root)
        let hasMetadata = project != nil || prURL != nil || mergeInfo != nil || chips.hasAny

        VStack(alignment: .leading, spacing: 5) {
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
                let deferredItems = model.deferredScopeAttentions(forWorkItemID: root.id)
                if !deferredItems.isEmpty {
                    DeferredScopeCardBadge(
                        items: deferredItems,
                        actionInFlightIDs: model.deferredScopeActionInFlightIDs,
                        onAccept: { model.acceptDeferredScopeAttention(id: $0) },
                        onCreateTask: { model.createTaskFromDeferredScopeAttention(attentionID: $0) },
                        onOpenTask: { _ = model.prepareReveal($0) }
                    )
                }
            }
            WorkOriginView(provenance: root.provenance, createdAt: root.createdAt,
                           productID: root.productID, model: model)
                // Worker tooltips change independently of immutable origin
                // metadata; do not rebuild date formatters and attributed text.
                .equatable()
            if hasMetadata || value.showsStatusRow {
                headerMetadataAndStatuses(
                    value: value,
                    root: root,
                    project: project,
                    prURL: prURL,
                    mergeInfo: mergeInfo,
                    chips: chips,
                    hasMetadata: hasMetadata
                )
            }
            WorkItemMergeAction(model: model, task: root, surface: "navigator_header", showsFeedback: true)
                .id(root.id)
                .accessibilityIdentifier("navigator-header-merge")
            if value.showsRevisions {
                WorkCardRevisionsList(
                    revisions: value.revisions,
                    showsTopDivider: false,
                    rowSpacing: 4,
                    collapsedLimit: WorkCardRevisionsList.defaultHeaderCollapsedLimit,
                    onSelectRevision: { Self.selectRevision($0, root: root, model: model) }
                )
                .equatable()
                .id(root.id)
                .padding(.top, 2)
                .accessibilityIdentifier("navigator-header-revisions")
            }
        }
    }

    @ViewBuilder
    private func headerMetadataAndStatuses(
        value: NavigatorDetailValue,
        root: WorkTask,
        project: String?,
        prURL: String?,
        mergeInfo: (text: String, tooltip: String)?,
        chips: WorkCardChipPresence,
        hasMetadata: Bool
    ) -> some View {
        ViewThatFits(in: .horizontal) {
            HStack(alignment: .center, spacing: 8) {
                if hasMetadata {
                    headerMetadataCluster(
                        project: project,
                        prURL: prURL,
                        mergeInfo: mergeInfo,
                        chips: chips
                    )
                }
                if value.showsStatusRow {
                    if hasMetadata { metadataSeparator }
                    headerStatusRow(value: value, root: root, trailingSpacer: false)
                        .fixedSize()
                }
                Spacer(minLength: 0)
            }
            VStack(alignment: .leading, spacing: 4) {
                if hasMetadata {
                    headerMetadataCluster(
                        project: project,
                        prURL: prURL,
                        mergeInfo: mergeInfo,
                        chips: chips
                    )
                }
                if value.showsStatusRow {
                    headerStatusRow(value: value, root: root, trailingSpacer: true)
                }
            }
        }
        .accessibilityIdentifier("navigator-header-metadata")
    }

    @ViewBuilder
    private func headerMetadataCluster(
        project: String?,
        prURL: String?,
        mergeInfo: (text: String, tooltip: String)?,
        chips: WorkCardChipPresence
    ) -> some View {
        HStack(alignment: .center, spacing: 6) {
            if let project {
                Text(project)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.tail)
            }
            if let prURL {
                if project != nil { metadataSeparator }
                PRURLLink(urlString: prURL, font: .caption, ambiguousRepoNames: nil)
                    .fixedSize()
            }
            if let mergeInfo {
                if project != nil || prURL != nil { metadataSeparator }
                Text(mergeInfo.text)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .fixedSize()
                    .help(mergeInfo.tooltip)
            }
            WorkCardChips.content(
                critical: chips.showsCriticalPriority,
                high: chips.showsHighPriority,
                effortLevel: chips.effortLevel,
                reasoning: chips.showsReasoning,
                deferred: chips.showsDeferred,
                humanDriven: chips.showsHumanDriven
            )
            .fixedSize()
        }
        .font(.caption)
    }

    private func headerStatusRow(
        value: NavigatorDetailValue,
        root: WorkTask,
        trailingSpacer: Bool
    ) -> some View {
        NavigatorHeaderStatusRow(state: state.status, root: root, model: model,
            trailingSpacer: trailingSpacer, isRequestingMerge: value.isRequestingMerge)
        .accessibilityIdentifier("navigator-header-status-row")
    }

    private var metadataSeparator: some View {
        Text("·")
            .foregroundStyle(.tertiary)
            .accessibilityHidden(true)
    }

    /// Slots follow the registered tab set for the selected root. Attention
    /// stays listed after its last entry resolves so the empty state remains
    /// reachable.
    static func visibleTabs(
        model: ChatViewModel
    ) -> [NavigatorDetailSlot] {
        // Presence is the registered tab set on the selection, not the
        // current entry list, so an empty Attention slot stays reachable.
        NavigatorDetailSlot.allCases.filter { model.navigator.tabs.contains($0) }
    }
}

private struct NavigatorHeaderStatusRow: View {
    @ObservedObject var state: NavigatorHeaderStatusState
    let root: WorkTask
    let model: ChatViewModel
    let trailingSpacer: Bool
    let isRequestingMerge: Bool

    var body: some View {
        WorkBoardCardStatusRow.forNavigator(statuses: state.statuses, task: root, model: model,
            style: .regular, trailingSpacer: trailingSpacer, isRequestingMerge: isRequestingMerge)
            .equatable()
    }
}

struct NavigatorFallbackDetail: View {
    let slot: NavigatorDetailSlot
    let context: NavigatorDetailContext
    @Environment(\.openWindow) private var openWindow

    private var unavailable: String {
        switch slot {
        case .activity: "Inline brief editing is not available in Navigator yet."
        case .agent: "The agent pane is not available in Navigator yet."
        case .attention: "Inline question answers are not available in Navigator yet. Use Kanban for worker questions or open Notifications for project questions."
        case .review: "Inline review guide is not available in Navigator yet."
        case .diff: "The diff is unavailable. Reconnect and try again."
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
                EngineText(ask.description).textSelection(.enabled).lineLimit(6)
            }
            ChecklistStatusBar(
                task: context.root, source: context.root.description, model: context.model,
                isReadOnly: context.isReadOnly)
            MarkdownDocumentChrome(
                title: "Original brief",
                source: context.root.description,
                artifact: .workItem(id: context.root.id),
                commentsEnabled: false,
                collapsedByDefaultHeadings: RevisionBriefCollapsibleHeadings.collapsedByDefault(
                    in: context.root.description
                ),
                localizesDates: true,
                onToggleTask: context.isReadOnly ? nil : context.model.checklistToggle(for: context.root)
            )
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}

/// Compact tab strip for the Navigator detail panel. The Attention tab shows a
/// prominent count pill while open items exist, so the count is visible from
/// any tab.
struct NavigatorDetailTabBar: View {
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
