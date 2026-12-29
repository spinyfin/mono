import UpdateCore
import XCTest
@testable import Boss

@MainActor
final class OperatorAppUpdateDriverTests: XCTestCase {
    private var driver: OperatorAppUpdateDriver { OperatorAppUpdateDriver.shared }
    /// The driver holds the model weakly, so the test case keeps it alive.
    private lazy var sharedModel = Self.model()

    override func tearDown() async throws {
        driver.resetForTesting()
        try await super.tearDown()
    }

    func testSheetOpenAndHelperNotArmedLeavesAppRunningAndKeepsDrafts() async {
        let model = Self.model()
        model.showUpdateSheet = true
        let composer = CoordinatorChatDraft()
        composer.text = "unsent composer text"
        var ideaFlushed = false
        var exited = false
        driver.attachForTesting(updateModel: model, composerDraft: composer)
        driver.checkResultOverride = .available(Self.available)
        driver.applySwapOverride = { _ in .helperNotArmed }
        driver.flushIdeaDraftsOverride = { ideaFlushed = true }
        driver.exitProcess = { exited = true }

        var replies: [EngineAppUpdatePhase] = []
        driver.handle(op: .start) { replies.append($0.status) }
        await driver.waitForWorkForTesting()

        XCTAssertFalse(exited, "must not exit(0) when the relaunch helper cannot be armed")
        XCTAssertEqual(composer.text, "unsent composer text")
        XCTAssertTrue(ideaFlushed)
        XCTAssertTrue(model.showUpdateSheet, "a requested update must not dismiss an attached sheet")
        XCTAssertEqual(driver.latest.status, .failed)
        XCTAssertEqual(driver.latest.reason?.contains("1.0.99 is installed on disk"), true)
        XCTAssertEqual(driver.latest.reason?.contains("next quit and reopened"), true)
        XCTAssertEqual(replies.first, .checking)
    }

    func testAttachingChatRestoresTheSavedComposerTextOnce() {
        let file = Self.temporaryDirectory()
            .appendingPathComponent("attach-\(UUID().uuidString)")
            .appendingPathComponent("coordinator-chat-draft.json")
        XCTAssertTrue(CoordinatorChatDraftStore.save(text: "carried over", to: file))
        driver.draftFileURL = file
        let chat = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")

        driver.attach(chat: chat)

        XCTAssertEqual(chat.coordinatorChat.composerDraft.text, "carried over")
        XCTAssertFalse(FileManager.default.fileExists(atPath: file.path))
    }

    func testSecondStartJoinsInFlightUpdate() async {
        let model = Self.model()
        let composer = CoordinatorChatDraft()
        driver.attachForTesting(updateModel: model, composerDraft: composer)
        driver.checkResultOverride = .available(Self.available)
        driver.applySwapOverride = { _ in .helperNotArmed }
        driver.exitProcess = {}

        var first: EngineAppUpdateSnapshot?
        driver.handle(op: .start) { first = $0 }
        var second: EngineAppUpdateSnapshot?
        driver.handle(op: .start) { second = $0 }
        XCTAssertEqual(first?.status, .checking)
        XCTAssertEqual(second?.status, .checking, "second start joins the in-flight update")
        await driver.waitForWorkForTesting()
    }

    func testCheckOnlyDoesNotSwap() async {
        let model = Self.model()
        let composer = CoordinatorChatDraft()
        var swapped = false
        var exited = false
        driver.attachForTesting(updateModel: model, composerDraft: composer)
        driver.checkResultOverride = .available(Self.available)
        driver.applySwapOverride = { _ in
            swapped = true
            return .armed(attempt: "att_plan")
        }
        driver.exitProcess = { exited = true }

        driver.handle(op: .check) { _ in }
        await driver.waitForWorkForTesting()

        XCTAssertFalse(swapped)
        XCTAssertFalse(exited)
        XCTAssertEqual(driver.latest.status, .available)
        XCTAssertEqual(driver.latest.to, "1.0.99")
    }

    func testUpToDateDoesNotRestart() async {
        let model = Self.model()
        let composer = CoordinatorChatDraft()
        var exited = false
        driver.attachForTesting(updateModel: model, composerDraft: composer)
        driver.checkResultOverride = .upToDate
        driver.exitProcess = { exited = true }

        driver.handle(op: .start) { _ in }
        await driver.waitForWorkForTesting()

        XCTAssertFalse(exited)
        XCTAssertEqual(driver.latest.status, .upToDate)
    }

    func testArmedSwapPersistsComposerAndExits() async {
        let model = Self.model()
        let composer = CoordinatorChatDraft()
        composer.text = "keep this"
        let dir = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"]
                ?? NSTemporaryDirectory(),
            isDirectory: true
        )
        .appendingPathComponent("OperatorAppUpdateDriverTests-\(UUID().uuidString)")
        let file = dir.appendingPathComponent("coordinator-chat-draft.json")
        var exited = false
        driver.attachForTesting(updateModel: model, composerDraft: composer)
        driver.draftFileURL = file
        driver.checkResultOverride = .available(Self.available)
        driver.applySwapOverride = { _ in .armed(attempt: "att_plan") }
        driver.exitProcess = { exited = true }

        driver.handle(op: .start) { _ in }
        await driver.waitForWorkForTesting()

        XCTAssertTrue(exited)
        XCTAssertEqual(driver.latest.status, .restarting)
        let restored = CoordinatorChatDraft()
        XCTAssertEqual(CoordinatorChatDraftStore.restore(into: restored, from: file), "keep this")
        XCTAssertEqual(restored.text, "keep this")
        try? FileManager.default.removeItem(at: dir)
    }

    func testStartDuringCheckInstallsExactlyOnce() async {
        let composer = CoordinatorChatDraft()
        var stageCount = 0
        var exitCount = 0
        var release: CheckedContinuation<Void, Never>?
        driver.attachForTesting(updateModel: sharedModel, composerDraft: composer)
        driver.checkResultOverride = .available(Self.available)
        driver.beforeCheckForTesting = { await withCheckedContinuation { release = $0 } }
        driver.stageOverride = {
            stageCount += 1
            return .readyToInstall(version: Self.available.version)
        }
        driver.applySwapOverride = { _ in .armed(attempt: "att_plan") }
        driver.exitProcess = { exitCount += 1 }

        driver.handle(op: .check) { _ in }
        while release == nil { await Task.yield() }
        driver.handle(op: .start) { _ in }
        driver.handle(op: .start) { _ in }
        release?.resume()
        await driver.waitForWorkForTesting()

        XCTAssertEqual(stageCount, 1)
        XCTAssertEqual(exitCount, 1)
    }

    func testCancelledOrSupersededDownloadDoesNotSwap() async {
        let newer = VersionTuple(major: 1, minor: 0, patch: 100)
        let states: [UpdateDownloadState] = [
            .idle,
            .downloading(version: newer, progress: .indeterminate),
            .readyToInstall(version: newer),
        ]
        for state in states {
            var swapped = false
            driver.attachForTesting(updateModel: sharedModel, composerDraft: CoordinatorChatDraft())
            driver.checkResultOverride = .available(Self.available)
            driver.stageOverride = { state }
            driver.applySwapOverride = { _ in
                swapped = true
                return .armed(attempt: "att_plan")
            }
            driver.exitProcess = {}

            driver.handle(op: .start) { _ in }
            await driver.waitForWorkForTesting()

            XCTAssertFalse(swapped, "\(state)")
            XCTAssertEqual(driver.latest.status, .failed, "\(state)")
            XCTAssertEqual(driver.latest.reason?.contains("1.0.99"), true, "\(state)")
            driver.resetForTesting()
        }
    }

    func testUnsavableDraftKeepsTheAppRunning() async throws {
        let composer = CoordinatorChatDraft()
        composer.text = "do not lose me"
        var swapped = false
        var exited = false
        driver.attachForTesting(updateModel: sharedModel, composerDraft: composer)
        // A regular file where the draft's directory should be.
        let blocker = Self.temporaryDirectory().appendingPathComponent("blocker-\(UUID().uuidString)")
        try Data().write(to: blocker)
        driver.draftFileURL = blocker.appendingPathComponent("coordinator-chat-draft.json")
        driver.checkResultOverride = .available(Self.available)
        driver.applySwapOverride = { _ in
            swapped = true
            return .armed(attempt: "att_plan")
        }
        driver.exitProcess = { exited = true }

        driver.handle(op: .start) { _ in }
        await driver.waitForWorkForTesting()

        XCTAssertFalse(swapped, "the helper must not be left waiting")
        XCTAssertFalse(exited)
        XCTAssertEqual(composer.text, "do not lose me")
        XCTAssertEqual(driver.latest.status, .failed)
        XCTAssertEqual(driver.latest.reason?.contains("composer"), true)
        try? FileManager.default.removeItem(at: blocker)
    }

    func testUnwritableInstallIsRefusedBeforeStaging() async {
        var staged = false
        driver.attachForTesting(updateModel: sharedModel, composerDraft: CoordinatorChatDraft())
        driver.installLocation = { ("/Applications/Boss.app", false) }
        driver.checkResultOverride = .available(Self.available)
        driver.stageOverride = {
            staged = true
            return .idle
        }

        driver.handle(op: .start) { _ in }
        await driver.waitForWorkForTesting()

        XCTAssertFalse(staged)
        XCTAssertEqual(driver.latest.status, .refused)
        XCTAssertEqual(driver.latest.reason?.contains("/Applications/Boss.app"), true)
    }

    func testRelaunchedAppReportsTheInstallItCameFrom() throws {
        // `preview` runs as 1.0.0, so a record targeting it is a successful
        // relaunch and one targeting 1.0.99 is a restored old version.
        let rollback = RollbackRecord(
            version: "1.0.99", restoredVersion: "1.0.0", reason: .processExited, detail: "",
            attemptID: "att_plan", recordedAt: "")
        let cases: [(to: String, record: RollbackRecord?, status: EngineAppUpdatePhase)] = [
            ("1.0.0", nil, .upToDate),
            ("1.0.99", rollback, .rolledBack),
            ("1.0.99", nil, .failed),
        ]
        for testCase in cases {
            driver.attachForTesting(updateModel: sharedModel, composerDraft: CoordinatorChatDraft())
            let record = OperatorUpdateRecord(
                attempt: "att_plan", from: "0.9.0", to: testCase.to,
                savedAt: Date().timeIntervalSince1970)
            let draft = try XCTUnwrap(driver.draftFileURL)
            try record.save(to: draft.deletingLastPathComponent().appendingPathComponent("operator-update.json"))
            driver.rollbackLookupOverride = { _ in testCase.record }

            var reply: EngineAppUpdateSnapshot?
            driver.handle(op: .status) { reply = $0 }

            XCTAssertEqual(reply?.status, testCase.status)
            XCTAssertEqual(reply?.from, "0.9.0")
            XCTAssertEqual(reply?.to, testCase.to)
            XCTAssertEqual(reply?.attempt, "att_plan")
            XCTAssertEqual(reply?.appVersion, "1.0.0")
            if let expected = testCase.record {
                XCTAssertEqual(reply?.reason, expected.noticeText)
            }
            driver.resetForTesting()
        }
    }

    private static func model() -> UpdateModel {
        UpdateModel.preview(update: available, downloadState: .readyToInstall(version: available.version))
    }

    private static func temporaryDirectory() -> URL {
        URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true)
    }

    private static let available = AvailableUpdate(
        tagName: "boss-v1.0.99",
        version: VersionTuple(major: 1, minor: 0, patch: 99),
        assetURL: URL(string: "https://example.invalid/Boss-1.0.99.zip")!,
        assetSize: 1,
        releaseNotes: "test"
    )
}
