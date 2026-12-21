import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// The Merge click journal: one stable click id per press on every surface,
/// blocked presses on disabled controls, confirmation resends, local drops,
/// disconnects, restarts and write failures. Each test journals into its own
/// temporary directory; merge behaviour itself is asserted unchanged
/// (request counts) where a press could plausibly have re-sent.
@MainActor
final class MergeClickHistoryTests: XCTestCase {
    private var dir: URL!
    private var journal: MergeClickJournal!
    private let ledger = MergeClickLedger.shared

    override func setUp() {
        super.setUp()
        let root = ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory()
        dir = URL(fileURLWithPath: root).appendingPathComponent("merge-clicks-\(UUID().uuidString)")
        journal = MergeClickJournal(directory: dir.path)
        ledger.reset(journal: journal)
        ledger.inputOverride = "pointer"
    }

    override func tearDown() {
        ledger.reset(journal: MergeClickJournal(directory: nil))
        ledger.inputOverride = nil
        ledger.itemContext = nil
        try? FileManager.default.removeItem(at: dir)
        try? FileManager.default.removeItem(atPath: dir.path + ".merge-click-failures")
        super.tearDown()
    }

    func testRapidRepeatsAreDistinctClicksAndSendOnce() {
        let model = makeModel()
        let task = makeTask(id: "rapid")
        model.engine.simulateConnectedForTesting = true
        var sends = 0
        model.engine.outboundRecorder = { payload in if payload["type"] as? String == "merge_when_ready" { sends += 1 } }

        pressAndConfirm(model, task)
        let firstRequest = model.mergeRequestIDsByTaskID[task.id]
        pressWhileRequesting(model, task)
        pressWhileRequesting(model, task)
        XCTAssertEqual(sends, 1, "repeat presses while in flight must not send again")
        reply(model, task, requestID: firstRequest, type: "merge_when_ready_accepted", action: "merge_requested")

        let presses = records().filter { $0.event == "press" }
        XCTAssertEqual(presses.count, 3)
        XCTAssertEqual(Set(presses.map(\.clickID)).count, 3, "each press gets its own click id")
        XCTAssertEqual(presses.first?.prURL, task.prURL)
        XCTAssertEqual(presses.first?.headSHA, "abc123")
        XCTAssertEqual(presses.first?.surface, "board_card")
        XCTAssertEqual(presses.first?.input, "pointer")

        let first = events(for: presses[0].clickID)
        XCTAssertEqual(first, ["press", "confirmation_shown", "confirmation_confirmed", "requested", "scheduled", "reply"])
        XCTAssertEqual(records().first { $0.event == "reply" }?.clickID, presses[0].clickID, "reply links to the press that sent it")
        XCTAssertEqual(records().first { $0.event == "scheduled" }?.requestID, firstRequest)
        for repeatPress in presses.dropFirst() {
            XCTAssertEqual(events(for: repeatPress.clickID), ["press", "requested", "dropped"])
            XCTAssertEqual(records().last { $0.clickID == repeatPress.clickID }?.reason, "request_in_flight")
        }
    }

    func testDisabledPressesAreRecordedSeparatelyWithoutActivating() {
        let model = makeModel()
        let task = makeTask(id: "disabled")
        var sends = 0
        model.engine.outboundRecorder = { _ in sends += 1 }

        ledger.recordBlockedPress(workItemID: task.id, surface: "navigator_header", reason: "Merge already requested")
        ledger.recordBlockedPress(workItemID: task.id, surface: "navigator_header", reason: "Merge already requested")

        XCTAssertEqual(sends, 0)
        XCTAssertTrue(model.mergingWhenReadyIDs.isEmpty)
        let blocked = records().filter { $0.event == "blocked_press" }
        XCTAssertEqual(blocked.count, 2)
        XCTAssertEqual(Set(blocked.map(\.clickID)).count, 2)
        XCTAssertEqual(blocked.first?.reason, "Merge already requested")
        XCTAssertEqual(blocked.first?.prURL, task.prURL)
        XCTAssertFalse(records().contains { $0.event == "press" }, "a blocked press is not counted as a press")
    }

    func testConfirmationResendLinksBothRequestsToTheOriginalPress() throws {
        let model = makeModel()
        let task = makeTask(id: "resend")
        model.engine.simulateConnectedForTesting = true

        pressAndConfirm(model, task)
        let first = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
        reply(model, task, requestID: first, type: "merge_confirmation_required")
        model.handleMergeConfirmation(workItemID: task.id, requestID: first,
                                      revisions: [OpenMergeRevision(id: "r", label: "revision", status: "open")])
        let confirmation = try XCTUnwrap(model.pendingMergeRevisionConfirmation)
        model.confirmMergeRevision(workItemID: task.id, confirmationID: confirmation.id)
        let second = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
        XCTAssertNotEqual(first, second)

        let presses = records().filter { $0.event == "press" }
        XCTAssertEqual(presses.count, 1, "the open-revisions resend is not a new click")
        let scheduled = records().filter { $0.event == "scheduled" }
        XCTAssertEqual(scheduled.map(\.requestID), [first, second])
        XCTAssertEqual(Set(scheduled.map(\.clickID)), [presses[0].clickID])
        XCTAssertEqual(scheduled.last?.detail, "resend confirming 1 open revision(s)")
        let confirmed = records().last { $0.event == "confirmation_confirmed" }
        XCTAssertEqual(confirmed?.reason, "open_revisions")
        XCTAssertEqual(confirmed?.clickID, presses[0].clickID)
    }

    func testCancelledConfirmationAndLocalDropsAreRecorded() {
        let model = makeModel()
        var noPR = makeTask(id: "no_pr")
        noPR.prURL = nil
        let offline = makeTask(id: "offline")

        MergeWhenReadyConsent.record("button_clicked", workItemID: offline.id, surface: "board_card")
        MergeWhenReadyConsent.record("confirmation_shown", workItemID: offline.id, surface: "board_card", ["dialog": "merge_when_ready"])
        MergeWhenReadyConsent.record("confirmation_answer", workItemID: offline.id, surface: "board_card",
                                     ["dialog": "merge_when_ready", "answer": "cancel"])
        pressAndConfirm(model, noPR)
        pressAndConfirm(model, offline) // not connected: the send fails locally

        let clicks = Dictionary(grouping: records().filter { !$0.clickID.isEmpty }, by: \.clickID)
        XCTAssertEqual(clicks.count, 3)
        let outcomes = Set(clicks.values.compactMap { $0.last.map { "\($0.event):\($0.reason ?? "")" } })
        XCTAssertEqual(outcomes, ["confirmation_cancelled:merge_when_ready", "dropped:no_pr", "send_failed:not_connected"])
    }

    func testDisconnectMarksTheInFlightClick() {
        let model = makeModel()
        let task = makeTask(id: "disconnect")
        model.engine.simulateConnectedForTesting = true
        pressAndConfirm(model, task)
        model.applyEventForTest(.disconnected)

        let press = records().first { $0.event == "press" }
        let lost = records().filter { $0.event == "connection_lost" }
        XCTAssertEqual(lost.count, 1)
        XCTAssertEqual(lost.first?.clickID, press?.clickID)
        XCTAssertEqual(lost.first?.requestID, records().first { $0.event == "scheduled" }?.requestID)
    }

    func testRestartKeepsEarlierClicksOnDiskAndNeverResends() throws {
        let model = makeModel()
        let task = makeTask(id: "restart")
        model.engine.simulateConnectedForTesting = true
        var sends = 0
        model.engine.outboundRecorder = { payload in if payload["type"] as? String == "merge_when_ready" { sends += 1 } }
        pressAndConfirm(model, task)

        // A restart: a new session and a new journal object on the same directory.
        ledger.reset(journal: MergeClickJournal(directory: dir.path))
        let restarted = makeModel()
        restarted.engine.simulateConnectedForTesting = true
        restarted.engine.outboundRecorder = { payload in if payload["type"] as? String == "merge_when_ready" { sends += 1 } }
        restarted.applyEventForTest(.disconnected)
        XCTAssertEqual(sends, 1, "a restart must not replay the earlier merge")
        pressAndConfirm(restarted, task)
        XCTAssertEqual(sends, 2)

        let onDisk = try fileRecords()
        XCTAssertEqual(onDisk.filter { $0.event == "press" }.count, 2)
        XCTAssertEqual(Set(onDisk.map(\.appSession)).count, 2)
        XCTAssertEqual(onDisk.filter { $0.event == "session_started" }.count, 2)
        XCTAssertEqual(Set(onDisk.map(\.eventID)).count, onDisk.count, "event ids are unique for de-duplication")
    }

    func testWriteFailureIsHeldAndReportedAsAGap() throws {
        let model = makeModel()
        try Data().write(to: dir) // a file where the directory should be
        let failing = MergeClickJournal(directory: dir.path)
        ledger.reset(journal: failing)
        ledger.recordBlockedPress(workItemID: "gap", surface: "navigator_header", reason: "Item is complete")
        XCTAssertGreaterThan(failing.failedWrites, 0)
        XCTAssertNil(model.workErrorMessage, "recording failures must stay in CLI history")
        let task = makeTask(id: "failed-recording")
        model.engine.simulateConnectedForTesting = true
        pressAndConfirm(model, task)
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id), "recording failures must not block merging")
        XCTAssertNil(model.workErrorMessage)

        try FileManager.default.removeItem(at: dir)
        ledger.recordBlockedPress(workItemID: "gap", surface: "navigator_header", reason: "Item is complete")
        let onDisk = try fileRecords()
        let gap = try XCTUnwrap(onDisk.first { $0.event == "recording_gap" })
        XCTAssertNotNil(gap.gapStartedEpochMs)
        XCTAssertEqual(onDisk.filter { $0.event == "blocked_press" }.count, 2, "held records are written late, not lost")
    }

    func testKillSwitchStopsRecordingAndMarksTheGap() {
        let model = makeModel()
        let task = makeTask(id: "flag")
        model.engine.simulateConnectedForTesting = true
        ledger.setRecordingEnabled(false)
        pressAndConfirm(model, task)
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id), "merge behaviour is unchanged with recording off")
        ledger.setRecordingEnabled(true)

        XCTAssertEqual(records().map(\.event), ["session_started", "recording_disabled", "recording_enabled"])
    }

    func testPressWithoutAFreshInputEventIsOneAccessibilityClick() {
        ledger.inputOverride = nil
        let model = makeModel()
        let task = makeTask(id: "accessibility")
        model.engine.simulateConnectedForTesting = true
        pressAndConfirm(model, task)
        let presses = records().filter { $0.event == "press" }
        XCTAssertEqual(presses.count, 1)
        XCTAssertEqual(presses.first?.input, "accessibility_or_programmatic")
    }

    func testConfirmationsOnTwoSurfacesKeepTheirOriginalClick() throws {
        let model = makeModel()
        let task = makeTask(id: "two_surfaces")
        model.engine.simulateConnectedForTesting = true
        for surface in ["board_card", "review_guide_viewer"] {
            MergeWhenReadyConsent.record("button_clicked", workItemID: task.id, surface: surface)
            MergeWhenReadyConsent.record("confirmation_shown", workItemID: task.id, surface: surface, ["dialog": "merge_when_ready"])
        }
        let first = try XCTUnwrap(records().first { $0.event == "press" })
        MergeWhenReadyConsent.record("confirmation_answer", workItemID: task.id, surface: "board_card",
                                     ["dialog": "merge_when_ready", "answer": "confirm"])
        model.mergeWhenReady(for: task)
        XCTAssertEqual(records().last { $0.event == "scheduled" }?.clickID, first.clickID)
        MergeWhenReadyConsent.record("confirmation_answer", workItemID: task.id, surface: "review_guide_viewer",
                                     ["dialog": "merge_when_ready", "answer": "cancel"])
        XCTAssertNotEqual(records().last?.clickID, first.clickID)
    }

    func testStaleRevisionAnswerOnAnotherItemDoesNotAttachToThePendingClick() throws {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        let first = makeTask(id: "item-a")
        let second = makeTask(id: "item-b")
        pressAndConfirm(model, first)
        let firstRequest = try XCTUnwrap(model.mergeRequestIDsByTaskID[first.id])
        reply(model, first, requestID: firstRequest, type: "merge_confirmation_required")
        model.handleMergeConfirmation(workItemID: first.id, requestID: firstRequest,
                                      revisions: [OpenMergeRevision(id: "r", label: "revision", status: "open")])
        let stale = try XCTUnwrap(model.pendingMergeRevisionConfirmation)
        model.cancelMergeRevisionConfirmation(workItemID: first.id, confirmationID: stale.id)
        pressAndConfirm(model, second)
        let secondRequest = try XCTUnwrap(model.mergeRequestIDsByTaskID[second.id])
        reply(model, second, requestID: secondRequest, type: "merge_confirmation_required")
        model.handleMergeConfirmation(workItemID: second.id, requestID: secondRequest,
                                      revisions: [OpenMergeRevision(id: "r2", label: "revision", status: "open")])
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, second.id)
        model.confirmMergeRevision(workItemID: first.id, confirmationID: stale.id)
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, second.id)
        let firstClick = try XCTUnwrap(records().first { $0.event == "press" && $0.workItemID == first.id }?.clickID)
        let secondClick = try XCTUnwrap(records().first { $0.event == "press" && $0.workItemID == second.id }?.clickID)
        XCTAssertFalse(records().contains { $0.clickID == secondClick && $0.event == "confirmation_stale" })
        XCTAssertEqual(records().last { $0.clickID == firstClick && $0.event.hasPrefix("confirmation_") }?.event, "confirmation_cancelled")
    }

    func testFailureEvidenceOlderThanRetentionIsRemoved() throws {
        let failures = URL(fileURLWithPath: dir.path + ".merge-click-failures")
        try FileManager.default.createDirectory(at: failures, withIntermediateDirectories: true)
        let stale = failures.appendingPathComponent("merge-click-failure-2020-01-01.jsonl")
        try "stale\n".write(to: stale, atomically: true, encoding: .utf8)
        let today = MergeClickJournal.utcDay(Int64(Date().timeIntervalSince1970 * 1000))
        let recent = failures.appendingPathComponent("merge-click-failure-\(today).jsonl")
        try "recent\n".write(to: recent, atomically: true, encoding: .utf8)
        ledger.recordBlockedPress(workItemID: "retain", surface: "board_card", reason: "disabled")
        XCTAssertFalse(FileManager.default.fileExists(atPath: stale.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: recent.path))
    }

    func testStaleRevisionAnswerDoesNotStealTheResend() throws {
        let model = makeModel()
        let task = makeTask(id: "stale")
        model.engine.simulateConnectedForTesting = true
        pressAndConfirm(model, task)
        let request = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
        reply(model, task, requestID: request, type: "merge_confirmation_required")
        model.handleMergeConfirmation(workItemID: task.id, requestID: request,
                                      revisions: [OpenMergeRevision(id: "r", label: "revision", status: "open")])
        let pending = try XCTUnwrap(model.pendingMergeRevisionConfirmation)
        model.confirmMergeRevision(workItemID: task.id, confirmationID: UUID())
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.id, pending.id)
        pressWhileRequesting(model, task)
        RunLoop.main.run(until: Date().addingTimeInterval(0.05))
        let presented = try XCTUnwrap(model.pendingMergeRevisionConfirmation)
        XCTAssertNotEqual(presented.id, pending.id, "a repeat re-presents the decision with a fresh dialog identity")
        model.confirmMergeRevision(workItemID: task.id, confirmationID: presented.id)
        let scheduled = records().filter { $0.event == "scheduled" }
        XCTAssertEqual(scheduled.count, 2)
        XCTAssertEqual(scheduled.first?.clickID, scheduled.last?.clickID)
    }

    func testKeyboardActivationIsRecordedOnce() {
        ledger.inputOverride = "keyboard"
        let model = makeModel()
        let task = makeTask(id: "keyboard")
        pressAndConfirm(model, task)
        let presses = records().filter { $0.event == "press" }
        XCTAssertEqual(presses.count, 1)
        XCTAssertEqual(presses.first?.input, "keyboard")
    }

    func testProgrammaticRequestIsNotCountedAsAPhysicalPress() {
        let model = makeModel()
        model.mergeWhenReady(for: makeTask(id: "programmatic"))
        XCTAssertFalse(records().contains { $0.event == "press" })
        XCTAssertEqual(records().filter { $0.event == "programmatic_request" }.count, 1)
    }

    func testAccessibilityPressRunsTheRealControlExactlyOnce() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            var activations = 0
            let host = NSHostingView(rootView: MergeWhenReadyControl(
                isRequesting: true, style: .regular, workItemID: "accessibility-control", surface: "board_card",
                onConfirm: { activations += 1 }
            ).frame(width: 200, height: 80))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 200, height: 80),
                                  styleMask: [.borderless], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            window.contentView = host
            defer { window.close() }
            host.frame = NSRect(x: 0, y: 0, width: 200, height: 80)
            host.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date().addingTimeInterval(0.05))
            host.layoutSubtreeIfNeeded()
            if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
                host.cacheDisplay(in: host.bounds, to: bitmap)
            }
            var tree: [String] = []
            AccessibilityTestHelpers.walk(host) {
                tree.append("\(type(of: $0)): role=\(AccessibilityTestHelpers.role(of: $0) ?? "nil") label=\(AccessibilityTestHelpers.label(of: $0) ?? "nil")")
            }
            let button = try XCTUnwrap(AccessibilityTestHelpers.findFirst(in: host) {
                AccessibilityTestHelpers.role(of: $0) == NSAccessibility.Role.button.rawValue
            }, tree.joined(separator: "\n"))
            let performAccessibilityPress = {
                (button as? NSButton)?.accessibilityPerformPress() ?? AccessibilityTestHelpers.performPress(button)
            }
            XCTAssertTrue(performAccessibilityPress())
            XCTAssertTrue(performAccessibilityPress())
            XCTAssertEqual(activations, 2)
            let presses = records().filter { $0.event == "press" }
            XCTAssertEqual(presses.count, 2)
            XCTAssertEqual(Set(presses.map(\.clickID)).count, 2)
            XCTAssertTrue(presses.allSatisfy { $0.input == "accessibility" })
        }
    }

    func testWriteFailureSurvivesRestartWithoutReplayingMerge() throws {
        let model = makeModel()
        var sends = 0
        model.engine.outboundRecorder = { _ in sends += 1 }
        ledger.recordBlockedPress(workItemID: "restart-gap", surface: "board_card", reason: "disabled")
        journal.failWritesForTesting = true
        ledger.recordBlockedPress(workItemID: "restart-gap", surface: "board_card", reason: "disabled")
        let failures = URL(fileURLWithPath: dir.path + ".merge-click-failures")
        defer { try? FileManager.default.removeItem(at: failures) }
        let paths = try FileManager.default.contentsOfDirectory(at: failures, includingPropertiesForKeys: nil)
        let evidence = try String(contentsOf: XCTUnwrap(paths.first), encoding: .utf8)
        XCTAssertTrue(evidence.contains("recording_gap"))
        ledger.reset(journal: MergeClickJournal(directory: dir.path))
        let restarted = makeModel()
        restarted.engine.outboundRecorder = { _ in sends += 1 }
        ledger.recordBlockedPress(workItemID: "restart-gap", surface: "board_card", reason: "disabled")
        XCTAssertEqual(sends, 0)
        XCTAssertEqual(try fileRecords().filter { $0.event == "blocked_press" }.count, 2)
        XCTAssertTrue(try String(contentsOf: XCTUnwrap(paths.first), encoding: .utf8).contains("recording_gap"))
    }

    func testLateConfirmationReplyCannotStealAcceptedDialog() throws {
        let model = makeModel()
        let task = makeTask(id: "late-confirmation")
        model.engine.simulateConnectedForTesting = true
        pressAndConfirm(model, task)
        let first = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
        model.expireMergeRequest(for: task.id, startedAt: try XCTUnwrap(model.mergeRequestStartedAt[task.id]))
        pressAndConfirm(model, task)
        let second = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
        let revisions = [OpenMergeRevision(id: "r", label: "revision", status: "open")]
        reply(model, task, requestID: second, type: "merge_confirmation_required")
        model.handleMergeConfirmation(workItemID: task.id, requestID: second, revisions: revisions)
        let accepted = try XCTUnwrap(model.pendingMergeRevisionConfirmation)
        reply(model, task, requestID: first, type: "merge_confirmation_required")
        model.handleMergeConfirmation(workItemID: task.id, requestID: first, revisions: revisions)
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.id, accepted.id)
        model.confirmMergeRevision(workItemID: task.id, confirmationID: accepted.id)
        let scheduled = records().filter { $0.event == "scheduled" }
        XCTAssertEqual(scheduled.count, 3)
        XCTAssertEqual(scheduled[1].clickID, scheduled[2].clickID)
        XCTAssertNotEqual(scheduled[0].clickID, scheduled[2].clickID)
        XCTAssertEqual(records().last { $0.event == "confirmation_confirmed" }?.clickID, scheduled[1].clickID)
    }

    func testLateIntentSettlesSendingClickAfterDroppedRepeatAndTimeout() throws {
        let model = makeModel()
        var task = makeTask(id: "late-intent")
        model.engine.simulateConnectedForTesting = true
        pressAndConfirm(model, task)
        let request = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
        // Supply the same task baseline the board would resolve.
        model.mergeRequestBaselines[task.id] = MergeRequestBaseline(prURL: task.prURL, intentID: nil, requestID: request)
        pressWhileRequesting(model, task)
        model.expireMergeRequest(for: task.id, startedAt: try XCTUnwrap(model.mergeRequestStartedAt[task.id]))
        task.status = "done"
        model.reconcileMergeRequest(from: task)
        let presses = records().filter { $0.event == "press" }
        XCTAssertEqual(records().last { $0.event == "settled" }?.clickID, presses[0].clickID)
        XCTAssertEqual(events(for: presses[1].clickID).last, "dropped")
        XCTAssertEqual(records().last { $0.event == "settled" }?.requestID, request)
    }

    func testInlineConfirmationDisappearanceRecordsOneDismissalAndNoRequest() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            var task = makeTask(id: "popover-dismissal")
            task.mergePopoverStatus = WorkMergePopoverStatus.parse([
                "summary": "Merge: review needed", "detail": "Review the changes before merging.", "tone": "attention",
                "next_actor": "human", "next_step": "Waiting on you.", "action": "request_merge",
            ])
            let status = try XCTUnwrap(WorkCardSnapshot.build(task: task, context: .init(column: .review))
                .statuses.first { $0.id == .merge })
            XCTAssertEqual(status.mergeAction, .requestMerge)
            var sends = 0
            let host = NSHostingView(rootView: AnyView(WorkCardMergeNextStep(status: status,
                handlers: WorkMergeActionHandlers(workItemID: task.id, requestMerge: { sends += 1 }))
                .frame(width: 320, height: 200)))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 320, height: 200),
                                  styleMask: [.borderless], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            window.contentView = host
            defer { window.close() }
            host.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date().addingTimeInterval(0.05))
            host.frame = NSRect(x: 0, y: 0, width: 320, height: 200)
            host.layoutSubtreeIfNeeded()
            if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
                host.cacheDisplay(in: host.bounds, to: bitmap)
            }
            var tree: [String] = []
            AccessibilityTestHelpers.walk(host) {
                tree.append("\(type(of: $0)): role=\(AccessibilityTestHelpers.role(of: $0) ?? "nil") label=\(AccessibilityTestHelpers.label(of: $0) ?? "nil")")
            }
            let button = try XCTUnwrap(AccessibilityTestHelpers.findFirst(in: host) {
                AccessibilityTestHelpers.role(of: $0) == NSAccessibility.Role.button.rawValue
            }, tree.joined(separator: "\n"))
            XCTAssertTrue((button as? NSButton)?.accessibilityPerformPress() ?? AccessibilityTestHelpers.performPress(button))
            RunLoop.main.run(until: Date().addingTimeInterval(0.05))
            XCTAssertEqual(records().filter { $0.event == "confirmation_shown" }.count, 1)
            host.rootView = AnyView(WorkCardMergeNextStep(status: status,
                handlers: WorkMergeActionHandlers(workItemID: task.id)).frame(width: 320, height: 200))
            host.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date().addingTimeInterval(0.05))
            XCTAssertEqual(records().filter { $0.event == "confirmation_dismissed" }.count, 1,
                           "removing the offered handler dismisses the unanswered decision")
            host.rootView = AnyView(EmptyView())
            host.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date().addingTimeInterval(0.05))
            XCTAssertEqual(records().filter { $0.event == "press" }.count, 1)
            XCTAssertEqual(records().filter { $0.event == "confirmation_dismissed" }.count, 1)
            XCTAssertEqual(sends, 0)
            XCTAssertFalse(records().contains { $0.event == "scheduled" })
            MergeRequestDiagnostics.record("request_started", body: ["work_item_id": task.id])
            XCTAssertEqual(records().last?.event, "requested")
            XCTAssertNotEqual(records().last?.clickID, records().first { $0.event == "press" }?.clickID,
                              "dismissal clears pending press ownership")
        }
    }

    // MARK: - Helpers

    /// What `MergeWhenReadyControl` does for a press that confirms.
    private func pressAndConfirm(_ model: ChatViewModel, _ task: WorkTask) {
        MergeWhenReadyConsent.record("button_clicked", workItemID: task.id, surface: "board_card")
        MergeWhenReadyConsent.record("confirmation_shown", workItemID: task.id, surface: "board_card", ["dialog": "merge_when_ready"])
        MergeWhenReadyConsent.record("confirmation_answer", workItemID: task.id, surface: "board_card",
                                     ["dialog": "merge_when_ready", "answer": "confirm"])
        model.mergeWhenReady(for: task)
    }

    /// What `MergeWhenReadyControl` does for a press while a request is in flight.
    private func pressWhileRequesting(_ model: ChatViewModel, _ task: WorkTask) {
        MergeWhenReadyConsent.record("button_clicked", workItemID: task.id, surface: "board_card")
        model.mergeWhenReady(for: task)
    }

    /// The wire diagnostic `EngineClient` records for a merge reply.
    private func reply(_ model: ChatViewModel, _ task: WorkTask, requestID: String?, type: String, action: String? = nil) {
        var body: [String: Any] = ["type": type, "work_item_id": task.id]
        if let action { body["action"] = action }
        MergeRequestDiagnostics.record("reply", requestID: requestID ?? "", direction: "engine→app", body: body)
        if type == "merge_when_ready_accepted" {
            model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: task.id, requestID: requestID, prURL: task.prURL ?? "", action: action ?? ""))
        }
    }

    private func records() -> [MergeClickRecord] { journal.snapshot() }

    private func events(for clickID: String) -> [String] {
        records().filter { $0.clickID == clickID }.map(\.event)
    }

    private func fileRecords() throws -> [MergeClickRecord] {
        let names = try FileManager.default.contentsOfDirectory(atPath: dir.path).filter { $0.hasPrefix("merge-clicks-") }.sorted()
        XCTAssertFalse(names.isEmpty)
        return try names.flatMap { name -> [MergeClickRecord] in
            let text = try String(contentsOf: dir.appendingPathComponent(name), encoding: .utf8)
            return try text.split(separator: "\n").map { try JSONDecoder().decode(MergeClickRecord.self, from: Data($0.utf8)) }
        }
    }

    /// The fixture tasks are not loaded into the board, so stand in for the
    /// view model's item lookup (which a new model binds on init).
    private func makeModel() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        ledger.itemContext = { _ in MergeClickItemContext(prURL: "https://github.com/x/y/pull/1", headSHA: "abc123") }
        return model
    }

    private func makeTask(id: String) -> WorkTask {
        var task = WorkTask(
            id: id, productID: "prod_test", projectID: nil, kind: "task", name: "Merge me", description: "",
            status: "in_review", priority: "medium", ordinal: nil, prURL: "https://github.com/x/y/pull/1",
            deletedAt: nil, createdAt: "2026-05-14T00:00:00Z", updatedAt: "2026-05-14T00:00:00Z"
        )
        task.lastReviewedSha = "abc123"
        return task
    }
}
