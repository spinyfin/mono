import DiffModel
import Foundation

/// Whole-file syntax highlighting with shared background parsing and a bounded
/// result cache. Create one instance per host to share cached files across views.
public actor FullFileHighlighter: SyntaxHighlighting {
    public static let maximumContentBytes = 2 * 1024 * 1024
    public static let defaultCacheBytes = 64 * 1024 * 1024
    private let cache: HighlightCache

    public init(cacheByteLimit: Int = FullFileHighlighter.defaultCacheBytes) {
        self.init(cacheByteLimit: cacheByteLimit, parser: WholeFileParser())
    }

    init(cacheByteLimit: Int = FullFileHighlighter.defaultCacheBytes, parser: WholeFileParser) {
        cache = HighlightCache(byteLimit: cacheByteLimit) { contents, language, includingContext in
            try await parser.highlight(contents, language: language, includingContext: includingContext)
        }
    }

    /// Parses an entire UTF-8 file, including lines outside the displayed hunks.
    /// Empty text has zero lines. A trailing newline adds no phantom final line.
    /// Pass `includingContext: false` to skip the syntax context when only colour is wanted.
    public func highlight(contents: Data, language: HighlightLanguage,
                          includingContext: Bool = true) async throws -> FileSyntaxHighlights {
        try Task.checkCancellation()
        guard contents.count <= Self.maximumContentBytes else { throw HighlightError.tooLarge }
        let result = try await cache.highlights(contents, language: language, includingContext: includingContext)
        try Task.checkCancellation()
        return result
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
        guard let file = document.files.first(where: { $0.id == id }),
              file.error == nil, file.unavailable == nil, !file.isBinary else {
            return DiffSyntaxHighlights(lines: [:], oldStatus: .unavailable, newStatus: .unavailable)
        }
        guard let language = HighlightLanguage(name: name) else {
            return DiffSyntaxHighlights(lines: [:], oldStatus: .unsupportedLanguage, newStatus: .unsupportedLanguage)
        }
        // Validate both complete sides before publishing any spans. A mismatch
        // rejects all hunks on that side, even hunks that individually matched.
        let oldStatus = try validate(oldContents, side: .old, file: file, document: document)
        let newStatus = try validate(newContents, side: .new, file: file, document: document)
        let old = try await acceptedHighlights(oldContents, status: oldStatus, language: language,
                                               includingContext: includingContext)
        let new = try await acceptedHighlights(newContents, status: newStatus, language: language,
                                               includingContext: includingContext)
        var lines: [DiffLineAddress: [SyntaxSpan]] = [:]
        for hunk in file.hunks {
            try Task.checkCancellation()
            for line in hunk.lines {
                let side: DiffSide = line.kind == .deletion ? .old : .new
                guard let address = line.address(in: id, side: side),
                      let highlights = side == .old ? old : new else { continue }
                let spans = highlights[address.lineNumber]
                if !spans.isEmpty { lines[address] = Array(spans) }
            }
        }
        return DiffSyntaxHighlights(lines: lines, oldStatus: oldStatus, newStatus: newStatus,
                                    oldFile: old, newFile: new)
    }

    private func acceptedHighlights(_ contents: Data?, status: SyntaxSideStatus,
                                    language: HighlightLanguage,
                                    includingContext: Bool) async throws -> FileSyntaxHighlights? {
        guard status == .highlighted, let contents else { return nil }
        return try await highlight(contents: contents, language: language, includingContext: includingContext)
    }

    private func validate(_ contents: Data?, side: DiffSide, file: DiffFile,
                          document: DiffDocument) throws -> SyntaxSideStatus {
        try Task.checkCancellation()
        guard let contents else { return .missing }
        guard contents.count <= Self.maximumContentBytes else { return .tooLarge }
        guard let source = try? SourceText(contents) else { return .invalidUTF8 }
        for hunk in file.hunks {
            try Task.checkCancellation()
            for line in hunk.lines {
                guard let address = line.address(in: file.id, side: side) else { continue }
                guard source.matches(line, number: address.lineNumber, patch: document.bytes) else {
                    return .mismatch(lineNumber: address.lineNumber)
                }
            }
        }
        return .highlighted
    }
}
