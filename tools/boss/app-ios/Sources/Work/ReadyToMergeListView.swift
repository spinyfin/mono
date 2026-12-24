import BossClientProtocol
import SwiftUI

/// Read-only list of cards in `NavigatorSection.ready`.
struct ReadyToMergeListView: View {
    @Bindable var board: WorkBoardViewModel
    let products: [Boss_Client_V1_ProductSummary]
    let onAskCoordinator: (String) -> Void

    var body: some View {
        WorkSectionListView(
            board: board,
            title: "Ready to Merge",
            cards: board.readyCards,
            emptyTitle: "Nothing ready to merge",
            emptySystemImage: "checkmark.circle",
            emptyDescription: "Pull requests ready to merge for this product will appear here.",
            products: products,
            onAskCoordinator: onAskCoordinator
        )
    }
}
