import Foundation

func cleanRevealErrorMessage(_ message: String) -> String {
    let prefix = "reveal_work_item:"
    let trimmed = message.trimmingCharacters(in: .whitespacesAndNewlines)
    let cleaned = trimmed.hasPrefix(prefix)
        ? String(trimmed.dropFirst(prefix.count)).trimmingCharacters(in: .whitespacesAndNewlines)
        : trimmed
    return cleaned.isEmpty ? "Could not reveal this work item." : cleaned
}

/// Targeted single-item lookup state for Kanban reveals of cards omitted from
/// the current selective work tree (such as collapsed Done recency buckets).
struct RevealLookupState {
    var requestID: String?
    var taskID: String?
    var productID: String?
    var cards: [WorkRuntimePatchCard] = []
    var absent: [String] = []
    var revision: UInt64?
    var isComplete = false
    var received = false
    var loading: Bool { requestID != nil }
}

extension ChatViewModel {
    @discardableResult
    func prepareReveal(_ taskID: String) -> RevealCardResult {
        if taskID.hasPrefix("prod_") {
            isWorkSidebarHidden = false
            finishReveal(.success)
            return .revealed(cardID: taskID)
        }
        if let project = project(withID: taskID) {
            if !showArchivedProjects, project.status == "archived" {
                showArchivedProjects = true
            }
            if !showParked, project.isParked {
                showParked = true
            }
            if filterToChoresOnly {
                filterToChoresOnly = false
            }
            selectedProjectFilterIDs = [project.id]
            isWorkSidebarHidden = false
            finishReveal(.success)
            return .revealed(cardID: project.id)
        }
        enableHiddenContainersForReveal(of: taskID)
        if navigator.mode == .navigator {
            if let task = task(withID: taskID), let projection = task.navigator,
               projection.version == 1, let root = self.task(withID: projection.rootTaskId),
               root.navigator?.root != nil, navigatorIncludes(root) {
                selectedWorkCardID = root.id
                selectNavigatorRoot(root.id, askID: taskID != root.id ? taskID : nil)
                navigatorRevealRootID = root.id
                // The list lives in the sidebar and has to be on screen to confirm.
                isWorkSidebarHidden = false
                revealNavigatorSelection()
                armRevealDeadline(taskID: taskID, waitingForTree: false)
                return .revealed(cardID: root.id)
            }
            promotePagedHistoryCardToBoardForKanbanFallback(taskID)
            navigator.mode = .kanban
            clearDoneHistoryState()
            updateDoneHistoryRequirement()
            if isConnected, let productID = currentSelectedProductID {
                scheduleWorkTreeRefetch(productID: productID, flow: .itemRefetch)
            }
            defaults.set(WorkViewMode.kanban.rawValue, forKey: "boss.work.viewMode")
        }
        enableHiddenContainersForReveal(of: taskID)
        let outcome = revealCardTarget(for: taskID)
        guard case .revealed(let cardID) = outcome else {
            let reason: String
            if case .unreachable(let detail) = outcome {
                reason = detail
            } else {
                reason = "no card for \(taskID) in the loaded product work tree"
            }
            finishReveal(.failure(.internalFailure(reason)))
            return .unreachable(reason: reason)
        }
        guard WorkBoardColumnKey.allCases.contains(where: { column in
            workSections(in: column).contains { $0.items.contains { $0.id == cardID } }
        }) else {
            let reason = "\(taskID) has no rendered card in the current board"
            finishReveal(.failure(.internalFailure(reason)))
            return .unreachable(reason: reason)
        }
        selectedWorkCardID = cardID
        revealScrollTarget = cardID
        armRevealDeadline(taskID: taskID, waitingForTree: false)
        return outcome
    }

    /// Reveal's contract is "show me this card": if the target or its host card
    /// is parked or lives in an archived project, enable the corresponding
    /// session-scoped visibility toggle without persisting it as the user's
    /// standing preference.
    func enableHiddenContainersForReveal(of taskID: String) {
        var candidates: [WorkTask] = []
        if let target = task(withID: taskID) {
            candidates.append(target)
            if let parentID = target.parentTaskId, let parent = task(withID: parentID) {
                candidates.append(parent)
            }
        }
        if case .revealed(let cardID) = revealCardTarget(for: taskID),
           let host = task(withID: cardID),
           !candidates.contains(where: { $0.id == host.id }) {
            candidates.append(host)
        }
        if !showArchivedProjects,
           candidates.contains(where: { task in
               guard let projectID = task.projectID else { return false }
               return project(withID: projectID)?.status == "archived"
           }) {
            showArchivedProjects = true
        }
        if !showParked, candidates.contains(where: { isParked($0) }) {
            showParked = true
        }
    }

    /// When a target excluded from Navigator (such as an automation-produced
    /// chore) was loaded through paged Done history and switches to Kanban,
    /// retain its card and pin its Done bucket before clearing paged history.
    private func promotePagedHistoryCardToBoardForKanbanFallback(_ taskID: String) {
        guard boardTask(withID: taskID) == nil,
              let target = doneHistory.tasks.first(where: { $0.id == taskID }) ?? retainedDoneHistoryFamily[taskID] else {
            return
        }
        let productID = target.productID
        var family: [WorkTask] = [target]
        if let parentID = target.parentTaskId,
           let parent = doneHistory.tasks.first(where: { $0.id == parentID }) ?? retainedDoneHistoryFamily[parentID],
           !family.contains(where: { $0.id == parent.id }) {
            family.insert(parent, at: 0)
        }
        for sibling in doneHistory.tasks where sibling.parentTaskId == family.first?.id {
            if !family.contains(where: { $0.id == sibling.id }) {
                family.append(sibling)
            }
        }
        var runtimes = taskRuntimesByID
        var runtimesChanged = false
        for item in family {
            let isChore = item.projectID == nil && (item.kind == "chore" || item.kind == "followup")
            applyIncrementalTaskUpdate(item, isChore: isChore)
            if let runtime = doneHistoryRuntimes[item.id], runtimes[item.id] != runtime {
                runtimes[item.id] = runtime
                runtimesChanged = true
            }
        }
        if runtimesChanged {
            taskRuntimesByID = runtimes
        }
        if let host = loadedBoardRevealHost(for: taskID, productID: productID), host.boardColumn == .done {
            let selection = doneMetadataByProductID[productID]?.selection
                ?? engine.doneRequests.current(productID: productID)
                ?? WorkDoneSelection()
            let bucket = doneSectionCache.bucket(for: host, selection: selection)
            engine.doneRequests.pin(bucket, productID: productID, expanded: true)
            invalidateWorkCache(.boardLayout)
        }
    }

    func loadedBoardRevealHost(for taskID: String, productID: String) -> WorkTask? {
        guard let target = boardTask(withID: taskID), target.productID == productID else { return nil }
        if target.isFoldedRevision {
            guard let parentID = target.parentTaskId,
                  let parent = boardTask(withID: parentID),
                  parent.productID == productID else { return nil }
            return parent
        }
        return target
    }

    func requestRevealCardLookup(_ taskID: String, productID: String) {
        guard isConnected, !taskID.hasPrefix("proj_"), !taskID.hasPrefix("prod_") else { return }
        let requestID = engine.sendGetWorkRuntimePatch(productId: productID, itemIds: [taskID])
        revealLookup = RevealLookupState(requestID: requestID, taskID: taskID, productID: productID)
    }

    @discardableResult
    func receiveRevealRuntimePatch(
        productID: String,
        cards: [WorkRuntimePatchCard],
        absent: [String],
        requestID: String?,
        revision: UInt64?,
        isComplete: Bool
    ) -> Bool {
        guard let requestID, revealLookup.requestID == requestID else { return false }
        revealLookup.requestID = nil
        revealLookup.received = true
        revealLookup.cards = cards
        revealLookup.absent = absent
        revealLookup.revision = revision
        revealLookup.isComplete = isComplete
        guard revealLookup.taskID == pendingRevealScrollID,
              revealLookup.productID == productID,
              revealProductID == productID else { return true }
        finishPendingDoneReveal(productID: productID)
        return true
    }

    @discardableResult
    func receiveRevealLookupError(_ message: String, requestID: String?) -> Bool {
        guard let requestID, revealLookup.requestID == requestID else { return false }
        let targetID = revealLookup.taskID
        revealLookup = RevealLookupState()
        if targetID == pendingRevealScrollID {
            finishReveal(.failure(.internalFailure(message)))
        }
        return true
    }

    @discardableResult
    func applyRevealLookupCards(productID: String) -> Bool {
        let lookup = revealLookup
        guard lookup.productID == productID else { return false }
        guard lookup.isComplete else {
            finishReveal(.failure(.internalFailure("Could not completely read the requested work item from the board.")))
            return false
        }
        guard lookup.revision.map({ $0 >= (boardReadFences[productID]?.revision ?? 0) }) ?? true else {
            if let taskID = lookup.taskID { requestRevealCardLookup(taskID, productID: productID) }
            return false
        }
        notePatchedRows(lookup.revision, productID: productID, ids: lookup.cards.map(\.runtime.workItemID))
        let targetID = lookup.taskID ?? ""
        let patchedTasks = lookup.cards.compactMap { card -> WorkTask? in
            switch card.item {
            case .task(let task), .chore(let task): return task
            case .product, .project: return nil
            }
        }
        guard let targetCard = patchedTasks.first(where: { $0.id == targetID }),
              !lookup.absent.contains(targetID) else {
            finishReveal(.failure(.internalFailure(
                "Work item \(targetID) is not on the board (it may have been deleted or archived)."
            )))
            return false
        }
        if targetCard.isFoldedRevision {
            let parentLoaded = targetCard.parentTaskId.map { pid in
                patchedTasks.contains(where: { $0.id == pid }) || boardTask(withID: pid) != nil
            } ?? false
            if !parentLoaded {
                finishReveal(.failure(.internalFailure(
                    "\(revealLabel(for: targetCard)) cannot be shown on the board because its parent task is no longer available."
                )))
                return false
            }
        }

        revealLookup = RevealLookupState()
        var runtimes = taskRuntimesByID
        var runtimesChanged = false
        for card in lookup.cards {
            let task: WorkTask
            let isChore: Bool
            switch card.item {
            case .task(let value): (task, isChore) = (value, false)
            case .chore(let value): (task, isChore) = (value, true)
            case .product, .project: continue
            }
            guard task.productID == productID else { continue }
            reconcileMergeRequest(from: task)
            applyIncrementalTaskUpdate(task, isChore: isChore)
            if runtimes[card.runtime.workItemID] != card.runtime {
                runtimes[card.runtime.workItemID] = card.runtime
                runtimesChanged = true
            }
        }
        if runtimesChanged {
            taskRuntimesByID = runtimes
        }
        if let targetID = lookup.taskID,
            let host = loadedBoardRevealHost(for: targetID, productID: productID),
            host.boardColumn == .done {
            let selection = doneMetadataByProductID[productID]?.selection
                ?? engine.doneRequests.current(productID: productID)
                ?? WorkDoneSelection()
            let bucket = doneSectionCache.bucket(for: host, selection: selection)
            let alreadyExpanded = doneMetadataByProductID[productID]?.summaries
                .first(where: { $0.id == bucket })?.expanded == true
            engine.doneRequests.pin(bucket, productID: productID, expanded: true)
            invalidateWorkCache(.boardLayout)
            if !alreadyExpanded {
                updateDoneHistoryRequirement()
                scheduleWorkTreeRefetch(productID: productID, flow: .itemRefetch)
            }
        }
        return true
    }

    func confirmReveal(cardID: String, generation: UUID) {
        guard generation == revealGeneration, revealScrollTarget == cardID else { return }
        revealHighlightID = cardID
        finishReveal(.success)
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { [weak self] in
            guard let self, self.revealGeneration == generation else { return }
            self.revealHighlightID = nil
        }
    }

    func armRevealDeadline(taskID: String, waitingForTree: Bool) {
        let generation = revealGeneration
        let token = UUID()
        revealDeadlineToken = token
        revealDeadlineScheduler { [weak self] in
            guard let self, self.revealGeneration == generation,
                  self.revealDeadlineToken == token else { return }
            self.finishReveal(.failure(.internalFailure(
                "could not reveal \(taskID): " + (waitingForTree
                    ? "target product work tree did not arrive"
                    : "target card did not become visible in the board viewport")
            )))
        }
    }

    func finishReveal(_ result: EngineRevealResult) {
        revealDeadlineToken = UUID()
        navigatorRevealRootID = nil
        if let productID = revealProductID {
            doneRevealTargets.removeValue(forKey: productID)
            revealHistoryProducts.remove(productID)
        }
        doneHistoryReveal = WorkDoneHistoryState()
        revealLookup = RevealLookupState()
        let completion = revealCompletion
        revealCompletion = nil
        revealScrollTarget = nil
        pendingRevealScrollID = nil
        pendingRevealReconcilesProjectFilter = false
        revealProductID = nil
        completion?(result)
    }
}
