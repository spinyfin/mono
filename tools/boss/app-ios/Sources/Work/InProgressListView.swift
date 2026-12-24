import BossClientProtocol
import SwiftUI

/// Read-only list of cards in `NavigatorSection.working`.
struct InProgressListView: View {
    @Bindable var board: WorkBoardViewModel
    let products: [Boss_Client_V1_ProductSummary]
    let onAskCoordinator: (String) -> Void

    var body: some View {
        WorkSectionListView(
            board: board,
            title: "In Progress",
            cards: board.workingCards,
            emptyTitle: "Nothing in progress",
            emptySystemImage: "circle.dotted",
            emptyDescription: "Active work items for this product will appear here.",
            products: products,
            onAskCoordinator: onAskCoordinator
        )
    }
}
