import AppKit
import DiffModel

/// Draws rows into a flipped context. Columns, line numbers, signs and header
/// text are pinned to the viewport; only code scrolls sideways.
@MainActor
struct RowPainter {
    let layout: DiffLayout
    let theme: DiffTheme
    let context: CGContext
    /// The horizontal span that pinned content is placed in.
    let visible: CGRect

    private var metrics: DiffMetrics { layout.metrics }

    // MARK: Code

    /// One column of a code row. `row` is the whole row; `words` are UTF-8
    /// ranges within the line. `selected` counts UTF-16 units of the whole line.
    /// Returns how wide the text and its badges are, and the move-label frame.
    func drawCode(_ line: DiffLine, _ laidOut: LaidOutLine, words: [Range<Int>],
                  selected: (range: Range<Int>, continues: Bool)?, moved: Bool, moveLabel: String?,
                  marks: [(range: Range<Int>, focused: Bool)] = [],
                  decorations: GutterDecorations = GutterDecorations(),
                  in column: DiffColumn, of row: CGRect) -> (width: CGFloat, label: CGRect?, decorations: DrawnGutterDecorations) {
        let colors = colors(for: line.kind, moved: moved, picked: decorations.picked)
        let band = band(of: column, in: row)
        fill(band, colors.background)

        let codeX = laidOut.wraps ? layout.wrappedCodeX(column, visibleMinX: visible.minX) : layout.codeX(column)
        context.saveGState()
        // Keeps a long line out of the column beside it.
        let left = visible.minX + column.minX + column.gutterWidth
        let clipRect = CGRect(x: left, y: row.minY, width: max(0, band.maxX - left), height: row.height)
        context.clip(to: clipRect)
        if let wordColor = colors.word {
            for range in laidOut.text.utf16Ranges(words) {
                drawHighlight(range, of: laidOut, x: codeX, in: row, color: wordColor)
            }
        }
        if let selected { drawSelection(selected, of: laidOut, x: codeX, in: row) }
        for (index, fragment) in laidOut.fragments.enumerated() {
            draw(fragment.line, colored: laidOut.isColored, x: laidOut.fragmentX(index, codeX: codeX),
                 baseline: baseline(ofFragment: index, in: row))
        }
        for mark in marks { drawMark(mark.range, focused: mark.focused, of: laidOut, x: codeX, in: row) }

        var cursor = laidOut.fragments.last?.width ?? laidOut.width
        let lastLine = max(0, laidOut.fragments.count - 1)
        let availableWidth = laidOut.wraps
            ? max(0, layout.wrapWidth(column) - (lastLine == 0 ? 0 : laidOut.continuationIndent))
            : nil
        var labelFrame: CGRect?
        let badges: [(text: String, color: NSColor?, isMoveLabel: Bool)] = [
            laidOut.text.isTruncated ? (LineText.truncatedBadge, nil, false) : nil,
            line.hasNoFinalNewline ? (LineText.noFinalNewlineBadge, nil, false) : nil,
            moveLabel.map { ($0, theme.moveText, true) },
        ].compactMap { $0 }
        let widths = badges.map { LineText.badgeWidth($0.text, font: metrics.font) }
        let placements = LineText.badgePlacements(lastFragmentWidth: cursor, badgeWidths: widths,
                                                  advance: metrics.advance,
                                                  availableWidth: laidOut.wraps ? availableWidth : nil)
        for (entry, placement) in zip(badges, placements) {
            let badgeLineIndex = lastLine + placement.line
            let badgeRow = fragmentBand(badgeLineIndex, in: row)
            let badgeOriginX = laidOut.fragmentX(badgeLineIndex, codeX: codeX)
            let badge = drawBadge(entry.text, x: badgeOriginX + placement.x, in: badgeRow, color: entry.color)
            if entry.isMoveLabel {
                let clipped = badge.frame.intersection(clipRect)
                if clipped.width > 0.5, clipped.height > 0.5 {
                    labelFrame = clipped
                }
            }
            cursor = placement.x + badge.width
        }
        context.restoreGState()

        let gutterBaseline = baseline(ofFragment: 0, in: row)
        let drawn = drawGutter(line, colors, moved: moved, decorations: decorations,
                               in: column, of: row, baseline: gutterBaseline)
        return (laidOut.wraps ? 0 : cursor, labelFrame, drawn)
    }

    /// The space beside a line that has no partner on the other side.
    func drawFiller(_ column: DiffColumn, in row: CGRect) {
        fill(band(of: column, in: row), theme.fillerBackground)
    }

    func drawDivider(before column: DiffColumn, in row: CGRect) {
        fill(CGRect(x: visible.minX + column.minX, y: row.minY, width: 1, height: row.height), theme.border)
    }

    /// A column's part of a row. The outer edges also cover what is drawn
    /// beyond the viewport.
    private func band(of column: DiffColumn, in row: CGRect) -> CGRect {
        let left = column.minX == 0 ? row.minX : visible.minX + column.minX
        let right = column.maxX >= visible.width ? row.maxX : visible.minX + column.maxX
        return CGRect(x: left, y: row.minY, width: max(0, right - left), height: row.height)
    }

    private func drawSelection(_ selected: (range: Range<Int>, continues: Bool), of laidOut: LaidOutLine,
                               x: CGFloat, in row: CGRect) {
        let shown = laidOut.text.string.utf16.count
        let lastIndex = laidOut.fragments.count - 1
        for (index, fragment) in laidOut.fragments.enumerated() {
            let isLast = index == lastIndex
            if !isLast, selected.range.lowerBound >= fragment.range.upperBound { continue }
            let band = fragmentBand(index, in: row)
            let lower = max(selected.range.lowerBound, fragment.range.lowerBound)
            var upper = min(selected.range.upperBound, fragment.range.upperBound)
            let pastFragment = selected.range.upperBound > fragment.range.upperBound
                || (isLast && (selected.continues || selected.range.upperBound > shown))
            if lower >= upper, !pastFragment { continue }
            if lower >= upper, pastFragment { upper = fragment.range.upperBound }
            let fx = laidOut.fragmentX(index, codeX: x)
            let start = CTLineGetOffsetForStringIndex(fragment.line, min(lower, shown), nil)
            var end = CTLineGetOffsetForStringIndex(fragment.line, min(upper, shown), nil)
            if pastFragment { end = max(start, band.maxX - fx) }
            fill(CGRect(x: fx + min(start, end), y: band.minY, width: abs(end - start), height: band.height),
                 theme.selectionBackground)
        }
    }

    private func drawHighlight(_ range: Range<Int>, of laidOut: LaidOutLine, x: CGFloat, in row: CGRect,
                               color: NSColor) {
        for (index, fragment) in laidOut.fragments.enumerated() {
            let lower = max(range.lowerBound, fragment.range.lowerBound)
            let upper = min(range.upperBound, fragment.range.upperBound)
            guard lower < upper else { continue }
            let fx = laidOut.fragmentX(index, codeX: x)
            let start = CTLineGetOffsetForStringIndex(fragment.line, lower, nil)
            let end = CTLineGetOffsetForStringIndex(fragment.line, upper, nil)
            let band = fragmentBand(index, in: row)
            context.setFillColor(color.cgColor)
            context.addPath(CGPath(roundedRect: CGRect(x: fx + min(start, end), y: band.minY + 1,
                                                       width: max(abs(end - start), 2), height: band.height - 2),
                                   cornerWidth: 2, cornerHeight: 2, transform: nil))
            context.fillPath()
        }
    }

    /// A dotted line under the name, over whatever is behind the text, and an
    /// outline round the one the keyboard is on.
    private func drawMark(_ range: Range<Int>, focused: Bool, of laidOut: LaidOutLine, x: CGFloat, in row: CGRect) {
        context.saveGState()
        defer { context.restoreGState() }
        context.setStrokeColor(theme.secondaryText.cgColor)
        context.setLineWidth(1)
        for rect in laidOut.rects(of: range, x: x, top: row.minY, lineHeight: metrics.lineHeight) {
            if focused {
                context.setLineDash(phase: 0, lengths: [])
                context.stroke(rect.insetBy(dx: 0.5, dy: 0.5))
            }
            context.setLineDash(phase: 0, lengths: [1, 2])
            context.strokeLineSegments(between: [CGPoint(x: rect.minX, y: rect.maxY - 1.5),
                                                 CGPoint(x: rect.maxX, y: rect.maxY - 1.5)])
        }
    }

    private func drawGutter(_ line: DiffLine, _ colors: LineColors, moved: Bool,
                            decorations: GutterDecorations, in column: DiffColumn,
                            of row: CGRect, baseline: CGFloat) -> DrawnGutterDecorations {
        let x = visible.minX + column.minX
        fill(CGRect(x: x, y: row.minY, width: column.gutterWidth, height: row.height), colors.gutter)
        if moved {
            // A shape, not a tint, so moved lines stay distinct without colour.
            fill(CGRect(x: x + column.gutterWidth - 2, y: row.minY, width: 2, height: row.height), theme.text)
        }
        var drawn = DrawnGutterDecorations()
        let lane = metrics.lineHeight
        if decorations.showsAddButton, layout.addLaneWidth > 0 {
            let side = min(lane - 2, 18)
            let frame = CGRect(x: x + (layout.addLaneWidth - side) / 2,
                               y: row.minY + (lane - side) / 2, width: side, height: side)
            drawAddButton(in: frame)
            drawn.addButton = frame
        }
        if !decorations.marks.isEmpty, layout.markLaneWidth > 0 {
            var markX = x + layout.addLaneWidth
            for mark in decorations.marks {
                let markWidth = min(GutterMarkStyle.width(of: mark, font: metrics.font),
                                    max(0, x + layout.addLaneWidth + layout.markLaneWidth - markX))
                guard markWidth > 0 else { break }
                let frame = CGRect(x: markX, y: row.minY + 1, width: markWidth, height: lane - 2)
                drawMark(mark, in: frame, baseline: baseline)
                drawn.marks.append(GutterHit(frame: frame, value: mark))
                markX += markWidth
            }
        }
        let numberX = x + layout.addLaneWidth + layout.markLaneWidth
        let numbers = switch column.side {
        case .old: [line.oldLineNumber]
        case .new: [line.newLineNumber]
        case nil: [line.oldLineNumber, line.newLineNumber]
        }
        for (index, number) in numbers.enumerated() {
            guard let number else { continue }
            let text = LineText.layOut(String(number), font: metrics.font)
            let right = numberX + CGFloat(index + 1) * layout.numberColumn - 7
            draw(text, theme.secondaryText, x: right - width(of: text), baseline: baseline)
        }
        if let side = decorations.cursorSide {
            let index = column.side == nil && side == .new ? 1 : 0
            let frame = CGRect(x: numberX + CGFloat(index) * layout.numberColumn + 1,
                               y: row.minY + 1, width: layout.numberColumn - 2, height: row.height - 2)
            context.saveGState()
            context.setStrokeColor(theme.text.cgColor)
            context.setLineWidth(1)
            context.stroke(frame.insetBy(dx: 0.5, dy: 0.5))
            context.restoreGState()
        }
        if let sign = colors.sign {
            draw(LineText.layOut(sign, font: metrics.font), theme.text,
                 x: numberX + CGFloat(numbers.count) * layout.numberColumn + metrics.advance / 2,
                 baseline: baseline)
        }
        return drawn
    }

    private func drawAddButton(in frame: CGRect) {
        let path = CGPath(roundedRect: frame.insetBy(dx: 0.5, dy: 0.5), cornerWidth: 4, cornerHeight: 4,
                          transform: nil)
        context.setFillColor(theme.background.cgColor)
        context.addPath(path)
        context.fillPath()
        context.setStrokeColor(theme.border.cgColor)
        context.addPath(path)
        context.strokePath()
        let mid = CGPoint(x: frame.midX, y: frame.midY)
        let arm = max(2, frame.width / 5)
        context.setStrokeColor(theme.text.cgColor)
        context.setLineWidth(1.5)
        context.move(to: CGPoint(x: mid.x - arm, y: mid.y))
        context.addLine(to: CGPoint(x: mid.x + arm, y: mid.y))
        context.move(to: CGPoint(x: mid.x, y: mid.y - arm))
        context.addLine(to: CGPoint(x: mid.x, y: mid.y + arm))
        context.strokePath()
        context.setLineWidth(1)
    }

    /// A small speech bubble: this file has content between its lines.
    private func drawInlineBubble(in frame: CGRect) {
        let body = frame.insetBy(dx: 1, dy: 1)
        let path = CGMutablePath()
        path.addRoundedRect(in: CGRect(x: body.minX, y: body.minY,
                                       width: body.width, height: body.height - 3),
                            cornerWidth: 3, cornerHeight: 3)
        path.move(to: CGPoint(x: body.minX + 3, y: body.maxY - 3))
        path.addLine(to: CGPoint(x: body.minX + 3, y: body.maxY))
        path.addLine(to: CGPoint(x: body.minX + 7, y: body.maxY - 3))
        context.setStrokeColor(theme.secondaryText.cgColor)
        context.setLineWidth(1)
        context.addPath(path)
        context.strokePath()
    }

    private func drawMark(_ mark: DiffLineMark, in frame: CGRect, baseline: CGFloat) {
        let path = CGPath(roundedRect: frame, cornerWidth: 3, cornerHeight: 3, transform: nil)
        context.setFillColor(theme.hunkBackground.cgColor)
        context.addPath(path)
        context.fillPath()
        let text = LineText.layOut(GutterMarkStyle.text(for: mark), font: metrics.font)
        draw(text, theme.text, x: frame.minX + 3, baseline: baseline)
    }

    private struct LineColors {
        let background: NSColor
        let gutter: NSColor
        let word: NSColor?
        let sign: String?
    }

    private func colors(for kind: DiffLineKind, moved: Bool = false, picked: Bool = false) -> LineColors {
        if picked {
            let sign: String? = switch kind {
            case .context: nil
            case .addition: "+"
            case .deletion: "−"
            }
            return LineColors(background: theme.pickedBackground, gutter: theme.pickedGutter,
                              word: nil, sign: sign)
        }
        if moved {
            let sign = kind == .addition ? "+" : "−"
            return LineColors(background: theme.moveBackground, gutter: theme.moveGutter,
                              word: nil, sign: sign)
        }
        switch kind {
        case .context:
            return LineColors(background: theme.background, gutter: theme.background, word: nil, sign: nil)
        case .addition:
            return LineColors(background: theme.additionBackground, gutter: theme.additionGutter,
                              word: theme.additionWord, sign: "+")
        case .deletion:
            return LineColors(background: theme.deletionBackground, gutter: theme.deletionGutter,
                              word: theme.deletionWord, sign: "−")
        }
    }

    // MARK: Headers and notices

    struct FileHeaderHits {
        var source: (source: DiffFileID, frame: CGRect)?
        var contextToggle: CGRect?
    }

    /// `row` includes the space above the header, if the file has one.
    /// Returns the clickable "Mostly moved from" label when one was drawn.
    @discardableResult
    func drawFileHeader(file index: Int, in row: CGRect) -> FileHeaderHits {
        let file = layout.diffFile(at: index)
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
        if layout.hasInlineContent(file: index) {
            let side: CGFloat = 14
            right -= side
            drawInlineBubble(in: CGRect(x: right, y: band.midY - side / 2, width: side, height: side))
            right -= metrics.advance
        }
        if counts.moved > 0 {
            let line = LineText.layOut(", \(counts.moved) moved", font: metrics.boldFont)
            right -= width(of: line)
            draw(line, theme.moveText, x: right, baseline: baseline)
        }
        for (text, color) in [("−\(counts.deletions)", theme.deletionText),
                              ("+\(counts.additions)", theme.additionText)] where !file.hunks.isEmpty {
            let line = LineText.layOut(text, font: metrics.boldFont)
            right -= width(of: line)
            draw(line, color, x: right, baseline: baseline)
            right -= metrics.advance
        }
        var sourceHit: (source: DiffFileID, frame: CGRect)?
        if let summary = layout.mostlyMoved(ofFile: index), let text = summary.label,
           let origin = summary.primaryOrigin {
            let badgeWidth = width(of: LineText.layOut(text, font: metrics.font)) + 8
            right -= badgeWidth
            sourceHit = (origin, drawBadge(text, x: right, in: band, color: theme.moveText).frame)
            right -= metrics.advance
        }
        var notes: [String] = []
        if let old = file.oldMode, let new = file.newMode, old != new { notes.append("\(old) → \(new)") }
        var contextToggle: CGRect?
        if let note = layout.headerNote(ofFile: index) {
            if note.isContextToggle {
                let badgeWidth = width(of: LineText.layOut(note.text, font: metrics.font)) + 8
                right -= badgeWidth
                contextToggle = drawBadge(note.text, x: right, in: band).frame
                right -= metrics.advance
            } else {
                notes.append(note.text)
            }
        }
        for note in notes {
            let line = LineText.layOut(note, font: metrics.font)
            right -= width(of: line) + metrics.advance
            draw(line, theme.secondaryText, x: right, baseline: baseline)
        }

        let title = LineText.layOut(DiffLayout.title(for: file), font: metrics.boldFont)
        let available = max(0, right - metrics.advance - x)
        if let fitted = CTLineCreateTruncatedLine(title, available, .middle,
                                                  LineText.layOut("…", font: metrics.boldFont)) {
            draw(fitted, theme.text, x: x, baseline: baseline)
        }
        return FileHeaderHits(source: sourceHit, contextToggle: contextToggle)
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

    /// Returns the clickable expand/collapse hits painted in `row`.
    func drawContextGap(file: Int, gap: Int, in row: CGRect) -> [DiffContextHit] {
        fill(row, theme.hunkBackground)
        guard let expansion = layout.expansion(ofFile: file),
              expansion.gaps.indices.contains(gap) else { return [] }
        let info = expansion.gaps[gap]
        let remaining = expansion.revealed[gap].remaining(in: info)
        let base = baseline(in: row)
        if expansion.loading || expansion.contents == nil {
            let text = remaining > 0
                ? "\(remaining) unchanged \(remaining == 1 ? "line" : "lines") hidden — loading file…"
                : "Loading file contents…"
            draw(LineText.layOut(text, font: metrics.font), theme.secondaryText,
                 x: visible.minX + layout.gutterWidth + metrics.codePadding, baseline: base)
            return []
        }
        let offers = expansion.offers(gap: gap)
        var hits: [DiffContextHit] = []
        var x = visible.minX + layout.gutterWidth + metrics.codePadding
        if offers.fromAbove {
            let badge = drawBadge("20 more below", x: x, in: row)
            hits.append(DiffContextHit(frame: badge.frame, file: file, gap: gap, amount: .fromAbove))
            x += badge.width + metrics.advance
        }
        if offers.fromBelow {
            let badge = drawBadge("20 more above", x: x, in: row)
            hits.append(DiffContextHit(frame: badge.frame, file: file, gap: gap, amount: .fromBelow))
            x += badge.width + metrics.advance
        }
        let label = remaining == 1 ? "1 unchanged line hidden" : "\(remaining) unchanged lines hidden"
        let title = LineText.layOut(label, font: metrics.font)
        draw(title, theme.secondaryText, x: x, baseline: base)
        x += width(of: title) + metrics.advance * 2
        if offers.all {
            let badge = drawBadge("Show all", x: x, in: row, color: theme.text)
            hits.append(DiffContextHit(frame: badge.frame, file: file, gap: gap, amount: .all))
        }
        return hits
    }

    func drawNotice(_ message: String, in row: CGRect) {
        fill(row, theme.background)
        let line = LineText.layOut(message, font: metrics.font)
        draw(line, theme.secondaryText, x: visible.minX + max(12, (visible.width - width(of: line)) / 2),
             baseline: baseline(in: row))
    }

    // MARK: Primitives

    private func drawBadge(_ text: String, x: CGFloat, in row: CGRect,
                           color: NSColor? = nil) -> (width: CGFloat, frame: CGRect) {
        let line = LineText.layOut(text, font: metrics.font)
        let width = width(of: line) + 8
        let frame = CGRect(x: x, y: row.minY + 1, width: width, height: row.height - 2)
        fill(frame, theme.hunkBackground)
        draw(line, color ?? theme.secondaryText, x: x + 4, baseline: baseline(in: row))
        return (width, frame)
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

    private func fragmentBand(_ index: Int, in row: CGRect) -> CGRect {
        CGRect(x: row.minX, y: row.minY + CGFloat(index) * metrics.lineHeight,
               width: row.width, height: metrics.lineHeight)
    }

    private func baseline(ofFragment index: Int, in row: CGRect) -> CGFloat {
        baseline(in: fragmentBand(index, in: row))
    }

    /// Source text, each run in its syntax colour.
    private func draw(_ line: CTLine, colored: Bool, x: CGFloat, baseline: CGFloat) {
        guard colored, let runs = CTLineGetGlyphRuns(line) as? [CTRun] else {
            draw(line, theme.text, x: x, baseline: baseline)
            return
        }
        context.textMatrix = CGAffineTransform(scaleX: 1, y: -1)
        for run in runs {
            let attributes = CTRunGetAttributes(run) as NSDictionary
            let color = (attributes[LineText.syntaxColorKey] as? NSNumber)
                .flatMap { SyntaxColor(rawValue: $0.uint8Value) }
                .flatMap { theme.syntax[$0] }
            context.setFillColor((color ?? theme.text).cgColor)
            // A run places its glyphs from the start of the line.
            context.textPosition = CGPoint(x: x, y: baseline)
            CTRunDraw(run, context, CFRange(location: 0, length: 0))
        }
    }

    private func draw(_ line: CTLine, _ color: NSColor, x: CGFloat, baseline: CGFloat) {
        context.setFillColor(color.cgColor)
        context.textMatrix = CGAffineTransform(scaleX: 1, y: -1)
        context.textPosition = CGPoint(x: x, y: baseline)
        CTLineDraw(line, context)
    }
}
