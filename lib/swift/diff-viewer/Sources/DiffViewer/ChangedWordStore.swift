import DiffModel

/// Changed-word ranges for the hunks of one diff that have been drawn,
/// computed off the main thread.
@MainActor
final class ChangedWordStore {
    private struct Hunk: Hashable {
        let file: Int
        let hunk: Int
    }

    private var ranges: [Hunk: [Int: [Range<Int>]]] = [:]
    private var pending: Set<Hunk> = []
    var onChange: (() -> Void)?

    var isIdle: Bool { pending.isEmpty }

    /// Ranges keyed by line index in the hunk. Empty until they are ready.
    /// `source` is where the rows of `file` come from.
    func ranges(file: Int, hunk: Int, source: (document: DiffDocument, index: Int)) -> [Int: [Range<Int>]] {
        let key = Hunk(file: file, hunk: hunk)
        if let known = ranges[key] { return known }
        if pending.insert(key).inserted {
            let (document, index) = source
            Task { [weak self] in
                let result = await Task.detached(priority: .userInitiated) {
                    document.changedWords(file: index, hunk: hunk)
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
