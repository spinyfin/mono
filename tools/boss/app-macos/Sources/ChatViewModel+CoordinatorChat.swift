import AppKit
import Foundation

extension ChatViewModel {
    /// Wire `CoordinatorChatModel` to the engine client and coordinator
    /// lifecycle actions, mirroring `bindRemotePaneViewer()`.
    func bindCoordinatorChat() {
        coordinatorChat.subscribe = { [weak self] topics in
            self?.engine.sendSubscribe(topics: topics)
        }
        coordinatorChat.unsubscribe = { [weak self] topics in
            self?.engine.sendUnsubscribe(topics: topics)
        }
        coordinatorChat.fetch = { [weak self] afterSeq in
            self?.engine.sendCoordinatorChatFetch(afterSeq: afterSeq)
        }
        coordinatorChat.fetchHistory = { [weak self] beforeCursor, productId, limit in
            self?.engine.sendCoordinatorChatFetchHistory(
                beforeCursor: beforeCursor,
                productId: productId,
                threadId: self?.coordinatorChat.historyFetchThreadId,
                limit: limit
            )
        }
        coordinatorChat.setCleared = { [weak self] cleared in
            self?.engine.sendCoordinatorChatSetCleared(cleared)
        }
        bindCoordinatorThreads()
        coordinatorChat.sendMessage = { [weak self] text, clientMessageId, attachments, activeThreadId in
            self?.engine.sendCoordinatorChatSend(
                text: text,
                clientMessageId: clientMessageId,
                attachments: attachments,
                activeThreadId: activeThreadId
            )
        }
        coordinatorChat.withdrawMessage = { [weak self] generation, id in
            self?.engine.sendCoordinatorChatWithdrawMessage(generation: generation, clientMessageId: id)
        }
        coordinatorChat.cancelTurn = { [weak self] in
            self?.engine.sendCoordinatorChatCancel()
        }
        coordinatorChat.answerPermissionRequest = { [weak self] requestId, optionId in
            self?.engine.sendCoordinatorChatAnswerPermission(requestId: requestId, optionId: optionId)
        }
        coordinatorChat.revealWorkItem = { [weak self] id in
            self?.engine.sendRevealWorkItem(id: id)
        }
        coordinatorChat.switchToTerminalCoordinator = { [weak self] in
            self?.switchCoordinatorToTerminalBackend()
        }
        coordinatorChat.retryCoordinatorStart = { [weak self] in
            self?.retryFailedCoordinatorStart()
        }
        coordinatorChat.returnToClaudeCoordinator = { [weak self] in
            self?.returnCoordinatorToClaude()
        }
        coordinatorChat.reportDraftState = { [weak self] hasDraft in
            guard let self, self.isAppSessionRegistered else { return }
            self.engine.sendReportCoordinatorDraftState(hasDraft: hasDraft)
        }
    }

    /// Wire the Threads pane's requests and reveal-chip labels.
    private func bindCoordinatorThreads() {
        let threads = coordinatorChat.threads
        threads.listThreads = { [weak self] productId, includeClosed, search in
            self?.engine.sendCoordinatorChatListThreads(
                productId: productId,
                includeClosed: includeClosed,
                search: search
            )
        }
        threads.closeThread = { [weak self] threadId in
            self?.engine.sendCoordinatorChatCloseThread(threadId: threadId)
        }
        threads.reopenThread = { [weak self] threadId in
            self?.engine.sendCoordinatorChatReopenThread(threadId: threadId)
        }
        threads.markThreadSeen = { [weak self] threadId, seenTsMs in
            self?.engine.sendCoordinatorChatMarkThreadSeen(threadId: threadId, seenTsMs: seenTsMs)
        }
        threads.revealLabel = { [weak self] link in
            self?.coordinatorThreadRevealLabel(for: link)
        }
        refreshCoordinatorThreadRevealLabels()
    }

    /// Push work-tree short ids into the threads pane so chips update when
    /// projects, tasks, or chores load after the thread list.
    func refreshCoordinatorThreadRevealLabels() {
        coordinatorChat.threads.refreshRevealLabels()
    }

    /// `P<n>` or `T<n>` for a linked project or work item the board knows.
    private func coordinatorThreadRevealLabel(for link: CoordinatorThreadLink) -> String? {
        switch link.kind {
        case .project:
            return project(withID: link.targetId)?.shortID.map { ShortIDLabel.project($0) }
        case .workItem:
            return task(withID: link.targetId)?.shortID.map { ShortIDLabel.task($0) }
        case .subagent, .unknown:
            return nil
        }
    }

    /// Turn off `coordinator_native_chat` and replace any attached chat
    /// coordinator so the user immediately returns to the terminal backend.
    /// When the chat backend failed before attaching (cold start or a failed
    /// terminal -> chat reset), flipping the flag off triggers engine-side
    /// attach recovery automatically without racing a stale spawn token.
    @discardableResult
    func switchCoordinatorToTerminalBackend() -> String? {
        let flagRequestId = setFeatureFlag(name: "coordinator_native_chat", enabled: false)
        if attachedCoordinatorBackend == .chat, let token = attachedCoordinatorSpawnToken {
            resetCoordinatorForBackendSwitch(token: token)
        }
        return flagRequestId
    }
}


extension ChatViewModel {
    /// Open the coordinator conversation a provenance source points at. The
    /// target is the JSON payload emitted with the feed link; when the point
    /// is not loaded yet, open the conversation and ask the chat model to seek
    /// it, falling back to the latest turn if the point cannot be found.
    func openCoordinatorConversation(target: String) {
        setNavigationMode(.work, refreshWorkOnEntry: false)
        coordinatorChat.revealConversation(target: target)
        if let main = MainWindowQuit.mainWindow(in: NSApp.windows) {
            if main.isMiniaturized { main.deminiaturize(nil) }
            main.makeKeyAndOrderFront(nil)
        }
    }
}
