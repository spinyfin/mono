import BossClientProtocol
import Foundation
import Observation

/// Fetch state for one work item's review guide body.
///
/// The first successful load that returns a guide counts as the person
/// opening it; later refreshes do not. A failed load, or a response that has
/// no guide yet, leaves the open pending so a Retry still counts once.
@MainActor
@Observable
final class ReviewGuideLoader {
    private(set) var guide: Boss_Client_V1_ReviewGuide?
    private(set) var findings: Boss_Client_V1_ReviewGuideFindings?
    private(set) var errorMessage: String?
    private(set) var isLoading = false
    /// A load succeeded but the engine returned no guide (its state changed
    /// since the work item summary was read).
    private(set) var loadedWithoutGuide = false

    @ObservationIgnored private let board: WorkBoardViewModel
    @ObservationIgnored private let workItemID: String
    @ObservationIgnored private var pendingOpen = true

    init(board: WorkBoardViewModel, workItemID: String) {
        self.board = board
        self.workItemID = workItemID
    }

    /// Loads the guide, or refreshes it. Ignored while a load is in flight.
    func load() async {
        guard !isLoading else { return }
        isLoading = true
        errorMessage = nil
        let onOpen = pendingOpen
        do {
            let response = try await board.loadReviewGuide(workItemID: workItemID, onOpen: onOpen)
            if response.hasGuide {
                guide = response.guide
                pendingOpen = false
                loadedWithoutGuide = false
            } else {
                guide = nil
                loadedWithoutGuide = true
            }
            findings = response.hasFindings ? response.findings : nil
        } catch {
            errorMessage = WorkPresentation.describeReviewGuide(error)
        }
        isLoading = false
    }
}
