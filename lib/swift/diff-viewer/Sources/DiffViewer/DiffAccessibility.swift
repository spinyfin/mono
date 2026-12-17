import AppKit
import DiffModel

/// A file header as VoiceOver presses it.
final class DiffHeaderElement: NSAccessibilityElement {
    var press: (@MainActor () -> Void)?

    override func accessibilityPerformPress() -> Bool {
        guard let press else { return false }
        MainActor.assumeIsolated { press() }
        return true
    }
}

extension DiffLayout {
    /// What VoiceOver says for a row.
    package func spokenDescription(of row: DiffRowPosition) -> String {
        let file = diffFile(at: row.file)
        switch self[row] {
        case .fileHeader:
            return spokenHeader(file: row.file)
        case .notice:
            return Self.notice(for: file)
        case let .hunkHeader(hunk):
            return "Hunk, \(hunkTitle(file: row.file, hunk: hunk))"
        case let .lines(hunk, old, new):
            let lines = file.hunks[hunk].lines
            // A context row is one line, even where two columns show it; a
            // side-by-side change may hold two.
            let indices = old == new ? [old] : [old, new]
            return indices.compactMap { $0 }.map { spokenLine(lines[$0], inFile: row.file) }.joined(separator: "; ")
        }
    }

    private func spokenLine(_ line: DiffLine, inFile file: Int) -> String {
        let kind = switch line.kind {
        case .addition: "added"
        case .deletion: "removed"
        case .context: "unchanged"
        }
        let number = (line.kind == .deletion ? line.oldLineNumber : line.newLineNumber) ?? 0
        let shown = LineText(bytes(of: line, inFile: file))
        var text = shown.string.allSatisfy(\.isWhitespace) ? "blank" : shown.string
        if shown.isTruncated { text += ", line truncated" }
        if line.hasNoFinalNewline { text += ", no newline at end of file" }
        return "Line \(number), \(kind): \(text)"
    }

    package func spokenHeader(file index: Int) -> String {
        let file = diffFile(at: index)
        let status = switch file.status {
        case .added: "added"
        case .deleted: "deleted"
        case .modified: "modified"
        case .renamed: "renamed"
        case .copied: "copied"
        }
        var parts = ["File \(Self.title(for: file))", status]
        if !file.hunks.isEmpty {
            parts.append("\(counts[index].additions) added, \(counts[index].deletions) removed")
        }
        if let note = headerNote(ofFile: index) { parts.append(note) }
        parts.append(collapsed.contains(index) ? "collapsed" : "expanded")
        return parts.joined(separator: ", ")
    }
}

extension DiffCanvasView {
    package override func isAccessibilityElement() -> Bool { true }
    package override func accessibilityRole() -> NSAccessibility.Role? { .group }
    package override func accessibilityLabel() -> String? { "Diff" }

    /// One element per row in view, kept between calls so VoiceOver does not
    /// lose its place.
    package override func accessibilityChildren() -> [Any]? {
        guard let layoutModel else { return [] }
        var visible = enclosingScrollView?.documentVisibleRect ?? bounds
        // The sticky header covers the top rows and speaks for itself.
        visible.origin.y += coveredHeight
        visible.size.height -= coveredHeight

        var elements: [NSAccessibilityElement] = []
        var kept: [DiffRowPosition: NSAccessibilityElement] = [:]
        var next = layoutModel.position(atOffset: max(0, visible.minY))
        while let row = next, layoutModel.offset(of: row) < visible.maxY {
            let element = accessibilityElements[row] ?? makeElement(for: row, in: layoutModel)
            // A header's row includes the space above it.
            var frame = CGRect(x: visible.minX, y: layoutModel.offset(of: row),
                               width: visible.width, height: layoutModel.height(of: row))
            if row.row == 0 {
                frame.origin.y = layoutModel.headerTop(row.file)
                frame.size.height = layoutModel.metrics.fileHeaderHeight
            }
            // Parent space counts up from the bottom, even in a flipped view.
            frame.origin.y = bounds.height - frame.maxY
            element.setAccessibilityFrameInParentSpace(frame)
            elements.append(element)
            kept[row] = element
            next = layoutModel.position(after: row)
        }
        accessibilityElements = kept
        return elements
    }

    private func makeElement(for row: DiffRowPosition, in layout: DiffLayout) -> NSAccessibilityElement {
        let description = layout.spokenDescription(of: row)
        let element: NSAccessibilityElement
        if row.row == 0 {
            let header = DiffHeaderElement()
            header.press = { [weak self] in self?.onClickHeader?(row.file) }
            header.setAccessibilityRole(.button)
            header.setAccessibilityLabel(description)
            element = header
        } else {
            element = NSAccessibilityElement()
            element.setAccessibilityRole(.staticText)
            element.setAccessibilityValue(description)
        }
        element.setAccessibilityParent(self)
        return element
    }

    package override func accessibilityHitTest(_ point: NSPoint) -> Any? {
        // AppKit asks on the main thread; `Any` cannot be returned across the check.
        nonisolated(unsafe) var found: Any = self
        MainActor.assumeIsolated {
            let children = accessibilityChildren() as? [NSAccessibilityElement] ?? []
            if let child = children.first(where: { $0.accessibilityFrame().contains(point) }) { found = child }
        }
        return found
    }

    /// Drops the elements of a layout that has been replaced.
    func resetAccessibility() {
        accessibilityElements = [:]
        NSAccessibility.post(element: self, notification: .layoutChanged)
    }
}

extension StickyHeaderView {
    package override func isAccessibilityElement() -> Bool { file != nil }
    package override func accessibilityRole() -> NSAccessibility.Role? { .button }

    package override func accessibilityLabel() -> String? {
        guard let layoutModel, let file, file < layoutModel.fileCount else { return nil }
        return layoutModel.spokenHeader(file: file)
    }

    package override func accessibilityPerformPress() -> Bool {
        guard let file else { return false }
        onClick?(file)
        return true
    }
}
