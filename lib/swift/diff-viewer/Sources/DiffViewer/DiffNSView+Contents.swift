import AppKit
import DiffModel

extension DiffNSView {
    package var syntaxSpanBytes: Int { canvas.syntax?.spanBytes ?? 0 }

    /// A store for a new snapshot, when there is anything it could get.
    func contentStore(for document: DiffDocument) -> SyntaxStore? {
        let hasLocalContext = document.files.contains {
            $0.canRevealHiddenContext && $0.hasCompleteContents
        }
        guard highlighter != nil || contents != nil || hasLocalContext else { return nil }
        let store = SyntaxStore(document: document, highlighter: highlighter, contents: contents, contextPolicy: contextPolicy)
        store.onUpdate = { [weak self] in self?.apply($0) }
        return store
    }

    /// Asks for what the files within a viewport of the visible one still need,
    /// those in view first.
    func requestContents() {
        guard !isRepositioning, let model, let store = canvas.syntax, model.fileCount > 0 else { return }
        let clip = scrollView.contentView.bounds
        guard clip.height > 0 else { return }
        var files: [Int] = []
        var listed: Set<Int> = []
        for (top, bottom) in [(clip.minY, clip.maxY), (clip.maxY, clip.maxY + clip.height),
                              (clip.minY - clip.height, clip.minY)] {
            guard let first = model.file(atOffset: top), let last = model.file(atOffset: bottom - 1) else { continue }
            for file in first...max(first, last) where !model.collapsed.contains(file) {
                if listed.insert(file).inserted { files.append(file) }
            }
        }
        store.need(files)
        contents?.prefer(files.map { model.document.files[$0].id })
        awaitFirstContext(from: store, in: model, clip: clip)
    }

    /// Holds the first draw of the files about to appear, for at most
    /// `contextWait`, so that context which needs no fetch is part of it.
    private func awaitFirstContext(from store: SyntaxStore, in model: DiffLayout, clip: CGRect) {
        guard !isAwaitingContext, contextPolicy != .patch,
              let first = model.file(atOffset: clip.minY),
              let last = model.file(atOffset: clip.maxY - 1) else { return }
        let unseen = (first...max(first, last)).filter {
            !model.collapsed.contains($0) && !canvas.displayedFiles.contains($0)
        }
        guard !unseen.isEmpty else { return }
        isAwaitingContext = true
        defer { isAwaitingContext = false }
        store.waitForContext(unseen, atMost: contextWait)
    }

    private func apply(_ update: SyntaxStore.Update) {
        switch update {
        case let .colored(file):
            let highlights = canvas.syntax?.fileHighlights(of: file)
            let nextWrap: DiffLayout.FileWrapInfo? = if let highlights,
                highlights.old != nil || highlights.new != nil {
                DiffLayout.FileWrapInfo(old: highlights.old?.wrapOffsets ?? [],
                                        new: highlights.new?.wrapOffsets ?? [])
            } else {
                nil
            }
            let normalized = nextWrap?.hasWrappableLine == true ? nextWrap : nil
            if let model, highlights?.old != nil || highlights?.new != nil,
               model.wrapInfo(ofFile: file) != normalized {
                applyWrapInfo(normalized, forFile: file)
            } else {
                repaint(file: file)
            }
        case let .computed(file, document, columns):
            show(computed: document, inFile: file, columns: columns)
        case let .rejected(file):
            contextGaveUp.insert(file)
            mutateLayoutKeepingPlace(file: file, isBackgroundContextUpdate: true) { $0.rejectContents(ofFile: file) }
            stickyHeader.needsDisplay = true
        case let .contextLoading(file):
            mutateLayoutKeepingPlace(file: file, isBackgroundContextUpdate: true) { $0.setContextLoading(file: file) }
        case let .context(file, contents, windows):
            let opening = !canvas.displayedFiles.contains(file)
            contextGaveUp.remove(file)
            mutateLayoutKeepingPlace(file: file, isBackgroundContextUpdate: true) {
                $0.setContextContents(contents, ofFile: file, windows: windows, opening: opening)
            }
            stickyHeader.needsDisplay = true
        case let .contextUnavailable(file):
            contextGaveUp.insert(file)
            mutateLayoutKeepingPlace(file: file, isBackgroundContextUpdate: true) { $0.clearContext(ofFile: file) }
        }
    }

    /// Applies prose wrap offsets for `file` while keeping the line under the
    /// sticky header pinned in place (and leaves off-screen files wrapped
    /// before they are shown). Only arrivals for files below the viewport
    /// avoid dismissing annotations and resetting every accessibility element;
    /// files in or above the visible area still affect it. Wrapping-off
    /// storage also leaves annotations and accessibility elements untouched.
    private func applyWrapInfo(_ info: DiffLayout.FileWrapInfo?, forFile file: Int) {
        guard let model else { return }
        if !model.wrapsLines {
            storeWrapInfoWithoutLayoutChange(info, ofFile: file)
            repaint(file: file)
            return
        }
        var changed = false
        mutateLayoutKeepingPlace(file: file, isBackgroundContextUpdate: true) {
            changed = $0.setWrapInfo(info, ofFile: file)
        }
        if changed, let current = self.model {
            measure(current, shrink: true)
        } else {
            repaint(file: file)
        }
    }

    /// Redraws one file's rows where they are: colour changes no height.
    private func repaint(file: Int) {
        guard let model else { return }
        canvas.cache.removeLines(inFile: file)
        let top = model.fileTop(file)
        let bottom = file + 1 < model.fileCount ? model.fileTop(file + 1) : model.totalHeight
        canvas.contentArrived(in: NSRect(x: 0, y: top, width: canvas.bounds.width, height: bottom - top))
    }

    /// Replaces a file's message with its diff, keeping the top line in place.
    private func show(computed: DiffDocument, inFile file: Int, columns: Int) {
        guard var model else { return }
        let clip = scrollView.contentView.bounds
        let top = model.position(atOffset: clip.minY + canvas.coveredHeight)
        let inset = top.map { model.offset(of: $0) - clip.minY }
        let covered = canvas.coveredHeight
        model.replaceFile(at: file, with: computed)
        canvas.cache.removeAll()
        self.model = model
        canvas.resetAccessibility()
        reposition {
            updateGeometry()
            guard let top, let inset else { return }
            scrollClip(toY: clamped(model.offset(of: top, keepingInset: inset, coveredHeight: covered)))
            // What was asked for has moved with the rows.
            let delta = scrollView.contentView.bounds.minY - clip.minY
            request?.offset += delta
            hunkCursor?.offset += delta
            modeAnchor?.offset += delta
        }
        if !model.wraps(file) {
            widen(to: CGFloat(columns) * model.metrics.advance)
        }
        startMoveDetection()
        scheduleInlineMissingReport()
    }
}
