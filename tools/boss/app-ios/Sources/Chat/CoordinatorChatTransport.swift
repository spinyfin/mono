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
    func stopTurn(_ request: Boss_Client_V1_StopTurnRequest) async throws -> Boss_Client_V1_StopTurnResponse
    func history(_ request: Boss_Client_V1_ListHistoryRequest) async throws -> Boss_Client_V1_ListHistoryResponse
    /// Whether the connected engine can clear a chat.
    func supportsClearing() async -> Bool
    /// Hides everything the chat shows now, or with `false` brings it back.
    func setCleared(_ cleared: Bool, instanceID: String) async throws
}

/// The image stream ended early, skipped bytes or did not add up to the image's size.
struct IncompleteChatImage: Error {}

/// Joins a `GetChatImage` stream, refusing anything but the whole image.
struct ChatImageAssembly {
    private var assembly = ImageStreamAssembly()

    mutating func append(_ chunk: Boss_Client_V1_ChatImageChunk) throws {
        do {
            try assembly.append(
                offset: chunk.offset,
                data: chunk.data,
                declaredLength: chunk.hasImage ? chunk.image.byteLen : nil,
                eof: chunk.eof
            )
        } catch is IncompleteImageStream {
            throw IncompleteChatImage()
        }
    }

    func image() throws -> Data {
        do {
            return try assembly.image()
        } catch is IncompleteImageStream {
            throw IncompleteChatImage()
        }
    }
}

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
                    var assembly = ChatImageAssembly()
                    for try await chunk in response.messages {
                        try assembly.append(chunk)
                    }
                    return try assembly.image()
                }
        }
    }

    // Not repeated: a second answer is a different operation to the engine.
    func answerPermission(_ request: Boss_Client_V1_AnswerPermissionRequest) async throws {
        try await channel.call(retry: .never) { client in
            _ = try await Boss_Client_V1_CoordinatorService.Client(wrapping: client).answerPermission(request)
        }
    }

    // Not repeated: StopTurn cancels the running turn and withdraws queued drafts once.
    func stopTurn(_ request: Boss_Client_V1_StopTurnRequest) async throws -> Boss_Client_V1_StopTurnResponse {
        try await channel.call(retry: .never) { client in
            try await Boss_Client_V1_CoordinatorService.Client(wrapping: client).stopTurn(request)
        }
    }

    func history(_ request: Boss_Client_V1_ListHistoryRequest) async throws -> Boss_Client_V1_ListHistoryResponse {
        try await channel.call(retry: .interactive) { client in
            try await Boss_Client_V1_CoordinatorService.Client(wrapping: client).listHistory(request)
        }
    }

    func supportsClearing() async -> Bool {
        await channel.serverInfo?.capabilities.contains("chat-clear/1") ?? false
    }

    // Not repeated: clearing again later would hide what arrived in between.
    func setCleared(_ cleared: Bool, instanceID: String) async throws {
        var request = Boss_Client_V1_SetConversationClearedRequest()
        request.instanceID = instanceID
        request.cleared = cleared
        try await channel.call(retry: .never) { [request] client in
            _ = try await Boss_Client_V1_CoordinatorService.Client(wrapping: client)
                .setConversationCleared(request)
        }
    }
}
