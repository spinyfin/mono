import Foundation

// MARK: - Streaming Block Splitting

/// One completed top-level markdown block split out of an in-progress reply
/// so SwiftUI does not re-parse earlier blocks as new deltas arrive.
struct CoordinatorChatStreamingBlock: Identifiable, Equatable, Sendable {
    let index: Int
    let markdown: String

    var id: Int { index }
}

/// Snapshot of the in-progress streaming reply rendered by the UI.
struct CoordinatorChatStreamingDisplay: Equatable, Sendable {
    let itemId: String
    let role: CoordinatorChatMessageRole
    let settledBlocks: [CoordinatorChatStreamingBlock]
    let activeTail: String
    let updatedSeq: UInt64
}

extension CoordinatorChatStreamingDisplay {
    init(inProgress: CoordinatorChatInProgressMessage) {
        let split = CoordinatorChatMarkdownSplitter.split(inProgress.text)
        self.init(
            itemId: inProgress.itemId,
            role: inProgress.role,
            settledBlocks: split.settledBlocks,
            activeTail: split.activeTail,
            updatedSeq: inProgress.updatedSeq
        )
    }
}

/// Splits a streaming markdown buffer into completed top-level blocks and a
/// trailing incomplete block, keeping fenced code blocks intact across blank
/// lines.
enum CoordinatorChatMarkdownSplitter {
    static func split(_ text: String) -> (settledBlocks: [CoordinatorChatStreamingBlock], activeTail: String) {
        guard !text.isEmpty else { return ([], "") }

        var blocks: [CoordinatorChatStreamingBlock] = []
        var currentLines: [Substring] = []
        var openFenceChar: Character?
        var openFenceLength = 0

        let lines = text.split(separator: "\n", omittingEmptySubsequences: false)
        for (lineIdx, rawLine) in lines.enumerated() {
            let line = rawLine.hasSuffix("\r") ? rawLine.dropLast() : rawLine
            let isLastSegment = lineIdx == lines.count - 1

            if let fenceChar = openFenceChar {
                currentLines.append(line)
                if CoordinatorChatMarkdownFence.isClosing(
                    line, char: fenceChar, minLength: openFenceLength
                ) {
                    openFenceChar = nil
                    openFenceLength = 0
                }
                continue
            }

            if let fence = CoordinatorChatMarkdownFence.opening(line) {
                currentLines.append(line)
                openFenceChar = fence.char
                openFenceLength = fence.length
                continue
            }

            let isBlank = line.allSatisfy { $0 == " " || $0 == "\t" }
            if isBlank {
                // Only settle on a blank line when the blank line itself is
                // complete (a trailing newline after it, or a non-last segment),
                // and there is accumulated content before it.
                if !currentLines.isEmpty, !isLastSegment {
                    let markdown = currentLines.joined(separator: "\n")
                    blocks.append(CoordinatorChatStreamingBlock(index: blocks.count, markdown: markdown))
                    currentLines.removeAll(keepingCapacity: true)
                }
                continue
            }

            currentLines.append(line)
        }

        let tail = currentLines.joined(separator: "\n")
        return (blocks, tail)
    }
}
