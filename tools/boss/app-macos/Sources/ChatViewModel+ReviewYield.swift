import Foundation

extension ChatViewModel {
    func requestReviewYield(since: Int64, until: Int64, experiment: String?) {
        guard isConnected else { return }
        let requestId = engine.sendGetReviewYield(since: since, until: until, experiment: experiment)
        guard let generation = reviewYield.beginRequest(requestId: requestId) else { return }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            _ = self?.reviewYield.failOnTimeout(generation: generation)
        }
    }

    func requestFindingRejections(since: Int64, until: Int64, product: String?) {
        guard isConnected else { return }
        let requestId = engine.sendGetFindingRejections(since: since, until: until, product: product)
        guard let generation = findingRejections.beginRequest(requestId: requestId, clearingReport: true) else { return }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 45_000_000_000)
            _ = self?.findingRejections.failOnTimeout(generation: generation)
        }
    }
}
