import AppKit
import DiffModel

/// A file header as VoiceOver presses it.
final class DiffHeaderElement: NSAccessibilityElement {
    var press: (@MainActor () -> Void)?
    var actions: [NSAccessibilityCustomAction] = []

    override func accessibilityPerformPress() -> Bool {
        guard let press else { return false }
        MainActor.assumeIsolated { press() }
        return true
    }

    override func accessibilityCustomActions() -> [NSAccessibilityCustomAction]? {
        actions.isEmpty ? nil : actions
    }
}

extension DiffLayout {
    /// What VoiceOver says for a row.
    package func spokenDescription(of row: DiffRowPosition, pickedRange: DiffLineRange? = nil) -> String {
        let file = diffFile(at: row.file)
        switch self[row] {
        case .fileHeader:
            return spokenHeader(file: row.file)
        case .notice:
            return Self.notice(for: file)
        case let .hunkHeader(hunk):
            return "Hunk, \(hunkTitle(file: row.file, hunk: hunk))"
        case let .contextGap(gap):
            return spokenGap(gap, inFile: row.file)
        case let .expandedContext(gap, offset):
            if let expansion = expansion(ofFile: row.file), expansion.gaps.indices.contains(gap),
               let contents = expansion.contents {
                let line = contents.line(in: expansion.gaps[gap], offset: offset)
                var spoken = spokenLine(line, inFile: row.file,
                                        bytes: contents.bytes(in: expansion.gaps[gap], offset: offset),
                                        pickedRange: picksLines ? pickedRange : nil)
                let marks = marks(on: [line], in: file.id)
                if !marks.isEmpty {
                    spoken += ". Marks: " + marks.map(\.accessibilityLabel).joined(separator: ", ")
                }
                return spoken
            }
            return "Unchanged line"
        case let .lines(hunk, old, new):
            let lines = file.hunks[hunk].lines
            // A context row is one line, even where two columns show it; a
            // side-by-side change may hold two.
            let indices = old == new ? [old] : [old, new]
            var spoken = indices.compactMap { $0 }
                .map { spokenLine(lines[$0], inFile: row.file, pickedRange: picksLines ? pickedRange : nil) }
                .joined(separator: "; ")
            let marks = marks(in: row, file: file, hunk: hunk, indices: indices)
            if !marks.isEmpty {
                spoken += ". Marks: " + marks.map(\.accessibilityLabel).joined(separator: ", ")
            }
            return spoken
        case .inlineContent:
            return "Inline content"
        }
    }

    package func marks(in row: DiffRowPosition, file: DiffFile, hunk: Int,
                       indices: [Int?]) -> [DiffLineMark] {
        let lines = file.hunks[hunk].lines
        return marks(on: indices.compactMap { $0 }.map { lines[$0] }, in: file.id)
    }

    func marks(on lines: [DiffLine], in fileID: DiffFileID) -> [DiffLineMark] {
        var seen: Set<String> = []
        var result: [DiffLineMark] = []
        for line in lines {
            for side in [DiffSide.old, .new] {
                guard let address = line.address(in: fileID, side: side) else { continue }
                for mark in marks(at: address) where seen.insert(mark.id).inserted {
                    result.append(mark)
                }
            }
        }
        return result
    }

    private func spokenGap(_ gap: Int, inFile file: Int) -> String {
        guard let expansion = expansion(ofFile: file), expansion.gaps.indices.contains(gap) else {
            return "Hidden unchanged lines"
        }
        let remaining = expansion.revealed[gap].remaining(in: expansion.gaps[gap])
        if expansion.loading || expansion.contents == nil {
            return remaining > 0
                ? "\(remaining) unchanged \(remaining == 1 ? "line" : "lines") hidden, loading file"
                : "Loading file contents"
        }
        var parts = [remaining == 1 ? "1 unchanged line hidden" : "\(remaining) unchanged lines hidden"]
        parts.append(contentsOf: contextGapActions(file: file, gap: gap).map(\.name))
        return parts.joined(separator: ", ")
    }

    private func spokenLine(_ line: DiffLine, inFile file: Int, bytes: ArraySlice<UInt8>? = nil,
                            pickedRange: DiffLineRange? = nil) -> String {
        let fileID = diffFile(at: file).id
        let side: DiffSide = line.kind == .deletion ? .old : .new
        let address = line.address(in: fileID, side: side)
        let partner = address.flatMap { moves.partner(of: $0) }
        let kind: String
        var destination = ""
        if let partner {
            kind = "moved"
            let direction = partner.side == .new ? "to" : "from"
            destination = " \(direction) \(partner.file.displayName(on: partner.side)):\(partner.lineNumber)"
        } else {
            kind = switch line.kind {
            case .addition: "added"
            case .deletion: "removed"
            case .context: "unchanged"
            }
        }
        let isPicked = pickedRange.map { range in
            if let address, range.contains(address) { return true }
            if line.kind == .context, let oldAddress = line.address(in: fileID, side: .old),
               range.contains(oldAddress) { return true }
            return false
        } ?? false
        let pickedSuffix = isPicked ? ", picked" : ""
        let number = (line.kind == .deletion ? line.oldLineNumber : line.newLineNumber) ?? 0
        let shown = LineText(bytes ?? self.bytes(of: line, inFile: file))
        var text = shown.string.allSatisfy(\.isWhitespace) ? "blank" : shown.string
        if shown.isTruncated { text += ", line truncated" }
        if line.hasNoFinalNewline { text += ", no newline at end of file" }
        return "Line \(number), \(kind)\(pickedSuffix)\(destination): \(text)"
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
            var change = "\(counts[index].additions) added, \(counts[index].deletions) removed"
            if counts[index].moved > 0 { change += ", \(counts[index].moved) moved" }
            parts.append(change)
        }
        if let label = mostlyMoved(ofFile: index)?.label { parts.append(label) }
        if let note = headerNote(ofFile: index) { parts.append(note.text) }
        if hasInlineContent(file: index) { parts.append("has inline content") }
        parts.append(collapsed.contains(index) ? "collapsed" : "expanded")
        return parts.joined(separator: ", ")
    }
}

extension DiffCanvasView {
    package override func accessibilityCustomActions() -> [NSAccessibilityCustomAction]? {
        guard layoutModel?.marks.isEmpty == false else { return nil }
        return markNavigationActions
    }

    private var markNavigationActions: [NSAccessibilityCustomAction] {
        [
            NSAccessibilityCustomAction(name: "Next Mark") { [weak self] in
                MainActor.assumeIsolated { self?.onMarkNavigate?(true) }
                return true
            },
            NSAccessibilityCustomAction(name: "Previous Mark") { [weak self] in
                MainActor.assumeIsolated { self?.onMarkNavigate?(false) }
                return true
            },
        ]
    }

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

        var elements: [Any] = []
        var kept: [DiffRowPosition: NSAccessibilityElement] = [:]
        var next = layoutModel.position(atOffset: max(0, visible.minY))
        while let row = next, layoutModel.offset(of: row) < visible.maxY {
            if case .inlineContent = layoutModel[row] {
                // The hosted views are real accessibility subtrees. Putting
                // them here keeps them immediately after their line's element.
                for placement in layoutModel.inlinePlacements(at: row, visible: visible) {
                    guard let host = inlineViews[placement.id], !host.isHidden else { continue }
                    host.setAccessibilityParent(self)
                    elements.append(host)
                }
                next = layoutModel.position(after: row)
                continue
            }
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
        let description = layout.spokenDescription(of: row, pickedRange: pickedRange)
        let element: NSAccessibilityElement
        if row.row == 0 {
            let header = DiffHeaderElement()
            header.press = { [weak self] in self?.onClickHeader?(row.file) }
            header.setAccessibilityRole(.button)
            header.setAccessibilityLabel(description)
            if let note = layout.headerNote(ofFile: row.file), note.isContextToggle {
                let file = row.file
                header.actions = [
                    NSAccessibilityCustomAction(name: note.text) { [weak self] in
                        MainActor.assumeIsolated { self?.onToggleContext?(file) }
                        return true
                    },
                ]
            }
            element = header
        } else if case let .contextGap(gap) = layout[row] {
            let button = DiffHeaderElement()
            button.press = { [weak self] in
                self?.onClickContext?(DiffContextHit(frame: .zero, file: row.file, gap: gap, amount: .all))
            }
            button.setAccessibilityRole(.button)
            button.setAccessibilityLabel(description)
            let file = row.file
            button.actions = layout.contextGapActions(file: file, gap: gap).map { action in
                NSAccessibilityCustomAction(name: action.name) { [weak self] in
                    MainActor.assumeIsolated {
                        self?.onClickContext?(DiffContextHit(frame: .zero, file: file, gap: gap, amount: action.amount))
                    }
                    return true
                }
            }
            element = button
        } else if let destination = moveDestination(for: row, in: layout) {
            let button = DiffHeaderElement()
            button.press = { [weak self] in self?.onClickMoveLabel?(destination) }
            button.setAccessibilityRole(.button)
            button.setAccessibilityLabel(description)
            element = button
        } else {
            element = NSAccessibilityElement()
            element.setAccessibilityRole(.staticText)
            element.setAccessibilityValue(description)
        }
        let actions = customActions(for: row, in: layout) + annotationActions(for: row)
        if let header = element as? DiffHeaderElement {
            header.actions += actions
        } else {
            element.setAccessibilityCustomActions(actions)
        }
        element.setAccessibilityParent(self)
        return element
    }

    private func customActions(for row: DiffRowPosition,
                               in layout: DiffLayout) -> [NSAccessibilityCustomAction] {
        let file = layout.diffFile(at: row.file)
        var actions: [NSAccessibilityCustomAction] = []
        let rowMarks: [DiffLineMark]
        switch layout[row] {
        case let .lines(hunk, old, new):
            let lines = file.hunks[hunk].lines
            if layout.picksLines {
                var picks: [(side: String, address: DiffLineAddress)] = []
                if layout.mode == .sideBySide {
                    if let old, let address = lines[old].address(in: file.id, side: .old) {
                        picks.append(("Old", address))
                    }
                    if let new, let address = lines[new].address(in: file.id, side: .new) {
                        picks.append(("New", address))
                    }
                } else {
                    if let index = old ?? new {
                        let side: DiffSide = lines[index].kind == .deletion ? .old : .new
                        if let address = lines[index].address(in: file.id, side: side) {
                            picks.append(("", address))
                        }
                    }
                }
                actions.append(contentsOf: pickActions(for: picks))
            }
            let indices = old == new ? [old] : [old, new]
            rowMarks = layout.marks(in: row, file: file, hunk: hunk, indices: indices)
        case let .expandedContext(gap, offset):
            guard let expansion = layout.expansion(ofFile: row.file),
                  expansion.gaps.indices.contains(gap),
                  let contents = expansion.contents else { return [] }
            let line = contents.line(in: expansion.gaps[gap], offset: offset)
            if layout.picksLines {
                var picks: [(side: String, address: DiffLineAddress)] = []
                if layout.mode == .sideBySide {
                    if let address = line.address(in: file.id, side: .old) {
                        picks.append(("Old", address))
                    }
                    if let address = line.address(in: file.id, side: .new) {
                        picks.append(("New", address))
                    }
                } else if let address = line.address(in: file.id, side: .new) {
                    picks.append(("", address))
                }
                actions.append(contentsOf: pickActions(for: picks))
            }
            rowMarks = layout.marks(on: [line], in: file.id)
        case .inlineContent:
            return []
        default:
            return []
        }
        for mark in rowMarks {
            actions.append(NSAccessibilityCustomAction(name: mark.accessibilityLabel) { [weak self] in
                MainActor.assumeIsolated { self?.onMarkClick?(mark) }
                return true
            })
        }
        return actions
    }

    private func pickActions(for picks: [(side: String, address: DiffLineAddress)]) -> [NSAccessibilityCustomAction] {
        var actions: [NSAccessibilityCustomAction] = []
        for pick in picks {
            let prefix = pick.side.isEmpty ? "" : "\(pick.side) "
            let pickName = "Pick \(prefix)Line"
            actions.append(NSAccessibilityCustomAction(name: pickName) { [weak self] in
                MainActor.assumeIsolated { self?.pick(pick.address, extending: false) }
                return true
            })
            let extendName = "Extend Picked Range to \(prefix)Line"
            actions.append(NSAccessibilityCustomAction(name: extendName) { [weak self] in
                MainActor.assumeIsolated { self?.pick(pick.address, extending: true) }
                return true
            })
        }
        return actions
    }

    /// The partner of a row that starts a move block, so VoiceOver can jump.
    private func moveDestination(for row: DiffRowPosition, in layout: DiffLayout) -> DiffLineAddress? {
        guard case let .lines(hunk, old, new) = layout[row] else { return nil }
        let lines = layout.diffFile(at: row.file).hunks[hunk].lines
        let file = layout.diffFile(at: row.file).id
        for (index, side) in [(old, DiffSide.old), (new, .new)] {
            guard let index, let address = lines[index].address(in: file, side: side),
                  layout.moves.blockStarting(at: address) != nil else { continue }
            return layout.moves.partner(of: address)
        }
        return nil
    }

    package override func accessibilityHitTest(_ point: NSPoint) -> Any? {
        // AppKit asks on the main thread; `Any` cannot be returned across the check.
        nonisolated(unsafe) var found: Any = self
        MainActor.assumeIsolated {
            let children = accessibilityChildren() ?? []
            for child in children {
                if let element = child as? NSAccessibilityElement,
                   element.accessibilityFrame().contains(point) {
                    found = element
                    break
                }
                if let view = child as? NSView, view.accessibilityFrame().contains(point) {
                    found = view
                    break
                }
            }
        }
        return found
    }

    func refreshPickedAccessibility() {
        guard let layoutModel else { return }
        for (row, element) in accessibilityElements where row.row != 0 {
            if layoutModel.isCodeRow(row) {
                let description = layoutModel.spokenDescription(of: row, pickedRange: pickedRange)
                if element.accessibilityRole() == .button {
                    element.setAccessibilityLabel(description)
                } else {
                    element.setAccessibilityValue(description)
                }
            }
        }
        NSAccessibility.post(element: self, notification: .layoutChanged)
    }

    /// Drops the elements of a layout that has been replaced.
    func resetAccessibility() {
        accessibilityElements = [:]
        NSAccessibility.post(element: self, notification: .layoutChanged)
    }

    /// Drops cached elements for one file without disturbing unaffected files.
    func resetAccessibility(inFile file: Int, notify: Bool) {
        accessibilityElements = accessibilityElements.filter { $0.key.file != file }
        if notify {
            NSAccessibility.post(element: self, notification: .layoutChanged)
        }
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

    package override func accessibilityCustomActions() -> [NSAccessibilityCustomAction]? {
        guard let layoutModel, let file, file < layoutModel.fileCount,
              let note = layoutModel.headerNote(ofFile: file), note.isContextToggle else { return nil }
        let target = file
        return [
            NSAccessibilityCustomAction(name: note.text) { [weak self] in
                MainActor.assumeIsolated { self?.onToggleContext?(target) }
                return true
            },
        ]
    }
}
