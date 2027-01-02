import AppKit
import DiffCommenting
import DiffModel

/// What commenting adds to the view, and what it reads from the layout. With
/// no backend every property here returns the host's own value unchanged.
extension DiffNSView {
    /// The host's marks and the ones commenting adds.
    var allMarks: [DiffLineMark] {
        guard let commentController, !commentController.marks.isEmpty else { return marks }
        return marks + commentController.marks
    }

    /// The host's inline content and what commenting shows between lines.
    var allInlineContent: [DiffInlineContent] {
        guard let commentController, !commentController.inlineContent.isEmpty else { return inlineContent }
        return inlineContent + commentController.inlineContent
    }

    /// Commenting picks lines even when the host did not ask for picking.
    var picksLines: Bool { linePickingEnabled || commentController != nil }

    func commentingBackendChanged() {
        commentController?.stop()
        commentController = nil
        commentDocumentChanged = false
        if let commenting {
            let controller = DiffCommentController(view: self, backend: commenting, drafts: commentDrafts)
            controller.style.theme = theme
            controller.style.messageContent = commentMessageContent
            commentController = controller
            controller.start()
        }
        commentingChanged(marks: true, content: true)
    }

    /// The controller has different marks or different content to show.
    func commentingChanged(marks: Bool, content: Bool) {
        if content { updateInlineContent() }
        if marks { rebuildDecorations() }
    }

    // MARK: Reading lines

    func hasCommentFile(_ file: DiffFileID) -> Bool {
        model?.document.files.contains { $0.id == file } ?? false
    }

    /// The text of one line, from the patch or from the file contents when
    /// they are loaded. A line outside the patch is `unknown` only while the
    /// file's contents can still arrive; when they cannot, the line is not in
    /// the diff.
    func commentLine(at address: DiffLineAddress) -> DiffCommentLine {
        guard let model, address.lineNumber > 0,
              let index = model.document.files.firstIndex(where: { $0.id == address.file })
        else { return .absent }
        let file = model.diffFile(at: index)
        let bytes = model.source(ofFile: index).document.bytes
        for hunk in file.hunks {
            for line in hunk.lines {
                let number = address.side == .old ? line.oldLineNumber : line.newLineNumber
                if number == address.lineNumber {
                    return .text(String(decoding: bytes[line.byteRange], as: UTF8.self))
                }
            }
        }
        guard let expansion = model.expansion(ofFile: index), let contents = expansion.contents else {
            return commentContentsCanArrive(for: file, at: index) ? .unknown : .absent
        }
        let count = address.side == .old ? contents.oldLineCount : contents.newLineCount
        guard address.lineNumber <= count else { return .absent }
        for gap in expansion.gaps {
            let start = address.side == .old ? gap.oldStart : gap.newStart
            if address.lineNumber >= start, address.lineNumber < start + gap.count {
                let text = contents.bytes(in: gap, offset: address.lineNumber - start)
                return .text(String(decoding: text, as: UTF8.self))
            }
        }
        return .unknown
    }

    /// True while the lines outside a file's patch may still become readable:
    /// there is somewhere to get its contents from and that has not failed.
    private func commentContentsCanArrive(for file: DiffFile, at index: Int) -> Bool {
        guard let store = canvas.syntax, !contextGaveUp.contains(index) else { return false }
        if file.unavailable?.canCompute == true { return store.fetchesContents }
        return file.canRevealHiddenContext && (store.fetchesContents || file.hasCompleteContents)
    }

    /// The place a new comment on `range` is written against. Nil when the
    /// text of a picked line cannot be read.
    func commentPlace(for range: DiffLineRange) -> DiffCommentPlace? {
        var lines: [String] = []
        for number in range.firstLine...range.lastLine {
            let address = DiffLineAddress(file: range.file, side: range.side, lineNumber: number)
            guard case let .text(text) = commentLine(at: address) else { return nil }
            lines.append(text)
        }
        return DiffCommentPlace(range: range, text: lines.joined(separator: "\n"))
    }

    /// The document offset of a row of `file`, or of the file's header when
    /// the row is not shown, as in a collapsed file.
    func commentOffset(inFile file: DiffFileID, row: (DiffLayout) -> DiffRowPosition?) -> CGFloat? {
        guard let model, let index = model.document.files.firstIndex(where: { $0.id == file }) else { return nil }
        return model.offset(of: row(model) ?? DiffRowPosition(file: index, row: 0))
    }

    /// Scrolls to hosted commenting content, expanding its file if needed.
    func showCommentContent(_ id: String) {
        guard let current = model else { return }
        if let index = current.document.files.firstIndex(where: { DiffCommentID.missing($0.id) == id }),
           current.collapsed.contains(index) {
            setCollapsed(false, file: current.document.files[index].id)
        }
        guard let model, let position = model.inlinePosition(of: id) else { return }
        scrollClip(toY: clamped(model.offset(of: position) - model.metrics.fileHeaderHeight))
    }

    /// The first of `marks` whose line is on screen.
    func firstVisibleMark(among marks: [DiffLineMark]) -> DiffLineMark? {
        guard let model else { return nil }
        let clip = scrollView.contentView.bounds
        return orderedMarks(marks).first { mark in
            guard let position = model.position(of: mark.address) else { return false }
            let top = model.offset(of: position)
            return top >= clip.minY && top < clip.maxY
        }
    }

    // MARK: Keys

    /// `c` writes on the picked lines, or on the current line when none are
    /// picked. `t` and `T` go to the next and previous conversation, `o`
    /// collapses or reopens the current one and `r` replies to it.
    func handleCommentKey(_ characters: String) -> Bool {
        guard let commentController else { return false }
        switch characters {
        case "c":
            if pickedRange == nil { pickCurrentLine() }
            commentController.focusComposer()
        case "t":
            commentController.showConversation(forward: true)
        case "T":
            commentController.showConversation(forward: false)
        case "o":
            guard let id = commentController.conversationForKeyboard() else { return false }
            commentController.toggleCollapsed(id)
        case "r":
            guard let id = commentController.conversationForKeyboard() else { return false }
            commentController.startReply(to: id, focus: true)
        default:
            return false
        }
        return true
    }
}
