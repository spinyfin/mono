import AppKit
import PaneLayout
import SwiftUI
import XCTest
@testable import Boss

/// A terminal surface draws only while it can be seen: its screen is the
/// current one, its cell is on the selected page, and the window is on
/// screen. These tests pin the decision the host view hands to libghostty.
@MainActor
final class TerminalSurfaceVisibilityTests: XCTestCase {
    private static let onScreen = HostWindowVisibilityOverride(
        hasWindow: true, isWindowVisible: true, isMiniaturized: false, isAppHidden: false
    )

    private func makeSession(_ id: String = "run-vis-1") -> TerminalPaneSession {
        TerminalPaneSession(
            id: id,
            role: .worker(slot: 1),
            launchSpec: TerminalLaunchSpec(
                fontSize: 12,
                workingDirectory: NSTemporaryDirectory(),
                initialInput: ""
            )
        )
    }

    private func makeHost(
        session: TerminalPaneSession,
        isSurfaceVisible: Bool = true
    ) -> GhosttyTerminalHostView {
        let host = GhosttyTerminalHostView(
            runtime: GhosttyRuntime.shared,
            session: session,
            launchSpec: session.launchSpec,
            paneMonitorEnabled: true,
            isSurfaceVisible: isSurfaceVisible,
            surfaceCreationEnabled: false
        )
        session.hostView = host
        return host
    }

    func testSurfaceWithoutAWindowDoesNotRender() {
        let host = makeHost(session: makeSession())
        defer { host.tearDown() }

        XCTAssertFalse(host.effectiveIsVisible)
        XCTAssertEqual(host.lastDispatchedOcclusionVisible, false)

        host.windowVisibilityOverrideForTesting = Self.onScreen
        XCTAssertTrue(host.effectiveIsVisible)
        XCTAssertEqual(host.lastDispatchedOcclusionVisible, true)
    }

    func testLeavingTheScreenStopsRenderingAndKeepsTheSurfaceSize() {
        let host = makeHost(session: makeSession())
        defer { host.tearDown() }
        host.windowVisibilityOverrideForTesting = Self.onScreen
        XCTAssertTrue(host.effectiveIsVisible)

        // The pane's size is what the PTY is laid out for. It must survive
        // being hidden, or output that arrives meanwhile reflows on reveal.
        let frame = host.frame
        host.setSurfaceVisible(false)
        XCTAssertFalse(host.effectiveIsVisible)
        XCTAssertEqual(host.lastDispatchedOcclusionVisible, false)
        XCTAssertEqual(host.frame, frame)

        host.setSurfaceVisible(true)
        XCTAssertTrue(host.effectiveIsVisible)
        XCTAssertEqual(host.lastDispatchedOcclusionVisible, true)
        XCTAssertEqual(host.frame, frame)
    }

    func testOccludedMiniaturizedOrHiddenWindowStopsRendering() {
        let host = makeHost(session: makeSession("run-vis-window"))
        defer { host.tearDown() }

        let stopped: [(String, HostWindowVisibilityOverride)] = [
            ("fully occluded", .init(hasWindow: true, isWindowVisible: false, isMiniaturized: false, isAppHidden: false)),
            ("miniaturized", .init(hasWindow: true, isWindowVisible: true, isMiniaturized: true, isAppHidden: false)),
            ("app hidden", .init(hasWindow: true, isWindowVisible: true, isMiniaturized: false, isAppHidden: true)),
            ("no window", .init(hasWindow: false, isWindowVisible: true, isMiniaturized: false, isAppHidden: false)),
        ]
        for (name, state) in stopped {
            host.windowVisibilityOverrideForTesting = Self.onScreen
            XCTAssertTrue(host.effectiveIsVisible, "\(name): starts on screen")

            host.windowVisibilityOverrideForTesting = state
            XCTAssertFalse(host.effectiveIsVisible, name)
            XCTAssertEqual(host.lastDispatchedOcclusionVisible, false, name)
        }

        host.windowVisibilityOverrideForTesting = Self.onScreen
        XCTAssertTrue(host.effectiveIsVisible)
        XCTAssertEqual(host.lastDispatchedOcclusionVisible, true)
    }

    /// A quiet capture renders off screen from a window that is ordered in
    /// but usually covered by other apps, so the window's own state must not
    /// stop its terminals: a stopped surface is captured blank.
    func testCaptureInstanceDrawsWhateverItsWindowState() {
        let covered = HostWindowVisibilityOverride(
            hasWindow: true, isWindowVisible: false, isMiniaturized: false, isAppHidden: false
        )
        XCTAssertFalse(covered.allowsDrawing(isCaptureMode: false))
        XCTAssertTrue(covered.allowsDrawing(isCaptureMode: true))
        XCTAssertTrue(Self.onScreen.allowsDrawing(isCaptureMode: false))
        XCTAssertTrue(Self.onScreen.allowsDrawing(isCaptureMode: true))

        let noWindow = HostWindowVisibilityOverride(
            hasWindow: false, isWindowVisible: true, isMiniaturized: false, isAppHidden: false
        )
        XCTAssertFalse(noWindow.allowsDrawing(isCaptureMode: true))
    }

    func testTornDownSurfaceNeverRenders() {
        let host = makeHost(session: makeSession("run-vis-teardown"))
        host.windowVisibilityOverrideForTesting = Self.onScreen
        XCTAssertTrue(host.effectiveIsVisible)

        host.tearDown()
        XCTAssertFalse(host.effectiveIsVisible)
        host.setSurfaceVisible(false)
        host.setSurfaceVisible(true)
        XCTAssertFalse(host.effectiveIsVisible)
    }

    /// The Work screen can show one worker's terminal by borrowing its host
    /// from the Agents grid. That one pane renders; the rest stay stopped.
    func testPaneClaimedByTheWorkScreenRendersWhileTheAgentsScreenIsHidden() {
        let claimedSession = makeSession("run-claimed")
        let backgroundSession = makeSession("run-background")
        let claimedHome = GhosttyTerminalAnchorView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        let backgroundHome = GhosttyTerminalAnchorView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))

        let claimedHost = makeHost(session: claimedSession, isSurfaceVisible: false)
        let backgroundHost = makeHost(session: backgroundSession, isSurfaceVisible: false)
        defer {
            claimedHost.tearDown()
            backgroundHost.tearDown()
        }
        claimedSession.homeAnchor = claimedHome
        backgroundSession.homeAnchor = backgroundHome
        claimedHome.install(claimedHost)
        backgroundHome.install(backgroundHost)
        claimedHost.windowVisibilityOverrideForTesting = Self.onScreen
        backgroundHost.windowVisibilityOverrideForTesting = Self.onScreen

        XCTAssertFalse(claimedHost.effectiveIsVisible)
        XCTAssertFalse(backgroundHost.effectiveIsVisible)

        let claimContainer = GhosttyTerminalClaimView(frame: NSRect(x: 0, y: 0, width: 500, height: 320))
        let coordinator = EmbeddedWorkerTerminalView.Coordinator(session: claimedSession)
        coordinator.update(session: claimedSession, in: claimContainer, isActive: true)

        XCTAssertTrue(claimedHost.effectiveIsVisible)
        XCTAssertEqual(claimedHost.lastDispatchedOcclusionVisible, true)
        XCTAssertFalse(backgroundHost.effectiveIsVisible, "an unclaimed pane stays stopped off the Agents screen")

        coordinator.update(session: claimedSession, in: claimContainer, isActive: false)
        XCTAssertTrue(claimedHost.superview === claimedHome)
        XCTAssertFalse(claimedHost.effectiveIsVisible)
        XCTAssertEqual(claimedHost.lastDispatchedOcclusionVisible, false)
    }

    /// The grid keeps every surface mounted and tells each one whether its
    /// cell is on the selected page; `WorkersDetailView` turns that into
    /// `isCellVisible`.
    func testOnlySelectedPageCellsAreReportedVisible() {
        let area = CGSize(width: 400, height: 200)
        var layout = PaneLayoutModel(
            policy: PaneCapacityPolicy(
                minColumns: 1, minRows: 1, headerHeight: 0, maxPanesPerPage: 2, gap: 4, deadBand: 0
            ),
            geometry: PaneGeometry(
                area: PaneSize(width: 400, height: 200), cell: PaneSize(width: 8, height: 16)
            )
        )
        let runIds = (1...4).map { "run-\($0)" }
        layout.updateMembers(runIds.enumerated().map { index, runId in
            PaneMember(runId: runId, startedAt: Date(timeIntervalSince1970: TimeInterval(index)))
        })
        func visibleRuns() -> Set<String> {
            Set(runIds.filter { AgentsGridModel.placement(for: $0, area: area, layout: layout).visible })
        }

        XCTAssertEqual(layout.pageCount, 2)
        let firstPage = visibleRuns()
        XCTAssertEqual(firstPage.count, 2)

        layout.selectPage(1)
        let secondPage = visibleRuns()
        XCTAssertEqual(secondPage.count, 2)
        XCTAssertTrue(firstPage.isDisjoint(with: secondPage), "a surface is visible on one page only")
    }

    /// The grid-to-surface wiring production uses: hidden when the Agents
    /// screen is hidden, the cell is on another page, or the body is not a
    /// terminal.
    func testSlotSurfaceVisibilityWiring() {
        let cell = WorkerSlotView.cellVisible
        XCTAssertTrue(cell(true, true))
        XCTAssertFalse(cell(false, true), "Agents screen hidden")
        XCTAssertFalse(cell(true, false), "cell on an unselected page")

        let surface = WorkerSlotView.surfaceVisible
        XCTAssertTrue(surface(true, .terminal))
        XCTAssertFalse(surface(false, .terminal))
        XCTAssertFalse(surface(true, .placeholder))
        XCTAssertFalse(surface(true, .viewerMissing))
    }
}
