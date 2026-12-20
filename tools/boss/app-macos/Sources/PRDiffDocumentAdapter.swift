#if canImport(DiffModel)
import DiffModel

/// Preserve GitHub's file metadata and Boss's explanations for missing patches.
enum PRDiffDocumentAdapter {
    static func document(_ snapshot: PRDiffSnapshot) -> DiffDocument {
        DiffDocument(files: snapshot.files.map(input))
    }

    static func fileID(_ file: PRDiffFile) -> DiffFileID {
        let mapped = input(file)
        return DiffFileID(oldPath: mapped.oldPath, newPath: mapped.newPath)
    }

    static func path(for id: DiffFileID, in files: [PRDiffFile]) -> String? {
        files.first { fileID($0) == id }?.path
    }

    static func input(_ file: PRDiffFile) -> DiffFileInput {
        let status: DiffFileStatus = switch file.status {
        case "added": .added
        case "removed", "deleted": .deleted
        case "renamed": .renamed
        case "copied": .copied
        default: .modified
        }
        let source: DiffFileSource
        if let patch = file.patch, !patch.isEmpty, file.omissionReason == nil {
            source = .patch(patch)
        } else if file.status == "renamed", file.omissionReason == nil {
            // A rename with no patch is still a rename, not a missing file.
            source = .patch("")
        } else {
            source = .unavailable(message: file.placeholder, canCompute: file.canComputeDiff)
        }
        return DiffFileInput(oldPath: status == .added ? nil : file.previousPath ?? file.path,
                             newPath: status == .deleted ? nil : file.path,
                             status: status, source: source)
    }
}
#endif
