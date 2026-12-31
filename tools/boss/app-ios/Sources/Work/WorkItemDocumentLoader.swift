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
    @ObservationIgnored private var inFlight: Task<Void, Never>?

    init(board: WorkBoardViewModel, workItemID: String) {
        self.board = board
        self.workItemID = workItemID
    }

    /// Called when the leading content changes, including live moves to Ready.
    /// Keep failures visible until the person explicitly retries. Returns once
    /// any load of a leading document has finished.
    func loadIfLeading(_ lead: WorkPresentation.DetailLead) async {
        guard lead == .document, inFlight != nil || (markdown == nil && errorMessage == nil) else { return }
        await load()
    }

    /// Called on every sheet load. A leading document, and any document fetched
    /// or being fetched before, is read again from the pull request's current
    /// head. A load already in flight may have read an earlier head, so it is
    /// waited out rather than reused.
    func loadForSheet(_ lead: WorkPresentation.DetailLead) async {
        guard lead == .document || inFlight != nil || markdown != nil || errorMessage != nil else { return }
        await inFlight?.value
        await load()
    }

    /// Loads the document, or refreshes it. Joins a load already in flight.
    func load() async {
        if let inFlight {
            await inFlight.value
            return
        }
        let task = Task {
            await fetch()
            inFlight = nil
        }
        inFlight = task
        await task.value
    }

    private func fetch() async {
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
