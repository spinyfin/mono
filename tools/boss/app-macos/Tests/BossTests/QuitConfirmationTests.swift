import AppKit
import XCTest
@testable import Boss

@MainActor
final class QuitConfirmationTests: XCTestCase {
    func testQuitProceedsImmediatelyRegardlessOfRunningWorkers() {
        for count in [0, 1, 3] {
            let (delegate, model) = makeDelegate(agentCount: count)
            XCTAssertEqual(model.liveWorkerStates.activeAgentCount, count)
            XCTAssertEqual(delegate.applicationShouldTerminate(NSApplication.shared), .terminateNow)
            XCTAssertEqual(model.liveWorkerStates.activeAgentCount, count)
        }
    }

    private func makeDelegate(agentCount: Int) -> (AppDelegate, ChatViewModel) {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        if agentCount > 0 {
            let states = (1...agentCount).map { liveState(slotId: $0) }
            model.liveWorkerStates.update(states: states)
        }
        let delegate = AppDelegate()
        delegate.chatModel = model
        delegate.liveWorkerStates = model.liveWorkerStates
        return (delegate, model)
    }

    private func liveState(slotId: Int, activity: WorkerActivity = .working) -> WorkerLiveState {
        WorkerLiveState(
            slotId: slotId,
            runId: "exec-\(slotId)",
            model: "claude-opus-4-7",
            shellPid: 1000 + Int32(slotId),
            lastEventAt: "2026-06-01T00:00:00Z",
            currentTool: nil,
            lastToolEndedAt: nil,
            activity: activity,
            liveStatus: "Working",
            liveStatusAt: "2026-06-01T00:00:00Z",
            recoveryStatus: nil,
            tmuxHosted: true
        )
    }
}
