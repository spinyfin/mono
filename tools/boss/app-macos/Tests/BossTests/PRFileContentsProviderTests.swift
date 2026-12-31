import os
import XCTest
@testable import Boss
#if canImport(DiffViewer)
import AppKit
import DiffModel
import SwiftUI
import DiffViewer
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
        XCTAssertTrue(PRFileContentsProvider.isRetryable("engine busy, retry: read admission queue full"))
        XCTAssertTrue(PRFileContentsProvider.isRetryable("engine busy, retry: read admission deadline expired"))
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

    func testHiddenLinesOpenOnAModifiedNotesFile() async throws {
        let oldLines = (1...40).map { "note \($0)" }
        let oldText = oldLines.joined(separator: "\n") + "\n"
        let patch = """
        @@ -9,7 +9,7 @@
         note 9
         note 10
         note 11
        -note 12
        +changed
         note 13
         note 14
         note 15
        """
        let file = PRDiffFile(path: "notes.txt", additions: 1, deletions: 1, status: "modified",
                              omissionReason: nil, patch: patch, previousPath: nil)
        let diff = snapshot([file])
        let provider = PRFileContentsProvider(limits: .init(
            inFlight: 6, deadline: .seconds(5), maxAttempts: 1, backoff: .milliseconds(1)
        ))
        var requestedSides: [String] = []
        provider.send = { query, id in
            requestedSides.append(query.sides)
            provider.receive(
                PRFileContents(prUrl: diff.prUrl, baseSha: diff.baseSha, headSha: diff.headSha,
                               path: query.path, mergeBaseSha: "merge",
                               old: .text(oldText), new: .missing(reason: "unneeded")),
                requestID: id
            )
            return id
        }
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 760),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(rootView:
            PRDiffContent(url: diff.prUrl, state: .loaded(diff), nativeViewerEnabled: true,
                          contents: provider, refresh: {}))
        window.contentView?.layoutSubtreeIfNeeded()
        defer {
            window.contentView = nil
            window.close()
        }
        try await waitUntil {
            self.spokenTexts(in: window).contains {
                $0.contains("unchanged") && $0.contains("hidden") && !$0.contains("loading")
            }
        }
        XCTAssertEqual(requestedSides, ["old"])
        let pressed = AccessibilityTestHelpers.withAccessibilityTree {
            guard let root = window.contentView,
                  let gap = AccessibilityTestHelpers.findFirst(in: root, matching: {
                      let label = AccessibilityTestHelpers.label(of: $0) ?? ""
                      return label.contains("hidden") && !label.contains("loading")
                  }) else { return false }
            return AccessibilityTestHelpers.performPress(gap)
        }
        XCTAssertTrue(pressed, "Could not press the hidden-lines control")
        try await waitUntil {
            let texts = self.spokenTexts(in: window)
            return texts.contains { $0.contains("Line 1,") && $0.contains("note 1") }
                && texts.contains { $0.contains("Line 8,") && $0.contains("note 8") }
        }
    }

    /// Gap rows speak through `accessibilityLabel`; source rows through `accessibilityValue`.
    private func spokenTexts(in window: NSWindow) -> [String] {
        AccessibilityTestHelpers.withAccessibilityTree {
            guard let root = window.contentView else { return [] }
            var texts: [String] = []
            var stack: [NSObject] = [root]
            while let node = stack.popLast() {
                if let label = AccessibilityTestHelpers.label(of: node), !label.isEmpty {
                    texts.append(label)
                }
                if let value = AccessibilityTestHelpers.value(of: node) as? String, !value.isEmpty {
                    texts.append(value)
                }
                for child in AccessibilityTestHelpers.children(of: node) {
                    if let object = child as? NSObject { stack.append(object) }
                }
            }
            return texts
        }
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

        provider.prefer([PRDiffDocumentAdapter.fileID(files[29])], in: snapshot)
        try await waitUntil { pending.withLock { !$0.isEmpty } }
        try await completeOne(provider, pending: pending)
        try await waitUntil { sent.withLock { $0.contains { $0.path == "f29.swift" } } }
        XCTAssertEqual(sent.value.last?.path, "f29.swift")
        XCTAssertEqual(provider.stats.peakInFlight, 3)
        XCTAssertLessThanOrEqual(provider.stats.peakInFlight, PRFileContentsLimits.production.inFlight)

        provider.prefer(files.map { PRDiffDocumentAdapter.fileID($0) }, in: snapshot)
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

        provider.prefer([PRDiffDocumentAdapter.fileID(files[20])], in: opened)
        try await waitUntil { pending.withLock { !$0.isEmpty } }
        try await completeOne(provider, pending: pending)
        try await waitUntil { sent.withLock { $0.contains { $0.path == "f20.swift" } } }
        XCTAssertEqual(sent.value.last?.path, "f20.swift", "viewport-nearest file after scroll")
        XCTAssertEqual(provider.stats.peakInFlight, limits.inFlight)

        provider.prefer([PRDiffDocumentAdapter.fileID(files[29])], in: opened)
        try await waitUntil { pending.withLock { !$0.isEmpty } }
        try await completeOne(provider, pending: pending)
        try await waitUntil { sent.withLock { $0.contains { $0.path == "f29.swift" } } }
        XCTAssertEqual(sent.value.last?.path, "f29.swift", "file-list jump")
        XCTAssertEqual(provider.stats.peakInFlight, limits.inFlight)

        provider.prefer(files.map { PRDiffDocumentAdapter.fileID($0) }, in: opened)
        try await drain(provider, pending: pending, until: 30)
        for task in tasks { _ = try await task.value }
        XCTAssertEqual(provider.stats.requestCount, 30)
        XCTAssertEqual(provider.stats.exhaustedCount, 0)

        provider.disconnect()
        provider.resume()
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

    func testLateWorkErrorAfterCancelTimeoutAndRetryDoesNotSurfaceABanner() async throws {
        let model = ChatViewModel(socketPath: "/tmp/contents-late-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        model.executionsInFlightTaskIDs = ["task_viewer"]
        let snapshot = snapshot([modified()])
        let id = PRDiffDocumentAdapter.fileID(modified())
        let provider = model.prDiffs.contents
        let sent = LockBox<[String]>([])
        provider.send = { _, requestID in
            sent.withLock { $0.append(requestID) }
            return requestID
        }

        let cancelled = Task { try await provider.contents(for: id, in: snapshot) }
        try await waitUntil { sent.value.count == 1 }
        let cancelledID = try XCTUnwrap(sent.value.last)
        cancelled.cancel()
        do { _ = try await cancelled.value } catch {}
        XCTAssertTrue(provider.fail("timed out", requestID: cancelledID))
        XCTAssertNil(model.workErrorMessage)
        XCTAssertEqual(model.executionsInFlightTaskIDs, ["task_viewer"])

        let deadline = LockBox<CheckedContinuation<Void, Error>?>(nil)
        let blockDeadline = LockBox(true)
        provider.sleep = { duration in
            if duration == PRFileContentsLimits.production.deadline {
                if blockDeadline.withLock({ $0 }) {
                    blockDeadline.withLock { $0 = false }
                    try await withCheckedThrowingContinuation { continuation in
                        deadline.withLock { $0 = continuation }
                    }
                } else {
                    try await Task.sleep(for: .seconds(3600))
                }
            } else {
                try await Task.sleep(for: .milliseconds(1))
            }
        }
        let timedOut = Task { try await provider.contents(for: id, in: snapshot) }
        try await waitUntil { sent.value.count == 2 }
        let timedOutID = try XCTUnwrap(sent.value.last)
        deadline.withLock { $0?.resume() }
        try await waitUntil { provider.stats.timeoutCount >= 1 }
        XCTAssertTrue(provider.fail("GitHub request failed while fetching PR diff: late", requestID: timedOutID))
        XCTAssertNil(model.workErrorMessage)
        XCTAssertEqual(model.executionsInFlightTaskIDs, ["task_viewer"])
        try await waitUntil { sent.value.count >= 3 }
        provider.receive(reply(path: "src/mod.swift", old: "hello\n"), requestID: try XCTUnwrap(sent.value.last))
        _ = try await timedOut.value

        let retried = Task { try await provider.contents(for: id, in: snapshot) }
        try await waitUntil { sent.value.count >= 4 }
        let firstAttempt = try XCTUnwrap(sent.value.last)
        XCTAssertTrue(provider.fail("GitHub API rate limit exceeded", requestID: firstAttempt))
        try await waitUntil { sent.value.count >= 5 }
        let secondAttempt = try XCTUnwrap(sent.value.last)
        XCTAssertNotEqual(firstAttempt, secondAttempt)
        XCTAssertTrue(provider.fail("GitHub API rate limit exceeded", requestID: firstAttempt),
                      "a late error for the first attempt must be claimed")
        XCTAssertNil(model.workErrorMessage)
        XCTAssertEqual(model.executionsInFlightTaskIDs, ["task_viewer"])
        provider.receive(reply(path: "src/mod.swift", old: "hello\n"), requestID: secondAttempt)
        _ = try await retried.value
        XCTAssertNil(model.workErrorMessage)
        XCTAssertEqual(model.executionsInFlightTaskIDs, ["task_viewer"])
        XCTAssertFalse(provider.fail("unrelated", requestID: UUID().uuidString))
        model.applyEventForTest(.workError(message: "unrelated", requestId: UUID().uuidString))
        XCTAssertEqual(model.workErrorMessage, "unrelated")
        XCTAssertTrue(model.executionsInFlightTaskIDs.isEmpty)
    }

    func testOwnerCancelDoesNotTouchAnotherSurface() async throws {
        let provider = PRFileContentsProvider(limits: .init(
            inFlight: 6, deadline: .seconds(5), maxAttempts: 1, backoff: .milliseconds(1)
        ))
        let sent = LockBox<[String]>([])
        provider.send = { _, id in
            sent.withLock { $0.append(id) }
            return id
        }
        let snapshot = snapshot([modified()])
        let file = PRDiffDocumentAdapter.fileID(modified())
        let first = UUID()
        let second = UUID()
        let taskA = Task { try await provider.contents(for: file, in: snapshot, owner: first) }
        try await waitUntil { sent.value.count == 1 }
        let taskB = Task { try await provider.contents(for: file, in: snapshot, owner: second) }
        try await waitUntil { sent.value.count == 2 }
        provider.cancel(owner: first)
        do {
            _ = try await taskA.value
            XCTFail("cancelled surface must throw")
        } catch PRFileContentsFailure.cancelled {
        } catch is CancellationError {}
        XCTAssertEqual(provider.pendingCount, 1)
        provider.receive(reply(path: "src/mod.swift", old: "hello\n"), requestID: sent.value[1])
        let contents = try await taskB.value
        XCTAssertEqual(contents.old, Data("hello\n".utf8))
    }

    func testViewportJumpRanksNeighboursAndParksOffScreenRetries() async throws {
        let limits = PRFileContentsLimits(inFlight: 2, deadline: .seconds(30), maxAttempts: 4,
                                          backoff: .milliseconds(1))
        let provider = PRFileContentsProvider(limits: limits)
        let sent = LockBox<[String]>([])
        let pending = LockBox<[String: String]>([:])
        provider.send = { query, id in
            sent.withLock { $0.append(query.path) }
            pending.withLock { $0[id] = query.path }
            return id
        }
        let files = (0..<10).map { index in
            PRDiffFile(path: String(format: "f%02d.swift", index), additions: 1, deletions: 1, status: "modified",
                       omissionReason: nil, patch: "@@ -1 +1 @@\n-a\n+b", previousPath: nil)
        }
        let snapshot = snapshot(files)
        var tasks: [Task<DiffFileContents, Error>] = []
        // Fill the active slots before enqueueing viewport neighbours: Task
        // scheduling does not guarantee that files start in creation order.
        for file in files.prefix(limits.inFlight) {
            tasks.append(Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(file), in: snapshot) })
        }
        try await waitUntil { pending.value.count == limits.inFlight }
        for file in files.dropFirst(limits.inFlight) {
            tasks.append(Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(file), in: snapshot) })
        }
        try await waitUntil { provider.inFlightCount == 2 && provider.queuedCount == 8 }
        let near = [7, 8, 9].map { PRDiffDocumentAdapter.fileID(files[$0]) }
        provider.prefer(near, in: snapshot)
        try await waitUntil { provider.queuedCount == 3 }
        let firstPending = try XCTUnwrap(pending.withLock { state -> (String, String)? in
            guard let first = state.first else { return nil }
            state.removeValue(forKey: first.key)
            return (first.key, first.value)
        })
        provider.receive(reply(path: firstPending.1, old: "a\n"), requestID: firstPending.0)
        try await waitUntil { sent.value.contains("f07.swift") }
        XCTAssertEqual(sent.value.last, "f07.swift")

        let retry = try XCTUnwrap(pending.withLock { state -> (String, String)? in
            state.first { $0.value == "f07.swift" }
        })
        provider.prefer([PRDiffDocumentAdapter.fileID(files[0])], in: snapshot)
        let sentBeforePark = sent.value.filter { $0 == "f07.swift" }.count
        XCTAssertTrue(provider.fail("GitHub API rate limit exceeded", requestID: retry.0))
        pending.withLock { $0.removeValue(forKey: retry.0) }
        try await Task.sleep(for: .milliseconds(40))
        XCTAssertEqual(sent.value.filter { $0 == "f07.swift" }.count, sentBeforePark,
                       "a retry must not send while the file is off-screen")
        provider.prefer([PRDiffDocumentAdapter.fileID(files[7])], in: snapshot)
        try await waitUntil { sent.value.filter { $0 == "f07.swift" }.count >= sentBeforePark + 1 }

        provider.prefer(files.map { PRDiffDocumentAdapter.fileID($0) }, in: snapshot)
        let deadline = Date().addingTimeInterval(5)
        while provider.pendingCount > 0, Date() < deadline {
            if let next = pending.withLock({ state -> (String, String)? in
                guard let first = state.first else { return nil }
                state.removeValue(forKey: first.key)
                return (first.key, first.value)
            }) {
                provider.receive(reply(path: next.1, old: "a\n"), requestID: next.0)
            } else {
                try await Task.sleep(for: .milliseconds(5))
            }
        }
        XCTAssertEqual(provider.pendingCount, 0)
        for task in tasks { _ = try? await task.value }
    }

    func testPauseKeepsWaitersAndResumeResends() async throws {
        let provider = PRFileContentsProvider(limits: .init(
            inFlight: 6, deadline: .seconds(5), maxAttempts: 2, backoff: .milliseconds(1)
        ))
        let sent = LockBox<[String]>([])
        provider.send = { _, id in
            sent.withLock { $0.append(id) }
            return id
        }
        let snapshot = snapshot([modified()])
        let task = Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(modified()), in: snapshot) }
        try await waitUntil { sent.value.count == 1 }
        let firstID = sent.value[0]
        provider.pause()
        XCTAssertTrue(provider.isPaused)
        XCTAssertEqual(provider.pendingCount, 1)
        XCTAssertFalse(provider.fail("connection lost", requestID: UUID().uuidString))
        XCTAssertTrue(provider.fail("connection lost", requestID: firstID))
        XCTAssertEqual(provider.pendingCount, 1)
        provider.resume()
        try await waitUntil { sent.value.count == 2 }
        provider.receive(reply(path: "src/mod.swift", old: "hello\n"), requestID: sent.value[1])
        let contents = try await task.value
        XCTAssertEqual(contents.old, Data("hello\n".utf8))
    }

    func testNotRetainedReloadsTheSnapshotOnce() async throws {
        let provider = PRFileContentsProvider(limits: .init(
            inFlight: 6, deadline: .seconds(5), maxAttempts: 3, backoff: .milliseconds(1)
        ))
        let sent = LockBox<[String]>([])
        provider.send = { _, id in
            sent.withLock { $0.append(id) }
            return id
        }
        let snapshot = snapshot([modified()])
        let reloads = LockBox<[String]>([])
        provider.onNeedsReload = { url in reloads.withLock { $0.append(url) } }
        let task = Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(modified()), in: snapshot) }
        try await waitUntil { sent.value.count == 1 }
        XCTAssertTrue(provider.fail(
            "File is not in a retained PR snapshot; reload the diff with get_pr_diff",
            requestID: sent.value[0]
        ))
        try await waitUntil { reloads.value == [self.url] }
        try await waitUntil { sent.value.count == 2 }
        XCTAssertTrue(provider.fail(
            "File is not in a retained PR snapshot; reload the diff with get_pr_diff",
            requestID: sent.value[1]
        ))
        do {
            _ = try await task.value
            XCTFail("second not-retained error must exhaust")
        } catch PRFileContentsFailure.exhausted {}
        XCTAssertEqual(reloads.value.count, 1)
    }

    func testAdmissionRejectionRetriesThenSucceeds() async throws {
        let limits = PRFileContentsLimits(inFlight: 1, deadline: .seconds(5), maxAttempts: 3,
                                          backoff: .milliseconds(1))
        let provider = PRFileContentsProvider(limits: limits)
        let sent = LockBox<[String]>([])
        provider.send = { _, id in
            sent.withLock { $0.append(id) }
            return id
        }
        let snapshot = snapshot([modified()])
        let task = Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(modified()), in: snapshot) }
        try await waitUntil { sent.value.count == 1 }
        XCTAssertTrue(provider.fail("engine busy, retry: read admission queue full", requestID: sent.value[0]))
        try await waitUntil { sent.value.count == 2 }
        XCTAssertTrue(provider.fail("engine busy, retry: read admission deadline expired", requestID: sent.value[1]))
        try await waitUntil { sent.value.count == 3 }
        provider.receive(reply(path: "src/mod.swift", old: "hello\n"), requestID: sent.value[2])
        let contents = try await task.value
        XCTAssertEqual(contents.old, Data("hello\n".utf8))
        XCTAssertEqual(provider.stats.retryCount, 2)
        XCTAssertEqual(provider.stats.exhaustedCount, 0)
    }

    func testStaleDeadlineDoesNotFailTheNextAttempt() async throws {
        let limits = PRFileContentsLimits(inFlight: 1, deadline: .milliseconds(50), maxAttempts: 3,
                                          backoff: .milliseconds(1))
        let provider = PRFileContentsProvider(limits: limits)
        let sent = LockBox<[String]>([])
        let deadlineGate = LockBox<CheckedContinuation<Void, Error>?>(nil)
        let blockFirstDeadline = LockBox(true)
        provider.send = { _, id in
            sent.withLock { $0.append(id) }
            return id
        }
        provider.sleep = { duration in
            if duration == limits.deadline {
                if blockFirstDeadline.withLock({ $0 }) {
                    blockFirstDeadline.withLock { $0 = false }
                    try await withCheckedThrowingContinuation { continuation in
                        deadlineGate.withLock { $0 = continuation }
                    }
                } else {
                    try await Task.sleep(for: .seconds(3600))
                }
            } else {
                try await Task.sleep(for: .milliseconds(1))
            }
        }
        let snapshot = snapshot([modified()])
        let task = Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(modified()), in: snapshot) }
        try await waitUntil { sent.value.count == 1 }
        XCTAssertTrue(provider.fail("GitHub API rate limit exceeded", requestID: sent.value[0]))
        try await waitUntil { sent.value.count == 2 }
        deadlineGate.withLock { $0?.resume() }
        try await Task.sleep(for: .milliseconds(20))
        provider.receive(reply(path: "src/mod.swift", old: "hello\n"), requestID: sent.value[1])
        let contents = try await task.value
        XCTAssertEqual(contents.old, Data("hello\n".utf8))
        XCTAssertEqual(provider.stats.exhaustedCount, 0)
    }

    func testNaturalPeakDemandWithHighCap() async throws {
        let limits = PRFileContentsLimits(inFlight: 64, deadline: .seconds(20), maxAttempts: 1,
                                          backoff: .milliseconds(1))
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
        for file in files {
            tasks.append(Task { try await provider.contents(for: PRDiffDocumentAdapter.fileID(file), in: snapshot) })
        }
        try await waitUntil { provider.inFlightCount == 30 }
        XCTAssertEqual(provider.stats.peakInFlight, 30, "natural cold-open demand is every file that needs a side")
        XCTAssertEqual(provider.stats.requestCount, 30)
        XCTAssertLessThan(PRFileContentsLimits.production.inFlight, 30,
                          "production cap throttles below natural 30-file demand")
        try await drain(provider, pending: pending, until: 30)
        for task in tasks { _ = try await task.value }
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
