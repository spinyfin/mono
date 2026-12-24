import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore

/// The read-only board calls the In Progress and Ready to Merge tabs make.
/// A protocol so tests and Simulator fixtures can stand in for a paired engine.
protocol BoardTransport: Sendable {
    @MainActor func navigator(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) -> NavigatorStreamStore
    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem
}

struct LiveBoardTransport: BoardTransport {
    let channel: BossChannelManager

    @MainActor func navigator(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) -> NavigatorStreamStore {
        NavigatorStreamStore(productID: productID, sections: sections, channel: channel)
    }

    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        var request = Boss_Client_V1_GetWorkItemRequest()
        request.workItemID = workItemID
        return try await channel.call(retry: .interactive) { [request] client in
            try await Boss_Client_V1_BoardService.Client(wrapping: client).getWorkItem(request)
        }
    }
}
