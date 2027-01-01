import CoreGraphics
import Foundation
import Textual

/// Cache key for a prepared Markdown document. Keying on the exact source text,
/// collapsed headings, and base URL ensures any local edit or remote update
/// invalidates automatically.
struct PreparedMarkdownKey: Hashable, Sendable {
    let source: String
    let collapsedHeadings: Set<String>
    let baseURL: URL?
    var automaticBriefFolding = false
}

/// Pre-parsed heading chunks, attributed content, editorial spacing, and column
/// measure computed in a single Markdown parse pass and reused across brief
/// switches via `PreparedMarkdownCache`.
struct PreparedMarkdownDocument: Sendable {
    let key: PreparedMarkdownKey
    let chunks: [MarkdownDocumentChunk]
    let parsed: [AttributedString]
    let editorialTopSpacings: [CGFloat]
    let documentMeasure: CGFloat

    @MainActor
    static func prepare(
        source: String,
        collapsedHeadings: Set<String>,
        baseURL: URL?,
        automaticBriefFolding: Bool = false,
        precomputedMeasure: CGFloat? = nil,
        precomputedLineStarts: [String.Index]? = nil
    ) -> PreparedMarkdownDocument {
        var key = PreparedMarkdownKey(
            source: source,
            collapsedHeadings: collapsedHeadings,
            baseURL: baseURL
        )
        key.automaticBriefFolding = automaticBriefFolding
        let measure = precomputedMeasure ?? MarkdownDocumentMeasure.forSource(source)
        let lineStarts = precomputedLineStarts ?? MarkdownHeadingSections.lineStarts(in: source)
        do {
            let document = try AttributedStringMarkdownParser(
                baseURL: baseURL,
                options: .init(appliesSourcePositionAttributes: true)
            ).attributedString(for: source)
            let headings = MarkdownHeadingSections.extractHeadingLines(
                from: document,
                in: source,
                lineStarts: lineStarts
            )
            let resolvedHeadings = automaticBriefFolding
                ? Set(headings.map(\.text).filter { $0 == RevisionBriefCollapsibleHeadings.hardRule })
                : collapsedHeadings
            key = PreparedMarkdownKey(source: source, collapsedHeadings: resolvedHeadings, baseURL: baseURL)
            key.automaticBriefFolding = automaticBriefFolding
            let sections = MarkdownHeadingSections.sections(
                in: source,
                headings: headings,
                collapsibleHeadings: resolvedHeadings
            )
            let chunks = sections.map { section -> MarkdownDocumentChunk in
                let text = String(source[section.range])
                if let heading = section.heading {
                    return .collapsible(heading: heading, body: text)
                }
                return .plain(text)
            }
            let parsed = MarkdownParsedDocument.partition(
                document: MarkdownTaskItems.annotate(document, source: source, lineStarts: lineStarts),
                ranges: sections.map(\.range),
                lineStarts: lineStarts
            )
            let spacings = parsed.map(MarkdownEditorialMetrics.chunkTopSpacing(for:))
            return PreparedMarkdownDocument(
                key: key,
                chunks: chunks,
                parsed: parsed,
                editorialTopSpacings: spacings,
                documentMeasure: measure
            )
        } catch {
            let chunks = MarkdownHeadingSections.chunks(
                in: source,
                collapsibleHeadings: collapsedHeadings
            )
            let parsed = chunks.map { AttributedString($0.renderedText) }
            let spacings = parsed.map(MarkdownEditorialMetrics.chunkTopSpacing(for:))
            return PreparedMarkdownDocument(
                key: key,
                chunks: chunks,
                parsed: parsed,
                editorialTopSpacings: spacings,
                documentMeasure: measure
            )
        }
    }
}

/// Bounded LRU cache of `PreparedMarkdownDocument` values keyed by
/// `PreparedMarkdownKey`. Survives document switches in Navigator so switching
/// back and forth between Original brief, Current ask, and Historical ask does
/// not re-parse unchanged markdown.
@MainActor
final class PreparedMarkdownCache {
    static let shared = PreparedMarkdownCache()

    private let maxEntries: Int
    private let maxTotalBytes: Int
    private var entries: [PreparedMarkdownKey: PreparedMarkdownDocument] = [:]
    private var order: [PreparedMarkdownKey] = []
    private var totalBytes = 0

    init(maxEntries: Int = 32, maxTotalBytes: Int = 8 * 1024 * 1024) {
        self.maxEntries = max(1, maxEntries)
        self.maxTotalBytes = max(1024, maxTotalBytes)
    }

    func get(_ key: PreparedMarkdownKey) -> PreparedMarkdownDocument? {
        guard let value = entries[key] else { return nil }
        touch(key)
        return value
    }

    /// Automatic brief requests can find the resolved key without parsing headings.
    func getBrief(source: String, baseURL: URL?) -> PreparedMarkdownDocument? {
        guard let key = order.first(where: {
            $0.automaticBriefFolding && $0.source == source && $0.baseURL == baseURL
        }) else { return nil }
        return get(key)
    }

    func insert(_ document: PreparedMarkdownDocument) {
        let key = document.key
        let cost = max(1, key.source.utf8.count)
        if entries[key] != nil {
            entries[key] = document
            touch(key)
            return
        }
        entries[key] = document
        order.append(key)
        totalBytes += cost
        evictIfNeeded()
    }

    func removeAll() {
        entries.removeAll()
        order.removeAll()
        totalBytes = 0
    }

    private func touch(_ key: PreparedMarkdownKey) {
        if let index = order.firstIndex(of: key) {
            order.remove(at: index)
        }
        order.append(key)
    }

    private func evictIfNeeded() {
        while order.count > maxEntries || (totalBytes > maxTotalBytes && order.count > 1) {
            let evicted = order.removeFirst()
            if entries.removeValue(forKey: evicted) != nil {
                totalBytes -= max(1, evicted.source.utf8.count)
            }
        }
    }
}

/// Resolve references in document scope before distributing parsed content to
/// lazy heading sections. Definitions may live before or after their uses.
@MainActor
enum MarkdownParsedDocument {
    static func parse(
        source: String,
        chunks: [MarkdownDocumentChunk],
        baseURL: URL?
    ) -> [AttributedString] {
        do {
            let document = try AttributedStringMarkdownParser(
                baseURL: baseURL,
                options: .init(appliesSourcePositionAttributes: true)
            ).attributedString(for: source)
            let collapsed = Set(chunks.compactMap { chunk -> String? in
                guard case .collapsible(let heading, _) = chunk else { return nil }
                return heading
            })
            let lineStarts = MarkdownHeadingSections.lineStarts(in: source)
            let ranges = MarkdownHeadingSections.sections(
                in: source,
                collapsibleHeadings: collapsed
            ).map(\.range)
            return partition(
                document: MarkdownTaskItems.annotate(document, source: source, lineStarts: lineStarts),
                ranges: ranges, lineStarts: lineStarts)
        } catch {
            // Preserve malformed source rather than hiding unresolved text.
            return chunks.map { AttributedString($0.renderedText) }
        }
    }

    static func partition(
        document: AttributedString,
        ranges: [Range<String.Index>],
        lineStarts: [String.Index]
    ) -> [AttributedString] {
        var result = Array(repeating: AttributedString(), count: ranges.count)
        var index = 0
        // A paragraph is indivisible, including all inline spans and breaks.
        // Converting each inline source position to a String range can move
        // continuations across sections (and even beyond the document).
        // Sections start on structural heading lines, so the first source
        // line of the complete block is sufficient to place it.
        for (_, blockRange) in document.runs[\.presentationIntent] {
            let block = document[blockRange]
            var destination: Int? = index < ranges.count ? index : nil
            if let position = block.runs.compactMap(\.markdownSourcePosition).first,
               position.startLine > 0, position.startLine <= lineStarts.count {
                let start = lineStarts[position.startLine - 1]
                while index < ranges.count && start >= ranges[index].upperBound {
                    index += 1
                }
                destination = index < ranges.count && ranges[index].contains(start) ? index : nil
            }
            // Synthetic blocks (such as thematic breaks) have no source
            // position and stay in the current section, even after its
            // heading has been replaced by disclosure chrome.
            guard let destination else { continue }
            var content = AttributedString(block)
            content.markdownSourcePosition = nil
            result[destination].append(content)
        }
        return result
    }

    @MainActor
    final class Cache {
        private var source: String?
        private var chunks: [MarkdownDocumentChunk]?
        private var baseURL: URL?
        private var value: [AttributedString] = []

        func parse(
            source: String,
            chunks: [MarkdownDocumentChunk],
            baseURL: URL?
        ) -> [AttributedString] {
            if self.source != source
                || self.chunks != chunks
                || self.baseURL != baseURL
            {
                value = MarkdownParsedDocument.parse(
                    source: source,
                    chunks: chunks,
                    baseURL: baseURL
                )
                self.source = source
                self.chunks = chunks
                self.baseURL = baseURL
            }
            return value
        }
    }
}

struct ParsedMarkdownChunkParser: MarkupParser {
    let content: AttributedString

    func attributedString(for input: String) throws -> AttributedString {
        content
    }
}
