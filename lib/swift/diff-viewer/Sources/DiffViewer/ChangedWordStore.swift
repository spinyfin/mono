import CoreGraphics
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
    /// Hunks being computed, each with the area of its rows drawn so far.
    private var pending: [Hunk: CGRect] = [:]
    /// Reports the area to redraw now that its words are known.
    var onChange: ((CGRect) -> Void)?

    var isIdle: Bool { pending.isEmpty }

    /// Ranges keyed by line index in the hunk, for drawing the row at `row`.
    /// Empty until they are ready. `source` is where the rows of `file` come
    /// from.
    func ranges(file: Int, hunk: Int, source: (document: DiffDocument, index: Int),
                drawing row: CGRect) -> [Int: [Range<Int>]] {
        let key = Hunk(file: file, hunk: hunk)
        if let known = ranges[key] { return known }
        let drawn = pending[key]
        pending[key] = drawn?.union(row) ?? row
        if drawn == nil {
            let (document, index) = source
            Task { [weak self] in
                let result = await Task.detached(priority: .userInitiated) {
                    document.changedWords(file: index, hunk: hunk)
                }.value
                guard let self else { return }
                ranges[key] = result
                if let area = pending.removeValue(forKey: key), !result.isEmpty { onChange?(area) }
            }
        }
        return [:]
    }
}
