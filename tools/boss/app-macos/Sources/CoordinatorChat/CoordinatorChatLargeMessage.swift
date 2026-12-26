import Foundation

/// Thresholds and title/preview extraction for collapsing large coordinator
/// chat messages.
///
/// Automatic messages from the engine or a peer agent collapse once they exceed
/// roughly one short paragraph (`automaticByteThreshold` or
/// `automaticLineThreshold`), rendering as a single compact row with a plain
/// title, byte size, and open control — without building or laying out a
/// Markdown preview. Operator messages and coordinator replies retain their
/// higher `byteThreshold` / `lineThreshold` limits and inline preview.
struct CoordinatorChatLargeMessagePresentation: Equatable, Sendable {
    /// Operator and coordinator messages strictly larger than 16 KB (UTF-8) start collapsed.
    static let byteThreshold = 16 * 1024

    /// Operator and coordinator messages with strictly more than 300 lines start collapsed.
    static let lineThreshold = 300

    /// Engine, peer, and unknown-role messages strictly larger than 1.5 KB (UTF-8)
    /// collapse to a single compact title row.
    static let automaticByteThreshold = 1536

    /// Engine, peer, and unknown-role messages with strictly more than 25 lines
    /// collapse to a single compact title row even when under `automaticByteThreshold`.
    static let automaticLineThreshold = 25

    /// Maximum character count for a plain heading title on a compact row.
    static let maxTitleLength = 120

    /// Fallback title when an automatic message carries no recognized header or Markdown heading.
    static let fallbackTitle = "Full message"

    /// Number of lines shown in the collapsed preview for operator/coordinator messages.
    static let previewLineLimit = 40

    /// Hard byte cap for the collapsed preview when an operator/coordinator message has very long lines.
    static let previewByteLimit = 4 * 1024

    let role: CoordinatorChatMessageRole
    let byteCount: Int
    let lineCount: Int
    let isCollapsible: Bool
    /// True when collapsed state should render as a single compact title/size/open
    /// row with no Markdown preview.
    let isCompactAutomatic: Bool
    let title: String
    let sizeLabel: String
    let previewText: String
    let expandLabel: String

    init(text: String, role: CoordinatorChatMessageRole = .coordinator) {
        self.role = role
        let bytes = text.utf8.count
        let lines = Self.countLines(in: text)
        self.byteCount = bytes
        self.lineCount = lines

        if Self.isAutomaticRole(role) {
            let collapsible = bytes > Self.automaticByteThreshold || lines > Self.automaticLineThreshold
            self.isCollapsible = collapsible
            self.isCompactAutomatic = collapsible
            if collapsible {
                let formattedSize = Self.formatSize(byteCount: bytes)
                self.title = Self.extractTitle(from: text)
                self.sizeLabel = formattedSize
                self.previewText = ""
                self.expandLabel = "Show full message (\(formattedSize))"
            } else {
                self.title = ""
                self.sizeLabel = ""
                self.previewText = text
                self.expandLabel = ""
            }
        } else {
            let collapsible = bytes > Self.byteThreshold || lines > Self.lineThreshold
            self.isCollapsible = collapsible
            self.isCompactAutomatic = false
            if collapsible {
                let formattedSize = "\(Self.kilobyteCount(for: bytes)) KB"
                self.title = ""
                self.sizeLabel = formattedSize
                self.previewText = Self.extractPreview(from: text)
                self.expandLabel = Self.makeExpandLabel(byteCount: bytes)
            } else {
                self.title = ""
                self.sizeLabel = ""
                self.previewText = text
                self.expandLabel = ""
            }
        }
    }

    static func isAutomaticRole(_ role: CoordinatorChatMessageRole) -> Bool {
        switch role {
        case .engine, .peer, .unknown:
            return true
        case .operator, .coordinator:
            return false
        }
    }

    /// Fast bounded check used by segment classification without extracting previews or titles.
    static func isCollapsible(role: CoordinatorChatMessageRole, text: String) -> Bool {
        let bytes = text.utf8.count
        let byteLimit = isAutomaticRole(role) ? automaticByteThreshold : byteThreshold
        if bytes > byteLimit {
            return true
        }
        let lineLimit = isAutomaticRole(role) ? automaticLineThreshold : lineThreshold
        return hasMoreLines(than: lineLimit, in: text)
    }

    private static func hasMoreLines(than limit: Int, in text: String) -> Bool {
        guard !text.isEmpty else { return false }
        var lines = 0
        var sawBreakJustNow = false
        var prevWasCR = false
        for byte in text.utf8 {
            if byte == UInt8(ascii: "\r") {
                lines += 1
                if lines > limit { return true }
                prevWasCR = true
                sawBreakJustNow = true
            } else if byte == UInt8(ascii: "\n") {
                if !prevWasCR {
                    lines += 1
                    if lines > limit { return true }
                }
                prevWasCR = false
                sawBreakJustNow = true
            } else {
                prevWasCR = false
                sawBreakJustNow = false
            }
        }
        if !sawBreakJustNow {
            lines += 1
        }
        return lines > limit
    }

    static func countLines(in text: String) -> Int {
        guard !text.isEmpty else { return 0 }
        var lines = 0
        CoordinatorChatMarkdownSegments.forEachLine(in: text) { _, _, _ in
            lines += 1
        }
        return lines
    }

    static func kilobyteCount(for byteCount: Int) -> Int {
        max(1, (byteCount + 512) / 1024)
    }

    static func formatSize(byteCount: Int) -> String {
        guard byteCount > 0 else { return "0 B" }
        if byteCount < 1024 {
            return "\(byteCount) B"
        }
        if byteCount < 10 * 1024 {
            let tenths = max(10, (byteCount * 10 + 512) / 1024)
            if tenths.isMultiple(of: 10) {
                return "\(tenths / 10) KB"
            }
            return "\(tenths / 10).\(tenths % 10) KB"
        }
        return "\(kilobyteCount(for: byteCount)) KB"
    }

    static func makeExpandLabel(byteCount: Int) -> String {
        "Show full message (\(kilobyteCount(for: byteCount)) KB)"
    }

    /// Extracts a bounded plain-text title from the beginning of an automatic
    /// message without parsing the full Markdown document.
    static func extractTitle(from text: String) -> String {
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

    static func extractPreview(from text: String) -> String {
        guard !text.isEmpty else { return "" }

        var lineEnd = text.endIndex
        var linesSeen = 0
        var index = text.startIndex

        while index < text.endIndex {
            if text[index].isNewline {
                linesSeen += 1
                if linesSeen >= previewLineLimit {
                    lineEnd = index
                    break
                }
            }
            index = text.index(after: index)
        }

        var slice = text[..<lineEnd]
        if slice.utf8.count > previewByteLimit {
            slice = boundedPrefix(of: slice, maxBytes: previewByteLimit)
        }

        while let last = slice.last, last.isNewline {
            slice = slice.dropLast()
        }
        return String(slice)
    }

    private static func boundedPrefix(of slice: Substring, maxBytes: Int) -> Substring {
        var end = slice.startIndex
        var usedBytes = 0
        while end < slice.endIndex {
            let next = slice.index(after: end)
            let charBytes = slice[end..<next].utf8.count
            if usedBytes + charBytes > maxBytes {
                break
            }
            usedBytes += charBytes
            end = next
        }

        let candidate = slice[..<end]
        // Prefer breaking on whitespace in the second half of the cap so we
        // don't chop a word or markdown token in half when possible.
        if let breakIdx = candidate.lastIndex(where: { $0.isNewline || $0 == " " }),
           candidate[..<breakIdx].utf8.count >= maxBytes / 2
        {
            return candidate[..<breakIdx]
        }
        return candidate
    }
}
