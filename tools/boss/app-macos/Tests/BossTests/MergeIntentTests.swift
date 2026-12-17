import XCTest
@testable import Boss

/// Covers the standing merge request on a card (`Task.merge_intent`): it
/// decodes from the wire, an older engine's payload decodes as "none", and
/// the card and popover show the engine's own words about it.
@MainActor
final class MergeIntentTests: XCTestCase {

    private let approved = "aaaaaaa1111111111111111111111111111111aa"
    private let fixed = "bbbbbbb2222222222222222222222222222222bb"
    private let explanation = "A merge was requested at aaaaaaa. An automatic CI fix has since changed the PR (now bbbbbbb). Review the change, then merge again."

    private func intentPayload(status: String, ended: Bool = false) -> [String: Any] {
        var payload: [String: Any] = [
            "id": "mi_1",
            "work_item_id": "task_merge_1",
            "pr_url": "https://github.com/example/repo/pull/42",
            "status": status,
            "approved_head_sha": approved,
            "automatic_merges": 0,
            "requested_at": "100",
        ]
        if ended {
            payload["decided_head_sha"] = fixed
            payload["reason"] = "no_decision"
            payload["detail"] = explanation
            payload["ended_at"] = "200"
        }
        return payload
    }

    private func reviewTask(
        mergeIntent: [String: Any]? = nil,
        mergeQueueState: String? = nil,
        mergeQueueDetail: String? = nil,
        engineStatusDetail: String? = nil
    ) throws -> WorkTask {
        var payload: [String: Any] = [
            "id": "task_merge_1",
            "product_id": "prod_test",
            "kind": "chore",
            "name": "Ship it",
            "description": "",
            "status": "in_review",
            "pr_url": "https://github.com/example/repo/pull/42",
            "created_at": "2026-11-18T00:00:00Z",
            "updated_at": "2026-11-18T00:00:00Z",
        ]
        payload["merge_intent"] = mergeIntent
        payload["merge_queue_state"] = mergeQueueState
        payload["merge_queue_detail"] = mergeQueueDetail
        payload["merge_popover_status"] = engineStatusDetail.map {
            ["summary": "Merge: paused", "detail": $0, "tone": "attention"]
        }
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        return try XCTUnwrap(client.parseTask(payload))
    }

    private func cardLine(_ task: WorkTask, workerStatus: String? = nil) -> String? {
        var context = WorkCardSnapshotContext(column: .review)
        context.liveStatus = workerStatus
        return WorkCardSnapshot.build(task: task, context: context).liveStatus
    }

    func testWaitingMergeShowsEngineStatus() {
        let intent = WorkMergeIntent(status: "active", detail: "Will merge when checks pass")
        XCTAssertEqual(intent.standingLabel(inMergingSection: false), "Will merge when checks pass")
        XCTAssertNil(intent.standingLabel(inMergingSection: true))
    }

    func testDecodesAStandingAndAnEndedRequest() throws {
        let standing = try XCTUnwrap(reviewTask(mergeIntent: intentPayload(status: "active")).mergeIntent)
        XCTAssertTrue(standing.isActive)
        XCTAssertEqual(standing.approvedHeadSha, approved)
        XCTAssertNil(standing.detail)

        let ended = try XCTUnwrap(
            reviewTask(mergeIntent: intentPayload(status: "needs_review", ended: true)).mergeIntent
        )
        XCTAssertFalse(ended.isActive)
        XCTAssertEqual(ended.decidedHeadSha, fixed)
        XCTAssertNil(ended.staleHeadSha)
        XCTAssertEqual(ended.reason, "no_decision")
        XCTAssertEqual(ended.detail, explanation)

        var stalePayload = intentPayload(status: "needs_review", ended: true)
        stalePayload["stale_head_sha"] = fixed
        let stale = try XCTUnwrap(WorkMergeIntent.parse(stalePayload))
        XCTAssertEqual(stale.staleHeadSha, fixed)
    }

    func testAPayloadWithoutARequestDecodesAsNone() throws {
        XCTAssertNil(try reviewTask().mergeIntent, "an engine that predates the field shows nothing")
        XCTAssertNil(WorkMergeIntent.parse(["detail": "no status"]))
        XCTAssertNil(WorkMergeIntent.parse("not an object"))
    }

    func testMergeHistoryAndProgressMoveToStatusPopover() throws {
        let paused = #"{"source":"conflict_resolution","status_label":"Merge paused: Conflict resolution needs a revision"}"#
        for state in ["active", "needs_review"] {
            let task = try reviewTask(mergeIntent: intentPayload(status: state, ended: state != "active"),
                                      mergeQueueDetail: paused,
                                      engineStatusDetail: "Merge paused: Conflict resolution needs a revision")
            let snapshot = WorkCardSnapshot.build(task: task, context: .init(column: .review))
            XCTAssertNil(snapshot.liveStatus)
            let merge = try XCTUnwrap(snapshot.statuses.first { $0.id == .merge })
            XCTAssertTrue(merge.detail.contains("Merge paused: Conflict resolution needs a revision"))
            XCTAssertEqual(cardLine(task, workerStatus: "Next up"), "Next up")
        }
        let merging = try reviewTask(mergeIntent: intentPayload(status: "active"), mergeQueueState: "queued")
        XCTAssertNil(cardLine(merging))
        XCTAssertNil(cardLine(try reviewTask()))
    }

    func testThePopoverRowShowsTheEnginesSentenceAndBothHeads() throws {
        let standing = try XCTUnwrap(WorkMergeIntent.parse(intentPayload(status: "active")))
        XCTAssertEqual(standing.popoverText, "Requested for aaaaaaa, still standing")

        var ended = try XCTUnwrap(WorkMergeIntent.parse(intentPayload(status: "needs_review", ended: true)))
        XCTAssertEqual(ended.popoverText, "\(explanation)\naaaaaaa → bbbbbbb")
        ended.automaticMerges = 2
        XCTAssertTrue(ended.popoverText.hasSuffix("\nRe-merged automatically 2×"))

        let bare = WorkMergeIntent(status: "lapsed")
        XCTAssertEqual(bare.popoverText, "Ended: lapsed", "a request with no sentence still says it ended")
    }
}
