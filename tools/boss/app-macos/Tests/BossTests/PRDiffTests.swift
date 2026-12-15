import XCTest
@testable import Boss

@MainActor
final class PRDiffTests: XCTestCase {
    private let url = "https://github.com/spinyfin/mono/pull/4929"

    private func snapshot(url: String? = nil, head: String = "abc1234") throws -> PRDiffSnapshot {
        try PRDiffSnapshot.decode([
            "pr_url": url ?? self.url, "base_sha": "1234567", "head_sha": head,
            "fetched_at": "2026-12-14T20:00:00Z",
            "files": [["path": "src/new.swift", "previous_path": "src/old.swift",
                       "status": "renamed", "additions": 1, "deletions": 1,
                       "patch": "@@ -1 +1 @@\n-old\n+new"]],
        ])
    }

    func testWireReplyAndMalformedPayloadReachTheRequestingReader() async throws {
        let model = ChatViewModel(socketPath: "/tmp/diff-wire-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        let reader = model.prDiffs.reader(for: url)
        reader.load(refresh: false, send: model.engine.sendGetPRDiff)
        let firstID = try XCTUnwrap(reader.requestID)
        let payload: [String: Any] = ["type": "pr_diff_result", "diff": [
            "pr_url": url, "base_sha": "base", "head_sha": "head",
            "fetched_at": "2026-12-14T20:00:00Z", "files": [],
        ]]
        let bytes = try JSONSerialization.data(withJSONObject: ["request_id": firstID, "payload": payload])
        model.engine.consumeLineForTesting(String(decoding: bytes, as: UTF8.self))
        let deadline = Date().addingTimeInterval(5)
        while reader.state == .loading, Date() < deadline { try await Task.sleep(for: .milliseconds(10)) }
        guard case .loaded(let diff) = reader.state else { return XCTFail("Wire reply did not reach reader") }
        XCTAssertTrue(diff.files.isEmpty)
        reader.load(refresh: true, send: model.engine.sendGetPRDiff)
        let secondID = try XCTUnwrap(reader.requestID)
        let malformed = try JSONSerialization.data(withJSONObject: [
            "request_id": secondID, "payload": ["type": "pr_diff_result", "diff": [:]],
        ])
        model.engine.consumeLineForTesting(String(decoding: malformed, as: UTF8.self))
        let errorDeadline = Date().addingTimeInterval(5)
        while reader.state == .loading, Date() < errorDeadline { try await Task.sleep(for: .milliseconds(10)) }
        guard case .failed(let message) = reader.state else { return XCTFail("Malformed reply did not fail") }
        XCTAssertTrue(message.contains("invalid diff"))
    }

    func testDecodePreservesPatchRenameAndOmission() throws {
        let diff = try snapshot()
        XCTAssertEqual(diff.files.first?.previousPath, "src/old.swift")
        XCTAssertEqual(diff.files.first?.patch, "@@ -1 +1 @@\n-old\n+new")
        let omitted = try PRDiffSnapshot.decode([
            "pr_url": url, "base_sha": "base", "head_sha": "head", "fetched_at": "now",
            "files": [["path": "large", "status": "added", "additions": 100, "deletions": 0,
                       "omission_reason": "oversized"]],
        ])
        XCTAssertNil(omitted.files.first?.patch)
        XCTAssertTrue(try XCTUnwrap(omitted.files.first).placeholder.contains("too large"))
        XCTAssertThrowsError(try PRDiffSnapshot.decode(["files": []]))
    }

    func testReadersShareCanonicalPRIdentityAndReleaseContent() {
        let store = PRDiffStore()
        var reader: PRDiffReader? = store.reader(for: url)
        weak let weakReader = reader
        XCTAssertTrue(reader === store.reader(for: "https://github.com/SPINYFIN/Mono/pull/04929?tab=files"))
        XCTAssertFalse(reader === store.reader(for: "https://github.com/spinyfin/mono/pull/4930"))
        reader = nil
        XCTAssertNil(weakReader)
    }

    func testReopeningChecksEngineCacheAndRefreshIsExplicit() throws {
        let reader = PRDiffReader(url: url)
        var requests: [Bool] = []
        let send: (String, Bool) -> String? = { _, refresh in
            requests.append(refresh)
            return "request-\(requests.count)"
        }
        reader.load(refresh: false, send: send)
        reader.load(refresh: false, send: send)
        XCTAssertEqual(requests, [false])
        reader.receive(try snapshot(), requestID: "request-1")
        reader.load(refresh: false, send: send)
        reader.receive(try snapshot(head: "new-head"), requestID: "request-2")
        XCTAssertEqual(reader.state, .loaded(try snapshot(head: "new-head")))
        reader.load(refresh: true, send: send)
        XCTAssertEqual(requests, [false, false, true])
        reader.fail("Rate limit reached", requestID: "request-3")
        XCTAssertEqual(reader.state, .failed("Rate limit reached"))
    }

    func testStaleRepliesAndUnrelatedErrorsDoNotReplaceNewRequest() throws {
        let store = PRDiffStore()
        let reader = store.reader(for: url)
        reader.load(refresh: false) { _, _ in "first" }
        XCTAssertFalse(store.fail(message: "unrelated", requestID: "other"))
        store.disconnect()
        reader.load(refresh: true) { _, _ in "second" }
        store.receive(try snapshot(), requestID: "first")
        XCTAssertEqual(reader.state, .loading)
        store.receive(try snapshot(), requestID: "second")
        XCTAssertEqual(reader.state, .loaded(try snapshot()))
    }

    func testMismatchedPRAndUnsentRequestsFailVisibly() throws {
        let reader = PRDiffReader(url: url)
        reader.load(refresh: false) { _, _ in nil }
        guard case .failed = reader.state else { return XCTFail("Unsent request must fail") }
        reader.load(refresh: true) { _, _ in "sent" }
        reader.receive(try snapshot(url: "https://github.com/spinyfin/mono/pull/4930"), requestID: "sent")
        guard case .failed = reader.state else { return XCTFail("Wrong PR must fail") }
    }
}
