import AppKit
import PaneLayout
import SwiftUI
import XCTest
@testable import Boss

/// Drives the real `WorkerSlotView` (with the production grid's
/// `renderRunIds` / `placement`) through occupied -> placeholder -> unplaced
/// -> detach, asserting the terminal representable is created once and only
/// dismantled on detach.
@MainActor
final class WorkerSlotViewLifecycleTests: XCTestCase {
    func testTerminalRepresentableCreatedOnceAndDismantledOnlyOnDetach() throws {
        let workspace = WorkersWorkspaceModel()
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "run-a", slotId: 1, sessionName: "boss-1-run-a",
            tmuxSocketPath: "/state/boss/tmux.sock", summary: nil, taskTitle: nil
        ))
        let session = try XCTUnwrap(workspace.viewersByRunId["run-a"]?.session)
        let grid = AgentsGridModel(
            policy: PaneCapacityPolicy(minColumns: 1, minRows: 1, headerHeight: 0, maxPanesPerPage: 8, gap: 0, deadBand: 0),
            geometry: PaneGeometry(area: PaneSize(width: 400, height: 200), cell: PaneSize(width: 100, height: 100))
        )
        let recorder = TerminalRecorder()
        let area = CGSize(width: 400, height: 200)

        func apply(placed: Bool) {
            grid.apply(
                states: placed ? [makeState(runId: "run-a")] : [],
                viewers: workspace.viewersByRunId,
                interactivePoolSize: 16, automationPoolSize: 8, reviewPoolSize: 16
            )
        }
        func rootView(placeholder: Bool, screenVisible: Bool = true) -> some View {
            AgentSurfaceCollection(
                runIds: grid.renderRunIds(attached: workspace.viewersByRunId.keys),
                layout: grid.layout,
                area: area
            ) { runId, isOnSelectedPage in
                WorkerSlotView(
                    runtime: workspace.runtime,
                    snapshot: WorkerSlotSnapshot(
                        slotId: 1, runId: runId, summary: nil, taskTitle: nil,
                        session: workspace.viewersByRunId[runId]?.session,
                        live: nil,
                        isPlaceholder: placeholder, cachedPersona: nil, viewerAttachFailure: nil
                    ),
                    isCellVisible: WorkerSlotView.cellVisible(
                        screenVisible: screenVisible, onSelectedPage: isOnSelectedPage
                    ),
                    terminalContent: { _, session, _, surfaceVisible in
                        recorder.lastSurfaceVisibleByRunId[runId] = surfaceVisible
                        return AnyView(TerminalProbe(sessionId: session.id, recorder: recorder))
                    }
                )
                .equatable()
            }
        }

        // Occupied.
        apply(placed: true)
        let host = NSHostingView(rootView: rootView(placeholder: false))
        host.frame = CGRect(origin: .zero, size: area)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.created, 1)
        XCTAssertEqual(recorder.dismantled, 0)
        XCTAssertTrue(grid.placement(for: "run-a", area: area).visible)
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-a"], true)

        // Agents screen hidden: the surface stays mounted but is told it cannot be seen.
        host.rootView = rootView(placeholder: false, screenVisible: false)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-a"], false)
        XCTAssertEqual(recorder.created, 1)
        XCTAssertEqual(recorder.dismantled, 0)

        // Visible again.
        host.rootView = rootView(placeholder: false, screenVisible: true)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-a"], true)
        XCTAssertEqual(recorder.created, 1)
        XCTAssertEqual(recorder.dismantled, 0)

        // Placeholder body on a visible cell: still not rendering.
        host.rootView = rootView(placeholder: true)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-a"], false)
        XCTAssertEqual(recorder.created, 1)
        XCTAssertEqual(recorder.dismantled, 0)

        // Placeholder (engine-released cell still holding the surface).
        host.rootView = rootView(placeholder: true)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.created, 1)
        XCTAssertEqual(recorder.dismantled, 0)

        // Unplaced: membership gone, surface retained hidden.
        apply(placed: false)
        XCTAssertFalse(grid.placement(for: "run-a", area: area).visible)
        host.rootView = rootView(placeholder: true)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-a"], false)
        XCTAssertEqual(recorder.created, 1)
        XCTAssertEqual(recorder.dismantled, 0)

        // Detach is the only teardown.
        _ = workspace.detachWorkerPane(runId: "run-a")
        apply(placed: false)
        host.rootView = rootView(placeholder: true)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.created, 1)
        XCTAssertEqual(recorder.dismantled, 1)
        XCTAssertEqual(recorder.sessionIds, [session.id])
    }

    func testPageChangeAndScreenVisibilityDriveSurfaceVisibility() throws {
        let workspace = WorkersWorkspaceModel()
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "run-a", slotId: 1, sessionName: "boss-1-run-a",
            tmuxSocketPath: "/state/boss/tmux.sock", summary: nil, taskTitle: nil
        ))
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "run-b", slotId: 2, sessionName: "boss-2-run-b",
            tmuxSocketPath: "/state/boss/tmux.sock", summary: nil, taskTitle: nil
        ))
        let grid = AgentsGridModel(
            policy: PaneCapacityPolicy(minColumns: 1, minRows: 1, headerHeight: 0, maxPanesPerPage: 1, gap: 0, deadBand: 0),
            geometry: PaneGeometry(area: PaneSize(width: 400, height: 200), cell: PaneSize(width: 100, height: 100))
        )
        grid.apply(
            states: [makeState(runId: "run-a", slotId: 1), makeState(runId: "run-b", slotId: 2)],
            viewers: workspace.viewersByRunId,
            interactivePoolSize: 16, automationPoolSize: 8, reviewPoolSize: 16
        )
        XCTAssertEqual(grid.layout.pageCount, 2)
        XCTAssertEqual(grid.layout.selectedPage, 0)

        let recorder = TerminalRecorder()
        let area = CGSize(width: 400, height: 200)

        func rootView(screenVisible: Bool) -> some View {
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
                    isCellVisible: WorkerSlotView.cellVisible(
                        screenVisible: screenVisible, onSelectedPage: isOnSelectedPage
                    ),
                    terminalContent: { _, session, _, surfaceVisible in
                        recorder.lastSurfaceVisibleByRunId[runId] = surfaceVisible
                        return AnyView(TerminalProbe(sessionId: session.id, recorder: recorder))
                    }
                )
                .equatable()
            }
        }

        // Page 0 selected: run-a is visible. run-b is on an unselected page, so
        // no terminal surface has been created for it yet.
        let host = NSHostingView(rootView: rootView(screenVisible: true))
        host.frame = CGRect(origin: .zero, size: area)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.created, 1)
        XCTAssertEqual(recorder.dismantled, 0)
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-a"], true)
        XCTAssertNil(recorder.lastSurfaceVisibleByRunId["run-b"])
        XCTAssertEqual(workspace.viewersByRunId["run-b"]?.session?.surfaceRequested, false)

        // Select page 1: run-b's surface is created, run-a's is kept but stops rendering.
        grid.selectPage(1)
        host.rootView = rootView(screenVisible: true)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.created, 2)
        XCTAssertEqual(recorder.dismantled, 0)
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-a"], false)
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-b"], true)

        // Return to page 0: run-a is visible again, run-b is off-page.
        grid.selectPage(0)
        host.rootView = rootView(screenVisible: true)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.created, 2)
        XCTAssertEqual(recorder.dismantled, 0)
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-a"], true)
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-b"], false)

        // Hide the Agents screen: both surfaces stop rendering without dismantling.
        host.rootView = rootView(screenVisible: false)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.created, 2)
        XCTAssertEqual(recorder.dismantled, 0)
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-a"], false)
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-b"], false)

        // Reveal the Agents screen: only the selected page's surface renders again.
        host.rootView = rootView(screenVisible: true)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(recorder.created, 2)
        XCTAssertEqual(recorder.dismantled, 0)
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-a"], true)
        XCTAssertEqual(recorder.lastSurfaceVisibleByRunId["run-b"], false)
    }

    private func makeState(runId: String, slotId: Int = 1) -> WorkerLiveState {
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
private final class TerminalRecorder {
    var created = 0
    var dismantled = 0
    var sessionIds: [String] = []
    var lastSurfaceVisibleByRunId: [String: Bool] = [:]
}

private struct TerminalProbe: NSViewRepresentable {
    let sessionId: String
    let recorder: TerminalRecorder
    func makeCoordinator() -> TerminalRecorder { recorder }
    func makeNSView(context: Context) -> NSView {
        recorder.created += 1
        recorder.sessionIds.append(sessionId)
        return NSView()
    }
    func updateNSView(_ view: NSView, context: Context) {}
    static func dismantleNSView(_ view: NSView, coordinator: TerminalRecorder) {
        coordinator.dismantled += 1
    }
}
