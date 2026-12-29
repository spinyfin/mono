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
            } catch {
                apply(startGeneration) {
                    if !Task.isCancelled {
                        $0.state = .failed(WorkPresentation.describe(error))
                    }
                }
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