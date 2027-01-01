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
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        pump()
        XCTAssertGreaterThan(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0)

        window.orderOut(nil)
        pump()
        HiddenWindowTimelineDiagnostics.reset()
        model.workErrorMessage = "hidden"
        pump()
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0,
                       "a hidden window must not re-evaluate scoped content")

        WindowVisibility.testAppHidden = true
        WindowVisibility.ping(window)
        model.workErrorMessage = "app-hidden"
        pump()
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0)

        WindowVisibility.testOcclusionVisible = false
        WindowVisibility.testAppHidden = false
        WindowVisibility.ping(window)
        model.workErrorMessage = "covered"
        pump()
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0)

        HiddenWindowTimelineDiagnostics.reset()
        WindowVisibility.resetTestOverrides()
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        WindowVisibility.ping(window)
        pump()
        XCTAssertGreaterThan(HiddenWindowTimelineDiagnostics.windowScopedModelEvaluations, 0,
                             "returning to view delivers the pending model update")
        XCTAssertEqual(model.workErrorMessage, "covered")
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
        model.tokenUsage.receivedAt = Date().addingTimeInterval(-30)
        let host = NSHostingView(rootView: TokenUsageWindow(chatModel: model)
            .frame(width: 900, height: 520))
        host.frame = NSRect(x: 0, y: 0, width: 900, height: 520)
        let window = makeOffscreenWindow(hosting: host)
        defer { window.close() }
        window.alphaValue = 0
        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        pump(0.2)

        window.orderOut(nil)
        pump()
        let ticksAtHide = HiddenWindowTimelineDiagnostics.tokenUsageStaleTicks
        model.workErrorMessage = "unrelated while hidden"
        model.tokenUsage.receivedAt = Date().addingTimeInterval(-90)
        pump(1.2)
        XCTAssertEqual(HiddenWindowTimelineDiagnostics.tokenUsageStaleTicks, ticksAtHide,
                       "the stale-pill TimelineView must pause while the window is hidden")

        _ = window.perform(NSSelectorFromString("makeKeyAndOrderFront:"), with: nil)
        WindowVisibility.ping(window)
        pump(0.2)
        XCTAssertGreaterThanOrEqual(HiddenWindowTimelineDiagnostics.tokenUsageStaleTicks, ticksAtHide)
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
