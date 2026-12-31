import Combine
import Foundation
import SwiftUI

/// The slice of `ChatViewModel` the Feature Flags page renders. The page
/// observes this store instead of the whole model, so unrelated board, worker
/// and chat publishes do not re-evaluate every flag row. Updates are held
/// while the hosting window is not visible and delivered once when it returns.
///
/// One shared `now` drives duration labels. It ticks every minute while the
/// window is visible and on calendar-day change, so rows do not each install
/// a TimelineView.
@MainActor
final class FeatureFlagsStore: ObservableObject {
    let chatModel: ChatViewModel
    /// Instant duration labels format against. Tests that pass a page-level
    /// `referenceDate` still win; production rows read this value.
    @Published private(set) var now: Date
    private var subscriptions: Set<AnyCancellable> = []
    private var isVisible = true
    private var pending = false
    private var clockTimer: Timer?
    private var dayChangeToken: NSObjectProtocol?
    private let clockEnabled: Bool

    init(model: ChatViewModel, now: Date = Date(), clockEnabled: Bool = true) {
        self.chatModel = model
        self.now = now
        self.clockEnabled = clockEnabled
        observe(model.$featureFlags)
        observe(model.$featureFlagExperiments)
        observe(model.$flagCleanupResponses)
        observe(model.$flagCleanupErrors)
        observe(model.$flagCleanupFiledNotice)
        model.$engineSettings
            .map { settings in
                settings.first { $0.key == "coordinator.direct_developer_mode" }?.enabled == true
            }
            .removeDuplicates()
            .dropFirst()
            .sink { [weak self] _ in self?.flagStateChanged() }
            .store(in: &subscriptions)
        if clockEnabled {
            startClock()
        }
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
        if visible {
            if clockEnabled {
                now = Date()
                startClock()
            }
            pending = false
            objectWillChange.send()
        } else {
            stopClock()
        }
    }

    /// Hosted tests that drive the production (`referenceDate == nil`) path
    /// advance the shared clock without installing per-row TimelineViews.
    func setNowForTesting(_ date: Date) {
        now = date
        if isVisible { objectWillChange.send() }
    }

    private func startClock() {
        guard clockTimer == nil else { return }
        clockTimer = Timer.scheduledTimer(withTimeInterval: 60, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.tickClock() }
        }
        if let clockTimer {
            RunLoop.main.add(clockTimer, forMode: .common)
        }
        if dayChangeToken == nil {
            dayChangeToken = NotificationCenter.default.addObserver(
                forName: .NSCalendarDayChanged,
                object: nil,
                queue: .main
            ) { [weak self] _ in
                Task { @MainActor in self?.tickClock() }
            }
        }
    }

    private func stopClock() {
        clockTimer?.invalidate()
        clockTimer = nil
        if let dayChangeToken {
            NotificationCenter.default.removeObserver(dayChangeToken)
            self.dayChangeToken = nil
        }
    }

    private func tickClock() {
        guard isVisible else { return }
        now = Date()
        objectWillChange.send()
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

/// Diagnostic counters for hosted tests that assert row bodies, duration
/// labels and tooltips are not evaluated by unrelated updates or while the
/// window is hidden, and that production rows do not install a clock.
@MainActor
enum FeatureFlagsPageDiagnostics {
    private(set) static var rowEvaluations = 0
    private(set) static var durationLabelEvaluations = 0
    private(set) static var tooltipEvaluations = 0
    private(set) static var perRowClockInstalls = 0

    static func reset() {
        rowEvaluations = 0
        durationLabelEvaluations = 0
        tooltipEvaluations = 0
        perRowClockInstalls = 0
    }

    static func recordRowEvaluation() { rowEvaluations += 1 }
    static func recordDurationLabelEvaluation() { durationLabelEvaluations += 1 }
    static func recordTooltipEvaluation() { tooltipEvaluations += 1 }
    static func recordPerRowClockInstall() { perRowClockInstalls += 1 }
}
