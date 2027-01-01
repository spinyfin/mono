import BossClientProtocol
import SwiftUI

/// Review tab listing Needs Attention (open questions and unparked human-driven
/// tasks with no unfinished dependency, omitted when empty) followed by Ready
/// to Merge. When both are empty, renders one empty state.
struct ReadyToMergeListView: View {
    @Bindable var board: WorkBoardViewModel
    let products: [Boss_Client_V1_ProductSummary]
    let onAskCoordinator: (String) -> Void

    private var sections: [WorkListSection] {
        var result: [WorkListSection] = []
        if !board.needsAttentionCards.isEmpty {
            result.append(
                WorkListSection(
                    id: "needs-attention",
                    title: "Needs Attention",
                    cards: board.needsAttentionCards,
                    showsOwnerQuestions: board.hasOwnerQuestions
                )
            )
        }
        if !board.readyCards.isEmpty {
            result.append(
                WorkListSection(
                    id: "ready-to-merge",
                    title: "Ready to Merge",
                    cards: board.readyCards,
                    showsOwnerQuestions: false
                )
            )
        }
        return result
    }

    var body: some View {
        WorkSectionListView(
            board: board,
            title: "Review",
            sections: sections,
            emptyTitle: "Nothing to review",
            emptySystemImage: "checkmark.circle",
            emptyDescription: "Tasks for you, open questions, and pull requests ready to merge for this product will appear here.",
            products: products,
            onAskCoordinator: onAskCoordinator
        )
    }
}
