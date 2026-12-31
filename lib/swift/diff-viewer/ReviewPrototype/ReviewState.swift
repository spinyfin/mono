import DiffModel
import SwiftUI

enum ReviewDesign: String, CaseIterable, Identifiable {
    case baseline = "Single column"
    case margin = "Margin cards"
    case follow = "Follow along"
    case demand = "Open on demand"
    var id: String { rawValue }
    var hint: String {
        switch self {
        case .baseline: "Read the guide. Open supporting code in a separate overlay."
        case .margin: "Scan the margin. Open a card without moving the prose."
        case .follow: "Select a passage. Its explanation stays beside you as you read."
        case .demand: "Read first. Bring in the code only when you need it."
        }
    }
}

enum DetailDepth: Int, CaseIterable, Identifiable {
    case keyLines, fullDiff, context
    var id: Int { rawValue }
    var title: String {
        switch self {
        case .keyLines: "Key lines"
        case .fullDiff: "File diff"
        case .context: "Context"
        }
    }
}

struct CodeLocation: Hashable {
    let path: String
    let side: DiffSide
    let line: Int
}

struct FeedbackThread: Identifiable {
    let id = UUID()
    let sample: Int
    let passage: String?
    let location: CodeLocation?
    let anchor: String
    let text: String
    let response: String
    let revision: Bool
}

struct RevealRequest: Equatable {
    let id = UUID()
    let passage: String
}

@MainActor
final class ReviewState: ObservableObject {
    let samples: [ReviewSample]
    let highlighter: any SyntaxHighlighting
    @Published var sampleIndex = 1
    @Published var design = ReviewDesign.demand
    @Published var diffMode = DiffMode.unified
    @Published var appearance = "Light"
    @Published var selected = 0
    @Published var depth = DetailDepth.keyLines
    @Published var detailOpen = false
    @Published var detailDismissed = false
    @Published var inventoryOpen = false
    @Published var filePath: String?
    @Published var onlyUncovered = false
    @Published var query = ""
    @Published var feedbackAnchor: String?
    @Published var feedbackLocation: CodeLocation?
    @Published var draft = ""
    @Published var requestChange = false
    @Published var threads: [FeedbackThread] = []
    @Published var linePickerOpen = false
    @Published var reviewed: Set<String> = []
    @Published var revealRequest: RevealRequest?

    var passageFrameObserver: (@MainActor (Int, CGRect) -> Void)?
    var chromeFrameObserver: (@MainActor (String, CGRect) -> Void)?

    init(samples: [ReviewSample], highlighter: any SyntaxHighlighting = ReviewStyle.highlighter) {
        self.samples = samples
        self.highlighter = highlighter
    }
    var sample: ReviewSample { samples[sampleIndex] }
    var passage: Passage { sample.fixture.passages[selected] }
    var showsDetail: Bool { detailOpen }
    var currentPath: String { filePath ?? passage.path }
    var fileDocument: DiffDocument { sample.files[currentPath] ?? sample.document }
    var keyDocument: DiffDocument { sample.keyLines[passage.id] ?? fileDocument }
    var commentDocument: DiffDocument { !inventoryOpen && depth == .keyLines ? keyDocument : fileDocument }
    var outsideSelectedPassage: Bool {
        filePath != nil && currentPath != passage.path && !passage.keyRanges.contains { $0.path == currentPath }
    }
    var exampleQuestion: String {
        outsideSelectedPassage ? "What is this file's role in the change?" : passage.question
    }
    var exampleRequest: String {
        outsideSelectedPassage ? "Describe a change you would like in this file." : passage.request
    }
    var currentThreads: [FeedbackThread] {
        if let feedbackLocation {
            return threads.filter { $0.sample == sample.id && $0.location == feedbackLocation }
        }
        return threads.filter {
            $0.sample == sample.id && $0.location == nil && $0.passage == passage.id
        }
    }

    var listedPaths: [String] {
        (onlyUncovered ? sample.uncovered : sample.paths)
            .filter { query.isEmpty || $0.localizedCaseInsensitiveContains(query) }
    }

    func passageThreads(_ passageId: String) -> [FeedbackThread] {
        threads.filter { $0.sample == sample.id && $0.passage == passageId }
    }

    func hasComment(on path: String, side: DiffSide, line: Int) -> Bool {
        threads.contains {
            $0.sample == sample.id && $0.location == CodeLocation(path: path, side: side, line: line)
        }
    }

    var cannedAnswer: String {
        if outsideSelectedPassage {
            return "This file is available in the complete patch but has no authored explanation in this demo. Your exact line anchor is retained here. This canned reply does not interpret the selected code."
        }
        return passage.answer
    }

    func showsOverlay(narrow: Bool) -> Bool {
        guard detailOpen else { return false }
        return narrow || design == .baseline
    }

    func chooseSample(_ index: Int) {
        sampleIndex = index
        selected = 0
        depth = .keyLines
        detailOpen = false
        detailDismissed = false
        inventoryOpen = false
        filePath = nil
        onlyUncovered = false
        feedbackAnchor = nil
        feedbackLocation = nil
        linePickerOpen = false
        draft = ""
        requestChange = false
        query = ""
        revealRequest = nil
    }

    func openFromGuide(_ index: Int) {
        open(index)
        depth = .keyLines
    }

    func open(_ index: Int) {
        selected = index
        filePath = nil
        detailOpen = true
        detailDismissed = false
        feedbackAnchor = nil
        feedbackLocation = nil
        linePickerOpen = false
    }

    func stepPassage(_ delta: Int) {
        let target = max(0, min(sample.fixture.passages.count - 1, selected + delta))
        guard target != selected else { return }
        open(target)
        revealRequest = RevealRequest(passage: passage.id)
    }

    func comment(on anchor: String) {
        feedbackAnchor = anchor
        feedbackLocation = nil
        detailOpen = true
        detailDismissed = false
        draft = ""
        linePickerOpen = false
    }

    func comment(onCode path: String, side: DiffSide, line: Int, text: String) {
        feedbackLocation = CodeLocation(path: path, side: side, line: line)
        let sideName = side == .old ? "old" : "new"
        feedbackAnchor = "\(path) · \(sideName) line \(line) · \(text)"
        detailOpen = true
        detailDismissed = false
        draft = ""
        linePickerOpen = false
    }

    func openConversation(_ thread: FeedbackThread) {
        if let passageId = thread.passage,
           let index = sample.fixture.passages.firstIndex(where: { $0.id == passageId }) {
            selected = index
            detailOpen = true
            detailDismissed = false
            inventoryOpen = false
            linePickerOpen = false
            if let location = thread.location {
                filePath = location.path
                depth = .keyLines
            } else {
                filePath = nil
                depth = .keyLines
            }
        } else if let location = thread.location {
            inventoryOpen = true
            filePath = location.path
            linePickerOpen = false
        }
        feedbackAnchor = thread.anchor
        feedbackLocation = thread.location
    }

    func closeDetail() {
        withAnimation(.easeInOut(duration: 0.2)) {
            detailOpen = false
            detailDismissed = true
        }
    }

    func openInventory(onlyUncovered: Bool) {
        self.onlyUncovered = onlyUncovered
        query = ""
        inventoryOpen = true
        filePath = (onlyUncovered ? sample.uncovered : sample.paths).first
        feedbackAnchor = nil
        feedbackLocation = nil
        linePickerOpen = false
    }

    func setInventoryFilter(onlyUncovered: Bool) {
        self.onlyUncovered = onlyUncovered
        if !listedPaths.contains(currentPath) {
            filePath = listedPaths.first
            feedbackAnchor = nil
            feedbackLocation = nil
            linePickerOpen = false
        }
    }

    func selectFile(_ path: String) {
        filePath = path
        feedbackAnchor = nil
        feedbackLocation = nil
        linePickerOpen = false
    }

    func closeInventory() {
        inventoryOpen = false
        filePath = nil
        onlyUncovered = false
        query = ""
        feedbackAnchor = nil
        feedbackLocation = nil
        linePickerOpen = false
    }

    func submit() {
        guard !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        let location = feedbackLocation
        threads.append(FeedbackThread(sample: sample.id,
            passage: inventoryOpen ? nil : passage.id, location: location,
            anchor: feedbackAnchor ?? "PR chat", text: draft,
            response: requestChange
                ? "Demo revision queued on PR #\(sample.id). Your comment and its anchor are included in the revision brief. No real PR was changed."
                : cannedAnswer, revision: requestChange))
        draft = ""
    }
}
