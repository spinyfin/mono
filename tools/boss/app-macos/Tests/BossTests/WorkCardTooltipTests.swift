import XCTest
@testable import Boss

@MainActor
final class WorkCardTooltipTests: XCTestCase {
    private func makeTask(id: String) -> WorkTask {
        WorkTask(
            id: id,
            productID: "product_test",
            projectID: nil,
            kind: "chore",
            name: "Tooltip test item",
            description: "",
            status: "active",
            priority: "medium",
            ordinal: nil,
            prURL: nil,
            deletedAt: nil,
            createdAt: "0",
            updatedAt: "0",
            autostart: true
        )
    }

    private func cardStatus(
        _ task: WorkTask,
        _ id: WorkCardStatus.ID,
        context: WorkCardSnapshotContext
    ) -> WorkCardStatus {
        WorkCardStatus.build(task: task, context: context).first { $0.id == id }!
    }

    func testQueuedMergeDetailHelpComposesFullDetailAndLabeledEnqueuedTimestamp() throws {
        let enqueuedAt = "1800000000"
        let abs = try XCTUnwrap(FriendlyDate.absolute(enqueuedAt))
        var item = makeTask(id: "merge-queued-help")
        item.prURL = "https://github.com/spinyfin/mono/pull/999"
        item.mergeQueueState = "queued"
        item.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: in queue",
            "detail": "Waiting for required checks.",
            "tone": "progress"
        ])
        item.mergeQueueDetail = #"{"position":2,"state":"QUEUED","enqueued_at":"\#(enqueuedAt)","section_order":2}"#
        let merge = cardStatus(item, .merge, context: .init(column: .review))
        XCTAssertEqual(merge.timestampTooltip, "Queued: \(abs)")
        XCTAssertTrue(merge.detailHelpText.hasPrefix(merge.detail))
        XCTAssertTrue(merge.detailHelpText.hasSuffix("\nQueued: \(abs)"))
    }

    func testRetryScheduledDetailHelpKeepsDetailAndLabelsTimestamps() throws {
        let retryAt: Int64 = 1_800_000_000
        let abs = try XCTUnwrap(FriendlyDate.absolute(epochSeconds: retryAt))
        var status = WorkCardStatus(id: .merge, tone: .pending, symbol: "clock", summary: "Merge")
        status.detail = "Merge was rejected"
        status.retryReason = "Merge was rejected"
        status.retryAt = retryAt
        status.retrySupplement = "Small-overage allowance"
        status.timestampTooltip = "Queued: earlier"
        XCTAssertEqual(
            status.detailHelpText,
            "\(status.detailCaption())\nRetries: \(abs)\nQueued: earlier"
        )
        XCTAssertTrue(status.detailHelpText.contains("Small-overage allowance"))
    }

    func testWaitingWorkerPopoversComposeDetailAndUntilTimestampTooltip() throws {
        let waitExpiry = "1800001200"
        let abs = try XCTUnwrap(FriendlyDate.absolute(waitExpiry))
        let workerA = WorkerLiveState(
            name: "Data", slotId: 1, runId: "run-wait-a", model: "claude-opus",
            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
            activity: .waitingOnWork, liveStatus: nil, liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true,
            waitReason: "Buildkite CI", waitExpiresAt: waitExpiry
        )

        let single = cardStatus(
            makeTask(id: "worker-wait-single"), .worker,
            context: .init(column: .doing, liveState: workerA)
        )
        XCTAssertEqual(single.attachedWorkers.count, 1)
        XCTAssertEqual(single.attachedWorkers[0].timestampTooltip, "Until: \(abs)")
        XCTAssertEqual(single.attachedWorkers[0].detailHelpText, "\(single.attachedWorkers[0].detailText)\nUntil: \(abs)")

        let workerB = WorkerLiveState(
            name: "Nog", slotId: 2, runId: "run-active-b", model: "claude-sonnet",
            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
            activity: .working, liveStatus: "Running tests", liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true
        )
        let multi = cardStatus(
            makeTask(id: "worker-wait-multi"), .worker,
            context: .init(column: .doing, liveState: workerA, attachedWorkers: [workerA, workerB])
        )
        XCTAssertEqual(multi.attachedWorkers.count, 2)
        XCTAssertEqual(multi.attachedWorkers[0].timestampTooltip, "Until: \(abs)")
        XCTAssertEqual(multi.attachedWorkers[0].detailHelpText, "\(multi.attachedWorkers[0].detailText)\nUntil: \(abs)")
        XCTAssertNil(multi.attachedWorkers[1].timestampTooltip)
        XCTAssertEqual(multi.attachedWorkers[1].detailHelpText, multi.attachedWorkers[1].detailText)
    }
}
