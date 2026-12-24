import BossClientKit
import BossClientProtocol
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers
import XCTest

@testable import BossIOS

/// Builders for chat items and history pages.
enum ChatItems {
    static func item(
        _ id: String, seq: UInt64, _ body: Boss_Client_V1_ChatItem.OneOf_Body?
    ) -> Boss_Client_V1_ChatItem {
        var item = Boss_Client_V1_ChatItem()
        item.id = id
        item.seq = seq
        item.updatedSeq = seq
        item.timestampMs = 1_000 + seq
        item.body = body
        return item
    }

    static func message(
        _ id: String, seq: UInt64, role: Boss_Client_V1_MessageRole = .coordinator, _ text: String = "text"
    ) -> Boss_Client_V1_ChatItem {
        var message = Boss_Client_V1_ChatMessage()
        message.role = role
        message.text = text
        return item(id, seq: seq, .message(message))
    }

    static func activity(
        _ id: String, seq: UInt64, kind: Boss_Client_V1_ActivityKind, call: String? = nil, parent: String? = nil
    ) -> Boss_Client_V1_ChatItem {
        var activity = Boss_Client_V1_ChatActivity()
        activity.kind = kind
        activity.title = id
        if let call { activity.toolCallID = call }
        if let parent { activity.parentItemID = parent }
        return item(id, seq: seq, .activity(activity))
    }

    static func page(
        session: String, startedAtMs: UInt64, _ items: [Boss_Client_V1_ChatItem], next: String = ""
    ) -> Boss_Client_V1_ListHistoryResponse {
        var entry = Boss_Client_V1_HistoryEntry()
        entry.sessionID = session
        entry.generationID = "generation-\(session)"
        entry.startedAtMs = startedAtMs
        entry.items = items
        var response = Boss_Client_V1_ListHistoryResponse()
        response.entries = [entry]
        response.nextPageToken = next
        return response
    }
}

final class CoordinatorChatTimelineTests: XCTestCase {
    private func rows(_ items: [Boss_Client_V1_ChatItem]) -> [ChatRow] {
        ChatTimeline.rows(items: items, generationID: "g", isLive: true)
    }

    func testToolCallsNestUnderTheCallTheyName() throws {
        let rows = rows([
            ChatItems.activity("task", seq: 1, kind: .toolCall, call: "a"),
            ChatItems.activity("child", seq: 2, kind: .toolCall, call: "b", parent: "a"),
            ChatItems.activity("grandchild", seq: 3, kind: .toolCall, call: "c", parent: "b"),
            ChatItems.activity("orphan", seq: 4, kind: .toolCall, call: "d", parent: "missing"),
        ])
        XCTAssertEqual(rows.map(\.id), ["task", "orphan"])
        guard case .tool(let task) = try XCTUnwrap(rows.first).content else { return XCTFail("not a tool row") }
        XCTAssertEqual(task.children.map(\.id), ["child"])
        XCTAssertEqual(task.children.first?.children.map(\.id), ["grandchild"])
    }

    func testThoughtsAndUsageAreHiddenAndUnknownBodiesAreNamed() {
        let rows = rows([
            ChatItems.activity("thought", seq: 1, kind: .thought),
            ChatItems.activity("usage", seq: 2, kind: .usage),
            ChatItems.activity("future", seq: 3, kind: .UNRECOGNIZED(99)),
            ChatItems.item("empty", seq: 4, nil),
        ])
        XCTAssertEqual(rows.map(\.id), ["future", "empty"])
        XCTAssertEqual(rows.map(\.content), [.unsupported, .unsupported])
    }

    func testEngineStatusNamesAreRecognised() {
        let expected: [String: ChatActivityStatus] = [
            "pending": .pending, "in_progress": .running, "running": .running, "completed": .completed,
            "failed": .failed, "stopped": .stopped, "unknown": .unknown,
        ]
        for (wire, status) in expected {
            XCTAssertEqual(ChatActivityStatus(wire), status, wire)
        }
    }

    func testEngineNoticeKindsSetTheHeadingAndWarningStyle() {
        let expected: [(wire: String, heading: String, isProblem: Bool)] = [
            ("session_started", "Session started", false),
            ("compaction", "Context compacted", false),
            ("error", "Error", true),
            ("login_required", "Sign-in needed on the Mac", true),
            ("info", "Notice", false),
            ("unknown", "Notice", false),
        ]
        for (wire, heading, isProblem) in expected {
            let kind = ChatNoticeKind(wire)
            XCTAssertEqual(kind.heading, heading, wire)
            XCTAssertEqual(kind.isProblem, isProblem, wire)
        }
    }

    func testOnlyUneventfulTurnEndsAreSilent() {
        var boundary = Boss_Client_V1_TurnBoundary()
        boundary.stopReason = "end_turn"
        XCTAssertNil(ChatTimeline.turnNote(boundary))
        boundary.stopReason = "max_tokens"
        XCTAssertEqual(ChatTimeline.turnNote(boundary)?.text, "Turn ended: max tokens")
        XCTAssertEqual(ChatTimeline.turnNote(boundary)?.isError, false)
        boundary.error = "model overloaded"
        XCTAssertEqual(ChatTimeline.turnNote(boundary)?.text, "model overloaded")
        XCTAssertEqual(ChatTimeline.turnNote(boundary)?.isError, true)
    }

    func testHistoryMergesPagesOldestFirstWithoutLiveItems() {
        var history = ChatHistory()
        history.merge(
            ChatItems.page(
                session: "new", startedAtMs: 20,
                [ChatItems.message("m3", seq: 3), ChatItems.message("m4", seq: 4)], next: "older"))
        XCTAssertFalse(history.isExhausted)
        history.merge(ChatItems.page(session: "new", startedAtMs: 20, [ChatItems.message("m2", seq: 2)], next: "old"))
        history.merge(ChatItems.page(session: "old", startedAtMs: 10, [ChatItems.message("m1", seq: 1)]))
        XCTAssertTrue(history.isExhausted)

        let rows = history.rows(excluding: [ChatItems.message("m4", seq: 4)])

        XCTAssertEqual(rows.map(\.id), ["session/old", "old/m1", "session/new", "new/m2", "new/m3"])
        XCTAssertFalse(rows.contains { $0.isLive })
        XCTAssertEqual(rows.last?.generationID, "generation-new")
    }

    func testAttachmentsOutsideTheEngineLimitsAreMarked() throws {
        let fine = ChatAttachmentPreparer.prepare(try image(width: 20, height: 20, as: .png))
        XCTAssertEqual(fine.mimeType, "image/png")
        XCTAssertNil(fine.problem)
        let wide = ChatAttachmentPreparer.prepare(try image(width: 8_001, height: 2, as: .png))
        XCTAssertEqual(wide.problem, "Larger than 8000 px")
        XCTAssertEqual(ChatAttachmentPreparer.prepare(Data("not an image".utf8)).problem, "Unsupported image")
        let ninth = ChatAttachmentPreparer.problems(
            (0..<9).map { _ in ChatAttachmentPreparer.prepare(fine.data) })
        XCTAssertEqual(Array(ninth.values), ["Only 8 images per message"])
    }

    func testOtherImageFormatsBecomeOnesTheEngineTakes() throws {
        for (alpha, expected) in [(false, UTType.jpeg), (true, .png)] {
            let converted = ChatAttachmentPreparer.prepare(
                try image(width: 20, height: 20, as: .tiff, alpha: alpha))
            XCTAssertEqual(converted.mimeType, expected.preferredMIMEType)
            XCTAssertNil(converted.problem)
            let source = try XCTUnwrap(CGImageSourceCreateWithData(converted.data as CFData, nil))
            XCTAssertEqual(CGImageSourceGetType(source) as String?, expected.identifier)
        }
    }

    func testEngineRejectionsAreReadByImageIndex() {
        XCTAssertEqual(
            ChatAttachmentPreparer.rejections(
                in: "image attachments rejected: 0:too_large; 1:total_too_large; 2:invalid_dimensions; "
                    + "8:too_many_attachments; 9:unsupported_format"),
            [
                0: "Larger than 3.75 MB", 1: "Images exceed 15 MB together", 2: "Larger than 8000 px",
                8: "Only 8 images per message", 9: "Unsupported image",
            ])
        XCTAssertNil(ChatAttachmentPreparer.rejections(in: "message text is too long"))
    }

    private func image(width: Int, height: Int, as type: UTType, alpha: Bool = true) throws -> Data {
        let context = try XCTUnwrap(
            CGContext(
                data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
                space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: (alpha ? CGImageAlphaInfo.premultipliedLast : .noneSkipLast).rawValue))
        let output = NSMutableData()
        let destination = try XCTUnwrap(
            CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(destination, try XCTUnwrap(context.makeImage()), nil)
        XCTAssertTrue(CGImageDestinationFinalize(destination))
        return output as Data
    }
}
