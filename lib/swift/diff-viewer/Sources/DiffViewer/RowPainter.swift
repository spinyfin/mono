import AppKit
import DiffModel

/// Draws rows into a flipped context. Line numbers, signs and header text are
/// pinned to the visible left edge; only code scrolls sideways.
@MainActor
struct RowPainter {
    let layout: DiffLayout
    let theme: DiffTheme
    let context: CGContext
    /// The horizontal span that pinned content is placed in.
    let visible: CGRect

    private var metrics: DiffMetrics { layout.metrics }

    // MARK: Code

    /// `row` is the whole row; `words` are UTF-8 ranges within the line.
    /// `selected` counts UTF-16 units of the whole line.
    func drawCode(_ line: DiffLine, _ laidOut: LaidOutLine, words: [Range<Int>],
                  selected: (range: Range<Int>, continues: Bool)?, in row: CGRect) {
        let colors = colors(for: line.kind)
        fill(row, colors.background)

        let codeX = layout.gutterWidth + metrics.codePadding
        if let wordColor = colors.word {
            for range in laidOut.text.utf16Ranges(words) {
                let start = CTLineGetOffsetForStringIndex(laidOut.line, range.lowerBound, nil)
                let end = CTLineGetOffsetForStringIndex(laidOut.line, range.upperBound, nil)
                context.setFillColor(wordColor.cgColor)
                context.addPath(CGPath(roundedRect: CGRect(x: codeX + min(start, end), y: row.minY + 1,
                                                           width: max(abs(end - start), 2), height: row.height - 2),
                                       cornerWidth: 2, cornerHeight: 2, transform: nil))
                context.fillPath()
            }
        }
        if let selected { drawSelection(selected, of: laidOut, x: codeX, in: row) }
        let baseline = baseline(in: row)
        draw(laidOut.line, theme.text, x: codeX, baseline: baseline)

        var end = codeX + laidOut.width + metrics.advance
        if laidOut.text.isTruncated { end += drawBadge("⋯ line truncated", x: end, in: row) + metrics.advance }
        if line.hasNoFinalNewline { _ = drawBadge("no newline at end of file", x: end, in: row) }

        drawGutter(line, colors, in: row, baseline: baseline)
    }

    private func drawSelection(_ selected: (range: Range<Int>, continues: Bool), of laidOut: LaidOutLine,
                               x: CGFloat, in row: CGRect) {
        let shown = laidOut.text.string.utf16.count
        let start = CTLineGetOffsetForStringIndex(laidOut.line, min(selected.range.lowerBound, shown), nil)
        var end = CTLineGetOffsetForStringIndex(laidOut.line, min(selected.range.upperBound, shown), nil)
        // Through the line break, or the part of a cut line that is not drawn.
        if selected.continues || selected.range.upperBound > shown { end = max(start, row.maxX - x) }
        fill(CGRect(x: x + min(start, end), y: row.minY, width: abs(end - start), height: row.height),
             theme.selectionBackground)
    }

    private func drawGutter(_ line: DiffLine, _ colors: LineColors, in row: CGRect, baseline: CGFloat) {
        let x = visible.minX
        fill(CGRect(x: x, y: row.minY, width: layout.gutterWidth, height: row.height), colors.gutter)
        for (column, number) in [line.oldLineNumber, line.newLineNumber].enumerated() {
            guard let number else { continue }
            let text = LineText.layOut(String(number), font: metrics.font)
            let right = x + CGFloat(column + 1) * layout.numberColumn - 7
            draw(text, theme.secondaryText, x: right - width(of: text), baseline: baseline)
        }
        if let sign = colors.sign {
            draw(LineText.layOut(sign, font: metrics.font), theme.text,
                 x: x + 2 * layout.numberColumn + metrics.advance / 2, baseline: baseline)
        }
    }

    private struct LineColors {
        let background: NSColor
        let gutter: NSColor
        let word: NSColor?
        let sign: String?
    }

    private func colors(for kind: DiffLineKind) -> LineColors {
        switch kind {
        case .context:
            LineColors(background: theme.background, gutter: theme.background, word: nil, sign: nil)
        case .addition:
            LineColors(background: theme.additionBackground, gutter: theme.additionGutter,
                       word: theme.additionWord, sign: "+")
        case .deletion:
            LineColors(background: theme.deletionBackground, gutter: theme.deletionGutter,
                       word: theme.deletionWord, sign: "−")
        }
    }

    // MARK: Headers and notices

    /// `row` includes the space above the header, if the file has one.
    func drawFileHeader(file index: Int, in row: CGRect) {
        let file = layout.document.files[index]
        let band = CGRect(x: row.minX, y: row.maxY - metrics.fileHeaderHeight,
                          width: row.width, height: metrics.fileHeaderHeight)
        fill(CGRect(x: row.minX, y: row.minY, width: row.width, height: row.height - band.height), theme.background)
        fill(band, theme.headerBackground)
        fill(CGRect(x: band.minX, y: band.minY, width: band.width, height: 1), theme.border)
        fill(CGRect(x: band.minX, y: band.maxY - 1, width: band.width, height: 1), theme.border)

        var x = visible.minX + 10
        drawChevron(collapsed: layout.collapsed.contains(index), center: CGPoint(x: x + 5, y: band.midY))
        x += 20
        let badge = Self.badge(for: file.status)
        let badgeColor = switch file.status {
        case .added: theme.additionText
        case .deleted: theme.deletionText
        case .modified, .renamed, .copied: theme.secondaryText
        }
        let badgeRect = CGRect(x: x, y: band.midY - 8, width: 16, height: 16)
        context.setStrokeColor(badgeColor.cgColor)
        context.addPath(CGPath(roundedRect: badgeRect.insetBy(dx: 0.5, dy: 0.5),
                               cornerWidth: 3, cornerHeight: 3, transform: nil))
        context.strokePath()
        let letter = LineText.layOut(badge, font: .systemFont(ofSize: 10, weight: .bold))
        draw(letter, badgeColor, x: badgeRect.midX - width(of: letter) / 2, baseline: band.midY + 3.5)
        x += 24

        let baseline = baseline(in: band)
        var right = visible.maxX - 12
        let counts = layout.counts[index]
        for (text, color) in [("−\(counts.deletions)", theme.deletionText),
                              ("+\(counts.additions)", theme.additionText)] where !file.hunks.isEmpty {
            let line = LineText.layOut(text, font: metrics.boldFont)
            right -= width(of: line)
            draw(line, color, x: right, baseline: baseline)
            right -= metrics.advance
        }
        if let old = file.oldMode, let new = file.newMode, old != new {
            let line = LineText.layOut("\(old) → \(new)", font: metrics.font)
            right -= width(of: line) + metrics.advance
            draw(line, theme.secondaryText, x: right, baseline: baseline)
        }

        let title = LineText.layOut(DiffLayout.title(for: file), font: metrics.boldFont)
        let available = max(0, right - metrics.advance - x)
        if let fitted = CTLineCreateTruncatedLine(title, available, .middle,
                                                  LineText.layOut("…", font: metrics.boldFont)) {
            draw(fitted, theme.text, x: x, baseline: baseline)
        }
    }

    private static func badge(for status: DiffFileStatus) -> String {
        switch status {
        case .added: "A"
        case .deleted: "D"
        case .modified: "M"
        case .renamed: "R"
        case .copied: "C"
        }
    }

    private func drawChevron(collapsed: Bool, center: CGPoint) {
        let points: [CGPoint] = collapsed
            ? [CGPoint(x: -2, y: -4), CGPoint(x: 2, y: 0), CGPoint(x: -2, y: 4)]
            : [CGPoint(x: -4, y: -2), CGPoint(x: 0, y: 2), CGPoint(x: 4, y: -2)]
        context.setStrokeColor(theme.secondaryText.cgColor)
        context.setLineWidth(1.5)
        context.addLines(between: points.map { CGPoint(x: center.x + $0.x, y: center.y + $0.y) })
        context.strokePath()
        context.setLineWidth(1)
    }

    func drawHunkHeader(_ title: String, in row: CGRect) {
        fill(row, theme.hunkBackground)
        draw(LineText.layOut(LineText(ArraySlice(title.utf8)).string, font: metrics.font), theme.secondaryText,
             x: visible.minX + layout.gutterWidth + metrics.codePadding, baseline: baseline(in: row))
    }

    func drawNotice(_ message: String, in row: CGRect) {
        fill(row, theme.background)
        let line = LineText.layOut(message, font: metrics.font)
        draw(line, theme.secondaryText, x: visible.minX + max(12, (visible.width - width(of: line)) / 2),
             baseline: baseline(in: row))
    }

    // MARK: Primitives

    private func drawBadge(_ text: String, x: CGFloat, in row: CGRect) -> CGFloat {
        let line = LineText.layOut(text, font: metrics.font)
        let width = width(of: line) + 8
        fill(CGRect(x: x, y: row.minY + 1, width: width, height: row.height - 2), theme.hunkBackground)
        draw(line, theme.secondaryText, x: x + 4, baseline: baseline(in: row))
        return width
    }

    private func baseline(in row: CGRect) -> CGFloat {
        (row.minY + (row.height - metrics.ascent - metrics.descent) / 2 + metrics.ascent).rounded()
    }

    private func width(of line: CTLine) -> CGFloat {
        CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
    }

    private func fill(_ rect: CGRect, _ color: NSColor) {
        context.setFillColor(color.cgColor)
        context.fill(rect)
    }

    private func draw(_ line: CTLine, _ color: NSColor, x: CGFloat, baseline: CGFloat) {
        context.setFillColor(color.cgColor)
        context.textMatrix = CGAffineTransform(scaleX: 1, y: -1)
        context.textPosition = CGPoint(x: x, y: baseline)
        CTLineDraw(line, context)
    }
}
