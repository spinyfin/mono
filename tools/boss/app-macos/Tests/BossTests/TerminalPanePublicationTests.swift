import AppKit
import Combine
import XCTest
@testable import Boss

@MainActor
final class TerminalPanePublicationTests: XCTestCase {
    private func session() -> TerminalPaneSession {
        TerminalPaneSession(id: "publication", role: .worker(slot: 1), launchSpec: TerminalLaunchSpec(
            fontSize: 12, workingDirectory: NSTemporaryDirectory(), initialInput: ""
        ))
    }

    private func drainPublications() {
        let drained = expectation(description: "Queued publications completed")
        DispatchQueue.main.async { drained.fulfill() }
        wait(for: [drained], timeout: 1)
    }

    func testRepeatedSurfaceAndMonitorStateDoesNotPublish() {
        let session = session()
        var publications = 0
        let subscription = session.objectWillChange.sink { publications += 1 }
        defer { subscription.cancel() }
        for _ in 0..<5 {
            session.setSurfaceStatus(failure: nil, message: nil, deferPublish: true)
            session.updatePaneMonitor(snapshot: nil, deferPublish: true)
        }
        drainPublications()
        XCTAssertEqual(publications, 0)
    }

    func testDeferredFailureCannotOverwriteNewerSuccess() {
        let session = session()
        session.setSurfaceStatus(failure: "No display", message: "Waiting", deferPublish: true)
        XCTAssertNil(session.surfaceFailure)
        session.setSurfaceStatus(failure: nil, message: nil)
        drainPublications()
        XCTAssertNil(session.surfaceFailure)
        XCTAssertNil(session.statusMessage)
    }

    func testMonitorPublicationUsesLatestSnapshot() {
        let session = session()
        let busy = PaneMonitorSnapshot(tail: "Working", agentVisible: true, busy: true,
                                       promptVisible: false, promptLine: nil, starting: false)
        session.updatePaneMonitor(snapshot: busy, deferPublish: true)
        XCTAssertEqual(session.paneMonitorState, .unavailable)
        session.updatePaneMonitor(snapshot: nil, deferPublish: true)
        drainPublications()
        XCTAssertEqual(session.paneMonitorState, .unavailable)
    }

    func testDeferredStatusPublishesAfterUpdateAndIgnoresReleasedSessions() {
        let session = session()
        session.setSurfaceStatus(failure: "No display", message: "Waiting", deferPublish: true)
        XCTAssertNil(session.surfaceFailure)
        drainPublications()
        XCTAssertEqual(session.surfaceFailure, "No display")
        session.setSurfaceStatus(failure: nil, message: nil, deferPublish: true)
        session.markReleased()
        drainPublications()
        XCTAssertEqual(session.surfaceFailure, "No display")
    }
}
