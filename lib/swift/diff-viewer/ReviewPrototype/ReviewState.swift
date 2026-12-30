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
    case explanation, keyLines, fullDiff, context
    var id: Int { rawValue }
    var title: String {
        switch self {
        case .explanation: "Why"
        case .keyLines: "Key lines"
        case .fullDiff: "File diff"
        case .context: "Context"
        }
    }
}

struct FeedbackThread: Identifiable {
    let id = UUID()
    let sample: Int
    let passage: String
    let anchor: String
    let text: String
    let response: String
    let revision: Bool
}

@MainActor
final class ReviewState: ObservableObject {
    let samples: [ReviewSample]
    @Published var sampleIndex = 1
    @Published var design = ReviewDesign.baseline
    @Published var appearance = "Light"
    @Published var selected = 0
    @Published var depth = DetailDepth.explanation
    @Published var detailOpen = false
    @Published var detailDismissed = false
    @Published var inventoryOpen = false
    @Published var filePath: String?
    @Published var onlyUncovered = false
    @Published var query = ""
    @Published var feedbackAnchor: String?
    @Published var draft = ""
    @Published var requestChange = false
    @Published var threads: [FeedbackThread] = []
    @Published var linePickerOpen = false
    @Published var reviewed: Set<String> = []

    init(samples: [ReviewSample]) { self.samples = samples }
    var sample: ReviewSample { samples[sampleIndex] }
    var passage: Passage { sample.fixture.passages[selected] }
    var showsDetail: Bool { detailOpen || (design == .follow && !detailDismissed) }
    var currentPath: String { filePath ?? passage.path }
    var fileDocument: DiffDocument { sample.files[currentPath] ?? sample.document }
    var currentThreads: [FeedbackThread] {
        threads.filter { $0.sample == sample.id && $0.passage == passage.id }
    }

    var cannedAnswer: String {
        if filePath != nil && currentPath != passage.path {
            return "This file is available in the complete patch but has no authored explanation in this demo. Your exact line anchor is retained here. This canned reply does not interpret the selected code."
        }
        return passage.answer
    }

    func chooseSample(_ index: Int) {
        sampleIndex = index
        selected = 0
        depth = .explanation
        detailOpen = false
        detailDismissed = false
        inventoryOpen = false
        filePath = nil
        feedbackAnchor = nil
        linePickerOpen = false
        draft = ""
        requestChange = false
        query = ""
    }

    func open(_ index: Int) {
        selected = index
        filePath = nil
        detailOpen = true
        detailDismissed = false
        feedbackAnchor = nil
        linePickerOpen = false
    }

    func comment(on anchor: String) {
        feedbackAnchor = anchor
        detailOpen = true
        draft = ""
        linePickerOpen = false
    }

    func closeInventory() {
        inventoryOpen = false
        filePath = nil
        feedbackAnchor = nil
        linePickerOpen = false
    }

    func submit() {
        guard !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        threads.append(FeedbackThread(sample: sample.id, passage: passage.id,
            anchor: feedbackAnchor ?? "PR chat", text: draft,
            response: requestChange
                ? "Demo revision queued on PR #\(sample.id). Your comment and its anchor are included in the revision brief. No real PR was changed."
                : cannedAnswer, revision: requestChange))
        draft = ""
    }
}
