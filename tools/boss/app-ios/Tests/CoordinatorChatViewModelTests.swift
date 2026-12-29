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
        /// When set, uploads wait for it to finish.
        var uploadGate: AsyncStream<Void>?
        var answerError: RPCError?
        var stopError: RPCError?
        var stopResponse = Boss_Client_V1_StopTurnResponse()
        var stopGate: AsyncStream<Void>?
        var pages: [Boss_Client_V1_ListHistoryResponse] = []

        var subscriptions: [Subscription] = []
        var sent: [Boss_Client_V1_SendMessageRequest] = []
        var uploads: [Boss_Client_V1_UploadChatImageRequest] = []
        var fetchedImages: [(instanceID: String, generationID: String, imageID: String)] = []
        var answers: [Boss_Client_V1_AnswerPermissionRequest] = []
        var stops: [Boss_Client_V1_StopTurnRequest] = []
        var historyRequests: [Boss_Client_V1_ListHistoryRequest] = []
        var supportsClearing = true
        var clearError: RPCError?
        var clears: [(instanceID: String, cleared: Bool)] = []
        var historyGate: AsyncStream<Void>?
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
        if let gate = script.withLock({ $0.uploadGate }) {
            for await _ in gate {}
        }
        if let error { throw error }
        var image = Boss_Client_V1_ChatImage()
        image.imageID = "image-\(count)"
        return image
    }

    func imageData(instanceID: String, generationID: String, imageID: String) async throws -> Data {
        script.withLock {
            $0.fetchedImages.append((instanceID: instanceID, generationID: generationID, imageID: imageID))
        }
        return Data("\(instanceID)/\(generationID)/\(imageID)".utf8)
    }

    func answerPermission(_ request: Boss_Client_V1_AnswerPermissionRequest) async throws {
        let error = script.withLock { script -> RPCError? in
            script.answers.append(request)
            return script.answerError
        }
        if let error { throw error }
    }

    func stopTurn(_ request: Boss_Client_V1_StopTurnRequest) async throws -> Boss_Client_V1_StopTurnResponse {
        let (error, response, gate) = script.withLock {
            script -> (RPCError?, Boss_Client_V1_StopTurnResponse, AsyncStream<Void>?) in
            script.stops.append(request)
            return (script.stopError, script.stopResponse, script.stopGate)
        }
        if let gate {
            for await _ in gate {}
        }
        if let error { throw error }
        return response
    }

    func history(_ request: Boss_Client_V1_ListHistoryRequest) async throws -> Boss_Client_V1_ListHistoryResponse {
        if let gate = script.withLock({ $0.historyGate }) {
            for await _ in gate {}
        }
        return script.withLock { script in
            script.historyRequests.append(request)
            return script.pages.isEmpty ? Boss_Client_V1_ListHistoryResponse() : script.pages.removeFirst()
        }
    }

    func supportsClearing() async -> Bool { script.withLock { $0.supportsClearing } }

    func setCleared(_ cleared: Bool, instanceID: String) async throws {
        let error = script.withLock { script -> RPCError? in
            script.clears.append((instanceID: instanceID, cleared: cleared))
            return script.clearError
        }
        if let error { throw error }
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
    private func goLive(
        _ chat: CoordinatorChatViewModel,
        _ items: [Boss_Client_V1_ChatItem],
        phase: Boss_Client_V1_ConversationPhase = .idle
    ) async {
        chat.activate()
        await wait { !subscriptions.isEmpty }
        push(snapshot: items, to: subscriptions[0], phase: phase)
        await wait { chat.store.status == .live }
    }

    private func push(
        snapshot items: [Boss_Client_V1_ChatItem],
        to subscription: FakeChatTransport.Subscription,
        phase: Boss_Client_V1_ConversationPhase = .idle,
        epochID: String = "generation-live",
        cancelRequested: Bool = false,
        cleared: Bool = false,
        viewRevision: UInt64 = 0
    ) {
        var cursor = Boss_Client_V1_Cursor()
        cursor.epochID = epochID
        cursor.seq = 10
        var snapshot = Boss_Client_V1_ConversationSnapshot()
        snapshot.items = items
        snapshot.state.phase = phase
        snapshot.state.cancelRequested = cancelRequested
        snapshot.state.cleared = cleared
        snapshot.state.viewRevision = viewRevision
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
            $0.uploadError = RPCError(code: .invalidArgument, message: "image attachments rejected: 0:too_large")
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

    /// Makes uploads wait until the returned continuation finishes.
    private func holdUploads() -> AsyncStream<Void>.Continuation {
        let (gate, release) = AsyncStream.makeStream(of: Void.self)
        transport.script.withLock { $0.uploadGate = gate }
        return release
    }

    /// Sends a photo whose upload is held, then a text follow-up.
    private func sendPhotoThenText(
        _ chat: CoordinatorChatViewModel
    ) async -> (photo: Task<Void, Never>?, text: Task<Void, Never>?) {
        chat.draft = "photo"
        await chat.addAttachment(png)
        let photo = chat.send()
        await wait { transport.script.withLock { $0.uploads.count } == 1 }
        chat.draft = "follow-up"
        return (photo, chat.send())
    }

    func testAFollowUpWaitsForTheMessageStillUploading() async {
        let release = holdUploads()
        let chat = model()
        let sends = await sendPhotoThenText(chat)
        try? await Task.sleep(for: .milliseconds(50))
        XCTAssertTrue(transport.script.withLock { $0.sent }.isEmpty)

        release.finish()
        await sends.photo?.value
        await sends.text?.value

        XCTAssertEqual(transport.script.withLock { $0.sent }.map(\.text), ["photo", "follow-up"])
    }

    func testAFollowUpIsHeldWhenTheMessageBeforeItFails() async throws {
        let release = holdUploads()
        transport.script.withLock { $0.sendErrors = [RPCError(code: .unavailable, message: "down")] }
        let chat = model()
        let sends = await sendPhotoThenText(chat)
        release.finish()
        await sends.photo?.value
        await sends.text?.value

        XCTAssertEqual(transport.script.withLock { $0.sent }.map(\.text), ["photo"])
        XCTAssertEqual(chat.outbox.count, 2)
        for message in chat.outbox {
            guard case .failed = message.state else { return XCTFail("not failed: \(message.text)") }
        }

        for message in chat.outbox { await chat.retry(message.id)?.value }
        XCTAssertEqual(transport.script.withLock { $0.sent }.map(\.text), ["photo", "photo", "follow-up"])
    }

    func testStoppingCancelsSendsStillInFlight() async {
        let release = holdUploads()
        let chat = model()
        let sends = await sendPhotoThenText(chat)

        chat.stop()
        await sends.photo?.value
        await sends.text?.value
        release.finish()

        XCTAssertTrue(transport.script.withLock { $0.sent }.isEmpty)
    }

    func testARefusalAfterSwitchingReturnsToTheCoordinatorItWasSentTo() async {
        let release = holdUploads()
        transport.script.withLock {
            $0.uploadError = RPCError(code: .invalidArgument, message: "image attachments rejected: 0:too_large")
        }
        let chat = model()
        chat.draft = "for mobile"
        await chat.addAttachment(png)
        let send = chat.send()
        await wait { transport.script.withLock { $0.uploads.count } == 1 }

        chat.select(.main)
        chat.draft = "for main"
        release.finish()
        await send?.value

        XCTAssertEqual(chat.draft, "for main")
        XCTAssertTrue(chat.attachments.isEmpty)
        XCTAssertNil(chat.composerError)
        chat.select(.mobile)
        XCTAssertEqual(chat.draft, "for mobile")
        XCTAssertEqual(chat.attachments.count, 1)
        XCTAssertEqual(Array(chat.attachmentProblems.values), ["Larger than 3.75 MB"])
    }

    func testAnUnreadablePhotoIsStillReportedAfterLaterOnesLoad() async {
        let chat = model()
        let data = png
        await chat.addAttachments([{ nil }, { data }])

        XCTAssertEqual(chat.attachments.count, 1)
        XCTAssertEqual(chat.composerError, "Could not read that photo.")
    }

    func testAnImageStreamMustAddUpToItsDeclaredLength() throws {
        var chunk = Boss_Client_V1_ChatImageChunk()
        chunk.image.byteLen = 3
        chunk.data = Data([1, 2])
        chunk.eof = true
        var short = ChatImageAssembly()
        try short.append(chunk)
        XCTAssertThrowsError(try short.image())

        chunk.image.byteLen = 2
        var whole = ChatImageAssembly()
        try whole.append(chunk)
        XCTAssertEqual(try whole.image(), Data([1, 2]))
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

    func testStopTargetsTheSelectedInstanceAndIgnoresRepeatedTaps() async {
        let (gate, release) = AsyncStream.makeStream(of: Void.self)
        transport.script.withLock { $0.stopGate = gate }
        let chat = model()
        await goLive(chat, [], phase: .working)
        XCTAssertTrue(chat.canStopTurn)

        let first = chat.stopTurn()
        XCTAssertEqual(chat.stopState, .stopping)
        XCTAssertNil(chat.stopTurn())

        // Switching away must not leak Mobile's in-flight stop onto Main.
        chat.select(.main)
        XCTAssertNil(chat.stopState)
        chat.select(.mobile)
        XCTAssertEqual(chat.stopState, .stopping)

        release.finish()
        await first?.value

        let stops = transport.script.withLock { $0.stops }
        XCTAssertEqual(stops.map(\.instanceID), ["device:device-1"])
        XCTAssertEqual(stops.map(\.generationID), ["generation-live"])
        XCTAssertNil(chat.stopState)
    }

    func testStopAlsoTargetsMainWhenMainIsSelected() async {
        let chat = model()
        await goLive(chat, [], phase: .idle)
        chat.select(.main)
        await wait { subscriptions.count == 2 }
        push(snapshot: [], to: subscriptions[1], phase: .waitingForPermission)
        await wait { chat.canStopTurn }

        await chat.stopTurn()?.value

        let stops = transport.script.withLock { $0.stops }
        XCTAssertEqual(stops.map(\.instanceID), ["main"])
        XCTAssertEqual(stops.map(\.generationID), ["generation-live"])
    }

    func testAFailedStopIsShownInlineOnlyOnThatInstance() async {
        transport.script.withLock { $0.stopError = RPCError(code: .unavailable, message: "down") }
        let chat = model()
        await goLive(chat, [], phase: .working)

        await chat.stopTurn()?.value
        XCTAssertEqual(chat.stopState, .failed("Could not reach the engine."))

        chat.select(.main)
        XCTAssertNil(chat.stopState)
        chat.select(.mobile)
        XCTAssertEqual(chat.stopState, .failed("Could not reach the engine."))
    }

    func testStoppingATurnThatAlreadyFinishedIsNotAnError() async {
        var response = Boss_Client_V1_StopTurnResponse()
        response.cancelledTurn = false
        transport.script.withLock { $0.stopResponse = response }
        let chat = model()
        await goLive(chat, [], phase: .working)

        await chat.stopTurn()?.value
        XCTAssertNil(chat.stopState)
    }

    func testStopReturnsWithdrawnDraftsToTheStoppedInstanceComposer() async throws {
        let (gate, release) = AsyncStream.makeStream(of: Void.self)
        let chat = model()
        await goLive(chat, [], phase: .working)

        // Send a queued message with a local image while the turn is running.
        chat.draft = "first queued"
        await chat.addAttachment(png)
        await chat.send()?.value
        let localID = try XCTUnwrap(chat.outbox.first?.id)
        XCTAssertEqual(chat.pendingMessages.map(\.text), ["first queued"])

        // Leave an unsent draft in Mobile's composer.
        chat.draft = "existing draft"

        var first = Boss_Client_V1_ReturnedDraft()
        first.clientMessageID = localID
        first.text = "first queued"
        var firstImage = Boss_Client_V1_ChatImage()
        firstImage.imageID = "img-local"
        firstImage.mimeType = "image/png"
        first.images = [firstImage]

        // A second queued message with no local outbox entry (e.g. from another client).
        var second = Boss_Client_V1_ReturnedDraft()
        second.text = "second queued"
        var secondImage = Boss_Client_V1_ChatImage()
        secondImage.imageID = "img-remote"
        secondImage.mimeType = "image/png"
        secondImage.filename = "remote.png"
        second.images = [secondImage]

        var response = Boss_Client_V1_StopTurnResponse()
        response.cancelledTurn = true
        response.returnedToComposer = [first, second]
        transport.script.withLock {
            $0.stopResponse = response
            $0.stopGate = gate
        }

        let stop = chat.stopTurn()
        // Switch away before StopTurn replies; drafts must still go back to Mobile.
        chat.select(.main)
        chat.draft = "main draft"

        release.finish()
        await stop?.value

        XCTAssertEqual(chat.draft, "main draft")
        XCTAssertTrue(chat.attachments.isEmpty)

        chat.select(.mobile)
        XCTAssertTrue(chat.pendingMessages.isEmpty)
        XCTAssertTrue(chat.outbox.isEmpty)
        XCTAssertEqual(chat.draft, "first queued\nsecond queued\nexisting draft")
        XCTAssertEqual(chat.attachments.map(\.uploadedImageID), ["img-local", "img-remote"])
        XCTAssertEqual(chat.attachments[0].data, png)
        XCTAssertEqual(chat.attachments[1].filename, "remote.png")
        XCTAssertEqual(
            transport.script.withLock { $0.fetchedImages.map(\.imageID) }, ["img-remote"])
    }

    func testAFailedStopClearsWhenLeavingWorkingAndDoesNotReappear() async {
        transport.script.withLock { $0.stopError = RPCError(code: .unavailable, message: "down") }
        let chat = model()
        await goLive(chat, [], phase: .working)

        await chat.stopTurn()?.value
        XCTAssertEqual(chat.stopState, .failed("Could not reach the engine."))

        push(snapshot: [], to: subscriptions[0], phase: .idle)
        await wait { chat.store.projection.state.phase == .idle }
        XCTAssertNil(chat.stopState)

        // Yield once so observation tracking clears the stored failure.
        try? await Task.sleep(for: .milliseconds(10))
        push(snapshot: [], to: subscriptions[0], phase: .working)
        await wait { chat.store.projection.state.phase == .working }
        XCTAssertNil(chat.stopState)
    }

    func testAnInFlightStopForAnOldGenerationDoesNotBlockOrFailTheNewOne() async {
        let (oldGate, oldRelease) = AsyncStream.makeStream(of: Void.self)
        transport.script.withLock {
            $0.stopGate = oldGate
            $0.stopError = RPCError(code: .unavailable, message: "old failure")
        }
        let chat = model()
        await goLive(chat, [], phase: .working)

        let oldStop = chat.stopTurn()
        XCTAssertEqual(chat.stopState, .stopping)

        push(snapshot: [], to: subscriptions[0], phase: .working, epochID: "generation-next")
        await wait { chat.store.projection.epochID == "generation-next" }
        XCTAssertNil(chat.stopState)

        let (newGate, newRelease) = AsyncStream.makeStream(of: Void.self)
        transport.script.withLock { $0.stopGate = newGate }
        let newStop = chat.stopTurn()
        XCTAssertNotNil(newStop)
        XCTAssertEqual(chat.stopState, .stopping)

        // Completing the old generation's stop must not overwrite the new generation's state.
        oldRelease.finish()
        await oldStop?.value
        XCTAssertEqual(chat.stopState, .stopping)

        transport.script.withLock { $0.stopError = nil }
        newRelease.finish()
        await newStop?.value
    }

    func testFailedPreconditionIsShownWhileTheGenerationIsStillWorking() async {
        transport.script.withLock {
            $0.stopError = RPCError(code: .failedPrecondition, message: "the chat backend is not running")
        }
        let chat = model()
        await goLive(chat, [], phase: .working)

        await chat.stopTurn()?.value
        XCTAssertEqual(chat.stopState, .failed("the chat backend is not running"))
    }

    func testFailedPreconditionIsSuppressedAfterTheGenerationMovesOn() async {
        let (gate, release) = AsyncStream.makeStream(of: Void.self)
        transport.script.withLock {
            $0.stopGate = gate
            $0.stopError = RPCError(
                code: .failedPrecondition,
                message: "generation_id does not match the live coordinator instance")
        }
        let chat = model()
        await goLive(chat, [], phase: .working)

        let stop = chat.stopTurn()
        push(snapshot: [], to: subscriptions[0], phase: .idle, epochID: "generation-next")
        await wait { chat.store.projection.epochID == "generation-next" }

        release.finish()
        await stop?.value
        XCTAssertNil(chat.stopState)
    }

    func testCancelRequestedShowsStoppingAndDisablesStopTurn() async {
        let chat = model()
        await goLive(chat, [], phase: .working)
        push(snapshot: [], to: subscriptions[0], phase: .working, cancelRequested: true)
        await wait { chat.store.projection.state.cancelRequested }

        XCTAssertTrue(chat.isStopping)
        XCTAssertFalse(chat.canStopTurn)
        XCTAssertNil(chat.stopTurn())
    }

    func testCanStopTurnRequiresAGenerationID() async {
        let chat = model()
        await goLive(chat, [], phase: .working)
        push(snapshot: [], to: subscriptions[0], phase: .working, epochID: "")
        await wait { chat.store.projection.epochID == "" }

        XCTAssertFalse(chat.canStopTurn)
        XCTAssertNil(chat.stopTurn())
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

    // MARK: - Clearing

    /// A live chat with one message on screen and one older one read back.
    private func chatWithHistory() async -> CoordinatorChatViewModel {
        transport.script.withLock {
            $0.pages = [
                ChatItems.page(session: "s", startedAtMs: 1, [ChatItems.message("m1", seq: 1)], next: "")
            ]
        }
        let chat = model()
        await chat.refreshClearSupport()
        await goLive(chat, [ChatItems.message("m2", seq: 2)])
        await chat.loadOlder()?.value
        XCTAssertEqual(chat.rows.map(\.id), ["session/s", "s/m1", "m2"])
        return chat
    }

    func testClearingDropsWhatWasShownAndShowingEarlierAsksForItBack() async {
        let chat = await chatWithHistory()
        chat.draft = "half typed"
        XCTAssertFalse(chat.canShowEarlierMessages)

        await chat.clearChat()?.value
        push(snapshot: [], to: subscriptions[0], cleared: true, viewRevision: 1)
        await wait { chat.canShowEarlierMessages }

        XCTAssertTrue(chat.rows.isEmpty)
        XCTAssertEqual(chat.draft, "half typed")
        XCTAssertTrue(chat.needsHistoryProbe)
        await chat.loadOlder()?.value
        XCTAssertTrue(chat.history.isExhausted)
        XCTAssertFalse(chat.needsHistoryProbe)
        XCTAssertEqual(transport.script.withLock { $0.historyRequests.last?.pageToken }, "")

        await chat.showEarlierMessages()?.value
        push(snapshot: [ChatItems.message("m2", seq: 2)], to: subscriptions[0], viewRevision: 2)
        await wait { !chat.canShowEarlierMessages }

        XCTAssertEqual(chat.rows.map(\.id), ["m2"])
        XCTAssertFalse(chat.history.isExhausted, "older sessions can be read again")
        let clears = transport.script.withLock { $0.clears }
        XCTAssertEqual(clears.map(\.cleared), [true, false])
        XCTAssertEqual(clears.map(\.instanceID), ["device:device-1", "device:device-1"])
    }

    func testAPageReadAcrossAClearIsDropped() async {
        let (gate, release) = AsyncStream.makeStream(of: Void.self)
        transport.script.withLock {
            $0.historyGate = gate
            $0.pages = [
                ChatItems.page(session: "s", startedAtMs: 1, [ChatItems.message("m1", seq: 1)], next: "")
            ]
        }
        let chat = model()
        await goLive(chat, [])
        let read = chat.loadOlder()

        push(snapshot: [], to: subscriptions[0], cleared: true, viewRevision: 1)
        await wait { chat.store.projection.state.cleared }
        release.finish()
        await read?.value

        XCTAssertTrue(chat.rows.isEmpty)
        XCTAssertFalse(chat.historyLoading)
    }

    func testAClearWhileNothingRunsDropsTheHeldMessages() async {
        let chat = model()
        await goLive(chat, [ChatItems.message("m1", seq: 1)])

        var frame = Boss_Client_V1_ConversationFrame()
        frame.state.cleared = true
        frame.state.viewRevision = 1
        subscriptions[0].frames.yield(frame)
        await wait { chat.store.projection.state.cleared }

        XCTAssertTrue(chat.rows.isEmpty)
        let request = chat.store.projection.watchRequest(instanceID: "main")
        XCTAssertFalse(request.hasResumeCursor, "the next session must send a snapshot")
        XCTAssertEqual(request.viewRevision, 1)
    }

    func testResubscribingNamesTheViewRevisionHeld() async {
        let chat = model()
        await goLive(chat, [])
        push(snapshot: [], to: subscriptions[0], cleared: true, viewRevision: 3)
        await wait { chat.store.projection.state.viewRevision == 3 }

        let request = chat.store.projection.watchRequest(instanceID: "main")
        XCTAssertEqual(request.viewRevision, 3)
        XCTAssertEqual(request.resumeCursor.epochID, "generation-live")
    }

    func testAnEngineWithoutClearingOffersNeitherAction() async {
        transport.script.withLock { $0.supportsClearing = false }
        let chat = model()
        await chat.refreshClearSupport()
        await goLive(chat, [])

        XCTAssertFalse(chat.canClearChat)
        XCTAssertFalse(chat.canShowEarlierMessages)
        XCTAssertNil(chat.clearChat())
    }

    func testARefusedClearIsReportedInTheChat() async {
        transport.script.withLock { $0.clearError = RPCError(code: .unavailable, message: "down") }
        let chat = await chatWithHistory()

        await chat.clearChat()?.value

        XCTAssertEqual(chat.clearError, "Could not clear the chat. Could not reach the engine.")
        XCTAssertEqual(chat.rows.map(\.id), ["session/s", "s/m1", "m2"])
    }

    /// The `scenePhase` path: `AppModel` drops the connection and the chat
    /// subscribes again from where it was.
    func testReturningToTheForegroundResubscribesFromTheCursor() async throws {
        let app = AppModel(
            store: StaticCredentialsStore(credentials: SimulatorCapture.fixtureCredentials),
            runWatch: false,
            chatTransport: transport,
            productSelectionStore: MemoryProductSelectionStore())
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
