import XCTest
@testable import Boss

final class CoordinatorChatApiRetryTests: XCTestCase {
    @MainActor
    func testRetryStateDecodeUpdatesRecoveryAndTurnEnd() throws {
        let client = EngineClient(socketPath: "/tmp/unused-api-retry.sock")
        let model = CoordinatorChatModel()
        var payload: [String: Any] = [
            "phase": ["phase": "working"], "last_seq": 1,
            "api_retry": [
                "attempt": 3, "max_retries": 10, "retry_delay_ms": 534,
                "message": "Connection dropped (ECONNRESET)"
            ]
        ]
        func push() throws {
            let state = try XCTUnwrap(client.parseCoordinatorChatConnectionState(payload))
            model.apply(CoordinatorChatTopicEvent(generation: "gen", update: .state(state)))
        }

        try push()
        XCTAssertEqual(model.apiRetryStatus?.title, "Retrying (3/10): Connection dropped (ECONNRESET)")
        XCTAssertEqual(model.apiRetryStatus?.retryDelayMs, 534)
        XCTAssertTrue(model.transcriptItems.isEmpty)
        payload["api_retry"] = [
            "attempt": 4, "max_retries": 10, "retry_delay_ms": 1000, "message": "Timed out"
        ]
        try push()
        XCTAssertEqual(model.apiRetryStatus?.title, "Retrying (4/10): Timed out")

        // The reducer clears retry state on the first normal streaming update.
        payload.removeValue(forKey: "api_retry")
        try push()
        model.apply(CoordinatorChatTopicEvent(generation: "gen", update: .delta(
            CoordinatorChatMessageDelta(itemId: "reply", seq: 5, offset: 0, text: "Recovered")
        )))
        XCTAssertNil(model.apiRetryStatus)
        XCTAssertEqual(model.streamingDisplay?.activeTail, "Recovered")

        // Even an older state containing retry data cannot show it after a turn ends.
        for phase in ["idle", "failed"] {
            payload["api_retry"] = [
                "attempt": 10, "max_retries": 10, "retry_delay_ms": 0, "message": "Timed out"
            ]
            payload["phase"] = ["phase": phase, "reason": "Retries exhausted"]
            try push()
            XCTAssertNil(model.apiRetryStatus)
        }
        let error = CoordinatorChatItem(
            id: "error", seq: 6, updatedSeq: 6, tsMs: 1000,
            kind: .notice(CoordinatorChatNoticeItem(
                noticeKind: .error, text: "Retries exhausted", postTokens: nil, preTokens: nil, trigger: nil
            ))
        )
        model.apply(CoordinatorChatTopicEvent(generation: "gen", update: .item(error)))
        XCTAssertTrue(model.transcriptItems.contains(error))
    }

    @MainActor
    func testNewGenerationClearsRetryBeforeItsFetchReturns() throws {
        let client = EngineClient(socketPath: "/tmp/unused-api-retry-generation.sock")
        let model = CoordinatorChatModel()
        let state = try XCTUnwrap(client.parseCoordinatorChatConnectionState([
            "phase": ["phase": "working"],
            "api_retry": ["attempt": 1, "max_retries": 10, "retry_delay_ms": 0, "message": "Offline"]
        ]))
        model.apply(CoordinatorChatTopicEvent(generation: "old", update: .state(state)))
        XCTAssertNotNil(model.apiRetryStatus)
        model.apply(CoordinatorChatTopicEvent(generation: "new", update: .item(CoordinatorChatItem(
            id: "started", seq: 1, updatedSeq: 1, tsMs: 1000,
            kind: .notice(CoordinatorChatNoticeItem(
                noticeKind: .sessionStarted, text: "Restarted", postTokens: nil, preTokens: nil, trigger: nil
            ))
        ))))
        XCTAssertEqual(model.generation, "new")
        XCTAssertNil(model.apiRetryStatus)
        XCTAssertNil(model.connectionState.apiRetry)
    }

    @MainActor
    func testRetryRestoredByFetchAndHiddenWhileDisconnected() {
        let model = CoordinatorChatModel()
        model.fetch = { _ in "fetch" }
        model.appSessionRegistered()
        let client = EngineClient(socketPath: "/tmp/unused-api-retry-fetch.sock")
        let state = client.parseCoordinatorChatConnectionState([
            "phase": ["phase": "working"],
            "api_retry": ["attempt": 1, "max_retries": 10, "retry_delay_ms": 0, "message": "Offline"]
        ])!
        model.apply(.fetch(CoordinatorChatFetchOutcome(
            generation: "gen", items: [], lastSeq: 2, state: state, inProgress: nil
        )), requestId: "fetch")
        XCTAssertEqual(model.apiRetryStatus?.title, "Retrying (1/10): Offline")
        model.connectionLost()
        XCTAssertNil(model.apiRetryStatus)
    }
}
