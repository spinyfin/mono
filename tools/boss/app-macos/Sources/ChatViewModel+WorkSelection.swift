import Foundation
import SwiftUI

/// Navigation, product/project filters, reveal, and panel persistence.
extension ChatViewModel {
    func toggleBossPanelCollapsed() {
        isBossPanelCollapsed.toggle()
        defaults.set(isBossPanelCollapsed, forKey: bossPanelCollapsedDefaultsKey)
    }

    func setBossPanelWidth(_ width: CGFloat) {
        bossPanelWidth = width
        defaults.set(width, forKey: bossPanelWidthDefaultsKey)
    }

    /// Run-keyed focus shared by `bossctl agents focus` and Doing-card clicks:
    /// validate and reveal the run, then switch to Agents so the pending
    /// responder request can focus the mounted terminal or card.
    @discardableResult
    func focusAgentRun(_ runId: String) -> EngineFocusResult {
        guard let handler = paneFocusHandler else {
            return .failure(.internalFailure(Self.noPaneAllocatorReason))
        }
        let result = handler(runId)
        if case .success = result { setNavigationMode(.agents) }
        return result
    }

    func focusAgentFromWorkCard(_ runId: String) {
        switch focusAgentRun(runId) {
        case .success:
            workErrorMessage = nil
        case .failure(.unknownSlot):
            workErrorMessage = "This agent is no longer available in this window."
        case .failure(.internalFailure(let reason)):
            workErrorMessage = "Could not show agent: \(reason)"
        }
    }

    /// Each page owns its visibility; the window toolbar routes to the active page.
    /// Tabs without a navigator (`NavigationMode.hasNavigator`) are a no-op.
    func toggleCurrentSidebar() {
        guard navigationMode.hasNavigator else { return }
        switch navigationMode {
        case .work: isWorkSidebarHidden.toggle()
        case .automations: isAutomationsSidebarHidden.toggle()
        case .designs: isDesignsSidebarHidden.toggle()
        case .ideas: isIdeasSidebarHidden.toggle()
        case .agents: break
        }
    }

    var workColumnVisibility: Binding<NavigationSplitViewVisibility> {
        Binding(
            get: {
                // Collapse the mounted Work split when the selected tab has
                // no navigator so the titlebar does not keep a blank sidebar
                // segment. `isWorkSidebarHidden` is left alone so returning
                // to Work restores the previous expanded/collapsed state.
                if !self.navigationMode.hasNavigator { return .detailOnly }
                return self.isWorkSidebarHidden ? .detailOnly : .all
            },
            set: { if self.navigationMode == .work { self.isWorkSidebarHidden = $0 == .detailOnly } }
        )
    }

    func setNavigationMode(_ mode: NavigationMode, refreshWorkOnEntry: Bool = true) {
        // Instrument the tab switch so the pane-grid relayout it provokes
        // (how many panes rebuild, the settle wall-time, any unexpected
        // teardown) is measurable for the high-CPU investigation. See
        // [[TerminalLoopMonitor]].
        if navigationMode != mode {
            TerminalLoopMonitor.shared.noteTabSwitch(
                from: navigationMode.rawValue,
                to: mode.rawValue
            )
        }
        navigationMode = mode
        defaults.set(mode.rawValue, forKey: navigationModeDefaultsKey)
        if mode != .work {
            workSearchText = ""
        }
        if mode == .work && refreshWorkOnEntry {
            refreshWork()
        }
    }

    func selectWorkProduct(_ productID: String) {
        changeNavigatorScope {
            if selectedWorkProductID == productID { selectionHistory.useProduct(productID) }
            let isAlreadyShowingProductBoard =
                selectedWorkProductID == productID
                && selectedProjectFilterIDs.isEmpty
                && selectedWorkCardID == nil
            guard !isAlreadyShowingProductBoard else { return }
            selectedWorkProductID = productID
            selectedProjectFilterIDs = []
            selectedWorkCardID = nil
            workErrorMessage = nil
            persistSelectedProductID(productID)
            persistProjectFilterIDs()
            refreshWorkSubscriptions()
            if isConnected {
                updateDoneHistoryRequirement()
                engine.sendGetWorkTree(productId: productID, flow: .productSwitch)
                engine.sendListDeferredScopeAttentions(productId: productID)
            }
        }
    }

    func toggleProjectFilter(_ projectID: String) {
        changeNavigatorScope {
            if filterToChoresOnly {
                filterToChoresOnly = false
                defaults.set(false, forKey: filterToChoresOnlyDefaultsKey)
            }
            if selectedProjectFilterIDs.contains(projectID) {
                selectedProjectFilterIDs.remove(projectID)
            } else {
                selectedProjectFilterIDs.insert(projectID)
            }
            selectedWorkCardID = nil
            persistProjectFilterIDs()
        }
    }

    func clearProjectFilters() {
        changeNavigatorScope {
            guard !selectedProjectFilterIDs.isEmpty || filterToChoresOnly else { return }
            selectedProjectFilterIDs = []
            filterToChoresOnly = false
            defaults.set(false, forKey: filterToChoresOnlyDefaultsKey)
            selectedWorkCardID = nil
            persistProjectFilterIDs()
        }
    }

    func setFilterToChoresOnly(_ value: Bool) {
        changeNavigatorScope {
            guard filterToChoresOnly != value else { return }
            filterToChoresOnly = value
            defaults.set(value, forKey: filterToChoresOnlyDefaultsKey)
            if value {
                selectedProjectFilterIDs = []
                persistProjectFilterIDs()
            }
            selectedWorkCardID = nil
        }
    }

    /// Navigator right-click → Archive. Sends the status patch and marks
    /// the project as archiving so the row reacts immediately; the engine's
    /// `work_item_updated` reply (see `handleUpdatedWorkItem`) applies the
    /// archived project in place and clears the pending state. A second
    /// click while the first is in flight is a no-op rather than a second
    /// RPC.
    func archiveProject(id: String) {
        guard !archivingProjectIDs.contains(id) else { return }
        archivingProjectIDs.insert(id)
        guard let requestID = engine.sendUpdateWorkItem(id: id, patch: ["status": "archived"]) else {
            // Not sent (socket down): the `.notConnected` event reports it;
            // there is nothing in flight to wait for.
            archivingProjectIDs.remove(id)
            return
        }
        archiveRequestProjectIDs[requestID] = id
    }

    /// Clear the pending-archive mark for `projectID` (and any request id
    /// that pointed at it). Called on the engine's reply, on an error for
    /// that request, and on paths where no reply can ever arrive.
    func settleArchiveRequest(projectID: String) {
        archivingProjectIDs.remove(projectID)
        archiveRequestProjectIDs = archiveRequestProjectIDs.filter { $0.value != projectID }
    }

    /// A `work_error` (or undecodable reply) carrying a pending archive's own
    /// request id belongs to that archive alone: drop its pending mark and
    /// surface the message, without touching any other in-flight state.
    /// Returns whether the request id matched an archive.
    func settleArchiveWorkError(message: String, requestId: String?) -> Bool {
        guard let requestId, let projectID = archiveRequestProjectIDs[requestId] else { return false }
        abandonBackgroundWorkRequest(requestId: requestId)
        settleArchiveRequest(projectID: projectID)
        workErrorMessage = message
        return true
    }

    /// Clear every pending archive: used when the link drops or an error
    /// arrives that cannot be attributed to one request.
    func settleAllArchiveRequests() {
        guard !archivingProjectIDs.isEmpty || !archiveRequestProjectIDs.isEmpty else { return }
        archivingProjectIDs.removeAll()
        archiveRequestProjectIDs.removeAll()
    }

    func setIncludeChores(_ value: Bool) {
        guard includeChores != value else { return }
        includeChores = value
        defaults.set(value, forKey: includeChoresDefaultsKey)
    }

    func setShowBlockedOnly(_ value: Bool) {
        guard showBlockedOnly != value else { return }
        showBlockedOnly = value
        defaults.set(value, forKey: showBlockedOnlyDefaultsKey)
    }

    func setShowArchivedProjects(_ value: Bool) {
        guard showArchivedProjects != value else { return }
        showArchivedProjects = value
        defaults.set(value, forKey: showArchivedProjectsDefaultsKey)
    }

    func setShowParked(_ value: Bool) {
        guard showParked != value else { return }
        showParked = value
        defaults.set(value, forKey: showParkedDefaultsKey)
    }

    /// Persist (or clear, when `nil`) the selected product so the next
    /// launch restores the board the operator left open.
    func persistSelectedProductID(_ productID: String?) {
        if let productID {
            defaults.set(productID, forKey: selectedWorkProductDefaultsKey)
        } else {
            defaults.removeObject(forKey: selectedWorkProductDefaultsKey)
        }
    }

    /// Tell the engine which product the chooser is on, so a coordinator
    /// asking `bossctl selected-product` gets the product actually on
    /// screen instead of guessing one.
    ///
    /// Gated on `isAppSessionRegistered`, not merely `isConnected`: the
    /// engine only trusts this report from the registered app session,
    /// so a report sent before registration lands would be dropped. The
    /// `.appSessionRegistered` handler calls this once registration
    /// completes, which covers both cold start and reconnect.
    func reportSelectedProductToEngine() {
        guard isAppSessionRegistered else { return }
        engine.sendReportSelectedProduct(productId: selectedWorkProductID)
    }

    func persistProjectFilterIDs() {
        if selectedProjectFilterIDs.isEmpty {
            defaults.removeObject(forKey: selectedProjectFilterIDsDefaultsKey)
        } else {
            defaults.set(Array(selectedProjectFilterIDs).sorted(), forKey: selectedProjectFilterIDsDefaultsKey)
        }
    }

    func selectWorkCard(_ taskID: String?) {
        if let taskID, task(withID: taskID) == nil {
            if let reference = hiddenDoneReference(withID: taskID) {
                revealWorkCard(taskID, productID: reference.productID)
            } else {
                engine.sendRevealWorkItem(id: taskID)
            }
            return
        }
        if taskID == nil {
            navigator.selectedRootID = nil
            navigator.retainedTask = nil
            if navigator.mode == .navigator { selectionHistory.rememberRoot(nil, scope: navigatorScopeKey) }
        }
        // Assigning the product drops every derived work cache, so only do it
        // when the card actually belongs to another one.
        if let taskID, let task = task(withID: taskID), task.productID != selectedWorkProductID {
            selectedWorkProductID = task.productID
        }
        selectedWorkCardID = taskID
    }

    /// One click on the findings badge does both jobs: open the findings
    /// brief, and reveal the card of the revision that will fix them to show
    /// where that work lives and its state.
    /// `revealWorkCard` targets the revision's own card whenever it has one
    /// (queued / active); only a revision that reached `in_review`/`done`
    /// is rolled up onto its parent's card, and
    /// `aiReviewFindingsTooltipNote(revisionID:)` says so on the badge.
    ///
    /// Without a fix task, open the persisted verdict supplied with the badge
    /// and leave the board's reveal state untouched.
    func openAIReviewFindings(revisionID: String?, findingsMarkdown: String? = nil) {
        guard let revisionID else {
            guard let findingsMarkdown else {
                workErrorMessage = "Couldn't open the review findings: the recorded findings are unavailable."
                return
            }
            openLoadedMarkdown(title: "AI review findings", markdown: findingsMarkdown)
            return
        }
        guard let revision = task(withID: revisionID) else {
            workErrorMessage = "Couldn't open the review findings: the revision is no longer available."
            return
        }
        if let findingsMarkdown {
            openLoadedMarkdown(title: "AI review findings", markdown: findingsMarkdown)
        } else {
            openTaskDescription(revision)
        }
        switch revealWorkCard(revision.id, productID: revision.productID) {
        case .revealed, .deferred:
            break
        case .unreachable(let reason):
            workErrorMessage = "Couldn't reveal the fix for the review findings: \(reason)"
        }
    }

    /// Extra badge-tooltip sentence describing where the click reveals the
    /// findings revision.
    func aiReviewFindingsTooltipNote(revisionID: String?) -> String {
        guard let revisionID else { return "No fix task yet." }
        guard let revision = task(withID: revisionID) else {
            return "Click to open the findings. The fix task is not loaded on this board."
        }
        switch revealCardTarget(for: revision.id) {
        case .revealed(let cardID) where cardID != revision.id:
            return "Click to open the findings. The fix is folded into its parent, so it is shown as a line on this card rather than as its own card."
        default:
            return "Click to open the findings and reveal the fix task's card."
        }
    }

    /// Engine `RevealWorkItem` for a canonical task, chore, or project id.
    /// Projects have no kanban card; they focus the project's board instead.
    func handleEngineRevealWorkItem(
        _ workItemId: String,
        productID: String,
        completion: ((EngineRevealResult) -> Void)? = nil
    ) {
        if isProjectRevealID(workItemId) {
            finishReveal(.failure(.internalFailure("reveal superseded by a newer request")))
            doneHistoryReveal = WorkDoneHistoryState()
            revealGeneration = UUID()
            revealHighlightID = nil
            clearWorkFiltersForReveal()
            focusProjectBoard(workItemId, productID: productID)
            completion?(.success)
            return
        }
        _ = revealWorkCard(workItemId, productID: productID, completion: completion)
    }

    /// Canonical project ids (`proj_…`) plus any already-loaded project row.
    func isProjectRevealID(_ id: String) -> Bool {
        id.hasPrefix("proj_") || project(withID: id) != nil
    }

    /// Navigate the kanban to `taskID` and play a 1.5 s highlight.
    /// Switches to the Work tab, selects the task's product, clears the
    /// search / blocked-only / chores-only / hidden-chores filters,
    /// reconciles the project filter (see
    /// `reconcileProjectFilterForReveal`), and queues a scroll. If the
    /// task's product is not the one currently loaded, the scroll is
    /// deferred until the `workTree` event for that product arrives, and
    /// the project filter is reconciled then.
    ///
    /// Reveal's contract is "show me this card", so it must override any
    /// filter that would hide the target — a stale search query, a
    /// blocked-only / chores-only toggle, a project filter that excludes
    /// the card, or chores being hidden — all of which can make the
    /// scroll silently land on nothing (#1249). A project filter that
    /// already contains the target is left alone.
    ///
    /// `taskID` itself is not always the card that gets scrolled to/
    /// highlighted — see `revealCardTarget(for:)`: a revision rolled up
    /// onto its parent's card redirects to the parent. The returned
    /// `RevealCardResult` describes target resolution only. The completion
    /// reports success only after the view confirms the card is visible.
    @discardableResult
    func revealWorkCard(
        _ taskID: String, productID: String,
        completion: ((EngineRevealResult) -> Void)? = nil
    ) -> RevealCardResult {
        finishReveal(.failure(.internalFailure("reveal superseded by a newer request")))
        doneHistoryReveal = WorkDoneHistoryState()
        revealLookup = RevealLookupState()
        revealGeneration = UUID()
        revealHighlightID = nil
        revealCompletion = completion
        revealProductID = productID
        // Reveal owns its refresh: entering Work must not fetch the old
        // product before selection, or refetch the target a second time.
        setNavigationMode(.work, refreshWorkOnEntry: false)
        if taskID.hasPrefix("prod_") {
            clearWorkFiltersForReveal()
            clearProjectFilters()
            if currentSelectedProductID != productID {
                selectWorkProduct(productID)
            }
            return prepareReveal(taskID)
        }
        if taskID.hasPrefix("proj_") {
            let switching = currentSelectedProductID != productID
            let needsProject = switching || project(withID: taskID)?.productID != productID
            clearWorkFiltersForReveal()
            if switching {
                selectWorkProduct(productID)
            } else {
                refreshWork()
            }
            if needsProject {
                pendingRevealScrollID = taskID
                pendingRevealReconcilesProjectFilter = false
                armRevealDeadline(taskID: taskID, waitingForTree: !boardLoad.isLoaded(productID))
                return .deferred
            }
            return prepareReveal(taskID)
        }
        let switching = currentSelectedProductID != productID
        let hadProjectFilter = !selectedProjectFilterIDs.isEmpty
        let loadedHost = usesPagedDoneHistory
            ? loadedRevealHost(for: taskID, productID: productID)
            : loadedBoardRevealHost(for: taskID, productID: productID)
        let target = task(withID: taskID)
        let omittedHostParent = loadedHost == nil
            && target?.parentTaskId != nil
            && doneMetadataByProductID[productID]?.summaries.contains(where: { !$0.expanded && $0.total > 0 }) == true
        // Cached rows from another product may have moved into collapsed history.
        let familyID = target?.navigator?.rootTaskId ?? loadedHost?.id ?? taskID
        let needsPagedReveal = usesPagedDoneHistory && target?.boardColumn == .done
            && !navigatorSnapshot.rowIDs.contains(familyID)
        // A family retained by the navigator is readable but has no Kanban
        // card yet. Wait for the board fetch before attempting its reveal.
        let needsBoardReveal = !usesPagedDoneHistory && target != nil && boardTask(withID: taskID) == nil
        let needsHistory = switching || target == nil || target?.productID != productID
            || omittedHostParent || needsPagedReveal || needsBoardReveal
        if !needsHistory {
            doneRevealTargets.removeValue(forKey: productID)
            revealHistoryProducts.remove(productID)
            if !usesPagedDoneHistory, let loadedHost, loadedHost.boardColumn == .done {
                let selection = doneMetadataByProductID[productID]?.selection ?? WorkDoneSelection()
                let bucket = doneSectionCache.bucket(for: loadedHost, selection: selection)
                engine.doneRequests.pin(bucket, productID: productID, expanded: true)
                invalidateWorkCache(.boardLayout)
            }
            updateDoneHistoryRequirement()
        } else if !usesPagedDoneHistory {
            // Never request full history (`setFullHistory(true)`) to locate one
            // card: on large products that forces a cold multi-second assembly
            // of every historical Done bucket before the 3s reveal deadline.
            // Resolve the target card/chain via `get_work_runtime_patch` and
            // pin only its specific Done bucket.
            doneRevealTargets[productID] = taskID
            revealHistoryProducts.remove(productID)
            updateDoneHistoryRequirement()
        }
        clearWorkFiltersForReveal()
        if switching {
            // Selecting a product resets the project filter; the user's
            // filter intent is carried in `hadProjectFilter` instead.
            selectWorkProduct(productID)
        } else if !needsHistory || usesPagedDoneHistory || !boardLoad.isLoaded(productID) {
            refreshWork()
        }
        let outcome: RevealCardResult
        if switching || needsHistory {
            pendingRevealScrollID = taskID
            pendingRevealReconcilesProjectFilter = hadProjectFilter
            armRevealDeadline(taskID: taskID, waitingForTree: !boardLoad.isLoaded(productID))
            if usesPagedDoneHistory, target == nil || target.map({ navigatorSection(for: $0) == .landed }) == true {
                revealPagedDoneHistory(taskID)
            } else if !usesPagedDoneHistory {
                requestRevealCardLookup(taskID, productID: productID)
            }
            outcome = .deferred
        } else {
            enableHiddenContainersForReveal(of: taskID)
            reconcileProjectFilterForReveal(taskID, hadProjectFilter: hadProjectFilter)
            outcome = prepareReveal(taskID)
        }
        return outcome
    }

    private func loadedRevealHost(for taskID: String, productID: String) -> WorkTask? {
        guard let target = task(withID: taskID), target.productID == productID else { return nil }
        if target.isFoldedRevision {
            guard let parentID = target.parentTaskId,
                  let parent = task(withID: parentID),
                  parent.productID == productID else { return nil }
            return parent
        }
        return target
    }

    func openProducedTask(id taskID: String) {
        if let task = task(withID: taskID) {
            revealWorkCard(taskID, productID: task.productID)
            return
        }
        if let requestID = engine.sendRevealWorkItem(id: taskID) {
            producedTaskRevealRequestByID[requestID] = taskID
        }
    }

    func settleProducedTaskRevealError(message: String, requestId: String?) -> Bool {
        guard let requestId, let taskID = producedTaskRevealRequestByID.removeValue(forKey: requestId) else {
            return false
        }
        let missing = message.localizedCaseInsensitiveContains("no work item found")
            || message.localizedCaseInsensitiveContains("not found")
            || message.localizedCaseInsensitiveContains("deleted")
        if missing {
            missingProducedTaskIDs.insert(taskID)
            workErrorMessage = "This task no longer exists."
        } else {
            workErrorMessage = cleanRevealErrorMessage(message)
        }
        return true
    }

    /// Settle a `reveal_work_item:` error initiated outside Coordinator Chat so
    /// the banner displays a clean user-readable explanation without disrupting
    /// unrelated in-flight viewer or board requests.
    func settleRevealWorkError(message: String, requestId: String?) -> Bool {
        let prefix = "reveal_work_item:"
        guard message.hasPrefix(prefix) else { return false }
        workErrorMessage = cleanRevealErrorMessage(message)
        preserveWorkErrorAcrossUpdates = requestId != nil
        return true
    }

    /// Reset every board filter that could hide a reveal target other than
    /// the project filter, which `reconcileProjectFilterForReveal` handles.
    /// Each assignment is a no-op when the filter is already in its neutral
    /// state, so this is cheap to call unconditionally. Keep this in sync
    /// with `computeVisibleWorkItems` — any new narrowing filter added there
    /// must be neutralized here (or reconciled in
    /// `reconcileProjectFilterForReveal`), or reveal can silently fail again.
    private func clearWorkFiltersForReveal() {
        workSearchText = ""
        showBlockedOnly = false
        filterToChoresOnly = false
        includeChores = true
    }

    /// Leave the project filter alone when the reveal target's card is
    /// already in it. Only when the card would be hidden does the filter
    /// change: to the card's project, or to All when it has none.
    /// `hadProjectFilter` is whether a filter was active when the reveal
    /// began; it matters for a cross-product reveal, where selecting the
    /// product has already emptied the filter, so an empty filter with
    /// `hadProjectFilter` means "switch to the target's project". A
    /// target that cannot be resolved yet leaves the filter untouched.
    func reconcileProjectFilterForReveal(_ taskID: String, hadProjectFilter: Bool) {
        guard hadProjectFilter || !selectedProjectFilterIDs.isEmpty else { return }
        guard let item = task(withID: taskID) else { return }
        var cardTask = item
        if case .revealed(let cardID) = revealCardTarget(for: taskID), let host = task(withID: cardID) {
            cardTask = host
        }
        let updated: Set<String>
        if let projectID = cardTask.projectID {
            updated = selectedProjectFilterIDs.contains(projectID) ? selectedProjectFilterIDs : [projectID]
        } else {
            updated = []
        }
        guard updated != selectedProjectFilterIDs else { return }
        selectedProjectFilterIDs = updated
        persistProjectFilterIDs()
    }

    func setWorkBoardGrouping(_ grouping: WorkBoardGrouping) {
        workBoardGrouping = grouping
        defaults.set(grouping.rawValue, forKey: workBoardGroupingDefaultsKey)
    }

    func refreshWork() {
        guard isConnected else { return }
        requestProductList()
        refreshDoneHistory()
        if let productID = currentSelectedProductID {
            engine.sendGetWorkTree(productId: productID, flow: .manualRefresh)
        }
    }
}
