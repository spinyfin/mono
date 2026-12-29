import Foundation
import GRPCCore
import Observation

/// Loads one screenshot only while its preview is on screen. The owning
/// SwiftUI view starts it on appear and cancels it on disappear.
@MainActor
@Observable
final class WorkScreenshotImageModel {
    enum State: Equatable {
        case idle
        case loading
        case loaded(Data)
        case failed(String)
        case offline
        case removed(String)
    }

    let screenshot: WorkScreenshot
    private let board: WorkBoardViewModel
    private(set) var state: State = .idle
    private var task: Task<Void, Never>?
    private var generation: UInt64 = 0

    init(screenshot: WorkScreenshot, board: WorkBoardViewModel) {
        self.screenshot = screenshot
        self.board = board
    }

    func start() {
        guard task == nil else { return }
        if let reclaimedAt = screenshot.reclaimedAt {
            state = .removed(reclaimedAt)
            return
        }
        state = .loading
        generation += 1
        let startGeneration = generation
        task = Task { [weak self] in
            guard let self else { return }
            defer {
                if self.generation == startGeneration {
                    self.task = nil
                }
            }
            do {
                let data = try await board.loadScreenshotData(for: screenshot)
                try Task.checkCancellation()
                apply(startGeneration) { $0.state = .loaded(data) }
            } catch is CancellationError {
            } catch let error as RPCError where error.code == .unavailable {
                apply(startGeneration) {
                    if !Task.isCancelled { $0.state = .offline }
                }
            } catch let error as RPCError where error.code == .failedPrecondition {
                await refreshRemovedState(startGeneration, originalError: error)
            } catch {
                apply(startGeneration) {
                    if !Task.isCancelled {
                        $0.state = .failed(WorkPresentation.describe(error))
                    }
                }
            }
        }
    }

    /// A failed precondition can mean retention removed this image after the
    /// list loaded, or that a kill switch disabled the RPC. Refresh the list
    /// and only show the removed state when the row actually has a tombstone.
    private func refreshRemovedState(_ startGeneration: UInt64, originalError: RPCError) async {
        let refreshed = try? await board.loadWorkItemScreenshots(workItemID: screenshot.workItemID)
        let reclaimedAt = refreshed?.screenshots
            .first(where: { $0.id == screenshot.id })?
            .reclaimedAt
        apply(startGeneration) {
            guard !Task.isCancelled else { return }
            if let reclaimedAt {
                $0.state = .removed(reclaimedAt)
            } else {
                $0.state = .failed(WorkPresentation.describe(originalError))
            }
        }
    }

    /// Cancels the in-flight fetch and returns it so tests can wait until it
    /// actually finishes. Superseded tasks must not clear a replacement handle.
    @discardableResult
    func cancel() -> Task<Void, Never>? {
        generation += 1
        let previous = task
        previous?.cancel()
        task = nil
        if case .loaded = state {
            state = .idle
        }
        return previous
    }

    func retry() {
        cancel()
        start()
    }

    private func apply(_ startGeneration: UInt64, _ body: (WorkScreenshotImageModel) -> Void) {
        guard generation == startGeneration else { return }
        body(self)
    }
}