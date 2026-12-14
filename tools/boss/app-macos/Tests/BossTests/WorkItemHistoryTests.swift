import XCTest
@testable import Boss

final class WorkItemHistoryTests: XCTestCase {
    func testLocalDaysReverseTiesAndKeepUnknownDatesLast() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let midnight = try XCTUnwrap(ISO8601DateFormatter().date(from: "2026-12-14T06:00:00Z"))
        let timestamp = Int64(midnight.timeIntervalSince1970)
        let events = [event("earlier", at: timestamp - 1), event("first", at: timestamp),
                      event("second", at: timestamp), event("unknown", at: nil)]
        let groups = WorkItemHistoryPresentation.days(events, calendar: calendar)
        XCTAssertEqual(groups.map { $0.events.map(\.id) }, [["second", "first"], ["earlier"], ["unknown"]])
        XCTAssertEqual(WorkItemHistoryPresentation.dayLabel(groups[0].date, now: midnight, calendar: calendar), "Today")
        XCTAssertEqual(WorkItemHistoryPresentation.dayLabel(groups[1].date, now: midnight, calendar: calendar), "Yesterday")
        XCTAssertEqual(WorkItemHistoryPresentation.dayLabel(groups[2].date), "Date unknown")
    }

    func testRunSentenceKeepsOutcomeAndDurationWithoutDriver() {
        var run = event("finished", at: nil)
        run = WorkItemHistoryEvent(id: run.id, workItemId: "root", kind: "run_finished",
                                   title: "codex implementation run finished (timed_out, 5 min)", actor: "codex")
        XCTAssertEqual(WorkItemHistoryPresentation.sentence(run), "Implementation run finished (timed out, 5 min).")
        XCTAssertEqual(WorkItemHistoryPresentation.time(run), "Time not recorded")
    }

    func testWireMetadataPreservesNestedValuesAndUnknownEventKinds() throws {
        let raw: [String: Any] = [
            "id": "new-event", "work_item_id": "root", "kind": "future_event", "title": "Something happened",
            "links": [], "metadata": ["execution_id": "exec_sample", "counts": ["findings": 2]],
            "timestamp_is_lower_bound": true, "occurred_at_epoch_s": 1_797_264_000,
        ]
        let decoded = try XCTUnwrap(UsageWireDecoder.decode(WorkItemHistoryEvent.self, from: raw))
        XCTAssertEqual(decoded.metadata["execution_id"]?.text, "exec_sample")
        XCTAssertEqual(decoded.metadata["counts"]?.text, "findings: 2")
        XCTAssertTrue(WorkItemHistoryPresentation.time(decoded).hasPrefix("On or after"))
        XCTAssertEqual(WorkItemHistoryPresentation.icon(decoded.kind), "clock")
    }

    @MainActor func testHistoryErrorsStayScopedToTheirRequest() {
        let model = ChatViewModel(socketPath: "/tmp/history-test.sock")
        model.workItemHistories["root"] = WorkItemHistoryState()
        model.workItemHistories["root"]?.beginRequest(requestId: "old")
        model.workItemHistories["root"]?.beginRequest(requestId: "new")
        XCTAssertFalse(model.receiveWorkItemHistoryError(message: "Old error", requestId: "old"))
        XCTAssertTrue(model.receiveWorkItemHistoryError(message: "History unavailable", requestId: "new"))
        XCTAssertEqual(model.workItemHistories["root"]?.error, "History unavailable")
        XCTAssertFalse(model.workItemHistories["root"]!.loading)
    }

    private func event(_ id: String, at time: Int64?) -> WorkItemHistoryEvent {
        WorkItemHistoryEvent(id: id, workItemId: "root", kind: "work_item_created",
                             title: "Work item created", occurredAtEpochS: time)
    }
}
