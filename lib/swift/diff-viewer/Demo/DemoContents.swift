import DiffModel
import DiffViewer
import Foundation
import os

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
        return (document, try provider(options, for: document))
    }

    /// The base files the arguments name for a patch, if any.
    static func provider(_ options: DemoOptions, for document: DiffDocument) throws -> DemoContents? {
        if let base = options.base {
            guard document.files.count == 1 else {
                throw DemoError.usage("--base takes a patch of one file; use --base-dir for more")
            }
            return .base(try Data(contentsOf: base))
        }
        if let directory = options.baseDirectory {
            var isDirectory: ObjCBool = false
            guard FileManager.default.fileExists(atPath: directory.path, isDirectory: &isDirectory),
                  isDirectory.boolValue else {
                throw DemoError(message: "no directory \(directory.path)")
            }
            return .directory(directory)
        }
        return nil
    }
}

/// Notes when the first file's contents reach the viewer, for the benchmark.
final class ArrivalContents: DiffContentProvider {
    private let contents: DemoContents
    private let first = OSAllocatedUnfairLock<ContinuousClock.Instant?>(initialState: nil)

    var arrived: ContinuousClock.Instant? { first.withLock { $0 } }

    init(_ contents: DemoContents) {
        self.contents = contents
    }

    func contents(for file: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents {
        let supplied = try await contents.contents(for: file, needing: sides)
        first.withLock { $0 = $0 ?? .now }
        return supplied
    }
}
