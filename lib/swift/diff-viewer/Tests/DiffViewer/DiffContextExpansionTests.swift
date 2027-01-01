import AppKit
import DiffModel
import DiffViewer
import XCTest

@MainActor
final class DiffContextExpansionViewTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)
    private let frame = NSRect(x: 0, y: 0, width: 700, height: 360)
    private var windows: [NSWindow] = []

    /// 60 old lines, one line inserted after line 12, old line 50 deleted.
    private func sample() -> (document: DiffDocument, old: Data, new: Data) {
        let oldLines = (1...60).map { "line \($0)" }
        var newLines = oldLines
        newLines.insert("added after 12", at: 12)
        newLines.remove(at: 50)
        let old = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let new = Data((newLines.joined(separator: "\n") + "\n").utf8)
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .contents(old: old, new: new)),
        ])
        return (document, old, new)
    }

    private func makeView(_ document: DiffDocument, highlighter: (any SyntaxHighlighting)? = nil,
                          contents: (any DiffContentProvider)? = nil,
                          mode: DiffMode = .unified,
                          frame: NSRect? = nil,
                          waitForSettled: Bool = true) async throws -> DiffNSView {
        let frame = frame ?? self.frame
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        windows.append(window)
        let view = DiffNSView(frame: frame, theme: .light, mode: mode, highlighter: highlighter, contents: contents)
        view.scrollView.scrollerStyle = .overlay
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        if waitForSettled {
            repeat { try await Task.sleep(for: .milliseconds(5)) } while !view.isSettled
        }
        return view
    }

    private func waitForExpansion(_ view: DiffNSView, file: Int = 0) async throws {
        let deadline = ContinuousClock.now + .seconds(2)
        while ContinuousClock.now < deadline {
            if view.model?.expansion(ofFile: file) != nil { return }
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTFail("hidden-context expansion never arrived for file \(file)")
    }

    private func top(_ view: DiffNSView) -> CGFloat { view.scrollView.contentView.bounds.minY }

    private func assertCounts(_ layout: DiffLayout, additions: Int, deletions: Int, file: StaticString = #filePath,
                              line: UInt = #line) {
        XCTAssertEqual(layout.counts[0].additions, additions, file: file, line: line)
        XCTAssertEqual(layout.counts[0].deletions, deletions, file: file, line: line)
    }

    private func layoutWithContext(_ document: DiffDocument, mode: DiffMode = .unified) -> DiffLayout {
        var layout = DiffLayout(document: document, metrics: metrics, mode: mode)
        for (index, file) in document.files.enumerated() {
            guard let old = document.fullContent(for: file, side: .old),
                  let contents = DiffContextContents.make(
                    old: old, new: document.fullContent(for: file, side: .new) ?? Data(), file: file) else { continue }
            layout.setContextContents(contents, ofFile: index)
        }
        return layout
    }

    func testLayoutShowsFirstLastAndBetweenGapsAndKeepsCounts() {
        let sample = sample()
        let layout = layoutWithContext(sample.document)
        XCTAssertNotNil(layout.expansion(ofFile: 0))
        let rows = (0..<layout.rowCount(inFile: 0)).map { layout[DiffRowPosition(file: 0, row: $0)] }
        XCTAssertTrue(rows.contains { if case .contextGap(0) = $0 { return true }; return false })
        XCTAssertTrue(rows.contains { if case .contextGap(1) = $0 { return true }; return false })
        let lastGap = (layout.expansion(ofFile: 0)?.gaps.count ?? 0) - 1
        XCTAssertTrue(rows.contains { if case .contextGap(lastGap) = $0 { return true }; return false })
        assertCounts(layout, additions: 1, deletions: 1)
    }

    func testPartialAndFullExpansionKeepLineNumbersAndJoinHunks() throws {
        let sample = sample()
        var layout = layoutWithContext(sample.document)
        XCTAssertTrue(layout.expandContext(.fromAbove, file: 0, gap: 1))
        let mid = try XCTUnwrap(layout.expansion(ofFile: 0)?.gaps[1])
        XCTAssertNotNil(layout.row(side: .old, lineNumber: mid.oldStart, inFile: 0))
        XCTAssertEqual(layout.row(side: .old, lineNumber: mid.oldStart, inFile: 0),
                       layout.row(side: .new, lineNumber: mid.newStart, inFile: 0))
        XCTAssertNil(layout.row(side: .old, lineNumber: mid.oldStart + diffContextExpandStep, inFile: 0))

        XCTAssertTrue(layout.expandContext(.all, file: 0, gap: 1))
        XCTAssertFalse((0..<layout.rowCount(inFile: 0)).contains {
            layout[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 1)
        })
        for offset in 0..<mid.count {
            XCTAssertNotNil(layout.row(side: .old, lineNumber: mid.oldStart + offset, inFile: 0))
        }
        assertCounts(layout, additions: 1, deletions: 1)
        XCTAssertTrue(layout.resetContext(file: 0))
        XCTAssertTrue((0..<layout.rowCount(inFile: 0)).contains {
            layout[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 1)
        })
        assertCounts(layout, additions: 1, deletions: 1)
    }

    func testAddedAndDeletedFilesHaveNoExpandControl() {
        let added = DiffDocument(files: [
            DiffFileInput(oldPath: nil, newPath: "new.rs", status: .added,
                          source: .contents(old: nil, new: Data("a\nb\nc\n".utf8))),
        ])
        XCTAssertNil(DiffLayout(document: added, metrics: metrics).expansion(ofFile: 0))
        let deleted = DiffDocument(files: [
            DiffFileInput(oldPath: "old.rs", newPath: nil, status: .deleted,
                          source: .contents(old: Data("a\nb\n".utf8), new: nil)),
        ])
        XCTAssertNil(DiffLayout(document: deleted, metrics: metrics).expansion(ofFile: 0))
    }

    func testMismatchedContentsYieldNoExpandControl() {
        let sample = sample()
        var layout = layoutWithContext(sample.document)
        layout.rejectContents(ofFile: 0)
        XCTAssertNil(layout.expansion(ofFile: 0))
        XCTAssertFalse((0..<layout.rowCount(inFile: 0)).contains {
            if case .contextGap = layout[DiffRowPosition(file: 0, row: $0)] { return true }
            return false
        })
    }

    func testExpandingKeepsTheLineUnderTheHeaderAndTheSelection() async throws {
        let sample = sample()
        // Shorter than the closed file so the added line can sit under the header.
        let view = try await makeView(sample.document, frame: NSRect(x: 0, y: 0, width: 700, height: 180))
        let layout = try XCTUnwrap(view.model)
        let number = try XCTUnwrap(sample.document.files[0].hunks[0].lines.first { $0.kind == .addition }?.newLineNumber)
        let address = DiffLineAddress(file: sample.document.files[0].id, side: .new, lineNumber: number)
        view.scroll(to: address)
        view.layoutSubtreeIfNeeded()
        let row = try XCTUnwrap(layout.row(side: .new, lineNumber: number, inFile: 0))
        let position = DiffRowPosition(file: 0, row: row)
        view.canvas.selection = DiffSelection(
            caret: DiffTextPosition(row: position, offset: 0), side: nil)
        let kept = layout.offset(of: position) - top(view)
        XCTAssertTrue(view.expandContext(.all, file: 0, gap: 0))
        let after = try XCTUnwrap(view.model)
        let newRow = try XCTUnwrap(after.row(side: .new, lineNumber: number, inFile: 0))
        XCTAssertEqual(view.canvas.selection?.anchor.row, DiffRowPosition(file: 0, row: newRow))
        XCTAssertEqual(after.offset(of: DiffRowPosition(file: 0, row: newRow)) - top(view), kept, accuracy: 1)
    }

    func testKeysExpandTheNearestGapAndResetTheFile() async throws {
        let view = try await makeView(threeHunkDocument())
        try await waitForExpansion(view)

        func rowBelowStickyHeader() -> DiffRowPosition? {
            guard let model = view.model else { return nil }
            let topY = top(view)
            let covered = view.stickyHeader.isHidden ? 0 : model.metrics.fileHeaderHeight
            var next = model.position(atOffset: topY)
            while let row = next {
                if model.offset(of: row) >= topY + covered { return row }
                next = model.position(after: row)
            }
            return nil
        }
        func isRowVisible(_ position: DiffRowPosition) -> Bool {
            guard let model = view.model else { return false }
            let clip = view.scrollView.contentView.bounds
            let covered = view.stickyHeader.isHidden ? 0 : model.metrics.fileHeaderHeight
            let rowTop = model.offset(of: position)
            let rowBottom = rowTop + model.height(of: position)
            return rowBottom > clip.minY + covered && rowTop < clip.maxY
        }
        func hasVisibleRevealedRow(inGap gap: Int) -> Bool {
            guard let model = view.model else { return false }
            return (0..<model.rowCount(inFile: 0)).contains { index in
                let position = DiffRowPosition(file: 0, row: index)
                guard case let .expandedContext(rowGap, _) = model[position], rowGap == gap else { return false }
                return isRowVisible(position)
            }
        }

        // Start at the second hunk so `=` and `*` open lines above the anchored hunk.
        view.showNextHunk(nil)
        view.showNextHunk(nil)
        view.layoutSubtreeIfNeeded()
        let beforeEquals = try XCTUnwrap(rowBelowStickyHeader())
        XCTAssertEqual(view.model?[beforeEquals], .hunkHeader(hunk: 1))

        try press(view, "=")
        let afterEquals = try XCTUnwrap(view.model)
        XCTAssertEqual(afterEquals.expansion(ofFile: 0)?.isExpanded, true)
        XCTAssertTrue(hasVisibleRevealedRow(inGap: 1),
                      "expected a revealed row from gap 1 below the sticky header after '='")
        let hunk1AfterEquals = try XCTUnwrap((0..<afterEquals.rowCount(inFile: 0)).first {
            afterEquals[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 1)
        })
        XCTAssertTrue(isRowVisible(DiffRowPosition(file: 0, row: hunk1AfterEquals)),
                      "expected hunk 1 header to remain visible after '='")

        try press(view, "-")
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.isExpanded, false)

        view.scroll(by: CGPoint(x: 0, y: -top(view)))
        view.layoutSubtreeIfNeeded()
        try goToHunk(view, hunk: 1)
        let beforeStar = try XCTUnwrap(rowBelowStickyHeader())
        XCTAssertEqual(view.model?[beforeStar], .hunkHeader(hunk: 1))

        try press(view, "*")
        let afterStar = try XCTUnwrap(view.model)
        XCTAssertEqual(afterStar.expansion(ofFile: 0)?.isExpanded, true)
        XCTAssertTrue(hasVisibleRevealedRow(inGap: 1),
                      "expected a revealed row from gap 1 below the sticky header after '*'")
        let hunk1FirstLine = try XCTUnwrap(afterStar.diffFile(at: 0).hunks[1].id.oldStart as Int?)
        let hunk1LineRow = try XCTUnwrap(afterStar.row(side: .old, lineNumber: hunk1FirstLine, inFile: 0))
        XCTAssertTrue(isRowVisible(DiffRowPosition(file: 0, row: hunk1LineRow)),
                      "expected hunk 1 to remain visible after '*'")
    }

    func testGapControlFromAboveUnderStickyHeaderRevealsNewLines() async throws {
        let view = try await makeView(threeHunkDocument())
        try await waitForExpansion(view)
        let layout = try XCTUnwrap(view.model)
        let gapRowIndex = try XCTUnwrap((0..<layout.rowCount(inFile: 0)).first {
            layout[DiffRowPosition(file: 0, row: $0)] == .contextGap(gap: 1)
        })
        let target = layout.offset(of: DiffRowPosition(file: 0, row: gapRowIndex)) - layout.metrics.fileHeaderHeight
        view.scroll(by: CGPoint(x: 0, y: target - top(view)))
        view.layoutSubtreeIfNeeded()

        let children = view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []
        let gapElement = try XCTUnwrap(children.first {
            $0.accessibilityCustomActions()?.contains { $0.name == "20 more below" } == true
        })
        let moreBelow = try XCTUnwrap(gapElement.accessibilityCustomActions()?.first { $0.name == "20 more below" })
        XCTAssertEqual(moreBelow.handler?(), true)

        let after = try XCTUnwrap(view.model)
        let clip = view.scrollView.contentView.bounds
        let covered = view.stickyHeader.isHidden ? 0 : after.metrics.fileHeaderHeight
        let visibleTop = clip.minY + covered
        let hasVisible = (0..<after.rowCount(inFile: 0)).contains { index in
            let position = DiffRowPosition(file: 0, row: index)
            guard case .expandedContext(gap: 1, _) = after[position] else { return false }
            let rowTop = after.offset(of: position)
            return rowTop + after.height(of: position) > visibleTop && rowTop < clip.maxY
        }
        XCTAssertTrue(hasVisible, "expected newly revealed lines below the sticky header after '20 more below'")
    }

    func testKeysFromFullyOpenedGapActOnNearbyHiddenGap() async throws {
        for key in ["=", "*"] {
            let view = try await makeView(threeHunkDocument())
            try await waitForExpansion(view)
            XCTAssertTrue(view.expandContext(.all, file: 0, gap: 0))
            let layout = try XCTUnwrap(view.model)
            let revealedRow = try XCTUnwrap((0..<layout.rowCount(inFile: 0)).first {
                if case .expandedContext(gap: 0, _) = layout[DiffRowPosition(file: 0, row: $0)] { return true }
                return false
            })
            let target = layout.offset(of: DiffRowPosition(file: 0, row: revealedRow)) - layout.metrics.fileHeaderHeight
            view.scroll(by: CGPoint(x: 0, y: target - top(view)))
            view.layoutSubtreeIfNeeded()
            XCTAssertEqual(view.model?.expansion(ofFile: 0)?.revealed[0].remaining(
                in: try XCTUnwrap(view.model?.expansion(ofFile: 0)?.gaps[0])), 0)

            try press(view, key)
            let after = try XCTUnwrap(view.model)
            let gap1 = try XCTUnwrap(after.expansion(ofFile: 0)?.revealed[1])
            XCTAssertGreaterThan(gap1.fromAbove + gap1.fromBelow, 0,
                                 "expected '\(key)' on a fully opened gap to expand nearby gap 1")
        }
    }

    func testWrapCacheIsReusedAcrossExpandAndReset() {
        let oldLines = (1...60).map { "line \($0) café " + String(repeating: "wrapword ", count: 8) }
        var newLines = oldLines
        newLines[44] = "changed 45 café " + String(repeating: "wrapword ", count: 8)
        let old = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let new = Data((newLines.joined(separator: "\n") + "\n").utf8)
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "README.md", newPath: "README.md", status: .modified,
                          source: .contents(old: old, new: new)),
        ])
        var layout = DiffLayout(document: document, metrics: metrics, mode: .unified,
                                viewportWidth: 240)
        let contents = DiffContextContents.make(old: old, new: new, file: document.files[0])!
        layout.setContextContents(contents, ofFile: 0)
        let afterLoad = layout.wrapMeasurements

        XCTAssertTrue(layout.expandContext(.fromAbove, file: 0, gap: 0))
        let afterFirstExpand = layout.wrapMeasurements
        XCTAssertGreaterThan(afterFirstExpand, afterLoad,
                             "expected initial expansion to measure newly revealed wrapped lines")

        XCTAssertTrue(layout.resetContext(file: 0))
        XCTAssertEqual(layout.wrapMeasurements, afterFirstExpand,
                       "expected reset to reuse cached wrap counts")

        XCTAssertTrue(layout.expandContext(.fromAbove, file: 0, gap: 0))
        XCTAssertEqual(layout.wrapMeasurements, afterFirstExpand,
                       "expected second expansion to reuse cached wrap counts")
    }

    func testNextHunkAfterPartialExpandAdvancesToFollowingHunk() async throws {
        let view = try await makeView(threeHunkDocument())
        try await waitForExpansion(view)
        try goToHunk(view, hunk: 1)

        try press(view, "=")
        let expanded = try XCTUnwrap(view.model)
        let gap1 = try XCTUnwrap(expanded.expansion(ofFile: 0)?.gaps[1])
        let revealed1 = try XCTUnwrap(expanded.expansion(ofFile: 0)?.revealed[1])
        XCTAssertGreaterThan(revealed1.remaining(in: gap1), 0, "expected partial expansion")

        try press(view, "n")
        let after = try XCTUnwrap(view.model)
        XCTAssertEqual(view.hunkCursor.map { after[$0.row] }, .hunkHeader(hunk: 2))
    }

    func testBackgroundContextUpdateBelowViewportKeepsAnnotation() async throws {
        let patch = """
        @@ -9,7 +9,7 @@
         line 9
         line 10
         line 11
        -line 12
        +changed 12
         line 13
         line 14
         line 15

        """
        let old = Data(((1...40).map { "line \($0)" }.joined(separator: "\n") + "\n").utf8)
        let file0 = DiffFileInput(oldPath: "first.rs", newPath: "first.rs", status: .modified,
                                  source: .patch(patch))
        let file1 = DiffFileInput(oldPath: "second.rs", newPath: "second.rs", status: .modified,
                                  source: .patch(patch))
        let document = DiffDocument(files: [file0, file1])
        let gate = AsyncGate()
        let provider = GatedProvider(contents: DiffFileContents(old: old),
                                     gatedFile: document.files[1].id, gate: gate)
        let view = try await makeView(document, contents: provider,
                                      frame: NSRect(x: 0, y: 0, width: 700, height: 180),
                                      waitForSettled: false)
        var events: [DiffAnnotationEvent] = []
        view.onAnnotationEvent = { events.append($0) }
        let address = DiffLineAddress(file: document.files[0].id, side: .new, lineNumber: 9)
        view.annotations = [DiffAnnotation(id: "note", address: address, range: 0..<4)]
        view.layoutSubtreeIfNeeded()
        // Wait for file 0's context contents so only file 1 (below the viewport) arrives after activation.
        let file0Deadline = ContinuousClock.now + .seconds(2)
        while view.model?.expansion(ofFile: 0)?.contents == nil, ContinuousClock.now < file0Deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertNotNil(view.model?.expansion(ofFile: 0)?.contents)
        // Wait until file 1's request is suspended at the gate.
        let startedDeadline = ContinuousClock.now + .seconds(2)
        while !(await gate.hasWaiter), ContinuousClock.now < startedDeadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        let hasWaiter = await gate.hasWaiter
        XCTAssertTrue(hasWaiter)

        let layout = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(layout.row(side: .new, lineNumber: 9, inFile: 0))
        XCTAssertGreaterThanOrEqual(layout.fileTop(1), view.scrollView.contentView.bounds.maxY,
                                    "expected file 1 to be below the viewport")
        try click(view, at: point(view, row: row, column: 2))
        XCTAssertTrue(events.contains { if case .activated = $0 { return true }; return false })
        events.removeAll()

        await gate.open()
        let arrivedDeadline = ContinuousClock.now + .seconds(2)
        while view.model?.expansion(ofFile: 1)?.contents == nil, ContinuousClock.now < arrivedDeadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertNotNil(view.model?.expansion(ofFile: 1)?.contents)
        XCTAssertFalse(events.contains { if case .dismissed = $0 { return true }; return false },
                       "background context update below the viewport must not dismiss annotations")
    }

    func testFailedRefetchAfterColorEvictionKeepsExpandedContext() async throws {
        let old = Data(((1...40).map { "line \($0)" }.joined(separator: "\n") + "\n").utf8)
        let patch = """
        @@ -9,7 +9,7 @@
         line 9
         line 10
         line 11
        -line 12
        +changed 12
         line 13
         line 14
         line 15

        """
        let files = (0..<10).map { index in
            DiffFileInput(oldPath: "f\(index).rs", newPath: "f\(index).rs", status: .modified,
                          source: .patch(patch))
        }
        let document = DiffDocument(files: files)
        let provider = SucceedOnceThenThrowProvider(file: document.files[0].id,
                                                    contents: DiffFileContents(old: old))
        let view = try await makeView(document, highlighter: CommentThenKeyword(), contents: provider,
                                      frame: NSRect(x: 0, y: 0, width: 700, height: 150))
        try await waitForExpansion(view, file: 0)
        XCTAssertTrue(view.expandContext(.all, file: 0, gap: 0))
        let revealedBefore = try XCTUnwrap(view.model?.expansion(ofFile: 0)?.revealed[0])
        XCTAssertTrue(revealedBefore.isOpen)
        XCTAssertNotNil(view.model?.row(side: .old, lineNumber: 1, inFile: 0))

        // Scroll through the remaining files to evict file 0 from SyntaxSpanCache (limit 8).
        for index in 1..<files.count {
            view.scroll(to: document.files[index].id)
            view.layoutSubtreeIfNeeded()
            repeat { try await Task.sleep(for: .milliseconds(5)) } while !view.isSettled
        }

        // Scroll back to file 0; re-colouring triggers a re-fetch that now throws.
        view.scroll(to: document.files[0].id)
        view.layoutSubtreeIfNeeded()
        repeat { try await Task.sleep(for: .milliseconds(5)) } while !view.isSettled

        let expansionAfter = try XCTUnwrap(view.model?.expansion(ofFile: 0))
        XCTAssertEqual(expansionAfter.revealed[0], revealedBefore)
        XCTAssertNotNil(view.model?.row(side: .old, lineNumber: 1, inFile: 0))
    }

    func testAPatchWithNoProviderShowsNoExpandControl() async throws {
        let patch = DiffDocument(files: [
            DiffFileInput(oldPath: "notes.txt", newPath: "notes.txt", status: .modified,
                          source: .patch("""
                          @@ -9,7 +9,7 @@
                           line 9
                           line 10
                           line 11
                          -line 12
                          +changed
                           line 13
                           line 14
                           line 15

                          """)),
        ])
        let view = try await makeView(patch, highlighter: CommentThenKeyword())
        XCTAssertNil(view.model?.expansion(ofFile: 0))
        let labels = (view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? [])
            .compactMap { $0.accessibilityLabel() }
        XCTAssertFalse(labels.contains { $0.contains("hidden") || $0.contains("loading") })
    }

    func testAPatchWithoutAHighlighterStillAsksForTheOldSide() async throws {
        let old = Data(((1...40).map { "line \($0)" }.joined(separator: "\n") + "\n").utf8)
        let patch = DiffDocument(files: [
            DiffFileInput(oldPath: "notes.txt", newPath: "notes.txt", status: .modified,
                          source: .patch("""
                          @@ -9,7 +9,7 @@
                           line 9
                           line 10
                           line 11
                          -line 12
                          +changed
                           line 13
                           line 14
                           line 15

                          """)),
        ])
        let provider = RecordingProvider(DiffFileContents(old: old))
        let view = try await makeView(patch, contents: provider)
        let requests = await provider.requests
        XCTAssertEqual(requests, [.old])
        XCTAssertNotNil(view.model?.expansion(ofFile: 0))
        XCTAssertTrue(view.expandContext(.all, file: 0, gap: 0))
        XCTAssertGreaterThan(view.model?.rowCount(inFile: 0) ?? 0, 4)
    }

    func testComputedDiffWithoutAHighlighterShowsExpandRows() async throws {
        let sample = sample()
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "notes.txt", newPath: "notes.txt", status: .modified,
                          source: .unavailable(message: "No patch", canCompute: true)),
        ])
        let provider = RecordingProvider(DiffFileContents(old: sample.old, new: sample.new))
        let view = try await makeView(document, contents: provider)
        try await waitForExpansion(view)
        let requests = await provider.requests
        XCTAssertEqual(requests, [.both])
        let layout = try XCTUnwrap(view.model)
        XCTAssertTrue((0..<layout.rowCount(inFile: 0)).contains {
            layout[DiffRowPosition(file: 0, row: $0)] == .contextGap(gap: 0)
        })
        XCTAssertTrue(view.expandContext(.all, file: 0, gap: 0))
        XCTAssertNotNil(view.model?.row(side: .old, lineNumber: 1, inFile: 0))
    }

    func testExpansionKeepsAScrolledAwayHunkCursorStale() async throws {
        let oldLines = (1...300).map { "line \($0)" }
        var newLines = oldLines
        for line in stride(from: 12, through: 252, by: 30) { newLines[line - 1] = "changed \(line)" }
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .contents(old: Data((oldLines.joined(separator: "\n") + "\n").utf8),
                                            new: Data((newLines.joined(separator: "\n") + "\n").utf8))),
        ])
        for mode in [DiffMode.unified, .sideBySide] {
            let view = try await makeView(document, mode: mode)
            try await waitForExpansion(view)
            try goToHunk(view, hunk: 0)
            let layout = try XCTUnwrap(view.model)
            let fourth = try XCTUnwrap((0..<layout.rowCount(inFile: 0)).first {
                layout[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 4)
            })
            let target = layout.offset(of: DiffRowPosition(file: 0, row: fourth)) - layout.metrics.fileHeaderHeight
            view.scroll(by: CGPoint(x: 0, y: target - top(view)))
            view.layoutSubtreeIfNeeded()
            XCTAssertGreaterThan(abs(try XCTUnwrap(view.hunkCursor).offset - top(view)), 2)
            XCTAssertTrue(view.expandContext(.all, file: 0, gap: 0))
            XCTAssertGreaterThan(abs(try XCTUnwrap(view.hunkCursor).offset - top(view)), 2)
            try press(view, "n")
            let after = try XCTUnwrap(view.model)
            XCTAssertEqual(view.hunkCursor.map { after[$0.row] }, .hunkHeader(hunk: 5))
        }
    }

    func testMismatchedProviderContentsShowNoExpandControl() async throws {
        let patch = DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .patch("""
                          @@ -9,7 +9,7 @@
                           line 9
                           line 10
                           line 11
                          -line 12
                          +changed
                           line 13
                           line 14
                           line 15

                          """)),
        ])
        let provider = RecordingProvider(DiffFileContents(old: Data("not the base\n".utf8)))
        let view = try await makeView(patch, highlighter: CommentThenKeyword(), contents: provider)
        XCTAssertNil(view.model?.expansion(ofFile: 0))
        let labels = (view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? [])
            .compactMap { $0.accessibilityLabel() }
        XCTAssertTrue(labels.contains { $0.contains("do not match") })
    }

    func testOversizedBaseIsUnavailableNotAMismatch() async throws {
        let patch = DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .patch("""
                          @@ -9,7 +9,7 @@
                           line 9
                           line 10
                           line 11
                          -line 12
                          +changed
                           line 13
                           line 14
                           line 15

                          """)),
        ])
        var huge = Data(((1...20).map { "line \($0)" }.joined(separator: "\n") + "\n").utf8)
        huge.append(Data(repeating: 32, count: DiffContextContents.maximumBytes))
        let provider = RecordingProvider(DiffFileContents(old: huge))
        let view = try await makeView(patch, highlighter: CommentThenKeyword(), contents: provider)
        XCTAssertNil(view.model?.expansion(ofFile: 0))
        let labels = (view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? [])
            .compactMap { $0.accessibilityLabel() }
        XCTAssertFalse(labels.contains { $0.contains("do not match") })
        XCTAssertFalse((0..<(view.model?.rowCount(inFile: 0) ?? 0)).contains {
            if case .contextGap = view.model?[DiffRowPosition(file: 0, row: $0)] { return true }
            return false
        })
    }

    func testDoubleClickAndKeyboardOnARevealedLineUseTheFileBuffer() async throws {
        let oldLines = (1...80).map { "unique word\($0) line" }
        let old = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let patch = DiffDocument(files: [
            DiffFileInput(oldPath: "notes.txt", newPath: "notes.txt", status: .modified,
                          source: .patch("""
                          @@ -9,7 +9,7 @@
                           unique word9 line
                           unique word10 line
                           unique word11 line
                          -unique word12 line
                          +changed twelve
                           unique word13 line
                           unique word14 line
                           unique word15 line

                          """)),
        ])
        XCTAssertLessThan(patch.bytes.count, 400)
        for mode in [DiffMode.unified, .sideBySide] {
            let provider = RecordingProvider(DiffFileContents(old: old))
            let view = try await makeView(patch, contents: provider, mode: mode)
            try await waitForExpansion(view)
            XCTAssertTrue(view.expandContext(.all, file: 0, gap: 0))
            view.layoutSubtreeIfNeeded()
            try click(view, at: point(view, lineNumber: 1, column: 8, side: mode == .sideBySide ? .old : nil), clicks: 2)
            XCTAssertEqual(view.selectedText, "word1")
            try press(view, .right, .shift)
            XCTAssertEqual(view.selectedText, "word1 ")
            try press(view, .right, [.shift, .option])
            XCTAssertEqual(view.selectedText, "word1 line")
            try press(view, .right, [.shift, .command])
            XCTAssertEqual(view.selectedText, "word1 line")
            try press(view, .down, .shift)
            XCTAssertTrue(view.selectedText?.contains("unique word2 line") == true)
            try press(view, .up, .shift)
            XCTAssertEqual(view.selectedText, "word1 line")
            XCTAssertTrue(view.expandContext(.all, file: 0, gap: 1))
            let expanded = try XCTUnwrap(view.model)
            let lateRow = try XCTUnwrap(expanded.row(side: .old, lineNumber: 70, inFile: 0))
            guard case let .expandedContext(gap, offset) = expanded[DiffRowPosition(file: 0, row: lateRow)] else {
                return XCTFail("expected a revealed late line")
            }
            let expansion = try XCTUnwrap(expanded.expansion(ofFile: 0))
            let contents = try XCTUnwrap(expansion.contents)
            XCTAssertGreaterThan(contents.line(in: expansion.gaps[gap], offset: offset).byteRange.lowerBound,
                                 patch.bytes.count)
            view.scroll(to: DiffLineAddress(file: patch.files[0].id, side: .old, lineNumber: 70))
            view.layoutSubtreeIfNeeded()
            try click(view, at: point(view, lineNumber: 70, column: 8, side: mode == .sideBySide ? .old : nil), clicks: 2)
            XCTAssertEqual(view.selectedText, "word70")
            try press(view, .right, .shift)
            XCTAssertEqual(view.selectedText, "word70 ")
            try press(view, .right, [.shift, .option])
            XCTAssertEqual(view.selectedText, "word70 line")
            try press(view, .right, [.shift, .command])
            XCTAssertEqual(view.selectedText, "word70 line")
        }
    }

    func testASelectionPastTheLastRowSurvivesContextUpdates() async throws {
        let firstOld = Data(((1...20).map { "end \($0)" }.joined(separator: "\n") + "\n").utf8)
        var firstNewLines = (1...20).map { "end \($0)" }
        firstNewLines[19] = "changed last"
        let firstNew = Data((firstNewLines.joined(separator: "\n") + "\n").utf8)
        let secondOld = Data(((1...40).map { "other \($0)" }.joined(separator: "\n") + "\n").utf8)
        var secondNewLines = (1...40).map { "other \($0)" }
        secondNewLines[9] = "changed other"
        let secondNew = Data((secondNewLines.joined(separator: "\n") + "\n").utf8)
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .contents(old: firstOld, new: firstNew)),
            DiffFileInput(oldPath: "g.rs", newPath: "g.rs", status: .modified,
                          source: .contents(old: secondOld, new: secondNew)),
        ])
        let layout = layoutWithContext(document)
        let last = layout.rowCount(inFile: 0)
        let selection = DiffSelection(
            anchor: DiffTextPosition(file: 0, row: last - 1, offset: 0),
            head: DiffTextPosition(file: 0, row: last, offset: 0))
        XCTAssertNotNil(layout.remapped(selection, onto: layout))
        var other = layout
        XCTAssertTrue(other.expandContext(.all, file: 0, gap: 0))
        XCTAssertNotNil(layout.remapped(selection, onto: other))
        XCTAssertTrue(other.resetContext(file: 0))
        XCTAssertNotNil(layout.remapped(selection, onto: other))
        XCTAssertTrue(other.expandContext(.fromAbove, file: 1, gap: 0))
        XCTAssertNotNil(layout.remapped(selection, onto: other))

        let view = try await makeView(document)
        try await waitForExpansion(view)
        let shown = try XCTUnwrap(view.model)
        let lastSource = try XCTUnwrap((0..<shown.rowCount(inFile: 0)).reversed().first {
            switch shown[DiffRowPosition(file: 0, row: $0)] {
            case .lines, .expandedContext: return true
            default: return false
            }
        })
        try click(view, at: point(view, row: lastSource, column: 2), clicks: 3)
        XCTAssertEqual(view.canvas.selection?.head.row.row, lastSource + 1)
        _ = view.resetContext(file: 0)
        XCTAssertNotNil(view.canvas.selection)
        XCTAssertTrue(view.expandContext(.fromAbove, file: 1, gap: 0))
        XCTAssertNotNil(view.canvas.selection)
        _ = view.resetContext(file: 0)
        XCTAssertNotNil(view.canvas.selection)
    }

    func testOpeningAndResettingGapsKeepTheTopRowAndHunkCursor() async throws {
        for mode in [DiffMode.unified, .sideBySide] {
            let view = try await makeView(threeHunkDocument(), mode: mode)
            try await waitForExpansion(view)
            try goToHunk(view, hunk: 1)
            let afterN = try XCTUnwrap(view.model)
            let hunkRow = try XCTUnwrap((0..<afterN.rowCount(inFile: 0)).first {
                afterN[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 1)
            })
            XCTAssertEqual(top(view) + afterN.metrics.fileHeaderHeight,
                           afterN.offset(of: DiffRowPosition(file: 0, row: hunkRow)), accuracy: 2)
            // Direct `expandContext` keeps the top row pinned; keyboard `*` scrolls
            // to reveal the opened lines below the sticky header.
            XCTAssertTrue(view.expandContext(.all, file: 0, gap: 1))
            let afterStar = try XCTUnwrap(view.model)
            XCTAssertFalse((0..<afterStar.rowCount(inFile: 0)).contains {
                afterStar[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 1)
            })
            let firstLine = try XCTUnwrap(afterStar.row(side: .old, lineNumber:
                afterStar.diffFile(at: 0).hunks[1].id.oldStart, inFile: 0))
            XCTAssertEqual(top(view) + afterStar.metrics.fileHeaderHeight,
                           afterStar.offset(of: DiffRowPosition(file: 0, row: firstLine)), accuracy: 2)

            let view2 = try await makeView(threeHunkDocument(), mode: mode)
            try await waitForExpansion(view2)
            XCTAssertTrue(view2.expandContext(.fromAbove, file: 0, gap: 1))
            let partial = try XCTUnwrap(view2.model)
            let gapRow = try XCTUnwrap((0..<partial.rowCount(inFile: 0)).first {
                partial[DiffRowPosition(file: 0, row: $0)] == .contextGap(gap: 1)
            })
            let gapTarget = partial.offset(of: DiffRowPosition(file: 0, row: gapRow)) - partial.metrics.fileHeaderHeight
            view2.scroll(by: CGPoint(x: 0, y: gapTarget - top(view2)))
            view2.layoutSubtreeIfNeeded()
            let kept = partial.offset(of: DiffRowPosition(file: 0, row: gapRow)) - top(view2)
            XCTAssertTrue(view2.expandContext(.all, file: 0, gap: 1))
            let opened = try XCTUnwrap(view2.model)
            // Hunk 0 ends at line 15; its 20 revealed lines end at 35.
            let replacement = DiffRowPosition(file: 0, row: try XCTUnwrap(opened.row(side: .old, lineNumber: 36, inFile: 0)))
            XCTAssertEqual(opened.offset(of: replacement) - top(view2), kept, accuracy: 2)

            let view3 = try await makeView(threeHunkDocument(), mode: mode)
            try await waitForExpansion(view3)
            XCTAssertTrue(view3.expandContext(.all, file: 0, gap: 0))
            let revealed = try XCTUnwrap(view3.model)
            let revealedRow = try XCTUnwrap(revealed.row(side: .old, lineNumber: 1, inFile: 0))
            let revealedTarget = revealed.offset(of: DiffRowPosition(file: 0, row: revealedRow))
                - revealed.metrics.fileHeaderHeight
            view3.scroll(by: CGPoint(x: 0, y: revealedTarget - top(view3)))
            view3.layoutSubtreeIfNeeded()
            XCTAssertTrue(view3.resetContext(file: 0))
            let reset = try XCTUnwrap(view3.model)
            let resetTop = try XCTUnwrap(reset.position(atOffset: top(view3) + reset.metrics.fileHeaderHeight))
            XCTAssertEqual(reset[resetTop], .contextGap(gap: 0))
            let firstGap = try XCTUnwrap(reset.expansion(ofFile: 0)?.gaps.first)
            XCTAssertEqual(firstGap.oldStart, 1)

            let view4 = try await makeView(threeHunkDocument(), mode: mode)
            try await waitForExpansion(view4)
            try goToHunk(view4, hunk: 1)
            let before = try XCTUnwrap(view4.model)
            let hunk1Before = try XCTUnwrap((0..<before.rowCount(inFile: 0)).first {
                before[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 1)
            })
            XCTAssertTrue(view4.expandContext(.fromBelow, file: 0, gap: 1))
            let expanded = try XCTUnwrap(view4.model)
            let hunk1After = try XCTUnwrap((0..<expanded.rowCount(inFile: 0)).first {
                expanded[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 1)
            })
            XCTAssertGreaterThan(hunk1After, hunk1Before)
            try press(view4, "n")
            let after = try XCTUnwrap(view4.model)
            XCTAssertEqual(view4.hunkCursor.map { after[$0.row] }, .hunkHeader(hunk: 2))
            let third = try XCTUnwrap((0..<after.rowCount(inFile: 0)).first {
                after[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 2)
            })
            let target = after.offset(of: DiffRowPosition(file: 0, row: third)) - after.metrics.fileHeaderHeight
            let bottom = max(0, after.totalHeight - view4.scrollView.contentView.bounds.height)
            XCTAssertEqual(top(view4), min(target, bottom), accuracy: 2)
        }
    }

    func testVoiceOverGapAndHeaderActionsMatchTheOffers() async throws {
        let view = try await makeView(sample().document)
        try await waitForExpansion(view)
        view.layoutSubtreeIfNeeded()
        let layout = try XCTUnwrap(view.model)
        let gapIndex = try XCTUnwrap((0..<layout.rowCount(inFile: 0)).first {
            guard case let .contextGap(gap) = layout[DiffRowPosition(file: 0, row: $0)] else { return false }
            return layout.contextGapActions(file: 0, gap: gap).contains { $0.name.contains("20 more") }
        })
        guard case let .contextGap(gap) = layout[DiffRowPosition(file: 0, row: gapIndex)] else {
            return XCTFail("expected a gap row")
        }
        let offered = layout.contextGapActions(file: 0, gap: gap)
        XCTAssertTrue(offered.contains { $0.name == "show all" })
        XCTAssertTrue(offered.contains { $0.name == "20 more above" || $0.name == "20 more below" })
        let gapTarget = layout.offset(of: DiffRowPosition(file: 0, row: gapIndex)) - layout.metrics.fileHeaderHeight
        view.scroll(by: CGPoint(x: 0, y: gapTarget - top(view)))
        view.layoutSubtreeIfNeeded()
        let children = view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []
        let gapElement = try XCTUnwrap(children.first {
            $0.accessibilityLabel()?.contains("hidden") == true
        })
        let names = gapElement.accessibilityCustomActions()?.map(\.name) ?? []
        XCTAssertEqual(Set(names), Set(offered.map(\.name)))
        let showAll = try XCTUnwrap(gapElement.accessibilityCustomActions()?.first { $0.name == "show all" })
        XCTAssertEqual(showAll.handler?(), true)
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.isExpanded, true)

        view.scroll(by: CGPoint(x: 0, y: -top(view)))
        view.layoutSubtreeIfNeeded()
        let after = view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []
        let header = try XCTUnwrap(after.first {
            $0.accessibilityCustomActions()?.contains { $0.name == "Hide extra context" } == true
        })
        let hide = try XCTUnwrap(header.accessibilityCustomActions()?.first { $0.name == "Hide extra context" })
        XCTAssertEqual(hide.handler?(), true)
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.isExpanded, false)

        XCTAssertTrue(view.expandContext(.fromAbove, file: 0, gap: 1))
        view.stickyHeader.file = 0
        let sticky = try XCTUnwrap(view.stickyHeader.accessibilityCustomActions())
        XCTAssertEqual(sticky.map(\.name), ["Hide extra context"])
        XCTAssertEqual(sticky[0].handler?(), true)
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.isExpanded, false)
    }

    private func threeHunkDocument() -> DiffDocument {
        let oldLines = (1...90).map { "line \($0)" }
        var newLines = oldLines
        newLines[11] = "changed 12"
        newLines[41] = "changed 42"
        newLines[71] = "changed 72"
        let old = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let new = Data((newLines.joined(separator: "\n") + "\n").utf8)
        return DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .contents(old: old, new: new)),
        ])
    }

    private func point(_ view: DiffNSView, row: Int, column: CGFloat, file: Int = 0,
                       side: DiffSide? = nil) -> CGPoint {
        let layout = view.model ?? DiffLayout(document: view.document!, metrics: metrics)
        let position = DiffRowPosition(file: file, row: row)
        let shown = layout.column(side, inWidth: view.scrollView.contentView.bounds.width, file: file)
        return CGPoint(x: layout.codeX(shown) + column * layout.metrics.advance,
                       y: layout.offset(of: position) + layout.height(of: position) / 2)
    }

    private func point(_ view: DiffNSView, lineNumber: Int, column: CGFloat,
                       side: DiffSide?) throws -> CGPoint {
        let layout = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(layout.row(side: side ?? .old, lineNumber: lineNumber, inFile: 0))
        return point(view, row: row, column: column, side: side)
    }

    private func click(_ view: DiffNSView, at point: CGPoint, clicks: Int = 1) throws {
        try mouse(.leftMouseDown, view, at: point, clicks: clicks)
        try mouse(.leftMouseUp, view, at: point, clicks: clicks)
    }

    private func mouse(_ type: NSEvent.EventType, _ view: DiffNSView, at point: CGPoint, clicks: Int) throws {
        let event = try XCTUnwrap(NSEvent.mouseEvent(
            with: type, location: view.canvas.convert(point, to: nil), modifierFlags: [], timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, eventNumber: 0, clickCount: clicks,
            pressure: 1))
        switch type {
        case .leftMouseDown: view.canvas.mouseDown(with: event)
        case .leftMouseUp: view.canvas.mouseUp(with: event)
        default: break
        }
    }

    private func goToHunk(_ view: DiffNSView, hunk: Int) throws {
        for _ in 0..<8 {
            try press(view, "n")
            guard let model = view.model else { continue }
            guard let row = (0..<model.rowCount(inFile: 0)).first(where: {
                model[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: hunk)
            }) else { continue }
            if abs(top(view) + model.metrics.fileHeaderHeight
                   - model.offset(of: DiffRowPosition(file: 0, row: row))) <= 2 {
                return
            }
        }
        XCTFail("hunk \(hunk) never reached the top")
    }

    private func press(_ view: DiffNSView, _ characters: String, code: UInt16 = 0,
                       modifiers: NSEvent.ModifierFlags = []) throws {
        let event = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: modifiers, timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, characters: characters,
            charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code))
        view.keyDown(with: event)
    }

    private enum Arrow {
        case up, down, left, right
        var event: (characters: String, code: UInt16, flags: NSEvent.ModifierFlags) {
            let (scalar, code): (Int, UInt16) = switch self {
            case .up: (NSUpArrowFunctionKey, 126)
            case .down: (NSDownArrowFunctionKey, 125)
            case .left: (NSLeftArrowFunctionKey, 123)
            case .right: (NSRightArrowFunctionKey, 124)
            }
            return (String(UnicodeScalar(UInt16(scalar))!), code, [.function, .numericPad])
        }
    }

    private func press(_ view: DiffNSView, _ key: Arrow, _ modifiers: NSEvent.ModifierFlags = []) throws {
        let event = key.event
        try press(view, event.characters, code: event.code, modifiers: event.flags.union(modifiers))
    }
}

private struct CommentThenKeyword: SyntaxHighlighting {
    func highlights(document: DiffDocument, file id: DiffFileID, oldContents: Data?, newContents: Data?,
                    language _: String) async throws -> DiffSyntaxHighlights {
        let color: SyntaxColor = oldContents == nil && newContents == nil ? .comment : .keyword
        var spans: [DiffLineAddress: [SyntaxSpan]] = [:]
        for file in document.files where file.id == id {
            for line in file.hunks.flatMap(\.lines) {
                guard let address = line.address(in: id, side: line.kind == .deletion ? .old : .new) else { continue }
                spans[address] = [SyntaxSpan(start: 0, length: 4, color: color)]
            }
        }
        return DiffSyntaxHighlights(lines: spans, oldStatus: .missing, newStatus: .missing)
    }
}

private actor RecordingProvider: DiffContentProvider {
    private(set) var requests: [DiffSides] = []
    private let contents: DiffFileContents

    init(_ contents: DiffFileContents) {
        self.contents = contents
    }

    func contents(for _: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents {
        requests.append(sides)
        return contents
    }
}

private actor AsyncGate {
    private var isOpen = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    var hasWaiter: Bool { !waiters.isEmpty }

    func wait() async {
        guard !isOpen else { return }
        await withCheckedContinuation { waiters.append($0) }
    }

    func open() {
        isOpen = true
        let pending = waiters
        waiters.removeAll()
        for waiter in pending { waiter.resume() }
    }
}

private actor GatedProvider: DiffContentProvider {
    private let contents: DiffFileContents
    private let gatedFile: DiffFileID
    private let gate: AsyncGate

    init(contents: DiffFileContents, gatedFile: DiffFileID, gate: AsyncGate) {
        self.contents = contents
        self.gatedFile = gatedFile
        self.gate = gate
    }

    func contents(for file: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        if file == gatedFile {
            await gate.wait()
        }
        return contents
    }
}

private actor SucceedOnceThenThrowProvider: DiffContentProvider {
    private struct RefetchError: Error {}
    private let file: DiffFileID
    private let contents: DiffFileContents
    private var succeeded = false

    init(file: DiffFileID, contents: DiffFileContents) {
        self.file = file
        self.contents = contents
    }

    func contents(for id: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        if id == file {
            if succeeded { throw RefetchError() }
            succeeded = true
        }
        return contents
    }
}
