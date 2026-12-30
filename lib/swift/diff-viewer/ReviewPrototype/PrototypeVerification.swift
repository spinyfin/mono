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
            }
            try require(!sample.uncovered.isEmpty, "Sample needs a real change beyond the prose")
            print("PR #\(sample.id): \(sample.paths.count) complete file patches, \(sample.fixture.passages.count) grounded passages")
        }
        state.chooseSample(1)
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
        state.filePath = state.sample.uncovered.first
        state.inventoryOpen = true
        state.closeInventory()
        try require(state.currentPath == state.passage.path, "Inventory left unrelated code under the passage explanation")
        print("PASS: fixture grounding, key/full patch parsing, anchored questions, revision routing, sample isolation, return navigation")
    }
}
