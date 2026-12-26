// Fixtures never ship to a physical device. macOS is included for unit tests.
#if targetEnvironment(simulator) || os(macOS)
import BossClientKit
import BossClientProtocol
import CoreGraphics
import Foundation
import GRPCCore
import ImageIO
import UniformTypeIdentifiers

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

    @MainActor func conversation(instanceID: String) -> CoordinatorStreamStore {
        let phase = self.phase
        let largeMessages = self.largeMessages
        let longReplies = self.longReplies
        return CoordinatorStreamStore(projection: ConversationProjection()) { _, deliver in
            for frame in Self.frames(phase: phase, largeMessages: largeMessages, longReplies: longReplies) {
                guard await deliver(frame) else { return }
            }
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
                }
            }
            #endif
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
        throw Self.offline
    }

    func uploadImage(_ request: Boss_Client_V1_UploadChatImageRequest) async throws -> Boss_Client_V1_ChatImage {
        throw Self.offline
    }

    func imageData(instanceID: String, generationID: String, imageID: String) async throws -> Data {
        throw Self.offline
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
        Boss_Client_V1_ListHistoryResponse()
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

    private static func largeMessageItems(longReplies: Bool) -> [Boss_Client_V1_ChatItem] {
        let ordinary = "The brief is available. What should we work on next?"
        let reply = (1...100).map {
            "### Progress \($0)\n\nThe coordinator keeps its full reply inline, with **details** and `commands`. "
                + "Scroll through this reply without losing your place.\n\n"
        }.joined()
        var bodies: [Boss_Client_V1_ChatItem.OneOf_Body] = [
            message(.user, "What changed since the last session?"),
            message(.engine, largeBrief),
            message(.coordinator, ordinary),
        ]
        if longReplies {
            for index in 1...3 {
                bodies += [
                    message(.engine, "# Handoff \(index)\n\n" + String(repeating: "Context and decisions. ", count: 800)),
                    message(.coordinator, reply),
                ]
            }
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
