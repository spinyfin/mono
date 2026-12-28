// Fixtures never ship to a physical device. macOS is included for unit tests.
#if targetEnvironment(simulator) || os(macOS)
import BossClientKit
import BossClientProtocol
import CoreGraphics
import Foundation
import GRPCCore
import ImageIO
import Synchronization
import UniformTypeIdentifiers

private final class FixtureChatTransportState: Sendable {
    private struct State: Sendable {
        var delivery: (@Sendable (Boss_Client_V1_ConversationFrame) async -> Bool)?
        var historyPage = 0
        var imageRequests: [String] = []
        var viewRevision: UInt64 = 0
    }

    private let state = Mutex<State>(State())

    func setDelivery(_ delivery: @escaping @Sendable (Boss_Client_V1_ConversationFrame) async -> Bool) {
        state.withLock { $0.delivery = delivery }
    }

    func clearDelivery() {
        state.withLock { $0.delivery = nil }
    }

    func deliver(_ frame: Boss_Client_V1_ConversationFrame) async -> Bool {
        let delivery = state.withLock { $0.delivery }
        return await delivery?(frame) ?? false
    }

    func nextHistoryPage() -> Int {
        state.withLock {
            $0.historyPage += 1
            return $0.historyPage
        }
    }

    func nextViewRevision() -> UInt64 {
        state.withLock {
            $0.viewRevision += 1
            return $0.viewRevision
        }
    }

    func recordImageRequest(_ imageID: String) {
        state.withLock { $0.imageRequests.append(imageID) }
    }
}

/// A canned coordinator for screenshots: one conversation and no network.
struct FixtureChatTransport: CoordinatorChatTransport {
    enum StopBehavior: Sendable {
        case offline
        case hold
        case fail(RPCError)
    }

    var phase: Boss_Client_V1_ConversationPhase = .waitingForPermission
    var stopBehavior: StopBehavior = .offline
    var largeMessages = false
    var longReplies = false
    var respondsToSend = false
    var historyPages = 0
    private let state = FixtureChatTransportState()

    @MainActor func conversation(instanceID: String) -> CoordinatorStreamStore {
        let phase = self.phase
        let largeMessages = self.largeMessages
        let longReplies = self.longReplies
        let state = self.state
        return CoordinatorStreamStore(projection: ConversationProjection()) { _, deliver in
            for frame in Self.frames(phase: phase, largeMessages: largeMessages, longReplies: longReplies) {
                guard await deliver(frame) else { return }
            }
            state.setDelivery(deliver)
            #if targetEnvironment(simulator)
            if longReplies {
                await MainActor.run {
                    ChatScrollProbe.deliver = {
                        var frame = Boss_Client_V1_ConversationFrame()
                        frame.cursor.epochID = "fixture-generation"
                        frame.cursor.seq = 21
                        var item = Boss_Client_V1_ChatItem()
                        item.id = "arriving-brief"
                        item.seq = 21
                        item.updatedSeq = 21
                        item.body = Self.message(.engine, Self.largeBrief)
                        frame.body = .item(item)
                        return await deliver(frame)
                    }
                    ChatScrollProbe.deliverDelta = { offset, text in
                        var frame = Boss_Client_V1_ConversationFrame()
                        frame.cursor.epochID = "fixture-generation"
                        frame.cursor.seq = 22
                        var delta = Boss_Client_V1_MessageDelta()
                        delta.itemID = "streaming-reply"
                        delta.offset = UInt64(offset)
                        delta.text = text
                        frame.body = .delta(delta)
                        return await deliver(frame)
                    }
                }
            }
            #endif
            defer { state.clearDelivery() }
            try await Task.sleep(for: .seconds(3600))
        }
    }

    func listInstances() async throws -> [Boss_Client_V1_CoordinatorInstance] {
        ["main", "device:device-1"].map { id in
            var instance = Boss_Client_V1_CoordinatorInstance()
            instance.instanceID = id
            return instance
        }
    }

    func sendMessage(_ request: Boss_Client_V1_SendMessageRequest) async throws {
        guard respondsToSend else { throw Self.offline }
        var userMessage = Boss_Client_V1_ChatMessage()
        userMessage.role = .user
        userMessage.text = request.text
        userMessage.clientMessageID = request.clientMessageID
        var item = Boss_Client_V1_ChatItem()
        item.id = "sent-\(request.clientMessageID)"
        item.seq = 21
        item.updatedSeq = 21
        item.body = .message(userMessage)
        var frame = Boss_Client_V1_ConversationFrame()
        frame.cursor.epochID = "fixture-generation"
        frame.cursor.seq = 21
        frame.body = .item(item)
        _ = await state.deliver(frame)

        try await Task.sleep(for: .milliseconds(700))
        var reply = Boss_Client_V1_ChatMessage()
        reply.role = .coordinator
        reply.text = "Received: \(request.text)"
        var replyItem = Boss_Client_V1_ChatItem()
        replyItem.id = "reply-\(request.clientMessageID)"
        replyItem.seq = 22
        replyItem.updatedSeq = 22
        replyItem.body = .message(reply)
        var replyFrame = Boss_Client_V1_ConversationFrame()
        replyFrame.cursor.epochID = "fixture-generation"
        replyFrame.cursor.seq = 22
        replyFrame.body = .item(replyItem)
        _ = await state.deliver(replyFrame)
    }

    func uploadImage(_ request: Boss_Client_V1_UploadChatImageRequest) async throws -> Boss_Client_V1_ChatImage {
        throw Self.offline
    }

    func imageData(instanceID: String, generationID: String, imageID: String) async throws -> Data {
        guard respondsToSend || historyPages > 0 else {
            throw Self.offline
        }
        state.recordImageRequest(imageID)
        #if targetEnvironment(simulator)
        await MainActor.run { ChatScrollProbe.recordImageRequest(imageID) }
        #endif
        return Self.png(width: 320, height: 200)
    }

    func answerPermission(_ request: Boss_Client_V1_AnswerPermissionRequest) async throws {
        throw Self.offline
    }

    func stopTurn(_ request: Boss_Client_V1_StopTurnRequest) async throws -> Boss_Client_V1_StopTurnResponse {
        switch stopBehavior {
        case .offline:
            throw Self.offline
        case .hold:
            try await Task.sleep(for: .seconds(3600))
            return Boss_Client_V1_StopTurnResponse()
        case .fail(let error):
            throw error
        }
    }

    func history(_ request: Boss_Client_V1_ListHistoryRequest) async throws -> Boss_Client_V1_ListHistoryResponse {
        guard historyPages > 0 else { return Boss_Client_V1_ListHistoryResponse() }
        let page = state.nextHistoryPage()
        var response = Boss_Client_V1_ListHistoryResponse()
        guard page <= historyPages else {
            response.nextPageToken = ""
            return response
        }
        var entry = Boss_Client_V1_HistoryEntry()
        entry.generationID = "history-generation-\(page)"
        entry.sessionID = "history-\(page)"
        entry.startedAtMs = UInt64(1_000_000 - page * 1_000)
        entry.items = (1...4).map { index in
            var item = Boss_Client_V1_ChatItem()
            item.id = "history-\(page)-\(index)"
            item.seq = UInt64(index)
            item.updatedSeq = item.seq
            let role: Boss_Client_V1_MessageRole = index.isMultiple(of: 2) ? .coordinator : .engine
            let text = index == 1
                ? "# Earlier brief \(page)\n\n" + String(repeating: "Earlier context. ", count: 800)
                : "Earlier message \(index) from history page \(page)."
            var body = Self.message(role, text)
            if index == 1, case .message(var message) = body {
                var image = Boss_Client_V1_ChatImage()
                image.imageID = "history-image-\(page)"
                image.pixelWidth = 320
                image.pixelHeight = 200
                message.images = [image]
                body = .message(message)
            }
            item.body = body
            return item
        }
        response.entries = [entry]
        response.nextPageToken = page < historyPages ? "\(page + 1)" : ""
        return response
    }

    func supportsClearing() async -> Bool { true }

    /// What a clear leaves is what is still live: the question waiting for an
    /// answer and any running agent.
    func setCleared(_ cleared: Bool, instanceID: String) async throws {
        var frames = Self.frames(phase: phase, largeMessages: largeMessages, longReplies: longReplies)
        var snapshot = frames[0].snapshot
        if cleared {
            snapshot.items = snapshot.items.filter {
                switch $0.body {
                case .permission: true
                case .activity(let activity): activity.kind == .agent && activity.status == "running"
                default: false
                }
            }
        }
        snapshot.state.cleared = cleared
        snapshot.state.viewRevision = state.nextViewRevision()
        frames[0].body = .snapshot(snapshot)
        for frame in frames { _ = await state.deliver(frame) }
    }

    private static let offline = RPCError(code: .unavailable, message: "Screenshot fixture")

    /// A blank picture of the given size, for the composer's chips.
    static func png(width: Int, height: Int) -> Data {
        let data = NSMutableData()
        guard
            let context = CGContext(
                data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
                space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue),
            let destination = CGImageDestinationCreateWithData(data, UTType.png.identifier as CFString, 1, nil)
        else { return Data() }
        context.setFillColor(CGColor(red: 0.2, green: 0.45, blue: 0.8, alpha: 1))
        context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        context.setFillColor(CGColor(red: 0.95, green: 0.95, blue: 0.97, alpha: 1))
        context.fill(CGRect(x: width / 10, y: height / 3, width: width * 4 / 5, height: height / 2))
        guard let image = context.makeImage() else { return Data() }
        CGImageDestinationAddImage(destination, image, nil)
        return CGImageDestinationFinalize(destination) ? data as Data : Data()
    }

    // MARK: - The conversation

    private static func frames(phase: Boss_Client_V1_ConversationPhase, largeMessages: Bool, longReplies: Bool) -> [Boss_Client_V1_ConversationFrame] {
        var cursor = Boss_Client_V1_Cursor()
        cursor.epochID = "fixture-generation"
        cursor.seq = 20

        var snapshot = Boss_Client_V1_ConversationSnapshot()
        snapshot.items = largeMessages ? largeMessageItems(longReplies: longReplies) : items(phase: phase)
        snapshot.state.phase = phase

        var first = Boss_Client_V1_ConversationFrame()
        first.cursor = cursor
        first.body = .snapshot(snapshot)
        var second = Boss_Client_V1_ConversationFrame()
        second.cursor = cursor
        second.body = .caughtUp(Boss_Client_V1_CaughtUp())
        return [first, second]
    }

    static let largeBrief = "# Coordinator session started\n\n" + (1...640).map {
        "## Section \($0)\n\nKeep the complete session context, decisions, and verification notes available.\n\n"
    }.joined()

    /// About 8 KB — above the automatic 1,536-byte / 25-line cap and below the
    /// conversational 16 KB / 300-line cap, so it collapses on iPhone and Mac.
    static let handoffUpdate: String = {
        let header = """
        [Boss handoff update write_id=hw_8k from=main]
        Another coordinator instance (main) updated `coordinator.handoff`. Treat this as the current operator-stated handoff:
        --- handoff begins ---
        ## Current session handoff

        """
        var body = ""
        var index = 1
        while header.utf8.count + body.utf8.count < 8 * 1024 {
            body += "- Handoff bullet \(index): active branch status and verification notes for the current session.\n"
            index += 1
        }
        return header + body + "--- handoff ends ---\n"
    }()

    private static func largeMessageItems(longReplies: Bool) -> [Boss_Client_V1_ChatItem] {
        let ordinary = "The brief is available. What should we work on next?"
        let reply = (1...100).map {
            "### Progress \($0)\n\nThe coordinator keeps its full reply inline, with **details** and `commands`. "
                + "Scroll through this reply without losing your place.\n\n"
        }.joined()
        var bodies: [Boss_Client_V1_ChatItem.OneOf_Body] = [
            message(.user, "What changed since the last session?"),
            message(.engine, handoffUpdate),
            message(.coordinator, ordinary),
            message(.user, "Keep the handoff notes current."),
            message(.coordinator, "Will do. Watching CI and updating the handoff."),
        ]
        if longReplies {
            for index in 1...3 {
                bodies += [
                    message(.engine, "# Handoff \(index)\n\n" + String(repeating: "Context and decisions. ", count: 800)),
                    message(.coordinator, reply),
                ]
            }
            bodies.append(activity(
                .agent, "scroll-expander",
                "This subagent detail stays on one truncated line until expanded. "
                    + String(repeating: "More detail wraps at the phone width. ", count: 20),
                "running"))
            bodies.append(message(.user, "End of the scrolling fixture"))
        }
        return bodies.enumerated().map { index, body in
            var item = Boss_Client_V1_ChatItem()
            item.id = "large-message-\(index)"
            item.seq = UInt64(index + 1)
            item.updatedSeq = item.seq
            item.body = body
            return item
        }
    }

    private static func items(phase: Boss_Client_V1_ConversationPhase) -> [Boss_Client_V1_ChatItem] {
        let reply = """
            Two changes are ready to merge:

            - **Retry backoff**: checks are green.
            - **Pairing copy**: one review comment left.

            Run `bossctl devices list` to see this phone.
            """
        var bodies: [Boss_Client_V1_ChatItem.OneOf_Body] = [
            message(.user, "What is waiting on me this morning?"),
            activity(.toolCall, "gh pr list", "2 open pull requests", "completed"),
            activity(.agent, "ci-watcher", "Watching the pairing copy checks", "running"),
        ]
        if phase == .waitingForPermission {
            var permission = Boss_Client_V1_PermissionRequest()
            permission.requestID = "merge"
            permission.title = "Merge the retry backoff change?"
            permission.input = "gh pr merge 42 --squash"
            permission.resolution = .pending
            permission.options = [
                option("allow", "Allow", .allowOnce),
                option("reject", "Deny", .rejectOnce),
            ]
            bodies += [
                message(.coordinator, reply),
                activity(.notice, "login_required", "Run claude login.", ""),
                message(.user, "Merge the retry one."),
                .permission(permission),
            ]
        } else {
            bodies += [
                message(.coordinator, reply),
                message(.user, "Run the full test suite and report any failures."),
                activity(.toolCall, "bazel test //tools/boss/app-ios/...", "Running tests", "running"),
            ]
        }
        let start: UInt64 = 1_750_000_000_000
        return bodies.enumerated().map { index, body in
            var item = Boss_Client_V1_ChatItem()
            item.id = "fixture-\(index)"
            item.seq = UInt64(index + 1)
            item.updatedSeq = item.seq
            item.timestampMs = start + UInt64(index) * 20_000
            item.body = body
            return item
        }
    }

    private static func message(
        _ role: Boss_Client_V1_MessageRole, _ text: String
    ) -> Boss_Client_V1_ChatItem.OneOf_Body {
        var message = Boss_Client_V1_ChatMessage()
        message.role = role
        message.text = text
        return .message(message)
    }

    private static func activity(
        _ kind: Boss_Client_V1_ActivityKind, _ title: String, _ text: String, _ status: String
    ) -> Boss_Client_V1_ChatItem.OneOf_Body {
        var activity = Boss_Client_V1_ChatActivity()
        activity.kind = kind
        activity.title = title
        activity.text = text
        activity.status = status
        return .activity(activity)
    }

    private static func option(
        _ id: String, _ name: String, _ kind: Boss_Client_V1_PermissionOptionKind
    ) -> Boss_Client_V1_PermissionOption {
        var option = Boss_Client_V1_PermissionOption()
        option.optionID = id
        option.name = name
        option.kind = kind
        return option
    }
}
#endif
