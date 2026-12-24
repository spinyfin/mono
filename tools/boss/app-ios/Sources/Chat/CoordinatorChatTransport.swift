import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore

/// The coordinator calls the chat tab makes. A protocol so tests and Simulator
/// fixtures can stand in for a paired engine.
protocol CoordinatorChatTransport: Sendable {
    @MainActor func conversation(instanceID: String) -> CoordinatorStreamStore
    func listInstances() async throws -> [Boss_Client_V1_CoordinatorInstance]
    func sendMessage(_ request: Boss_Client_V1_SendMessageRequest) async throws
    func uploadImage(_ request: Boss_Client_V1_UploadChatImageRequest) async throws -> Boss_Client_V1_ChatImage
    func imageData(instanceID: String, generationID: String, imageID: String) async throws -> Data
    func answerPermission(_ request: Boss_Client_V1_AnswerPermissionRequest) async throws
    func history(_ request: Boss_Client_V1_ListHistoryRequest) async throws -> Boss_Client_V1_ListHistoryResponse
}

/// The image stream ended early or skipped bytes.
struct IncompleteChatImage: Error {}

struct LiveCoordinatorChatTransport: CoordinatorChatTransport {
    let channel: BossChannelManager

    @MainActor func conversation(instanceID: String) -> CoordinatorStreamStore {
        CoordinatorStreamStore(instanceID: instanceID, channel: channel)
    }

    func listInstances() async throws -> [Boss_Client_V1_CoordinatorInstance] {
        try await channel.call(retry: .interactive) { client in
            try await Boss_Client_V1_CoordinatorService.Client(wrapping: client)
                .listInstances(Boss_Client_V1_ListInstancesRequest())
                .instances
        }
    }

    // Retrying is safe: the engine deduplicates on the client message id.
    func sendMessage(_ request: Boss_Client_V1_SendMessageRequest) async throws {
        try await channel.call(retry: .interactive) { client in
            _ = try await Boss_Client_V1_CoordinatorService.Client(wrapping: client).sendMessage(request)
        }
    }

    // Retrying is safe: the engine deduplicates on the client upload id.
    func uploadImage(_ request: Boss_Client_V1_UploadChatImageRequest) async throws -> Boss_Client_V1_ChatImage {
        try await channel.call(retry: .interactive) { client in
            try await Boss_Client_V1_CoordinatorService.Client(wrapping: client).uploadChatImage(request)
        }
    }

    func imageData(instanceID: String, generationID: String, imageID: String) async throws -> Data {
        var request = Boss_Client_V1_GetChatImageRequest()
        request.instanceID = instanceID
        request.generationID = generationID
        request.imageID = imageID
        return try await channel.call(retry: .interactive) { [request] client in
            try await Boss_Client_V1_CoordinatorService.Client(wrapping: client)
                .getChatImage(request) { response in
                    var data = Data()
                    var finished = false
                    for try await chunk in response.messages {
                        guard chunk.offset == UInt64(data.count) else { throw IncompleteChatImage() }
                        data.append(chunk.data)
                        finished = chunk.eof
                    }
                    guard finished else { throw IncompleteChatImage() }
                    return data
                }
        }
    }

    // Not repeated: a second answer is a different operation to the engine.
    func answerPermission(_ request: Boss_Client_V1_AnswerPermissionRequest) async throws {
        try await channel.call(retry: .never) { client in
            _ = try await Boss_Client_V1_CoordinatorService.Client(wrapping: client).answerPermission(request)
        }
    }

    func history(_ request: Boss_Client_V1_ListHistoryRequest) async throws -> Boss_Client_V1_ListHistoryResponse {
        try await channel.call(retry: .interactive) { client in
            try await Boss_Client_V1_CoordinatorService.Client(wrapping: client).listHistory(request)
        }
    }
}
