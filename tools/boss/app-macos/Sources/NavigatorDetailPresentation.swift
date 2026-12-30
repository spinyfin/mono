import Combine
import Observation
import SwiftUI

/// Header and tab-strip inputs, independent of the selected tab's content.
struct NavigatorDetailValue: Equatable {
    let root: WorkTask?
    let projectName: String?
    let notice: String?
    let canReveal: Bool
    let tabs: [NavigatorDetailSlot]
    let tab: NavigatorDetailSlot
    let actionCount: Int
    let familyIDs: [String]
    var statuses: [WorkCardStatus]
    var revisions: [WorkCardRevisionRollup]
    let isRequestingMerge: Bool

    /// The header renders the shared status row / revisions list iff these hold.
    var showsStatusRow: Bool { !statuses.isEmpty }
    var showsRevisions: Bool { !revisions.isEmpty }

    @MainActor init(model: ChatViewModel) {
        NavigatorWorkCounters.shared.record(.detailValueBuild)
        var headerRoot = model.navigatorSelectedTask
        // The header never displays brief text; the Brief tab observes it
        // independently. Keep a prose edit out of the header's layout graph.
        headerRoot?.description = ""
        headerRoot?.updatedAt = ""
        root = headerRoot
        let family = root.map { model.navigatorFamily(of: $0) } ?? []
        familyIDs = family.map(\.id)
        projectName = root.flatMap { model.projectName(for: $0.projectID) }
        notice = model.navigatorSelectionNotice
        canReveal = root.map { model.task(withID: $0.id) != nil && $0.deletedAt == nil && $0.status != "archived" } ?? false
        tabs = WorkNavigatorDetail.visibleTabs(model: model)
        tab = model.navigator.tab
        actionCount = root.map { WorkNavigatorAttention.entries(model: model, root: $0).count } ?? 0
        statuses = root.map { model.workCardStatuses(for: $0) } ?? []
        revisions = Self.buildRevisions(root: root, family: family, model: model)
        isRequestingMerge = root.map { model.mergingWhenReadyIDs.contains($0.id) } ?? false
    }

    @MainActor static func buildRevisions(
        root: WorkTask?,
        family: [WorkTask],
        model: ChatViewModel
    ) -> [WorkCardRevisionRollup] {
        guard let selected = root else { return [] }
        return family
            .filter { $0.id != selected.id && $0.kind == "revision" }
            .sorted { lhs, rhs in
                let lSeq = lhs.revisionSeq ?? Int.max
                let rSeq = rhs.revisionSeq ?? Int.max
                if lSeq != rSeq { return lSeq < rSeq }
                if lhs.createdAt != rhs.createdAt { return lhs.createdAt < rhs.createdAt }
                return lhs.id < rhs.id
            }
            .map { rollup(for: $0, model: model) }
    }

    /// Re-reads each row's liveness without rescanning the family: a worker
    /// tick cannot change which revisions there are, or their order.
    @MainActor static func refreshLiveness(
        _ revisions: [WorkCardRevisionRollup],
        model: ChatViewModel
    ) -> [WorkCardRevisionRollup] {
        revisions.map { previous in
            model.task(withID: previous.id).map { rollup(for: $0, model: model) } ?? previous
        }
    }

    @MainActor private static func rollup(for revision: WorkTask, model: ChatViewModel) -> WorkCardRevisionRollup {
        WorkCardRevisionRollup(
            revision: revision,
            runtime: model.taskRuntime(for: revision.id),
            liveState: model.workerLiveState(forTaskID: revision.id)
        )
    }
}

/// Observes chrome plus live/clock ticks for the selected detail header so the
/// shared status row stays fresh (e.g. hung workers) without re-rendering on
/// unrelated model updates.
@MainActor
final class NavigatorDetailState: ObservableObject {
    @Published private var header: NavigatorDetailValue
    let status: NavigatorHeaderStatusState
    var value: NavigatorDetailValue {
        var value = header
        value.statuses = status.statuses
        return value
    }
    private var subscriptions: Set<AnyCancellable> = []

    init(model: ChatViewModel) {
        let initial = NavigatorDetailValue(model: model)
        header = initial
        status = NavigatorHeaderStatusState(statuses: initial.statuses)
        let refresh = { [weak self, weak model] in
            guard let self, let model else { return }
            var next = NavigatorDetailValue(model: model)
            updateStatuses(next.statuses)
            // Only status-row presence affects the surrounding header.
            // The row observes tooltip/icon changes independently.
            next.statuses = header.statuses
            if next != header { header = next }
        }
        // Live worker state can only change the status icons and which
        // revisions read as live, so ticks recompute those alone and reuse
        // the rest of the current value.
        let refreshStatuses = { [weak self, weak model] in
            guard let self, let model else { return }
            guard model.navigatorSelectedTask?.id == value.root?.id else {
                refresh()
                return
            }
            guard let root = value.root else { return }
            let statuses = model.workCardStatuses(for: root)
            updateStatuses(statuses)
            let revisions = NavigatorDetailValue.refreshLiveness(header.revisions, model: model)
            if revisions != header.revisions { header.revisions = revisions }
        }
        model.presentationUpdates.chrome.sink { refresh() }.store(in: &subscriptions)
        model.presentationUpdates.cards.sink { mode in
            if mode == .liveOnly || mode == .clockTick { refreshStatuses() }
        }.store(in: &subscriptions)
    }

    private func updateStatuses(_ statuses: [WorkCardStatus]) {
        if status.statuses != statuses { status.statuses = statuses }
        if header.statuses.isEmpty != statuses.isEmpty { header.statuses = statuses }
    }
}

@MainActor
final class NavigatorHeaderStatusState: ObservableObject {
    @Published var statuses: [WorkCardStatus]
    init(statuses: [WorkCardStatus]) { self.statuses = statuses }
}

/// Selected-item inputs used by the tab bodies. Live worker text is reduced
/// to what Activity renders; token counters and other workers are irrelevant.
/// Every model read in a tab's render helpers belongs here or in a shared
/// component's own presentation value. Commands keep using the live model.
struct NavigatorTabValue: Equatable {
    struct Live: Equatable {
        let name: String
        let activity: WorkerActivity
        let remote: Bool
        let host: String?
    }
    var root: WorkTask
    var ask: WorkTask?
    let readOnly: Bool
    let exists: Bool
    var active: Bool
    var paneActive: Bool
    var family: [WorkTask] = []
    var selectedActivity: NavigatorActivity?
    var activityTaskNames: [String: String] = [:]
    var currentAsk: WorkTask?
    var live: [String: Live] = [:]
    var runtimes: [WorkTaskRuntime?] = []
    var executions: [[ExecutionVM]?] = []
    var document: WorkTask?
    var documentChoice: NavigatorBriefDocument?
    var historicalDocument: WorkTask?
    var draft: NavigatorBriefDraft?
    var blocker: WorkTask?
    var attention: [NavigatorAttentionEntry] = []
    var openingTerminal = false
    var retryingGuide = false

    @MainActor init(model: ChatViewModel, root: WorkTask, slot: NavigatorDetailSlot) {
        self.root = root
        ask = model.navigator.askID.flatMap { model.task(withID: $0) }
        exists = model.task(withID: root.id) != nil
        readOnly = !model.isConnected || root.deletedAt != nil || root.status == "archived"
            || !exists
        active = model.navigator.tab == slot
        paneActive = active && model.navigationMode == .work && model.navigator.mode == .navigator
        switch slot {
        case .activity, .agent:
            family = model.navigatorFamily(of: root)
            selectedActivity = model.navigatorSelectedActivity(for: root)
            currentAsk = root.navigator?.root?.revisions.currentTaskId.flatMap { model.task(withID: $0) }
            for activity in Self.activities(root: root, selected: selectedActivity) {
                activityTaskNames[activity.taskId] = model.task(withID: activity.taskId)?.name
            }
            live = Self.liveWorkers(model: model, root: root, selected: selectedActivity)
            runtimes = family.map { model.taskRuntimesByID[$0.id] }
            executions = family.map { model.executionsByTaskID[$0.id] }
            if slot == .activity {
                let doc = model.navigatorDocumentTask(for: root)
                document = doc
                documentChoice = model.navigatorDocument(for: root.id)
                historicalDocument = model.navigator.historicalDocumentByRoot[root.id].flatMap { model.task(withID: $0) }
                draft = model.navigatorBriefDraft(for: doc.id)
            } else {
                // Agent renders run identity/status, not prose. Tab activation
                // builds a fresh Brief value from the authoritative model.
                self.root.description = ""
                self.root.updatedAt = ""
                ask?.description = ""
                ask?.updatedAt = ""
                currentAsk?.description = ""
                currentAsk?.updatedAt = ""
                family = family.map { task in
                    var task = task
                    task.description = ""
                    task.updatedAt = ""
                    return task
                }
            }
            blocker = root.navigator?.root?.reason.wait?.blocker.flatMap { model.task(withID: $0) }
        case .attention:
            attention = WorkNavigatorAttention.entries(model: model, root: root)
        case .review:
            openingTerminal = model.openingReviewTerminalIDs.contains(root.id)
            retryingGuide = model.retryingReviewGuideRootTaskIDs.contains(root.id)
        case .diff:
            break
        case .history:
            family = model.navigatorFamily(of: root)
        }
    }

    /// The only part of an Activity or Agent snapshot that live worker state
    /// feeds. A worker tick replaces this and keeps the rest.
    @MainActor static func liveWorkers(
        model: ChatViewModel, root: WorkTask, selected: NavigatorActivity?
    ) -> [String: Live] {
        var live: [String: Live] = [:]
        for activity in activities(root: root, selected: selected) {
            let id = activity.executionId
            if let worker = model.liveWorkerStates.byRunID[id] {
                live[id] = Live(name: worker.displayName, activity: worker.activity,
                                remote: worker.isSpokeHosted, host: worker.hostId)
            }
        }
        return live
    }

    private static func activities(root: WorkTask, selected: NavigatorActivity?) -> [NavigatorActivity] {
        (root.navigator?.root?.activities ?? []) + [selected].compactMap { $0 }
    }
}

/// Once visited, Activity and Agent retain their editor and terminal owners. Its snapshot
/// freezes while hidden, apart from the visibility transition that stops pane
/// watching/attachment. Activation reads fresh data before showing the body.
@MainActor
final class NavigatorTabState: ObservableObject {
    @Published private(set) var value: NavigatorTabValue
    private var subscriptions: Set<AnyCancellable> = []

    init(model: ChatViewModel, root: WorkTask, slot: NavigatorDetailSlot) {
        value = NavigatorTabValue(model: model, root: root, slot: slot)
        let refresh = { [weak self, weak model] in
            guard let self, let model, model.navigatorSelectedTask?.id == root.id else { return }
            let active = model.navigator.tab == slot
            if !active {
                if value.active {
                    var next = value
                    next.active = false
                    next.paneActive = false
                    value = next
                }
                return
            }
            guard let selected = model.navigatorSelectedTask else { return }
            let next = NavigatorTabValue(model: model, root: selected, slot: slot)
            if next != value { value = next }
        }
        model.presentationUpdates.chrome.sink { refresh() }.store(in: &subscriptions)
        // Data changes also emit chrome; only live-only events need this path.
        // Chrome goes first in a flush, so a mounted Activity or Agent value
        // is already current apart from its live workers. Rebuilding it would
        // rescan and copy the whole family on every worker tick.
        model.presentationUpdates.cards.sink { [weak self, weak model] mode in
            guard case .liveOnly = mode else { return }
            guard let self, let model, slot == .activity || slot == .agent,
                  value.active, model.navigator.tab == slot,
                  model.navigatorSelectedTask?.id == root.id
            else {
                refresh()
                return
            }
            let live = NavigatorTabValue.liveWorkers(model: model, root: value.root, selected: value.selectedActivity)
            if live != value.live { value.live = live }
        }.store(in: &subscriptions)
    }
}

struct NavigatorDetailTabs: View {
    let model: ChatViewModel
    let rootID: String
    let tab: NavigatorDetailSlot
    let familyIDs: [String]
    let registry: NavigatorDetailRegistry
    /// Slots that stay mounted (hidden) once opened so the editor and the
    /// terminal are not rebuilt on every tab switch.
    @State private var retained: Set<NavigatorDetailSlot> = []
    private static let retainedSlots: [NavigatorDetailSlot] = [.activity, .agent]
    @State private var executionsConsumer = WorkExecutionsConsumer()
    @State private var drafts = NavigatorDetailDrafts()

    var body: some View {
        ZStack(alignment: .topLeading) {
            ForEach(Self.retainedSlots.filter { $0 == tab || retained.contains($0) }, id: \.self) { retainedSlot in
                slot(retainedSlot)
                    .compositorSurface(visible: tab == retainedSlot)
                    .opacity(tab == retainedSlot ? 1 : 0)
                    .allowsHitTesting(tab == retainedSlot)
                    .disabled(tab != retainedSlot)
                    .accessibilityHidden(tab != retainedSlot)
            }
            if !Self.retainedSlots.contains(tab) { slot(tab).id(tab) }
        }
        .onAppear {
            if Self.retainedSlots.contains(tab) { retained.insert(tab) }
            executionsConsumer.update(taskIDs: Set(familyIDs), model: model, live: false)
        }
        .onChange(of: familyIDs) { _, ids in
            executionsConsumer.update(taskIDs: Set(ids), model: model, live: false)
        }
        .onDisappear { executionsConsumer.update(taskIDs: [], model: model) }
        .onChange(of: tab) { _, next in if Self.retainedSlots.contains(next) { retained.insert(next) } }
    }

    @ViewBuilder private func slot(_ slot: NavigatorDetailSlot) -> some View {
        if let root = model.navigatorSelectedTask, root.id == rootID {
            NavigatorDetailTab(model: model, root: root, slot: slot, registry: registry, drafts: drafts).equatable()
        }
    }
}

private struct NavigatorDetailTab: View, @MainActor Equatable {
    let model: ChatViewModel
    let rootID: String
    let slot: NavigatorDetailSlot
    let registry: NavigatorDetailRegistry
    let drafts: NavigatorDetailDrafts
    @StateObject private var state: NavigatorTabState

    init(model: ChatViewModel, root: WorkTask, slot: NavigatorDetailSlot, registry: NavigatorDetailRegistry, drafts: NavigatorDetailDrafts) {
        self.model = model
        rootID = root.id
        self.slot = slot
        self.registry = registry
        self.drafts = drafts
        _state = StateObject(wrappedValue: NavigatorTabState(model: model, root: root, slot: slot))
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model && lhs.rootID == rhs.rootID && lhs.slot == rhs.slot && lhs.registry.id == rhs.registry.id
    }

    var body: some View {
        let value = state.value
        let context = NavigatorDetailContext(model: model, root: value.root, ask: value.ask,
                                             isReadOnly: value.readOnly, isActive: slot == .activity || slot == .agent ? value.paneActive : value.active,
                                             drafts: drafts)
        if let body = registry.bodies[slot] {
            body(context).disabled(value.readOnly && slot != .review && slot != .diff && slot != .history)
        } else {
            NavigatorFallbackDetail(slot: slot, context: context)
        }
    }
}

/// Unsubmitted Attention answers belong to the selected detail, not to a
/// mounted tab. Switching tabs can discard views without discarding input.
@MainActor @Observable
final class NavigatorDetailDrafts {
    private var questions: [String: OperatorItemAnswerState] = [:]
    private var groups: [String: [String: AttentionPromptDraft]] = [:]

    func answers(for questionID: String) -> Binding<OperatorItemAnswerState> {
        Binding(get: { self.questions[questionID] ?? OperatorItemAnswerState() },
                set: { self.questions[questionID] = $0 })
    }

    func prompts(for group: AttentionGroup) -> Binding<[String: AttentionPromptDraft]> {
        let key = "\(group.id):\(group.generation)"
        return Binding(get: { self.groups[key] ?? [:] }, set: { self.groups[key] = $0 })
    }
}
