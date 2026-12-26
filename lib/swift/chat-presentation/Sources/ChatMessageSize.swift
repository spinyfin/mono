import Foundation

/// Whether a chat message uses the automatic-source size cap or the
/// conversational one.
///
/// Engine, peer, unknown, and other automatic sources use `.automatic`.
/// The person's own messages and coordinator replies use `.conversational`.
public enum ChatMessageCollapseKind: Sendable, Equatable {
    case conversational
    case automatic
}

/// Shared size policy and compact-row titles for large chat documents.
/// Mac and iPhone both use these values; each client still decides which
/// roles are automatic and how a collapsed row opens.
public enum ChatMessageSize {
    /// Operator/user messages and coordinator replies collapse above 16 KB UTF-8.
    public static let conversationalByteThreshold = 16 * 1024

    /// Operator/user messages and coordinator replies collapse above 300 lines.
    public static let conversationalLineThreshold = 300

    /// Automatic messages collapse above 1,536 UTF-8 bytes.
    public static let automaticByteThreshold = 1536

    /// Automatic messages collapse above 25 lines even when under
    /// `automaticByteThreshold`. The 25-line allowance keeps short structured
    /// notices inline; the 1.5 KB limit remains the cutoff for paragraph-length
    /// prose.
    public static let automaticLineThreshold = 25

    /// Maximum character count for a plain heading title on a compact row.
    public static let maxTitleLength = 120

    /// Fallback title when an automatic message carries no recognized header
    /// or Markdown heading.
    public static let fallbackTitle = "Full message"

    public static func byteThreshold(for kind: ChatMessageCollapseKind) -> Int {
        switch kind {
        case .conversational: conversationalByteThreshold
        case .automatic: automaticByteThreshold
        }
    }

    public static func lineThreshold(for kind: ChatMessageCollapseKind) -> Int {
        switch kind {
        case .conversational: conversationalLineThreshold
        case .automatic: automaticLineThreshold
        }
    }

    public static func isLarge(_ text: String, kind: ChatMessageCollapseKind) -> Bool {
        // Most transcript rows are nowhere near the byte cap. Avoid walking
        // every line of those rows on each streamed update.
        let byteCount = text.utf8.count
        if byteCount > byteThreshold(for: kind) { return true }
        return countLines(in: text) > lineThreshold(for: kind)
    }

    public static func isLarge(byteCount: Int, lineCount: Int, kind: ChatMessageCollapseKind) -> Bool {
        byteCount > byteThreshold(for: kind) || lineCount > lineThreshold(for: kind)
    }

    public static func countLines(in text: String) -> Int {
        guard !text.isEmpty else { return 0 }
        var lines = 0
        var start = text.startIndex
        while start < text.endIndex {
            lines += 1
            guard let newline = text[start...].firstIndex(where: \.isNewline) else { break }
            start = text.index(after: newline)
        }
        return lines
    }

    /// Extracts a bounded plain-text title from the beginning of an automatic
    /// message without parsing the full Markdown document.
    public static func extractTitle(from text: String) -> String {
        var inFence = false
        var checkedFirstNonEmptyLine = false

        for rawLine in text.prefix(2048).split(whereSeparator: \.isNewline) {
            let trimmed = rawLine.trimmingCharacters(in: .whitespaces)
            guard !trimmed.isEmpty else { continue }

            if trimmed.hasPrefix("```") || trimmed.hasPrefix("~~~") {
                inFence.toggle()
                checkedFirstNonEmptyLine = true
                continue
            }
            guard !inFence else { continue }

            if !checkedFirstNonEmptyLine {
                checkedFirstNonEmptyLine = true
                if let known = recognizedEngineHeaderTitle(for: trimmed) {
                    return known
                }
            }

            // Do not reach inside an embedded fenced handoff payload when the
            // outer automatic wrapper had no heading of its own.
            if trimmed == "--- handoff begins ---" {
                break
            }

            let hashes = trimmed.prefix(while: { $0 == "#" }).count
            guard (1...6).contains(hashes) else { continue }
            let afterHashes = trimmed.dropFirst(hashes)
            guard let first = afterHashes.first, first == " " || first == "\t" else { continue }
            let rawHeading = String(afterHashes.prefix(240))
                .trimmingCharacters(in: CharacterSet.whitespaces.union(CharacterSet(charactersIn: "#")))
            guard !rawHeading.isEmpty else { continue }

            let plain = plainInlineText(from: rawHeading)
            guard !plain.isEmpty else { continue }
            return clampTitle(plain)
        }
        return fallbackTitle
    }

    private static func recognizedEngineHeaderTitle(for firstLine: String) -> String? {
        let lower = firstLine.lowercased()
        if lower.hasPrefix("[boss coordinator session start")
            || lower.hasPrefix("[boss background coordinator session start")
            || lower.hasPrefix("**session-start brief")
            || lower.hasPrefix("session-start brief:")
        {
            return "Session brief"
        }
        if lower.hasPrefix("[boss handoff update")
            || lower.hasPrefix("[updated interactive coordinator handoff")
            || lower.hasPrefix("[interactive coordinator handoff")
        {
            return "Handoff updated"
        }
        return nil
    }

    private static func plainInlineText(from markdownHeading: String) -> String {
        if let attributed = try? AttributedString(
            markdown: markdownHeading,
            options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        ) {
            return String(attributed.characters).trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return markdownHeading
    }

    private static func clampTitle(_ text: String) -> String {
        guard text.count > maxTitleLength else { return text }
        let prefix = text.prefix(maxTitleLength)
        return String(prefix).trimmingCharacters(in: .whitespaces)
    }
}
