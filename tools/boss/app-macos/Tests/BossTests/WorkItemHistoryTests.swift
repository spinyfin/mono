import AppKit
import SwiftUI
import XCTest
@testable import Boss

final class WorkItemHistoryTests: XCTestCase {
    func testAttemptGroupsSplitOnExecutionAndKeepUnattributedTogether() {
        let attempt1 = runEvent("a1", kind: "run_finished", runID: "run-1", at: 100)
        var first = attempt1
        first.metadata["execution_id"] = .string("exec-1")
        first.metadata["attempt_label"] = .string("Attempt 1")
        first.metadata["attempt_number"] = .number(1)
        var second = runEvent("a2", kind: "run_finished", runID: "run-2", at: 200)
        second.metadata["execution_id"] = .string("exec-2")
        second.metadata["attempt_label"] = .string("Attempt 2 — retry after attempt 1 was reaped")
        second.metadata["attempt_number"] = .number(2)
        let created = event("created", at: 50)
        let rows = WorkHistoryRowPresentation.rows([second, first, created])
        let byID = Dictionary(uniqueKeysWithValues: rows.map { ($0.id, $0) })
        let groups = WorkItemHistoryPresentation.attemptGroups(rows.map(\.event), rowsByID: byID)
        XCTAssertEqual(groups.map(\.label), [
            "Attempt 2 — retry after attempt 1 was reaped",
            "Attempt 1",
            nil
        ])
        XCTAssertEqual(groups.map { $0.rows.map(\.id) }, [[second.id], [first.id], [created.id]])
        XCTAssertEqual(
            groups.indices.map { WorkItemHistoryPresentation.groupHeader(at: $0, in: groups) },
            [
                "Attempt 2 — retry after attempt 1 was reaped",
                "Attempt 1",
                "Other activity"
            ]
        )
    }

    func testUnlabelledGroupsBeforeAttemptStayHeaderlessAndConsecutiveUnlabelledShareBoundary() {
        let topUnlabelled = event("top", at: 300)
        var attempt1 = runEvent("a1", kind: "run_finished", runID: "run-1", at: 200)
        attempt1.metadata["execution_id"] = .string("exec-1")
        attempt1.metadata["attempt_label"] = .string("Attempt 1")
        let ci = event("ci", at: 150)
        var singleReview = runEvent("rev", kind: "run_finished", runID: "run-rev", at: 100)
        singleReview.metadata["execution_id"] = .string("exec-rev")
        let rows = WorkHistoryRowPresentation.rows([topUnlabelled, attempt1, ci, singleReview])
        let byID = Dictionary(uniqueKeysWithValues: rows.map { ($0.id, $0) })
        let groups = WorkItemHistoryPresentation.attemptGroups(rows.map(\.event), rowsByID: byID)
        XCTAssertEqual(
            groups.indices.map { WorkItemHistoryPresentation.groupHeader(at: $0, in: groups) },
            [nil, "Attempt 1", "Other activity", nil]
        )
    }

    func testLastActivitySuffixIncludesDateWhenDifferentCalendarDay() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let last = try XCTUnwrap(calendar.date(from: DateComponents(
            calendar: calendar, timeZone: calendar.timeZone,
            year: 2026, month: 12, day: 13, hour: 23, minute: 50
        )))
        let end = try XCTUnwrap(calendar.date(from: DateComponents(
            calendar: calendar, timeZone: calendar.timeZone,
            year: 2026, month: 12, day: 14, hour: 2, minute: 4
        )))
        let finished = WorkItemHistoryEvent(
            id: "end-cross-day", workItemId: "root", kind: "run_finished",
            title: "codex implementation run finished",
            metadata: [
                "run_id": .string("run-1"),
                "execution_id": .string("exec-1"),
                "outcome_cause": .string("orphaned (idle >2h, reaped as stale)"),
                "last_activity_epoch_s": .number(Double(last.timeIntervalSince1970))
            ],
            actor: "codex", durationSecs: 8040,
            occurredAtEpochS: Int64(end.timeIntervalSince1970), outcome: "orphaned"
        )
        let row = WorkHistoryRowPresentation(event: finished, started: nil)
        XCTAssertEqual(
            row.lastActivitySuffix(calendar: calendar),
            "; last activity Dec 13, 11:50 PM, reaped 2:04 AM"
        )

        let priorYearLast = try XCTUnwrap(calendar.date(from: DateComponents(
            calendar: calendar, timeZone: calendar.timeZone,
            year: 2025, month: 12, day: 31, hour: 23, minute: 50
        )))
        let newYearEnd = try XCTUnwrap(calendar.date(from: DateComponents(
            calendar: calendar, timeZone: calendar.timeZone,
            year: 2026, month: 1, day: 1, hour: 2, minute: 4
        )))
        var crossYear = finished
        crossYear.metadata["last_activity_epoch_s"] = .number(Double(priorYearLast.timeIntervalSince1970))
        crossYear.occurredAtEpochS = Int64(newYearEnd.timeIntervalSince1970)
        XCTAssertEqual(
            WorkHistoryRowPresentation(event: crossYear, started: nil).lastActivitySuffix(calendar: calendar),
            "; last activity Dec 31, 2025, 11:50 PM, reaped 2:04 AM"
        )
    }

    func testFinishTitleUsesRecordedCauseAndLocalLastActivity() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        var components = DateComponents(calendar: calendar, timeZone: calendar.timeZone,
                                        year: 2026, month: 12, day: 14, hour: 12, minute: 3)
        let last = try XCTUnwrap(calendar.date(from: components))
        components.hour = 14
        components.minute = 4
        let end = try XCTUnwrap(calendar.date(from: components))
        let finished = WorkItemHistoryEvent(
            id: "end", workItemId: "root", kind: "run_finished",
            title: "codex implementation run finished (orphaned (idle >2h, reaped as stale), 2h 9m)",
            metadata: [
                "run_id": .string("run-1"),
                "execution_id": .string("exec-1"),
                "outcome_cause": .string("orphaned (idle >2h, reaped as stale)"),
                "last_activity_epoch_s": .number(Double(last.timeIntervalSince1970))
            ],
            actor: "codex", durationSecs: 7740,
            occurredAtEpochS: Int64(end.timeIntervalSince1970), outcome: "orphaned"
        )
        let row = WorkHistoryRowPresentation(event: finished, started: nil)
        XCTAssertEqual(
            row.title(calendar: calendar),
            "Implementation run orphaned (idle >2h, reaped as stale), 2h 9m; last activity 12:03 PM, reaped 2:04 PM"
        )
    }

    func testExpandedMetadataFormatsLastActivityWithFriendlyDateAndOmitsRawEpoch() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let components = DateComponents(calendar: calendar, timeZone: calendar.timeZone,
                                        year: 2026, month: 12, day: 14, hour: 12, minute: 3)
        let last = try XCTUnwrap(calendar.date(from: components))
        let epoch = Int64(last.timeIntervalSince1970)
        let finished = WorkItemHistoryEvent(
            id: "end", workItemId: "root", kind: "run_finished",
            title: "codex implementation run finished",
            metadata: [
                "execution_id": .string("exec-1"),
                "last_activity_epoch_s": .number(Double(epoch)),
                "last_activity_rfc3339": .string("2026-12-14T18:03:00Z"),
                "outcome_cause": .string("orphaned (idle >2h, reaped as stale)")
            ],
            actor: "codex", occurredAtEpochS: epoch + 7200, outcome: "orphaned"
        )
        let fields = WorkHistoryEventRow.metadataFields(for: finished, calendar: calendar)
        let labels = fields.map(\.label)
        XCTAssertTrue(labels.contains("Last activity"))
        XCTAssertFalse(labels.contains("Last Activity Epoch S"))
        XCTAssertFalse(labels.contains("Last Activity Rfc3339"))
        let expected = try XCTUnwrap(FriendlyDate.format(epochSeconds: epoch, calendar: calendar, includeTodayLabel: true))
        XCTAssertEqual(fields.first { $0.label == "Last activity" }?.value, expected)
        XCTAssertFalse(fields.contains { $0.value == String(epoch) })
        XCTAssertEqual(fields.first { $0.label == "Last activity" }?.help,
                       FriendlyDate.absolute(last, calendar: calendar))

        var rfcOnly = finished
        rfcOnly.metadata["last_activity_epoch_s"] = nil
        rfcOnly.metadata["last_activity_rfc3339"] = .string("2026-12-14T18:03:00.000Z")
        let fallback = WorkHistoryEventRow.metadataFields(for: rfcOnly, calendar: calendar)
        XCTAssertEqual(fallback.first { $0.label == "Last activity" }?.help,
                       FriendlyDate.absolute(last, calendar: calendar))
    }

    func testRunFoldingPreservesBothRecordsAndSeparatesRetries() {
        let first = runEvent("first-start", kind: "run_started", runID: "first", at: 100)
        let retry = runEvent("retry-start", kind: "run_started", runID: "retry", at: 120)
        var finish = runEvent("first-end", kind: "run_finished", runID: "first", at: 160)
        finish.outcome = "delivered"
        finish.durationSecs = 60
        let rows = WorkHistoryRowPresentation.rows([first, retry, finish])
        XCTAssertEqual(rows.map(\.id), [retry.id, finish.id])
        XCTAssertEqual(rows.last?.records, [first, finish])
        XCTAssertEqual(rows.last?.title, "Review run completed, 1m")
        XCTAssertEqual(rows.first?.title, "Review run running")
    }

    func testImplementationStartsStayAsTheirOwnRow() {
        var start = runEvent("start", kind: "run_started", runID: "run", at: 100)
        start.metadata["folds_into_finish"] = nil
        let finish = runEvent("finish", kind: "run_finished", runID: "run", at: 160)
        let rows = WorkHistoryRowPresentation.rows([start, finish])
        XCTAssertEqual(rows.map(\.records), [[start], [finish]])
        XCTAssertEqual(rows.first?.title, "Review run started.")
    }

    func testANamedPullRequestIsSplitOutAsItsLink() {
        let pr = WorkItemHistoryLink(kind: "pull_request", label: "A title", target: "https://example.org/pull/12")
        let merged = WorkItemHistoryEvent(id: "merged", workItemId: "root", kind: "pr_merged",
                                          title: "Pull request merged: PR #12", links: [pr], occurredAtEpochS: 100)
        let row = WorkHistoryRowPresentation(event: merged)
        XCTAssertEqual(row.namedPR?.prefix, "Pull request merged:")
        XCTAssertEqual(row.namedPR?.label, "PR #12")
        XCTAssertEqual(row.inlineLinks(ownPR: nil).map(\.link), [])
        XCTAssertEqual(row.links.map(\.link), [pr])
    }

    func testRunFoldingHandlesUnknownFinishTimeAndNeverGuessesMissingIdentity() {
        let start = runEvent("start", kind: "run_started", runID: "run", at: 100)
        let finish = runEvent("finish", kind: "run_finished", runID: "run", at: nil)
        let folded = WorkHistoryRowPresentation.rows([finish, start])
        XCTAssertEqual(folded.map(\.records), [[start, finish]])
        var other = finish
        other.metadata = [:]
        XCTAssertEqual(WorkHistoryRowPresentation.rows([start, other]).map(\.event), [start, other])
        let duplicate = runEvent("duplicate-start", kind: "run_started", runID: "run", at: 101)
        XCTAssertEqual(WorkHistoryRowPresentation.rows([start, duplicate, finish]).map(\.event),
                       [start, duplicate, finish])
    }

    func testRepeatedPRLinksAreOnlyFoldedAndRunLinksRetainTheirSource() throws {
        var start = runEvent("start", kind: "run_started", runID: "run", at: 100)
        var end = runEvent("end", kind: "run_finished", runID: "run", at: 160)
        let transcript = WorkItemHistoryLink(kind: "transcript", label: "Transcript", target: "/run")
        let ownPR = WorkItemHistoryLink(kind: "pull_request", label: "Own PR", target: "https://example.org/pull/1")
        let otherPR = WorkItemHistoryLink(kind: "pull_request", label: "Related PR", target: "https://example.org/pull/2")
        start.links = [transcript]
        end.links = [ownPR, otherPR]
        let row = try XCTUnwrap(WorkHistoryRowPresentation.rows([start, end]).first)
        XCTAssertEqual(row.inlineLinks(ownPR: ownPR.target).map(\.link), [otherPR, transcript])
        XCTAssertEqual(row.links.map(\.link), [ownPR, otherPR, transcript])
        XCTAssertEqual(row.links.last?.event, start)
    }

    private func runEvent(_ id: String, kind: String, runID: String, at: Int64?) -> WorkItemHistoryEvent {
        WorkItemHistoryEvent(id: id, workItemId: "root", kind: kind,
                             title: "codex review run " + (kind == "run_started" ? "started" : "finished"),
                             metadata: ["run_id": .string(runID), "execution_id": .string("same-execution"),
                                        "folds_into_finish": .bool(true)],
                             actor: "codex", occurredAtEpochS: at)
    }

    func testLocalDaysReverseTiesAndKeepUnknownDatesLast() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let midnight = try XCTUnwrap(ISO8601DateFormatter().date(from: "2026-12-14T06:00:00Z"))
        let sameYearEarlier = try XCTUnwrap(ISO8601DateFormatter().date(from: "2026-12-10T18:00:00Z"))
        let priorYear = try XCTUnwrap(ISO8601DateFormatter().date(from: "2025-12-10T18:00:00Z"))
        let timestamp = Int64(midnight.timeIntervalSince1970)
        let events = [event("earlier", at: timestamp - 1), event("first", at: timestamp),
                      event("second", at: timestamp), event("unknown", at: nil)]
        let groups = WorkItemHistoryPresentation.days(events, calendar: calendar)
        XCTAssertEqual(groups.map { $0.events.map(\.id) }, [["second", "first"], ["earlier"], ["unknown"]])
        XCTAssertEqual(WorkItemHistoryPresentation.dayLabel(groups[0].date, now: midnight, calendar: calendar), "Today")
        XCTAssertEqual(WorkItemHistoryPresentation.dayLabel(groups[1].date, now: midnight, calendar: calendar), "Yesterday")
        XCTAssertEqual(WorkItemHistoryPresentation.dayLabel(sameYearEarlier, now: midnight, calendar: calendar), "December 10")
        XCTAssertEqual(WorkItemHistoryPresentation.dayLabel(priorYear, now: midnight, calendar: calendar), "December 10, 2025")
        XCTAssertEqual(WorkItemHistoryPresentation.dayLabel(groups[2].date), "Date unknown")
        XCTAssertEqual(WorkItemHistoryPresentation.time(events[1], calendar: calendar), "12:00 AM")
        XCTAssertEqual(
            WorkItemHistoryPresentation.timeTooltip(events[1], calendar: calendar),
            FriendlyDate.absolute(midnight, calendar: calendar)
        )
    }

    func testRunSentenceKeepsOutcomeAndDurationWithoutDriver() {
        var run = event("finished", at: nil)
        run = WorkItemHistoryEvent(id: run.id, workItemId: "root", kind: "run_finished",
                                   title: "codex implementation run finished (timed out, 5 min)", actor: "codex")
        XCTAssertEqual(WorkItemHistoryPresentation.sentence(run), "Implementation run finished (timed out, 5 min).")
        XCTAssertEqual(WorkItemHistoryPresentation.time(run), "Time not recorded")
        XCTAssertNil(WorkItemHistoryPresentation.timeTooltip(run))
    }

    func testUserAuthoredTitlePreservesIdentifiersAndUnderscores() {
        let titled = WorkItemHistoryEvent(
            id: "created:1", workItemId: "root", kind: "work_item_created",
            title: "Fix P99 latency in task_status_audit"
        )
        XCTAssertEqual(
            WorkItemHistoryPresentation.sentence(titled),
            "Fix P99 latency in task_status_audit."
        )
    }

    @MainActor func testPerRunTranscriptsStaySeparateForOneExecution() {
        let model = ChatViewModel(socketPath: "/tmp/history-transcript-test.sock")
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "execution_transcript" { sent.append(payload) }
        }
        model.loadTranscript(executionId: "exec_1", runId: "run_1")
        model.loadTranscript(executionId: "exec_1", runId: "run_2")
        XCTAssertEqual(sent.count, 2)
        XCTAssertEqual(sent[0]["run_id"] as? String, "run_1")
        XCTAssertEqual(sent[1]["run_id"] as? String, "run_2")

        let firstSeg = TranscriptSegmentVM(
            seq: 1, role: .assistant, label: "Assistant", timestamp: nil, model: nil,
            markdown: "First run output", collapsible: false, defaultCollapsed: false, truncated: nil
        )
        let secondSeg = TranscriptSegmentVM(
            seq: 1, role: .assistant, label: "Assistant", timestamp: nil, model: nil,
            markdown: "Second run output", collapsible: false, defaultCollapsed: false, truncated: nil
        )
        model.applyEventForTest(.executionTranscriptResult(
            executionId: "exec_1", runId: "run_1", segments: [firstSeg], isLive: false, complete: true
        ))
        model.applyEventForTest(.executionTranscriptResult(
            executionId: "exec_1", runId: "run_2", segments: [secondSeg], isLive: false, complete: true
        ))

        if case .loaded(let doc1) = model.transcriptState(executionId: "exec_1", runId: "run_1") {
            XCTAssertEqual(doc1.segments.map(\.markdown), ["First run output"])
        } else { XCTFail("Expected first run transcript") }
        if case .loaded(let doc2) = model.transcriptState(executionId: "exec_1", runId: "run_2") {
            XCTAssertEqual(doc2.segments.map(\.markdown), ["Second run output"])
        } else { XCTFail("Expected second run transcript") }
    }

    @MainActor func testOpenTranscriptViewerSwitchesToSecondRequestedRunForSameTask() {
        let model = ChatViewModel(socketPath: "/tmp/history-transcript-switch-test.sock")
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "execution_transcript" { sent.append(payload) }
        }
        model.requestTranscriptSelection(taskId: "task_1", executionId: "exec_1", runId: "run_1")
        let ref = TranscriptViewerRef(taskId: "task_1", preselectExecutionId: "exec_1", preselectRunId: "run_1")
        let hosting = NSHostingView(rootView: TranscriptViewerView(ref: ref).environmentObject(model))
        hosting.frame = NSRect(x: 0, y: 0, width: 900, height: 600)
        let window = NSWindow(
            contentRect: hosting.frame, styleMask: [.titled], backing: .buffered, defer: false
        )
        window.contentView = hosting
        hosting.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        hosting.layoutSubtreeIfNeeded()

        XCTAssertNil(model.pendingTranscriptSelectionByTaskID["task_1"])
        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent[0]["execution_id"] as? String, "exec_1")
        XCTAssertEqual(sent[0]["run_id"] as? String, "run_1")

        // Second run on the same execution while the window stays open.
        model.requestTranscriptSelection(taskId: "task_1", executionId: "exec_1", runId: "run_2")
        hosting.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        hosting.layoutSubtreeIfNeeded()

        XCTAssertNil(model.pendingTranscriptSelectionByTaskID["task_1"])
        XCTAssertEqual(sent.count, 2)
        XCTAssertEqual(sent[1]["execution_id"] as? String, "exec_1")
        XCTAssertEqual(sent[1]["run_id"] as? String, "run_2")

        // Third run on a different execution while the window stays open: run_id must stay intact.
        model.requestTranscriptSelection(taskId: "task_1", executionId: "exec_2", runId: "run_3")
        hosting.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        hosting.layoutSubtreeIfNeeded()

        XCTAssertNil(model.pendingTranscriptSelectionByTaskID["task_1"])
        XCTAssertEqual(sent.count, 3)
        XCTAssertEqual(sent[2]["execution_id"] as? String, "exec_2")
        XCTAssertEqual(sent[2]["run_id"] as? String, "run_3")
        withExtendedLifetime(window) {}
    }

    func testDurationReusesSharedTokenUsageFormatter() {
        XCTAssertEqual(WorkItemHistoryPresentation.duration(nil), "Duration unknown")
        XCTAssertEqual(WorkItemHistoryPresentation.duration(300), "5m")
        XCTAssertEqual(WorkItemHistoryPresentation.duration(3660), "1h 1m")
    }

    func testExpandedDetailsKeepEveryCombinedLedgerRow() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        func record(_ id: Int, _ time: Int64, _ basis: String, _ intent: String) -> HistoryDetailValue {
            .object([
                "audit_id": .number(Double(id)), "time": .number(Double(time)), "event": .string("merged"),
                "basis": .string(basis), "intent_id": .string(intent),
            ])
        }
        var merged = event("merged", at: 1_797_264_000)
        merged.metadata["merge_records"] = .array([
            record(1, 1_797_264_000, "first_path", "intent-a"),
            record(2, 1_797_264_007, "second_path", "intent-b"),
        ])
        let records = WorkHistoryEventRow.mergeRecords(for: merged, calendar: calendar)
        XCTAssertEqual(records.map(\.summary), ["Merged", "Merged"])
        for label in ["Audit id", "Basis", "Intent id"] {
            let values = records.map { $0.fields.first { $0.label == label }?.value }
            XCTAssertEqual(Set(values).count, 2, label)
        }
        XCTAssertEqual(Set(records.map { $0.fields.first { $0.label == "Time" }?.help }).count, 2)
        XCTAssertFalse(WorkHistoryEventRow.metadataFields(for: merged).contains { $0.label.contains("Merge") })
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

    func testMergeCancelledAndDequeuedUseTheSameIconsAsEndedAndDeferred() {
        XCTAssertEqual(WorkItemHistoryPresentation.icon("merge_cancelled"), "xmark.circle")
        XCTAssertEqual(WorkItemHistoryPresentation.icon("merge_dequeued"), "pause.circle")
        XCTAssertEqual(WorkItemHistoryPresentation.icon("merge_ended"), "xmark.circle")
        XCTAssertEqual(WorkItemHistoryPresentation.icon("merge_deferred"), "pause.circle")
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

    func testDisabledHistoryIsDistinctFromRetryableFailures() {
        var state = WorkItemHistoryState()
        state.beginRequest(requestId: "disabled")
        state.receiveError(
            message: "work-item history RPC is disabled (`work_item_history_rpc` is off)",
            requestId: "disabled"
        )
        XCTAssertTrue(state.historyDisabled)
        state.beginRequest(requestId: "retry")
        XCTAssertFalse(state.historyDisabled)
        state.receiveError(message: "The engine did not answer in time.", requestId: "retry")
        XCTAssertFalse(state.historyDisabled)
    }

    private func event(_ id: String, at time: Int64?) -> WorkItemHistoryEvent {
        WorkItemHistoryEvent(id: id, workItemId: "root", kind: "work_item_created",
                             title: "Work item created", occurredAtEpochS: time)
    }
}
