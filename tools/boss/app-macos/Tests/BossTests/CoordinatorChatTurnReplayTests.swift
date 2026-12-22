import Foundation
import XCTest
@testable import Boss

final class CoordinatorChatTurnReplayTests: XCTestCase {
    @MainActor
    func testLiveCaptureOnlyApprovesSingleQuotedHandoffHeredoc() {
        let prefix = "boss handoff write --authorization [redacted] - <<'HANDOFF'"
        XCTAssertTrue(BossCoordinatorChatLiveCapture.isIsolatedHandoffWrite(
            "\(prefix)\nLiteral $(not-executed) handoff text\nHANDOFF"
        ))
        for command in [
            "\(prefix)\ntext\nHANDOFF\ntouch /tmp/unapproved",
            "\(prefix)\nHANDOFF\ntouch /tmp/unapproved\nHANDOFF",
            "\(prefix.replacingOccurrences(of: "'HANDOFF'", with: "HANDOFF"))\n$(touch /tmp/unapproved)\nHANDOFF",
            "\(prefix); touch /tmp/unapproved\ntext\nHANDOFF",
            "touch /tmp/unapproved",
        ] {
            XCTAssertFalse(BossCoordinatorChatLiveCapture.isIsolatedHandoffWrite(command))
        }
    }

    @MainActor
    func testCompletionBurstAndLaterTextReconcileWithoutFetching() throws {
        for tailArrivesAsDelta in [false, true] {
            let clock = ManualRefetchClock()
            let model = CoordinatorChatModel(clock: clock.refetchClock)
            let client = EngineClient(socketPath: "/tmp/unused-chat-turn-replay.sock")
            model.fetch = { _ in
                XCTFail("An intact stream must not need a recovery fetch")
                return nil
            }
            model.loadFixture(generation: "gen-1", items: [])
            model.loadSendFixture(draft: "", outgoing: [])
            model.sendMessage = { _, _, _, _ in "send-1" }
            model.makeClientMessageId = { "client-1" }
            XCTAssertTrue(model.send(text: "ok, hello new coordinator!"))
            model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
            XCTAssertEqual(model.statusSummary.queuedCount, 1)

            func apply(_ update: [String: Any]) throws {
                let event = try XCTUnwrap(client.parseCoordinatorChatTopicEvent([
                    "type": "coordinator_chat", "generation": "gen-1", "update": update,
                ]))
                model.apply(event)
            }
            func state(_ phase: String, seq: Int) throws {
                try apply(["type": "state", "state": ["phase": ["phase": phase], "last_seq": seq]])
            }
            func item(_ id: String, seq: Int, kind: [String: Any]) throws {
                try apply(["type": "item", "item": [
                    "id": id, "seq": seq, "updated_seq": seq, "ts_ms": 0, "kind": kind,
                ]])
            }
            func delta(_ id: String, seq: Int, offset: Int, text: String) throws {
                try apply(["type": "delta", "delta": [
                    "item_id": id, "seq": seq, "offset": offset, "text": text,
                ]])
            }
            func messageText(_ id: String) -> String? {
                guard let item = model.items.first(where: { $0.id == id }),
                      case let .message(message) = item.kind else { return nil }
                return message.text
            }

            // Finishing the preceding turn cannot clear the queued bubble.
            try state("idle", seq: 101)
            XCTAssertEqual(model.outgoing.map(\.status), [.queued])
            XCTAssertEqual(model.statusSummary.queuedCount, 1)

            // The wire-confirmed prompt echo, followed by Working, proves the
            // queued message was delivered. Both must survive the relay burst.
            try item("prompt-102", seq: 102, kind: [
                "type": "message", "role": "operator", "text": "ok, hello new coordinator!",
                "client_message_id": "client-1",
            ])
            try state("working", seq: 102)
            XCTAssertTrue(model.outgoing.isEmpty)
            XCTAssertEqual(messageText("prompt-102"), "ok, hello new coordinator!")
            XCTAssertEqual(model.statusSummary.queuedCount, 0)

            let prefix = "Want me to check whether it land"
            let suffix = "ed and which release includes both?"
            try delta("msg-103", seq: 103, offset: 0, text: prefix)
            XCTAssertEqual(model.streamingDisplay?.activeTail, prefix)
            if tailArrivesAsDelta {
                try delta("msg-103", seq: 104, offset: prefix.utf8.count, text: suffix)
                XCTAssertTrue(model.hasPendingStreamingFlushForTesting)
            }

            // Completion carries the full text, including any redactor-held
            // suffix, and must settle even with a throttled UI flush pending.
            try item("msg-103", seq: 105, kind: [
                "type": "message", "role": "coordinator", "text": prefix + suffix,
            ])
            try item("turn-105", seq: 105, kind: [
                "type": "turn_boundary", "agent_initiated": false, "stop_reason": "end_turn",
            ])
            try state("idle", seq: 105)
            XCTAssertEqual(messageText("msg-103"), prefix + suffix)
            XCTAssertNil(model.streamingDisplay)
            XCTAssertFalse(model.hasPendingStreamingFlushForTesting)
            XCTAssertEqual(model.statusSummary.activity, .idle)
            XCTAssertEqual(model.statusSummary.queuedCount, 0)
            XCTAssertNil(model.statusSummary.queuedLabel)

            // Tools and text in the following turn both render. Its short reply
            // arrives with completion, so the relay must retain the whole burst.
            try state("working", seq: 106)
            try item("tool-107", seq: 107, kind: [
                "type": "tool_call", "tool_call_id": "release-check", "title": "Check release",
                "tool_kind": "execute", "status": "completed", "blocked_by_auto_mode": false,
            ])
            XCTAssertTrue(model.items.contains(where: { $0.id == "tool-107" }))
            try delta("msg-108", seq: 108, offset: 0, text: "Yes, both landed.")
            XCTAssertEqual(model.streamingDisplay?.activeTail, "Yes, both landed.")
            try item("msg-108", seq: 109, kind: [
                "type": "message", "role": "coordinator", "text": "Yes, both landed.",
            ])
            try item("turn-109", seq: 109, kind: [
                "type": "turn_boundary", "agent_initiated": false, "stop_reason": "end_turn",
            ])
            try state("idle", seq: 109)
            XCTAssertEqual(messageText("msg-108"), "Yes, both landed.")
            XCTAssertEqual(messageText("msg-103"), prefix + suffix)
            XCTAssertNil(model.streamingDisplay)
            XCTAssertTrue(model.outgoing.isEmpty)
            XCTAssertEqual(model.statusSummary.activity, .idle)
            XCTAssertEqual(model.statusSummary.queuedCount, 0)
        }
    }
}
