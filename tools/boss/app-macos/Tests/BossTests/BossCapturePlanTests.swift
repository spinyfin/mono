import AppKit
import XCTest

@testable import Boss

final class BossCapturePlanTests: XCTestCase {
    func testTimeoutNamesTheStepInProgressAndTheTimeOfEveryCapture() {
        let watchdog = CaptureWatchdog(total: 3)
        watchdog.update(index: 0, output: "/tmp/light.png")
        watchdog.enter(phase: "settle")
        watchdog.enter(phase: "draw")
        watchdog.update(index: 1, output: "/tmp/dark.png")
        watchdog.enter(phase: "drive fixture")
        watchdog.note("turn 1 sent")

        let message = watchdog.timeoutMessage(timeout: 120)
            .replacingOccurrences(of: #"\d+\.\ds"#, with: "Ns", options: .regularExpression)

        XCTAssertEqual(message, "capture timed out after 120s at capture 2/3 (/tmp/dark.png), "
            + "during drive fixture for Ns (turn 1 sent); the limit covers the whole run, time per capture: "
            + "light.png Ns [settle Ns, draw Ns], dark.png Ns [drive fixture Ns] so far; exiting non-zero")
    }

    func testTimeoutBeforeAnyCaptureHasNoTimings() {
        XCTAssertEqual(CaptureWatchdog(total: 2).timeoutMessage(timeout: 5),
                       "capture timed out after 5s at capture 1/2 (unknown output); exiting non-zero")
    }

    func testPlanSelectsSharedAppModelEvenWhenFamilyIsNotFirstEntry() throws {
        let fixtures: [(String, BossCapturePlan.AppModel)] = [
            (#""revealState": "coordinator-chat-live""#, .coordinatorChatLive),
            (#""revealState": "tooltip-churn""#, .tooltipChurn),
            (#""arguments": ["--capture-metrics"]"#, .metrics),
            (#""arguments": ["--capture-token-usage"]"#, .tokenUsage),
        ]
        for (fields, expectedModel) in fixtures {
            let path = try writePlan("""
            {"captures": [{"output": "/tmp/first.png"},
                          {"output": "/tmp/shared.png", \(fields)}]}
            """)
            XCTAssertEqual(try BossCapturePlan.load(path: path).appModel, expectedModel)
        }
    }

    func testPlanRejectsFamiliesRequiringDifferentAppModels() throws {
        let path = try writePlan("""
        {"captures": [
          {"output": "/tmp/live.png", "revealState": "coordinator-chat-live"},
          {"output": "/tmp/metrics.png", "arguments": ["--capture-metrics"]}
        ]}
        """)
        XCTAssertThrowsError(try BossCapturePlan.load(path: path)) { error in
            XCTAssertTrue(String(describing: error).contains("different shared app models"))
        }
    }

    func testLoadBuildsEntriesAndPerEntryInvocation() throws {
        let json = """
        {
          "timeoutSeconds": 42,
          "captures": [
            {
              "output": "/tmp/light.png",
              "revealState": "revision-brief",
              "appearance": "light",
              "size": "1600x900",
              "after": 1.5,
              "briefMarkdown": "/tmp/brief.md",
              "arguments": ["--capture-reveal-rows=8"]
            },
            {
              "output": "/tmp/dark.png",
              "revealState": "revision-brief",
              "appearance": "DARK",
              "cardJson": "/tmp/cards.json",
              "reviewFooter": "with-revision"
            }
          ]
        }
        """
        let plan = try BossCapturePlan.load(path: try writePlan(json))
        XCTAssertEqual(plan.timeout, 42)
        XCTAssertEqual(plan.entries.count, 2)
        XCTAssertEqual(plan.entries[0].invocationArguments, [
            "Boss",
            "--capture-reveal-state=revision-brief",
            "--capture-appearance=light",
            "--capture-size=1600x900",
            "--capture-after=1.5",
            "--capture-brief-markdown=/tmp/brief.md",
            "--capture-to=/tmp/light.png",
            "--capture-reveal-rows=8",
        ])
        XCTAssertEqual(plan.entries[1].appearance, "dark")
        XCTAssertTrue(
            plan.entries[1].invocationArguments.contains("--capture-card-json=/tmp/cards.json")
        )
        XCTAssertTrue(
            plan.entries[1].invocationArguments.contains("--capture-review-footer=with-revision")
        )
    }

    func testLoadAcceptsTopLevelArrayAndCaptureToAlias() throws {
        let json = """
        [
          {"captureTo": "/tmp/one.png", "revealState": "done"}
        ]
        """
        let plan = try BossCapturePlan.load(path: try writePlan(json))
        XCTAssertEqual(plan.entries.count, 1)
        XCTAssertEqual(plan.entries[0].output, "/tmp/one.png")
        XCTAssertEqual(plan.entries[0].invocationArguments, [
            "Boss",
            "--capture-reveal-state=done",
            "--capture-to=/tmp/one.png",
        ])
    }

    func testLoadRejectsInvalidEntriesAndReservedArguments() throws {
        let json = """
        {
          "captures": [
            {"output": "/tmp/a.png", "appearance": "sepia"},
            {"output": "/tmp/b.png", "arguments": ["--capture-to=/tmp/other.png"]},
            {"output": "/tmp/c.png", "size": "0x0"},
            {"revealState": "done"}
          ]
        }
        """
        XCTAssertThrowsError(try BossCapturePlan.load(path: try writePlan(json))) { error in
            let message = String(describing: error)
            XCTAssertTrue(message.contains("appearance"), message)
            XCTAssertTrue(message.contains("restate"), message)
            XCTAssertTrue(message.contains("size"), message)
            XCTAssertTrue(message.contains("missing non-empty 'output'"), message)
        }
    }

    func testLoadRejectsEmptyAndMalformedPlans() throws {
        XCTAssertThrowsError(try BossCapturePlan.load(path: try writePlan("{\"captures\": []}")))
        XCTAssertThrowsError(try BossCapturePlan.load(path: try writePlan("not json"))) {
            error in
            XCTAssertTrue(String(describing: error).contains("not valid JSON"))
        }
        XCTAssertThrowsError(
            try BossCapturePlan.load(path: try writePlan("{\"captures\": [{\"output\": \"/tmp/a.png\"}], \"timeoutSeconds\": 0}"))
        )
        XCTAssertThrowsError(
            try BossCapturePlan.load(path: try writePlan("{\"captures\": [{\"output\": \"/tmp/a.png\"}], \"timeoutSeconds\": true}"))
        )
    }

    func testNumericFieldsDistinguishBooleansFromZeroAndOne() throws {
        for key in ["after", "captureAfter"] {
            for value in ["true", "false"] {
                let json = "[{\"output\":\"/tmp/a.png\",\"\(key)\":\(value)}]"
                XCTAssertThrowsError(try BossCapturePlan.load(path: writePlan(json)))
            }
            for value in [0, 1] {
                let json = "[{\"output\":\"/tmp/a.png\",\"\(key)\":\(value)}]"
                let plan = try BossCapturePlan.load(path: writePlan(json))
                XCTAssertEqual(plan.entries[0].captureAfter, Double(value))
            }
        }
        for value in ["true", "false", "0"] {
            let json = "{\"captures\":[{\"output\":\"/tmp/a.png\"}],\"timeoutSeconds\":\(value)}"
            XCTAssertThrowsError(try BossCapturePlan.load(path: writePlan(json)))
        }
        let json = "{\"captures\":[{\"output\":\"/tmp/a.png\"}],\"timeoutSeconds\":1}"
        XCTAssertEqual(try BossCapturePlan.load(path: writePlan(json)).timeout, 1)
    }

    func testDocumentedBatchExampleLoads() throws {
        let env = ProcessInfo.processInfo.environment
        let root = try XCTUnwrap(env["TEST_SRCDIR"])
        let workspace = try XCTUnwrap(env["TEST_WORKSPACE"])
        let readmeURL = URL(fileURLWithPath: root).appendingPathComponent(workspace)
            .appendingPathComponent("tools/boss/app-macos/README.md")
        let readme = try String(contentsOf: readmeURL, encoding: .utf8)
        let fullAppSection = try XCTUnwrap(readme.components(separatedBy: "## Agent capture").dropFirst().first)
        let example = try XCTUnwrap(fullAppSection.components(separatedBy: "```json\n").dropFirst().first)
            .components(separatedBy: "```")[0]
        let plan = try BossCapturePlan.load(path: writePlan(example))
        XCTAssertEqual(plan.entries.last?.revealState, "merge-popover")
        XCTAssertEqual(plan.entries.last?.size, CGSize(width: 1400, height: 900))
    }

    func testSingleCapturePlanReplaysOriginalArguments() {
        let args = [
            "Boss",
            "--capture-to", "/tmp/shot.png",
            "--capture-settings",
            "--capture-appearance", "dark",
        ]
        let plan = BossCapturePlan.singleCapture(arguments: args, timeout: 12)
        XCTAssertEqual(plan.entries.count, 1)
        XCTAssertEqual(plan.entries[0].output, "/tmp/shot.png")
        XCTAssertEqual(plan.entries[0].invocationArguments, args)
        XCTAssertEqual(plan.timeout, 12)
    }

    func testParseCapturePlanAndTimeoutFlags() {
        let parsed = BossCaptureArgs.parse([
            "Boss",
            "--capture-plan", "/tmp/plan.json",
            "--capture-timeout", "90",
        ])
        XCTAssertEqual(parsed.capturePlan, "/tmp/plan.json")
        XCTAssertEqual(parsed.captureTimeout, 90)
        XCTAssertTrue(parsed.isCaptureMode)
        XCTAssertTrue(parsed.parseErrors.isEmpty)

        let both = BossCaptureArgs.parse([
            "Boss",
            "--capture-plan=/tmp/plan.json",
            "--capture-to=/tmp/shot.png",
        ])
        XCTAssertEqual(both.parseErrors.count, 1)
        XCTAssertTrue(both.parseErrors.first?.contains("only one") == true)

        let invalid = BossCaptureArgs.parse([
            "Boss",
            "--capture-to=/tmp/shot.png",
            "--capture-timeout=0",
        ])
        XCTAssertEqual(invalid.parseErrors.count, 1)
        XCTAssertTrue(invalid.parseErrors.first?.contains("--capture-timeout") == true)
    }

    @MainActor
    func testRunnerPerformsEveryCaptureInOrder() {
        let plan = BossCapturePlan(
            entries: [
                .init(output: "/tmp/one.png", arguments: []),
                .init(output: "/tmp/two.png", arguments: []),
                .init(output: "/tmp/three.png", arguments: []),
            ],
            timeout: 5
        )
        var dispatched: [String] = []
        var cleaned = 0
        var finishCode: Int32?
        let runnerBox = RunnerBox()
        runnerBox.runner = BossCapturePlanRunner(
            plan: plan,
            hooks: BossCapturePlanRunner.Hooks(
                dispatch: { entry in
                    dispatched.append(entry.output)
                    runnerBox.runner?.captureDidComplete()
                },
                cleanup: { cleaned += 1 },
                finish: { finishCode = $0 },
                timeoutExit: { _ in XCTFail("unexpected timeout") }
            )
        )
        runnerBox.runner?.start()

        XCTAssertEqual(dispatched, ["/tmp/one.png", "/tmp/two.png", "/tmp/three.png"])
        XCTAssertEqual(cleaned, 2)
        XCTAssertEqual(finishCode, 0)
    }

    @MainActor
    func testRunnerTimeoutExitsNonZeroWhenCaptureNeverCompletes() {
        let messages = MessageBox()
        let timedOut = expectation(description: "capture watchdog fired")
        let plan = BossCapturePlan(
            entries: [.init(output: "/tmp/hang.png", arguments: [])],
            timeout: 0.05
        )
        var finishCode: Int32?
        let runner = BossCapturePlanRunner(
            plan: plan,
            hooks: BossCapturePlanRunner.Hooks(
                dispatch: { _ in },
                cleanup: {},
                finish: { finishCode = $0 },
                timeoutExit: { message in
                    messages.set(message)
                    timedOut.fulfill()
                }
            )
        )
        runner.start()
        wait(for: [timedOut], timeout: 2)

        XCTAssertNil(finishCode)
        XCTAssertFalse(runner.isActive)
        let message = messages.get() ?? ""
        XCTAssertTrue(message.contains("timed out"), message)
        XCTAssertTrue(message.contains("/tmp/hang.png"), message)
        XCTAssertTrue(message.contains("1/1"), message)
    }

    @MainActor
    func testRunnerInterceptsBetweenEntriesAndLetsFinalEntryTerminate() {
        let plan = BossCapturePlan(
            entries: [
                .init(output: "/tmp/one.png", arguments: []),
                .init(output: "/tmp/two.png", arguments: []),
                .init(output: "/tmp/three.png", arguments: []),
            ],
            timeout: 5
        )
        var dispatched: [String] = []
        var cleaned = 0
        var finishCode: Int32?
        let runner = BossCapturePlanRunner(
            plan: plan,
            hooks: BossCapturePlanRunner.Hooks(
                dispatch: { dispatched.append($0.output) },
                cleanup: { cleaned += 1 },
                finish: { finishCode = $0 },
                timeoutExit: { _ in XCTFail("unexpected timeout") }
            )
        )
        runner.start()

        XCTAssertTrue(runner.interceptTerminate())
        XCTAssertTrue(runner.interceptTerminate())
        // The last entry's own terminate request must be allowed through
        // rather than cancelled and re-issued from inside AppKit's delegate.
        XCTAssertFalse(runner.interceptTerminate())
        XCTAssertEqual(dispatched, ["/tmp/one.png", "/tmp/two.png", "/tmp/three.png"])
        XCTAssertEqual(cleaned, 2)
        XCTAssertNil(finishCode)
        XCTAssertFalse(runner.isActive)
    }

    @MainActor
    func testRunnerIgnoresCompletionAfterTimeout() {
        let timedOut = expectation(description: "capture watchdog fired")
        let plan = BossCapturePlan(
            entries: [.init(output: "/tmp/hang.png", arguments: [])],
            timeout: 0.05
        )
        var dispatched = 0
        var cleaned = 0
        var finishCode: Int32?
        let runner = BossCapturePlanRunner(
            plan: plan,
            hooks: BossCapturePlanRunner.Hooks(
                dispatch: { _ in dispatched += 1 },
                cleanup: { cleaned += 1 },
                finish: { finishCode = $0 },
                timeoutExit: { _ in timedOut.fulfill() }
            )
        )
        runner.start()
        wait(for: [timedOut], timeout: 2)

        // A hung capture can still invoke its completion callback later. It
        // must not advance the plan or turn the timeout into a success exit.
        runner.captureDidComplete()
        XCTAssertTrue(runner.interceptTerminate())
        XCTAssertEqual(dispatched, 1)
        XCTAssertEqual(cleaned, 0)
        XCTAssertNil(finishCode)
        XCTAssertFalse(runner.isActive)
    }

    private func writePlan(_ contents: String) throws -> String {
        let root = ProcessInfo.processInfo.environment["TEST_TMPDIR"]
            .map { URL(fileURLWithPath: $0, isDirectory: true) }
            ?? FileManager.default.temporaryDirectory
        let url = root.appendingPathComponent("capture-plan-\(UUID().uuidString).json")
        try contents.write(to: url, atomically: true, encoding: .utf8)
        addTeardownBlock {
            try? FileManager.default.removeItem(at: url)
        }
        return url.path
    }
}

private final class RunnerBox: @unchecked Sendable {
    var runner: BossCapturePlanRunner?
}

private final class MessageBox: @unchecked Sendable {
    private let lock = NSLock()
    private var message: String?

    func set(_ value: String) {
        lock.lock()
        defer { lock.unlock() }
        message = value
    }

    func get() -> String? {
        lock.lock()
        defer { lock.unlock() }
        return message
    }
}