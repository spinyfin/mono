import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatDraftStoreTests: XCTestCase {
    /// Under `bazel test` only `TEST_TMPDIR` is writable (the sandbox denies
    /// `FileManager.temporaryDirectory`).
    private func withScratchFile(_ body: (URL) -> Void) {
        let dir = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"]
                ?? NSTemporaryDirectory(),
            isDirectory: true
        )
        .appendingPathComponent("CoordinatorChatDraftStoreTests-\(UUID().uuidString)")
        let file = dir.appendingPathComponent("coordinator-chat-draft.json")
        defer { try? FileManager.default.removeItem(at: dir) }
        body(file)
    }

    func testSaveRestoreAndConsume() {
        withScratchFile { file in
            CoordinatorChatDraftStore.save(text: "  hello draft  ", to: file)
            let draft = CoordinatorChatDraft()
            XCTAssertEqual(CoordinatorChatDraftStore.restore(into: draft, from: file), "hello draft")
            XCTAssertEqual(draft.text, "hello draft")
            XCTAssertNil(CoordinatorChatDraftStore.restore(into: CoordinatorChatDraft(), from: file))
        }
    }

    func testEmptyTextRemovesFile() {
        withScratchFile { file in
            CoordinatorChatDraftStore.save(text: "keep", to: file)
            XCTAssertTrue(FileManager.default.fileExists(atPath: file.path))
            CoordinatorChatDraftStore.save(text: "   ", to: file)
            XCTAssertFalse(FileManager.default.fileExists(atPath: file.path))
        }
    }

    func testDoesNotOverwriteExistingComposerText() {
        withScratchFile { file in
            CoordinatorChatDraftStore.save(text: "saved", to: file)
            let draft = CoordinatorChatDraft()
            draft.text = "already typing"
            XCTAssertEqual(CoordinatorChatDraftStore.restore(into: draft, from: file), "saved")
            XCTAssertEqual(draft.text, "already typing")
        }
    }

    func testIsolatedSocketUsesSiblingFile() {
        let url = CoordinatorChatDraftStore.fileURL(
            environment: ["BOSS_SOCKET_PATH": "/tmp/boss-shot-test.sock"],
            isIsolated: true
        )
        XCTAssertEqual(url.path, "/tmp/coordinator-chat-draft.json")
    }
}
