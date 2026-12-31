import Combine
import Foundation
import SwiftUI

/// The slice of `ChatViewModel` the Feature Flags page renders. The page
/// observes this store instead of the whole model, so unrelated board, worker
/// and chat publishes do not re-evaluate every flag row. Updates are held
/// while the hosting window is not visible and delivered once when it returns.
@MainActor
final class FeatureFlagsStore: ObservableObject {
    let chatModel: ChatViewModel
    private var subscriptions: Set<AnyCancellable> = []
    private var isVisible = true
    private var pending = false

    init(model: ChatViewModel) {
        self.chatModel = model
        observe(model.$featureFlags)
        observe(model.$featureFlagExperiments)
        observe(model.$flagCleanupResponses)
        observe(model.$flagCleanupErrors)
        observe(model.$flagCleanupFiledNotice)
        observe(model.$engineSettings)
    }

    private func observe<Value: Equatable>(_ publisher: Published<Value>.Publisher) {
        publisher
            .removeDuplicates()
            .dropFirst()
            .sink { [weak self] _ in self?.flagStateChanged() }
            .store(in: &subscriptions)
    }

    private func flagStateChanged() {
        if isVisible {
            objectWillChange.send()
        } else {
            pending = true
        }
    }

    func setWindowVisible(_ visible: Bool) {
        guard visible != isVisible else { return }
        isVisible = visible
        guard visible else { return }
        let deliver = pending
        pending = false
        if deliver { objectWillChange.send() }
    }

    var featureFlags: [FeatureFlag] { chatModel.featureFlags }
    var featureFlagExperiments: [ExperimentListEntry] { chatModel.featureFlagExperiments }
    var flagCleanupResponses: [String: FlagCleanupPreview] { chatModel.flagCleanupResponses }
    var flagCleanupErrors: [String: String] { chatModel.flagCleanupErrors }
    var flagCleanupFiledNotice: FlagCleanupPreview? { chatModel.flagCleanupFiledNotice }
    var isFlagCleanupEnabled: Bool { chatModel.isFlagCleanupEnabled }

    func refreshFeatureFlags() {
        chatModel.refreshFeatureFlags()
    }

    func setFeatureFlag(name: String, enabled: Bool) {
        chatModel.setFeatureFlag(name: name, enabled: enabled)
    }

    func setExperimentState(name: String, state: String) {
        chatModel.setExperimentState(name: name, state: state)
    }

    func requestFlagCleanup(name: String, keepEnabled: Bool? = nil, appLocalEnabled: Bool? = nil) -> String? {
        chatModel.requestFlagCleanup(name: name, keepEnabled: keepEnabled, appLocalEnabled: appLocalEnabled)
    }

    func openFiledFlagCleanupTask() {
        chatModel.openFiledFlagCleanupTask()
    }

    func clearFiledFlagCleanupNotice() {
        chatModel.flagCleanupFiledNotice = nil
    }

    @discardableResult
    func revealWorkCard(_ taskID: String, productID: String) -> RevealCardResult {
        chatModel.revealWorkCard(taskID, productID: productID)
    }
}

/// Diagnostic counter for hosted tests that assert row bodies are not
/// evaluated by unrelated updates or while the window is hidden.
@MainActor
enum FeatureFlagsPageDiagnostics {
    private(set) static var rowEvaluations = 0
    static func reset() { rowEvaluations = 0 }
    static func recordRowEvaluation() { rowEvaluations += 1 }
}
