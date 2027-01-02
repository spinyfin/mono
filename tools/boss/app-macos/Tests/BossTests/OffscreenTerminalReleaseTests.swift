import AppKit
import PaneLayout
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class OffscreenTerminalReleaseTests: XCTestCase {
    private func makeSession(id: String = "run-offscreen", role: PaneRole = .worker(slot: 1)) -> TerminalPaneSession {
        TerminalPaneSession(
            id: id,
            role: role,
            launchSpec: TerminalLaunchSpec(
                fontSize: 12,
                workingDirectory: NSTemporaryDirectory(),
                initialInput: ""
            )
        )
    }

    private func makeHost(session: TerminalPaneSession, isSurfaceVisible: Bool = false) -> GhosttyTerminalHostView {
        let host = GhosttyTerminalHostView(
            runtime: GhosttyRuntime.shared,
            session: session,
            launchSpec: session.launchSpec,
            paneMonitorEnabled: false,
            isSurfaceVisible: isSurfaceVisible,
            surfaceCreationEnabled: false
        )
        session.hostView = host
        return host
    }

    private func settleMainQueue() async {
        for _ in 0..<5 {
            await Task.yield()
            await withCheckedContinuation { continuation in
                DispatchQueue.main.async { continuation.resume() }
            }
        }
    }

    func testReleaseAfterDelayFreesHostWithoutPermanentReleaseOrExit() async {
        let gate = ManualReleaseGate()
        let session = makeSession()
        session.offscreenReleaseSleep = { try await gate.wait($0) }
        var childExitedCalled = false
        session.onChildExited = { childExitedCalled = true }

        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        let host = makeHost(session: session, isSurfaceVisible: true)
        session.attach(hostView: host)
        XCTAssertTrue(session.surfaceRequested)
        XCTAssertTrue(session.terminalReady)

        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        await gate.waitUntilParked(count: 1)
        XCTAssertTrue(session.surfaceRequested, "surface must stay mounted until the delay elapses")
        XCTAssertFalse(host.isTornDown)

        gate.releaseAll()
        await settleMainQueue()

        XCTAssertFalse(session.surfaceRequested)
        XCTAssertFalse(session.terminalReady)
        XCTAssertTrue(host.isTornDown)
        XCTAssertNil(session.hostView)
        XCTAssertFalse(session.isReleased, "off-screen release must be reversible")
        XCTAssertFalse(session.childExited)
        XCTAssertFalse(childExitedCalled)

        // Recreation on show attaches cleanly without creating a permanent release.
        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        XCTAssertTrue(session.surfaceRequested)
        let replacement = makeHost(session: session, isSurfaceVisible: true)
        session.attach(hostView: replacement)
        XCTAssertTrue(session.terminalReady)
        XCTAssertFalse(replacement.isTornDown)
        replacement.tearDown()
    }

    func testReturningWithinDelayCancelsRelease() async {
        let gate = ManualReleaseGate()
        let session = makeSession(id: "run-cancel")
        session.offscreenReleaseSleep = { try await gate.wait($0) }

        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        let host = makeHost(session: session)
        defer { host.tearDown() }

        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        await gate.waitUntilParked(count: 1)

        // Return before the delay finishes.
        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        gate.releaseAll()
        await settleMainQueue()

        XCTAssertTrue(session.surfaceRequested)
        XCTAssertFalse(host.isTornDown)
        XCTAssertTrue(session.hostView === host)
    }

    func testVisiblePaneIsNeverReleased() async {
        let session = makeSession(id: "run-visible")
        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        let host = makeHost(session: session, isSurfaceVisible: true)
        defer { host.tearDown() }

        XCTAssertTrue(session.isSurfaceInUse)
        XCTAssertFalse(session.releaseOffscreenSurface())
        XCTAssertTrue(session.surfaceRequested)
        XCTAssertFalse(host.isTornDown)
    }

    func testFocusedPaneIsNotReleasedUntilFocusLeaves() async {
        let session = makeSession(id: "run-focused")
        session.offscreenReleaseSleep = { _ in }
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 400, height: 300),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        let content = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        window.contentView = content
        let other = FocusAcceptingView(frame: NSRect(x: 0, y: 0, width: 100, height: 100))
        let host = makeHost(session: session)
        content.addSubview(other)
        content.addSubview(host)
        XCTAssertTrue(window.makeFirstResponder(host))

        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        await settleMainQueue()

        XCTAssertTrue(session.isSurfaceInUse)
        XCTAssertFalse(session.releaseOffscreenSurface())
        XCTAssertTrue(session.surfaceRequested)
        XCTAssertFalse(host.isTornDown)

        // Moving focus away schedules release for the still-off-screen pane.
        XCTAssertTrue(window.makeFirstResponder(other))
        await settleMainQueue()

        XCTAssertFalse(session.surfaceRequested)
        XCTAssertTrue(host.isTornDown)
    }

    func testClaimedNavigatorPaneIsNotReleasedUntilReturnedHome() async {
        let session = makeSession(id: "run-claimed")
        session.offscreenReleaseSleep = { _ in }
        let home = GhosttyTerminalAnchorView(frame: NSRect(x: 0, y: 0, width: 300, height: 200))
        let claimContainer = GhosttyTerminalClaimView(frame: NSRect(x: 0, y: 0, width: 300, height: 200))
        let host = makeHost(session: session)
        session.homeAnchor = home
        home.install(host)

        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        session.claimHost(into: claimContainer)
        XCTAssertTrue(host.isClaimedInAuxiliaryContainer)

        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        await settleMainQueue()

        XCTAssertTrue(session.isSurfaceInUse)
        XCTAssertFalse(session.releaseOffscreenSurface())
        XCTAssertTrue(session.surfaceRequested)
        XCTAssertFalse(host.isTornDown)

        // Returning home re-arms the release countdown for the off-screen pane.
        session.returnHostHome()
        await settleMainQueue()

        XCTAssertFalse(session.surfaceRequested)
        XCTAssertTrue(host.isTornDown)
    }

    func testClaimHostAfterOffscreenReleaseIsSafeNoOp() {
        let session = makeSession(id: "run-claim-after-release")
        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        let host = makeHost(session: session)
        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        XCTAssertTrue(session.releaseOffscreenSurface())
        XCTAssertTrue(host.isTornDown)
        XCTAssertNil(session.hostView)

        let container = GhosttyTerminalClaimView()
        session.claimHost(into: container)
        XCTAssertTrue(container.subviews.isEmpty)
        XCTAssertNil(session.hostView)
    }

    func testCoordinatorPaneIsNeverReleased() async {
        let session = makeSession(id: "boss-coordinator", role: .boss)
        session.offscreenReleaseSleep = { _ in }
        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        let host = makeHost(session: session)
        defer { host.tearDown() }

        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        await settleMainQueue()

        XCTAssertTrue(session.isSurfaceInUse)
        XCTAssertFalse(session.releaseOffscreenSurface())
        XCTAssertTrue(session.surfaceRequested)
        XCTAssertFalse(host.isTornDown)
    }

    func testDetachAfterOffscreenReleaseSucceedsAndBlocksRecreation() {
        let workspace = WorkersWorkspaceModel()
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "run-detach", slotId: 1, sessionName: "boss-1-run-detach",
            tmuxSocketPath: "/state/boss/tmux.sock", summary: nil, taskTitle: nil
        ))
        let session = workspace.viewersByRunId["run-detach"]!.session!
        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        let host = makeHost(session: session)
        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        XCTAssertTrue(session.releaseOffscreenSurface())
        XCTAssertTrue(host.isTornDown)
        XCTAssertFalse(session.surfaceRequested)
        XCTAssertFalse(session.isReleased)

        guard case .success = workspace.detachWorkerPane(runId: "run-detach") else {
            return XCTFail("detaching a worker whose surface was already released off screen must succeed")
        }
        XCTAssertTrue(session.isReleased)
        XCTAssertNil(workspace.viewersByRunId["run-detach"])

        session.requestSurface()
        XCTAssertFalse(session.surfaceRequested, "detached session must never re-request a surface")
    }

    func testKillSwitchOffPreventsReleaseAndCancelsPendingTimer() async {
        let gate = ManualReleaseGate()
        let session = makeSession(id: "run-flag")
        session.offscreenReleaseSleep = { try await gate.wait($0) }

        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        let host = makeHost(session: session)
        defer { host.tearDown() }

        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        await gate.waitUntilParked(count: 1)

        // Flipping the kill switch off cancels the pending release.
        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: false)
        gate.releaseAll()
        await settleMainQueue()
        XCTAssertTrue(session.surfaceRequested)
        XCTAssertFalse(host.isTornDown)
        XCTAssertFalse(session.releaseOffscreenSurface())

        // Flipping it back on schedules release for the still-off-screen pane.
        let gate2 = ManualReleaseGate()
        session.offscreenReleaseSleep = { try await gate2.wait($0) }
        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        await gate2.waitUntilParked(count: 1)
        gate2.releaseAll()
        await settleMainQueue()
        XCTAssertFalse(session.surfaceRequested)
        XCTAssertTrue(host.isTornDown)
    }

    func testChatViewModelReadsOffscreenReleaseKillSwitchDefaultOn() {
        let model = ChatViewModel(paths: BossEnginePaths(
            socketPath: "/tmp/test-offscreen-flag.sock",
            pidPath: "/tmp/test-offscreen-flag.pid",
            controlTokenPath: "/tmp/test-offscreen-flag.token"
        ))
        XCTAssertTrue(model.releaseOffscreenSurfacesEnabled)

        let off = FeatureFlag(
            name: TerminalPaneSession.offscreenReleaseFlag,
            description: "",
            category: "app",
            defaultEnabled: true,
            enabled: false,
            capabilityPresent: nil
        )
        model.applyEventForTest(.featureFlagsList(flags: [off], experiments: []))
        XCTAssertFalse(model.releaseOffscreenSurfacesEnabled)

        let on = FeatureFlag(
            name: TerminalPaneSession.offscreenReleaseFlag,
            description: "",
            category: "app",
            defaultEnabled: true,
            enabled: true,
            capabilityPresent: nil
        )
        model.applyEventForTest(.featureFlagsList(flags: [on], experiments: []))
        XCTAssertTrue(model.releaseOffscreenSurfacesEnabled)
    }

    func testSwiftUIDeferredSurfaceReleasesAndRecreatesAcrossPageChanges() async throws {
        let workspace = WorkersWorkspaceModel()
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "run-a", slotId: 1, sessionName: "boss-1-run-a",
            tmuxSocketPath: "/state/boss/tmux.sock", summary: nil, taskTitle: nil
        ))
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "run-b", slotId: 2, sessionName: "boss-2-run-b",
            tmuxSocketPath: "/state/boss/tmux.sock", summary: nil, taskTitle: nil
        ))
        let sessionA = try XCTUnwrap(workspace.viewersByRunId["run-a"]?.session)
        let gateA = ManualReleaseGate()
        sessionA.offscreenReleaseSleep = { try await gateA.wait($0) }

        let grid = AgentsGridModel(
            policy: PaneCapacityPolicy(minColumns: 1, minRows: 1, headerHeight: 0, maxPanesPerPage: 1, gap: 0, deadBand: 0),
            geometry: PaneGeometry(area: PaneSize(width: 400, height: 200), cell: PaneSize(width: 100, height: 100))
        )
        grid.apply(
            states: [makeState(runId: "run-a", slotId: 1), makeState(runId: "run-b", slotId: 2)],
            viewers: workspace.viewersByRunId,
            interactivePoolSize: 16, automationPoolSize: 8, reviewPoolSize: 16
        )
        let recorder = ProbeRecorder()
        let area = CGSize(width: 400, height: 200)

        func rootView() -> some View {
            AgentSurfaceCollection(
                runIds: grid.renderRunIds(attached: workspace.viewersByRunId.keys),
                layout: grid.layout,
                area: area
            ) { runId, isOnSelectedPage in
                WorkerSlotView(
                    runtime: workspace.runtime,
                    snapshot: WorkerSlotSnapshot(
                        slotId: runId == "run-a" ? 1 : 2,
                        runId: runId, summary: nil, taskTitle: nil,
                        session: workspace.viewersByRunId[runId]?.session,
                        live: nil,
                        isPlaceholder: false, cachedPersona: nil, viewerAttachFailure: nil
                    ),
                    isCellVisible: isOnSelectedPage,
                    terminalContent: { _, session, _, _ in
                        AnyView(CountingProbe(sessionId: session.id, recorder: recorder))
                    }
                )
                .equatable()
            }
        }

        let host = NSHostingView(rootView: rootView())
        host.frame = CGRect(origin: .zero, size: area)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.created, 1)
        XCTAssertEqual(recorder.dismantled, 0)

        // Move to page 1 (run-b) and let run-a's off-screen timer fire.
        grid.selectPage(1)
        host.rootView = rootView()
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.created, 2)
        XCTAssertEqual(recorder.dismantled, 0)
        await gateA.waitUntilParked(count: 1)

        gateA.releaseAll()
        await settleMainQueue()
        host.layoutSubtreeIfNeeded()
        XCTAssertFalse(sessionA.surfaceRequested)
        XCTAssertEqual(recorder.dismantled, 1)

        // Return to page 0 (run-a): recreates run-a's surface.
        grid.selectPage(0)
        host.rootView = rootView()
        host.layoutSubtreeIfNeeded()
        XCTAssertTrue(sessionA.surfaceRequested)
        XCTAssertEqual(recorder.created, 3)
        XCTAssertEqual(recorder.dismantled, 1)
    }

    func testReplacementHostIsCreatedWhenShownAgainBeforeLayout() async {
        let session = makeSession(id: "run-same-turn-return")
        let host = NSHostingView(rootView: hostedSlot(session: session, cellVisible: true))
        host.frame = CGRect(x: 0, y: 0, width: 400, height: 240)
        host.layoutSubtreeIfNeeded()
        let first = session.hostView
        XCTAssertNotNil(first)
        XCTAssertFalse(first!.isTornDown)

        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        XCTAssertTrue(session.releaseOffscreenSurface())
        XCTAssertTrue(first!.isTornDown)
        XCTAssertNil(session.hostView)

        // Return before SwiftUI lays out the released state. Recreation must
        // not depend on observing `surfaceRequested` go false then true.
        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        XCTAssertTrue(session.surfaceRequested)

        await settleMainQueue()
        let replacement = session.hostView
        XCTAssertNotNil(replacement, "replacement host must be created without a layout pass")
        XCTAssertFalse(replacement === first)
        XCTAssertFalse(replacement!.isTornDown)
        replacement?.tearDown()
    }

    func testReplacementSurfaceWaitsForPreviousTeardownToFinish() async {
        let session = makeSession(id: "run-teardown-hold")
        let hold = TeardownCompletionHold()
        session.deliverSurfaceTeardownCompletion = { hold.park($0) }

        let view = NSHostingView(rootView: hostedSlot(session: session, cellVisible: true))
        view.frame = CGRect(x: 0, y: 0, width: 400, height: 240)
        view.layoutSubtreeIfNeeded()
        let first = session.hostView
        XCTAssertNotNil(first)

        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        XCTAssertTrue(session.releaseOffscreenSurface())
        await settleMainQueue()
        XCTAssertTrue(session.isSurfaceTeardownPending)
        XCTAssertNotNil(hold.pending)

        // Re-show, including the isDrawn branch that mounts content even
        // when surfaceRequested is still catching up. Layout so SwiftUI
        // would otherwise start a second surface immediately.
        view.rootView = hostedSlot(session: session, cellVisible: true)
        view.layoutSubtreeIfNeeded()
        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        view.layoutSubtreeIfNeeded()
        XCTAssertTrue(session.surfaceRequested)
        XCTAssertTrue(session.isSurfaceDrawn)
        XCTAssertTrue(session.isSurfaceTeardownPending)
        XCTAssertNil(session.hostView, "replacement must not start while teardown is in flight")

        hold.release()
        XCTAssertFalse(session.isSurfaceTeardownPending)
        let replacement = session.hostView
        XCTAssertNotNil(replacement)
        XCTAssertFalse(replacement === first)
        XCTAssertFalse(replacement!.isTornDown)
        replacement?.tearDown()
    }

    func testReShowingPaneWithUnattachedHostReusesAnchoredHost() async {
        let session = makeSession(id: "run-failed-surface")
        let view = NSHostingView(rootView: hostedSlot(session: session, cellVisible: true))
        view.frame = CGRect(x: 0, y: 0, width: 400, height: 240)
        view.layoutSubtreeIfNeeded()
        let anchor = session.homeAnchor as? GhosttyTerminalAnchorView
        XCTAssertNotNil(anchor)
        let original = anchor?.host
        XCTAssertNotNil(original)
        XCTAssertTrue(session.hostView === original)

        // Stand in for a failed libghostty surface creation: the host is
        // installed and alive on the anchor, but was never attached to the
        // session.
        session.hostView = nil

        session.requestSurface()
        session.setSurfaceVisibilityState(isDrawn: false, releaseOffscreenEnabled: true)
        session.setSurfaceVisibilityState(isDrawn: true, releaseOffscreenEnabled: true)
        view.rootView = hostedSlot(session: session, cellVisible: false)
        view.layoutSubtreeIfNeeded()
        view.rootView = hostedSlot(session: session, cellVisible: true)
        view.layoutSubtreeIfNeeded()
        await settleMainQueue()

        XCTAssertTrue(anchor?.host === original)
        XCTAssertEqual(anchor?.subviews.count, 1)
        XCTAssertTrue(anchor?.subviews.first === original)
        original?.tearDown()
    }

    private func hostedSlot(session: TerminalPaneSession, cellVisible: Bool) -> some View {
        WorkerSlotView(
            runtime: GhosttyRuntime.shared,
            snapshot: WorkerSlotSnapshot(
                slotId: 1,
                runId: session.id,
                summary: nil,
                taskTitle: nil,
                session: session,
                live: nil,
                isPlaceholder: false,
                cachedPersona: nil,
                viewerAttachFailure: nil
            ),
            isCellVisible: cellVisible,
            terminalContent: { runtime, session, _, surfaceVisible in
                AnyView(HostedGhosttyTerminal(
                    runtime: runtime,
                    session: session,
                    isSurfaceVisible: surfaceVisible
                ))
            }
        )
    }

    private func makeState(runId: String, slotId: Int) -> WorkerLiveState {
        WorkerLiveState(
            name: nil, slotId: slotId, runId: runId, model: "opus", shellPid: 1,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
            activity: .working, liveStatus: nil, liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true, agentType: "coding",
            hostId: WorkerLiveState.localHostId, startedAt: "2026-10-09T00:00:00Z",
            pool: "main"
        )
    }
}

@MainActor
private final class ManualReleaseGate {
    private var waiters: [CheckedContinuation<Void, Error>] = []
    private var parkedWatchers: [(count: Int, cont: CheckedContinuation<Void, Never>)] = []

    func wait(_: Duration) async throws {
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { cont in
                waiters.append(cont)
                let ready = parkedWatchers.filter { waiters.count >= $0.count }
                parkedWatchers.removeAll { waiters.count >= $0.count }
                ready.forEach { $0.cont.resume() }
            }
        } onCancel: {
            Task { @MainActor in
                let pending = self.waiters
                self.waiters.removeAll()
                pending.forEach { $0.resume(throwing: CancellationError()) }
            }
        }
    }

    func waitUntilParked(count: Int) async {
        if waiters.count >= count { return }
        await withCheckedContinuation { cont in
            parkedWatchers.append((count, cont))
        }
    }

    func releaseAll() {
        let pending = waiters
        waiters.removeAll()
        pending.forEach { $0.resume() }
    }
}

private final class FocusAcceptingView: NSView {
    override var acceptsFirstResponder: Bool { true }
}

@MainActor
private final class ProbeRecorder {
    var created = 0
    var dismantled = 0
}

private struct CountingProbe: NSViewRepresentable {
    let sessionId: String
    let recorder: ProbeRecorder
    func makeCoordinator() -> ProbeRecorder { recorder }
    func makeNSView(context: Context) -> NSView {
        recorder.created += 1
        return NSView()
    }
    func updateNSView(_ view: NSView, context: Context) {}
    static func dismantleNSView(_ view: NSView, coordinator: ProbeRecorder) {
        coordinator.dismantled += 1
    }
}

private struct HostedGhosttyTerminal: View {
    let runtime: GhosttyRuntime
    @ObservedObject var session: TerminalPaneSession
    var isSurfaceVisible: Bool

    var body: some View {
        GhosttyTerminalView(
            runtime: runtime,
            session: session,
            launchSpec: session.launchSpec,
            paneMonitorEnabled: false,
            isSurfaceVisible: isSurfaceVisible,
            surfaceCreationEnabled: false
        )
    }
}

@MainActor
private final class TeardownCompletionHold {
    private(set) var pending: (@MainActor () -> Void)?

    func park(_ completion: @escaping @MainActor () -> Void) {
        pending = completion
    }

    func release() {
        let completion = pending
        pending = nil
        completion?()
    }
}
