import Foundation

/// What the annotation pass found at the start of a list item.
enum MarkdownTaskMarker: Hashable, Sendable {
    /// A `[ ]` or `[x]` that the source holds as a checklist item. The brackets
    /// are gone from the parsed text; `line` is the 1-based source line that
    /// holds them.
    case item(line: Int, checked: Bool)
    /// Bracket text that only looks like a checklist marker (escaped, written
    /// as an entity, ...). It stays on screen as written.
    case literal
}

enum MarkdownTaskMarkerAttribute: AttributedStringKey {
    typealias Value = MarkdownTaskMarker
    static let name = "boss.markdownTaskMarker"
}

/// The checklist item one list row shows.
struct MarkdownTask: Equatable {
    /// The source line to tick; `nil` when the text was parsed without its
    /// source, so the box can only be shown.
    let line: Int?
    let checked: Bool
    /// The item's own first paragraph, which names the checkbox.
    let label: String
    /// Leading characters the row still has to hide.
    let dropCount: Int
}

/// How far through its checklist a document is.
struct MarkdownTaskProgress: Equatable, Sendable {
    let done: Int
    let total: Int

    var isComplete: Bool { done == total }
    var summary: String { "\(done) of \(total) done" }
}

/// Markdown task lists (`- [ ]`, `- [x]`), which Foundation's parser leaves as
/// literal text. The brackets are taken out of the parsed document, not hidden
/// at draw time, so selection, find and comment anchors all work on the same
/// text the reader sees.
enum MarkdownTaskItems {
    /// `- [ ] ` behind any number of quote and list prefixes.
    private static let sourceMarker =
        #"^(?:[ \t]*(?:>|[-*+](?=[ \t])|[0-9]{1,9}[.)](?=[ \t])))*[ \t]*\[[ xX\t]\][ \t]"#

    /// Take the marker out of every checklist item of `document`, which must
    /// have been parsed from `source` with source positions, and record what it
    /// said in `MarkdownTaskMarkerAttribute`.
    static func annotate(
        _ document: AttributedString, source: String, lineStarts precomputed: [String.Index]? = nil
    ) -> AttributedString {
        guard source.contains("[") else { return document }
        let lineStarts = precomputed ?? MarkdownHeadingSections.lineStarts(in: source)
        var seenItems = Set<Int>()
        var result = AttributedString()
        var copied = document.startIndex
        var changed = false
        for (intent, range) in document.runs[\.presentationIntent] {
            guard let components = intent?.components else { continue }
            let opensItem: Bool = {
                guard components.count > 1, case .paragraph = components[0].kind,
                      case .listItem = components[1].kind else { return false }
                return !seenItems.contains(components[1].identity)
            }()
            for component in components {
                if case .listItem = component.kind { seenItems.insert(component.identity) }
            }
            guard opensItem else { continue }
            var block = AttributedString(document[range])
            guard let checked = checkedState(of: block.characters) else { continue }

            if let line = block.runs.compactMap(\.markdownSourcePosition).first?.startLine,
               line > 0, line <= lineStarts.count,
               holdsMarker(source, line: line, lineStarts: lineStarts)
            {
                let attributes = block.runs.first?.attributes ?? AttributeContainer()
                let end = block.characters.index(
                    block.startIndex, offsetBy: min(4, block.characters.count))
                block.removeSubrange(block.startIndex..<end)
                // An item with no text still needs a run to hang its box on.
                if block.characters.isEmpty {
                    block = AttributedString("\u{200B}", attributes: attributes)
                }
                block[MarkdownTaskMarkerAttribute.self] = .item(line: line, checked: checked)
            } else {
                block[MarkdownTaskMarkerAttribute.self] = .literal
            }
            result.append(document[copied..<range.lowerBound])
            result.append(block)
            copied = range.upperBound
            changed = true
        }
        guard changed else { return document }
        result.append(document[copied..<document.endIndex])
        return result
    }

    /// The checklist item whose list row holds `content`. `itemIdentity` is the
    /// row's presentation-intent identity, which keeps a nested item's marker
    /// from being read as its parent's.
    static func task(in content: AttributedSubstring, itemIdentity: Int?) -> MarkdownTask? {
        guard let first = content.runs[\.presentationIntent].first,
              let components = first.0?.components,
              components.count > 1, case .paragraph = components[0].kind,
              case .listItem = components[1].kind,
              itemIdentity == nil || components[1].identity == itemIdentity,
              let run = content[first.1].runs.first
        else { return nil }
        let text = String(content[first.1].characters)

        switch run[MarkdownTaskMarkerAttribute.self] {
        case .item(let line, let checked):
            return MarkdownTask(line: line, checked: checked, label: text, dropCount: 0)
        case .literal:
            return nil
        case nil:
            // Parsed without its source (chat, release notes, ...): show the
            // box, unless the brackets are code or a link.
            guard run.inlinePresentationIntent?.contains(.code) != true, run.link == nil,
                  let checked = checkedState(of: content[first.1].characters)
            else { return nil }
            let dropCount = min(4, text.count)
            return MarkdownTask(
                line: nil, checked: checked, label: String(text.dropFirst(dropCount)),
                dropCount: dropCount)
        }
    }

    /// Ticked and total items of `source`; `nil` when it has no checklist.
    static func progress(of source: String) -> MarkdownTaskProgress? {
        let states = states(of: source)
        guard !states.isEmpty else { return nil }
        return MarkdownTaskProgress(done: states.values.filter { $0 }.count, total: states.count)
    }

    /// `source` with each checklist marker drawn as a box glyph, for plain-text
    /// previews that never build the Markdown view.
    static func plainTextPreview(of source: String) -> String {
        let states = states(of: source)
        guard !states.isEmpty else { return source }
        var lines = source.components(separatedBy: "\n")
        for (line, checked) in states where line <= lines.count {
            let marker = #"(?:[-*+][ \t]+)?\[[ xX\t]\]"#
            if let range = lines[line - 1].range(of: marker, options: .regularExpression) {
                lines[line - 1].replaceSubrange(range, with: checked ? "\u{2611}" : "\u{2610}")
            }
        }
        return lines.joined(separator: "\n")
    }

    /// Whether each checklist item of `source` is ticked, by source line.
    private static func states(of source: String) -> [Int: Bool] {
        // Cards ask this on every board update, so parse only when some line
        // could hold a box.
        guard ["[ ]", "[x]", "[X]", "[\t]"].contains(where: { source.contains($0) }),
              let document = try? AttributedString(
                  markdown: source, options: .init(appliesSourcePositionAttributes: true))
        else { return [:] }
        var states: [Int: Bool] = [:]
        for (marker, _) in annotate(document, source: source).runs[MarkdownTaskMarkerAttribute.self] {
            if case .item(let line, let checked) = marker { states[line] = checked }
        }
        return states
    }

    private static func checkedState(of characters: some Collection<Character>) -> Bool? {
        let head = Array(characters.prefix(4))
        guard head.count >= 3, head[0] == "[", head[2] == "]",
              head.count == 3 || head[3] == " " || head[3] == "\t"
        else { return nil }
        switch head[1] {
        case " ", "\t": return false
        case "x", "X": return true
        default: return nil
        }
    }

    private static func holdsMarker(_ source: String, line: Int, lineStarts: [String.Index]) -> Bool {
        let start = lineStarts[line - 1]
        let end = line < lineStarts.count ? lineStarts[line] : source.endIndex
        return String(source[start..<end]).range(of: sourceMarker, options: .regularExpression) != nil
    }
}
