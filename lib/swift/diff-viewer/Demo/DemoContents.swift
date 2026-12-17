import DiffModel
import DiffViewer
import Foundation

/// The file contents a capture hands to the viewer, read from disk.
enum DemoContents: DiffContentProvider {
    /// The two sides of a diff still to be computed.
    case files(old: Data, new: Data)
    /// The base of a patch's only file.
    case base(Data)
    /// Base files at their old paths. One that is missing leaves hunk colour.
    case directory(URL)

    func contents(for file: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        switch self {
        case let .files(old, new):
            return DiffFileContents(old: old, new: new)
        case let .base(data):
            return DiffFileContents(old: data)
        case let .directory(directory):
            let url = directory.appendingPathComponent(file.oldPath ?? "")
            return DiffFileContents(old: try Data(contentsOf: url))
        }
    }

    /// The document the arguments name, and what can be asked for about it.
    static func open(_ options: DemoOptions) throws -> (DiffDocument, DemoContents?) {
        if options.inputs.count == 2 {
            let name = options.inputs[1].lastPathComponent
            let input = DiffFileInput(oldPath: name, newPath: name, status: .modified,
                                      source: .unavailable(message: "Computing the diff", canCompute: true))
            let contents = DemoContents.files(old: try Data(contentsOf: options.inputs[0]),
                                              new: try Data(contentsOf: options.inputs[1]))
            return (DiffDocument(files: [input]), contents)
        }
        let patch = options.inputs[0]
        let document = DiffDocument(patch: try Data(contentsOf: patch))
        guard !document.files.isEmpty else { throw DemoError(message: "no files in \(patch.path)") }
        if let base = options.base {
            guard document.files.count == 1 else {
                throw DemoError.usage("--base takes a patch of one file; use --base-dir for more")
            }
            return (document, .base(try Data(contentsOf: base)))
        }
        if let directory = options.baseDirectory {
            var isDirectory: ObjCBool = false
            guard FileManager.default.fileExists(atPath: directory.path, isDirectory: &isDirectory),
                  isDirectory.boolValue else {
                throw DemoError(message: "no directory \(directory.path)")
            }
            return (document, .directory(directory))
        }
        return (document, nil)
    }
}
