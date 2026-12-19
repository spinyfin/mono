import AppKit
import DiffModel
import DiffViewer
import XCTest

/// Colours the first four blocks of each line: as a comment from the patch
/// alone, as a keyword once it has a file's contents.
private struct FakeHighlighter: SyntaxHighlighting {
    func highlights(document: DiffDocument, file id: DiffFileID, oldContents: Data?, newContents: Data?,
                    language _: String) async throws -> DiffSyntaxHighlights {
        let color: SyntaxColor = oldContents == nil && newContents == nil ? .comment : .keyword
        var spans: [DiffLineAddress: [SyntaxSpan]] = [:]
        for file in document.files where file.id == id {
            for line in file.hunks.flatMap(\.lines) {
                guard let address = line.address(in: id, side: line.kind == .deletion ? .old : .new) else { continue }
                spans[address] = [SyntaxSpan(start: 0, length: 12, color: color)]
            }
        }
        return DiffSyntaxHighlights(lines: spans, oldStatus: .missing, newStatus: .missing)
    }
}

private actor FakeProvider: DiffContentProvider {
    struct Request: Hashable {
        let path: String
        let sides: DiffSides
    }

    private(set) var requests: [Request] = []
    private(set) var cancelled = 0
    private var held: Bool
    private let files: [String: DiffFileContents]

    /// A held provider answers only once released.
    init(_ files: [String: DiffFileContents] = [:], held: Bool = false) {
        self.files = files
        self.held = held
    }

    func release() {
        held = false
    }

    nonisolated func prefer(_ files: [DiffFileID]) { _ = files }

    func contents(for file: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents {
        let path = file.newPath ?? file.oldPath ?? ""
        requests.append(Request(path: path, sides: sides))
        while held {
            do {
                try await Task.sleep(for: .milliseconds(5))
            } catch {
                cancelled += 1
                throw error
            }
        }
        guard let found = files[path] else { throw CocoaError(.fileNoSuchFile) }
        return found
    }
}

@MainActor
final class DiffContentsTests: XCTestCase {
    private let frame = NSRect(x: 0, y: 0, width: 600, height: 300)
    private let metrics = DiffMetrics(fontSize: 12)

    private let patched = diffDocument(modifiedFile("f.swift", old: "████ one", new: "████ two"))
    private let base = DiffFileContents(old: Data("████ one\n".utf8))

    private static let filler = addedFile("filler", lines: (0..<60).map { "line \($0)" })

    /// A file's input takes its patch without the file header.
    private func hunks(_ patch: String) -> String {
        patch.range(of: "@@").map { String(patch[$0.lowerBound...]) } ?? patch
    }

    private func makeView(_ document: DiffDocument, contents: FakeProvider) -> DiffNSView {
        let view = DiffNSView(theme: .light, highlighter: FakeHighlighter(), contents: contents)
        view.scrollView.scrollerStyle = .overlay
        view.frame = frame
        view.document = document
        view.layoutSubtreeIfNeeded()
        return view
    }

    private func wait(until condition: () async -> Bool, line: UInt = #line) async throws {
        let deadline = Date(timeIntervalSinceNow: 20)
        while !(await condition()) {
            guard Date() < deadline else { return XCTFail("Timed out", line: line) }
            try await Task.sleep(for: .milliseconds(5))
        }
    }

    private func settle(_ view: DiffNSView) async throws {
        try await wait { view.isSettled }
    }

    private func top(_ view: DiffNSView) -> CGFloat { view.scrollView.contentView.bounds.minY }

    /// The colour of the first block on the added line of `patched`.
    private func blockColor(_ view: DiffNSView) throws -> [CGFloat] {
        let layout = DiffLayout(document: patched, metrics: metrics)
        let x = layout.gutterWidth + metrics.codePadding + metrics.advance / 2
        let y = metrics.fileHeaderHeight + metrics.hunkHeight + metrics.lineHeight * 1.5
        var pixel = [Int](repeating: 0, count: 4)
        try XCTUnwrap(view.bitmap(scale: 2)).getPixel(&pixel, atX: Int(x * 2), y: Int(y * 2))
        return pixel.prefix(3).map { CGFloat($0) / 255 }
    }

    private func isColor(_ color: SyntaxColor?, _ view: DiffNSView) throws -> Bool {
        let theme = DiffTheme.light
        let expected = try XCTUnwrap((color.flatMap { theme.syntax[$0] } ?? theme.text).usingColorSpace(.sRGB))
        let wanted = [expected.redComponent, expected.greenComponent, expected.blueComponent]
        return try zip(blockColor(view), wanted).allSatisfy { abs($0 - $1) < 0.05 }
    }

    private func headers(_ view: DiffNSView) -> [String] {
        (view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []).compactMap { $0.accessibilityLabel() }
    }

    func testHunkColourShowsUntilTheBaseArrivesAndNothingMoves() async throws {
        let provider = FakeProvider(["f.swift": base], held: true)
        let view = makeView(patched, contents: provider)

        try await wait { (try? isColor(.comment, view)) == true }
        XCTAssertTrue(try isColor(.comment, view))
        let height = view.canvas.frame.height

        await provider.release()
        try await settle(view)
        XCTAssertTrue(try isColor(.keyword, view))
        XCTAssertEqual(view.canvas.frame.height, height)
        XCTAssertEqual(top(view), 0)
        let requests = await provider.requests
        XCTAssertEqual(requests, [.init(path: "f.swift", sides: .old)])
    }

    func testAMissingBaseLeavesHunkColour() async throws {
        let view = makeView(patched, contents: FakeProvider())
        try await settle(view)
        XCTAssertTrue(try isColor(.comment, view))
        XCTAssertFalse(headers(view).contains { $0.contains("do not match") })
    }

    func testABaseThatDoesNotMatchThePatchLeavesHunkColourAndSaysSo() async throws {
        let other = DiffFileContents(old: Data("another revision\n".utf8))
        let view = makeView(patched, contents: FakeProvider(["f.swift": other]))
        try await settle(view)
        XCTAssertTrue(try isColor(.comment, view))
        XCTAssertTrue(headers(view).contains { $0.contains("File contents do not match the patch") })
    }

    func testOnlyNearFilesThatLackContentsAreAskedFor() async throws {
        let inputs = [
            DiffFileInput(oldPath: nil, newPath: "added.swift", status: .added,
                          source: .patch(hunks(addedFile("added.swift", lines: ["a"])))),
            DiffFileInput(oldPath: "near.swift", newPath: "near.swift", status: .modified,
                          source: .patch(hunks(modifiedFile("near.swift", old: "a", new: "b")))),
            DiffFileInput(oldPath: "none.swift", newPath: "none.swift", status: .modified,
                          source: .unavailable(message: "No patch", canCompute: true)),
            DiffFileInput(oldPath: nil, newPath: "filler", status: .added, source: .patch(hunks(Self.filler))),
            DiffFileInput(oldPath: "far.swift", newPath: "far.swift", status: .modified,
                          source: .patch(hunks(modifiedFile("far.swift", old: "a", new: "b")))),
        ]
        let provider = FakeProvider()
        let view = makeView(DiffDocument(files: inputs), contents: provider)
        try await settle(view)
        let first = await provider.requests
        XCTAssertEqual(Set(first), [.init(path: "near.swift", sides: .old), .init(path: "none.swift", sides: .both)])

        view.scroll(to: try XCTUnwrap(view.document?.files.last?.id))
        try await settle(view)
        let all = await provider.requests
        XCTAssertEqual(all.count, 3)
        XCTAssertEqual(all.last, .init(path: "far.swift", sides: .old))
    }

    private var unavailableThenFiller: DiffDocument {
        DiffDocument(files: [
            DiffFileInput(oldPath: "x.swift", newPath: "x.swift", status: .modified,
                          source: .unavailable(message: "No patch", canCompute: true)),
            DiffFileInput(oldPath: nil, newPath: "filler", status: .added, source: .patch(hunks(Self.filler))),
        ])
    }

    func testAComputedDiffReplacesTheMessageAndKeepsTheTopLine() async throws {
        let sides = DiffFileContents(old: Data("one\ntwo\nthree\n".utf8), new: Data("one\n2\nthree\n".utf8))
        let provider = FakeProvider(["x.swift": sides], held: true)
        let view = makeView(unavailableThenFiller, contents: provider)
        view.scroll(by: CGPoint(x: 0, y: 150))
        let height = view.canvas.frame.height

        await provider.release()
        try await settle(view)
        let added = view.canvas.frame.height - height
        XCTAssertGreaterThan(added, 0)
        XCTAssertEqual(top(view), 150 + added)

        view.scroll(by: CGPoint(x: 0, y: -top(view)))
        XCTAssertTrue(headers(view).contains { $0.contains("1 added, 1 removed, Computed from file contents") })
    }

    func testADiffIsNotComputedWithoutBothSides() async throws {
        let provider = FakeProvider(["x.swift": DiffFileContents(old: Data("one\n".utf8))])
        let view = makeView(unavailableThenFiller, contents: provider)
        let height = view.canvas.frame.height
        try await settle(view)
        XCTAssertEqual(view.canvas.frame.height, height)
        XCTAssertFalse(headers(view).contains { $0.contains("Computed") })
    }

    func testANewDocumentCancelsWhatTheOldOneAskedFor() async throws {
        let provider = FakeProvider(["f.swift": base], held: true)
        let view = makeView(patched, contents: provider)
        try await wait { await !provider.requests.isEmpty }

        view.document = diffDocument(addedFile("g.swift", lines: ["new"]))
        try await wait { await provider.cancelled == 1 }
        try await settle(view)
    }

    func testScrollingAwayCancelsContentsForFilesThatLeft() async throws {
        let inputs = [
            DiffFileInput(oldPath: "near.swift", newPath: "near.swift", status: .modified,
                          source: .patch(hunks(modifiedFile("near.swift", old: "a", new: "b")))),
            DiffFileInput(oldPath: nil, newPath: "filler", status: .added, source: .patch(hunks(Self.filler))),
            DiffFileInput(oldPath: "far.swift", newPath: "far.swift", status: .modified,
                          source: .patch(hunks(modifiedFile("far.swift", old: "a", new: "b")))),
        ]
        let provider = FakeProvider(["near.swift": base, "far.swift": base], held: true)
        let view = makeView(DiffDocument(files: inputs), contents: provider)
        try await wait { await provider.requests.contains { $0.path == "near.swift" } }
        view.scroll(to: try XCTUnwrap(view.document?.files.last?.id))
        try await wait { await provider.cancelled >= 1 }
        view.cancelContents()
        try await wait { await provider.cancelled >= 1 }
    }

    func testDismantleCancelsOutstandingContents() async throws {
        let provider = FakeProvider(["f.swift": base], held: true)
        let view = makeView(patched, contents: provider)
        try await wait { await !provider.requests.isEmpty }
        view.cancelContents()
        try await wait { await provider.cancelled == 1 }
    }

    func testSpansInUTF8ColourTheSameCharactersInUTF16() {
        let text = LineText(ArraySlice("é😀let".utf8))
        let colored = text.colored([SyntaxSpan(start: 6, length: 3, color: .keyword),
                                    SyntaxSpan(start: 40, length: 2, color: .string)])
        XCTAssertEqual(colored.map(\.range), [3..<6])
        XCTAssertEqual(colored.map(\.color), [.keyword])
    }
}
