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

    func testWholeFileHighlightsCountTowardTheByteLimitAndAreReleased() {
        let cache = SyntaxSpanCache(fileLimit: 2, byteLimit: 10_000)
        let big = FileSyntaxHighlights(
            spans: Array(repeating: SyntaxSpan(start: 0, length: 3, color: .keyword), count: 200),
            lineOffsets: Array(0...200))
        cache.insert(spans(), oldFile: big, newFile: big, for: 0)
        XCTAssertNotNil(cache.fileHighlights(of: 0).old)
        XCTAssertGreaterThan(cache.spanBytes, MemoryLayout<SyntaxSpan>.stride)
        cache.need([1])
        cache.insert(spans(), for: 1)
        cache.insert(spans(), for: 2)
        XCTAssertNil(cache[0])
        XCTAssertNil(cache.fileHighlights(of: 0).old)
        XCTAssertNil(cache.fileHighlights(of: 0).new)
    }

    func testRevisitingAnEvictedFileRestoresFullFileAndRevealedColour() async throws {
        let oldLines = (1...40).map { "line \($0)" }
        var newLines = oldLines
        newLines[11] = "changed"
        let old = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let new = Data((newLines.joined(separator: "\n") + "\n").utf8)
        let patch = """
        @@ -9,7 +9,7 @@
         line 9
         line 10
         line 11
        -line 12
        +changed
         line 13
         line 14
         line 15

        """
        let document = DiffDocument(files: (0..<12).map {
            DiffFileInput(oldPath: "file\($0).swift", newPath: "file\($0).swift", status: .modified,
                          source: .patch(patch))
        })
        let highlighter = FileColourHighlighter()
        let provider = FixedOldContents(old)
        let store = SyntaxStore(document: document, highlighter: highlighter, contents: provider)
        for file in document.files.indices {
            store.need([file])
            try await settle(store)
        }
        let contents = try XCTUnwrap(DiffContextContents.make(old: old, new: new, file: document.files[0]))
        let revealed = contents.line(in: contents.gaps[0], offset: 0)
        XCTAssertTrue(store.spans(for: revealed, inFile: 0).isEmpty)
        XCTAssertNil(store.fileHighlights(of: 0).old)
        store.need([0])
        try await settle(store)
        let hunkLine = try XCTUnwrap(document.files[0].hunks[0].lines.first { $0.kind == .addition })
        XCTAssertEqual(store.spans(for: hunkLine, inFile: 0).first?.color, .keyword)
        XCTAssertEqual(store.spans(for: revealed, inFile: 0).first?.color, .string)
        XCTAssertNotNil(store.fileHighlights(of: 0).old)
        store.cancel()
    }

    func testVisitingEnoughFilesReleasesWholeFileColourWithHunkSpans() async throws {
        let old = Data("let value = 1\n".utf8)
        let new = Data("let value = 2\n".utf8)
        let document = DiffDocument(files: (0..<12).map {
            DiffFileInput(oldPath: "file\($0).swift", newPath: "file\($0).swift", status: .modified,
                          source: .contents(old: old, new: new))
        })
        let highlighter = FileColourHighlighter()
        let store = SyntaxStore(document: document, highlighter: highlighter, contents: nil)
        for file in document.files.indices {
            store.need([file])
            try await settle(store)
        }
        XCTAssertNil(store.fileHighlights(of: 0).old)
        XCTAssertNil(store.fileHighlights(of: 0).new)
        XCTAssertNotNil(store.fileHighlights(of: 11).old)
        store.cancel()
        XCTAssertEqual(store.spanBytes, 0)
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

private actor FixedOldContents: DiffContentProvider {
    private let old: Data

    init(_ old: Data) { self.old = old }

    func contents(for _: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        DiffFileContents(old: old)
    }
}

private actor FileColourHighlighter: SyntaxHighlighting {
    func highlights(document: DiffDocument, file: DiffFileID, oldContents: Data?, newContents: Data?,
                    language _: String) async throws -> DiffSyntaxHighlights {
        let hunkColor: SyntaxColor = oldContents == nil ? .comment : .keyword
        var lines: [DiffLineAddress: [SyntaxSpan]] = [:]
        for docFile in document.files where docFile.id == file {
            for line in docFile.hunks.flatMap(\.lines) {
                guard let address = line.address(in: file, side: line.kind == .deletion ? .old : .new) else { continue }
                lines[address] = [SyntaxSpan(start: 0, length: 4, color: hunkColor)]
            }
        }
        func wholeFile(_ contents: Data?) -> FileSyntaxHighlights? {
            guard let contents else { return nil }
            let count = max(1, contents.filter { $0 == 10 }.count)
            return FileSyntaxHighlights(
                spans: Array(repeating: SyntaxSpan(start: 0, length: 4, color: .string), count: count),
                lineOffsets: Array(0...count))
        }
        return DiffSyntaxHighlights(lines: lines, oldStatus: .highlighted, newStatus: .highlighted,
                                    oldFile: wholeFile(oldContents), newFile: wholeFile(newContents ?? oldContents))
    }
}
