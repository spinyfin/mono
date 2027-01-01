import CoreText
import DiffModel
import Foundation

/// One mark as shown: a column of a row can hold a line that has it.
struct DiffMark: Equatable {
    /// Into the host's annotations.
    let index: Int
    let row: DiffRowPosition
    /// The column. Nil in a unified diff.
    let side: DiffSide?
}

/// The host's annotations, indexed once by line, and the interaction with them.
struct DiffAnnotationState {
    private(set) var items: [DiffAnnotation] = []
    private var byAddress: [DiffLineAddress: [Int]] = [:]
    /// The mark under the pointer, with what was reported for it.
    var hovered: (mark: DiffMark, target: DiffAnnotationTarget)?
    /// A mouse press on a mark that may still turn out to be a click.
    var pressed: (mark: DiffMark, point: CGPoint)?
    /// The mark the keyboard is on.
    var focused: Int?
    /// A target has been reported since the last dismissal.
    var reported = false

    var isEmpty: Bool { items.isEmpty }

    mutating func replace(with annotations: [DiffAnnotation]) {
        items = annotations
        byAddress = Dictionary(grouping: annotations.indices) { annotations[$0].address }
        hovered = nil
        pressed = nil
        focused = nil
    }

    /// The annotations of a line shown in a column; a unified column shows both
    /// sides of a context line.
    func indices(of line: DiffLine, in file: DiffFileID, column side: DiffSide?) -> [Int] {
        guard !items.isEmpty else { return [] }
        func on(_ side: DiffSide) -> [Int] {
            line.address(in: file, side: side).flatMap { byAddress[$0] } ?? []
        }
        if let side { return on(side) }
        return (on(.old) + on(.new)).sorted()
    }
}

extension LaidOutLine {
    /// `range` widened to whole characters and clipped to the text drawn. Nil
    /// when nothing of it is left.
    func characters(in range: Range<Int>) -> Range<Int>? {
        let string = text.string as NSString
        let lower = max(0, range.lowerBound)
        let upper = min(string.length, range.upperBound)
        guard lower < upper else { return nil }
        let whole = string.rangeOfComposedCharacterSequences(for: NSRange(location: lower, length: upper - lower))
        return whole.location..<NSMaxRange(whole)
    }

    /// One rectangle for each visual line that `range` reaches, for text whose
    /// left edge is `x` in a row starting at `top`. Measured as the changed
    /// words and the selection are.
    func rects(of range: Range<Int>, x: CGFloat, top: CGFloat, lineHeight: CGFloat) -> [CGRect] {
        guard let range = characters(in: range) else { return [] }
        return fragments.enumerated().compactMap { index, fragment in
            let lower = max(range.lowerBound, fragment.range.lowerBound)
            let upper = min(range.upperBound, fragment.range.upperBound)
            guard lower < upper else { return nil }
            let start = CTLineGetOffsetForStringIndex(fragment.line, lower, nil)
            let end = CTLineGetOffsetForStringIndex(fragment.line, upper, nil)
            let fx = fragmentX(index, codeX: x)
            return CGRect(x: fx + min(start, end), y: top + CGFloat(index) * lineHeight,
                          width: max(abs(end - start), 2), height: lineHeight)
        }
    }
}
