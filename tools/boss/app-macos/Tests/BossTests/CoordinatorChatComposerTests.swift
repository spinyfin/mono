import AppKit
import SwiftUI
import XCTest
@testable import Boss

final class CoordinatorChatComposerTests: XCTestCase {
    @MainActor
    func testMeasurementIncludesEmptyCaretLineAndUsesEveryProposedWidth() {
        let measurement = CoordinatorChatComposerMeasurement()
        let font = NSFont.systemFont(ofSize: 13)
        let lineHeight = NSLayoutManager().defaultLineHeight(for: font)
        for count in 2...6 {
            let size = measurement.size(for: String(repeating: "line\n", count: count - 1), width: 300)
            XCTAssertEqual(size.height, ceil(CGFloat(count) * lineHeight + 14), accuracy: 0.5)
        }
        let draft = String(repeating: "Words that wrap. ", count: 8)
        let wide = measurement.size(for: draft, width: 500)
        let narrow = measurement.size(for: draft, width: 250)
        XCTAssertGreaterThan(narrow.height, wide.height)
        XCTAssertEqual(measurement.size(for: draft, width: 500), wide)
        XCTAssertEqual(measurement.size(for: "", width: 500).height, 34)
    }

    @MainActor
    func testComposerFitsTrailingNewlinesAndShrinksAfterDeletion() throws {
        let (model, host, textView) = try hostedComposer()
        for draft in ["first\nsecond", "first\nsecond\n", "first\nsecond\n\n", "short", ""] {
            model.draft = draft
            host.layoutSubtreeIfNeeded()
            XCTAssertEqual(textView.string, draft)
            try assertComposerFits(textView)
        }
    }

    @MainActor
    func testComposerTracksRapidTypingNewlinesAndMiddleEdits() throws {
        let (_, host, textView) = try hostedComposer()
        for character in String(repeating: "wrapping text ", count: 12) {
            textView.insertText(String(character), replacementRange: textView.selectedRange())
            host.layoutSubtreeIfNeeded()
            try assertComposerFits(textView)
        }
        textView.setSelectedRange(NSRange(location: 10, length: 0))
        textView.insertNewlineIgnoringFieldEditor(nil)
        textView.insertText("Inserted into the middle\nwith another line", replacementRange: textView.selectedRange())
        host.layoutSubtreeIfNeeded()
        try assertComposerFits(textView)
        textView.setSelectedRange(NSRange(location: (textView.string as NSString).length, length: 0))
        textView.insertNewlineIgnoringFieldEditor(nil)
        host.layoutSubtreeIfNeeded()
        try assertComposerFits(textView)
        // Coalesced edits must also fit on the next layout, without a timer.
        for character in "a burst of text before SwiftUI lays out again" {
            textView.insertText(String(character), replacementRange: textView.selectedRange())
        }
        host.layoutSubtreeIfNeeded()
        try assertComposerFits(textView)
    }

    @MainActor
    func testComposerReflowsAtNewWidthAndCapsLongDraft() throws {
        let (model, host, textView) = try hostedComposer()
        model.draft = String(repeating: "A draft that wraps at the pane width. ", count: 4)
        host.layoutSubtreeIfNeeded()
        try assertComposerFits(textView)
        for width: CGFloat in [280, 600, 380] {
            host.frame.size.width = width
            host.layoutSubtreeIfNeeded()
            try assertComposerFits(textView)
        }
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        pasteboard.setString(String(repeating: "pasted line\n", count: 30), forType: .string)
        textView.setSelectedRange(NSRange(location: 0, length: 0))
        XCTAssertTrue(textView.readSelection(from: pasteboard, type: .string))
        host.layoutSubtreeIfNeeded()
        try assertComposerFits(textView)
        let scroll = try XCTUnwrap(textView.enclosingScrollView)
        XCTAssertEqual(scroll.frame.height, CoordinatorChatComposerTextView.maximumHeight, accuracy: 0.5)
        XCTAssertGreaterThan(textView.frame.height, scroll.contentSize.height)
    }

    @MainActor
    func testDisablesAutomaticTextCheckingUntilExplicitlyEnabled() throws {
        let (model, host, rawTextView) = try hostedComposer()
        let window = NSWindow(
            contentRect: host.frame,
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.close() }
        host.layoutSubtreeIfNeeded()

        let textView = try XCTUnwrap(rawTextView as? CoordinatorChatComposerNSTextView)
        XCTAssertTrue(window.makeFirstResponder(textView))
        XCTAssertFalse(textView.isAutomaticQuoteSubstitutionEnabled)
        XCTAssertFalse(textView.isAutomaticDashSubstitutionEnabled)
        XCTAssertFalse(textView.isAutomaticTextReplacementEnabled)
        XCTAssertFalse(textView.isAutomaticSpellingCorrectionEnabled)
        XCTAssertFalse(textView.isAutomaticLinkDetectionEnabled)
        XCTAssertFalse(textView.isAutomaticDataDetectionEnabled)
        XCTAssertFalse(textView.isAutomaticTextCompletionEnabled)
        XCTAssertFalse(textView.isContinuousSpellCheckingEnabled)
        XCTAssertFalse(textView.isGrammarCheckingEnabled)
        XCTAssertEqual(textView.enabledTextCheckingTypes, 0)
        XCTAssertEqual(textView.inlinePredictionType, .default)
        XCTAssertEqual(textView.mathExpressionCompletionType, .default)
        XCTAssertEqual(textView.writingToolsBehavior, .default)
        XCTAssertFalse(textView.isTextCheckingActive)
        XCTAssertNil(textView.currentTextCheckingController())

        textView.insertText("slash /command -- 'raw'", replacementRange: textView.selectedRange())
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(model.draft, "slash /command -- 'raw'")
        XCTAssertNil(textView.currentTextCheckingController())
        XCTAssertEqual(textView.inlinePredictionType, .default)
        XCTAssertEqual(textView.mathExpressionCompletionType, .default)
        XCTAssertEqual(textView.writingToolsBehavior, .default)

        textView.selectAll(nil)
        textView.deleteBackward(nil)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(model.draft, "")
        XCTAssertNil(textView.currentTextCheckingController())

        if #available(macOS 15.2, *) {
            let deadline = Date(timeIntervalSinceNow: 0.5)
            while textView.writingToolsCoordinator == nil, Date() < deadline {
                RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.01))
            }
            XCTAssertNotNil(
                textView.writingToolsCoordinator,
                "Writing Tools must remain available while textCheckingController is nil"
            )
        }

        textView.toggleContinuousSpellChecking(nil)
        XCTAssertTrue(textView.isContinuousSpellCheckingEnabled)
        XCTAssertTrue(textView.isTextCheckingActive)
        XCTAssertNotNil(textView.currentTextCheckingController())

        textView.toggleContinuousSpellChecking(nil)
        XCTAssertFalse(textView.isContinuousSpellCheckingEnabled)
        XCTAssertFalse(textView.isTextCheckingActive)
        XCTAssertNil(textView.currentTextCheckingController())
    }

    @MainActor
    private func hostedComposer() throws -> (CoordinatorChatModel, NSHostingView<some View>, NSTextView) {
        let model = CoordinatorChatModel()
        let host = NSHostingView(rootView: CoordinatorChatComposer(model: model).frame(maxHeight: .infinity, alignment: .bottom))
        host.frame = NSRect(x: 0, y: 0, width: 380, height: 400)
        host.layoutSubtreeIfNeeded()
        func findTextView(_ view: NSView) -> NSTextView? {
            if let text = view as? CoordinatorChatComposerNSTextView { return text }
            return view.subviews.lazy.compactMap { findTextView($0) }.first
        }
        return (model, host, try XCTUnwrap(findTextView(host)))
    }

    @MainActor
    private func assertComposerFits(_ textView: NSTextView, file: StaticString = #filePath, line: UInt = #line) throws {
        let scroll = try XCTUnwrap(textView.enclosingScrollView)
        let container = try XCTUnwrap(textView.textContainer)
        let manager = try XCTUnwrap(textView.layoutManager)
        manager.ensureLayout(for: container)
        let bottom = max(manager.usedRect(for: container).maxY, manager.extraLineFragmentRect.maxY)
        let expected = min(150, max(34, ceil(bottom + textView.textContainerInset.height * 2)))
        XCTAssertEqual(scroll.frame.height, expected, accuracy: 0.5, "draft: \(textView.string.debugDescription)", file: file, line: line)
        XCTAssertEqual(container.containerSize.width, scroll.contentSize.width - 12, accuracy: 0.5, file: file, line: line)
    }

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
        usage: CoordinatorChatUsage? = nil,
        agentName: String? = nil
    ) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated,
            cancelRequested: cancelRequested,
            lastSeq: 1,
            phase: phase,
            supportsAsyncTasks: true,
            supportsBackgroundSubagents: true,
            agentName: agentName,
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
        usage: CoordinatorChatUsage? = nil,
        agentName: String? = nil
    ) -> CoordinatorChatStatusSummary {
        CoordinatorChatStatusSummary(
            connectionState: makeState(phase: phase, cancelRequested: cancelRequested, usage: usage, agentName: agentName),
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
        XCTAssertEqual(summary(.idle, usage: empty).contextLabel,
                       "Context 0 used · effective limit not reported")
        XCTAssertNil(summary(.idle, usage: empty).contextFraction)
    }

    func testSmallerRuntimeWindowDrivesPercentage() {
        let usage = CoordinatorChatUsage(
            size: 400_000, used: 367_000, costAmount: nil, costCurrency: nil, model: nil
        )
        let reported = summary(.working, usage: usage, agentName: "runtime")
        XCTAssertEqual(reported.contextLabel, "Context 92% · 367k of 400k")
        XCTAssertEqual(reported.contextFraction ?? 0, 0.9175, accuracy: 0.0001)
    }

    func testClaudeAdapterModelCapacityIsNotAnEffectiveSessionWindow() {
        for agent in ["@agentclientprotocol/claude-agent-acp", "claude-agent-acp"] {
            for size: UInt64 in [1_000_000, 200_000] {
                let usage = CoordinatorChatUsage(
                    size: size, used: 183_000, costAmount: nil, costCurrency: nil, model: nil
                )
                let reported = summary(.working, usage: usage, agentName: agent)
                XCTAssertEqual(reported.contextLabel,
                               "Context 183k used · effective limit not reported")
                XCTAssertNil(reported.contextFraction)
                XCTAssertEqual(reported.usage, usage)
            }
        }
    }

    func testClaudeAdapterVerifiedAutoCompactAndRawWindowLimits() {
        for agent in ["@agentclientprotocol/claude-agent-acp", "claude-agent-acp"] {
            // Verified auto-compaction threshold renders "used of limit".
            let autoCompact = CoordinatorChatUsage(
                size: 367_000,
                used: 161_000,
                limitKind: .autoCompact,
                costAmount: 0.14,
                costCurrency: "USD",
                model: "claude-opus-4-6"
            )
            let compactSummary = summary(.working, usage: autoCompact, agentName: agent)
            XCTAssertEqual(compactSummary.contextLabel, "Context 44% · 161k of 367k")
            XCTAssertFalse(compactSummary.isRawContextWindow)
            XCTAssertEqual(compactSummary.contextFraction ?? 0, 161_000.0 / 367_000.0, accuracy: 0.0001)

            // Raw context window fallback labels the denominator explicitly as "window".
            let rawWindow = CoordinatorChatUsage(
                size: 1_000_000,
                used: 161_000,
                limitKind: .contextWindow,
                costAmount: nil,
                costCurrency: nil,
                model: "claude-opus-4-6"
            )
            let windowSummary = summary(.working, usage: rawWindow, agentName: agent)
            XCTAssertEqual(windowSummary.contextLabel, "Context 16% · 161k of 1M window")
            XCTAssertTrue(windowSummary.isRawContextWindow)
            XCTAssertEqual(windowSummary.contextFraction ?? 0, 0.161, accuracy: 0.0001)

            // Unreported limit (size == 0) or unrecognized future limitKind stays unreported.
            let unreported = CoordinatorChatUsage(
                size: 0,
                used: 161_000,
                limitKind: nil,
                costAmount: nil,
                costCurrency: nil,
                model: "claude-opus-4-6"
            )
            let unreportedSummary = summary(.working, usage: unreported, agentName: agent)
            XCTAssertEqual(unreportedSummary.contextLabel, "Context 161k used · effective limit not reported")
            XCTAssertNil(unreportedSummary.contextFraction)

            let unknownKind = CoordinatorChatUsage(
                size: 500_000,
                used: 161_000,
                limitKind: .unknown,
                costAmount: nil,
                costCurrency: nil,
                model: "claude-opus-4-6"
            )
            let unknownSummary = summary(.working, usage: unknownKind, agentName: agent)
            XCTAssertEqual(unknownSummary.contextLabel, "Context 161k used · effective limit not reported")
            XCTAssertNil(unknownSummary.contextFraction)
        }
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
