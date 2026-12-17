import Foundation
import XCTest
import DiffModel

final class LineDiffTests: XCTestCase {
    // MARK: - Helpers

    private struct SplitMix64 {
        var state: UInt64
        mutating func next() -> UInt64 {
            state &+= 0x9E3779B97F4A7C15
            var z = state
            z = (z ^ (z >> 30)) &* 0xBF58476D1CE4E5B9
            z = (z ^ (z >> 27)) &* 0x94D049BB133111EB
            return z ^ (z >> 31)
        }
        mutating func nextInt(upperBound: Int) -> Int {
            Int(next() % UInt64(upperBound))
        }
    }

    /// Independently applies computed hunks to `old` bytes without using `DiffDocument.applyPatch`.
    private func independentApply(document: DiffDocument, file: DiffFile, to old: Data) -> Data {
        let oldLines = splitLines(Array(old))
        var output: [UInt8] = []
        var cursor = 1
        for hunk in file.hunks {
            let targetStart = hunk.id.oldCount == 0 ? hunk.id.oldStart + 1 : hunk.id.oldStart
            while cursor < targetStart {
                output.append(contentsOf: oldLines[cursor - 1].full)
                cursor += 1
            }
            for line in hunk.lines {
                switch line.kind {
                case .context:
                    XCTAssertEqual(line.oldLineNumber, cursor)
                    let base = oldLines[cursor - 1]
                    XCTAssertEqual(Array(document.bytes[line.byteRange]), base.content)
                    XCTAssertEqual(line.hasNoFinalNewline, base.noNewline)
                    output.append(contentsOf: base.full)
                    cursor += 1
                case .deletion:
                    XCTAssertEqual(line.oldLineNumber, cursor)
                    let base = oldLines[cursor - 1]
                    XCTAssertEqual(Array(document.bytes[line.byteRange]), base.content)
                    XCTAssertEqual(line.hasNoFinalNewline, base.noNewline)
                    cursor += 1
                case .addition:
                    output.append(contentsOf: document.bytes[line.byteRange])
                    if !line.hasNoFinalNewline { output.append(10) }
                }
            }
        }
        while cursor <= oldLines.count {
            output.append(contentsOf: oldLines[cursor - 1].full)
            cursor += 1
        }
        return Data(output)
    }

    private func splitLines(_ bytes: [UInt8]) -> [(full: [UInt8], content: [UInt8], noNewline: Bool)] {
        var result: [(full: [UInt8], content: [UInt8], noNewline: Bool)] = []
        var start = 0
        for index in bytes.indices where bytes[index] == 10 {
            result.append((Array(bytes[start...index]), Array(bytes[start..<index]), false))
            start = index + 1
        }
        if start < bytes.count {
            result.append((Array(bytes[start..<bytes.count]), Array(bytes[start..<bytes.count]), true))
        }
        return result
    }

    /// Serialises computed hunks into unified patch text so we can prove parser equivalence.
    private func serializePatch(document: DiffDocument, file: DiffFile) -> String {
        var out = ""
        for hunk in file.hunks {
            out += document.text(in: hunk.headerByteRange)! + "\n"
            for line in hunk.lines {
                let prefix: String = switch line.kind {
                case .context: " "
                case .addition: "+"
                case .deletion: "-"
                }
                out += prefix + document.text(in: line.byteRange)! + "\n"
                if line.hasNoFinalNewline { out += "\\ No newline at end of file\n" }
            }
        }
        return out
    }

    @discardableResult
    private func assertRoundTrip(
        old: Data?,
        new: Data?,
        status: DiffFileStatus = .modified,
        checkParserEquivalence: Bool = true,
        file sourceFile: StaticString = #filePath,
        line sourceLine: UInt = #line
    ) -> (DiffDocument, DiffFile) {
        let oldPath = old == nil ? nil : "file.txt"
        let newPath = new == nil ? nil : "file.txt"
        let resolvedOldPath = (oldPath == nil && newPath == nil) ? "file.txt" : oldPath
        let doc = DiffDocument(files: [
            DiffFileInput(oldPath: resolvedOldPath, newPath: newPath, status: status,
                          source: .contents(old: old, new: new))
        ])
        let file = doc.files[0]
        XCTAssertNil(file.error, file: sourceFile, line: sourceLine)
        XCTAssertNil(file.unavailable, file: sourceFile, line: sourceLine)
        XCTAssertFalse(file.isBinary, file: sourceFile, line: sourceLine)
        XCTAssertTrue(file.isComputed, file: sourceFile, line: sourceLine)
        XCTAssertNil(file.baseRejection, file: sourceFile, line: sourceLine)
        XCTAssertTrue(file.hasCompleteContents, file: sourceFile, line: sourceLine)
        XCTAssertEqual(doc.fullContent(for: file, side: .old), old, file: sourceFile, line: sourceLine)
        XCTAssertEqual(doc.fullContent(for: file, side: .new), new, file: sourceFile, line: sourceLine)

        // Independent round-trip: applying computed hunks to old reproduces new byte-for-byte.
        let applied = independentApply(document: doc, file: file, to: old ?? Data())
        XCTAssertEqual(applied, new ?? Data(), file: sourceFile, line: sourceLine)

        // Also verify via DiffDocument.applyPatch.
        let apiResult = doc.applyPatch(of: file, toBase: old ?? Data())
        let expectedAPI: Data? = (status == .deleted && newPath == nil) ? nil : (new ?? Data())
        XCTAssertEqual(apiResult, .applied(newContent: expectedAPI), file: sourceFile, line: sourceLine)

        // Check hunk ordering and non-overlap.
        for pair in zip(file.hunks, file.hunks.dropFirst()) {
            XCTAssertGreaterThan(pair.1.id.oldStart, pair.0.id.oldStart + pair.0.id.oldCount,
                                 file: sourceFile, line: sourceLine)
            XCTAssertGreaterThan(pair.1.id.newStart, pair.0.id.newStart + pair.0.id.newCount,
                                 file: sourceFile, line: sourceLine)
        }

        // Verify the computed hunks match what PatchParser produces from the equivalent patch.
        if checkParserEquivalence {
            let patchText = serializePatch(document: doc, file: file)
            let reparsed = DiffDocument(files: [
                DiffFileInput(oldPath: resolvedOldPath, newPath: newPath, status: status, source: .patch(patchText))
            ])
            let parsedFile = reparsed.files[0]
            XCTAssertNil(parsedFile.error, file: sourceFile, line: sourceLine)
            XCTAssertEqual(file.hunks.count, parsedFile.hunks.count, file: sourceFile, line: sourceLine)
            for (computed, parsed) in zip(file.hunks, parsedFile.hunks) {
                XCTAssertEqual(computed.id, parsed.id, file: sourceFile, line: sourceLine)
                XCTAssertEqual(doc.text(in: computed.headerByteRange), reparsed.text(in: parsed.headerByteRange),
                               file: sourceFile, line: sourceLine)
                XCTAssertEqual(computed.lines.count, parsed.lines.count, file: sourceFile, line: sourceLine)
                for (cLine, pLine) in zip(computed.lines, parsed.lines) {
                    XCTAssertEqual(cLine.kind, pLine.kind, file: sourceFile, line: sourceLine)
                    XCTAssertEqual(doc.text(in: cLine.byteRange), reparsed.text(in: pLine.byteRange),
                                   file: sourceFile, line: sourceLine)
                    XCTAssertEqual(cLine.oldLineNumber, pLine.oldLineNumber, file: sourceFile, line: sourceLine)
                    XCTAssertEqual(cLine.newLineNumber, pLine.newLineNumber, file: sourceFile, line: sourceLine)
                    XCTAssertEqual(cLine.hasNoFinalNewline, pLine.hasNoFinalNewline, file: sourceFile, line: sourceLine)
                }
            }
        }
        return (doc, file)
    }

    // MARK: - Generated & real file pairs

    func testGeneratedFilePairsRoundTrip() {
        var rng = SplitMix64(state: 0xD1FF_5EED_0001)
        for trial in 0..<150 {
            let vocabSize = [2, 6, 30, 200][trial % 4]
            let oldLen = rng.nextInt(upperBound: 90)
            let crlfOld = rng.nextInt(upperBound: 4) == 0
            let crlfNew = rng.nextInt(upperBound: 4) == 0
            let noTrailOld = rng.nextInt(upperBound: 3) == 0
            let noTrailNew = rng.nextInt(upperBound: 3) == 0

            var oldLines: [String] = (0..<oldLen).map { _ in "L\(rng.nextInt(upperBound: vocabSize))" }
            var newLines = oldLines
            let ops = rng.nextInt(upperBound: 25)
            for _ in 0..<ops {
                let op = rng.nextInt(upperBound: 4)
                if op == 0, !newLines.isEmpty {
                    newLines.remove(at: rng.nextInt(upperBound: newLines.count))
                } else if op == 1 {
                    let pos = rng.nextInt(upperBound: newLines.count + 1)
                    newLines.insert("L\(rng.nextInt(upperBound: vocabSize))", at: pos)
                } else if op == 2, !newLines.isEmpty {
                    newLines[rng.nextInt(upperBound: newLines.count)] = "X\(rng.nextInt(upperBound: vocabSize))"
                } else if newLines.count >= 4 {
                    // Swap two slices to exercise Patience LIS ordering.
                    let a = rng.nextInt(upperBound: newLines.count - 1)
                    let b = rng.nextInt(upperBound: newLines.count - 1)
                    newLines.swapAt(a, b)
                }
            }
            if trial % 15 == 0 { oldLines.append("unique-\(trial)") }

            func encode(_ lines: [String], crlf: Bool, noTrail: Bool) -> Data {
                guard !lines.isEmpty else { return Data() }
                let sep = crlf ? "\r\n" : "\n"
                var text = lines.joined(separator: sep)
                if !noTrail { text += sep }
                return Data(text.utf8)
            }

            assertRoundTrip(
                old: encode(oldLines, crlf: crlfOld, noTrail: noTrailOld),
                new: encode(newLines, crlf: crlfNew, noTrail: noTrailNew)
            )
        }
    }

    func testRealSourceFilePairsRoundTrip() {
        let oldSwift = """
        import Foundation

        public struct Point: Hashable, Sendable {
            public let x: Int
            public let y: Int

            public init(x: Int, y: Int) {
                self.x = x
                self.y = y
            }

            public func offset(dx: Int, dy: Int) -> Point {
                Point(x: x + dx, y: y + dy)
            }
        }

        public func distanceSquared(_ a: Point, _ b: Point) -> Int {
            let dx = a.x - b.x
            let dy = a.y - b.y
            return dx * dx + dy * dy
        }

        public func boundingBox(_ points: [Point]) -> (Point, Point)? {
            guard let first = points.first else { return nil }
            var minX = first.x
            var maxX = first.x
            var minY = first.y
            var maxY = first.y
            for point in points.dropFirst() {
                minX = min(minX, point.x)
                maxX = max(maxX, point.x)
                minY = min(minY, point.y)
                maxY = max(maxY, point.y)
            }
            return (Point(x: minX, y: minY), Point(x: maxX, y: maxY))
        }
        """ + "\n"

        let newSwift = """
        import Foundation

        public struct Point: Hashable, Sendable, CustomStringConvertible {
            public let x: Int
            public let y: Int
            public var description: String { "(\\(x), \\(y))" }

            public init(x: Int, y: Int) {
                self.x = x
                self.y = y
            }

            public func offset(dx: Int, dy: Int) -> Point {
                Point(x: x + dx, y: y + dy)
            }
        }

        public func distanceSquared(_ a: Point, _ b: Point) -> Int {
            let dx = a.x - b.x
            let dy = a.y - b.y
            return dx * dx + dy * dy
        }

        public func manhattanDistance(_ a: Point, _ b: Point) -> Int {
            abs(a.x - b.x) + abs(a.y - b.y)
        }

        public func boundingBox(_ points: [Point]) -> (min: Point, max: Point)? {
            guard let first = points.first else { return nil }
            var minX = first.x
            var maxX = first.x
            var minY = first.y
            var maxY = first.y
            for point in points.dropFirst() {
                minX = min(minX, point.x)
                maxX = max(maxX, point.x)
                minY = min(minY, point.y)
                maxY = max(maxY, point.y)
            }
            return (min: Point(x: minX, y: minY), max: Point(x: maxX, y: maxY))
        }
        """ + "\n"

        let (_, file) = assertRoundTrip(old: Data(oldSwift.utf8), new: Data(newSwift.utf8))
        XCTAssertEqual(file.hunks.count, 3)

        // Also test a Rust file with reordered functions and UTF-8 comments.
        let oldRust = """
        fn alpha() -> i32 {
            // α comment
            let a = 1;
            let b = 2;
            a + b
        }

        fn beta() -> i32 {
            let mut sum = 0;
            for i in 0..10 {
                sum += i;
            }
            sum
        }

        fn gamma() -> i32 {
            42
        }
        """ + "\n"

        let newRust = """
        fn gamma() -> i32 {
            42
        }

        fn alpha() -> i32 {
            // α updated
            let a = 1;
            let b = 3;
            a + b
        }

        fn beta() -> i32 {
            (0..10).sum()
        }
        """ + "\n"

        assertRoundTrip(old: Data(oldRust.utf8), new: Data(newRust.utf8))
    }

    // MARK: - Context merging & splitting

    func testThreeLinesOfContextMergeAtSixAndSplitAtSeven() {
        func makeLines(gap: Int) -> (Data, Data) {
            var old = ["top-1", "top-2", "top-3", "top-4", "old-A"]
            var new = ["top-1", "top-2", "top-3", "top-4", "new-A"]
            for i in 1...gap {
                old.append("mid-\(i)")
                new.append("mid-\(i)")
            }
            old += ["old-B", "bot-1", "bot-2", "bot-3", "bot-4"]
            new += ["new-B", "bot-1", "bot-2", "bot-3", "bot-4"]
            return (Data((old.joined(separator: "\n") + "\n").utf8),
                    Data((new.joined(separator: "\n") + "\n").utf8))
        }

        // 6 unchanged lines between two edits: 3 trailing + 3 leading meet -> 1 merged hunk.
        let (old6, new6) = makeLines(gap: 6)
        let (_, merged) = assertRoundTrip(old: old6, new: new6)
        XCTAssertEqual(merged.hunks.count, 1)
        XCTAssertEqual(merged.hunks[0].id.oldStart, 2) // 3 leading context lines (top-2, top-3, top-4)

        // 7 unchanged lines between two edits: 1 hidden line -> 2 separate hunks.
        let (old7, new7) = makeLines(gap: 7)
        let (_, split) = assertRoundTrip(old: old7, new: new7)
        XCTAssertEqual(split.hunks.count, 2)
        XCTAssertEqual(split.hunks[0].id.oldStart, 2)
        XCTAssertEqual(split.hunks[0].id.oldCount, 7) // 3 before + 1 change + 3 after
        XCTAssertEqual(split.hunks[1].id.oldStart, 10) // line 9 (mid-4) is hidden
        XCTAssertEqual(split.hunks[1].id.oldCount, 7)
    }

    // MARK: - Line endings, empty & absent sides, non-text

    func testMissingFinalNewlineCombinations() {
        // Add final newline.
        let (_, addedNL) = assertRoundTrip(old: Data("a\nb".utf8), new: Data("a\nb\n".utf8))
        XCTAssertEqual(addedNL.hunks[0].lines[1].kind, .deletion)
        XCTAssertTrue(addedNL.hunks[0].lines[1].hasNoFinalNewline)
        XCTAssertEqual(addedNL.hunks[0].lines[2].kind, .addition)
        XCTAssertFalse(addedNL.hunks[0].lines[2].hasNoFinalNewline)

        // Remove final newline.
        let (_, removedNL) = assertRoundTrip(old: Data("a\nb\n".utf8), new: Data("a\nb".utf8))
        XCTAssertFalse(removedNL.hunks[0].lines[1].hasNoFinalNewline)
        XCTAssertTrue(removedNL.hunks[0].lines[2].hasNoFinalNewline)

        // Unchanged final line without newline appears as context with hasNoFinalNewline == true.
        let (_, keptNL) = assertRoundTrip(old: Data("a\nb".utf8), new: Data("x\nb".utf8))
        let lastLine = keptNL.hunks[0].lines.last!
        XCTAssertEqual(lastLine.kind, .context)
        XCTAssertTrue(lastLine.hasNoFinalNewline)

        // Both sides lack final newline and last line changed.
        assertRoundTrip(old: Data("a\nb".utf8), new: Data("a\nc".utf8))

        // Append after missing final newline.
        assertRoundTrip(old: Data("a\nb".utf8), new: Data("a\nb\nc\nd".utf8))

        // Single line without newline.
        assertRoundTrip(old: Data("only".utf8), new: Data("changed".utf8))
        assertRoundTrip(old: Data("only".utf8), new: Data())
        assertRoundTrip(old: Data(), new: Data("only".utf8))
    }

    func testCRLFAndMixedLineEndings() {
        assertRoundTrip(old: Data("a\r\nb\r\nc\r\n".utf8), new: Data("a\r\nx\r\nc\r\n".utf8))

        // CRLF -> LF must detect the line ending change.
        let (doc, crlfToLF) = assertRoundTrip(old: Data("a\r\nb\r\n".utf8), new: Data("a\nb\n".utf8))
        XCTAssertEqual(crlfToLF.hunks.count, 1)
        XCTAssertEqual(doc.text(in: crlfToLF.hunks[0].lines[0].byteRange), "a\r")
        XCTAssertEqual(doc.text(in: crlfToLF.hunks[0].lines[2].byteRange), "a")

        // LF -> CRLF.
        assertRoundTrip(old: Data("a\nb\n".utf8), new: Data("a\r\nb\r\n".utf8))

        // Mixed line endings + missing final newline + bare CR.
        assertRoundTrip(old: Data("a\r\nb\nc\rd".utf8), new: Data("a\r\nb\r\nc\re\r\n".utf8))
    }

    func testEmptyAndAbsentSides() {
        // Added non-empty file (old is nil).
        let (_, added) = assertRoundTrip(old: nil, new: Data("one\ntwo\n".utf8), status: .added)
        XCTAssertEqual(added.hunks.count, 1)
        XCTAssertEqual(added.hunks[0].id.oldStart, 0)
        XCTAssertEqual(added.hunks[0].id.oldCount, 0)
        XCTAssertEqual(added.hunks[0].id.newStart, 1)
        XCTAssertEqual(added.hunks[0].id.newCount, 2)

        // Deleted non-empty file (new is nil).
        let (_, deleted) = assertRoundTrip(old: Data("one\ntwo\n".utf8), new: nil, status: .deleted)
        XCTAssertEqual(deleted.hunks.count, 1)
        XCTAssertEqual(deleted.hunks[0].id.oldStart, 1)
        XCTAssertEqual(deleted.hunks[0].id.oldCount, 2)
        XCTAssertEqual(deleted.hunks[0].id.newStart, 0)
        XCTAssertEqual(deleted.hunks[0].id.newCount, 0)

        // Empty added, empty deleted, both empty, both nil, identical non-empty.
        let (_, emptyAdded) = assertRoundTrip(old: nil, new: Data(), status: .added)
        XCTAssertTrue(emptyAdded.hunks.isEmpty)

        let (_, emptyDeleted) = assertRoundTrip(old: Data(), new: nil, status: .deleted)
        XCTAssertTrue(emptyDeleted.hunks.isEmpty)

        let (_, bothEmpty) = assertRoundTrip(old: Data(), new: Data(), status: .modified)
        XCTAssertTrue(bothEmpty.hunks.isEmpty)

        let (_, bothNil) = assertRoundTrip(old: nil, new: nil, status: .modified)
        XCTAssertTrue(bothNil.hunks.isEmpty)

        let (_, identical) = assertRoundTrip(old: Data("same\nlines\n".utf8), new: Data("same\nlines\n".utf8))
        XCTAssertTrue(identical.hunks.isEmpty)

        // Modified from empty and to empty.
        assertRoundTrip(old: Data(), new: Data("hi\n".utf8), status: .modified)
        assertRoundTrip(old: Data("hi\n".utf8), new: Data(), status: .modified)

        // Missing both file paths produces a file error, matching PatchParser.
        let missingPaths = DiffDocument(files: [
            DiffFileInput(oldPath: nil, newPath: nil, status: .modified,
                          source: .contents(old: Data("a\n".utf8), new: Data("b\n".utf8)))
        ])
        XCTAssertNotNil(missingPaths.files[0].error)
        XCTAssertTrue(missingPaths.files[0].hunks.isEmpty)
    }

    func testNonTextInputProducesUnavailableMessage() {
        let cases: [(Data?, Data?)] = [
            (Data([0xFF, 0xFE]), Data("valid\n".utf8)),
            (Data("valid\n".utf8), Data([0x80, 0x81, 0x0A])),
            (Data([0x61, 0x00, 0x62]), Data("valid\n".utf8)), // NUL byte in valid UTF-8
            (Data("valid\n".utf8), Data([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])),
            (nil, Data([0xFF, 0x00])),
            (Data([0x00]), nil),
        ]
        for (old, new) in cases {
            let doc = DiffDocument(files: [
                DiffFileInput(oldPath: old == nil ? nil : "bin", newPath: new == nil ? nil : "bin",
                              status: .modified, source: .contents(old: old, new: new))
            ])
            let file = doc.files[0]
            XCTAssertNil(file.error)
            XCTAssertTrue(file.isBinary)
            XCTAssertFalse(file.isComputed)
            XCTAssertTrue(file.hunks.isEmpty)
            XCTAssertEqual(file.unavailable?.canCompute, false)
            XCTAssertFalse(file.unavailable?.message.isEmpty ?? true)
            XCTAssertFalse(file.hasCompleteContents)
            XCTAssertNil(doc.fullContent(for: file, side: .old))
            XCTAssertNil(doc.fullContent(for: file, side: .new))
        }
    }

    // MARK: - Gap limit & large files

    func testFullyRewrittenFileWithinAndAboveGapLimit() {
        // Within gap limit: 1,000 + 1,000 = 2,000 <= 4,000, with shared non-unique lines
        // that Myers still finds as unchanged context.
        var withinOld: [String] = []
        var withinNew: [String] = []
        for i in 0..<1_000 {
            if i == 500 || i == 501 {
                withinOld.append("shared")
                withinNew.append("shared")
            } else {
                withinOld.append("old-\(i)")
                withinNew.append("new-\(i)")
            }
        }
        let (_, withinFile) = assertRoundTrip(
            old: Data((withinOld.joined(separator: "\n") + "\n").utf8),
            new: Data((withinNew.joined(separator: "\n") + "\n").utf8),
            checkParserEquivalence: false
        )
        XCTAssertTrue(withinFile.hunks[0].lines.contains { $0.kind == .context })

        // Fully rewritten right at the 4,000-line gap limit (2,000 + 2,000 = 4,000, every line changed).
        let exactLimitOld = Data((0..<2_000).map { "old-at-limit-\($0)\n" }.joined().utf8)
        let exactLimitNew = Data((0..<2_000).map { "new-at-limit-\($0)\n" }.joined().utf8)
        let (_, exactLimit) = assertRoundTrip(old: exactLimitOld, new: exactLimitNew, checkParserEquivalence: false)
        XCTAssertEqual(exactLimit.hunks.count, 1)
        XCTAssertEqual(exactLimit.hunks[0].id.oldCount, 2_000)
        XCTAssertEqual(exactLimit.hunks[0].id.newCount, 2_000)

        // Exceeding gap limit: 2,500 + 2,500 = 5,000 > 4,000, every line distinct -> full replacement.
        let rewrittenOld = Data((0..<2_500).map { "old-line-\($0)\n" }.joined().utf8)
        let rewrittenNew = Data((0..<2_500).map { "new-line-\($0)\n" }.joined().utf8)
        let (_, overLimit) = assertRoundTrip(old: rewrittenOld, new: rewrittenNew, checkParserEquivalence: false)
        XCTAssertEqual(overLimit.hunks.count, 1)
        XCTAssertEqual(overLimit.hunks[0].id.oldCount, 2_500)
        XCTAssertEqual(overLimit.hunks[0].id.newCount, 2_500)
        XCTAssertEqual(overLimit.hunks[0].lines.filter { $0.kind == .deletion }.count, 2_500)
        XCTAssertEqual(overLimit.hunks[0].lines.filter { $0.kind == .addition }.count, 2_500)

        // Exceeding 4,000 total lines with NO unique anchors (repeated lines, changed endpoints):
        // gap limit bounds cost and still produces a valid round-tripping diff.
        let repOld = Data((["first-old"] + Array(repeating: "dup", count: 2_050) + ["last-old"]).joined(separator: "\n").utf8)
        let repNew = Data((["first-new"] + Array(repeating: "dup", count: 2_050) + ["last-new"]).joined(separator: "\n").utf8)
        let (_, overRep) = assertRoundTrip(old: repOld, new: repNew, checkParserEquivalence: false)
        XCTAssertEqual(overRep.hunks.count, 1)
        XCTAssertEqual(overRep.hunks[0].lines.filter { $0.kind == .context }.count, 0)
    }

    func testThreeThousandLineFileOneInTenChangedUsesAnchors() {
        let count = 3_000
        let oldLines = (0..<count).map { "line-\($0)" }
        let newLines = (0..<count).map { $0 % 10 == 0 ? "changed-\($0)" : "line-\($0)" }
        let oldData = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let newData = Data((newLines.joined(separator: "\n") + "\n").utf8)

        let (_, file) = assertRoundTrip(old: oldData, new: newData, checkParserEquivalence: false)
        // Unique anchors split the 6,000 combined lines into small gaps, so only 300 lines change.
        let deletions = file.hunks.flatMap(\.lines).filter { $0.kind == .deletion }.count
        let additions = file.hunks.flatMap(\.lines).filter { $0.kind == .addition }.count
        XCTAssertEqual(deletions, 300)
        XCTAssertEqual(additions, 300)
        XCTAssertEqual(file.hunks.count, 300)
    }
}
