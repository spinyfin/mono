import Foundation
import Observation

/// Fetch state for one work item's document.
@MainActor
@Observable
final class WorkItemDocumentLoader {
    private(set) var markdown: String?
    private(set) var errorMessage: String?
    private(set) var isLoading = false

    @ObservationIgnored private let board: WorkBoardViewModel
    @ObservationIgnored private let workItemID: String

    init(board: WorkBoardViewModel, workItemID: String) {
        self.board = board
        self.workItemID = workItemID
    }

    /// Called when the leading content changes, including live moves to Ready.
    /// Keep failures visible until the person explicitly retries.
    func loadIfLeading(_ lead: WorkPresentation.DetailLead) async {
        guard lead == .document, markdown == nil, errorMessage == nil else { return }
        await load()
    }

    /// Loads the document, or refreshes it. Ignored while a load is in flight.
    func load() async {
        guard !isLoading else { return }
        isLoading = true
        errorMessage = nil
        do {
            markdown = try await board.loadWorkItemDocument(workItemID: workItemID)
        } catch {
            markdown = nil
            errorMessage = WorkPresentation.describeWorkItemDocument(error)
        }
        isLoading = false
    }
}
