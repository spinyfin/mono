import os
import XCTest
@testable import Boss
#if canImport(DiffViewer)
import DiffModel
#endif

@MainActor
final class PRFileContentsProviderTests: XCTestCase {
    private let url = "https://github.com/spinyfin/mono/pull/4984"

    func testSidesPolicyMatchesTheDesign() {
        XCTAssertEqual(modified().contentsRequestSides, "old")
        XCTAssertEqual(renamed().contentsRequestSides, "old")
        XCTAssertNil(added(patch: "@@ -0,0 +1 @@\n+new").contentsRequestSides)
        XCTAssertNil(deleted().contentsRequestSides)
        XCTAssertEqual(omitted("oversized").contentsRequestSides, "both")
        XCTAssertEqual(omitted("incomplete").contentsRequestSides, "both")
        XCTAssertNil(omitted("binary").contentsRequestSides)
        XCTAssertNil(omitted("no_text_patch").contentsRequestSides)
        XCTAssertTrue(omitted("oversized").canComputeDiff)
        XCTAssertFalse(omitted("binary").canComputeDiff)
    }

    func testWireContentsRoundTripAndMalformedPayload() throws {
        let payload: [String: Any] = [
            "pr_url": url, "base_sha": "base", "head_sha": "head", "path": "a.swift",
            "merge_base_sha": "merge",
            "old": ["type": "text", "text": "old\n"],
            "new": ["type": "missing", "reason": "absent"],
        ]
        let contents = try PRFileContents.decode(payload)
        XCTAssertEqual(contents.mergeBaseSha, "merge")
        XCTAssertEqual(contents.old, .text("old\n"))
        XCTAssertEqual(contents.new, .missing(reason: "absent"))
        XCTAssertEqual(contents.old?.data, Data("old\n".utf8))
        XCTAssertNil(contents.new?.data)
        XCTAssertThrowsError(try PRFileContents.decode(["pr_url": url]))
        XCTAssertThrowsError(try PRFileContents.decode([
            "pr_url": url, "base_sha": "b", "head_sha": "h", "path": "a",
            "old": ["type": "nope"],
        ]))
    }

    func testRetryableClassification() {
        #if canImport(DiffViewer)
        XCTAssertTrue(PRFileContentsProvider.isRetryable("GitHub traffic is paused"))
        XCTAssertTrue(PRFileContentsProvider.isRetryable("GitHub API rate limit exceeded"))
        XCTAssertTrue(PRFileContentsProvider.isRetryable("timed out"))
        XCTAssertTrue(PRFileContentsProvider.isRetryable("GitHub request failed while fetching PR diff: boom"))
        XCTAssertTrue(PRFileContentsProvider.isRetryable("not connected"))
        XCTAssertFalse(PRFileContentsProvider.isRetryable("PR file contents fetching is disabled (pr_file_contents_rpc is off)"))
        XCTAssertFalse(PRFileContentsProvider.isRetryable("File is not in a retained PR snapshot; reload the diff with get_pr_diff"))
        XCTAssertFalse(PRFileContentsProvider.isRetryable("GitHub authorization failed while fetching PR diff: nope"))
        XCTAssertFalse(PRFileContentsProvider.isRetryable("GitHub pull request not found: missing"))
        #endif
    }

    #if canImport(DiffViewer)
    func testRequestsOldSideOnlyAndSkipsAddsDeletes() async throws {
        let (provider, sent) = makeProvider()
        let snapshot = snapshot([modified(), added(patch: "@@ -0,0 +1 @@\n+new"), deleted(), renamed(),
                                 omitted("oversized"), omitted("binary")])
        let old = try await provider.contents(for: PRDiffDocumentAdapter.fileID(modified()), in: snapshot)
        XCTAssertEqual(old.old, Data("hello\n".utf8))
        XCTAssertNil(old.new)
        XCTAssertEqual(sent.value.map(\.sides), ["old"])
        XCTAssertEqual(sent.value.map(\.path), ["src/mod.swift"])

        await assertSkipped(provider, file: added(patch: "@@"), in: snapshot)
        await assertSkipped(provider, file: deleted(), in: snapshot)
        await assertSkipped(provider, file: omitted("binary"), in: snapshot)
        XCTAssertEqual(sent.value.count, 1)

        let both = try await provider.contents(for: PRDiffDocumentAdapter.fileID(omitted("oversized")), in: snapshot)
        XCTAssertEqual(sent.value.last?.sides, "both")
        XCTAssertEqual(both.old, Data("hello\n".utf8))
        XCTAssertEqual(both.new, Data("world\n".utf8))
        let renamedContents = try await provider.contents(for: PRDiffDocumentAdapter.fileID(renamed()), in: snapshot)
        XCTAssertEqual(sent.value.last?.path, "src/new.swift")
        XCTAssertEqual(sent.value.last?.sides, "old")
        XCTAssertEqual(renamedContents.old, Data("hello\n".utf8))
    }

    func testInFlightCapQueueAndFileListJump() async throws {
        let limits = PRFileContentsLimits(inFlight: 3, deadline: .seconds(5), maxAttempts: 1, backoff: .milliseconds(1))
        let provider = PRFileContentsProvider(limits: limits)
        let sent = LockBox<[PRFileContentsQuery]>([])
        let pending = LockBox<[String: PRFileContentsQuery]>([:])
        provider.send = { query, id in
            sent.withLock { $0.append(query) }
            pending.withLock { $0[id] = query }
            return id
        }
        let files = (0..<30).map { index in
            PRDiffFile(path: String(format: "f%02d.swift", index), additions: 1, deletions: 1, status: "modified",
                       omissionReason: nil, patch: "@@ -1 +1 @@\n-a\n+b", previousPath: nil)
        }
        let snapshot = snapshot(files)
        var tasks: [Task<DiffFileContents, Error>] = []
        for file in files.dropLast() {
            tasks.append(Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(file), in: snapshot) })
        }
        try await waitUntil { provider.pendingCount == 29 }
        XCTAssertEqual(provider.stats.peakInFlight, 3)
        XCTAssertEqual(provider.stats.requestCount, 3)
        tasks.append(Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(files[29]), in: snapshot) })
        try await waitUntil { provider.pendingCount == 30 }

        provider.prefer(PRDiffDocumentAdapter.fileID(files[29]))
        try await waitUntil { pending.withLock { !$0.isEmpty } }
        try await completeOne(provider, pending: pending)
        try await waitUntil { sent.withLock { $0.contains { $0.path == "f29.swift" } } }
        XCTAssertEqual(sent.value.last?.path, "f29.swift")
        XCTAssertEqual(provider.stats.peakInFlight, 3)
        XCTAssertLessThanOrEqual(provider.stats.peakInFlight, PRFileContentsLimits.production.inFlight)

        try await drain(provider, pending: pending, until: 30)
        for task in tasks {
            _ = try await task.value
        }
        XCTAssertEqual(provider.stats.requestCount, 30)
        XCTAssertEqual(provider.stats.peakInFlight, 3)
        XCTAssertEqual(provider.stats.exhaustedCount, 0)
    }

    func testMeasuredTrafficStaysWithinProductionLimits() async throws {
        let limits = PRFileContentsLimits(
            inFlight: PRFileContentsLimits.production.inFlight,
            deadline: .seconds(20), maxAttempts: 1, backoff: .milliseconds(1)
        )
        let provider = PRFileContentsProvider(limits: limits)
        let sent = LockBox<[PRFileContentsQuery]>([])
        let pending = LockBox<[String: PRFileContentsQuery]>([:])
        provider.send = { query, id in
            sent.withLock { $0.append(query) }
            pending.withLock { $0[id] = query }
            return id
        }
        let files = (0..<30).map { index in
            PRDiffFile(path: String(format: "f%02d.swift", index), additions: 1, deletions: 1, status: "modified",
                       omissionReason: nil, patch: "@@ -1 +1 @@\n-a\n+b", previousPath: nil)
        }
        let opened = snapshot(files)
        var tasks: [Task<DiffFileContents, Error>] = []
        for file in files.dropLast() {
            tasks.append(Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(file), in: opened) })
        }
        try await waitUntil { provider.pendingCount == 29 }
        XCTAssertEqual(provider.stats.peakInFlight, limits.inFlight, "cold open of 30 files")
        XCTAssertEqual(sent.value.count, limits.inFlight)
        tasks.append(Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(files[29]), in: opened) })
        try await waitUntil { provider.pendingCount == 30 }

        provider.prefer(PRDiffDocumentAdapter.fileID(files[20]))
        try await waitUntil { pending.withLock { !$0.isEmpty } }
        try await completeOne(provider, pending: pending)
        try await waitUntil { sent.withLock { $0.contains { $0.path == "f20.swift" } } }
        XCTAssertEqual(sent.value.last?.path, "f20.swift", "viewport-nearest file after scroll")
        XCTAssertEqual(provider.stats.peakInFlight, limits.inFlight)

        provider.prefer(PRDiffDocumentAdapter.fileID(files[29]))
        try await waitUntil { pending.withLock { !$0.isEmpty } }
        try await completeOne(provider, pending: pending)
        try await waitUntil { sent.withLock { $0.contains { $0.path == "f29.swift" } } }
        XCTAssertEqual(sent.value.last?.path, "f29.swift", "file-list jump")
        XCTAssertEqual(provider.stats.peakInFlight, limits.inFlight)

        try await drain(provider, pending: pending, until: 30)
        for task in tasks { _ = try await task.value }
        XCTAssertEqual(provider.stats.requestCount, 30)
        XCTAssertEqual(provider.stats.exhaustedCount, 0)

        provider.disconnect()
        let reconnect = self.snapshot(files, url: "https://github.com/spinyfin/mono/pull/1")
        provider.send = { query, id in
            sent.withLock { $0.append(query) }
            provider.receive(self.reply(path: query.path, old: "a\n"), requestID: id)
            return id
        }
        for file in files {
            _ = try await provider.contents(for: PRDiffDocumentAdapter.fileID(file), in: reconnect)
        }
        XCTAssertEqual(provider.stats.requestCount, 60)
        XCTAssertEqual(provider.stats.exhaustedCount, 0)
        XCTAssertEqual(provider.stats.peakInFlight, limits.inFlight, "reconnect of another 30-file snapshot")
        XCTAssertLessThanOrEqual(provider.stats.peakInFlight, PRFileContentsLimits.production.inFlight)
    }

    func testRetryableFailureTimesOutThenFallsBackSilently() async throws {
        let limits = PRFileContentsLimits(inFlight: 2, deadline: .seconds(5), maxAttempts: 3,
                                          backoff: .milliseconds(1))
        let provider = PRFileContentsProvider(limits: limits)
        let sent = LockBox<[String]>([])
        provider.send = { _, id in
            sent.withLock { $0.append(id) }
            return id
        }
        let snapshot = snapshot([modified()])
        let id = PRDiffDocumentAdapter.fileID(modified())
        let task = Task { try await provider.contents(for: id, in: snapshot) }
        try await waitUntil { sent.value.count == 1 }
        XCTAssertTrue(provider.fail("GitHub API rate limit exceeded while fetching PR diff: x",
                                    requestID: sent.value[0]))
        try await waitUntil { sent.value.count == 2 }
        XCTAssertTrue(provider.fail("GitHub API rate limit exceeded while fetching PR diff: x",
                                    requestID: sent.value[1]))
        try await waitUntil { sent.value.count == 3 }
        XCTAssertTrue(provider.fail("GitHub API rate limit exceeded while fetching PR diff: x",
                                    requestID: sent.value[2]))
        do {
            _ = try await task.value
            XCTFail("exhausted request must throw")
        } catch PRFileContentsFailure.exhausted {
            XCTAssertEqual(provider.stats.retryCount, 2)
            XCTAssertEqual(provider.stats.exhaustedCount, 1)
        }
        XCTAssertFalse(provider.fail("unrelated", requestID: "other"))
    }

    func testKillSwitchAndCancellationSkipTheEngine() async throws {
        let (provider, sent) = makeProvider(reply: false)
        let snapshot = snapshot([modified()])
        let id = PRDiffDocumentAdapter.fileID(modified())
        do {
            _ = try await provider.binding(snapshot, enabled: false).contents(for: id, needing: .old)
            XCTFail("disabled flag must skip")
        } catch PRFileContentsFailure.skipped {}
        XCTAssertTrue(sent.value.isEmpty)

        let task = Task { try await provider.contents(for: id, in: snapshot) }
        try await waitUntil { !sent.value.isEmpty }
        task.cancel()
        do {
            _ = try await task.value
            XCTFail("cancelled request must throw")
        } catch is CancellationError {
        } catch PRFileContentsFailure.cancelled {}
        XCTAssertEqual(provider.stats.exhaustedCount, 0)
    }

    func testTwoSnapshotsDoNotCancelEachOther() async throws {
        let provider = PRFileContentsProvider(limits: .init(
            inFlight: 6, deadline: .seconds(5), maxAttempts: 1, backoff: .milliseconds(1)
        ))
        let ids = LockBox<[String: String]>([:])
        provider.send = { query, id in
            ids.withLock { $0[query.prUrl] = id }
            return id
        }
        let first = snapshot([modified()])
        let second = snapshot([modified()], url: "https://github.com/spinyfin/mono/pull/1")
        let file = PRDiffDocumentAdapter.fileID(modified())
        let taskA = Task { try await provider.contents(for: file, in: first) }
        let taskB = Task { try await provider.contents(for: file, in: second) }
        try await waitUntil { ids.value.count == 2 }
        taskA.cancel()
        do {
            _ = try await taskA.value
        } catch is CancellationError {
        } catch PRFileContentsFailure.cancelled {}
        let remaining = try XCTUnwrap(ids.value[second.prUrl])
        provider.receive(reply(path: "src/mod.swift", old: "hello\n"), requestID: remaining)
        let contents = try await taskB.value
        XCTAssertEqual(contents.old, Data("hello\n".utf8))
        XCTAssertEqual(provider.stats.exhaustedCount, 0)
    }

    func testCorrelatedReplyDoesNotSurfaceAWorkError() async throws {
        let model = ChatViewModel(socketPath: "/tmp/contents-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        let snapshot = snapshot([modified()])
        let provider = model.prDiffs.contents
        let requestIDs = LockBox<[String]>([])
        provider.send = { _, id in
            requestIDs.withLock { $0.append(id) }
            return model.engine.sendGetPRFileContents(
                PRFileContentsQuery(prUrl: self.url, baseSha: "base", headSha: "head",
                                    path: "src/mod.swift", sides: "old"),
                requestID: id
            )
        }
        let task = Task {
            try await provider.contents(for: PRDiffDocumentAdapter.fileID(modified()), in: snapshot)
        }
        try await waitUntil { !requestIDs.value.isEmpty }
        let id = try XCTUnwrap(requestIDs.value.last)
        let bytes = try JSONSerialization.data(withJSONObject: [
            "request_id": id,
            "payload": [
                "type": "pr_file_contents_result",
                "contents": [
                    "pr_url": url, "base_sha": "base", "head_sha": "head", "path": "src/mod.swift",
                    "old": ["type": "text", "text": "from-wire\n"],
                ],
            ],
        ])
        model.engine.consumeLineForTesting(String(decoding: bytes, as: UTF8.self))
        let received = try await task.value
        XCTAssertEqual(received.old, Data("from-wire\n".utf8))
        XCTAssertNil(model.workErrorMessage)

        let failTask = Task {
            try await provider.contents(for: PRDiffDocumentAdapter.fileID(modified()), in: snapshot)
        }
        try await waitUntil { requestIDs.value.count >= 2 }
        let failID = try XCTUnwrap(requestIDs.value.last)
        let failBytes = try JSONSerialization.data(withJSONObject: [
            "request_id": failID,
            "payload": [
                "type": "work_error",
                "message": "PR file contents fetching is disabled (pr_file_contents_rpc is off)",
            ],
        ])
        model.engine.consumeLineForTesting(String(decoding: failBytes, as: UTF8.self))
        do {
            _ = try await failTask.value
            XCTFail("kill-switch contents must throw")
        } catch PRFileContentsFailure.exhausted {
        } catch PRFileContentsFailure.skipped {}
        XCTAssertNil(model.workErrorMessage)

        let unrelated = try JSONSerialization.data(withJSONObject: [
            "request_id": UUID().uuidString,
            "payload": ["type": "work_error", "message": "GitHub traffic is paused"],
        ])
        model.engine.consumeLineForTesting(String(decoding: unrelated, as: UTF8.self))
        let deadline = Date().addingTimeInterval(2)
        while model.workErrorMessage == nil, Date() < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(model.workErrorMessage, "GitHub traffic is paused")
    }

    private func makeProvider(reply: Bool = true) -> (PRFileContentsProvider, LockBox<[PRFileContentsQuery]>) {
        let provider = PRFileContentsProvider(limits: .init(
            inFlight: 6, deadline: .seconds(2), maxAttempts: 2, backoff: .milliseconds(1)
        ))
        let sent = LockBox<[PRFileContentsQuery]>([])
        provider.send = { query, id in
            sent.withLock { $0.append(query) }
            if reply {
                let both = query.sides == "both"
                provider.receive(
                    self.reply(path: query.path, old: "hello\n", new: both ? "world\n" : nil),
                    requestID: id
                )
            }
            return id
        }
        return (provider, sent)
    }

    private func snapshot(_ files: [PRDiffFile], url: String? = nil) -> PRDiffSnapshot {
        PRDiffSnapshot(prUrl: url ?? self.url, baseSha: "base", headSha: "head",
                       fetchedAt: "2026-12-19T00:00:00Z", files: files)
    }

    private func reply(path: String, old: String, new: String? = nil) -> PRFileContents {
        PRFileContents(prUrl: url, baseSha: "base", headSha: "head", path: path, mergeBaseSha: "merge",
                       old: .text(old), new: new.map { .text($0) })
    }

    private func waitUntil(_ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line) async throws {
        let deadline = Date().addingTimeInterval(5)
        while !condition(), Date() < deadline { try await Task.sleep(for: .milliseconds(10)) }
        if !condition() {
            XCTFail("condition did not settle", file: file, line: line)
            throw NSError(domain: "PRFileContentsProviderTests", code: 1)
        }
    }

    private func completeOne(_ provider: PRFileContentsProvider,
                             pending: LockBox<[String: PRFileContentsQuery]>) async throws {
        let first = try XCTUnwrap(pending.withLock { state -> (String, PRFileContentsQuery)? in
            guard let first = state.first else { return nil }
            state.removeValue(forKey: first.key)
            return (first.key, first.value)
        })
        provider.receive(reply(path: first.1.path, old: "a\n"), requestID: first.0)
    }

    private func drain(_ provider: PRFileContentsProvider,
                       pending: LockBox<[String: PRFileContentsQuery]>,
                       until count: Int) async throws {
        while provider.stats.requestCount < count || pending.withLock({ !$0.isEmpty }) {
            let batch = pending.withLock { state -> [String: PRFileContentsQuery] in
                let batch = state
                state.removeAll()
                return batch
            }
            if batch.isEmpty {
                try await waitUntil {
                    pending.withLock({ !$0.isEmpty }) || provider.stats.requestCount >= count
                }
                continue
            }
            for (id, query) in batch {
                provider.receive(reply(path: query.path, old: "a\n"), requestID: id)
            }
        }
    }

    private func assertSkipped(_ provider: PRFileContentsProvider, file: PRDiffFile,
                               in snapshot: PRDiffSnapshot) async {
        do {
            _ = try await provider.contents(for: PRDiffDocumentAdapter.fileID(file), in: snapshot)
            XCTFail("\(file.path) must skip the engine")
        } catch PRFileContentsFailure.skipped {} catch {
            XCTFail("\(file.path) skipped with \(error)")
        }
    }
    #endif

    private func modified() -> PRDiffFile {
        PRDiffFile(path: "src/mod.swift", additions: 1, deletions: 1, status: "modified",
                   omissionReason: nil, patch: "@@ -1 +1 @@\n-a\n+b", previousPath: nil)
    }

    private func renamed() -> PRDiffFile {
        PRDiffFile(path: "src/new.swift", additions: 1, deletions: 1, status: "renamed",
                   omissionReason: nil, patch: "@@ -1 +1 @@\n-a\n+b", previousPath: "src/old.swift")
    }

    private func added(patch: String?) -> PRDiffFile {
        PRDiffFile(path: "src/add.swift", additions: 1, deletions: 0, status: "added",
                   omissionReason: nil, patch: patch, previousPath: nil)
    }

    private func deleted() -> PRDiffFile {
        PRDiffFile(path: "src/gone.swift", additions: 0, deletions: 1, status: "removed",
                   omissionReason: nil, patch: "@@ -1 +0,0 @@\n-old", previousPath: nil)
    }

    private func omitted(_ reason: String) -> PRDiffFile {
        PRDiffFile(path: "src/\(reason).txt", additions: 10, deletions: 2, status: "modified",
                   omissionReason: reason, patch: nil, previousPath: nil)
    }
}

private final class LockBox<Value>: @unchecked Sendable {
    private let lock: OSAllocatedUnfairLock<Value>
    init(_ value: Value) { lock = OSAllocatedUnfairLock(initialState: value) }
    var value: Value {
        get { lock.withLock { $0 } }
        set { lock.withLock { $0 = newValue } }
    }
    @discardableResult
    func withLock<R>(_ body: (inout Value) -> R) -> R {
        lock.withLock { body(&$0) }
    }
}
