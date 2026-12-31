import Foundation

@MainActor
enum PrototypeVerification {
    static func run(_ state: ReviewState) throws {
        func require(_ condition: Bool, _ message: String) throws {
            guard condition else { throw PrototypeError(message) }
        }
        for sample in state.samples {
            try require(sample.files.count == sample.document.files.count, "Duplicate or missing file paths")
            for passage in sample.fixture.passages {
                guard let key = sample.keyLines[passage.id] else { throw PrototypeError("Missing key patch") }
                try require(key.files.allSatisfy { $0.error == nil }, "Key patch does not parse")
                try require(key.files.flatMap(\.hunks).flatMap(\.lines).contains {
                    key.text(in: $0.byteRange)?.contains(passage.key) == true
                }, "Key patch lost the selected code")
                let keyLines = key.files.flatMap(\.hunks).flatMap(\.lines)
                try require(keyLines.count <= 40, "Key patch is not a short excerpt for \(passage.id)")
                try FixtureVerification.check(passage, sample: sample, excerpt: key)
            }
            for document in sample.keyLines.values {
                try require(document.files.allSatisfy { !sample.uncovered.contains($0.id.newPath ?? "") },
                            "A displayed source file is incorrectly labeled beyond the guide")
            }
            print("PR #\(sample.id): \(sample.paths.count) complete file patches, \(sample.fixture.passages.count) grounded passages")
        }

        try FixtureVerification.markdown(state.samples)

        state.chooseSample(1)
        state.design = .follow
        try require(!state.showsOverlay(narrow: true),
                    "Narrow Follow along opened with the guide covered")
        state.open(1)
        try require(state.showsOverlay(narrow: true),
                    "Narrow Follow along did not open on an explicit passage")
        state.closeDetail()
        try require(!state.showsOverlay(narrow: true),
                    "The shared close path did not dismiss the narrow overlay")
        state.open(1)
        state.depth = .context
        state.comment(on: "Narrative · \(state.passage.title)")
        state.draft = state.passage.question
        state.submit()
        try require(state.currentThreads.last?.response == state.passage.answer, "Question reply lost its passage")
        state.comment(on: "\(state.passage.path) · new line 50")
        state.requestChange = true
        state.draft = "Keep this observation attached to its code line."
        state.submit()
        try require(state.currentThreads.last?.revision == true, "Change request did not become a demo revision")
        try require(state.currentThreads.last?.anchor.contains("new line 50") == true, "Code anchor was lost")
        state.detailOpen = false
        try require(state.selected == 1 && state.depth == .context, "Closing details lost the reading selection")
        state.open(0)
        try require(state.currentThreads.isEmpty, "Reply leaked into another passage")
        state.chooseSample(2)
        try require(state.currentThreads.isEmpty, "Reply leaked into another PR")
        state.chooseSample(1)
        state.open(1)
        try require(state.currentThreads.count == 2, "Returning to a PR lost its conversation")
        state.draft = "  "
        state.submit()
        try require(state.currentThreads.count == 2, "Blank feedback was accepted")

        state.openFromGuide(2)
        try require(state.depth == .keyLines, "Opening from the guide kept the previous depth")
        state.depth = .context
        state.stepPassage(1)
        try require(state.depth == .context, "Pane previous/next lost its depth")
        state.stepPassage(-1)
        try require(state.revealRequest?.passage == state.passage.id, "Pane previous/next did not request a reveal")

        state.chooseSample(1)
        state.openInventory(onlyUncovered: true)
        let codePath = state.currentPath
        try require(state.sample.uncovered.contains(codePath), "Filtered inventory did not select an uncovered file")
        let codeDocument = state.fileDocument
        guard let line = codeDocument.files.flatMap(\.hunks).flatMap(\.lines).first(where: {
            $0.newLineNumber != nil
        }), let lineNumber = line.newLineNumber else {
            throw PrototypeError("Inventory code line not found")
        }
        let codeText = codeDocument.text(in: line.byteRange) ?? ""
        state.comment(onCode: codePath, side: .new, line: lineNumber, text: codeText)
        state.draft = "Keep this inventory note on its file and line."
        state.submit()
        guard let codeThread = state.currentThreads.first,
              codeThread.location == CodeLocation(path: codePath, side: .new, line: lineNumber) else {
            throw PrototypeError("Code feedback lost its structured location")
        }
        state.open(0)
        try require(!state.currentThreads.contains { $0.id == codeThread.id },
                    "Inventory code feedback followed the selected passage")
        state.openInventory(onlyUncovered: false)
        try require(state.query.isEmpty && !state.onlyUncovered
                    && state.currentPath == state.sample.paths.first,
                    "All-files entry did not reset the inventory filter")
        state.selectFile(codePath)
        state.comment(onCode: codePath, side: .new, line: lineNumber, text: codeText)
        try require(state.currentThreads.contains { $0.id == codeThread.id },
                    "Code feedback did not return to its file and line")
        if let otherPath = state.sample.paths.first(where: { $0 != codePath }) {
            state.selectFile(otherPath)
            state.comment(onCode: otherPath, side: .new, line: lineNumber, text: "Other file")
            try require(!state.currentThreads.contains { $0.id == codeThread.id },
                        "Code feedback appeared under another file")
        }
        state.closeInventory()

        state.chooseSample(1)
        state.openInventory(onlyUncovered: false)
        guard let covered = state.sample.paths.first(where: { !state.sample.uncovered.contains($0) }) else {
            throw PrototypeError("Sample has no guide-linked file")
        }
        state.selectFile(covered)
        state.query = "/"
        state.comment(on: "Inventory · \(covered)")
        state.setInventoryFilter(onlyUncovered: true)
        try require(state.query == "/", "Inventory filter cleared the search text")
        try require(state.currentPath != covered, "Covered file stayed selected after hiding guide-linked files")
        try require(state.listedPaths.contains(state.currentPath),
                    "Filter left a file that is not in the list")
        try require(state.feedbackAnchor == nil, "Conversation stayed open on a file that left the list")
        let uncovered = state.sample.uncovered[0]
        state.setInventoryFilter(onlyUncovered: false)
        state.selectFile(uncovered)
        state.query = "/"
        state.comment(on: "Inventory · \(uncovered)")
        state.setInventoryFilter(onlyUncovered: true)
        try require(state.query == "/", "Inventory filter cleared the search text")
        try require(state.currentPath == uncovered, "Still-listed file lost its selection")
        try require(state.feedbackAnchor != nil, "Conversation on a still-listed file was closed")
        state.closeInventory()

        state.chooseSample(1)
        state.open(0)
        let keyDocument = state.sample.keyLines[state.passage.id]!
        guard let codeLine = keyDocument.files.flatMap(\.hunks).flatMap(\.lines).first(where: {
            $0.kind == .addition && keyDocument.text(in: $0.byteRange)?.contains(state.passage.key) == true
        }), let codeLineNumber = codeLine.newLineNumber else {
            throw PrototypeError("Passage key line not found")
        }
        let codeLineText = keyDocument.text(in: codeLine.byteRange) ?? ""
        state.comment(onCode: state.passage.path, side: .new, line: codeLineNumber, text: codeLineText)
        state.draft = "Keep a way back to this line."
        state.submit()
        guard let lineThread = state.currentThreads.last else {
            throw PrototypeError("Code conversation was not recorded")
        }
        state.closeDetail()
        state.feedbackAnchor = nil
        state.feedbackLocation = nil
        try require(state.passageThreads(state.passage.id).contains { $0.id == lineThread.id },
                    "Code conversation left its passage")
        try require(state.hasComment(on: state.passage.path, side: .new, line: codeLineNumber),
                    "Line picker lost the commented line")
        state.openConversation(lineThread)
        try require(state.detailOpen && state.feedbackLocation == lineThread.location,
                    "View conversation did not reopen the code location")
        state.closeDetail()

        state.filePath = state.sample.uncovered.first
        state.inventoryOpen = true
        state.closeInventory()
        try require(state.currentPath == state.passage.path, "Inventory left unrelated code under the passage explanation")
        state.openFromGuide(1)
        let multiFile = state.keyDocument
        guard let secondFile = multiFile.files.first(where: { $0.id.newPath != state.passage.path }),
              let secondPath = secondFile.id.newPath,
              let secondLine = secondFile.hunks.flatMap(\.lines).first(where: { $0.newLineNumber != nil }),
              let secondNumber = secondLine.newLineNumber else {
            throw PrototypeError("Missing cross-file policy excerpt")
        }
        state.comment(onCode: secondPath, side: .new, line: secondNumber,
                      text: multiFile.text(in: secondLine.byteRange) ?? "")
        state.draft = state.passage.question
        state.submit()
        guard let crossFileThread = state.currentThreads.last else { throw PrototypeError("Missing cross-file thread") }
        state.closeDetail()
        state.openConversation(crossFileThread)
        try require(state.feedbackLocation?.path == secondPath && state.cannedAnswer == state.passage.answer,
                    "A companion-file comment lost its passage explanation on return")
        print("PASS: fixture grounding, short key excerpts, anchored questions, revision routing, sample isolation, return navigation, inventory filter, code-conversation return")
    }
}
