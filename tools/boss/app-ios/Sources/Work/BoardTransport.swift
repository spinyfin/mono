import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore

/// Handshake capability for `GetReviewGuide` and `WorkItem.review_guide`.
enum BoardCapabilities {
    static let reviewGuide = "review-guide/1"
}

/// The read-only board calls the In Progress and Ready to Merge tabs make.
/// A protocol so tests and Simulator fixtures can stand in for a paired engine.
protocol BoardTransport: Sendable {
    @MainActor func navigator(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) -> NavigatorStreamStore
    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem
    func hasCapability(_ name: String) async -> Bool
    func getReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse
}

extension BoardTransport {
    func hasCapability(_ name: String) async -> Bool {
        let _ = name
        return false
    }

    func getReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse {
        let _ = (workItemID, onOpen)
        throw RPCError(code: .unimplemented, message: "review-guide/1 is not available")
    }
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

    func hasCapability(_ name: String) async -> Bool {
        await channel.serverInfo?.capabilities.contains(name) ?? false
    }

    func getReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse {
        var request = Boss_Client_V1_GetReviewGuideRequest()
        request.workItemID = workItemID
        request.onOpen = onOpen
        return try await channel.call(retry: WorkPresentation.reviewGuideRetryPolicy(onOpen: onOpen)) { [request] client in
            try await Boss_Client_V1_BoardService.Client(wrapping: client).getReviewGuide(request)
        }
    }
}
