import DiffModel
import Foundation

/// A gutter and the code beside it. A unified diff has one; side by side has an
/// old one and a new one, each half the viewport.
///
/// `minX` and `width` are measured from the left of the viewport, where the
/// gutters are pinned. Code scrolls beneath them: it starts at `codeX` in the
/// document, so one horizontal offset moves both columns together.
package struct DiffColumn: Equatable {
    /// Nil for the single column of a unified diff.
    package let side: DiffSide?
    package let minX: CGFloat
    package let width: CGFloat
    package let gutterWidth: CGFloat

    package var maxX: CGFloat { minX + width }
}

extension DiffLayout {
    package func columns(inWidth viewport: CGFloat, file: Int? = nil) -> [DiffColumn] {
        let held = holdsViewportWidth && viewportWidth.isFinite && viewportWidth < .greatestFiniteMagnitude
            && file.map { wraps($0) } == true
        let viewport = held ? viewportWidth : viewport
        guard mode == .sideBySide else {
            return [DiffColumn(side: nil, minX: 0, width: viewport, gutterWidth: gutterWidth)]
        }
        let half = (viewport / 2).rounded(.down)
        return [DiffColumn(side: .old, minX: 0, width: half, gutterWidth: gutterWidth),
                DiffColumn(side: .new, minX: half, width: viewport - half, gutterWidth: gutterWidth)]
    }

    /// The column showing `side`, or the only one there is.
    package func column(_ side: DiffSide?, inWidth viewport: CGFloat, file: Int? = nil) -> DiffColumn {
        let columns = columns(inWidth: viewport, file: file)
        return columns.first { $0.side == side } ?? columns[0]
    }

    /// Where a column's text begins, in the document view.
    package func codeX(_ column: DiffColumn) -> CGFloat {
        column.minX + column.gutterWidth + metrics.codePadding
    }

    /// Where wrapped text begins: pinned to the viewport like the gutter.
    package func wrappedCodeX(_ column: DiffColumn, visibleMinX: CGFloat) -> CGFloat {
        visibleMinX + column.minX + column.gutterWidth + metrics.codePadding
    }

    /// Room for wrapped text in a column.
    package func wrapWidth(_ column: DiffColumn) -> CGFloat {
        max(0, column.width - column.gutterWidth - 2 * metrics.codePadding)
    }

    /// How wide the document view must be for text `textWidth` wide to be
    /// scrolled fully into the narrowest column.
    package func canvasWidth(textWidth: CGFloat, viewport: CGFloat) -> CGFloat {
        let room = columns(inWidth: viewport).map { $0.width - $0.gutterWidth }.min() ?? viewport
        return viewport + max(0, textWidth + 2 * metrics.codePadding - room)
    }

    /// Which of a row's two line indices a column shows. Nil is filler.
    static func lineIndex(on side: DiffSide?, old: Int?, new: Int?) -> Int? {
        switch side {
        case .old: old
        case .new: new
        case nil: new ?? old
        }
    }
}
