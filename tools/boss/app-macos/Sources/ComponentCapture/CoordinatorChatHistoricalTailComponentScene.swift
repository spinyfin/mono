import SwiftUI

@MainActor
enum CoordinatorChatHistoricalTailComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-chat-historical-tail",
        summary: "Live tail following an end-anchored historical segment",
        defaultSize: CGSize(width: 460, height: 1500),
        states: ["single", "multiple", "streaming", "failure", "empty"]
    ) { context in
        AnyView(fixture(state: context.state ?? "multiple"))
    }

    static func rows(count: Int) -> [CoordinatorChatRenderedTimelineRow] {
        (1...count).map { index in
            let item = CoordinatorChatItem(
                id: "history-\(index)", seq: UInt64(index), updatedSeq: UInt64(index), tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(
                    role: .operator, text: "Historical message \(index)",
                    clientMessageId: nil, messageId: nil, sender: nil
                ))
            )
            return CoordinatorChatRenderedTimelineRow(
                entry: .item(CoordinatorChatTimelineItem(
                    id: item.id, sessionId: "previous", generationId: nil, item: item, isLive: false
                )),
                liveAgentBox: nil, agentItems: [], peerAgent: nil, coordinatorIsWaiting: false,
                generation: nil, permissionAnswer: nil, canAnswerPermission: false
            )
        }
    }

    static let actions = CoordinatorChatSegmentActions(
        onAnswerPermission: { _, _ in }, onRetrySend: { _ in }, onEditFailedSend: { _ in },
        onDismissFailedSend: { _ in }, onRetryCoordinatorStart: {},
        onReturnToClaudeCoordinator: {}, onSwitchToTerminalCoordinator: {}
    )

    static func fixture(state: String, count: Int? = nil, anchorAtEnd: Bool = true) -> some View {
        let tail = CoordinatorChatLiveTailState(
            streamingDisplay: state == "streaming" ? CoordinatorChatStreamingDisplay(
                itemId: "reply", role: .coordinator, settledBlocks: [],
                activeTail: "New streaming reply", updatedSeq: 100
            ) : nil,
            outgoing: ["single", "multiple"].contains(state) ? [CoordinatorChatOutgoingMessage(
                clientMessageId: "new", text: "New outgoing message", status: .pending
            )] : [],
            queuedMessageLabel: "Queued",
            failureCard: state == "failure" ? CoordinatorChatFailureCardState(
                reason: "Coordinator connection interrupted", isTimelineEmpty: false,
                isUnauthenticated: false, isCodexTarget: false, isRecoveringDriverFailure: false,
                isSwitchingToTerminal: false, isConnected: true
            ) : nil
        )
        let liveTailBox = tail.isEmpty ? nil : CoordinatorChatLiveTailBox(state: tail)
        return CoordinatorChatLazySegmentView(
            segmentID: "historical-tail", anchorAtEnd: anchorAtEnd, rowSpacing: 8,
            rows: rows(count: count ?? (state == "single" ? 1 : 20)),
            liveTailBox: liveTailBox, actions: actions
        )
        .padding(12)
        .coordinateSpace(.named(CoordinatorChatRowFrameProbe.coordinateSpace))
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}
