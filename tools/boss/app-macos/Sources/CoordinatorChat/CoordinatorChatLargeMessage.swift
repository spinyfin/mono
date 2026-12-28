import BossChatPresentation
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
///
/// Limits and title selection live in `BossChatPresentation` so Mac and iPhone
/// share one definition.
struct CoordinatorChatLargeMessagePresentation: Equatable, Sendable {
    /// Operator and coordinator messages strictly larger than 16 KB (UTF-8) start collapsed.
    static let byteThreshold = ChatMessageSize.conversationalByteThreshold

    /// Operator and coordinator messages with strictly more than 300 lines start collapsed.
    static let lineThreshold = ChatMessageSize.conversationalLineThreshold

    /// Engine, peer, and unknown-role messages strictly larger than 1.5 KB (UTF-8)
    /// collapse to a single compact title row.
    static let automaticByteThreshold = ChatMessageSize.automaticByteThreshold

    /// Engine, peer, and unknown-role messages with strictly more than 25 lines
    /// collapse to a single compact title row even when under `automaticByteThreshold`.
    /// The 25-line allowance intentionally keeps short structured notices inline;
    /// the 1.5 KB limit remains the cutoff for paragraph-length prose.
    static let automaticLineThreshold = ChatMessageSize.automaticLineThreshold

    /// Fallback title when an automatic message carries no recognized header or Markdown heading.
    static let fallbackTitle = ChatMessageSize.fallbackTitle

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
            let collapsible = ChatMessageSize.isLarge(byteCount: bytes, lineCount: lines, kind: .automatic)
            self.isCollapsible = collapsible
            self.isCompactAutomatic = collapsible
            if collapsible {
                let formattedSize = Self.formatSize(byteCount: bytes)
                self.title = ChatMessageSize.extractTitle(from: text)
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
            let collapsible = ChatMessageSize.isLarge(byteCount: bytes, lineCount: lines, kind: .conversational)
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

    static func countLines(in text: String) -> Int {
        ChatMessageSize.countLines(in: text)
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

    static func extractTitle(from text: String) -> String {
        ChatMessageSize.extractTitle(from: text)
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
