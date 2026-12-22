import Foundation
import SwiftUI

struct WorkDoneHistoryCursor: Codable, Equatable, Sendable {
    let completedEpochS: Int64
    let id: String
    enum CodingKeys: String, CodingKey { case completedEpochS = "completed_epoch_s", id }
    var wire: [String: Any] { ["completed_epoch_s": completedEpochS, "id": id] }
}

struct WorkDoneHistoryPage {
    let productID: String
    let rootIDs: [String]
    let tasks: [WorkTask]
    let runtimes: [WorkTaskRuntime]
    let nextCursor: WorkDoneHistoryCursor?
}

struct DoneHistoryPosition: Equatable {
    var before: WorkDoneHistoryCursor?
    var previous: [WorkDoneHistoryCursor?]
}

struct WorkDoneHistoryState {
    var scope = ""
    var tasks: [WorkTask] = []
    var rootIDs: [String] = []
    var nextCursor: WorkDoneHistoryCursor?
    var before: WorkDoneHistoryCursor?
    var previous: [WorkDoneHistoryCursor?] = []
    /// A page move that has been requested but not received. `before` and
    /// `previous` keep describing the loaded page until it arrives.
    var move: DoneHistoryPosition?
    var revealID: String?
    var requestID: String?
    var loaded = false
    var refreshPending = false
    var error: String?
    var loading: Bool { requestID != nil }
}

/// Refresh of the selected completed family, kept apart from the page so it
/// works with Landed collapsed and never moves the user's page.
struct DoneFamilyRefreshState {
    var rootID: String?
    var requestID: String?
    var pending = false
    /// The last refresh found the family archived or removed.
    var absent = false
}

extension EngineClient {
    func parseDoneHistoryPage(_ payload: [String: Any]) -> WorkDoneHistoryPage? {
        guard let product = payload["product_id"] as? String,
              let roots = payload["root_ids"] as? [String],
              let entries = payload["items"] as? [[String: Any]] else { return nil }
        var tasks: [WorkTask] = []
        var runtimes: [WorkTaskRuntime] = []
        for entry in entries {
            guard let card = parseWorkRuntimePatchCard(entry) else { return nil }
            switch card.item {
            case .task(let task), .chore(let task): tasks.append(task)
            default: return nil
            }
            runtimes.append(card.runtime)
        }
        var cursor: WorkDoneHistoryCursor?
        if let raw = payload["next_cursor"] as? [String: Any] {
            guard let stamp = raw["completed_epoch_s"] as? Int64, let id = raw["id"] as? String else { return nil }
            cursor = WorkDoneHistoryCursor(completedEpochS: stamp, id: id)
        }
        guard roots.allSatisfy({ id in tasks.contains { $0.id == id } }) else { return nil }
        return WorkDoneHistoryPage(productID: product, rootIDs: roots, tasks: tasks, runtimes: runtimes, nextCursor: cursor)
    }
}

extension ChatViewModel {
    var pagedDoneHistoryEnabled: Bool {
        featureFlags.first { $0.name == "paged_done_history" }?.enabled ?? true
    }

    var usesPagedDoneHistory: Bool { pagedDoneHistoryEnabled && navigator.mode == .navigator }
    var doneHistoryScope: String { navigatorScopeKey + "|" + (activeWorkSearchQuery ?? "") }

    func doneHistorySearchChanged(previouslyEmpty: Bool) {
        doneHistorySearchTask?.cancel()
        guard usesPagedDoneHistory else {
            if previouslyEmpty != !isWorkSearchActive { doneHistoryContextChanged() }
            return
        }
        // Supersede in-flight replies immediately, then coalesce keystrokes.
        doneHistory = WorkDoneHistoryState(scope: doneHistoryScope)
        invalidateWorkCache(.boardLayout)
        doneHistorySearchTask = Task { @MainActor [weak self] in
            do { try await Task.sleep(for: .milliseconds(250)) } catch { return }
            self?.ensureDoneHistoryLoaded()
        }
    }

    func ensureDoneHistoryLoaded(refresh: Bool = false) {
        guard usesPagedDoneHistory, isConnected, currentSelectedProductID != nil else { return }
        if doneHistory.scope != doneHistoryScope {
            doneHistory = WorkDoneHistoryState(scope: doneHistoryScope)
            invalidateWorkCache(.boardLayout)
        }
        if refresh { doneHistory.refreshPending = true }
        guard !navigatorCollapsed.contains(.landed) || isWorkSearchActive || doneHistory.revealID != nil else { return }
        if doneHistory.loading { return }
        guard refresh || !doneHistory.loaded || doneHistory.refreshPending else { return }
        requestDoneHistory()
    }

    /// Reload after something may have changed completed work.
    func refreshDoneHistory() {
        refreshSelectedDoneFamily()
        ensureDoneHistoryLoaded(refresh: true)
    }

    /// Runtime-only invalidations cannot change which tasks are completed, so
    /// they matter only when they name a completed card already loaded.
    func doneHistoryShows(anyOf ids: [String]) -> Bool {
        ids.contains { id in
            retainedDoneHistoryFamily[id] != nil || doneHistory.tasks.contains { $0.id == id }
        }
    }

    func refreshSelectedDoneFamily() {
        guard usesPagedDoneHistory, isConnected, let product = currentSelectedProductID,
              let id = navigator.selectedRootID else { return }
        if doneFamilyRefresh.rootID != id { doneFamilyRefresh = DoneFamilyRefreshState(rootID: id) }
        // A live root is already kept current by the board.
        if taskIndexByID == nil { rebuildTaskIndex() }
        guard taskIndexByID?[id] == nil,
              retainedDoneHistoryFamily[id] != nil || navigator.retainedTask?.id == id || doneFamilyRefresh.absent else { return }
        guard doneFamilyRefresh.requestID == nil else {
            doneFamilyRefresh.pending = true
            return
        }
        let query: [String: Any] = ["product_id": product, "reveal_id": id]
        let requestID = engine.sendLine(["type": "get_done_history", "query": query], queueIfDisconnected: false)
        doneFamilyRefresh.requestID = requestID
        guard let requestID else { return }
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(45))
            _ = self?.receiveDoneHistoryError("Completed task refresh timed out.", requestID: requestID)
        }
    }

    private func receiveSelectedDoneFamily(_ page: WorkDoneHistoryPage) {
        let pending = doneFamilyRefresh.pending
        doneFamilyRefresh.requestID = nil
        doneFamilyRefresh.pending = false
        guard usesPagedDoneHistory, page.productID == currentSelectedProductID,
              let id = doneFamilyRefresh.rootID, navigator.selectedRootID == id else { return }
        doneFamilyRefresh.absent = page.rootIDs.isEmpty
        let fresh = Dictionary(page.tasks.map { ($0.id, $0) }, uniquingKeysWith: { _, new in new })
        let inFamily = { (task: WorkTask) in task.id == id || task.navigator?.rootTaskId == id }
        if doneHistory.rootIDs.contains(id) {
            doneHistory.tasks = doneHistory.tasks.filter { !inFamily($0) } + page.tasks
            if doneFamilyRefresh.absent { doneHistory.rootIDs.removeAll { $0 == id } }
        }
        retainedDoneHistoryFamily = fresh
        for runtime in page.runtimes { doneHistoryRuntimes[runtime.workItemID] = runtime }
        invalidateWorkCache(.boardLayout)
        reconcileNavigatorSelection()
        if pending { refreshSelectedDoneFamily() }
    }

    /// Forget everything loaded from paged history. Called whenever paged
    /// mode is left, so no stale copy outlives it.
    func clearDoneHistoryState() {
        let hadCards = !doneHistory.tasks.isEmpty || !retainedDoneHistoryFamily.isEmpty || !doneHistoryRuntimes.isEmpty
        doneHistorySearchTask?.cancel()
        doneHistory = WorkDoneHistoryState()
        retainedDoneHistoryFamily.removeAll()
        doneHistoryRuntimes.removeAll()
        doneFamilyRefresh = DoneFamilyRefreshState()
        if hadCards { invalidateWorkCache(.boardLayout) }
    }

    func retryDoneHistory() { requestDoneHistory(move: doneHistory.move) }

    /// Request the loaded page again, or the page `move` leads to.
    func requestDoneHistory(move: DoneHistoryPosition? = nil) {
        guard usesPagedDoneHistory, isConnected, let product = currentSelectedProductID, !doneHistory.loading else { return }
        if doneHistory.scope != doneHistoryScope {
            doneHistory = WorkDoneHistoryState(scope: doneHistoryScope)
        }
        var query: [String: Any] = ["product_id": product, "search": activeWorkSearchQuery ?? "",
                                  "project_ids": visibleSelectedProjectFilterIDs.sorted(), "unprojected": filterToChoresOnly]
        doneHistory.move = move
        if let before = move.map(\.before) ?? doneHistory.before { query["before"] = before.wire }
        if let reveal = doneHistory.revealID { query["reveal_id"] = reveal }
        doneHistory.error = nil
        doneHistory.refreshPending = false
        let requestID = engine.sendLine(["type": "get_done_history", "query": query], queueIfDisconnected: false)
        doneHistory.requestID = requestID
        if requestID == nil { doneHistory.error = "Could not load completed tasks. Try again when connected." }
        invalidateWorkCache(.boardLayout)
        guard let requestID else { return }
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(45))
            guard let self, self.doneHistory.requestID == requestID else { return }
            _ = self.receiveDoneHistoryError("Completed tasks did not load. Try again.", requestID: requestID)
        }
    }

    func receiveDoneHistory(_ page: WorkDoneHistoryPage, requestID: String?) {
        if let requestID, requestID == doneFamilyRefresh.requestID {
            receiveSelectedDoneFamily(page)
            return
        }
        if let requestID, doneHistoryReveal.requestID == requestID {
            let reveal = doneHistoryReveal
            doneHistoryReveal = WorkDoneHistoryState()
            guard usesPagedDoneHistory, reveal.revealID == pendingRevealScrollID,
                  page.productID == currentSelectedProductID else { return }
            // A target absent from the board may still be open. Only completed
            // families replace the history page; open targets wait for the board.
            guard page.tasks.contains(where: { $0.id == reveal.revealID && $0.status == "done" }) else {
                if page.rootIDs.isEmpty {
                    finishReveal(.failure(.internalFailure(
                        "Work item \(reveal.revealID ?? "") is not on the board (it may have been deleted or archived)."
                    )))
                } else if pendingRevealScrollID.flatMap({ task(withID: $0) }) != nil
                    || boardReadFences[page.productID]?.trees.isEmpty != false {
                    finishPendingDoneReveal(productID: page.productID)
                }
                return
            }
            doneHistory = WorkDoneHistoryState(scope: doneHistoryScope, revealID: reveal.revealID, requestID: requestID)
        }
        guard let requestID, doneHistory.requestID == requestID else { return }
        doneHistory.requestID = nil
        guard usesPagedDoneHistory, page.productID == currentSelectedProductID,
              doneHistory.scope == doneHistoryScope else {
            invalidateWorkCache(.boardLayout)
            return
        }
        let refresh = doneHistory.refreshPending
        doneHistory.refreshPending = false
        if let move = doneHistory.move {
            doneHistory.before = move.before
            doneHistory.previous = move.previous
            doneHistory.move = nil
        }
        doneHistory.tasks = page.tasks
        doneHistory.rootIDs = page.rootIDs
        doneHistory.nextCursor = page.nextCursor
        doneHistory.loaded = true
        doneHistory.error = nil
        // Retain runtime details for the selected family after paging away.
        doneHistoryRuntimes = doneHistoryRuntimes.filter { retainedDoneHistoryFamily[$0.key] != nil }
        for runtime in page.runtimes { doneHistoryRuntimes[runtime.workItemID] = runtime }
        invalidateWorkCache(.boardLayout)
        reconcileNavigatorSelection()
        finishPendingDoneReveal(productID: page.productID)
        if refresh { ensureDoneHistoryLoaded(refresh: true) }
    }

    @discardableResult
    func receiveDoneHistoryError(_ message: String, requestID: String?) -> Bool {
        if let requestID, requestID == doneHistoryReveal.requestID {
            let id = doneHistoryReveal.revealID
            doneHistoryReveal = WorkDoneHistoryState()
            if id == pendingRevealScrollID { finishReveal(.failure(.internalFailure(message))) }
            return true
        }
        if let requestID, requestID == doneFamilyRefresh.requestID {
            // The retained detail stays readable; the next invalidation retries.
            doneFamilyRefresh.requestID = nil
            doneFamilyRefresh.pending = false
            return true
        }
        guard let requestID, doneHistory.requestID == requestID else { return false }
        doneHistory.requestID = nil
        doneHistory.refreshPending = false
        doneHistory.error = message
        invalidateWorkCache(.boardLayout)
        return true
    }

    func pageDoneHistory(older: Bool) {
        guard !doneHistory.loading else { return }
        var move = DoneHistoryPosition(before: doneHistory.before, previous: doneHistory.previous)
        if older {
            guard let next = doneHistory.nextCursor else { return }
            move.previous.append(move.before)
            move.before = next
        } else {
            guard !move.previous.isEmpty else { return }
            move.before = move.previous.removeLast()
        }
        requestDoneHistory(move: move)
    }

    func recentDoneHistory() {
        doneHistory = WorkDoneHistoryState(scope: doneHistoryScope)
        requestDoneHistory()
    }

    func revealPagedDoneHistory(_ id: String) {
        guard usesPagedDoneHistory, isConnected, let product = currentSelectedProductID else { return }
        let requestID = engine.sendLine(["type": "get_done_history", "query": ["product_id": product, "reveal_id": id]],
                                        queueIfDisconnected: false)
        doneHistoryReveal = WorkDoneHistoryState(scope: doneHistoryScope, revealID: id, requestID: requestID)
        guard let requestID else {
            finishReveal(.failure(.internalFailure("Could not load the requested task.")))
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(45))
            _ = self?.receiveDoneHistoryError("Requested task did not load. Try again.", requestID: requestID)
        }
    }

    func loadSelectedDoneHistoryIfNeeded() {
        guard usesPagedDoneHistory, isConnected, doneFamilyRefresh.requestID == nil,
              let id = navigator.selectedRootID, task(withID: id) == nil,
              let retained = navigator.retainedTask, navigatorIncludes(retained),
              doneHistory.revealID != id,
              !(doneFamilyRefresh.absent && doneFamilyRefresh.rootID == id) else { return }
        // A selected task can leave the live board when it lands. Refresh
        // that open family even when the history section is collapsed.
        // The separate refresh preserves the recent page and its position.
        refreshSelectedDoneFamily()
    }

    func retainDoneHistoryFamily(_ root: WorkTask) {
        guard usesPagedDoneHistory else { return }
        guard navigatorSection(for: root) == .landed else {
            retainedDoneHistoryFamily.removeAll()
            return
        }
        let family = navigatorTasks.filter { $0.id == root.id || $0.navigator?.rootTaskId == root.id }
        if !family.isEmpty {
            retainedDoneHistoryFamily = Dictionary(uniqueKeysWithValues: family.map { ($0.id, $0) })
        } else if retainedDoneHistoryFamily[root.id] == nil {
            retainedDoneHistoryFamily.removeAll()
        }
    }
}

struct DoneHistoryPagingValue: Equatable {
    var loaded = false
    var loading = false
    var error: String?
    var page = 1
    var count = 0
    var hasOlder = false
    var hasNewer = false
    var revealed = false
}

struct DoneHistoryPagingControls: View {
    let value: DoneHistoryPagingValue
    let model: ChatViewModel
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if value.loading {
                HStack { ProgressView().controlSize(.small); Text("Loading completed tasks…") }
            } else if let error = value.error {
                Text(error).foregroundStyle(.secondary)
                Button("Try again") { model.retryDoneHistory() }
            } else {
                Text(value.count == 0 ? "No completed tasks found" : "\(value.count) \(value.count == 1 ? "task" : "tasks") shown · Page \(value.page)")
                    .foregroundStyle(.secondary)
            }
            HStack {
                if value.revealed {
                    Button("Recent tasks") { model.recentDoneHistory() }
                } else {
                    Button("Newer") { model.pageDoneHistory(older: false) }.disabled(!value.hasNewer)
                    Spacer()
                    Button("Older") { model.pageDoneHistory(older: true) }.disabled(!value.hasOlder)
                }
            }.disabled(value.loading)
        }.font(.caption).padding(8)
    }
}
