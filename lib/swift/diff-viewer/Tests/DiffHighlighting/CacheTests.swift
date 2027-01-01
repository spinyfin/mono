@testable import DiffHighlighting
import DiffModel
import Foundation
import XCTest

private actor ParseProbe {
    var calls = 0
    var ranOnMainThread = false
    private var pending: [CheckedContinuation<FileSyntaxHighlights, Error>] = []
    let value = FileSyntaxHighlights(spans: [.init(start: 0, length: 2, color: .keyword)], lineOffsets: [0, 1])

    func parse(suspended: Bool) async throws -> FileSyntaxHighlights {
        calls += 1
        ranOnMainThread = ranOnMainThread || Thread.isMainThread
        if suspended {
            return try await withCheckedThrowingContinuation { pending.append($0) }
        }
        return value
    }

    func finish(failing: Bool = false) {
        let continuations = pending
        pending = []
        for continuation in continuations {
            if failing { continuation.resume(throwing: HighlightError.parseFailed) }
            else { continuation.resume(returning: value) }
        }
    }
}

@MainActor
final class CacheTests: XCTestCase {
    private let data = Data("fn main() {}".utf8)

    private func eventually(_ predicate: @escaping @Sendable () async -> Bool,
                            file: StaticString = #filePath, line: UInt = #line) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: .seconds(10))
        while !(await predicate()) {
            guard clock.now < deadline else {
                XCTFail("Concurrent operation did not reach expected state", file: file, line: line)
                throw HighlightError.parseFailed
            }
            try await Task.sleep(for: .milliseconds(1))
        }
    }

    func testCoalescingAndCancellingOneSubscriber() async throws {
        let probe = ParseProbe()
        let cache = HighlightCache(byteLimit: 4096) { _, _, _ in try await probe.parse(suspended: true) }
        let data = data
        let first = Task { try await cache.highlights(data, language: .rust, includingContext: true) }
        let second = Task { try await cache.highlights(data, language: .rust, includingContext: true) }
        try await eventually {
            let waiters = await cache.waiterCount
            let calls = await probe.calls
            return waiters == 2 && calls == 1
        }
        first.cancel()
        do { _ = try await first.value; XCTFail("Cancelled subscriber returned colour") }
        catch is CancellationError {}
        try await eventually { await cache.waiterCount == 1 }
        await probe.finish()
        let value = try await second.value
        XCTAssertEqual(value, probe.value)
        _ = try await cache.highlights(data, language: .rust, includingContext: true)
        let calls = await probe.calls
        let onMain = await probe.ranOnMainThread
        XCTAssertEqual(calls, 1)
        XCTAssertFalse(onMain)
    }

    func testLastSubscriberCancellationDoesNotCacheOrCompleteReplacement() async throws {
        let probe = ParseProbe()
        let cache = HighlightCache(byteLimit: 4096) { _, _, _ in try await probe.parse(suspended: true) }
        let data = data
        let first = Task { try await cache.highlights(data, language: .rust, includingContext: true) }
        try await eventually { await probe.calls == 1 }
        first.cancel()
        do { _ = try await first.value; XCTFail("Expected cancellation") }
        catch is CancellationError {}
        let replacement = Task { try await cache.highlights(data, language: .rust, includingContext: true) }
        try await eventually { await probe.calls == 2 }
        await probe.finish()
        _ = try await replacement.value
        let count = await cache.entryCount
        XCTAssertEqual(count, 1)
    }

    func testFailuresAreNotCachedAndAllWaitersReceiveFailure() async throws {
        let probe = ParseProbe()
        let cache = HighlightCache(byteLimit: 4096) { _, _, _ in try await probe.parse(suspended: true) }
        let data = data
        let first = Task { try await cache.highlights(data, language: .rust, includingContext: true) }
        let second = Task { try await cache.highlights(data, language: .rust, includingContext: true) }
        try await eventually {
            let waiters = await cache.waiterCount
            let calls = await probe.calls
            return waiters == 2 && calls == 1
        }
        await probe.finish(failing: true)
        for task in [first, second] {
            do { _ = try await task.value; XCTFail("Expected parse failure") }
            catch HighlightError.parseFailed {}
        }
        let retry = Task { try await cache.highlights(data, language: .rust, includingContext: true) }
        try await eventually { await probe.calls == 2 }
        await probe.finish()
        _ = try await retry.value
    }

    func testLRUEvictionLanguageAndContentKeysAndOversizedEntries() async throws {
        let probe = ParseProbe()
        let cost = probe.value.cacheByteCost
        let cache = HighlightCache(byteLimit: cost * 2) { _, _, _ in try await probe.parse(suspended: false) }
        _ = try await cache.highlights(data, language: .rust, includingContext: true)
        _ = try await cache.highlights(data, language: .swift, includingContext: true)
        _ = try await cache.highlights(data, language: .rust, includingContext: true) // Refresh Rust's recency.
        _ = try await cache.highlights(Data("different".utf8), language: .rust, includingContext: true) // Evict Swift.
        _ = try await cache.highlights(data, language: .rust, includingContext: true)
        let afterHit = await probe.calls
        XCTAssertEqual(afterHit, 3)
        _ = try await cache.highlights(data, language: .swift, includingContext: true)
        let afterEviction = await probe.calls
        let bytes = await cache.byteCount
        XCTAssertEqual(afterEviction, 4)
        XCTAssertLessThanOrEqual(bytes, cost * 2)

        let tiny = HighlightCache(byteLimit: cost - 1) { _, _, _ in try await probe.parse(suspended: false) }
        _ = try await tiny.highlights(data, language: .rust, includingContext: true)
        _ = try await tiny.highlights(data, language: .rust, includingContext: true)
        let retained = await tiny.byteCount
        let finalCalls = await probe.calls
        XCTAssertEqual(retained, 0)
        XCTAssertEqual(finalCalls, 6)
    }

    func testAlreadyCancelledRequestNeverStartsParsing() async throws {
        let probe = ParseProbe()
        let cache = HighlightCache(byteLimit: 4096) { _, _, _ in try await probe.parse(suspended: false) }
        let data = data
        let request = Task {
            withUnsafeCurrentTask { $0?.cancel() }
            return try await cache.highlights(data, language: .rust, includingContext: true)
        }
        do { _ = try await request.value; XCTFail("Expected cancellation") }
        catch is CancellationError {}
        let calls = await probe.calls
        XCTAssertEqual(calls, 0)
    }
}
