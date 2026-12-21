import SwiftUI

/// Engine-generated thread notices rendered through the real transcript rows.
@MainActor
enum CoordinatorThreadNoticeComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-thread-notices",
        summary: "Completion and human-question notices in coordinator chat",
        defaultSize: CGSize(width: 760, height: 260),
        states: ["before", "completion", "question", "multiple"],
        makeView: { context in
            let state = context.state ?? "multiple"
            return AnyView(VStack(alignment: .leading, spacing: 16) {
                CoordinatorChatItemRow(item: CoordinatorChatItem(
                    id: "reply", seq: 1, updatedSeq: 1, tsMs: 0,
                    kind: .message(CoordinatorChatMessageItem(
                        role: .coordinator, text: "The cache rollout is underway.",
                        clientMessageId: nil, messageId: nil, sender: nil
                    ))
                ))
                if state == "completion" || state == "multiple" {
                    notice("completion", text: "[cache/P7](boss-work-item://reveal/cache/P7) finished · [Pull request](https://github.com/example/cache/pull/42).")
                }
                if state == "question" || state == "multiple" {
                    notice("question", text: "[cache/T8](boss-work-item://reveal/cache/T8) needs attention · question open.")
                }
            }.padding(20).frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading))
        }
    )

    private static func notice(_ id: String, text: String) -> some View {
        CoordinatorChatItemRow(item: CoordinatorChatItem(
            id: id, seq: 2, updatedSeq: 2, tsMs: 0,
            kind: .notice(CoordinatorChatNoticeItem(
                noticeKind: .info, text: text, postTokens: nil, preTokens: nil, trigger: nil
            ))
        ))
    }
}
