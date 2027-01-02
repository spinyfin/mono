import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class WindowVisibilityTests: XCTestCase {
    override func setUp() {
        super.setUp()
        HiddenWindowTimelineDiagnostics.reset()
        WindowVisibility.resetTestOverrides()
    }

    override func tearDown() {
        WindowVisibility.resetTestOverrides()
        super.tearDown()
    }

    func testWindowScopedModelHoldsUpdatesWhileTheWindowIsHidden() throws {
        let oldPolicy = NSApp.activationPolicy()
        _ = NSApp.setActivationPolicy(.regular)
        defer { _ = NSApp.setActivationPolicy(oldPolicy) }

        let model = ChatViewModel(socketPath: "/tmp/boss-scoped-hidden-\(UUID().uuidString).sock")
        model.workErrorMessage = "initial"
        let host = NSHostingView(rootView: WindowScopedContent(model: model) {
            WindowScopedProbeLabel()
        })
        host.frame = NSRect(x: 0, y: 0, width: 240, height: 80)
        let window = makeOffscreenWindow(hosting: host)
        defer { window.close() }
        window.alphaValue = 0
        WindowVisibility.testOcclusionVisible = true
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        pump()
        XCTAssertGreaterThan(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0)

        func assertDelivered(_ message: String) {
            WindowVisibility.resetTestOverrides()
            window.alphaValue = 0
            WindowVisibility.testOcclusionVisible = true
            _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
            WindowVisibility.ping(window)
            pump()
            HiddenWindowTimelineDiagnostics.reset()
            model.workErrorMessage = "visible \(UUID().uuidString)"
            pump()
            XCTAssertGreaterThan(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0, message)
        }

        // orderOut
        window.orderOut(nil)
        pump()
        HiddenWindowTimelineDiagnostics.reset()
        model.workErrorMessage = "hidden"
        pump()
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0,
                       "orderOut must not re-evaluate scoped content")
        assertDelivered("re-showing after orderOut delivers updates")

        // app hidden
        WindowVisibility.testAppHidden = true
        WindowVisibility.ping(window)
        pump()
        HiddenWindowTimelineDiagnostics.reset()
        model.workErrorMessage = "app-hidden"
        pump()
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0,
                       "an app-hidden window must not re-evaluate scoped content")
        assertDelivered("unhiding the app delivers updates")

        // covered by another window
        WindowVisibility.testOcclusionVisible = true
        window.alphaValue = 1
        WindowVisibility.ping(window)
        pump()
        HiddenWindowTimelineDiagnostics.reset()
        model.workErrorMessage = "visible before cover"
        pump()
        XCTAssertGreaterThan(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0,
                             "a window marked uncovered must deliver updates")
        WindowVisibility.testOcclusionVisible = false
        WindowVisibility.ping(window)
        pump()
        HiddenWindowTimelineDiagnostics.reset()
        model.workErrorMessage = "covered"
        pump()
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0,
                       "a fully covered window must not re-evaluate scoped content")
        assertDelivered("uncovering the window delivers updates")

        // closed
        window.close()
        pump()
        HiddenWindowTimelineDiagnostics.reset()
        model.workErrorMessage = "closed"
        pump()
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0,
                       "a closed window must not re-evaluate scoped content")
        WindowVisibility.resetTestOverrides()
        window.alphaValue = 0
        WindowVisibility.testOcclusionVisible = true
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        WindowVisibility.ping(window)
        pump()
        HiddenWindowTimelineDiagnostics.reset()
        model.workErrorMessage = "reopened"
        pump()
        XCTAssertGreaterThan(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0,
                             "reopening delivers the pending model update")
        XCTAssertEqual(model.workErrorMessage, "reopened")
    }

    func testReviewTerminalClockPausesWhileHiddenAndKeepsTheLease() throws {
        let oldPolicy = NSApp.activationPolicy()
        _ = NSApp.setActivationPolicy(.regular)
        defer { _ = NSApp.setActivationPolicy(oldPolicy) }

        let model = ChatViewModel(socketPath: "/tmp/boss-terminal-hidden-\(UUID().uuidString).sock")
        let vm = model.reviewTerminalVM
        vm.begin(workItemID: "task-a", taskName: "Example")
        vm.bind(requestID: "request-a")
        let host = NSHostingView(rootView: ReviewTerminalView()
            .environmentObject(model)
            .environmentObject(vm)
            .frame(width: 640, height: 400))
        host.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        let window = makeOffscreenWindow(hosting: host)
        defer { window.close() }
        window.alphaValue = 0
        WindowVisibility.testOcclusionVisible = true
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        pump(0.2)
        XCTAssertTrue(vm.windowIsOpen)
        guard case .loading = vm.state else {
            return XCTFail("preparation must stay loading")
        }
        XCTAssertGreaterThan(HiddenWindowTimelineDiagnostics.reviewTerminalTicks, 0)

        window.orderOut(nil)
        pump()
        let ticksAtHide = HiddenWindowTimelineDiagnostics.reviewTerminalTicks
        let contentAtHide = HiddenWindowTimelineDiagnostics.reviewTerminalContentEvaluations
        pump(2.2)
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.reviewTerminalTicks, ticksAtHide,
                       "the preparation TimelineView must pause while the window is hidden")
        XCTAssertEqual(vm.windowIsOpen, true,
                       "hiding must not run the terminal close / lease-release path")
        guard case .loading = vm.state else {
            return XCTFail("hiding must not close the terminal")
        }

        model.applyEventForTest(.reviewTerminalProgress(
            workItemID: "task-a", step: "Leasing workspace", status: "started",
            elapsedMS: 0, error: nil, requestID: "request-a"
        ))
        pump()
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.reviewTerminalContentEvaluations, contentAtHide,
                       "an independent terminal VM publish must not redraw a hidden window")

        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        WindowVisibility.ping(window)
        pump(0.2)
        XCTAssertGreaterThan(HiddenWindowTimelineDiagnostics.reviewTerminalContentEvaluations, contentAtHide)
        XCTAssertTrue(vm.steps.contains { $0.name == "Leasing workspace" })
        XCTAssertTrue(vm.windowIsOpen)
        vm.close()
    }

    func testTokenUsageStalePillClockPausesWhileHidden() throws {
        let oldPolicy = NSApp.activationPolicy()
        _ = NSApp.setActivationPolicy(.regular)
        defer { _ = NSApp.setActivationPolicy(oldPolicy) }

        let model = ChatViewModel(socketPath: "/tmp/boss-token-hidden-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { _ in }
        model.tokenUsage.receivedAt = Date()
        let host = NSHostingView(rootView: TokenUsageWindow(chatModel: model, staleClockPeriod: 0.1)
            .frame(width: 900, height: 520))
        host.frame = NSRect(x: 0, y: 0, width: 900, height: 520)
        let window = makeOffscreenWindow(hosting: host)
        defer { window.close() }
        window.alphaValue = 0
        WindowVisibility.testOcclusionVisible = true
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        pump(0.35)

        let pillBefore = try XCTUnwrap(freshnessPill(in: host), "freshness pill must materialize")
        XCTAssertEqual(AccessibilityTestHelpers.label(of: pillBefore), "live")
        let ticksAtHide = HiddenWindowTimelineDiagnostics.tokenUsageStaleTicks
        XCTAssertGreaterThan(ticksAtHide, 0, "the shortened stale-pill clock must tick while visible")

        window.orderOut(nil)
        pump()
        let ticksWhenHidden = HiddenWindowTimelineDiagnostics.tokenUsageStaleTicks
        let hiddenReceivedAt = Date().addingTimeInterval(-120)
        model.tokenUsage.receivedAt = hiddenReceivedAt
        pump(0.45)
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.tokenUsageStaleTicks, ticksWhenHidden,
                       "the stale-pill TimelineView must pause while the window is hidden")

        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        WindowVisibility.ping(window)
        pump(0.35)
        let pillAfter = try XCTUnwrap(freshnessPill(in: host), "freshness pill must remain")
        XCTAssertEqual(AccessibilityTestHelpers.label(of: pillAfter), "stale",
                       "returning must render the pill from the receivedAt set while hidden")
    }

    func testHiddenMarkdownViewerConsumesCloseBeforeAnotherDocumentOpens() {
        _ = NSApplication.shared
        WindowVisibility.testOcclusionVisible = true
        let model = ChatViewModel(socketPath: "/tmp/boss-hidden-markdown-\(UUID().uuidString).sock")
        model.openLoadedMarkdown(title: "First", markdown: "First document")
        var window: NSWindow!
        var closes = 0
        let host = NSHostingView(rootView: AsyncMarkdownViewerView(onDismiss: {
            closes += 1
            window.close()
        }).environmentObject(model).environmentObject(model.asyncMarkdownViewerVM))
        host.frame = NSRect(x: 0, y: 0, width: 640, height: 480)
        window = makeOffscreenWindow(hosting: host)
        defer {
            window.contentView = nil
            window.close()
        }
        window.alphaValue = 0
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        pump()
        XCTAssertEqual(closes, 0, "mounting must not replay the current close counter")
        WindowVisibility.testOcclusionVisible = false
        WindowVisibility.ping(window)
        pump()

        model.reviewGuideViewerCloseRequest += 1
        pump()
        XCTAssertEqual(closes, 1, "a covered viewer must consume a close request immediately")
        XCTAssertFalse(window.isVisible)

        model.openLoadedMarkdown(title: "Second", markdown: "Second document")
        WindowVisibility.testOcclusionVisible = true
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        WindowVisibility.ping(window)
        pump()
        XCTAssertTrue(window.isVisible)
        XCTAssertEqual(closes, 1, "reopening must not replay a consumed close request")
    }

    func testLiveTranscriptStopsPollingWhenCompletedWhileHidden() {
        _ = NSApplication.shared
        WindowVisibility.testOcclusionVisible = true
        let model = ChatViewModel(socketPath: "/tmp/boss-hidden-transcript-\(UUID().uuidString).sock")
        let executionID = "execution-hidden"
        let runID = "run-hidden"
        let key = ChatViewModel.transcriptCacheKey(executionId: executionID, runId: runID)
        model.transcriptsByExecutionID[key] = .loaded(
            TranscriptDoc(executionId: executionID, segments: [], isLive: true, complete: false))
        var requests = 0
        model.outboundRecorder = { payload in
            if payload["type"] as? String == "execution_transcript" { requests += 1 }
        }
        let host = NSHostingView(rootView: TranscriptViewerView(ref: TranscriptViewerRef(
            taskId: "task-hidden", preselectExecutionId: executionID, preselectRunId: runID))
            .environmentObject(model))
        host.frame = NSRect(x: 0, y: 0, width: 800, height: 480)
        let window = makeOffscreenWindow(hosting: host)
        defer { window.close() }
        window.alphaValue = 0
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        pump(0.2)
        let initialRequests = requests
        pump(5.3)
        XCTAssertGreaterThan(requests, initialRequests, "the live transcript must poll before it completes")

        window.orderOut(nil)
        WindowVisibility.ping(window)
        pump()
        let requestsAtHide = requests
        model.transcriptsByExecutionID[key] = .loaded(
            TranscriptDoc(executionId: executionID, segments: [], isLive: false, complete: true))
        pump(5.3)
        XCTAssertEqual(requests, requestsAtHide, "completion while hidden must stop refresh requests")
    }

    private func freshnessPill(in host: NSView) -> NSObject? {
        AccessibilityTestHelpers.withAccessibilityTree {
            host.layoutSubtreeIfNeeded()
            return AccessibilityTestHelpers.findIdentifier("token-usage-freshness-pill", in: host)
        }
    }

    private func makeOffscreenWindow(hosting host: NSView) -> NSWindow {
        let window = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: host.frame.width, height: host.frame.height),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        return window
    }

    private func pump(_ seconds: TimeInterval = 0.05) {
        RunLoop.current.run(until: Date().addingTimeInterval(seconds))
    }
}

private struct WindowScopedProbeLabel: View {
    @EnvironmentObject private var windowModel: WindowScopedModel

    var body: some View {
        let _ = HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations += 1
        Text(windowModel.model.workErrorMessage ?? "ok")
            .frame(width: 240, height: 80)
    }
}
