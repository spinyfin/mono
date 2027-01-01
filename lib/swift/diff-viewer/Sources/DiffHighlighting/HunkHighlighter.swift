import DiffModel
import Foundation

/// Hunk-only syntax highlighting under the line-local rule.
///
/// Used when full file contents are missing, oversized, invalid UTF-8, or
/// rejected by patch verification. Keeps only colour that a single line can
/// justify and leaves a hunk plain whenever it contains a multi-line delimiter
/// or excessive parse errors.
public actor HunkHighlighter: SyntaxHighlighting {
    private let parser: WholeFileParser

    public init() {
        parser = WholeFileParser()
    }

    init(parser: WholeFileParser) {
        self.parser = parser
    }

    /// Highlights one side of a single hunk under the line-local rules.
    /// Line indices in the returned `FileSyntaxHighlights` are 1-based over `lines`.
    public func highlightHunk(lines: [String], language: HighlightLanguage) async throws -> FileSyntaxHighlights {
        try Task.checkCancellation()
        let slices = lines.map { Array($0.utf8)[...] }
        return try await parser.highlightHunk(slices, language: language)
    }

    /// Highlights every hunk of `file` using hunk-only rules without full file contents.
    public func highlights(document: DiffDocument, file id: DiffFileID,
                           language name: String) async throws -> DiffSyntaxHighlights {
        try Task.checkCancellation()
        guard let file = document.files.first(where: { $0.id == id }),
              file.error == nil, file.unavailable == nil, !file.isBinary else {
            return DiffSyntaxHighlights(lines: [:], oldStatus: .unavailable, newStatus: .unavailable)
        }
        guard let language = HighlightLanguage(name: name) else {
            return DiffSyntaxHighlights(lines: [:], oldStatus: .unsupportedLanguage, newStatus: .unsupportedLanguage)
        }
        let lines = try await highlightHunks(in: file, document: document, language: language,
                                             includeOld: true, includeNew: true)
        return DiffSyntaxHighlights(lines: lines, oldStatus: .missing, newStatus: .missing)
    }

    /// Conforms to `SyntaxHighlighting` by ignoring supplied full contents and
    /// colouring hunks cautiously under the line-local rules.
    public func highlights(document: DiffDocument, file id: DiffFileID, oldContents _: Data?,
                           newContents _: Data?, language name: String) async throws -> DiffSyntaxHighlights {
        try await highlights(document: document, file: id, language: name)
    }

    func highlightHunks(in file: DiffFile, document: DiffDocument, language: HighlightLanguage,
                        includeOld: Bool, includeNew: Bool) async throws -> [DiffLineAddress: [SyntaxSpan]] {
        var result: [DiffLineAddress: [SyntaxSpan]] = [:]
        for hunk in file.hunks {
            try Task.checkCancellation()
            // Check every line of the hunk (old, new, and context) for multi-line
            // delimiters so a hunk that deletes or adds a closing delimiter cannot
            // mis-colour the opposite side.
            let allLines = hunk.lines.map { line -> ArraySlice<UInt8> in
                let slice = document.bytes[line.byteRange]
                return slice.last == 13 ? slice.dropLast() : slice
            }
            if HunkDelimiterRules.shouldLeaveHunkPlain(allLines, language: language) {
                continue
            }

            if includeOld {
                var oldSlices: [ArraySlice<UInt8>] = []
                var deletionTargets: [(index: Int, address: DiffLineAddress)] = []
                for line in hunk.lines {
                    guard let address = line.address(in: file.id, side: .old) else { continue }
                    let idx = oldSlices.count
                    oldSlices.append(document.bytes[line.byteRange])
                    if line.kind == .deletion {
                        deletionTargets.append((idx, address))
                    }
                }
                if !deletionTargets.isEmpty {
                    let highlights = try await parser.highlightHunk(oldSlices, language: language)
                    for target in deletionTargets {
                        let spans = highlights[target.index + 1]
                        if !spans.isEmpty { result[target.address] = Array(spans) }
                    }
                }
            }

            if includeNew {
                var newSlices: [ArraySlice<UInt8>] = []
                var newTargets: [(index: Int, address: DiffLineAddress)] = []
                for line in hunk.lines {
                    guard let address = line.address(in: file.id, side: .new) else { continue }
                    let idx = newSlices.count
                    newSlices.append(document.bytes[line.byteRange])
                    if line.kind == .addition || line.kind == .context {
                        newTargets.append((idx, address))
                    }
                }
                if !newTargets.isEmpty {
                    let highlights = try await parser.highlightHunk(newSlices, language: language)
                    for target in newTargets {
                        let spans = highlights[target.index + 1]
                        if !spans.isEmpty { result[target.address] = Array(spans) }
                    }
                }
            }
        }
        return result
    }
}

/// Complete diff highlighter that uses verified full-file contents when available
/// and falls back to `HunkHighlighter` for any side that is missing, oversized,
/// invalid UTF-8, or rejected by patch verification.
///
/// The returned `oldStatus` and `newStatus` always reflect full-file verification
/// so callers can still observe and report content rejections.
public actor DiffHighlighter: SyntaxHighlighting {
    private let full: FullFileHighlighter
    private let hunk: HunkHighlighter

    public init(cacheByteLimit: Int = FullFileHighlighter.defaultCacheBytes) {
        let sharedParser = WholeFileParser()
        full = FullFileHighlighter(cacheByteLimit: cacheByteLimit, parser: sharedParser)
        hunk = HunkHighlighter(parser: sharedParser)
    }

    public func highlight(contents: Data, language: HighlightLanguage) async throws -> FileSyntaxHighlights {
        try await full.highlight(contents: contents, language: language)
    }

    public func highlightHunk(lines: [String], language: HighlightLanguage) async throws -> FileSyntaxHighlights {
        try await hunk.highlightHunk(lines: lines, language: language)
    }

    public func highlights(document: DiffDocument, file id: DiffFileID, oldContents: Data?,
                           newContents: Data?, language name: String) async throws -> DiffSyntaxHighlights {
        try await highlights(document: document, file: id, oldContents: oldContents,
                             newContents: newContents, language: name, includingContext: true)
    }

    public func highlights(document: DiffDocument, file id: DiffFileID, oldContents: Data?,
                           newContents: Data?, language name: String,
                           includingContext: Bool) async throws -> DiffSyntaxHighlights {
        try Task.checkCancellation()
        let fullResult = try await full.highlights(document: document, file: id, oldContents: oldContents,
                                                   newContents: newContents, language: name,
                                                   includingContext: includingContext)
        guard fullResult.oldStatus != .unavailable,
              fullResult.oldStatus != .unsupportedLanguage else {
            return fullResult
        }

        let oldNeedsFallback = fullResult.oldStatus != .highlighted
        let newNeedsFallback = fullResult.newStatus != .highlighted
        guard oldNeedsFallback || newNeedsFallback else {
            return fullResult
        }

        guard let file = document.files.first(where: { $0.id == id }),
              let language = HighlightLanguage(name: name) else {
            return fullResult
        }

        let fallback = try await hunk.highlightHunks(in: file, document: document, language: language,
                                                     includeOld: oldNeedsFallback, includeNew: newNeedsFallback)
        if fallback.isEmpty { return fullResult }

        var merged = fullResult.lines
        for (address, spans) in fallback where merged[address] == nil {
            merged[address] = spans
        }
        return DiffSyntaxHighlights(lines: merged, oldStatus: fullResult.oldStatus, newStatus: fullResult.newStatus,
                                    oldFile: fullResult.oldFile, newFile: fullResult.newFile)
    }
}
