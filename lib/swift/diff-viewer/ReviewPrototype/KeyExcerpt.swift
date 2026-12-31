import DiffModel
import Foundation

/// Exact source windows at the recorded commit, including context absent from the patch.
struct SourceSnapshot: Decodable, Sendable {
    let commit: String
    let files: [SourceWindow]

    func line(path: String, number: Int) -> String? {
        files.first { $0.path == path && $0.start <= number && number < $0.start + $0.lines.count }
            .map { $0.lines[number - $0.start] }
    }
}

struct SourceWindow: Decodable, Sendable {
    let path: String
    let start: Int
    let lines: [String]
}

enum KeyExcerpt {
    private struct Row {
        let prefix: String
        let text: String
    }

    static func make(passage: Passage, document: DiffDocument, sources: SourceSnapshot) throws -> DiffDocument {
        guard !passage.keyRanges.isEmpty, sources.commit.count == 40 else {
            throw PrototypeError("Missing pinned source or ranges for \(passage.id)")
        }
        var output = ""
        var priorEnd: [String: Int] = [:]
        var currentPath: String?
        for range in passage.keyRanges {
            guard range.start > 0, range.end >= range.start,
                  range.start > (priorEnd[range.path] ?? 0) else {
                throw PrototypeError("Overlapping or reversed key range for \(passage.id)")
            }
            let file = document.files.first { ($0.id.newPath ?? $0.id.oldPath) == range.path }
            if currentPath != range.path {
                guard priorEnd[range.path] == nil else {
                    throw PrototypeError("Group ranges by file for \(passage.id)")
                }
                let oldPath = file?.id.oldPath.map { "a/" + $0 } ?? "/dev/null"
                output += "diff --git a/\(range.path) b/\(range.path)\n--- \(oldPath)\n+++ b/\(range.path)\n"
                currentPath = range.path
            }
            var selected: [Row] = []
            for number in range.start...range.end {
                guard let source = sources.line(path: range.path, number: number) else {
                    throw PrototypeError("Missing source at \(range.path):\(number)")
                }
                let rows = rows(at: number, file: file, document: document)
                if let rows {
                    guard rows.last?.text == source else {
                        throw PrototypeError("Pinned source differs from patch at \(range.path):\(number)")
                    }
                    selected += rows
                } else {
                    selected.append(Row(prefix: " ", text: source))
                }
            }
            let oldStart = oldPosition(at: range.start, file: file)
            let oldCount = selected.filter { $0.prefix != "+" }.count
            let gap = range.start - (priorEnd[range.path] ?? 0) - 1
            let label = gap > 0 ? " · \(gap) lines hidden" : ""
            output += "@@ -\(oldStart),\(oldCount) +\(range.start),\(range.end - range.start + 1) @@\(label)\n"
            output += selected.map { $0.prefix + $0.text + "\n" }.joined()
            priorEnd[range.path] = range.end
        }
        let result = DiffDocument(patch: Data(output.utf8))
        guard result.files.allSatisfy({ $0.error == nil }),
              result.files.flatMap(\.hunks).flatMap(\.lines).contains(where: {
                  result.text(in: $0.byteRange)?.contains(passage.key) == true
              }) else { throw PrototypeError("Invalid key excerpt for \(passage.id)") }
        guard let excerpt = document.excerpt(patch: Data(output.utf8)) else {
            throw PrototypeError("Excerpt does not match complete source for \(passage.id)")
        }
        return excerpt
    }

    private static func rows(at number: Int, file: DiffFile?, document: DiffDocument) -> [Row]? {
        for hunk in file?.hunks ?? [] {
            var next = hunk.id.newStart
            var pending: [Row] = []
            for line in hunk.lines {
                let text = document.text(in: line.byteRange) ?? ""
                if line.kind == .deletion {
                    pending.append(Row(prefix: "-", text: text))
                } else {
                    if next == number {
                        return pending + [Row(prefix: line.kind == .addition ? "+" : " ", text: text)]
                    }
                    next += 1
                    pending = []
                }
            }
        }
        return nil
    }

    private static func oldPosition(at number: Int, file: DiffFile?) -> Int {
        var delta = 0
        for hunk in file?.hunks ?? [] {
            if number < hunk.id.newStart { break }
            var old = hunk.id.oldStart
            var new = hunk.id.newStart
            for line in hunk.lines {
                if new == number { return old }
                if line.kind != .addition { old += 1 }
                if line.kind != .deletion { new += 1 }
            }
            delta = new - old
        }
        return number - delta
    }
}
