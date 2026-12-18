@testable import DiffViewer
import DiffModel
import XCTest

@MainActor
final class SyntaxSpanCacheTests: XCTestCase {
    private let document = diffDocument(addedFile("sample.swift", lines: ["let value = 1"]))

    private func spans(_ count: Int = 1) -> [DiffLineAddress: [SyntaxSpan]] {
        [.init(file: document.files[0].id, side: .new, lineNumber: 1):
            Array(repeating: SyntaxSpan(start: 0, length: 3, color: .keyword), count: count)]
    }

    func testRecentlyNeededFileSurvivesEviction() {
        let cache = SyntaxSpanCache(fileLimit: 2)
        cache.insert(spans(), for: 0)
        cache.insert(spans(), for: 1)
        cache.need([0])
        cache.insert(spans(), for: 2)
        XCTAssertNotNil(cache[0])
        XCTAssertNil(cache[1])
        XCTAssertNotNil(cache[2])
    }

    func testByteLimitAlsoAppliesBelowFileLimit() {
        let cache = SyntaxSpanCache(byteLimit: 1024)
        cache.insert(spans(200), for: 0)
        XCTAssertNil(cache[0])
        XCTAssertEqual(cache.spanBytes, 0)
        XCTAssertEqual(cache.byteCount, 0)
    }

    func testOversizedVisibleFileIsReleasedWhenItLeavesTheViewport() {
        let cache = SyntaxSpanCache(fileLimit: 1, byteLimit: 1024)
        cache.need([0])
        cache.insert(spans(200), for: 0)
        XCTAssertEqual(cache[0], spans(200))
        XCTAssertGreaterThan(cache.byteCount, 1024)
        cache.need([1])
        XCTAssertNil(cache[0])
        XCTAssertEqual(cache.spanBytes, 0)
    }

    func testReplacementAndResetReleaseStorage() {
        let cache = SyntaxSpanCache()
        cache.insert(spans(200), for: 0)
        let large = cache.byteCount
        cache.insert(spans(), for: 0)
        XCTAssertLessThan(cache.byteCount, large)
        XCTAssertEqual(cache.spanBytes, MemoryLayout<SyntaxSpan>.stride)
        cache.removeAll()
        XCTAssertNil(cache[0])
        XCTAssertEqual(cache.spanBytes, 0)
        XCTAssertEqual(cache.byteCount, 0)
    }

    func testEvictedFileIsRecolouredWhenRevisited() async throws {
        let document = diffDocument((0..<20).map {
            addedFile("file\($0).swift", lines: ["let value = 1"])
        }.joined())
        let highlighter = CountingHighlighter()
        let store = SyntaxStore(document: document, highlighter: highlighter, contents: nil)
        for file in document.files.indices {
            store.need([file])
            try await settle(store)
        }
        let line = try XCTUnwrap(document.files[0].hunks.first?.lines.first)
        XCTAssertTrue(store.spans(for: line, inFile: 0).isEmpty)
        store.need([0])
        try await settle(store)
        XCTAssertEqual(store.spans(for: line, inFile: 0).first?.color, .keyword)
        let visits = await highlighter.visits[document.files[0].id]
        XCTAssertEqual(visits, 2)
        store.cancel()
        XCTAssertEqual(store.spanBytes, 0)
    }

    func testRevisitingComputedFileKeepsContentsAndDoesNotRecomputeDiff() async throws {
        let document = DiffDocument(files: (0..<12).map {
            DiffFileInput(oldPath: "file\($0).swift", newPath: "file\($0).swift", status: .modified,
                          source: .unavailable(message: "Computing", canCompute: true))
        })
        let provider = CountingContents()
        let store = SyntaxStore(document: document, highlighter: CountingHighlighter(), contents: provider)
        var computed: [Int: DiffDocument] = [:]
        var updates = 0
        store.onUpdate = {
            if case let .computed(file, document, _) = $0 {
                computed[file] = document
                updates += 1
            }
        }
        for file in document.files.indices {
            store.need([file])
            try await settle(store)
        }
        let first = try XCTUnwrap(computed[0])
        let line = try XCTUnwrap(first.files[0].hunks.first?.lines.first { $0.kind == .addition })
        XCTAssertTrue(store.spans(for: line, inFile: 0).isEmpty)
        let priorUpdates = updates
        let priorRequests = await provider.requests
        store.need([0])
        try await settle(store)
        XCTAssertEqual(store.spans(for: line, inFile: 0).first?.color, .keyword)
        XCTAssertEqual(updates, priorUpdates)
        let requests = await provider.requests
        XCTAssertEqual(requests, priorRequests)
    }

    private func settle(_ store: SyntaxStore) async throws {
        let deadline = ContinuousClock.now + .seconds(10)
        while !store.isIdle {
            guard ContinuousClock.now < deadline else { return XCTFail("Colour did not settle") }
            try await Task.sleep(for: .milliseconds(1))
        }
    }
}

private actor CountingContents: DiffContentProvider {
    var requests = 0

    func contents(for _: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        requests += 1
        return DiffFileContents(old: Data("let value = 1\n".utf8), new: Data("let value = 2\n".utf8))
    }
}

private actor CountingHighlighter: SyntaxHighlighting {
    var visits: [DiffFileID: Int] = [:]

    func highlights(document: DiffDocument, file: DiffFileID, oldContents _: Data?, newContents _: Data?,
                    language _: String) async throws -> DiffSyntaxHighlights {
        visits[file, default: 0] += 1
        let address = DiffLineAddress(file: file, side: .new, lineNumber: 1)
        return DiffSyntaxHighlights(lines: [address: [.init(start: 0, length: 3, color: .keyword)]],
                                    oldStatus: .highlighted, newStatus: .highlighted)
    }
}
