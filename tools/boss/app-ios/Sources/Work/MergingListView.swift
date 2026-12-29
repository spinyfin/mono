import BossClientProtocol
import SwiftUI

struct MergingListView: View {
    @Bindable var board: WorkBoardViewModel
    let products: [Boss_Client_V1_ProductSummary]
    let onAskCoordinator: (String) -> Void

    var body: some View {
        WorkSectionListView(
            board: board,
            title: "Merging",
            cards: board.mergingCards,
            emptyTitle: board.hasMergeStatus ? "Nothing merging" : "Merge status unavailable",
            emptySystemImage: "arrow.triangle.merge",
            emptyDescription: board.hasMergeStatus
                ? "Pull requests on their way to landing will appear here."
                : "This engine is not sending merge status. Check Review for pull requests.",
            products: products,
            onAskCoordinator: onAskCoordinator
        )
    }
}
