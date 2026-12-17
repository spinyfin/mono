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
        let source = try SourceText(contents)
        if source.bytes.isEmpty { return FileSyntaxHighlights(spans: [], lineOffsets: [0]) }
        let offsets = try source.utf8Offsets()
        guard let utf16 = source.text.data(using: .utf16LittleEndian) else { throw HighlightError.invalidUTF8 }
        var colors = [SyntaxColor](repeating: .plain, count: source.bytes.count)
        try paint(source: source, utf16: utf16, offsets: offsets, language: language,
                  range: nil, allowFences: true, colors: &colors)
        try Task.checkCancellation()
        return try source.compact(colors)
    }

    private func configuration(_ language: HighlightLanguage) throws -> LanguageConfiguration {
        if let existing = configurations[language] { return existing }
        let config = try language.makeLanguageConfiguration()
        configurations[language] = config
        return config
    }

    private func paint(source: SourceText, utf16: Data, offsets: [Int], language: HighlightLanguage,
                       range: TSRange?, allowFences: Bool, colors: inout [SyntaxColor]) throws {
        try Task.checkCancellation()
        let config = try configuration(language)
        let parser = Parser()
        try parser.setLanguage(language.treeSitterLanguage)
        if let range { parser.includedRanges = [range] }
        // The read callback is also a cancellation checkpoint during C parsing.
        let tree = parser.parse(tree: nil as Tree?) { offset, _ in
            guard !Task.isCancelled, offset < utf16.count else { return nil }
            return utf16.subdata(in: offset..<min(offset + 4096, utf16.count))
        }
        try Task.checkCancellation()
        guard let tree, let root = tree.rootNode else { throw HighlightError.parseFailed }
        let text = source.text as NSString
        let context = SwiftTreeSitter.Predicate.Context(textProvider: { range, _ in
            guard range.location != NSNotFound, NSMaxRange(range) <= text.length else { return nil }
            return text.substring(with: range)
        })
        if let query = config.queries[.highlights] {
            var captures: [QueryCapture] = []
            for match in query.execute(node: root, in: tree).resolve(with: context) {
                try Task.checkCancellation()
                captures.append(contentsOf: match.captures)
            }
            // Broad captures paint first; nested and later query patterns can
            // override them. `@none` explicitly clears a broad capture.
            for capture in captures.sorted() {
                try Task.checkCancellation()
                guard let name = capture.name,
                      let color = SyntaxColor.capture(name, nodeType: capture.node.nodeType) else { continue }
                let start = capture.range.location
                let end = NSMaxRange(capture.range)
                guard start >= 0, end < offsets.count, offsets[start] >= 0, offsets[end] >= 0 else { continue }
                for byte in offsets[start]..<offsets[end] { colors[byte] = color }
            }
        }
        guard let query = config.queries[.injections] else { return }
        for match in query.execute(node: root, in: tree).resolve(with: context) {
            try Task.checkCancellation()
            guard let injection = match.injection(with: context.textProvider),
                  let nested = HighlightLanguage(name: injection.name),
                  allowFences || nested == .markdownInline else { continue }
            // Inline ranges and supported fences use original-file coordinates.
            // Fences are highlighted one level deep. A Markdown fence can still
            // use its inline grammar, but cannot inject another fenced language.
            try paint(source: source, utf16: utf16, offsets: offsets, language: nested,
                      range: injection.tsRange, allowFences: false, colors: &colors)
        }
    }
}
