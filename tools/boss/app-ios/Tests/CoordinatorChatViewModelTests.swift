import BossClientKit
import BossClientProtocol
import CoreGraphics
import Foundation
import GRPCCore
import SwiftUI
import Synchronization
import XCTest

@testable import BossIOS

/// A scripted engine. Conversation frames are pushed by the test.
private final class FakeChatTransport: CoordinatorChatTransport, Sendable {
    struct Subscription {
        let instanceID: String
        let cursor: Boss_Client_V1_Cursor?
        let frames: AsyncStream<Boss_Client_V1_ConversationFrame>.Continuation
    }

    struct Script {
        var instances = ["main", "device:device-1"]
        var sendErrors: [RPCError] = []
        var uploadError: RPCError?
        var answerError: RPCError?
        var pages: [Boss_Client_V1_ListHistoryResponse] = []

        var subscriptions: [Subscription] = []
        var sent: [Boss_Client_V1_SendMessageRequest] = []
        var uploads: [Boss_Client_V1_UploadChatImageRequest] = []
        var answers: [Boss_Client_V1_AnswerPermissionRequest] = []
        var historyRequests: [Boss_Client_V1_ListHistoryRequest] = []
    }

    let script = Mutex(Script())

    @MainActor func conversation(instanceID: String) -> CoordinatorStreamStore {
        CoordinatorStreamStore(projection: ConversationProjection()) { cursor, deliver in
            let (frames, continuation) = AsyncStream.makeStream(of: Boss_Client_V1_ConversationFrame.self)
            self.script.withLock {
                $0.subscriptions.append(
                    Subscription(instanceID: instanceID, cursor: cursor, frames: continuation))
            }
            for await frame in frames {
                guard await deliver(frame) else { return }
            }
            try await Task.sleep(for: .seconds(3600))
        }
    }

    func listInstances() async throws -> [Boss_Client_V1_CoordinatorInstance] {
        script.withLock { $0.instances }.map { id in
            var instance = Boss_Client_V1_CoordinatorInstance()
            instance.instanceID = id
            return instance
        }
    }

    func sendMessage(_ request: Boss_Client_V1_SendMessageRequest) async throws {
        let error = script.withLock { script -> RPCError? in
            script.sent.append(request)
            return script.sendErrors.isEmpty ? nil : script.sendErrors.removeFirst()
        }
        if let error { throw error }
    }

    func uploadImage(_ request: Boss_Client_V1_UploadChatImageRequest) async throws -> Boss_Client_V1_ChatImage {
        let (error, count) = script.withLock { script -> (RPCError?, Int) in
            script.uploads.append(request)
            return (script.uploadError, script.uploads.count)
        }
        if let error { throw error }
        var image = Boss_Client_V1_ChatImage()
        image.imageID = "image-\(count)"
        return image
    }

    func imageData(instanceID: String, generationID: String, imageID: String) async throws -> Data {
        Data("\(instanceID)/\(generationID)/\(imageID)".utf8)
    }

    func answerPermission(_ request: Boss_Client_V1_AnswerPermissionRequest) async throws {
        let error = script.withLock { script -> RPCError? in
            script.answers.append(request)
            return script.answerError
        }
        if let error { throw error }
    }

    func history(_ request: Boss_Client_V1_ListHistoryRequest) async throws -> Boss_Client_V1_ListHistoryResponse {
        script.withLock { script in
            script.historyRequests.append(request)
            return script.pages.isEmpty ? Boss_Client_V1_ListHistoryResponse() : script.pages.removeFirst()
        }
    }
}

@MainActor
final class CoordinatorChatViewModelTests: XCTestCase {
    private let transport = FakeChatTransport()

    private func model() -> CoordinatorChatViewModel {
        CoordinatorChatViewModel(deviceID: "device-1", transport: transport)
    }

    private func wait(
        _ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line
    ) async {
        let deadline = ContinuousClock.now + .seconds(5)
        while !condition() {
            guard ContinuousClock.now < deadline else { return XCTFail("timed out", file: file, line: line) }
            try? await Task.sleep(for: .milliseconds(5))
        }
    }

    private var subscriptions: [FakeChatTransport.Subscription] {
        transport.script.withLock { $0.subscriptions }
    }

    /// Activates the chat and sends it a snapshot of `items`, caught up.
    private func goLive(_ chat: CoordinatorChatViewModel, _ items: [Boss_Client_V1_ChatItem]) async {
        chat.activate()
        await wait { !subscriptions.isEmpty }
        push(snapshot: items, to: subscriptions[0])
        await wait { chat.store.status == .live }
    }

    private func push(snapshot items: [Boss_Client_V1_ChatItem], to subscription: FakeChatTransport.Subscription) {
        var cursor = Boss_Client_V1_Cursor()
        cursor.epochID = "generation-live"
        cursor.seq = 10
        var snapshot = Boss_Client_V1_ConversationSnapshot()
        snapshot.items = items
        for body: Boss_Client_V1_ConversationFrame.OneOf_Body in [
            .snapshot(snapshot), .caughtUp(Boss_Client_V1_CaughtUp()),
        ] {
            var frame = Boss_Client_V1_ConversationFrame()
            frame.cursor = cursor
            frame.body = body
            subscription.frames.yield(frame)
        }
    }

    private var png: Data { FixtureChatTransport.png(width: 16, height: 16) }

    func testNothingIsDialedBeforeTheViewActivatesTheChat() async {
        let chat = model()
        chat.resume()
        XCTAssertNil(chat.loadOlder())
        try? await Task.sleep(for: .milliseconds(50))
        XCTAssertTrue(subscriptions.isEmpty)
    }

    func testMessagesGoToThePhonesOwnCoordinatorUntilMainIsChosen() async {
        let chat = model()
        chat.draft = "  hello  "
        await chat.send()?.value
        chat.select(.main)
        chat.draft = "there"
        await chat.send()?.value

        let sent = transport.script.withLock { $0.sent }
        XCTAssertEqual(sent.map(\.instanceID), ["device:device-1", "main"])
        XCTAssertEqual(sent.map(\.text), ["hello", "there"])
        XCTAssertEqual(chat.pendingMessages.map(\.text), ["there"])
    }

    func testOnlyMainIsOfferedWhenTheEngineHasNoInstanceForThisPhone() async {
        transport.script.withLock { $0.instances = ["main"] }
        let chat = model()
        await chat.refreshInstances().value
        XCTAssertEqual(chat.availableInstances, [.main])
        XCTAssertEqual(chat.selected, .main)
    }

    func testImagesUploadFirstAndTheMessageNamesThem() async {
        let chat = model()
        await chat.addAttachment(png)
        await chat.addAttachment(png)
        await chat.send()?.value

        let script = transport.script.withLock { ($0.uploads, $0.sent) }
        XCTAssertEqual(script.0.count, 2)
        XCTAssertEqual(Set(script.0.map(\.clientUploadID)).count, 2)
        XCTAssertEqual(script.1.first?.images.map(\.uploadedImageID), ["image-1", "image-2"])
        XCTAssertTrue(chat.attachments.isEmpty)
        XCTAssertEqual(chat.outbox.map(\.state), [.sent])
    }

    func testAFailedSendIsKeptAndRetriedAsTheSameMessage() async throws {
        transport.script.withLock { $0.sendErrors = [RPCError(code: .unavailable, message: "down")] }
        let chat = model()
        chat.draft = "hello"
        await chat.send()?.value
        XCTAssertEqual(chat.outbox.map(\.state), [.failed("Could not reach the engine.")])

        let id = try XCTUnwrap(chat.outbox.first?.id)
        await chat.retry(id)?.value

        let sent = transport.script.withLock { $0.sent }
        XCTAssertEqual(sent.map(\.clientMessageID), [id, id])
        XCTAssertEqual(chat.outbox.map(\.state), [.sent])
    }

    func testAnOversizeRefusalReturnsTheMessageAndMarksItsChip() async {
        transport.script.withLock {
            $0.uploadError = RPCError(code: .invalidArgument, message: "image attachments rejected: 0:TooLarge")
        }
        let chat = model()
        chat.draft = "look"
        await chat.addAttachment(png)
        await chat.send()?.value

        XCTAssertTrue(chat.outbox.isEmpty)
        XCTAssertEqual(chat.draft, "look")
        XCTAssertEqual(chat.attachments.count, 1)
        XCTAssertEqual(Array(chat.attachmentProblems.values), ["Larger than 3.75 MB"])
        XCTAssertFalse(chat.canSend)

        chat.removeAttachment(chat.attachments[0].id)
        XCTAssertTrue(chat.canSend)
    }

    func testASentMessageStopsBeingPendingOnceTheConversationHasIt() async throws {
        let chat = model()
        await goLive(chat, [])
        chat.draft = "hello"
        await chat.send()?.value
        XCTAssertEqual(chat.pendingMessages.count, 1)

        var item = ChatItems.message("m1", seq: 11, role: .user, "hello")
        guard case .message(var message) = item.body else { return XCTFail("not a message") }
        message.clientMessageID = try XCTUnwrap(chat.outbox.first?.id)
        item.body = .message(message)
        push(snapshot: [item], to: subscriptions[0])
        await wait { chat.pendingMessages.isEmpty }

        chat.pruneOutbox()
        XCTAssertTrue(chat.outbox.isEmpty)
    }

    func testAPermissionIsAnsweredOnceForTheLiveGeneration() async {
        let chat = model()
        await goLive(chat, [])

        let first = chat.answerPermission("request", optionID: "allow", generationID: "generation-live")
        XCTAssertNil(chat.answerPermission("request", optionID: "reject", generationID: "generation-live"))
        await first?.value

        let answers = transport.script.withLock { $0.answers }
        XCTAssertEqual(answers.map(\.instanceID), ["device:device-1"])
        XCTAssertEqual(answers.map(\.generationID), ["generation-live"])
        XCTAssertEqual(answers.map(\.optionID), ["allow"])
        XCTAssertEqual(chat.permissionAnswer("request", generationID: "generation-live"), .answered)
    }

    func testAPermissionAnsweredElsewhereIsNotAnError() async {
        transport.script.withLock { $0.answerError = RPCError(code: .alreadyExists, message: "answered") }
        let chat = model()
        await chat.answerPermission("request", optionID: "allow", generationID: "g")?.value
        XCTAssertEqual(chat.permissionAnswer("request", generationID: "g"), .answered)
    }

    func testScrollingBackReadsPastWhatIsAlreadyOnScreen() async {
        let live = ChatItems.message("m2", seq: 2)
        transport.script.withLock {
            $0.pages = [
                ChatItems.page(session: "s", startedAtMs: 1, [live], next: "older"),
                ChatItems.page(session: "s", startedAtMs: 1, [ChatItems.message("m1", seq: 1)], next: "oldest"),
            ]
        }
        let chat = model()
        await goLive(chat, [live])
        await chat.loadOlder()?.value

        let requests = transport.script.withLock { $0.historyRequests }
        XCTAssertEqual(requests.map(\.pageToken), ["", "older"])
        XCTAssertEqual(requests.map(\.instanceID), ["device:device-1", "device:device-1"])
        XCTAssertEqual(chat.rows.map(\.id), ["session/s", "s/m1", "m2"])
        XCTAssertFalse(chat.history.isExhausted)
        XCTAssertFalse(chat.historyLoading)
    }

    func testChangingTheProductStartsHistoryAgain() async {
        transport.script.withLock {
            $0.pages = [
                ChatItems.page(session: "s", startedAtMs: 1, [ChatItems.message("m1", seq: 1)], next: "older")
            ]
        }
        let chat = model()
        await goLive(chat, [])
        await chat.loadOlder()?.value
        XCTAssertFalse(chat.rows.isEmpty)

        chat.selectHistoryProduct("product-1")
        XCTAssertTrue(chat.rows.isEmpty)
        await wait { !chat.historyLoading }

        let last = transport.script.withLock { $0.historyRequests.last }
        XCTAssertEqual(last?.productID, "product-1")
        XCTAssertEqual(last?.pageToken, "")
    }

    /// The `scenePhase` path: `AppModel` drops the connection and the chat
    /// subscribes again from where it was.
    func testReturningToTheForegroundResubscribesFromTheCursor() async throws {
        let app = AppModel(
            store: StaticCredentialsStore(credentials: SimulatorCapture.fixtureCredentials),
            runWatch: false,
            chatTransport: transport)
        app.start()
        let chat = try XCTUnwrap(app.chat)
        await goLive(chat, [])

        app.handleScenePhase(.active)
        await wait { subscriptions.count == 2 }

        XCTAssertNil(subscriptions[0].cursor)
        XCTAssertEqual(subscriptions[1].cursor?.epochID, "generation-live")
        XCTAssertEqual(subscriptions[1].cursor?.seq, 10)

        app.unpair()
        XCTAssertNil(app.chat)
    }
}

private struct StaticCredentialsStore: CredentialsStore {
    let credentials: EngineCredentials

    func load() throws -> EngineCredentials? { credentials }
    func save(_ credentials: EngineCredentials) throws {}
    func delete() throws {}
}
