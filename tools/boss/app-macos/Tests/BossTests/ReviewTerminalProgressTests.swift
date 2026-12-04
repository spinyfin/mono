import XCTest
@testable import Boss

@MainActor
final class ReviewTerminalProgressTests: XCTestCase {
    private func model() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-terminal-\(UUID().uuidString).sock")
        model.reviewTerminalVM.begin(workItemID: "task-a", taskName: "Example")
        model.reviewTerminalVM.bind(requestID: "request-a")
        model.reviewTerminalVM.windowIsOpen = true
        return model
    }

    func testProgressReachesWindowInOrderAndReadyCompletesIt() async throws {
        let model = model()
        let vm = model.reviewTerminalVM
        for step in ["Registering repository", "Leasing workspace", "Resolving PR head", "Fetching repository", "Positioning workspace on PR head"] {
            for status in ["started", "completed"] {
                let data = try JSONSerialization.data(withJSONObject: [
                    "request_id": "request-a",
                    "payload": ["type": "review_terminal_progress", "work_item_id": "task-a",
                                "step": step, "status": status, "elapsed_ms": 1234],
                ])
                model.engine.consumeLineForTesting(String(decoding: data, as: UTF8.self))
            }
        }
        let deadline = Date().addingTimeInterval(5)
        while vm.steps.count < 6, Date() < deadline { try await Task.sleep(for: .milliseconds(10)) }
        XCTAssertEqual(vm.steps.dropFirst().map(\.name), ["Registering repository", "Leasing workspace", "Resolving PR head", "Fetching repository", "Positioning workspace on PR head"])
        XCTAssertTrue(vm.steps.dropFirst().allSatisfy { $0.elapsed == 1.234 })
        model.applyEventForTest(.reviewTerminalReady(workItemID: "task-a", workspacePath: "/tmp/workspace", leaseID: "lease-a", requestID: "request-a"))
        guard case .ready(let content) = vm.state else { return XCTFail("terminal was not ready") }
        XCTAssertEqual(content.workspacePath, "/tmp/workspace")
        vm.close()
    }

    func testPreparationFailureRemainsVisibleAndUnrelatedErrorsAreIgnored() {
        let model = model()
        let vm = model.reviewTerminalVM
        model.applyEventForTest(.workError(message: "unrelated", requestId: "another-request"))
        guard case .loading = vm.state else { return XCTFail("unrelated error changed terminal") }
        model.applyEventForTest(.reviewTerminalProgress(workItemID: "task-a", step: "Leasing workspace", status: "started", elapsedMS: 0, error: nil, requestID: "request-a"))
        model.applyEventForTest(.reviewTerminalProgress(workItemID: "task-a", step: "Leasing workspace", status: "failed", elapsedMS: 2000, error: "Leasing workspace failed: pool unavailable", requestID: "request-a"))
        guard case .failed(let message) = vm.state else { return XCTFail("failure was hidden") }
        XCTAssertTrue(message.contains("pool unavailable"))
        XCTAssertTrue(vm.steps.last?.failed == true)
        vm.close()
    }

    func testTimeoutAndDisconnectLeaveErrorsAndRejectLateReady() {
        let model = model()
        let vm = model.reviewTerminalVM
        vm.preparationExpired()
        guard case .failed = vm.state else { return XCTFail("timeout was hidden") }
        let content = ReviewTerminalContent(workItemID: "task-a", workspacePath: "/tmp/workspace", leaseID: "lease-a")
        XCTAssertFalse(vm.accept(content, requestID: "request-a"))
        vm.begin(workItemID: "task-a", taskName: "Example")
        vm.bind(requestID: "request-b")
        XCTAssertFalse(vm.accept(content, requestID: "request-a"))
        model.applyEventForTest(.disconnected)
        guard case .failed(let message) = vm.state else { return XCTFail("disconnect was hidden") }
        XCTAssertTrue(message.contains("connection lost"))
        vm.close()
    }

    func testSilentShellAndMissingPaneShowMessagesAndLateOutputRecovers() {
        let vm = ReviewTerminalViewModel()
        vm.shellStarted()
        vm.observeShell(ready: true, hasOutput: false, surfaceFailure: nil, now: Date().addingTimeInterval(16))
        XCTAssertTrue(vm.shellMessage?.contains("no visible output") == true)
        vm.observeShell(ready: true, hasOutput: true, surfaceFailure: nil)
        XCTAssertNil(vm.shellMessage)
        XCTAssertTrue(vm.shellHasOutput)
        vm.close()
        vm.shellStarted()
        vm.observeShell(ready: false, hasOutput: false, surfaceFailure: nil, now: Date().addingTimeInterval(16))
        XCTAssertTrue(vm.shellMessage?.contains("pane has not started") == true)
        vm.close()
    }

    func testSurfaceFailureAndShellExitAreVisibleImmediately() {
        let vm = ReviewTerminalViewModel()
        vm.shellStarted()
        vm.observeShell(ready: false, hasOutput: false, surfaceFailure: "Surface creation failed…")
        XCTAssertTrue(vm.shellMessage?.contains("pane failed to start") == true)
        vm.observeShell(ready: true, hasOutput: true, surfaceFailure: nil, childExited: true)
        XCTAssertTrue(vm.shellMessage?.contains("The shell exited") == true)
        vm.close()
    }
}
