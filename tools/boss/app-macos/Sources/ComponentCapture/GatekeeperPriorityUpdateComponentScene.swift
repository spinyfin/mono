import SwiftUI

/// The real `GatekeeperDigestEventCard` for a background priority-only update.
@MainActor
enum GatekeeperPriorityUpdateComponentScene {
    static let scene = ComponentCaptureScene(
        name: "gatekeeper-priority-update",
        summary: "Coordinator digest row for a priority-only update, collapsed and expanded",
        defaultSize: CGSize(width: 900, height: 560),
        states: ["collapsed", "expanded"],
        makeView: { context in
            let epoch = 1_796_400_000
            let detail = GatekeeperEventDetail(
                event: GatekeeperEvent(
                    id: "gk_priority",
                    workItemID: "task-1",
                    productID: "prod_boss",
                    executionID: "exec_1",
                    createdAt: String(epoch - 600),
                    originalPayloadJSON: #"{"reason":"main is failing, so no pull request can merge."}"#,
                    state: .resolved,
                    taskDescriptionSHA256: "sha",
                    taskSnapshotUpdatedAt: String(epoch - 700),
                    triggerKind: .liveBlocked,
                    decisionSummary: "Raised the build fix to high because main is failing.",
                    disposition: .pushedBack,
                    operatorQuestionID: nil,
                    proposalID: "prp_1",
                    resolvedAt: String(epoch - 500),
                    resultQuestionID: nil,
                    startedAt: String(epoch - 590),
                    statusLabel: nil
                ),
                actions: [
                    GatekeeperAction(
                        id: "gka_1",
                        gatekeeperEventID: "gk_priority",
                        actionKind: .updateEffort,
                        createdAt: String(epoch - 520),
                        detailJSON: #"{"type":"update_work_item","id":"task-1","patch":{"priority":"high"}}"#,
                        targetID: "task-1"
                    )
                ]
            )
            return AnyView(
                GatekeeperDigestEventCard(
                    detail: detail,
                    workItemLabel: "Fix the failing build on main",
                    productName: "Boss",
                    isExpanded: context.state == "expanded",
                    isLoadingDetail: false,
                    detailError: nil,
                    now: Date(timeIntervalSince1970: TimeInterval(epoch)),
                    targetLabel: { _ in "Fix the failing build on main" },
                    onToggleExpand: {},
                    onRevealWorkItem: { _ in }
                )
                .padding(12)
                .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )
}
