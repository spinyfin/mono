import Foundation
import XCTest
@testable import Boss

final class CoordinatorChatComposerTests: XCTestCase {
    // MARK: - Key commands

    func testReturnSendsAndShiftReturnInsertsNewline() {
        func resolve(_ selector: String, shift: Bool = false, option: Bool = false, control: Bool = false)
            -> CoordinatorChatComposerCommand {
            .resolve(selectorName: selector, shift: shift, option: option, control: control)
        }
        XCTAssertEqual(resolve("insertNewline:"), .send)
        XCTAssertEqual(resolve("insertNewline:", shift: true), .insertNewline)
        XCTAssertEqual(resolve("insertNewline:", option: true), .insertNewline)
        XCTAssertEqual(resolve("insertNewline:", control: true), .insertNewline)
        XCTAssertEqual(resolve("insertLineBreak:"), .insertNewline)
        XCTAssertEqual(resolve("insertNewlineIgnoringFieldEditor:"), .insertNewline)
    }

    func testEscapeStopsAndOtherCommandsPassThrough() {
        XCTAssertEqual(
            CoordinatorChatComposerCommand.resolve(
                selectorName: "cancelOperation:", shift: false, option: false, control: false
            ),
            .stop
        )
        for selector in ["moveLeft:", "deleteBackward:", "insertTab:", "selectAll:"] {
            XCTAssertEqual(
                CoordinatorChatComposerCommand.resolve(
                    selectorName: selector, shift: false, option: false, control: false
                ),
                .passthrough,
                selector
            )
        }
    }

    // MARK: - Draft persistence

    @MainActor
    func testDraftSurvivesReconnectsAndBackendSwitches() {
        let model = CoordinatorChatModel()
        model.draft = "half-written thought\nwith a second line"

        model.appSessionRegistered()
        model.coordinatorAttached(backend: .chat)
        model.connectionLost()
        XCTAssertEqual(model.draft, "half-written thought\nwith a second line")

        model.appSessionRegistered()
        model.coordinatorAttached(backend: .terminal)
        model.coordinatorAttached(backend: .chat)
        XCTAssertEqual(model.draft, "half-written thought\nwith a second line")
    }

    @MainActor
    func testWhitespaceOnlyDraftCannotBeSubmitted() {
        let model = CoordinatorChatModel()
        model.appSessionRegistered()
        model.coordinatorAttached(backend: .chat)
        model.draft = "  \n\t "
        XCTAssertFalse(model.canSubmitDraft)
        model.draft = "hello"
        XCTAssertTrue(model.canSubmitDraft)
    }

    // MARK: - Status summary

    private func makeState(
        phase: CoordinatorChatConnectionPhase,
        cancelRequested: Bool = false,
        usage: CoordinatorChatUsage? = nil
    ) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated,
            cancelRequested: cancelRequested,
            lastSeq: 1,
            phase: phase,
            supportsAsyncTasks: true,
            supportsBackgroundSubagents: true,
            agentName: nil,
            agentVersion: nil,
            mode: nil,
            model: nil,
            sessionId: nil,
            usage: usage
        )
    }

    private func summary(
        _ phase: CoordinatorChatConnectionPhase,
        connected: Bool = true,
        queued: Int = 0,
        stopPending: Bool = false,
        cancelRequested: Bool = false,
        usage: CoordinatorChatUsage? = nil
    ) -> CoordinatorChatStatusSummary {
        CoordinatorChatStatusSummary(
            connectionState: makeState(phase: phase, cancelRequested: cancelRequested, usage: usage),
            isConnected: connected,
            queuedCount: queued,
            isStopPending: stopPending
        )
    }

    func testStatusTitlesAndStopAvailability() {
        XCTAssertEqual(summary(.idle).title, "Idle")
        XCTAssertFalse(summary(.idle).canStop)

        XCTAssertEqual(summary(.working).title, "Working")
        XCTAssertTrue(summary(.working).canStop)

        XCTAssertEqual(summary(.waitingForPermission).title, "Waiting for permission")
        XCTAssertTrue(summary(.waitingForPermission).canStop)

        XCTAssertEqual(summary(.starting).title, "Starting…")
        XCTAssertFalse(summary(.starting).canStop)

        XCTAssertEqual(summary(.failed(reason: "x")).title, "Stopped")
        XCTAssertFalse(summary(.failed(reason: "x")).canStop)

        XCTAssertEqual(summary(.working, connected: false).title, "Disconnected")
        XCTAssertFalse(summary(.working, connected: false).canStop)
    }

    func testStopInFlightShowsStoppingFromEitherSide() {
        let local = summary(.working, stopPending: true)
        XCTAssertEqual(local.title, "Stopping…")
        XCTAssertFalse(local.canStop)

        let engine = summary(.waitingForPermission, cancelRequested: true)
        XCTAssertEqual(engine.title, "Stopping…")
        XCTAssertFalse(engine.canStop)
    }

    func testQueuedLabelCountsMessages() {
        XCTAssertNil(summary(.working).queuedLabel)
        XCTAssertEqual(summary(.working, queued: 1).queuedLabel, "1 queued")
        XCTAssertEqual(summary(.working, queued: 3).queuedLabel, "3 queued")
    }

    func testContextUsageLabelWhenReported() {
        XCTAssertNil(summary(.idle).contextLabel)

        let usage = CoordinatorChatUsage(
            size: 200_000, used: 42_602, costAmount: nil, costCurrency: nil, model: nil
        )
        let reported = summary(.idle, usage: usage)
        XCTAssertEqual(reported.contextLabel, "Context 21% · 43k of 200k")
        XCTAssertEqual(reported.contextFraction ?? 0, 0.21301, accuracy: 0.0001)

        // A window size of zero would divide by zero; treat it as unreported.
        let empty = CoordinatorChatUsage(size: 0, used: 0, costAmount: nil, costCurrency: nil, model: nil)
        XCTAssertNil(summary(.idle, usage: empty).contextLabel)
    }

    func testCompactTokenFormatting() {
        XCTAssertEqual(CoordinatorChatStatusSummary.compactTokens(0), "0")
        XCTAssertEqual(CoordinatorChatStatusSummary.compactTokens(999), "999")
        XCTAssertEqual(CoordinatorChatStatusSummary.compactTokens(1_000), "1k")
        XCTAssertEqual(CoordinatorChatStatusSummary.compactTokens(91_234), "91k")
        XCTAssertEqual(CoordinatorChatStatusSummary.compactTokens(200_000), "200k")
        XCTAssertEqual(CoordinatorChatStatusSummary.compactTokens(1_000_000), "1M")
        XCTAssertEqual(CoordinatorChatStatusSummary.compactTokens(1_500_000), "1.5M")
    }
}
