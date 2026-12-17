import Foundation

struct PatchParser {
    let bytes: [UInt8]
    let range: Range<Int>

    func parse(input: DiffFileInput? = nil) -> DiffFile {
        MainThreadParses.record()
        let lines = PatchLines(bytes: bytes, range: range)
        var oldPath = input?.oldPath
        var newPath = input?.newPath
        var status = input?.status ?? .modified
        var oldMode: String?
        var newMode: String?
        var binary = false
        var hunks: [DiffHunk] = []
        var failure: String?
        var unavailable: DiffUnavailable?
        if case let .unavailable(message, canCompute) = input?.source {
            unavailable = DiffUnavailable(message: message, canCompute: canCompute)
        }
        do {
            guard String(bytes: bytes[range], encoding: .utf8) != nil else {
                throw PatchFailure("Patch is not UTF-8")
            }
            var index = 0
            if input == nil {
                guard !lines.ranges.isEmpty else { throw PatchFailure("Missing file header") }
                if lines.text(0).hasPrefix("diff --git ") {
                    (oldPath, newPath) = try PatchSyntax.gitPaths(lines.text(0))
                    index = 1
                } else if !lines.text(0).hasPrefix("--- ") {
                    throw PatchFailure("Expected a unified diff file header")
                }
                while index < lines.ranges.count, !lines.text(index).hasPrefix("@@") {
                    let text = lines.text(index)
                    func suffix(_ prefix: String) -> String { String(text.dropFirst(prefix.count)) }
                    if text.hasPrefix("--- ") {
                        oldPath = try PatchSyntax.path(suffix("--- ").components(separatedBy: "\t")[0], stripPrefix: true)
                        guard index + 1 < lines.ranges.count, lines.text(index + 1).hasPrefix("+++ ") else {
                            throw PatchFailure("Missing new file header")
                        }
                        index += 1
                        newPath = try PatchSyntax.path(String(lines.text(index).dropFirst(4)).components(separatedBy: "\t")[0], stripPrefix: true)
                    } else if text.hasPrefix("rename from ") {
                        oldPath = try PatchSyntax.path(suffix("rename from ")); status = .renamed
                    } else if text.hasPrefix("rename to ") {
                        newPath = try PatchSyntax.path(suffix("rename to ")); status = .renamed
                    } else if text.hasPrefix("copy from ") {
                        oldPath = try PatchSyntax.path(suffix("copy from ")); status = .copied
                    } else if text.hasPrefix("copy to ") {
                        newPath = try PatchSyntax.path(suffix("copy to ")); status = .copied
                    } else if text.hasPrefix("new file mode ") {
                        newMode = suffix("new file mode "); oldPath = nil; status = .added
                    } else if text.hasPrefix("deleted file mode ") {
                        oldMode = suffix("deleted file mode "); newPath = nil; status = .deleted
                    } else if text.hasPrefix("old mode ") { oldMode = suffix("old mode ")
                    } else if text.hasPrefix("new mode ") { newMode = suffix("new mode ")
                    } else if text.hasPrefix("Binary files ") || text == "GIT binary patch" {
                        binary = true
                        index = lines.ranges.count - 1
                    } else if !text.hasPrefix("index ") && !text.hasPrefix("similarity index ") && !text.hasPrefix("dissimilarity index ") {
                        throw PatchFailure("Unrecognised file metadata")
                    }
                    index += 1
                }
                if oldPath == nil { status = .added }
                if newPath == nil { status = .deleted }
            }
            let file = DiffFileID(oldPath: oldPath, newPath: newPath)
            guard oldPath != nil || newPath != nil else { throw PatchFailure("Missing file paths") }
            var previous: DiffHunkID?
            // An unavailable input has an empty range, so there are no hunks to read.
            while index < lines.ranges.count {
                let id = try PatchSyntax.hunk(lines.text(index), file: file)
                if let previous, id.oldStart < previous.oldStart + previous.oldCount || id.newStart < previous.newStart + previous.newCount {
                    throw PatchFailure("Overlapping or unordered hunks")
                }
                let header = lines.content(index)
                index += 1
                let parsed = try parseHunk(lines, index: &index, id: id)
                hunks.append(DiffHunk(id: id, headerByteRange: header, lines: parsed))
                previous = id
            }
        } catch let error as PatchFailure { failure = error.message
        } catch { failure = String(describing: error) }
        let parsedHunks = failure == nil ? hunks : []
        let completeAdded = PatchApplier.isCompleteAddedPatch(
            status: status, isBinary: binary, error: failure, unavailable: unavailable, hunks: parsedHunks)
        let completeDeleted = PatchApplier.isCompleteDeletedPatch(
            status: status, isBinary: binary, error: failure, unavailable: unavailable, hunks: parsedHunks)
        return DiffFile(id: DiffFileID(oldPath: oldPath, newPath: newPath), status: status,
                        oldMode: oldMode, newMode: newMode, isBinary: binary, isComputed: false,
                        rawByteRange: range, hunks: parsedHunks, error: failure,
                        unavailable: unavailable, baseRejection: nil,
                        oldContentBacking: completeDeleted ? .patchLines : .none,
                        newContentBacking: completeAdded ? .patchLines : .none,
                        hasCompleteContents: completeAdded || completeDeleted)
    }
}
