import Foundation

/// Quiet capture fixtures for inbound agent reports and notifications.
@MainActor
enum BossCoordinatorChatSourceFixtures {
    static func items() -> [CoordinatorChatItem] {
        func item(_ id: String, _ seq: UInt64, _ kind: CoordinatorChatItemKind) -> CoordinatorChatItem {
            CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: seq * 1000, kind: kind)
        }
        func reply(_ id: String, _ seq: UInt64, _ text: String) -> CoordinatorChatItem {
            item(id, seq, .message(CoordinatorChatMessageItem(role: .coordinator, text: text,
                clientMessageId: nil, messageId: nil, sender: nil)))
        }
        func boundary(_ id: String, _ seq: UInt64, _ origin: CoordinatorChatTurnOrigin, _ detail: String) -> CoordinatorChatItem {
            item(id, seq, .turnBoundary(CoordinatorChatTurnBoundaryItem(agentInitiated: true,
                error: nil, origin: origin, stopReason: "completed", originDetail: detail)))
        }
        return [
            item("agent", 1, .agent(CoordinatorChatAgentItem(sessionId: "build-check", name: "Check build configuration",
                status: .completed, parentSessionId: nil, endedTsMs: 4000, latestActivity: nil))),
            reply("report-reply", 2, "The build configuration looks good. I’ll use the existing test targets."),
            boundary("report", 3, .peer,
                #"{"kind":"peer","agentId":"build-check","name":"build-check","body":"The app and engine both use Bazel. No changes to build configuration are needed."}"#),
            reply("finished-reply", 4, "The background review finished. The transcript changes are ready to inspect."),
            boundary("finished", 5, .taskNotification,
                #"{"kind":"task-notification","agentId":"review-transcript","body":"<task-notification><summary>Review transcript changes</summary><status>completed</status><result>Labels and turn ordering verified.</result></task-notification>"}"#),
            reply("unknown-reply", 6, "I received the update and will check the remaining details."),
            boundary("unknown", 7, .peer, #"{"kind":"peer","body":"Please check the remaining details.","futureSource":true}"#),
            boundary("silent", 8, .taskNotification,
                #"{"kind":"task-notification","producer":"Background build","body":"Build completed successfully. No response requested."}"#),
        ]
    }
}
