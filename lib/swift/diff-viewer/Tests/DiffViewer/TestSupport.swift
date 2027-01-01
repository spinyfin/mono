import DiffModel
import DiffViewer
import Foundation

actor AsyncGate {
    private var isOpen = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    var hasWaiter: Bool { !waiters.isEmpty }

    func wait() async {
        guard !isOpen else { return }
        await withCheckedContinuation { waiters.append($0) }
    }

    func open() {
        isOpen = true
        let pending = waiters
        waiters.removeAll()
        for waiter in pending { waiter.resume() }
    }
}

struct StaticContents: DiffContentProvider {
    private let defaultData: Data?
    private let files: [String: Data]

    init(data: Data) {
        defaultData = data
        files = [:]
    }

    init(files: [String: Data]) {
        defaultData = nil
        self.files = files
    }

    func contents(for file: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        let path = file.newPath ?? file.oldPath ?? ""
        guard let data = files[path] ?? defaultData else { throw CocoaError(.fileNoSuchFile) }
        return DiffFileContents(old: nil, new: data)
    }
}

struct WrapHighlighter: SyntaxHighlighting {
    private let defaultWrapOffsets: [Int32]?
    private let wrapOffsetsByPath: [String: [Int32]]
    private let gatedPath: String?
    private let gate: AsyncGate?

    init(wrapOffsets: [Int32], gate: AsyncGate? = nil) {
        defaultWrapOffsets = wrapOffsets
        wrapOffsetsByPath = [:]
        gatedPath = nil
        self.gate = gate
    }

    init(wrapOffsetsByPath: [String: [Int32]], gatedPath: String? = nil,
         gate: AsyncGate? = nil) {
        defaultWrapOffsets = nil
        self.wrapOffsetsByPath = wrapOffsetsByPath
        self.gatedPath = gatedPath
        self.gate = gate
    }

    func highlights(document _: DiffDocument, file: DiffFileID, oldContents _: Data?,
                    newContents _: Data?, language _: String) async throws -> DiffSyntaxHighlights {
        let path = file.newPath ?? file.oldPath ?? ""
        if let gate, gatedPath == nil || path == gatedPath {
            await gate.wait()
        }
        let offsets = defaultWrapOffsets ?? wrapOffsetsByPath[path] ?? []
        let highlights: FileSyntaxHighlights? = offsets.isEmpty ? nil : FileSyntaxHighlights(
            spans: [], lineOffsets: [Int](repeating: 0, count: offsets.count + 1),
            wrapOffsets: offsets)
        return DiffSyntaxHighlights(lines: [:], oldStatus: .missing, newStatus: .highlighted,
                                    oldFile: nil, newFile: highlights)
    }
}
