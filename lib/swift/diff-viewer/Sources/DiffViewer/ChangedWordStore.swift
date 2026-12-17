import DiffModel

/// Changed-word ranges for the hunks of one document that have been drawn,
/// computed off the main thread.
@MainActor
final class ChangedWordStore {
    private struct Hunk: Hashable {
        let file: Int
        let hunk: Int
    }

    private let document: DiffDocument
    private var ranges: [Hunk: [Int: [Range<Int>]]] = [:]
    private var pending: Set<Hunk> = []
    var onChange: (() -> Void)?

    var isIdle: Bool { pending.isEmpty }

    init(document: DiffDocument) {
        self.document = document
    }

    /// Ranges keyed by line index in the hunk. Empty until they are ready.
    func ranges(file: Int, hunk: Int) -> [Int: [Range<Int>]] {
        let key = Hunk(file: file, hunk: hunk)
        if let known = ranges[key] { return known }
        if pending.insert(key).inserted {
            let document = document
            Task { [weak self] in
                let result = await Task.detached(priority: .userInitiated) {
                    document.changedWords(file: file, hunk: hunk)
                }.value
                guard let self else { return }
                ranges[key] = result
                pending.remove(key)
                if !result.isEmpty { onChange?() }
            }
        }
        return [:]
    }
}
