import UpdateCore
import XCTest
@testable import Boss

@MainActor
final class OperatorAppUpdateDriverTests: XCTestCase {
    private var driver: OperatorAppUpdateDriver { OperatorAppUpdateDriver.shared }

    override func tearDown() async throws {
        driver.resetForTesting()
        try await super.tearDown()
    }

    func testSheetOpenAndHelperNotArmedLeavesAppRunningAndKeepsDrafts() async {
        let model = UpdateModel.preview(update: Self.available, downloadState: .idle)
        model.showUpdateSheet = true
        let composer = CoordinatorChatDraft()
        composer.text = "unsent composer text"
        var ideaFlushed = false
        var exited = false
        driver.attachForTesting(updateModel: model, composerDraft: composer)
        driver.checkResultOverride = .available(Self.available)
        driver.applySwapOverride = { .helperNotArmed }
        driver.flushIdeaDraftsOverride = { ideaFlushed = true }
        driver.exitProcess = { exited = true }

        var replies: [EngineAppUpdatePhase] = []
        driver.handle(op: .start) { replies.append($0.status) }
        await driver.waitForWorkForTesting()

        XCTAssertFalse(exited, "must not exit(0) when the relaunch helper cannot be armed")
        XCTAssertEqual(composer.text, "unsent composer text")
        XCTAssertTrue(ideaFlushed)
        XCTAssertTrue(model.showUpdateSheet, "operator update must not dismiss an attached sheet")
        XCTAssertEqual(driver.latest.status, .failed)
        XCTAssertEqual(replies.first, .checking)
    }

    func testSecondStartJoinsInFlightUpdate() async {
        let model = UpdateModel.preview(update: Self.available, downloadState: .idle)
        let composer = CoordinatorChatDraft()
        driver.attachForTesting(updateModel: model, composerDraft: composer)
        driver.checkResultOverride = .available(Self.available)
        driver.applySwapOverride = { .helperNotArmed }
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
        let model = UpdateModel.preview(update: Self.available, downloadState: .idle)
        let composer = CoordinatorChatDraft()
        var swapped = false
        var exited = false
        driver.attachForTesting(updateModel: model, composerDraft: composer)
        driver.checkResultOverride = .available(Self.available)
        driver.applySwapOverride = {
            swapped = true
            return .armed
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
        let model = UpdateModel.preview(update: Self.available, downloadState: .idle)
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
        let model = UpdateModel.preview(update: Self.available, downloadState: .idle)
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
        driver.applySwapOverride = { .armed }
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

    private static let available = AvailableUpdate(
        tagName: "boss-v1.0.99",
        version: VersionTuple(major: 1, minor: 0, patch: 99),
        assetURL: URL(string: "https://example.invalid/Boss-1.0.99.zip")!,
        assetSize: 1,
        releaseNotes: "test"
    )
}
