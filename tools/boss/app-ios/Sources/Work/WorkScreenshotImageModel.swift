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
        task = Task { [weak self] in
            guard let self else { return }
            defer { self.task = nil }
            do {
                let data = try await board.loadScreenshotData(for: screenshot)
                try Task.checkCancellation()
                state = .loaded(data)
            } catch is CancellationError {
            } catch let error as RPCError where error.code == .unavailable {
                if !Task.isCancelled { state = .offline }
            } catch {
                if !Task.isCancelled {
                    state = .failed(WorkPresentation.describe(error))
                }
            }
        }
    }

    func cancel() {
        task?.cancel()
        task = nil
        if case .loaded = state {
            state = .idle
        }
    }

    func retry() {
        cancel()
        start()
    }
}