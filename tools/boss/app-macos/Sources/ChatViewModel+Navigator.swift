import Foundation

extension ChatViewModel {
    var navigatorScopeKey: String {
        ([selectedWorkProductID ?? ""] + visibleSelectedProjectFilterIDs.sorted()).joined(separator: "|")
            + (filterToChoresOnly ? "|unprojected" : "")
    }

    var navigatorTasks: [WorkTask] {
        guard let productID = selectedWorkProductID else { return [] }
        let live = tasksByProjectID.values.flatMap { $0 }.filter { $0.productID == productID }
            + (choresByProductID[productID] ?? [])
            + (productLevelTasksByProductID[productID] ?? [])
            + (productLevelRevisionsByProductID[productID] ?? [])
        guard usesPagedDoneHistory, doneHistory.loaded, doneHistory.scope == doneHistoryScope else { return live }
        // A completed family with a visible unfinished revision stays in the
        // list whichever history page is loaded.
        let openRoots = Set(live.lazy.filter { $0.kind == "revision" && self.navigatorSection(for: $0) != .landed }
            .compactMap { $0.navigator?.rootTaskId })
        let visible = live.filter {
            navigatorSection(for: $0) != .landed || openRoots.contains($0.navigator?.rootTaskId ?? $0.id)
        }
        let ids = Set(visible.map(\.id))
        return visible + doneHistory.tasks.filter { !ids.contains($0.id) }
    }

    func navigatorIncludes(_ task: WorkTask) -> Bool {
        navigatorIncludes(task, visibleProjectIDs: visibleSelectedProjectFilterIDs)
    }

    /// `visibleSelectedProjectFilterIDs` sorts the product's projects, so a
    /// pass over many tasks resolves it once and hands it in.
    private func navigatorIncludes(_ task: WorkTask, visibleProjectIDs: Set<String>) -> Bool {
        task.productID == selectedWorkProductID
            && (!filterToChoresOnly || task.projectID == nil)
            && (visibleProjectIDs.isEmpty || task.projectID.map(visibleProjectIDs.contains) == true)
    }

    var navigatorCompatibilityMessage: String? {
        if let cachedNavigatorCompatibility { return cachedNavigatorCompatibility.message }
        let message = computeNavigatorCompatibilityMessage()
        cachedNavigatorCompatibility = (message, true)
        return message
    }

    private func computeNavigatorCompatibilityMessage() -> String? {
        let population = navigatorTasks.filter { $0.deletedAt == nil && $0.status != "archived" }
        guard population.allSatisfy({ task in
            guard let projection = task.navigator else {
                // Excluded families deliberately have no projection. Revisions
                // never manufacture rows or resolve ancestry in the client.
                return task.sourceAutomationId != nil || task.kind == "revision"
            }
            guard projection.version == 1 else { return false }
            // Family roots need detail data. Placement comes from board state,
            // so an unfamiliar projection section does not hide the navigator.
            return projection.rootTaskId != task.id || projection.root != nil
        }) else {
            return "Navigator is unavailable for this engine projection. Use Kanban or update the engine and app."
        }
        return nil
    }

    var navigatorSections: [NavigatorSectionRows] { navigatorSnapshot.sections }

    var navigatorSnapshot: NavigatorSnapshot {
        if let cachedNavigatorSnapshot { return cachedNavigatorSnapshot }
        NavigatorWorkCounters.shared.record(.sectionDerivation)
        let visibleProjectIDs = visibleSelectedProjectFilterIDs
        let sections = deriveNavigatorSections(visibleProjectIDs: visibleProjectIDs).map { next in
            // A single changed row must not replace every section's array.
            // SwiftUI compares these arrays repeatedly through nested list
            // closures; retaining equal buffers makes those comparisons cheap.
            if let previous = lastNavigatorSnapshot?.sections.first(where: { $0.id == next.id }),
               previous == next { return previous }
            return next
        }
        var projectNames: [String: String] = [:]
        if visibleProjectIDs.count != 1 {
            for section in sections {
                for row in section.rows {
                    if let name = projectName(for: row.task.projectID) { projectNames[row.id] = name }
                }
            }
        }
        // Keep the previous revision (and buffers) when an invalidation left
        // the list as it was, so the view does not re-render for it.
        let snapshot: NavigatorSnapshot
        if let last = lastNavigatorSnapshot, last.sections == sections, last.projectNames == projectNames {
            snapshot = last
        } else {
            snapshot = NavigatorSnapshot(
                revision: (lastNavigatorSnapshot?.revision ?? 0) + 1,
                sections: sections, projectNames: projectNames,
                rowIDs: Set(sections.lazy.flatMap(\.rows).map(\.id)))
        }
        cachedNavigatorSnapshot = snapshot
        lastNavigatorSnapshot = snapshot
        return snapshot
    }

    private func deriveNavigatorSections(visibleProjectIDs: Set<String>) -> [NavigatorSectionRows] {
        let tasks = navigatorTasks
        let roots = tasks.filter {
            navigatorIncludes($0, visibleProjectIDs: visibleProjectIDs) && $0.deletedAt == nil && $0.status != "archived"
        }
            .compactMap { task -> NavigatorRow? in
                guard let projection = task.navigator, projection.version == 1,
                      projection.rootTaskId == task.id, let root = projection.root else { return nil }
                return NavigatorRow(task: task, projection: root, matchingAskID: nil, section: navigatorSection(for: task))
            }
        let grouped = Dictionary(grouping: roots, by: \.section)
        let query = activeWorkSearchQuery
        let matchingAsks = tasks.filter { task in
            guard let query else { return false }
            return task.name.localizedCaseInsensitiveContains(query)
                || task.description.localizedCaseInsensitiveContains(query)
        }.sorted { $0.id < $1.id }
        let asksByRoot = Dictionary(grouping: matchingAsks, by: { $0.navigator?.rootTaskId ?? $0.id })
        return NavigatorSection.allCases.map { section in
            let all = sortNavigatorSectionRows(grouped[section] ?? [], for: section)
            let shown = all.compactMap { row -> NavigatorRow? in
                guard let query else { return row }
                if row.task.name.localizedCaseInsensitiveContains(query)
                    || row.task.description.localizedCaseInsensitiveContains(query) { return row }
                guard let ask = asksByRoot[row.id]?.first else {
                    // The engine also matches on fields the client does not
                    // check (such as the short id), so keep its paged results.
                    return usesPagedDoneHistory && doneHistory.rootIDs.contains(row.id) ? row : nil
                }
                return NavigatorRow(task: row.task, projection: row.projection, matchingAskID: ask.id, section: row.section)
            }
            return NavigatorSectionRows(section: section, rows: shown, total: all.count)
        }
    }

    var navigatorCollapsed: Set<NavigatorSection> {
        navigator.collapsedByScope[navigatorScopeKey] ?? [.landed]
    }

    var navigatorVisibleRows: [NavigatorRow] {
        let collapsed = navigatorCollapsed
        return navigatorSections.filter { !collapsed.contains($0.section) }.flatMap(\.rows)
    }

    var navigatorSelectedTask: WorkTask? {
        navigator.selectedRootID.flatMap { task(withID: $0) } ?? navigator.retainedTask
    }

    var navigatorSelectionNotice: String? {
        guard let id = navigator.selectedRootID, let selected = navigatorSelectedTask else { return nil }
        guard task(withID: id) != nil, selected.deletedAt == nil, selected.status != "archived" else {
            return "This task was archived or removed. Showing the last available detail."
        }
        if !navigatorSnapshot.rowIDs.contains(id) {
            return "This task is hidden by the current search."
        }
        if selected.navigator?.root != nil {
            let section = navigatorSection(for: selected)
            if section != navigator.selectedAtSection || navigatorCollapsed.contains(section) {
                return "Moved to \(section.title)."
            }
        }
        return nil
    }

    func selectNavigatorRoot(_ taskID: String, askID: String? = nil) {
        guard let task = task(withID: taskID), let projection = task.navigator, projection.version == 1,
              let root = self.task(withID: projection.rootTaskId), let detail = root.navigator?.root else {
            navigator.selectedRootID = nil
            navigator.retainedTask = nil
            if navigator.mode == .navigator { selectionHistory.rememberRoot(nil, scope: navigatorScopeKey) }
            return
        }
        navigator.askID = detail.revisions.currentTaskId
        let isNewRoot = navigator.selectedRootID != root.id
        if isNewRoot {
            navigator.selectedRootID = root.id
            navigator.selectedAtSection = navigatorSection(for: root)
            navigator.tab = NavigatorDefaultTab.slot(for: detail, section: navigatorSection(for: root))
            navigator.tabs = [.activity, .agent, .history, navigator.tab]
        }
        if let historicalID = askID ?? (task.id != root.id ? task.id : nil) {
            navigator.historicalDocumentByRoot[root.id] = historicalID
            setNavigatorDocument(historicalID == detail.revisions.currentTaskId ? .currentAsk : .historical, rootID: root.id)
        }
        navigator.retainedTask = root
        retainDoneHistoryFamily(root)
        retainNavigatorActivity(for: root)
        if root.prURL != nil { navigator.tabs.insert(.review) }
        syncNavigatorDiff(for: root)
        // Fall back from an empty Attention tab only when this is a new
        // selection whose default_detail asked for it. Later updates only
        // insert the tab; they never remove it or move the user's selection.
        syncNavigatorAttention(for: root, resetWhenEmpty: isNewRoot)
        if navigator.mode == .navigator { selectionHistory.rememberRoot(root.id, scope: navigatorScopeKey) }
    }

    /// Insert the Attention tab when the selected root has renderable
    /// entries. `resetWhenEmpty` is only for `selectNavigatorRoot` of a new
    /// root whose `default_detail` was Attention with nothing to show.
    func syncNavigatorAttention(for root: WorkTask? = nil, resetWhenEmpty: Bool = false) {
        let root = root ?? navigatorSelectedTask
        guard let root else { return }
        let hasAttention = !WorkNavigatorAttention.entries(model: self, root: root).isEmpty
        if hasAttention {
            if !navigator.tabs.contains(.attention) { navigator.tabs.insert(.attention) }
        } else if resetWhenEmpty {
            navigator.tabs.remove(.attention)
            if navigator.tab == .attention {
                navigator.tab = .activity
            }
        }
    }

    func syncNavigatorDiff(for root: WorkTask) {
        if let url = root.prURL, !url.isEmpty {
            if !navigator.tabs.contains(.diff) { navigator.tabs.insert(.diff) }
        } else {
            if navigator.tabs.contains(.diff) { navigator.tabs.remove(.diff) }
            if navigator.tab == .diff { navigator.tab = .activity }
        }
    }

    func beginNavigatorReadyMerge(for taskID: String) {
        guard navigator.mode == .navigator, navigator.selectedRootID == taskID,
              task(withID: taskID).map({ navigatorSection(for: $0) }) == .ready else { return }
        navigator.pendingReadyMerge = .init(taskID: taskID, scope: navigatorScopeKey, readyIDs: [])
        captureNavigatorReadyMergeOrder()
    }

    /// Capture the existing section order immediately before an engine mutation.
    /// Ordinary updates pay only the optional-state guard.
    func captureNavigatorReadyMergeOrder() {
        guard let pending = navigator.pendingReadyMerge else { return }
        guard navigator.mode == .navigator, navigatorScopeKey == pending.scope,
              navigator.selectedRootID == pending.taskID else {
            navigator.pendingReadyMerge = nil
            return
        }
        navigator.pendingReadyMerge?.readyIDs = navigatorSections.first { $0.section == .ready }?.rows.map(\.id) ?? []
    }

    func cancelNavigatorReadyMerge(for taskID: String) {
        if navigator.pendingReadyMerge?.taskID == taskID { navigator.pendingReadyMerge = nil }
    }

    private func advanceNavigatorAfterReadyMerge() {
        guard let pending = navigator.pendingReadyMerge else { return }
        guard navigator.mode == .navigator, navigatorScopeKey == pending.scope,
              navigator.selectedRootID == pending.taskID else {
            navigator.pendingReadyMerge = nil
            return
        }
        guard let section = task(withID: pending.taskID).map({ navigatorSection(for: $0) }),
              section != .ready else { return }
        navigator.pendingReadyMerge = nil
        guard let index = pending.readyIDs.firstIndex(of: pending.taskID) else { return }
        let ready = navigatorSections.first { $0.section == .ready }?.rows ?? []
        let remaining = Set(ready.map(\.id))
        let candidates = Array(pending.readyIDs.dropFirst(index + 1)) + pending.readyIDs.prefix(index).reversed()
        guard let next = candidates.first(where: remaining.contains) else { return }
        selectWorkCard(next)
        selectNavigatorRoot(next)
        setNavigatorSection(.ready, expanded: true)
        navigator.revealGeneration = UUID()
    }

    func reconcileNavigatorSelection() {
        loadSelectedDoneHistoryIfNeeded()
        advanceNavigatorAfterReadyMerge()
        for (rootID, documentID) in navigator.draftDocumentByRoot {
            guard navigatorBriefIsEditing(documentID) else {
                releaseNavigatorDraftPin(documentID)
                continue
            }
            if task(withID: rootID)?.navigator?.root?.revisions.currentTaskId != documentID {
                keepNavigatorAskDraft(rootID: rootID, previous: documentID)
            }
        }
        defer {
            if navigator.mode == .navigator, selectedWorkCardID != navigator.selectedRootID {
                // Align the shared card id even when the root has left the
                // store. selectedWorkCardID's didSet skips selectNavigatorRoot
                // for a missing task, so a retained/removed root is not
                // re-resolved and wiped.
                selectedWorkCardID = navigator.selectedRootID
            }
        }
        if let selected = navigatorSelectedTask, !navigatorIncludes(selected) {
            navigator.selectedRootID = nil
            navigator.retainedTask = nil
        }
        if let id = navigator.selectedRootID, let selected = task(withID: id) {
            if navigator.retainedTask != selected { navigator.retainedTask = selected }
            retainDoneHistoryFamily(selected)
            if selected.prURL != nil && !navigator.tabs.contains(.review) { navigator.tabs.insert(.review) }
            syncNavigatorDiff(for: selected)
            syncNavigatorAttention(for: selected)
            if let current = selected.navigator?.root?.revisions.currentTaskId {
                if task(withID: current) != nil {
                    if let previous = navigator.askID, previous != current {
                        keepNavigatorAskDraft(rootID: selected.id, previous: previous)
                    }
                    if navigator.askID != current { navigator.askID = current }
                } else if navigator.askID.flatMap({ task(withID: $0) }) == nil {
                    if navigator.askID != nil { navigator.askID = nil }
                }
                // Keep the previous ask while a non-nil current revision
                // has not loaded into the store yet.
            } else {
                retireNavigatorAsk(rootID: selected.id)
                if navigator.askID != nil { navigator.askID = nil }
            }
            retainNavigatorActivity(for: selected)
        } else if navigator.selectedRootID == nil,
                  let id = selectionHistory.root(scope: navigatorScopeKey),
                  let task = task(withID: id), navigatorIncludes(task) {
            selectNavigatorRoot(id)
        }
    }

    /// Called around explicit scope changes, never background row movement.
    func changeNavigatorScope(_ change: () -> Void) {
        let previous = navigator.selectedRootID
        change()
        guard navigator.mode == .navigator else { return }
        if let previous, let task = task(withID: previous), navigatorIncludes(task) {
            selectNavigatorRoot(previous)
            selectedWorkCardID = previous
        } else {
            navigator.selectedRootID = nil
            navigator.retainedTask = nil
            reconcileNavigatorSelection()
            selectedWorkCardID = navigator.selectedRootID
        }
    }

    func setWorkViewMode(_ mode: WorkViewMode) {
        guard navigator.mode != mode else { return }
        if mode == .navigator {
            navigator.kanbanCardOnExit = selectedWorkCardID
            if let id = selectedWorkCardID, let task = task(withID: id), navigatorIncludes(task) {
                selectNavigatorRoot(id)
            } else {
                navigator.selectedRootID = nil
                navigator.retainedTask = nil
            }
        }
        navigator.mode = mode
        doneHistoryContextChanged()
        defaults.set(mode.rawValue, forKey: "boss.work.viewMode")
        if mode == .navigator {
            reconcileNavigatorSelection()
            if let id = navigator.selectedRootID {
                selectionHistory.rememberRoot(id, scope: navigatorScopeKey)
            }
        } else {
            revealKanbanSelectionAfterNavigator()
        }
    }

    /// Switch onto the Kanban card for the Navigator root, or the card that
    /// was selected on the last Kanban visit. A card already rendered under
    /// the current filters is selected and scrolled to in place: search,
    /// No-project scope, and Kanban toggles stay put, and the work tree is
    /// not refetched. Hidden cards still go through reveal so the filters
    /// that hide them can be cleared.
    private func revealKanbanSelectionAfterNavigator() {
        let target: WorkTask?
        if let root = navigatorSelectedTask {
            target = root
        } else if let id = navigator.kanbanCardOnExit, let task = task(withID: id), navigatorIncludes(task) {
            target = task
        } else {
            target = nil
        }
        guard let target else { return }
        if isKanbanCardRendered(target) {
            prepareReveal(target.id)
        } else {
            revealWorkCard(target.id, productID: target.productID)
        }
    }

    private func isKanbanCardRendered(_ task: WorkTask) -> Bool {
        guard isTaskVisible(task) else { return false }
        return WorkBoardColumnKey.allCases.contains { column in
            workSections(in: column).contains { $0.items.contains { $0.id == task.id } }
        }
    }

    func isWorkCardPopoverPresented(_ id: String) -> Bool {
        navigator.mode == .kanban && selectedTask?.id == id
    }

    func dismissWorkCardPopover() {
        guard navigator.mode == .kanban else { return }
        selectWorkCard(nil)
    }

    var navigatorProjectAttentionCount: Int {
        selectedProductOpenAttentionGroups.filter { group in
            guard let projectID = group.associationProjectID else { return false }
            return visibleSelectedProjectFilterIDs.isEmpty || visibleSelectedProjectFilterIDs.contains(projectID)
        }.count
    }

    func setNavigatorSection(_ section: NavigatorSection, expanded: Bool) {
        var collapsed = navigatorCollapsed
        if expanded { collapsed.remove(section) } else { collapsed.insert(section) }
        navigator.collapsedByScope[navigatorScopeKey] = collapsed
        if section == .landed && expanded { ensureDoneHistoryLoaded() }
    }

    func revealNavigatorSelection() {
        workSearchText = ""
        guard let root = navigatorSelectedTask else { return }
        let section = navigatorSection(for: root)
        setNavigatorSection(section, expanded: true)
        navigator.selectedAtSection = section
        isWorkSidebarHidden = false
        navigator.pendingRevealScrollID = root.id
        navigator.revealGeneration = UUID()
    }

    func confirmNavigatorReveal(rootID: String) {
        guard navigator.mode == .navigator, navigator.selectedRootID == rootID,
              navigatorRevealRootID == rootID, navigatorVisibleRows.contains(where: { $0.id == rootID }) else { return }
        finishReveal(.success)
    }

    func moveNavigatorSelection(by offset: Int, edge: Bool = false) {
        let rows = navigatorVisibleRows
        guard !rows.isEmpty else { return }
        let current = rows.firstIndex { $0.id == navigator.selectedRootID }
        let index = edge ? (offset < 0 ? 0 : rows.count - 1)
            : current.map { min(max($0 + offset, 0), rows.count - 1) } ?? (offset < 0 ? rows.count - 1 : 0)
        selectWorkCard(rows[index].id)
        selectNavigatorRoot(rows[index].id, askID: rows[index].matchingAskID)
        navigator.revealGeneration = UUID()
    }

    /// The engine dropped the current ask. A Current ask choice would now
    /// resolve to the original brief under the wrong title, so an open draft
    /// on the retired ask keeps its document; otherwise Current ask falls
    /// back to Original.
    private func retireNavigatorAsk(rootID: String) {
        if let previous = navigator.askID,
           keepNavigatorAskDraft(rootID: rootID, previous: previous) { return }
        if navigator.documentByRoot[rootID] == .currentAsk {
            navigator.documentByRoot[rootID] = .original
        }
    }

    /// Pin the previous ask as the historical document when it holds an open
    /// draft and Current ask was in view, whether chosen explicitly or shown
    /// by default. Returns whether the draft was kept reachable.
    @discardableResult
    private func keepNavigatorAskDraft(rootID: String, previous: String) -> Bool {
        let stored = navigator.documentByRoot[rootID]
        guard stored == nil || stored == .currentAsk,
              previous != rootID, task(withID: previous) != nil,
              navigatorBriefIsEditing(previous) else { return false }
        navigator.historicalDocumentByRoot[rootID] = previous
        navigator.documentByRoot[rootID] = .historical
        navigator.automaticDocumentPins.insert(rootID)
        return true
    }

    /// The document the Brief shows. An explicit choice wins while it still
    /// resolves; otherwise a running revision defaults to its current ask,
    /// unless the original brief holds an open draft.
    func navigatorDocument(for rootID: String) -> NavigatorBriefDocument {
        let root = task(withID: rootID)
        let ask = root?.navigator?.root?.revisions.currentTaskId
            .flatMap { $0 != rootID ? task(withID: $0) : nil }
        switch navigator.documentByRoot[rootID] {
        case .original:
            return .original
        case .currentAsk:
            return ask != nil ? .currentAsk : .original
        case .historical:
            let found = navigator.historicalDocumentByRoot[rootID].flatMap { task(withID: $0) } != nil
            return found ? .historical : .original
        case nil:
            return ask != nil && !navigatorBriefIsEditing(rootID) ? .currentAsk : .original
        }
    }

    func releaseNavigatorDraftPin(_ documentID: String) {
        for (rootID, id) in navigator.draftDocumentByRoot where id == documentID {
            navigator.draftDocumentByRoot[rootID] = nil
            if navigator.automaticDocumentPins.remove(rootID) != nil {
                navigator.documentByRoot[rootID] = nil
                navigator.historicalDocumentByRoot[rootID] = nil
            }
        }
    }

    func setNavigatorDocument(_ document: NavigatorBriefDocument, rootID: String) {
        navigator.automaticDocumentPins.remove(rootID)
        navigator.draftDocumentByRoot[rootID] = nil
        navigator.documentByRoot[rootID] = document
    }

    func navigatorDocumentTask(for root: WorkTask) -> WorkTask {
        switch navigatorDocument(for: root.id) {
        case .original:
            return root
        case .currentAsk:
            return root.navigator?.root?.revisions.currentTaskId.flatMap { task(withID: $0) } ?? root
        case .historical:
            return navigator.historicalDocumentByRoot[root.id].flatMap { task(withID: $0) } ?? root
        }
    }

    func setNavigatorActivity(executionID: String, rootID: String) {
        guard let activity = task(withID: rootID)?.navigator?.root?.activities.first(where: {
            $0.executionId == executionID
        }) else { return }
        navigator.activityByRoot[rootID] = activity
    }

    private func retainNavigatorActivity(for root: WorkTask) {
        if navigator.activityByRoot[root.id] == nil, let first = root.navigator?.root?.activities.first {
            navigator.activityByRoot[root.id] = first
        }
    }

    /// The displayed execution retains its full reference after it ends.
    func navigatorSelectedActivity(for root: WorkTask) -> NavigatorActivity? {
        navigator.activityByRoot[root.id] ?? root.navigator?.root?.activities.first
    }

    func navigatorFamily(of root: WorkTask) -> [WorkTask] {
        NavigatorWorkCounters.shared.record(.familyScan)
        let tasks = navigatorTasks
        let ids = Set(tasks.map(\.id))
        let retained = retainedDoneHistoryFamily.values.filter { !ids.contains($0.id) }
        return (tasks + retained).filter { $0.navigator?.rootTaskId == root.id || $0.id == root.id }
            .sorted {
                if $0.id == root.id { return true }
                if $1.id == root.id { return false }
                return $0.createdAt < $1.createdAt || ($0.createdAt == $1.createdAt && $0.id < $1.id)
            }
    }

    func navigateNavigatorDependency(_ row: WorkDependencyRow) {
        guard let task = task(withID: row.id) else {
            // Another product's item isn't loaded; the engine reveals it.
            if project(withID: row.id) == nil, row.kind != .unknown { selectWorkCard(row.id) }
            return
        }
        let targetID = task.navigator?.rootTaskId ?? task.id
        if let target = self.task(withID: targetID), navigatorIncludes(target),
           target.navigator?.root != nil {
            selectWorkCard(target.id)
            selectNavigatorRoot(target.id, askID: task.id != target.id ? task.id : nil)
        } else {
            revealWorkCard(task.id, productID: task.productID)
        }
    }
}
