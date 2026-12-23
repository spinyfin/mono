import DiffHighlighting
import DiffModel
import Foundation
import XCTest

/// Verifies that hunk-only highlighting agrees with full-file highlighting on
/// at least 98% of coloured characters across checked-in fixtures for every
/// supported language, including hunks starting inside multi-line constructs.
@MainActor
final class HunkAgreementTests: XCTestCase {
    private static let minimumAgreement = 0.98

    private struct FixtureSpec {
        let language: HighlightLanguage
        let fileName: String
        /// 1-based line numbers inside multi-line constructs where a hunk starts
        /// and extends past the construct's closing delimiter.
        let multilineBoundaryStarts: [Int]
    }

    /// Exhaustive mapping over `HighlightLanguage` so adding a new user-facing
    /// language requires adding its fixture here.
    private static func fixtureSpec(for language: HighlightLanguage) -> FixtureSpec? {
        switch language {
        case .rust:
            // Block comment (10..18), raw string (44..51), ordinary multi-line string (56..59),
            // byte raw string (64..68).
            FixtureSpec(language: .rust, fileName: "sample.rs", multilineBoundaryStarts: [12, 46, 57, 65])
        case .swift:
            // Nested block comment (16..23), triple-quoted string (50..56),
            // extended triple-quoted string (61..65).
            FixtureSpec(language: .swift, fileName: "sample.swift", multilineBoundaryStarts: [18, 52, 62])
        case .typeScript:
            // JSDoc block comment (8..16), template literal (43..49), secondary block comment (53..56).
            FixtureSpec(language: .typeScript, fileName: "sample.ts", multilineBoundaryStarts: [11, 45, 54])
        case .tsx:
            // Block comment (8..12), template literal (32..37).
            FixtureSpec(language: .tsx, fileName: "sample.tsx", multilineBoundaryStarts: [9, 34])
        case .python:
            // Triple double-quoted docstring (7..13), triple single-quoted string (34..39).
            FixtureSpec(language: .python, fileName: "sample.py", multilineBoundaryStarts: [9, 36])
        case .yaml:
            // Literal block scalar (20..24), folded block scalar (26..29),
            // multi-line double-quoted scalar (31..33).
            FixtureSpec(language: .yaml, fileName: "sample.yaml", multilineBoundaryStarts: [21, 27, 32])
        case .markdown:
            // Rust fence (17..23), Python fence (29..35), HTML comment (37..41).
            FixtureSpec(language: .markdown, fileName: "sample.md", multilineBoundaryStarts: [19, 31, 38])
        case .starlark:
            // Triple double-quoted docstring (8..20), multi-line template string (46..51),
            // triple single-quoted string (72..76).
            FixtureSpec(language: .starlark, fileName: "sample.bzl", multilineBoundaryStarts: [15, 47, 73])
        case .proto:
            // Leading block comment (3..6), block comment inside a message (26..29).
            FixtureSpec(language: .proto, fileName: "sample.proto", multilineBoundaryStarts: [4, 27])
        case .markdownInline:
            // Sub-grammar injected by `.markdown`, not a standalone file language.
            nil
        }
    }

    private func splitLines(_ data: Data) throws -> [String] {
        let text = try XCTUnwrap(String(data: data, encoding: .utf8))
        var lines = text.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        if lines.last == "" { lines.removeLast() }
        return lines
    }

    private func colorMap(for spans: ArraySlice<SyntaxSpan>, byteCount: Int) -> [SyntaxColor] {
        var colors = [SyntaxColor](repeating: .plain, count: byteCount)
        for span in spans {
            let start = Int(span.start)
            let end = min(start + Int(span.length), byteCount)
            guard start < end else { continue }
            for index in start..<end { colors[index] = span.color }
        }
        return colors
    }

    private struct AgreementTotals {
        var matched = 0
        var colored = 0
        var fullColored = 0
        var mismatches: [String] = []

        var ratio: Double {
            colored == 0 ? 1.0 : Double(matched) / Double(colored)
        }
    }

    private func compareHunk(
        lines: [String],
        startLine: Int,
        full: FileSyntaxHighlights,
        hunk: FileSyntaxHighlights,
        language: HighlightLanguage,
        totals: inout AgreementTotals
    ) {
        for offset in 0..<lines.count {
            let lineNumber = startLine + offset
            let byteCount = lines[offset].utf8.count
            let fullColors = colorMap(for: full[lineNumber], byteCount: byteCount)
            let hunkColors = colorMap(for: hunk[offset + 1], byteCount: byteCount)
            for byte in 0..<byteCount {
                if fullColors[byte] != .plain {
                    totals.fullColored += 1
                }
                guard hunkColors[byte] != .plain else { continue }
                totals.colored += 1
                if hunkColors[byte] == fullColors[byte] {
                    totals.matched += 1
                } else if totals.mismatches.count < 10 {
                    totals.mismatches.append(
                        "\(language.rawValue) hunk@\(startLine) line \(lineNumber) byte \(byte): hunk=\(hunkColors[byte]) full=\(fullColors[byte]) text=\(lines[offset])"
                    )
                }
            }
        }
    }

    func testHunkOnlyAgreesWithFullFileAboveThresholdAcrossAllSupportedLanguages() async throws {
        let fullHighlighter = FullFileHighlighter()
        let hunkHighlighter = HunkHighlighter()
        let specs = HighlightLanguage.allCases.compactMap(Self.fixtureSpec(for:))
        XCTAssertFalse(specs.isEmpty)

        var overall = AgreementTotals()

        for spec in specs {
            let data = try loadFixture(spec.fileName)
            let lines = try splitLines(data)
            XCTAssertGreaterThanOrEqual(lines.count, 30, "Fixture \(spec.fileName) should be substantial")

            let full = try await fullHighlighter.highlight(contents: data, language: spec.language)
            var languageTotals = AgreementTotals()

            // 1. Sliding window hunks starting at every line in the file (window size 5)
            // to cover normal code, mid-block hunks, multi-line construct interiors, and
            // delimiter crossings.
            let windowSize = 5
            for start in 0..<lines.count {
                let end = min(start + windowSize, lines.count)
                let slice = Array(lines[start..<end])
                let hunk = try await hunkHighlighter.highlightHunk(lines: slice, language: spec.language)
                compareHunk(lines: slice, startLine: start + 1, full: full, hunk: hunk,
                            language: spec.language, totals: &languageTotals)
            }

            // 2. Explicit hunks starting inside every multi-line construct and crossing
            // past its closing delimiter into normal code.
            for boundaryStart in spec.multilineBoundaryStarts {
                let startIndex = boundaryStart - 1
                let endIndex = min(startIndex + 8, lines.count)
                XCTAssertLessThan(startIndex, lines.count, "Invalid boundary start \(boundaryStart) in \(spec.fileName)")
                let slice = Array(lines[startIndex..<endIndex])
                let hunk = try await hunkHighlighter.highlightHunk(lines: slice, language: spec.language)

                var boundaryTotals = AgreementTotals()
                compareHunk(lines: slice, startLine: boundaryStart, full: full, hunk: hunk,
                            language: spec.language, totals: &boundaryTotals)
                XCTAssertEqual(
                    boundaryTotals.colored, 0,
                    "Boundary hunk at \(spec.fileName):\(boundaryStart) crossing a multi-line delimiter must stay plain; mismatches: \(boundaryTotals.mismatches)"
                )
            }

            XCTAssertGreaterThan(
                languageTotals.colored, 0,
                "Hunk-only highlighter produced zero colour for \(spec.fileName)"
            )
            XCTAssertGreaterThanOrEqual(
                languageTotals.ratio, Self.minimumAgreement,
                String(
                    format: "%@ agreement %.2f%% (%d/%d) below %.0f%%; sample mismatches:\n%@",
                    spec.language.rawValue,
                    languageTotals.ratio * 100,
                    languageTotals.matched,
                    languageTotals.colored,
                    Self.minimumAgreement * 100,
                    languageTotals.mismatches.joined(separator: "\n")
                )
            )

            print(String(
                format: "[HunkAgreement] %-10s %.2f%% (%d/%d coloured, full=%d)",
                (spec.language.rawValue as NSString).utf8String!,
                languageTotals.ratio * 100,
                languageTotals.matched,
                languageTotals.colored,
                languageTotals.fullColored
            ))

            overall.matched += languageTotals.matched
            overall.colored += languageTotals.colored
            overall.fullColored += languageTotals.fullColored
            overall.mismatches.append(contentsOf: languageTotals.mismatches)
        }

        print(String(
            format: "[HunkAgreement] OVERALL    %.2f%% (%d/%d coloured, full=%d)",
            overall.ratio * 100,
            overall.matched,
            overall.colored,
            overall.fullColored
        ))

        XCTAssertGreaterThanOrEqual(
            overall.ratio, Self.minimumAgreement,
            String(
                format: "Overall agreement %.2f%% (%d/%d) below %.0f%%",
                overall.ratio * 100,
                overall.matched,
                overall.colored,
                Self.minimumAgreement * 100
            )
        )
    }

    func testDiffHunkAgreementThroughDiffHighlighterFallback() async throws {
        let data = try loadFixture("sample.rs")
        let oldLines = try splitLines(data)
        var newLines = oldLines
        // Modify a normal function line while keeping the surrounding file intact.
        guard let targetIndex = newLines.firstIndex(where: { $0.contains("let normalized =") }) else {
            XCTFail("Expected target line in sample.rs")
            return
        }
        newLines[targetIndex] = "    let normalized = if requested == 0 { 2 } else { requested };"
        let newData = Data((newLines.joined(separator: "\n") + "\n").utf8)

        let doc = DiffDocument(files: [
            DiffFileInput(oldPath: "sample.rs", newPath: "sample.rs", status: .modified,
                          source: .contents(old: data, new: newData)),
        ])
        let file = doc.files[0].id
        let full = try await FullFileHighlighter().highlights(
            document: doc, file: file, oldContents: data, newContents: newData, language: "rust"
        )
        let fallback = try await DiffHighlighter().highlights(
            document: doc, file: file, oldContents: nil, newContents: nil, language: "rust"
        )

        XCTAssertEqual(fallback.oldStatus, .missing)
        XCTAssertEqual(fallback.newStatus, .missing)
        XCTAssertFalse(fallback.lines.isEmpty)

        var matched = 0
        var colored = 0
        for (address, hunkSpans) in fallback.lines {
            let fullSpans = full.lines[address] ?? []
            let lineText = address.side == .old ? oldLines[address.lineNumber - 1] : newLines[address.lineNumber - 1]
            let byteCount = lineText.utf8.count
            let fullColors = colorMap(for: fullSpans[...], byteCount: byteCount)
            let hunkColors = colorMap(for: hunkSpans[...], byteCount: byteCount)
            for byte in 0..<byteCount where hunkColors[byte] != .plain {
                colored += 1
                if hunkColors[byte] == fullColors[byte] { matched += 1 }
            }
        }
        XCTAssertGreaterThan(colored, 0)
        XCTAssertGreaterThanOrEqual(Double(matched) / Double(colored), Self.minimumAgreement)
    }
}

/// Reads a checked-in file from `Fixtures/`, under Bazel or from the source tree.
@MainActor
func loadFixture(_ fileName: String) throws -> Data {
    let env = ProcessInfo.processInfo.environment
    if let srcdir = env["TEST_SRCDIR"] {
        let workspace = try XCTUnwrap(env["TEST_WORKSPACE"], "TEST_WORKSPACE is required with TEST_SRCDIR")
        let url = URL(fileURLWithPath: srcdir)
            .appendingPathComponent(workspace)
            .appendingPathComponent("lib/swift/diff-viewer/Tests/DiffHighlighting/Fixtures")
            .appendingPathComponent(fileName)
        return try Data(contentsOf: url)
    }
    let fallback = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .appendingPathComponent("Fixtures")
        .appendingPathComponent(fileName)
    return try Data(contentsOf: fallback)
}
