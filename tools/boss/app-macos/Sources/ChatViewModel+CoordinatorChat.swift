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
                limit: limit
            )
        }
        coordinatorChat.sendMessage = { [weak self] text, clientMessageId, attachments in
            self?.engine.sendCoordinatorChatSend(
                text: text,
                clientMessageId: clientMessageId,
                attachments: attachments
            )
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
