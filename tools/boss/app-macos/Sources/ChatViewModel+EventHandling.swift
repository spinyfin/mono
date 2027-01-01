import Foundation

/// The engine-event dispatch switch: every `EngineEvent` the socket emits
/// lands here and is routed to the model state or the handler that owns it.
/// Arms that need more than a few lines of work delegate to a named helper
/// elsewhere — work-item mutations to `ChatViewModel+WorkItemEvents.swift`,
/// connection lifecycle to `ChatViewModel+Connection.swift`, attention groups
/// to `ChatViewModel+Attentions.swift`, and so on. Keep this file about
/// routing; put the work in the extension that owns the state.
///
/// `EngineClient` batches the hop onto the main actor (accumulate-and-drain
/// on the next run-loop turn; see `EngineClient.emit`). A burst of N socket
/// events may therefore invoke `handle` N times back-to-back inside one
/// main-actor turn. Per-event routing stays correct; SwiftUI coalesces
/// `@Published` writes until the end of that turn. Invalidation-driven
/// *fetches* go through the per-product burst in
/// `ChatViewModel+InvalidationRefetch.swift` — that is a different boundary
/// (request coalescing), not delivery batching.
extension ChatViewModel {
    /// Point the engine's event stream at `handle(_:)`. Called from
    /// `commonInit`; kept here so the dispatch itself stays private to this
    /// file and every event path is visible in one place. The callback may
    /// fire multiple times in a single main-actor drain (see file-level
    /// note); each call is one `EngineEvent` in arrival order.
    func bindEngineEventStream() {
        commentBridge.onRevealRevision = { [weak self] id, revisionProductID in
            guard let self else { return }
            // Only the revision's own product is a valid reveal target. The
            // currently selected board may belong to a different product than
            // the review guide, so never fall back to it.
            guard let productID = revisionProductID ?? self.task(withID: id)?.productID else {
                self.workErrorMessage = "The revision’s product could not be determined. Refresh the guide and try again."
                return
            }
            self.revealWorkCard(id, productID: productID)
        }
        engine.onEvent = { [weak self] event in
            self?.handle(event)
        }
        #if canImport(DiffModel)
        let engine = engine
        prDiffs.contents.send = { query, requestID in
            engine.sendGetPRFileContents(query, requestID: requestID)
        }
        prDiffs.contents.onNeedsReload = { [weak self] url in
            guard let self else { return }
            self.prDiffs.reader(for: url).load(refresh: true) { url, refresh in
                self.engine.sendGetPRDiff(url: url, refresh: refresh)
            }
        }
        #endif
    }

    func replayRemediationEvents(for requestID: String) {
        let events = remediationEventsDuringRead.removeValue(forKey: requestID) ?? []
        replayingRemediationEvents = true
        for event in events { handle(event) }
        replayingRemediationEvents = false
    }

    private func handle(_ event: EngineEvent) {
        recordRemediationEvent(event)
        switch event {
        case .operatorDecisionSnapshot(let questions):
            reviewNotifier.applyDecisionSnapshot(questions)
        case .criticalPriorityRequests(let requests):
            replaceCriticalPriorityRequests(requests)
        case .criticalPriorityResolved(let id):
            replaceCriticalPriorityRequests(criticalPriorityRequests.filter { $0.id != id })
        case .prDiffResult(let diff, let requestID):
            prDiffs.receive(diff, requestID: requestID)
        case .prFileContentsResult(let contents, let requestID):
            #if canImport(DiffModel)
            prDiffs.contents.receive(contents, requestID: requestID)
            #endif
            break
        case .connected:
            handleConnected()
            startGatekeeperDigestPolling()
            if gatekeeperDigestPendingRequestID == nil {
                refreshGatekeeperDigest()
            }
        case .workerPaneCapture(let capture):
            remotePaneViewer.apply(capture)
        case .workerConversation(let event):
            workerConversations.handle(event)
        case .coordinatorChatTopicEvent(let chatEvent):
            coordinatorChat.apply(chatEvent)
        case .coordinatorChatResult(let outcome, let requestId):
            coordinatorChat.apply(outcome, requestId: requestId)
        case .workItemRevealed(let id, let requestId):
            if let requestId { producedTaskRevealRequestByID.removeValue(forKey: requestId) }
            coordinatorChat.noteRevealSucceeded(id: id, requestId: requestId)
        case .workItemRevealAmbiguous(_, let message, let candidates, let requestId):
            if let requestId { producedTaskRevealRequestByID.removeValue(forKey: requestId) }
            coordinatorChat.noteRevealAmbiguous(message: message, candidates: candidates, requestId: requestId)
        case .resyncRequired:
            handleResyncRequired() // socket never went down; see ChatViewModel+ResyncRefetch.swift
        case .appSessionRegistered:
            executionLabelsInvalidatedHandler?()
            isAppSessionRegistered = true
            // The engine drops the recorded selection on every app-session
            // registration (it belongs to the app session that reported it),
            // so re-report the current one here. Without this, `bossctl
            // selected-product` would answer `no_selection` after every
            // reconnect until the operator happened to switch products.
            reportSelectedProductToEngine()
            coordinatorChat.appSessionRegistered()
            workerConversations.connectionRestored()
        case .engineRequest(let requestId, let request):
            handleEngineRequest(requestId: requestId, request: request)
        case .disconnected:
            _ = receiveDoneHistoryError("Connection lost while loading completed tasks.", requestID: doneHistory.requestID)
            _ = receiveDoneHistoryError("Connection lost.", requestID: doneFamilyRefresh.requestID)
            _ = receiveDoneHistoryError("Connection lost while revealing the item.", requestID: doneHistoryReveal.requestID)
            _ = receiveRevealLookupError("Connection lost while revealing the item.", requestID: revealLookup.requestID)
            doneHistory.refreshPending = true
            reviewTerminalVM.fail("Engine connection lost while preparing the terminal.")
            openingReviewTerminalIDs.removeAll()
            openingLiveWorkspaceTerminalIDs.removeAll()
            failTokenUsageOnDisconnect()
            disconnectWorkItemHistories()
            disconnectActivityFeed()
            // The engine ends a capture with its session.
            remotePaneViewer.connectionLost()
            coordinatorChat.connectionLost()
            workerConversations.connectionLost()
            failOutstandingMergeRequests(message: "Connection lost while requesting merge. Check the PR before retrying.")
            reviewNotifier.suspendDecisionReminders()
            remediationStateRequestID = nil
            remediationEventsDuringRead.removeAll()
            cancelPendingResyncRefetch()
            pendingProjectDesignDocOpen = nil
            engine.resetConnectTreeClaims()
            // No reply is coming for a read the dropped connection carried.
            resetBoardReadFences()
            appliedWorkTreeSequenceByProductID.removeAll()
            repositoryHistoryByProductID.removeAll()
            repositoryHistoryRequestedAt.removeAll()
            producedTaskRevealRequestByID.removeAll()
            updateBoardLoad { $0.noteDisconnected() }
            disconnectOffsiteBackupEdit()
            disconnectStringSettingEdits()
            disconnectIntSettingEdits()
            if engine.hasUnsentAction(kind: "recreate_coordinator") {
                coordinatorResetWaiting = false
            } else {
                clearCoordinatorReset()
            }
            isConnected = false
            if refreshUnsentActions() { showDisconnectedActionNotice() }
            liveWorkerStates.markFeedUnavailable()
            stopBackgroundWorkPolling(clearSnapshot: true)
            handleGatekeeperDigestDisconnected()
            isAppSessionRegistered = false
            subscribedWorkTopics.removeAll()
            for (productID, state) in automationsFetchStateByProductID {
                if case .loading = state {
                    automationsFetchStateByProductID[productID] = .failed("Connection lost")
                }
            }
            for productID in automationsProvenanceFetchInFlight where automationsFetchStateByProductID[productID] != .loaded {
                automationsFetchStateByProductID[productID] = .failed("Connection lost")
            }
            automationsProvenanceFetchInFlight.removeAll()
            // A request in flight when the link drops can never complete;
            // without this, a disconnect mid-request leaves the row
            // permanently disabled since no work_error will ever arrive.
            deferredScopeActionInFlightIDs.removeAll()
            operatorAnswerInFlightByTaskID.removeAll()
            failPendingGrantCiFixAttempts(message: "Lost connection while starting the extra CI-fix attempt.")
            failPendingStartAIReviewRequests(message: "Lost connection while starting the review. Reconnect to Boss and try again.")
            clearAllQueuedStartAIReviews()
            operatorAnswerTimingByTaskID.removeAll()
            attentionRequestGroupByRequestID.removeAll()
            // An archive in flight gets no reply either; drop its pending
            // mark so the row is not stuck reading "Archiving…".
            settleAllArchiveRequests()
            // Same reasoning for a review-guide retry in flight: no
            // `review_guide_retry_queued` or `work_error` reply is ever
            // coming for a request the disconnect killed in transit, so
            // without this the Retry button stays a permanent no-op for
            // that task for the rest of the session.
            reviewGuideOpenRequests.removeAll()
            failReviewGuideRequests(
                message: "Connection lost. Reconnect and retry.",
                surfaceOffReviewBanner: false
            )
            // A `get_review_guide_content` request in flight when the link
            // drops can never complete; without this the viewer stays
            // `.loading` for the rest of the session, so fail it with a
            // retry that re-opens the pending guide.
            failLoadingReviewGuideViewer(message: "Connection lost while loading this guide.")
            navigatorReviewGuides.disconnect()
            prDiffs.disconnect()
            // Same reasoning for a drag-to-Doing admission check in
            // flight: the socket drop means no `dispatch_admission_evaluated`
            // reply is ever coming, so nothing else would clear
            // `pendingDragAdmissionCheck` or the optimistic move it guards.
            // A check parked for Retry is still in the unsent queue and is
            // kept; only checks whose request was in flight are settled.
            bounceUnparkedDrags(
                message: "Connection to the engine was lost before it could answer — try the move again.",
                includeMovesWithoutCheck: false
            )
            // A History tab stays registered while another tab is selected,
            // so a drop cannot wait for the next activation to recover.
            // Clear in-flight loads and cached rows now; reconnect reloads them.
            noteExecutionsDisconnected()
            scheduleConnectionLostBannerCheck()
        case .workInvalidated(let topic, let productId, let itemIDs, let invalidationClass, let reason):
            // Stored token usage changed: the usage window decides when to re-read.
            if topic == "token.usage" {
                tokenUsage.invalidations &+= 1
                break
            }
            if (productId == nil || productId == currentSelectedProductID), !CommentEngineBridge.isCommentTopic(topic),
               invalidationClass == .structural || doneHistoryShows(anyOf: itemIDs) {
                refreshDoneHistory()
            }
            commentBridge.handleProposalRevisionInvalidation(itemIDs: itemIDs)
            executionLabelsInvalidatedHandler?()
            if CommentEngineBridge.isCommentTopic(topic) {
                // A comment row on an open viewer's artifact changed elsewhere;
                // the bridge reloads the bound layer(s). Invalidation-not-patch.
                commentBridge.handleCommentInvalidation(topic: topic)
            }
            if topic == "work.products" {
                requestProductList()
            }
            if (reason?.hasPrefix("gatekeeper") == true)
                || (invalidationClass == .structural && (isGatekeeperDigestWindowVisible || gatekeeperDigest.events.contains { $0.event.state.isActive })) {
                scheduleGatekeeperDigestRefresh()
            }
            // Nothing is fetched here: the push joins its product's pending
            // burst, which re-reads the board, its side lists, the
            // background-work snapshot and — outside the work-tree snapshot,
            // so a spawned worker's persisted launch tuple appears live —
            // the execution history of the invalidated items that a card
            // popover or transcript viewer is showing.
            let onBoard = currentSelectedProductID.map {
                topic == workTopic(forProductID: $0) || productId == $0
            } ?? false
            scheduleInvalidationRefetch(
                productID: onBoard ? currentSelectedProductID : productId,
                itemIDs: itemIDs,
                invalidationClass: invalidationClass
            )
        case .workRuntimePatch(let productId, let cards, let absent, let isComplete, let requestID, let revision):
            if receiveRevealRuntimePatch(productID: productId, cards: cards, absent: absent, requestID: requestID, revision: revision, isComplete: isComplete) {
                return
            }
            if liveWorkerStates.finishPRCheck(requestID: requestID) {
                handleDirectRuntimePatch(productID: productId, cards: cards, absent: absent, isComplete: isComplete, revision: revision)
                return
            }
            handleWorkRuntimePatch(productID: productId, cards: cards, absent: absent, isComplete: isComplete, requestID: requestID, revision: revision)
        case .productsList(let products):
            noteProductListReceived()
            selectionHistory.pruneProducts(validIDs: Set(products.filter { $0.status != "archived" }.map(\.id)))
            // `products` invalidates the derived board caches on assignment.
            // Repeated reads often return the same list, so publish only an
            // actual change instead of rebuilding every board column.
            let sortedProducts = products.sorted(by: { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending })
            if self.products != sortedProducts { self.products = sortedProducts }
            let activeIDs = Set(activeProducts.map(\.id))
            if let selectedWorkProductID,
               !activeIDs.contains(selectedWorkProductID) {
                let archivedName = self.products.first(where: { $0.id == selectedWorkProductID })?.name
                self.selectedWorkProductID = nil
                self.selectedProjectFilterIDs = []
                self.selectedWorkCardID = nil
                persistSelectedProductID(nil)
                persistProjectFilterIDs()
                if let archivedName {
                    workErrorMessage = "Product \"\(archivedName)\" was archived elsewhere; switching to the next active product."
                }
            }
            if currentSelectedProductID == nil, let first = activeProducts.first {
                self.selectedWorkProductID = first.id
                persistSelectedProductID(first.id)
                updateDoneHistoryRequirement()
                engine.sendGetWorkTree(productId: first.id, flow: .coldStart)
            }
            refreshWorkSubscriptions()
        case .projectsList(let productId, let projects):
            selectionHistory.pruneProjects(productID: productId, validIDs: Set(projects.filter { $0.status != "archived" }.map(\.id)))
            // Same rule as `applyWorkTree`: an unchanged slice must not drop
            // the board caches or republish to the mounted columns.
            let sortedProjects = projects.sorted(by: projectSort)
            if projectsByProductID[productId] != sortedProjects {
                projectsByProductID[productId] = sortedProjects
            }
        case .workTree(let product, let projects, let tasks, let chores, let taskRuntimes, let dependencies, let ideas, let attentionItems, let attentionGroups, let attentionMembers, let plannerRuns, let requestID, let revision, let doneMetadata):
            if let urls = doneMetadata.repositoryURLs {
                repositoryHistoryByProductID[product.id] = urls
                return
            }
            guard acceptWorkTree(productID: product.id, requestID: requestID, revision: revision) else { return }
            guard acceptDoneSelection(doneMetadata, productID: product.id) else { return }
            let rows = preservingNewerRows(
                TreeRows(product: product, projects: projects, tasks: tasks, chores: chores, runtimes: taskRuntimes),
                revision: revision)
            let (product, projects, tasks, chores, taskRuntimes) =
                (rows.product, rows.projects, rows.tasks, rows.chores, rows.runtimes)
            refreshAutomationProvenance(for: tasks + chores, productID: product.id)
            if doneMetadata.countsOnly,
               let base = doneMetadata.deltaBaseSequence,
               appliedWorkTreeSequenceByProductID[product.id] != base {
                if product.id == currentSelectedProductID {
                    engine.sendGetWorkTree(productId: product.id, flow: .itemRefetch, delta: false)
                }
                return
            }
            if let sequence = doneMetadata.deltaSequence {
                appliedWorkTreeSequenceByProductID[product.id] = sequence
            } else {
                appliedWorkTreeSequenceByProductID.removeValue(forKey: product.id)
            }
            updateBoardLoad { $0.noteSnapshot(product.id) }
            let doneReferenceChanges = applyDoneMetadata(doneMetadata, productID: product.id)
            let changedItemIDs = doneReferenceChanges.map { (doneMetadata.changedItemIDs ?? []).union($0) }
                ?? doneMetadata.changedItemIDs
            clearWorkErrorAfterUpdate()
            if doneMetadata.countsOnly {
                if let doneReferenceChanges {
                    finishKeyedCardRefresh(beginKeyedCardRefresh(productID: product.id, changedIDs: doneReferenceChanges))
                }
                finishDoneRevealLoad(productID: product.id)
                finishPendingDoneReveal(productID: product.id)
                drainRuntimePatchesAfterWorkTree(productID: product.id)
                return
            }
            applyWorkTree(
                product: product,
                projects: projects,
                tasks: tasks,
                chores: chores,
                taskRuntimes: taskRuntimes,
                dependencies: dependencies,
                ideas: ideas,
                attentionItems: attentionItems,
                attentionGroups: attentionGroups,
                attentionMembers: attentionMembers,
                plannerRuns: plannerRuns,
                requestID: requestID,
                changedItemIDs: changedItemIDs
            )
            drainRuntimePatchesAfterWorkTree(productID: product.id)
        case .boardPopulationProgress(let productId, let phase, let stage, let elapsedMs, let items, _):
            // `done` follows the snapshot frame, so only the stages describe a wait.
            guard phase != "done" else { break }
            updateBoardLoad {
                $0.noteProgress(productId, BoardLoadProgress(stage: stage, engineElapsedMs: elapsedMs, items: items), started: phase == "started")
            }
        case .workItemCreated(let item):
            handleCreatedWorkItem(item)
        case .workItemsCreated(let items):
            handleCreatedWorkItemsBatch(items)
        case .workItemUpdated(let item, let revision):
            noteBoardRevision(revision, item: item)
            executionLabelsInvalidatedHandler?()
            handleUpdatedWorkItem(item)
        case .projectTasksReordered(let projectId, _, let requestId):
            settleReorderSuccess(requestId: requestId)
            if let productID = project(withID: projectId)?.productID {
                scheduleWorkTreeRefetch(productID: productID, flow: .itemRefetch)
            }
        case .workItemDeleted(let id):
            executionLabelsInvalidatedHandler?()
            let deletedTask = task(withID: id)
            if selectedTask?.id == id {
                selectedWorkCardID = nil
            }
            doneHistory.tasks.removeAll { $0.id == id || $0.navigator?.rootTaskId == id }
            doneHistory.rootIDs.removeAll { $0 == id }
            retainedDoneHistoryFamily = retainedDoneHistoryFamily.filter {
                $0.key != id && $0.value.navigator?.rootTaskId != id
            }
            doneHistoryRuntimes.removeValue(forKey: id)
            doneHistory.refreshPending = true
            invalidateWorkCache(.boardLayout)
            if let productID = deletedTask?.productID ?? currentSelectedProductID {
                boardReadFences[productID]?.deletedRowIDs.insert(id)
                scheduleWorkTreeRefetch(productID: productID, flow: .itemRefetch)
            }
        case .prReviewTriggered(let workItemId, _, _, let requestId):
            settlePrReviewTriggered(workItemId: workItemId, requestId: requestId)
        case .operatorQuestionError(let message, let requestId):
            handleOperatorQuestionError(message: message, requestId: requestId)
        case .boardReadFailed(let requestId):
            failBoardRead(requestID: requestId)
        case .workItemRefused(let id, let code, let message, let suggestedAction, let requestId):
            handleWorkItemRefused(id: id, code: code, message: message, suggestedAction: suggestedAction, requestId: requestId)
        case .doneHistoryPage(let page, let requestID):
            receiveDoneHistory(page, requestID: requestID)
        case .workRepositoryURLs(let productID, let urls):
            repositoryHistoryByProductID[productID] = urls
            repositoryHistoryRequestedAt.removeValue(forKey: productID)
        case .workError(let message, let requestId):
            if receiveDoneHistoryError(message, requestID: requestId) { return }
            if receiveRevealLookupError(message, requestID: requestId) { return }
            if let requestId, let name = flagCleanupRequests.removeValue(forKey: requestId) {
                flagCleanupFilingRequestIDs.remove(requestId)
                flagCleanupErrors[name] = message
                return
            }
            if settleProductListError(message: message, requestId: requestId) { return }
            if commentBridge.settleReviseDocError(message: message, requestId: requestId) { return }
            if settleGrantCiFixWorkError(message: message, requestId: requestId) { return }
            if settleStartAIReviewWorkError(message: message, requestId: requestId) { return }
            if liveWorkerStates.finishCheck(requestID: requestId, error: message) { return }
            if liveWorkerStates.finishPRCheck(requestID: requestId, error: message) { return }
            if settleMergeRequestError(message: message, requestID: requestId) { return }
            if let requestId, reviewGuideOpenRequests.remove(requestId) != nil {
                appendSystemMessage("Review guide open: \(message)")
                return
            }
            if let requestId, let taskID = reviewGuideRequests[requestId] {
                failReviewGuideRequests(message: message, taskID: taskID)
                return
            }
            if coordinatorChat.handleRequestError(message, requestId: requestId) { return }
            if workerConversations.handleRequestError(message, requestId: requestId) { return }
            if settleProducedTaskRevealError(message: message, requestId: requestId) { return }
            if settleRevealWorkError(message: message, requestId: requestId) { return }
            if settleGatekeeperRequestError(message: message, requestId: requestId) { return }
            if receiveWorkItemHistoryError(message: message, requestId: requestId) { return }
            if receiveActivityFeedError(message: message, requestId: requestId) { return }
            if receiveTokenUsageError(message: message, requestId: requestId) { return }
            #if canImport(DiffModel)
            if prDiffs.contents.fail(message, requestID: requestId) { return }
            #endif
            if prDiffs.fail(message: message, requestID: requestId) { return }
            if navigatorReviewGuides.fail(message: message, requestID: requestId) { return }
            failBoardRead(requestID: requestId)
            if settleOffsiteBackupError(message, requestID: requestId) { return }
            if settleStringSettingWorkError(message: message, requestId: requestId) { return }
            if settleIntSettingWorkError(message: message, requestId: requestId) { return }
            if settleDriverTrafficLevelWorkError(message: message, requestId: requestId) { return }
            settleReviewDriversWorkError(requestId: requestId)
            // An error carrying the answer's own request id is not ambiguous:
            // settle it onto that card without blaming any other request.
            if settleOperatorAnswerWorkError(message: message, requestId: requestId) { return }
            if settleAttentionWorkError(message: message, requestId: requestId) { return }
            // Likewise a refused project archive: the row drops its pending
            // mark and the message surfaces, with no other state touched.
            if settleArchiveWorkError(message: message, requestId: requestId) { return }
            // A refused Move Up/Down reorder carries its own request id:
            // show the reason on the card that was moved.
            if settleReorderWorkError(message: message, requestId: requestId) { return }
            // Errors can overtake a move's confirmation, so a drag is only
            // bounced by the error that answers its own request.
            if settleBoardMoveWorkError(message: message, requestId: requestId) { return }
            // A refused comment reclassification carries its request id too:
            // the picker that sent it reverts and shows the reason inline.
            if commentBridge.settleIntentRefusal(message: message, requestId: requestId) { return }
            if commentBridge.settleReviseDocError(message: message, requestId: requestId) { return }
            abandonBackgroundWorkRequest(requestId: requestId)
            // Legacy list_executions/list_attachments guards do not retain
            // request IDs, so they cannot match the error's envelope ID.
            // `hasOtherTrackedAppRequestInFlight` checks every
            // other in-flight guard this same handler already reacts to
            // (merge, review terminal, planner action, kanban move, engine
            // attempt detail, …), captured BEFORE any of them are cleared
            // below: when one is also outstanding, this WorkError is at
            // least as likely to belong to it as to a transcript/attachment
            // load, so painting "Couldn't Load Screenshots" with its
            // message would misattribute someone else's failure. In that
            // ambiguous case, record a neutral retry-able failure and clear
            // the in-flight sets, so the viewer does not spin forever. Only
            // when no other tracked request is outstanding (the common
            // case: one viewer window open, nothing else in flight) do we
            // attribute the error to the waiting viewer(s).
            let otherRequestInFlight = hasOtherTrackedAppRequestInFlight()
            // Unattributable errors clear every pending archive rather than
            // risk a row stuck on "Archiving…" for a reply that never comes.
            if requestId == nil {
                settleAllArchiveRequests()
            }
            if let attemptID = engineAttemptDetailRequestID {
                engineAttemptDetailErrors[attemptID] = message
                engineAttemptDetailRequestID = nil
            }
            let viewerLoadFailure = otherRequestInFlight ? "Loading failed. Retry?" : message
            for taskId in executionsInFlightTaskIDs {
                executionsLoadFailureByTaskID[taskId] = viewerLoadFailure
            }
            executionsInFlightTaskIDs.removeAll()
            for taskId in attachmentsInFlightTaskIDs {
                attachmentsLoadFailureByTaskID[taskId] = viewerLoadFailure
            }
            attachmentsInFlightTaskIDs.removeAll()
            // Allow the user to retry any in-flight review terminal or
            // merge-when-ready request that failed.
            if case .loading = editorialEvaluationState {
                editorialEvaluationState = .failed(message)
            }
            openingReviewTerminalIDs.removeAll()
            openingLiveWorkspaceTerminalIDs.removeAll()
            if requestId == nil { failOutstandingMergeRequests(message: message) }
            // Mirror the disconnect path, but only when this WorkError is
            // the in-flight `get_review_guide_content` envelope — the
            // generic reply's message is otherwise as likely to belong to
            // a merge/CI failure as to the guide fetch, and painting it
            // into the markdown window would misattribute it.
            failLoadingReviewGuideViewerIfRequestMatches(message: message, requestId: requestId)
            if requestId == nil {
                failReviewGuideRequests(message: message, surfaceOffReviewBanner: false)
            }
            plannerActionInFlightProjectIDs.removeAll()
            deferredScopeActionInFlightIDs.removeAll()
            reviewTerminalVM.fail(message, requestID: requestId)
            // With no request id the error may belong to an in-flight kanban
            // move: bounce the card(s) back and show the notice inline on the
            // card. An error for another request leaves them alone. Parked
            // drags are not bounced, so with nothing eligible the error is
            // still surfaced — on the passive `WorkNoticeBanner`, never a
            // modal.
            if requestId != nil || !bounceBackOptimisticMoves(message: message) {
                workErrorMessage = message
                preserveWorkErrorAcrossUpdates = requestId != nil
            }
        case .transportError(let message):
            // Transport errors fire continuously while the engine is
            // unreachable (every reconnect attempt re-emits one). The
            // debounced banner (`showConnectionLostBanner`) is the
            // user-facing signal; never a modal.
            appendSystemMessage(message)
        case .retriedActionsStatus(let message):
            if let message {
                uncertainActionMessages.append(message)
                uncertainActionNotice = uncertainActionMessages.joined(separator: "\n")
                bounceUnparkedDrags(message: nil)
            }
            retryingDisconnectedActions = false
            if engine.hasRoomForDisconnectedActions() { unsavedActionNotice = nil }
            refreshUnsentActions()
            showDisconnectedActionNotice()
        case .notConnected(let requestKind):
            if requestKind == "grant_ci_fix_attempt" {
                failPendingGrantCiFixAttempts(message: "Not connected to the engine; the extra CI-fix attempt was not sent.")
            }
            if requestKind == "trigger_pr_review" {
                failPendingStartAIReviewRequests(message: "Not connected to the engine; the start-review request was not sent.")
            }
            if requestKind == "merge_when_ready" {
                failOutstandingMergeRequests(message: "This PR’s merge request could not be sent; reconnect to Boss and try again.")
            }
            if requestKind == "recreate_coordinator" {
                if engine.hasUnsentAction(kind: requestKind) {
                    coordinatorResetWaiting = false
                } else {
                    clearCoordinatorReset()
                }
            }
            if requestKind == "update_work_item" {
                settleAllArchiveRequests()
            }
            // Only the drag's own requests may clear admission/optimistic state.
            if requestKind == "evaluate_dispatch_admission" || requestKind == "move_work_item_on_board" {
                bounceUnparkedDrags(message: "Lost connection to the engine; this move was not sent.")
            }
            // Only kinds retained for Retry earn the "your actions are saved" notice.
            if refreshUnsentActions() { showDisconnectedActionNotice() }
            let connectionMessage = requestKind == "merge_when_ready"
                ? "This PR’s merge request could not be sent; reconnect to Boss and try again."
                : "Not connected to the engine; \(requestKind) was not sent."
            appendSystemMessage(connectionMessage, alwaysShow: true)
        case .actionNotSaved(let requestKind):
            showActionNotSaved(requestKind: EngineClient.describeAction(kind: requestKind))
        case .workItemUpdateDecodeFailed(let message, let requestId):
            // The reply a pending archive was waiting on arrived undecodable;
            // it is the only reply that request gets, so settle it here.
            if settleArchiveWorkError(message: message, requestId: requestId) { return }
            handle(.error(message: message))
        case .revisionRefused(let message, let parentTaskID):
            settleRevisionRefused(message: message, parentTaskID: parentTaskID)
        case .dispatchAdmissionDecodeFailed(let message, let taskID):
            // An undecodable `dispatch_admission_evaluated` reply would
            // otherwise leave its card optimistically rendered in Doing
            // forever. Bounce back exactly that card, as a hard-blocker
            // refusal would. If the client could not say which card the reply
            // answered, fall back to the cards with an admission check in
            // flight — never to unrelated optimistic moves.
            let affected = taskID.map { [$0] } ?? pendingDragAdmissionChecks.keys.sorted()
            if affected.isEmpty { handle(.error(message: message)); return }
            for id in affected { bounceBackAdmissionCheck(taskID: id, message: message) }
        case .error(let message, let requestId):
            if settleProductListError(message: message, requestId: requestId) { return }
            if commentBridge.settleReviseDocError(message: message, requestId: requestId) { return }
            if settleGrantCiFixWorkError(message: message, requestId: requestId) { return }
            if let requestId { reviewTerminalVM.fail(message, requestID: requestId) }
            if liveWorkerStates.finishCheck(requestID: requestId, error: message) { return }
            if liveWorkerStates.finishPRCheck(requestID: requestId, error: message) { return }
            if let requestId, let taskID = reviewGuideRequests[requestId] {
                failReviewGuideRequests(message: message, taskID: taskID)
                return
            }
            if coordinatorChat.handleRequestError(message, requestId: requestId) { return }
            if workerConversations.handleRequestError(message, requestId: requestId) { return }
            if settleProducedTaskRevealError(message: message, requestId: requestId) { return }
            if settleRevealWorkError(message: message, requestId: requestId) { return }
            if settleGatekeeperRequestError(message: message, requestId: requestId) { return }
            if receiveWorkItemHistoryError(message: message, requestId: requestId) { return }
            if receiveActivityFeedError(message: message, requestId: requestId) { return }
            if receiveTokenUsageError(message: message, requestId: requestId) { return }
            #if canImport(DiffModel)
            if prDiffs.contents.fail(message, requestID: requestId) { return }
            #endif
            if prDiffs.fail(message: message, requestID: requestId) { return }
            if navigatorReviewGuides.fail(message: message, requestID: requestId) { return }
            failBoardRead(requestID: requestId)
            if let requestId,
               let pending = pendingDragAdmissionChecks.values.first(where: { $0.requestID == requestId }),
               !engine.unsentDragTaskIDs().contains(pending.taskID) {
                engine.finishAdmissionRetry(taskID: pending.taskID)
                pendingDragAdmissionChecks[pending.taskID] = nil
                bounceBackOptimisticMoves(message: message, only: [pending.taskID])
                return
            }
            if handleCoordinatorResetError(message) { return }
            workErrorMessage = message
        case .workerLiveStatesList(let states, let doingSections, let queuedDispatch, let requestID):
            guard WorkerLiveState.hasUniqueIds(states) else { return }
            liveWorkerStates.update(states: states)
            liveWorkerStates.finishCheck(requestID: requestID)
            if doingSectionsByID != doingSections {
                boardDiagnostics.recordInvalidation(keys: "doing", source: "workerLiveStatesList.doingSections",
                    affectsLayout: true, columns: [.doing])
                cachedBoardLayout = nil
                cachedSectionsByColumn[.doing] = nil
                cachedNavigatorSnapshot = nil
                doingSectionsByID = doingSections
            }
            if queuedDispatchByID != queuedDispatch {
                boardDiagnostics.recordInvalidation(keys: "doing", source: "workerLiveStatesList.queuedDispatch",
                    affectsLayout: true, columns: [.doing])
                cachedBoardLayout = nil
                cachedSectionsByColumn[.doing] = nil
                cachedNavigatorSnapshot = nil
                queuedDispatchByID = queuedDispatch
            }
        case .featureFlagsList(let flags, let experiments):
            let previousHistoryFlag = pagedDoneHistoryEnabled
            featureFlags = flags
            MergeClickLedger.shared.setRecordingEnabled(
                flags.first(where: { $0.name == MergeClickLedger.flagName })?.enabled ?? true
            )
            featureFlagExperiments = experiments
            if previousHistoryFlag != pagedDoneHistoryEnabled {
                clearDoneHistoryState()
                doneHistoryContextChanged()
            }
            reconcilePendingMergeRequests()
        case .featureFlagCleanup(let preview, let requestId):
            settleFlagCleanupReply(preview, requestId: requestId)
        case .featureFlagSet(let name, let enabled):
            // Patch the cached snapshot so the toggle commits without
            // a second round-trip. The engine has already persisted
            // the value at this point — the patch is a UI mirror.
            if let idx = featureFlags.firstIndex(where: { $0.name == name }) {
                let prior = featureFlags[idx]
                let valueChanged = enabled != prior.enabled
                featureFlags[idx] = FeatureFlag(
                    name: prior.name,
                    description: prior.description,
                    category: prior.category,
                    defaultEnabled: prior.defaultEnabled,
                    enabled: enabled,
                    capabilityPresent: prior.capabilityPresent,
                    stateSinceEpochS: valueChanged ? Int64(Date().timeIntervalSince1970) : prior.stateSinceEpochS,
                    stateSinceExact: valueChanged ? true : prior.stateSinceExact
                )
            }
            // Lane holds depend on the whole flag set; re-list so a
            // "held by …" badge is current after this toggle.
            refreshFeatureFlags()
            reconcilePendingMergeRequests()
            if name == "paged_done_history" {
                clearDoneHistoryState()
                doneHistoryContextChanged()
            }
            if name == "current_conditions_feed" {
                refreshEngineHealth()
            }
            if name == "background_coordinator", let snapshot = coordinatorsConfig {
                let priorBg = snapshot.background
                let updatedBg = CoordinatorConfigStatus(
                    model: priorBg.model,
                    effort: priorBg.effort,
                    configuredModel: priorBg.configuredModel,
                    envOverrideVar: priorBg.envOverrideVar,
                    envOverrideValue: priorBg.envOverrideValue,
                    running: priorBg.running,
                    runningModel: priorBg.runningModel,
                    runningEffort: priorBg.runningEffort,
                    restartPending: priorBg.restartPending,
                    busy: priorBg.busy,
                    enabled: enabled
                )
                coordinatorsConfig = CoordinatorsConfigSnapshot(
                    interactive: snapshot.interactive,
                    background: updatedBg
                )
            }
        case .engineHealthResult(let apiKeyPresent, let issues, let conditions, let conditionsEnabled):
            engineAnthropicApiKeyPresent = apiKeyPresent
            engineHealthIssues = issues
            engineConditions = conditions
            engineConditionsEnabled = conditionsEnabled
        case .driverTrafficSplitResult(let split, let routing, let levels, let requestId):
            applyDriverTrafficSplitResult(split: split, routing: routing, levels: levels, requestId: requestId)
        case .codexSolPercentage(let percentage):
            codexSolPercentage = percentage
        case .reviewDriversResult(let current, let eligible):
            reviewDrivers = current
            confirmedReviewDrivers = current
            eligibleReviewDrivers = eligible
            pendingReviewDriversRequestId = nil
        case .driverQuotaUsageResult(let snapshot):
            driverQuota = snapshot
            // The engine lists the drivers still being probed. The in-flight
            // state (spinner, "Checking…", disabled Refresh) lasts until that
            // list is empty: the immediate reply to an accepted refresh names
            // every driver, each pushed partial drops the ones that landed,
            // and a cached read or declined refresh arrives already empty.
            isRefreshingDriverQuota = !snapshot.pendingDrivers.isEmpty
        case .trunkStatus(let configured, let source, let queueCheck, let note):
            trunkTokenConfigured = configured
            trunkTokenSource = source
            trunkTokenQueueCheck = queueCheck
            trunkTokenNote = note
        case .enginePoolConfig(let workerSlots, let automationSlots, let reviewSlots, let coordinatorModel, let coordinatorEffort, let coordinators):
            coordinatorModelConfigured(coordinatorModel, effort: coordinatorEffort, coordinators: coordinators)
            panePoolConfigHandler?(workerSlots, automationSlots, reviewSlots, coordinatorModel)
        case .settingsList(let settings, let stringSettings, let intSettings, let coordinators):
            engineSettings = settings
            engineStringSettings = stringSettings
            engineIntSettings = intSettings
            if let coordinators {
                applyCoordinatorsConfigSnapshot(coordinators)
            }
        case .offsiteBackupSettings(let settings, let requestId):
            receiveOffsiteBackup(settings, requestID: requestId)
        case .settingSet(let key, let enabled, let value, let intValue, let coordinators, let requestId):
            if let intValue {
                receiveIntSettingSet(key: key, value: intValue, coordinators: coordinators, requestId: requestId)
            } else if let value {
                receiveStringSettingSet(key: key, value: value, coordinators: coordinators, requestId: requestId)
            } else {
                if let idx = engineSettings.firstIndex(where: { $0.key == key }) {
                    let prior = engineSettings[idx]
                    engineSettings[idx] = EngineSetting(
                        key: prior.key,
                        description: prior.description,
                        defaultEnabled: prior.defaultEnabled,
                        enabled: enabled
                    )
                }
                if let coordinators {
                    applyCoordinatorsConfigSnapshot(coordinators)
                }
            }
        case .hostsList(let hosts):
            registeredHosts = hosts
        case .hostResult(let host):
            if let idx = registeredHosts.firstIndex(where: { $0.hostId == host.hostId }) {
                registeredHosts[idx] = host
            } else {
                registeredHosts.append(host)
            }
        case .hostUpdated(let host):
            if let idx = registeredHosts.firstIndex(where: { $0.hostId == host.hostId }) {
                registeredHosts[idx] = host
            }
        case .hostRemoved(let id):
            registeredHosts.removeAll { $0.hostId == id }
        case .metricsListLiveResult(let entries):
            engineMetrics = entries
        case .tokenUsageRows(let report, let requestId):
            receiveTokenUsageRows(report, requestId: requestId)
        case .tokenUsageSeries(let report, let requestId):
            receiveTokenUsageSeries(report, requestId: requestId)
        case .tokenUsageStageBreakdown(let report, let requestId):
            _ = tokenUsageStageBreakdown.receive(report, requestId: requestId)
        case .experimentOutcomesReport(let report, let requestId):
            receiveExperimentOutcomes(report, requestId: requestId)
        case .reviewYieldReport(let report, let requestId):
            _ = reviewYield.receive(report, requestId: requestId)
        case .findingDispositionReport(let report, let requestId):
            _ = findingRejections.receive(report, requestId: requestId)
        case .solComparisonReport(let report, let requestId):
            receiveSolComparison(report, requestId: requestId)
        case .topCostConsumers(let report, let requestId):
            receiveTopCostConsumers(report, requestId: requestId)
        case .workItemCostReport(let report, let requestId):
            receiveWorkItemCost(report, requestId: requestId)
        case .routeDecisions(let decisions, let requestId):
            receiveRouteDecisions(decisions, requestId: requestId)
        case .routerState(let report, let requestId):
            receiveRouterState(report, requestId: requestId)
        case .executionRouteDecisions(let executionId, let decisions, let requestId):
            receiveExecutionRouteDecisions(executionId: executionId, decisions: decisions, requestId: requestId)
        case .activityFeed(let page, let requestId):
            receiveActivityFeed(page, requestId: requestId)
        case .workItemHistory(let history, let requestId):
            receiveWorkItemHistory(history, requestId: requestId)
        case .projectDesignDocResolved(let output):
            applyResolvedProjectDesignDoc(output)
        case .executionLabelsResolved(let labels):
            executionLabelsHandler?(labels)
        case .dispatchAdmissionEvaluated(let admission):
            handleDispatchAdmissionEvaluated(admission)
        case .productDesignDocsList(let productID, let state):
            applyProductDesignDocsList(productID: productID, state: state)
        case .productDesignDocContent(let ref, let content):
            applyProductDesignDocContent(ref: ref, content: content)
        case .reviewGuideFindings(_, let seriesId, let findings):
            if let findings {
                reviewGuideFindingsBySeriesID[seriesId] = findings
            } else {
                reviewGuideFindingsBySeriesID.removeValue(forKey: seriesId)
            }
        case .reviewGuideContent(let versionId, let content, let requestId):
            navigatorReviewGuides.receive(versionID: versionId, content: content, requestID: requestId)
            if let requestId, requestId == pendingReviewGuideRequestId {
                applyReviewGuideContent(versionId: versionId, content: content, requestId: requestId)
            }
        case .reviewGuideRetryQueued(let rootTaskId, _, _, let requestId):
            if let requestId, reviewGuideOpenRequests.remove(requestId) != nil {
                clearReviewGuideRequestError(for: rootTaskId)
                return
            }
            applyReviewGuideRetryQueued(rootTaskId: rootTaskId)
        case .reviewGuideGenerationRefused(let rootTaskId, _, let message, let requestId):
            if let requestId, reviewGuideOpenRequests.remove(requestId) != nil {
                appendSystemMessage("Review guide open: \(message)")
                return
            }
            failReviewGuideRequests(message: message, taskID: rootTaskId)
        case .conflictResolutionsList(let attempts):
            conflictResolutions = attempts.map(\.listEntry)
        case .conflictResolutionStarted(_, _, _, _, let attempt),
             .conflictResolutionFailed(_, _, _, _, _, let attempt),
             .conflictResolutionAbandoned(_, _, _, _, _, let attempt),
             .conflictResolutionSucceeded(_, _, _, _, let attempt):
            if let attempt { applyRemediationPush(attempt) }
        case .ciRemediationsList(let attempts):
            ciRemediations = attempts.map(\.listEntry)
            reconcileCIFailureBadges(from:
                tasksByProjectID.values.flatMap { $0 }
                + choresByProductID.values.flatMap { $0 }
                + productLevelTasksByProductID.values.flatMap { $0 }
                + productLevelRevisionsByProductID.values.flatMap { $0 })
            // Reconcile both PR-card chips against the row list, which is
            // freshest-first (`created_at DESC, id DESC`) — so the first
            // row seen per PR is that PR's latest attempt:
            //  - latest non-terminal (pending/running): mark the failure
            //    chip `in_flight` if none exists yet, and drop any stale
            //    "ci auto-fixed" chip — a fresh attempt means the prior
            //    auto-fix claim no longer holds even if the
            //    `ciRemediationStarted` push that would normally clear it
            //    was missed (the push is the only other writer of
            //    `recentlyClearedCIPRs`, so a dropped push stranded the
            //    badge for up to the full freshness window).
            //  - latest succeeded: the attempt that was fixing this PR is
            //    done, so an `in_flight` failure chip is now stale even if
            //    the `ciRemediationSucceeded` push that would normally
            //    clear it was missed — drop it here so the chip can't
            //    outlive the condition it represents. If still fresh,
            //    (re)stamp the "ci auto-fixed" chip using the engine's own
            //    timestamp rather than local observation time, so this same
            //    missed push self-heals the auto-fixed badge too.
            // Exhausted chips are sticky until the user clears them via
            // retry — they are not derivable from the row list alone (the
            // engine tracks them via `task_blocked_signals`), so we leave
            // pre-existing exhausted chips alone. Terminal failed/abandoned
            // attempts are not handled here: the push path
            // (`reconcileRemediationBadge`) applies the engine's `card_state`,
            // which is derived from the same signals as the open-PR snapshot.
            var seenPRs = Set<String>()
            for row in attempts {
                guard seenPRs.insert(row.prURL).inserted else { continue }
                switch row.status {
                case "pending", "running":
                    if ciFailureBadges[row.prURL] == nil {
                        ciFailureBadges[row.prURL] = CiFailureBadge(
                            state: .inFlight,
                            attemptsUsed: 0,
                            budget: 0,
                        )
                    }
                    recentlyClearedCIPRs.removeValue(forKey: row.prURL)
                case "succeeded":
                    // Skip only the sticky `.exhausted` state so any future
                    // non-sticky `CiFailureBadge.State` case defaults to
                    // clearable here, rather than silently stranding it.
                    if ciFailureBadges[row.prURL]?.state != .exhausted {
                        ciFailureBadges.removeValue(forKey: row.prURL)
                    }
                    if let observedAt = AutomationTime.parse(row.finishedAt ?? row.createdAt),
                       Date().timeIntervalSince(observedAt) < badgeFreshnessWindow {
                        recentlyClearedCIPRs[row.prURL] = observedAt
                    }
                default:
                    break
                }
            }
        case .engineAttemptsList(let attempts, let backgroundWork, let requestId):
            applyEngineAttemptsList(
                attempts: attempts,
                backgroundWork: backgroundWork,
                requestId: requestId
            )
        case .conflictResolution(let attempt):
            engineAttemptDetails[attempt.id] = .conflictResolution(attempt)
            engineAttemptDetailErrors.removeValue(forKey: attempt.id)
            if engineAttemptDetailRequestID == attempt.id {
                engineAttemptDetailRequestID = nil
            }
        case .ciRemediation(let attempt):
            engineAttemptDetails[attempt.id] = .ciRemediation(attempt)
            engineAttemptDetailErrors.removeValue(forKey: attempt.id)
            if engineAttemptDetailRequestID == attempt.id {
                engineAttemptDetailRequestID = nil
            }
        case .ciRemediationStarted(_, _, _, let prURL, _, let attempt):
            if let attempt { applyRemediationPush(attempt); break }
            // A fresh CI attempt was created (detect path or `retry`).
            // The card stays in `blocked: ci_failure` — the in-flight
            // chip lives until the next probe either reports clean or
            // hits the budget. We don't know used/budget here; the
            // exhausted arm carries those. Show a stub chip with
            // (0, 0) so the card surfaces the in-flight state until
            // the next list refresh fills in real numbers.
            // A new failure makes any prior "ci auto-fixed" claim stale:
            // if the auto-fix didn't stick, the badge is misleading.
            recentlyClearedCIPRs.removeValue(forKey: prURL)
            if ciFailureBadges[prURL] == nil {
                ciFailureBadges[prURL] = CiFailureBadge(state: .inFlight, attemptsUsed: 0, budget: 0)
            } else if var existing = ciFailureBadges[prURL] {
                existing.state = .inFlight
                existing.clearGrantPending()
                ciFailureBadges[prURL] = existing
            }
        case .ciRemediationSucceeded(_, _, _, let prURL, let attempt):
            if let attempt { applyRemediationPush(attempt); break }
            // Engine observed CI back at clean and retired the attempt.
            // Drop the failure chip and stamp the "✅ ci auto-fixed"
            // chip for the next 24h (per design Q11).
            ciFailureBadges.removeValue(forKey: prURL)
            recentlyClearedCIPRs[prURL] = Date()
        case .ciFailureCleared(_, _, let prURL, let attempt):
            // Engine cleared the CI failure without an auto-fix succeeding.
            // Take its row for the PR's newest attempt first: a board
            // refresh re-derives the chip from that row, so a copy still
            // marked running would bring "ci failing" straight back.
            // Clear the failure badge only — do NOT set the auto-fixed badge
            // because the clearance was not driven by an auto-fix.
            if let attempt { storeRemediationRow(attempt) }
            ciFailureBadges.removeValue(forKey: prURL)
        case .ciRemediationFailed(_, _, _, _, _, let attempt),
             .ciRemediationAbandoned(_, _, _, _, _, let attempt):
            if let attempt { applyRemediationPush(attempt) }
        case .ciRemediationExhausted(_, _, let prURL, let used, let budget):
            // Budget exhausted means CI is still failing and auto-fix
            // cannot help further. Any prior "ci auto-fixed" claim is now
            // stale.
            recentlyClearedCIPRs.removeValue(forKey: prURL)
            var exhausted = CiFailureBadge(state: .exhausted, attemptsUsed: used, budget: budget)
            if let prior = ciFailureBadges[prURL] {
                exhausted.grantWorkItemID = prior.grantWorkItemID
                exhausted.grantError = prior.grantError
            }
            ciFailureBadges[prURL] = exhausted
        case .attentionItemsForWorkItemList(let workItemID, let items):
            attentionItemsByWorkItemID[workItemID] = items
        case .attentionItemCreated, .attentionItemUpdated, .attentionItemConverted, .deferredScopeAttentionsList:
            handleDeferredScopeEvent(event)
        case .plannerRunsList(let projectID, let runs):
            plannerRunsByProjectID[projectID] = runs
        case .releaseProjectResult(let projectID, _, _):
            handlePlannerActionResult(projectID: projectID)
        case .unpopulateProjectResult(let projectID, _, _, _):
            handlePlannerActionResult(projectID: projectID)
        case .attentionGroupsList(let productID, let groups, let members):
            applyAttentionGroupsList(productID: productID, groups: groups, members: members)
        case .attentionGroupResult(let group, let members):
            applyAttentionGroupSnapshot(group, members: members)
        case .attentionCreated(let attention, let group):
            withSuppressedSelectedProductAttentionRefresh {
                upsertAttentionGroup(group)
                upsertAttentionMember(attention)
            }
            refreshSelectedProductAttentionCaches()
            syncNavigatorAttention()
        case .attentionGroupUpdated(let group, let members, let requestId):
            applyAttentionGroupSnapshot(group, members: members)
            settleAttentionRequest(requestId)
        case .attentionGroupActioned(let group, let members, let requestId):
            applyAttentionGroupSnapshot(group, members: members)
            settleAttentionRequest(requestId)
        case .attentionMergesList(let attentionID, let merges):
            attentionMergesByAttentionID[attentionID] = merges
        case .reviewTerminalProgress(let workItemID, let step, let status, let elapsedMS, let error, let requestID):
            reviewTerminalVM.progress(requestID: requestID, workItemID: workItemID, step: step,
                                      status: status, elapsedMS: elapsedMS, error: error)
        case .reviewTerminalReady(let workItemID, let workspacePath, let leaseID, let requestID):
            openingReviewTerminalIDs.remove(workItemID)
            let content = reviewTerminalContent(
                workItemID: workItemID,
                workspacePath: workspacePath,
                leaseID: leaseID
            )
            if !reviewTerminalVM.accept(content, requestID: requestID) {
                // Window was closed while the engine was still setting up.
                // Release the lease immediately since nobody will consume it.
                engine.sendReleaseReviewTerminal(leaseID: leaseID)
            }
        case .liveWorkspaceTerminalReady(let workItemID, let workspacePath, let requestID):
            openingLiveWorkspaceTerminalIDs.remove(workItemID)
            let content = reviewTerminalContent(
                workItemID: workItemID,
                workspacePath: workspacePath,
                leaseID: nil
            )
            // No lease was created for this path, so unlike the review-
            // terminal case above there is nothing to release if the
            // window already closed — just drop the content.
            _ = reviewTerminalVM.accept(content, requestID: requestID)
        case .mergeConfirmationRequired(let workItemID, let requestID, let revisions):
            handleMergeConfirmation(workItemID: workItemID, requestID: requestID, revisions: revisions)
        case .mergeWhenReadyAccepted(let workItemID, let requestID, _, let action):
            guard let requestID, mergeRequestIDsByTaskID[workItemID] == requestID else { break }
            recordMergeAcknowledgement(for: workItemID)
            let originatedInViewerWindow = mergeViewerPresentationIDsByTaskID[workItemID] == reviewGuideViewerPresentationID
            clearMergeRevisionConfirmation(for: workItemID)
            // Engine successfully initiated the merge. Clear the in-flight
            // guard so the button re-enables if the user wants to retry.
            // The PR-reconciler was kicked on the engine side, so a
            // WorkItemUpdated event carrying the new merge-queue / merged
            // state will arrive shortly.
            mergingWhenReadyIDs.remove(workItemID)
            mergeRevisionConfirmationOrigins.removeValue(forKey: workItemID)
            if originatedInViewerWindow, isReviewGuideViewerWindowOpen {
                reviewGuideViewerCloseRequest += 1
            }
            mergeErrorNoticesByTaskID.removeValue(forKey: workItemID)
            mergeFeedbackNotice = MergeFeedbackNotice(
                taskID: workItemID,
                message: Self.mergeWhenReadyFeedbackText(for: action)
            )
            scheduleMergeFeedbackDismiss(for: workItemID)
        case .gitHubAuthState(let state):
            // The engine pushes this on every device-flow transition (and
            // as the reply to a `git_hub_auth_*` request). The settings
            // subsection observes `gitHubAuthState` and re-renders.
            gitHubAuthState = state
        case .executionsList(let taskId, let executions):
            ExecutionHistoryTiming.record("apply", taskID: taskId)
            // A reply that lands after its last consumer closed must not
            // re-create the entry that closing evicted.
            executionsInFlightTaskIDs.remove(taskId)
            if executionsStaleTaskIDs.contains(taskId), hasLiveExecutionsConsumer(taskID: taskId) {
                // An invalidation landed while this load was in flight, so
                // the rows are already out of date. Drop them and reload;
                // History keeps showing its loading state until the fresh reply.
                loadExecutions(taskId: taskId)
                break
            }
            if hasOpenExecutionsConsumer(taskID: taskId) {
                executionsByTaskID[taskId] = executions
            }
            executionsLoadFailureByTaskID.removeValue(forKey: taskId)
            refreshWatchedWorkItemRoutes(workItemId: taskId)
        case .attachmentsList(let taskId, let attachments):
            attachmentsByTaskID[taskId] = attachments
            attachmentsInFlightTaskIDs.remove(taskId)
            attachmentsLoadFailureByTaskID.removeValue(forKey: taskId)
        case .executionTranscriptResult(let executionId, let runId, let segments, let isLive, let complete):
            let key = Self.transcriptCacheKey(executionId: executionId, runId: runId)
            transcriptsByExecutionID[key] = .loaded(
                TranscriptDoc(
                    executionId: executionId,
                    segments: segments,
                    isLive: isLive,
                    complete: complete
                )
            )
        case .executionTranscriptUnavailable(let executionId, let runId, let reason):
            let key = Self.transcriptCacheKey(executionId: executionId, runId: runId)
            transcriptsByExecutionID[key] = .unavailable(reason: reason)
        // MARK: Automation events
        case .automationsList(let productID, let automations, let openTaskCounts, let lastRuns):
            automationsByProductID[productID] = automations
            automationsFetchStateByProductID[productID] = .loaded
            automationsProvenanceFetchInFlight.remove(productID)
            for (id, count) in openTaskCounts {
                openTaskCountByAutomationID[id] = count
            }
            for automation in automations {
                latestRunByAutomationID[automation.id] = lastRuns[automation.id]
            }
        case .automationCreated(let automation, let count, let lastRun):
            upsertAutomation(automation)
            applyAutomationSummary(automation.id, count: count, lastRun: lastRun)
            selectedAutomationID = automation.id
        case .automationResult(let automation, let count, let lastRun):
            upsertAutomation(automation)
            applyAutomationSummary(automation.id, count: count, lastRun: lastRun)
            refreshVisibleAutomationHistory(automation.id)
        case .automationUpdated(let automation, let count, let lastRun):
            upsertAutomation(automation)
            applyAutomationSummary(automation.id, count: count, lastRun: lastRun)
        case .automationDeleted(let automationID):
            for productID in automationsByProductID.keys {
                automationsByProductID[productID]?.removeAll { $0.id == automationID }
            }
            openTaskCountByAutomationID.removeValue(forKey: automationID)
            automationRunsByID.removeValue(forKey: automationID)
            latestRunByAutomationID.removeValue(forKey: automationID)
            if visibleAutomationHistoryID == automationID { visibleAutomationHistoryID = nil }
        case .automationRunsList(let automationID, let runs):
            automationRunsByID[automationID] = runs
        // MARK: Idea events
        case .ideaCreated(let idea):
            handleIdeaCreated(idea)
        case .ideaUpdated(let idea):
            handleIdeaUpdated(idea)
        // MARK: Editorial controls events
        case .editorialActionsList(let productID, let actions):
            editorialActionsByProductID[productID] = actions
            editorialActionsFetchStateByProductID[productID] = .loaded
        case .editorialRulesEvaluated(let productID, let decision, let findings, let rewrittenBody):
            guard productID == editorialControlsProductID else { break }
            editorialEvaluationState = .result(
                decision: decision,
                findings: findings,
                rewrittenBody: rewrittenBody
            )
        // MARK: Comments
        case .commentsList(let artifactKind, let artifactId, let comments):
            commentBridge.handleCommentsList(artifactKind: artifactKind, artifactId: artifactId, comments: comments)
        case .commentsResolved(let artifactKind, let artifactId, let comments):
            commentBridge.handleCommentsResolved(artifactKind: artifactKind, artifactId: artifactId, comments: comments)
        case .commentResult(let comment, let requestId):
            commentBridge.handleCommentResult(comment, requestId: requestId)
        case .commentsBannerState(let artifactKind, let artifactId, let state):
            commentBridge.handleCommentsBannerState(artifactKind: artifactKind, artifactId: artifactId, state: state)
        case .commentsReviseDocResult(let outcome, let requestId):
            commentBridge.handleCommentsReviseDocResult(outcome, requestId: requestId)
        // MARK: Gatekeeper Digest
        case .gatekeeperDigest(let digest, let requestId):
            applyGatekeeperDigest(digest, requestId: requestId)
        case .gatekeeperEvent(let detail, let requestId):
            applyGatekeeperEventDetail(detail, requestId: requestId)
        case .gatekeeperRejected(let eventId, _, let message, let requestId):
            _ = settleGatekeeperRequestError(message: message, requestId: requestId, eventId: eventId)
        }
    }

    // MARK: - Engine requests

    /// The engine's request/response arm: the engine asks the app to do
    /// something only it can (drive a libghostty pane, reveal a card) and
    /// waits on a matching response keyed by `requestId`. Every arm must
    /// send exactly one response — a build with no pane allocator (Bazel
    /// without GhosttyKit) answers with `internalFailure` rather than
    /// leaving the engine's request hanging.
    private func handleEngineRequest(requestId: String, request: EngineRequestKind) {
        switch request {
        case .attachWorkerPane(let attach):
            let result = paneAttachHandler.map { $0(attach) } ?? .failure(.internalFailure(Self.noPaneAllocatorReason))
            engine.sendAttachWorkerPaneResponse(requestId: requestId, result: result)
        case .attachCoordinatorPane(let attach):
            // A replacement exists even if attaching its viewer fails. Let
            // `coordinatorPaneAttached` consume the pending reset before any
            // success-path clearing, so it can reconcile the new driver.
            let result = coordinatorPaneAttachHandler.map { $0(attach) } ?? .failure(.internalFailure(Self.noPaneAllocatorReason))
            if case .success = result {
                coordinatorPaneAttached(attach)
            } else if attach.spawnToken != pendingCoordinatorReset?.token {
                clearCoordinatorResetAfterReplacement(backend: attach.backend)
            }
            engine.sendAttachCoordinatorPaneResponse(requestId: requestId, result: result)
        case .detachWorkerPane(let runId):
            let result = paneDetachHandler.map { $0(runId) } ?? .failure(.internalFailure(Self.noPaneAllocatorReason))
            engine.sendDetachWorkerPaneResponse(requestId: requestId, result: result)
        case .focusWorkerPane(let runId):
            let result = focusAgentRun(runId)
            engine.sendFocusWorkerPaneResponse(requestId: requestId, result: result)
        case .revealWorkItem(let workItemId, let productId):
            handleEngineRevealWorkItem(workItemId, productID: productId) { [weak self] result in
                self?.engine.sendRevealWorkItemResponse(requestId: requestId, result: result)
            }
        case .openDocument(let path):
            // Reuses the exact File ▸ Open code path
            // (`OpenMarkdownFileCommand` in `BossMacApp.swift`) via the
            // same `designRendererOpener` closure and the same
            // `DesignRendererContent.forLocalFile` payload builder —
            // there is no second markdown-rendering surface. `path` is
            // already validated (exists, readable, markdown) by the
            // engine, so there is no app-side failure mode here beyond
            // the opener not being wired yet (window not ready).
            if let opener = designRendererOpener {
                opener(.forLocalFile(path: path))
                engine.sendOpenDocumentResponse(requestId: requestId, result: .success)
            } else {
                engine.sendOpenDocumentResponse(
                    requestId: requestId,
                    result: .failure(.internalFailure("document renderer window is not ready yet"))
                )
            }
        case .listHostedPanes:
            let panes = paneListHostedHandler?() ?? []
            engine.sendListHostedPanesResponse(requestId: requestId, panes: panes)
        case .appUpdate(let op):
            OperatorAppUpdateDriver.shared.handle(op: op, requestId: requestId, engine: engine)
        }
    }

    static let noPaneAllocatorReason = "no pane allocator wired into this build (Bazel without GhosttyKit)"

    // MARK: - Arm helpers

    /// Clear the in-flight guard for a completed `release_project` /
    /// `unpopulate_project` request and pull the audit trail plus the
    /// board, both of which the action just rewrote.
    private func handlePlannerActionResult(projectID: String) {
        plannerActionInFlightProjectIDs.remove(projectID)
        engine.sendListPlannerRuns(projectId: projectID)
        if let productID = project(withID: projectID)?.productID {
            scheduleWorkTreeRefetch(productID: productID, flow: .itemRefetch)
        }
    }

    /// Build the terminal window's content payload, resolving the task's
    /// display name/short id if the work tree has it loaded.
    private func reviewTerminalContent(
        workItemID: String,
        workspacePath: String,
        leaseID: String?
    ) -> ReviewTerminalContent {
        let resolved = task(withID: workItemID)
        return ReviewTerminalContent(
            workItemID: workItemID,
            workspacePath: workspacePath,
            leaseID: leaseID,
            taskName: resolved?.name,
            taskShortID: resolved?.shortID
        )
    }

    private func upsertAutomation(_ automation: AppAutomation) {
        let productID = automation.productID
        if var list = automationsByProductID[productID] {
            if let idx = list.firstIndex(where: { $0.id == automation.id }) {
                list[idx] = automation
            } else {
                list.append(automation)
            }
            automationsByProductID[productID] = list
        } else {
            automationsByProductID[productID] = [automation]
        }
    }

    /// Whether some other app-initiated request this handler tracks — other
    /// than the executions/attachments loads themselves — is currently
    /// outstanding. Used by the `.workError` arm to avoid attributing an
    /// unrelated failure to the transcript/attachment viewers when a
    /// WorkError arrives that could just as plausibly belong to one of
    /// these other in-flight actions — the generic reply carries no
    /// request id to disambiguate with.
    private func hasOtherTrackedAppRequestInFlight() -> Bool {
        if case .loading = editorialEvaluationState { return true }
        if !openingReviewTerminalIDs.isEmpty { return true }
        if !openingLiveWorkspaceTerminalIDs.isEmpty { return true }
        if !mergingWhenReadyIDs.isEmpty { return true }
        if !archivingProjectIDs.isEmpty { return true }
        if !retryingReviewGuideRootTaskIDs.isEmpty { return true }
        if !plannerActionInFlightProjectIDs.isEmpty { return true }
        if !deferredScopeActionInFlightIDs.isEmpty { return true }
        if !operatorAnswerInFlightByTaskID.isEmpty { return true }
        if hasPendingGrantCiFixAttempt() { return true }
        if !aiReviewStartInFlightByTaskID.isEmpty { return true }
        if !pendingMoveOriginByTaskID.isEmpty { return true }
        if !pendingDragAdmissionChecks.isEmpty { return true }
        if !pendingStringSettingRequests.isEmpty { return true }
        if !pendingIntSettingRequests.isEmpty { return true }
        if engineAttemptDetailRequestID != nil { return true }
        if hasInFlightGatekeeperRequest { return true }
        if navigatorReviewGuides.readers.values.contains(where: { $0.requestID != nil }) { return true }
        // `pendingReviewGuideVersionId` is retained after a successful load
        // (it is the displayed version), so pair it with `.loading`.
        if pendingReviewGuideVersionId != nil, case .loading = asyncMarkdownViewerVM.state {
            return true
        }
        return false
    }

    /// Fail a review-guide content fetch that can no longer complete (socket
    /// drop or `WorkError`). Retry re-opens the pending version — a re-fetch,
    /// not `retryReviewGuide`, which would enqueue a new generation.
    /// Unconditional: disconnect has no envelope id to match.
    private func failLoadingReviewGuideViewer(message: String) {
        applyFailLoadingReviewGuideViewer(message: message)
    }

    /// Apply a `WorkError` to the loading review-guide viewer only when the
    /// envelope id matches the in-flight `get_review_guide_content` send.
    /// Both ids must be non-nil and equal — an abandoned guide's error or
    /// an unrelated request's failure must not flip the current viewer.
    private func failLoadingReviewGuideViewerIfRequestMatches(message: String, requestId: String?) {
        guard let pending = pendingReviewGuideRequestId, let requestId, pending == requestId else { return }
        applyFailLoadingReviewGuideViewer(message: message)
    }

    private func applyFailLoadingReviewGuideViewer(message: String) {
        if pendingReviewGuideVersionId != nil, case .loading = asyncMarkdownViewerVM.state {
            pendingReviewGuideRequestId = nil
            asyncMarkdownViewerVM.state = .failed(
                title: "Review guide",
                message: message
            )
            asyncMarkdownViewerVM.canRetry = true
            asyncMarkdownViewerVM.onRetry = { [weak self] in
                guard let self, let rootTaskId = self.pendingReviewGuideRootTaskId,
                      let task = self.task(withID: rootTaskId),
                      let versionId = task.reviewGuideReadableVersionId else { return }
                // Retrying a failed load is not a second open.
                self.openReviewGuide(versionId: versionId, rootTaskId: rootTaskId, onOpen: false)
            }
        }
    }

    // MARK: - Merge When Ready confirmation

    /// Confirmation text for `mergeWhenReadyAccepted`'s `action` wire value
    /// (`MergeAction::as_str()` on the engine — `merge_when_ready.rs`).
    /// The GitHub-native path reports a request while its derived state
    /// converges; `"trunk_enqueued"` and `"trunk_already_enqueued"` have
    /// distinct queue-specific messages so a no-op click is not presented
    /// as a fresh submission.
    private static func mergeWhenReadyFeedbackText(for action: String) -> String {
        switch action {
        case "trunk_enqueued": return "This PR was added to the merge queue."
        case "trunk_already_enqueued": return "This PR is already in the merge queue."
        case "already_merged": return "This PR is already merged."
        case "resolving_conflicts": return "Boss is resolving conflicts and will merge this PR afterwards."
        case "merge_request_recorded": return "The merge request for this PR is already recorded."
        case "rebasing_onto_base": return "Boss is updating this PR before merging."
        case "rebase_waiting_for_checks": return "This PR has been updated and is waiting for checks."
        case "merge_in_progress": return "Boss is already preparing this PR to merge."
        default: return "The merge request for this PR was accepted."
        }
    }

    /// Manual dismiss for the merge-confirmation banner's close button.
    func clearMergeFeedback() {
        mergeFeedbackNotice = nil
    }

    /// Clear `mergeFeedbackNotice` 5s after it was set, unless a newer
    /// notice (for the same or a different task) has already replaced it.
    /// Mirrors `scheduleDragRefusalDismiss`.
    func scheduleMergeFeedbackDismiss(for taskID: String) {
        guard let notice = mergeFeedbackNotice, notice.taskID == taskID else { return }
        Task { [weak self] in
            try? await Task.sleep(nanoseconds: 5_000_000_000)
            await MainActor.run { [weak self] in
                guard let self, self.mergeFeedbackNotice == notice else { return }
                self.mergeFeedbackNotice = nil
            }
        }
    }

    // MARK: - Test entry point

    /// Test-only entry point that funnels a synthetic engine event
    /// through the same `handle` dispatch the live socket uses, so
    /// picker-side reactions (selection fallback, archived-product
    /// fan-out) can be asserted without booting a real engine.
    func applyEventForTest(_ event: EngineEvent) {
        handle(event)
    }

    func handleDirectRuntimePatch(
        productID: String,
        cards: [WorkRuntimePatchCard],
        absent: [String],
        isComplete: Bool,
        revision: UInt64?
    ) {
        guard productID == currentSelectedProductID else { return }
        let fence = boardReadFences[productID] ?? BoardReadFence()
        guard revision.map({ $0 >= fence.revision }) ?? true,
              isComplete,
              absent.allSatisfy({ boardTask(withID: $0) == nil }),
              applyRuntimePatch(productID: productID, cards: cards)
        else {
            refetchBoard(productID: productID)
            return
        }
        notePatchedRows(revision, productID: productID, ids: cards.map(\.runtime.workItemID))
    }
}
