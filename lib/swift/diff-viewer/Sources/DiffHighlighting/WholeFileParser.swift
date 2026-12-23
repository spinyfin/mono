import DiffModel
import Foundation
import SwiftTreeSitter

/// Serial ownership keeps all parser/query objects off the main actor and
/// bounds active parse memory even when many files are requested concurrently.
actor WholeFileParser {
    private var configurations: [HighlightLanguage: LanguageConfiguration] = [:]

    func highlight(_ contents: Data, language: HighlightLanguage) throws -> FileSyntaxHighlights {
        try Task.checkCancellation()
        guard contents.count <= FullFileHighlighter.maximumContentBytes else { throw HighlightError.tooLarge }
        let source = try SyntaxProfile.measure("full.source") { try SourceText(contents) }
        if source.bytes.isEmpty { return FileSyntaxHighlights(spans: [], lineOffsets: [0]) }
        let offsets = try SyntaxProfile.measure("offsets") { try source.utf8Offsets() }
        guard let utf16 = source.text.data(using: .utf16LittleEndian) else { throw HighlightError.invalidUTF8 }
        var colors = [SyntaxColor](repeating: .plain, count: source.bytes.count)
        try paint(source: source, utf16: utf16, offsets: offsets, language: language,
                  range: nil, allowFences: true, colors: &colors)
        try Task.checkCancellation()
        return try SyntaxProfile.measure("full.compact") { try source.compact(colors) }
    }

    /// Highlights one side of a diff hunk under the line-local rules:
    /// 1. Parses the hunk side alone and drops any capture spanning a line break.
    /// 2. Leaves the hunk plain if it contains a multi-line delimiter for `language`.
    /// 3. Leaves Rust hunks plain if any line has an unbalanced `"`.
    /// 4. Leaves parse-error regions plain, and leaves the whole hunk plain when
    ///    error regions cover more than 20% of non-whitespace bytes.
    func highlightHunk(_ rawLines: [ArraySlice<UInt8>], language: HighlightLanguage) throws -> FileSyntaxHighlights {
        try Task.checkCancellation()
        if rawLines.isEmpty { return FileSyntaxHighlights(spans: [], lineOffsets: [0]) }
        let plain = FileSyntaxHighlights(spans: [], lineOffsets: [Int](repeating: 0, count: rawLines.count + 1))

        let lines = rawLines.map { line -> ArraySlice<UInt8> in
            line.last == 13 ? line.dropLast() : line
        }
        guard !HunkDelimiterRules.shouldLeaveHunkPlain(lines, language: language) else { return plain }

        let (buffer, strippedPrefixes) = Self.prepareHunkBuffer(lines, language: language)
        guard buffer.count <= FullFileHighlighter.maximumContentBytes else { return plain }
        guard let source = try? SourceText(buffer) else { return plain }
        guard source.lines.count == lines.count else { return plain }

        let totalNonWhitespace = source.bytes.reduce(0) { count, byte in
            Self.isASCIIWhitespace(byte) ? count : count + 1
        }
        guard totalNonWhitespace > 0 else { return plain }

        var (colors, errorNonWhitespace) = try parseAndScoreHunk(source: source, originalByteCount: source.bytes.count,
                                                                 language: language)

        // When a hunk is truncated before a closing `}`, `)`, or `]`, tree-sitter
        // often wraps the entire unclosed block in an ERROR node. Retry with
        // synthetic closing delimiters appended past the hunk's bytes and keep
        // the result only if it strictly reduces errors on the original bytes.
        if errorNonWhitespace > 0,
           let suffix = Self.syntheticClosingSuffix(for: lines, language: language),
           buffer.count + suffix.count <= FullFileHighlighter.maximumContentBytes
        {
            var extended = buffer
            extended.append(contentsOf: suffix)
            if let extendedSource = try? SourceText(extended) {
                let (retryColors, retryErrors) = try parseAndScoreHunk(
                    source: extendedSource, originalByteRange: 0..<source.bytes.count, language: language
                )
                if retryErrors < errorNonWhitespace {
                    colors = retryColors
                    errorNonWhitespace = retryErrors
                }
            }
        }

        // In TSX, adjacent sibling JSX elements inside a parent tag (e.g. two
        // `<span>...</span>` lines) fail to parse at top level without a fragment
        // wrapper because `<` is parsed as a binary operator. Retry wrapped in
        // `<>...</>` and keep only if it strictly reduces errors.
        if errorNonWhitespace > 0,
           language == .tsx,
           source.bytes.first(where: { !Self.isASCIIWhitespace($0) }) == 0x3C, // <
           let (retryColors, retryErrors) = try parseWrappedHunk(
               buffer, originalByteCount: source.bytes.count,
               prefix: Data("<>\n".utf8), suffix: Data("</>\n".utf8), language: language
           ),
           retryErrors < errorNonWhitespace
        {
            colors = retryColors
            errorNonWhitespace = retryErrors
        }

        // A mid-block `.proto` hunk needs its enclosing block reopened.
        if errorNonWhitespace > 0, language == .proto {
            for wrapper in ProtoHunkWrappers.candidates(for: lines) {
                if let (retryColors, retryErrors) = try parseWrappedHunk(
                    buffer, originalByteCount: source.bytes.count,
                    prefix: wrapper.prefix, suffix: wrapper.suffix, language: language
                ), retryErrors < errorNonWhitespace {
                    colors = retryColors
                    errorNonWhitespace = retryErrors
                }
                if errorNonWhitespace == 0 { break }
            }
        }

        // Strictly more than 20% of non-whitespace bytes in parse-error regions -> whole hunk plain.
        if errorNonWhitespace * 5 > totalNonWhitespace {
            return plain
        }

        let compacted = try SyntaxProfile.measure("hunk.compact") { try source.compact(colors) }
        return Self.shiftSpans(compacted, by: strippedPrefixes)
    }

    /// Parses `buffer` between `prefix` and `suffix`, scoring only its own bytes.
    private func parseWrappedHunk(_ buffer: Data, originalByteCount: Int, prefix: Data, suffix: Data,
                                  language: HighlightLanguage) throws -> ([SyntaxColor], Int)? {
        guard buffer.count + prefix.count + suffix.count <= FullFileHighlighter.maximumContentBytes else { return nil }
        var wrapped = prefix
        wrapped.append(buffer)
        wrapped.append(suffix)
        guard let wrappedSource = try? SourceText(wrapped) else { return nil }
        return try parseAndScoreHunk(
            source: wrappedSource, originalByteRange: prefix.count..<(prefix.count + originalByteCount),
            language: language
        )
    }

    private func parseAndScoreHunk(source: SourceText, originalByteCount: Int,
                                   language: HighlightLanguage) throws -> ([SyntaxColor], Int) {
        try parseAndScoreHunk(source: source, originalByteRange: 0..<originalByteCount, language: language)
    }

    private func parseAndScoreHunk(source: SourceText, originalByteRange: Range<Int>,
                                   language: HighlightLanguage) throws -> ([SyntaxColor], Int) {
        let offsets = try SyntaxProfile.measure("offsets") { try source.utf8Offsets() }
        guard let utf16 = source.text.data(using: .utf16LittleEndian) else {
            return ([SyntaxColor](repeating: .plain, count: originalByteRange.count), originalByteRange.count)
        }
        var colors = [SyntaxColor](repeating: .plain, count: source.bytes.count)
        var errorMask = [Bool](repeating: false, count: source.bytes.count)

        try paintHunk(source: source, utf16: utf16, offsets: offsets, language: language,
                      range: nil, colors: &colors, errorMask: &errorMask)
        try Task.checkCancellation()

        var errorNonWhitespace = 0
        for index in originalByteRange where errorMask[index] {
            colors[index] = .plain
            if !Self.isASCIIWhitespace(source.bytes[index]) {
                errorNonWhitespace += 1
            }
        }
        let originalColors = originalByteRange == 0..<colors.count ? colors : Array(colors[originalByteRange])
        return (originalColors, errorNonWhitespace)
    }

    private func configuration(_ language: HighlightLanguage) throws -> LanguageConfiguration {
        if let existing = configurations[language] { return existing }
        let config = try SyntaxProfile.measure("grammar") { try language.makeLanguageConfiguration() }
        configurations[language] = config
        return config
    }

    private func paint(source: SourceText, utf16: Data, offsets: [Int], language: HighlightLanguage,
                       range: TSRange?, allowFences: Bool, colors: inout [SyntaxColor]) throws {
        try Task.checkCancellation()
        let config = try configuration(language)
        guard let (tree, root) = try SyntaxProfile.measure("full.parse", { try parseTree(utf16: utf16, language: language, range: range) }) else {
            throw HighlightError.parseFailed
        }
        let context = try Self.paintCaptures(
            source: source, offsets: offsets, config: config, tree: tree, root: root, phase: "full", colors: &colors
        )
        guard let query = config.queries[.injections] else { return }
        for match in query.execute(node: root, in: tree).resolve(with: context) {
            try Task.checkCancellation()
            guard let injection = match.injection(with: context.textProvider),
                  let nested = HighlightLanguage(name: injection.name),
                  (allowFences && nested != .proto) || nested == .markdownInline else { continue }
            // Inline ranges and supported fences use original-file coordinates.
            // Fences are highlighted one level deep. A Markdown fence can still
            // use its inline grammar, but cannot inject another fenced language.
            // Protocol Buffers applies to `.proto` files only, not to fences.
            try paint(source: source, utf16: utf16, offsets: offsets, language: nested,
                      range: injection.tsRange, allowFences: false, colors: &colors)
        }
    }

    private func paintHunk(source: SourceText, utf16: Data, offsets: [Int], language: HighlightLanguage,
                           range: TSRange?, colors: inout [SyntaxColor], errorMask: inout [Bool]) throws {
        try Task.checkCancellation()
        let config = try configuration(language)
        guard let (tree, root) = try SyntaxProfile.measure("hunk.parse", { try parseTree(utf16: utf16, language: language, range: range) }) else {
            return
        }

        try Self.markErrorRegions(node: root, offsets: offsets, errorMask: &errorMask)

        let context = try Self.paintCaptures(
            source: source, offsets: offsets, config: config, tree: tree, root: root, phase: "hunk",
            errorMask: errorMask, colors: &colors,
            filter: { !Self.spansLineBreak(source.bytes, start: $0.lowerBound, end: $0.upperBound) }
        )

        // In hunk-only mode, Markdown still runs inline grammar for single-line inline
        // constructs, never fenced code injections (fences are rejected by Rule 2 anyway).
        guard language == .markdown, let query = config.queries[.injections] else { return }
        for match in query.execute(node: root, in: tree).resolve(with: context) {
            try Task.checkCancellation()
            guard let injection = match.injection(with: context.textProvider),
                  let nested = HighlightLanguage(name: injection.name),
                  nested == .markdownInline else { continue }
            try paintHunk(source: source, utf16: utf16, offsets: offsets, language: nested,
                          range: injection.tsRange, colors: &colors, errorMask: &errorMask)
        }
    }

    /// Applies the same query ordering and offset mapping to full files and hunks.
    private static func paintCaptures(
        source: SourceText, offsets: [Int], config: LanguageConfiguration,
        tree: MutableTree, root: Node, phase: String, errorMask: [Bool]? = nil,
        colors: inout [SyntaxColor], filter: (Range<Int>) -> Bool = { _ in true }
    ) throws -> SwiftTreeSitter.Predicate.Context {
        let text = source.text as NSString
        let context = SwiftTreeSitter.Predicate.Context(textProvider: { range, _ in
            guard range.location != NSNotFound, NSMaxRange(range) <= text.length else { return nil }
            return text.substring(with: range)
        })
        if let query = config.queries[.highlights] {
            let palette = CapturePalette(query)
            var captures: [QueryCapture] = []
            try SyntaxProfile.measure(phase + ".query") {
                for match in query.execute(node: root, in: tree).resolve(with: context) {
                    try Task.checkCancellation()
                    captures.append(contentsOf: match.captures)
                }
            }
            // Broad captures paint first; nested and later query patterns can
            // override them. `@none` explicitly clears a broad capture.
            let prepared = SyntaxProfile.measure(phase + ".prepare") {
                captures.map { PaintCapture($0, palette: palette) }
            }
            let sorted = SyntaxProfile.measure(phase + ".sort") { prepared.sorted(by: PaintCapture.precedes) }
            try SyntaxProfile.measure(phase + ".paint") {
                for capture in sorted {
                    try Task.checkCancellation()
                    guard let color = capture.color else { continue }
                    let range = capture.range
                    let start = range.location
                    let end = NSMaxRange(range)
                    guard start >= 0, end < offsets.count, offsets[start] >= 0, offsets[end] >= 0 else { continue }
                    let bytes = offsets[start]..<offsets[end]
                    guard !bytes.isEmpty, filter(bytes) else { continue }
                    for byte in bytes where errorMask?[byte] != true { colors[byte] = color }
                }
            }
        }
        return context
    }

    private func parseTree(utf16: Data, language: HighlightLanguage, range: TSRange?) throws -> (MutableTree, Node)? {
        let parser = Parser()
        try parser.setLanguage(language.treeSitterLanguage)
        if let range { parser.includedRanges = [range] }
        // The read callback is also a cancellation checkpoint during C parsing.
        let tree = parser.parse(tree: nil as Tree?) { offset, _ in
            guard !Task.isCancelled, offset < utf16.count else { return nil }
            return utf16.subdata(in: offset..<min(offset + 4096, utf16.count))
        }
        try Task.checkCancellation()
        guard let tree, let root = tree.rootNode else { return nil }
        return (tree, root)
    }

    private static func markErrorRegions(node: Node, offsets: [Int], errorMask: inout [Bool]) throws {
        try Task.checkCancellation()
        guard node.hasError else { return }
        if node.nodeType == "ERROR" {
            let start = node.range.location
            let end = NSMaxRange(node.range)
            if start >= 0, end < offsets.count, offsets[start] >= 0, offsets[end] >= 0 {
                let startByte = offsets[start]
                let endByte = offsets[end]
                if startByte < endByte {
                    for byte in startByte..<endByte {
                        errorMask[byte] = true
                    }
                }
            }
            return
        }
        for index in 0..<node.childCount {
            if let child = node.child(at: index) {
                try markErrorRegions(node: child, offsets: offsets, errorMask: &errorMask)
            }
        }
    }

    /// Returns true if the byte range covers content on more than one line.
    /// A single trailing `\n` (or `\r\n`) at the end of a single-line token does
    /// not count as spanning into a second line.
    private static func spansLineBreak(_ bytes: [UInt8], start: Int, end: Int) -> Bool {
        var trimmedEnd = end
        if trimmedEnd > start, bytes[trimmedEnd - 1] == 10 {
            trimmedEnd -= 1
            if trimmedEnd > start, bytes[trimmedEnd - 1] == 13 {
                trimmedEnd -= 1
            }
        }
        var index = start
        while index < trimmedEnd {
            if bytes[index] == 10 { return true }
            index += 1
        }
        return false
    }

    private static func isASCIIWhitespace(_ byte: UInt8) -> Bool {
        byte == 0x20 || byte == 0x09 || byte == 0x0D || byte == 0x0A
    }

    /// Dedents indentation-sensitive languages by the common leading whitespace
    /// across non-blank lines so mid-block hunks parse cleanly without top-level
    /// unexpected-INDENT errors.
    private static func prepareHunkBuffer(_ lines: [ArraySlice<UInt8>],
                                          language: HighlightLanguage) -> (Data, [Int]) {
        let shouldDedent: Bool
        switch language {
        case .python, .starlark, .yaml:
            shouldDedent = true
        case .rust, .swift, .typeScript, .tsx, .markdown, .markdownInline, .proto:
            shouldDedent = false
        }

        let commonPrefixCount: Int
        if shouldDedent {
            var commonPrefix: [UInt8]?
            for line in lines {
                let indentCount = leadingIndentCount(line)
                guard indentCount < line.count else { continue } // skip blank lines
                let indent = Array(line[line.startIndex..<(line.startIndex + indentCount)])
                if let existing = commonPrefix {
                    var shared = 0
                    let limit = min(existing.count, indent.count)
                    while shared < limit, existing[shared] == indent[shared] {
                        shared += 1
                    }
                    commonPrefix = Array(existing.prefix(shared))
                    if shared == 0 { break }
                } else {
                    commonPrefix = indent
                }
            }
            commonPrefixCount = commonPrefix?.count ?? 0
        } else {
            commonPrefixCount = 0
        }

        var buffer = Data()
        var stripped = [Int]()
        stripped.reserveCapacity(lines.count)
        for line in lines {
            if commonPrefixCount > 0, leadingIndentCount(line) < line.count {
                let drop = min(commonPrefixCount, line.count)
                buffer.append(contentsOf: line[(line.startIndex + drop)..<line.endIndex])
                stripped.append(drop)
            } else {
                buffer.append(contentsOf: line)
                stripped.append(0)
            }
            buffer.append(10) // LF terminator guarantees exact 1:1 line mapping
        }
        return (buffer, stripped)
    }

    private static func leadingIndentCount(_ line: ArraySlice<UInt8>) -> Int {
        var count = 0
        for byte in line {
            if byte == 0x20 || byte == 0x09 {
                count += 1
            } else {
                break
            }
        }
        return count
    }

    private static func shiftSpans(_ highlights: FileSyntaxHighlights, by prefixes: [Int]) -> FileSyntaxHighlights {
        guard prefixes.contains(where: { $0 > 0 }) else { return highlights }
        var shifted = [SyntaxSpan]()
        shifted.reserveCapacity(highlights.spans.count)
        for lineIndex in 0..<highlights.lineCount {
            let delta = UInt32(prefixes[lineIndex])
            for span in highlights[lineIndex + 1] {
                shifted.append(SyntaxSpan(start: span.start + delta, length: span.length, color: span.color))
            }
        }
        return FileSyntaxHighlights(spans: shifted, lineOffsets: highlights.lineOffsets)
    }

    /// Computes synthetic closing delimiters for brackets opened inside the hunk
    /// that remain unclosed at the end of the hunk (for example a function body
    /// truncated by the hunk boundary). Returns `nil` when no closers are needed.
    private static func syntheticClosingSuffix(for lines: [ArraySlice<UInt8>],
                                               language: HighlightLanguage) -> [UInt8]? {
        enum CommentStyle { case slashSlash, hash, none }
        let commentStyle: CommentStyle
        let supportsSingleQuotedStrings: Bool
        switch language {
        case .rust, .swift:
            commentStyle = .slashSlash
            supportsSingleQuotedStrings = false
        case .typeScript, .tsx, .proto:
            commentStyle = .slashSlash
            supportsSingleQuotedStrings = true
        case .python, .starlark:
            commentStyle = .hash
            supportsSingleQuotedStrings = true
        case .yaml, .markdown, .markdownInline:
            return nil
        }

        var stack: [UInt8] = []
        for line in lines {
            var index = line.startIndex
            let end = line.endIndex
            var inDouble = false
            var inSingle = false
            while index < end {
                let byte = line[index]
                if inDouble {
                    if byte == 0x5C { index = min(index + 2, end); continue }
                    if byte == 0x22 { inDouble = false }
                    index += 1
                    continue
                }
                if inSingle {
                    if byte == 0x5C { index = min(index + 2, end); continue }
                    if byte == 0x27 { inSingle = false }
                    index += 1
                    continue
                }
                if commentStyle == .slashSlash, byte == 0x2F, index + 1 < end, line[index + 1] == 0x2F {
                    break
                }
                if commentStyle == .hash, byte == 0x23 {
                    break
                }
                if byte == 0x22 {
                    inDouble = true
                    index += 1
                    continue
                }
                if byte == 0x27 {
                    if supportsSingleQuotedStrings {
                        inSingle = true
                        index += 1
                        continue
                    }
                    // Rust character literal (e.g. `'{'`, `'\''`): skip without misreading lifetimes like `'a`.
                    if language == .rust {
                        if index + 3 < end, line[index + 1] == 0x5C, line[index + 3] == 0x27 {
                            index += 4
                            continue
                        }
                        if index + 2 < end, line[index + 2] == 0x27 {
                            index += 3
                            continue
                        }
                    }
                }
                switch byte {
                case 0x7B: stack.append(0x7D) // { -> }
                case 0x28: stack.append(0x29) // ( -> )
                case 0x5B: stack.append(0x5D) // [ -> ]
                case 0x7D, 0x29, 0x5D:
                    if stack.last == byte {
                        stack.removeLast()
                    }
                default:
                    break
                }
                index += 1
            }
        }

        guard !stack.isEmpty, stack.count <= 16 else { return nil }
        var suffix: [UInt8] = []
        suffix.reserveCapacity(stack.count * 2)
        for closer in stack.reversed() {
            suffix.append(closer)
            suffix.append(10)
        }
        return suffix
    }
}
