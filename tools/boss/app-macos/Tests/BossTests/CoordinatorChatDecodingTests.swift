import XCTest
@testable import Boss

final class CoordinatorChatDecodingTests: XCTestCase {
    @MainActor
    func testDecodesTopicItemDeltaAndStateEventsThroughEngineClient() async {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-chat-decoding-1.sock")
        var received: [CoordinatorChatTopicEvent] = []
        let expectation = XCTestExpectation(description: "decoded item, delta, and state topic pushes")
        client.onEvent = { event in
            if case let .coordinatorChatTopicEvent(chatEvent) = event {
                received.append(chatEvent)
                if received.count == 3 {
                    expectation.fulfill()
                }
            }
        }

        let itemLine = """
        {"request_id":null,"payload":{"type":"topic_event","topic":"coordinator.chat","revision":4,"origin_session_id":"","event":{"type":"coordinator_chat","generation":"gen_1","update":{"type":"item","item":{"id":"msg-1","seq":1,"updated_seq":1,"ts_ms":1795000000001,"kind":{"type":"message","role":"operator","text":"hello","client_message_id":"c1"}}}}}}
        """
        let deltaLine = """
        {"request_id":null,"payload":{"type":"topic_event","topic":"coordinator.chat","revision":5,"origin_session_id":"","event":{"type":"coordinator_chat","generation":"gen_1","update":{"type":"delta","delta":{"item_id":"msg-2","seq":4,"offset":3,"text":"lo"}}}}}
        """
        let stateLine = """
        {"request_id":null,"payload":{"type":"topic_event","topic":"coordinator.chat","revision":6,"origin_session_id":"","event":{"type":"coordinator_chat","generation":"gen_1","update":{"type":"state","state":{"auth_state":"unauthenticated","cancel_requested":false,"last_seq":4,"phase":{"phase":"failed","reason":"Claude login required"},"supports_async_tasks":true,"supports_background_subagents":true,"agent_name":"claude-agent-acp","agent_version":"0.110.0","mode":"auto","model":"claude-opus-4-6","session_id":"sess-1","usage":{"size":200000,"used":42602,"cost_amount":0.14,"cost_currency":"USD","model":"claude-opus-4-6"}}}}}}
        """

        client.consumeLineForTesting(itemLine)
        client.consumeLineForTesting(deltaLine)
        client.consumeLineForTesting(stateLine)

        await fulfillment(of: [expectation], timeout: 2.0)
        XCTAssertEqual(received.count, 3)

        XCTAssertEqual(received[0].generation, "gen_1")
        if case let .item(item) = received[0].update {
            XCTAssertEqual(item.id, "msg-1")
            XCTAssertEqual(item.seq, 1)
            XCTAssertEqual(item.updatedSeq, 1)
            XCTAssertEqual(item.tsMs, 1_795_000_000_001)
            XCTAssertEqual(
                item.kind,
                .message(CoordinatorChatMessageItem(
                    role: .operator,
                    text: "hello",
                    clientMessageId: "c1",
                    messageId: nil,
                    sender: nil
                ))
            )
        } else {
            XCTFail("expected .item update, got \(received[0].update)")
        }

        XCTAssertEqual(
            received[1],
            CoordinatorChatTopicEvent(
                generation: "gen_1",
                update: .delta(CoordinatorChatMessageDelta(itemId: "msg-2", seq: 4, offset: 3, text: "lo"))
            )
        )

        if case let .state(state) = received[2].update {
            XCTAssertEqual(state.authState, .unauthenticated)
            XCTAssertEqual(state.lastSeq, 4)
            XCTAssertEqual(state.phase, .failed(reason: "Claude login required"))
            XCTAssertTrue(state.supportsAsyncTasks)
            XCTAssertTrue(state.supportsBackgroundSubagents)
            XCTAssertEqual(state.agentName, "claude-agent-acp")
            XCTAssertEqual(state.agentVersion, "0.110.0")
            XCTAssertEqual(state.mode, "auto")
            XCTAssertEqual(state.model, "claude-opus-4-6")
            XCTAssertEqual(state.sessionId, "sess-1")
            XCTAssertEqual(
                state.usage,
                CoordinatorChatUsage(
                    size: 200_000,
                    used: 42_602,
                    costAmount: 0.14,
                    costCurrency: "USD",
                    model: "claude-opus-4-6"
                )
            )
        } else {
            XCTFail("expected .state update, got \(received[2].update)")
        }
    }

    @MainActor
    func testDecodesCoordinatorChatResultVariantsAndWorkItemRevealed() async {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-chat-decoding-2.sock")
        var outcomes: [(CoordinatorChatOutcome, String?)] = []
        var revealed: [(String, String?)] = []
        var ambiguous: [(String, String, [WorkItemRevealChoice], String?)] = []
        var errors: [(String, String?)] = []
        let expectation = XCTestExpectation(description: "decoded chat results, reveal reply, picker, and invalid error")

        func maybeFulfill() {
            if outcomes.count == 6 && revealed.count == 1 && ambiguous.count == 1 && errors.count == 1 {
                expectation.fulfill()
            }
        }

        client.onEvent = { event in
            switch event {
            case let .coordinatorChatResult(outcome, requestId):
                outcomes.append((outcome, requestId))
                maybeFulfill()
            case let .workItemRevealed(id, requestId):
                revealed.append((id, requestId))
                maybeFulfill()
            case let .workItemRevealAmbiguous(selector, message, candidates, requestId):
                ambiguous.append((selector, message, candidates, requestId))
                maybeFulfill()
            case let .error(message, requestId):
                errors.append((message, requestId))
                maybeFulfill()
            default:
                break
            }
        }

        let lines = [
            """
            {"request_id":"req-fetch","payload":{"type":"coordinator_chat_result","outcome":{"type":"fetch","generation":"gen_7","last_seq":12,"state":{"phase":{"phase":"working"},"auth_state":"authenticated","last_seq":12},"items":[{"id":"msg-1","seq":1,"updated_seq":1,"ts_ms":100,"kind":{"type":"message","role":"engine","text":"brief"}},{"id":"future-9","seq":9,"updated_seq":9,"ts_ms":109,"kind":{"type":"structured_card_v2","work_item_id":"task_1"}}],"in_progress":{"item_id":"msg-11","started_seq":11,"updated_seq":12,"role":"coordinator","text":"partial"}}}}
            """,
            """
            {"request_id":"req-not-running","payload":{"type":"coordinator_chat_result","outcome":{"type":"backend_not_running","reason":"adapter missing"}}}
            """,
            """
            {"request_id":"req-sent","payload":{"type":"coordinator_chat_result","outcome":{"type":"sent","client_message_id":"cm-1"}}}
            """,
            """
            {"request_id":"req-cancel-empty","payload":{"type":"coordinator_chat_result","outcome":{"type":"cancelled"}}}
            """,
            """
            {"request_id":"req-cancel-drafts","payload":{"type":"coordinator_chat_result","outcome":{"type":"cancelled","returned_to_composer":[{"client_message_id":"cm-2","text":"queued"}]}}}
            """,
            """
            {"request_id":"req-perm","payload":{"type":"coordinator_chat_result","outcome":{"type":"permission_answered","request_id":"0"}}}
            """,
            """
            {"request_id":"req-bad","payload":{"type":"coordinator_chat_result","outcome":{"type":"unknown_outcome"}}}
            """,
            """
            {"request_id":"req-reveal","payload":{"type":"work_item_revealed","id":"task_canonical_1"}}
            """,
            """
            {"request_id":"req-picker","payload":{"type":"work_item_reveal_ambiguous","selector":"T42","message":"T42 exists in Boss and isse — which one?","candidates":[{"id":"task_boss","name":"Boss row","product_name":"Boss","status":"active"},{"id":"task_isse","name":"isse row","product_name":"isse","status":"todo"}]}}
            """,
        ]
        for line in lines {
            client.consumeLineForTesting(line)
        }

        await fulfillment(of: [expectation], timeout: 2.0)

        if case let .fetch(snapshot) = outcomes[0].0 {
            XCTAssertEqual(outcomes[0].1, "req-fetch")
            XCTAssertEqual(snapshot.generation, "gen_7")
            XCTAssertEqual(snapshot.lastSeq, 12)
            XCTAssertEqual(snapshot.state.phase, .working)
            XCTAssertEqual(snapshot.items.count, 2)
            XCTAssertEqual(snapshot.items[0].kind, .message(CoordinatorChatMessageItem(
                role: .engine,
                text: "brief",
                clientMessageId: nil,
                messageId: nil,
                sender: nil
            )))
            XCTAssertEqual(snapshot.items[1].kind, .unknown(rawType: "structured_card_v2"))
            XCTAssertEqual(
                snapshot.inProgress,
                CoordinatorChatInProgressMessage(
                    itemId: "msg-11",
                    startedSeq: 11,
                    updatedSeq: 12,
                    role: .coordinator,
                    text: "partial"
                )
            )
        } else {
            XCTFail("expected .fetch outcome, got \(outcomes[0].0)")
        }

        XCTAssertEqual(outcomes[1].0, .backendNotRunning(reason: "adapter missing"))
        XCTAssertEqual(outcomes[1].1, "req-not-running")
        XCTAssertEqual(outcomes[2].0, .sent(clientMessageId: "cm-1"))
        XCTAssertEqual(outcomes[3].0, .cancelled(returnedToComposer: []))
        XCTAssertEqual(
            outcomes[4].0,
            .cancelled(returnedToComposer: [CoordinatorChatReturnedDraft(clientMessageId: "cm-2", text: "queued")])
        )
        XCTAssertEqual(outcomes[5].0, .permissionAnswered(requestId: "0"))

        XCTAssertEqual(revealed.first?.0, "task_canonical_1")
        XCTAssertEqual(revealed.first?.1, "req-reveal")

        XCTAssertEqual(ambiguous.first?.0, "T42")
        XCTAssertEqual(ambiguous.first?.1, "T42 exists in Boss and isse — which one?")
        XCTAssertEqual(ambiguous.first?.3, "req-picker")
        XCTAssertEqual(
            ambiguous.first?.2,
            [
                WorkItemRevealChoice(id: "task_boss", name: "Boss row", productName: "Boss", status: "active"),
                WorkItemRevealChoice(id: "task_isse", name: "isse row", productName: "isse", status: "todo")
            ]
        )

        XCTAssertEqual(errors.first?.1, "req-bad")
        XCTAssertTrue(errors.first?.0.contains("invalid coordinator_chat_result") ?? false)
    }

    func testParsesEveryItemKindAndFallsBackGracefullyOnUnknownEnumValues() {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-chat-decoding-3.sock")

        let toolItem = client.parseCoordinatorChatItem([
            "id": "tool-10",
            "seq": 10,
            "updated_seq": 12,
            "ts_ms": 1_795_000_000_010,
            "kind": [
                "type": "tool_call",
                "tool_call_id": "toolu_1",
                "blocked_by_auto_mode": true,
                "status": "failed",
                "title": "rm -rf /tmp/x",
                "tool_kind": "execute",
                "input": #"{"command":"rm -rf /tmp/x"}"#,
                "non_execution_kind": "auto_mode_denied",
                "output": "denied",
                "parent_tool_call_id": "parent_1",
                "tool_name": "Bash",
            ] as [String: Any],
        ])
        XCTAssertEqual(
            toolItem?.kind,
            .toolCall(CoordinatorChatToolCallItem(
                toolCallId: "toolu_1",
                blockedByAutoMode: true,
                status: .failed,
                title: "rm -rf /tmp/x",
                toolKind: .execute,
                input: #"{"command":"rm -rf /tmp/x"}"#,
                nonExecutionKind: "auto_mode_denied",
                output: "denied",
                parentToolCallId: "parent_1",
                toolName: "Bash"
            ))
        )

        let permItem = client.parseCoordinatorChatItem([
            "id": "perm-20",
            "seq": 20,
            "updated_seq": 22,
            "ts_ms": 1_795_000_000_020,
            "kind": [
                "type": "permission_request",
                "request_id": "0",
                "title": "touch probe.txt",
                "tool_kind": "execute",
                "input": "touch probe.txt",
                "tool_call_id": "toolu_2",
                "options": [
                    ["option_id": "allow-once", "option_kind": "allow_once", "name": "Yes"],
                    ["option_id": "reject-once", "option_kind": "reject_once", "name": "No"],
                ],
                "resolution": ["status": "cancelled", "withdrawn": true],
            ] as [String: Any],
        ])
        XCTAssertEqual(
            permItem?.kind,
            .permissionRequest(CoordinatorChatPermissionRequestItem(
                requestId: "0",
                options: [
                    CoordinatorChatPermissionOption(optionId: "allow-once", optionKind: .allowOnce, name: "Yes"),
                    CoordinatorChatPermissionOption(optionId: "reject-once", optionKind: .rejectOnce, name: "No"),
                ],
                resolution: .cancelled(withdrawn: true),
                title: "touch probe.txt",
                toolKind: .execute,
                input: "touch probe.txt",
                toolCallId: "toolu_2"
            ))
        )

        let selectedPerm = client.parseCoordinatorChatItemKind([
            "type": "permission_request",
            "request_id": "1",
            "title": "ls",
            "options": [],
            "resolution": ["status": "selected", "option_id": "allow-always", "option_name": "Always"],
        ])
        if case let .permissionRequest(req) = selectedPerm {
            XCTAssertEqual(req.resolution, .selected(optionId: "allow-always", optionName: "Always"))
        } else {
            XCTFail("expected selected permission request")
        }

        let compaction = client.parseCoordinatorChatItem([
            "id": "notice-50",
            "seq": 50,
            "updated_seq": 51,
            "ts_ms": 1_795_000_000_050,
            "kind": [
                "type": "notice",
                "notice_kind": "compaction",
                "text": "Context compacted (manual: 42602 -> 7073 tokens)",
                "pre_tokens": 42602,
                "post_tokens": 7073,
                "trigger": "manual",
            ] as [String: Any],
        ])
        XCTAssertEqual(
            compaction?.kind,
            .notice(CoordinatorChatNoticeItem(
                noticeKind: .compaction,
                text: "Context compacted (manual: 42602 -> 7073 tokens)",
                postTokens: 7073,
                preTokens: 42602,
                trigger: "manual"
            ))
        )

        let loginNotice = client.parseCoordinatorChatItemKind([
            "type": "notice",
            "notice_kind": "login_required",
            "text": "Run claude login",
        ])
        XCTAssertEqual(
            loginNotice,
            .notice(CoordinatorChatNoticeItem(
                noticeKind: .loginRequired,
                text: "Run claude login",
                postTokens: nil,
                preTokens: nil,
                trigger: nil
            ))
        )

        let peerTurn = client.parseCoordinatorChatItemKind([
            "type": "turn_boundary",
            "agent_initiated": true,
            "origin": "peer",
            "stop_reason": "completed",
        ])
        XCTAssertEqual(
            peerTurn,
            .turnBoundary(CoordinatorChatTurnBoundaryItem(
                agentInitiated: true,
                error: nil,
                origin: .peer,
                stopReason: "completed"
            ))
        )

        let peerMessage = client.parseCoordinatorChatItemKind([
            "type": "message",
            "role": "peer",
            "text": "update from sibling session",
            "sender": "worker-1",
        ])
        XCTAssertEqual(
            peerMessage,
            .message(CoordinatorChatMessageItem(
                role: .peer,
                text: "update from sibling session",
                clientMessageId: nil,
                messageId: nil,
                sender: "worker-1"
            ))
        )

        let thought = client.parseCoordinatorChatItemKind(["type": "thought", "text": "thinking..."])
        XCTAssertEqual(thought, .thought(CoordinatorChatThoughtItem(text: "thinking...")))

        let usage = client.parseCoordinatorChatItemKind([
            "type": "usage",
            "size": 200_000,
            "used": 12_345,
        ])
        XCTAssertEqual(
            usage,
            .usage(CoordinatorChatUsage(size: 200_000, used: 12_345, costAmount: nil, costCurrency: nil, model: nil))
        )

        let autoCompactUsage = client.parseCoordinatorChatItemKind([
            "type": "usage",
            "size": 367_000,
            "used": 161_000,
            "limit_kind": "auto_compact",
        ])
        XCTAssertEqual(
            autoCompactUsage,
            .usage(CoordinatorChatUsage(size: 367_000, used: 161_000, limitKind: .autoCompact))
        )

        let rawWindowUsage = client.parseCoordinatorChatItemKind([
            "type": "usage",
            "size": 1_000_000,
            "used": 161_000,
            "limit_kind": "context_window",
        ])
        XCTAssertEqual(
            rawWindowUsage,
            .usage(CoordinatorChatUsage(size: 1_000_000, used: 161_000, limitKind: .contextWindow))
        )

        let futureKindUsage = client.parseCoordinatorChatItemKind([
            "type": "usage",
            "size": 500_000,
            "used": 161_000,
            "limit_kind": "future_kind",
        ])
        XCTAssertEqual(
            futureKindUsage,
            .usage(CoordinatorChatUsage(size: 500_000, used: 161_000, limitKind: .unknown))
        )

        let unknown = client.parseCoordinatorChatItemKind([
            "type": "inline_diff_card_v3",
            "payload": ["foo": "bar"],
        ])
        XCTAssertEqual(unknown, .unknown(rawType: "inline_diff_card_v3"))

        // Reject negative numbers and booleans masquerading as NSNumber for seq/offset.
        XCTAssertNil(client.parseCoordinatorChatDelta(["item_id": "m", "seq": true, "offset": 0, "text": "a"]))
        XCTAssertNil(client.parseCoordinatorChatDelta(["item_id": "m", "seq": 1, "offset": -1, "text": "a"]))
    }

    @MainActor
    func testSendCoordinatorChatFetchAndRevealWorkItemWireShapes() {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-chat-decoding-4.sock")
        client.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        client.outboundRecorder = { payload in
            sent.append(payload)
        }

        let fetchReqId = client.sendCoordinatorChatFetch(afterSeq: 12)
        let revealReqId = client.sendRevealWorkItem(id: "T42")

        XCTAssertNotNil(fetchReqId)
        XCTAssertNotNil(revealReqId)
        XCTAssertEqual(sent.count, 2)
        XCTAssertEqual(sent[0]["type"] as? String, "coordinator_chat")
        XCTAssertEqual(sent[0]["op"] as? String, "fetch")
        XCTAssertEqual((sent[0]["after_seq"] as? NSNumber)?.uint64Value, 12)
        XCTAssertEqual(sent[1]["type"] as? String, "reveal_work_item")
        XCTAssertEqual(sent[1]["id"] as? String, "T42")
    }
}
