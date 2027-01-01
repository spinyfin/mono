import AppKit
import Combine
import SwiftUI

enum TokenUsageRangePreset: String, CaseIterable, Identifiable {
    case h24, d7, d30, d90, all, custom
    var id: String { rawValue }
    var title: String {
        switch self {
        case .h24: return "24h"
        case .d7: return "7d"
        case .d30: return "30d"
        case .d90: return "90d"
        case .all: return "All"
        case .custom: return "Custom"
        }
    }

    /// Inclusive `[since, until]` the rows, series and drill-down queries use.
    func queryInterval(now: Date, customSince: Date, customUntil: Date) -> (since: Date, until: Date) {
        switch self {
        case .h24: return (now.addingTimeInterval(-86_400), now)
        case .d7: return (now.addingTimeInterval(-7 * 86_400), now)
        case .d30: return (now.addingTimeInterval(-30 * 86_400), now)
        case .d90: return (now.addingTimeInterval(-90 * 86_400), now)
        case .all: return (Date(timeIntervalSince1970: 0), now)
        case .custom: return (customSince, customUntil)
        }
    }
}

enum TokenUsageTab: String, CaseIterable, Identifiable {
    case breakdown
    case byStage
    case waste
    case topRuns
    case overTime
    case experiments
    case reviewYield
    case routing
    case capacity

    var id: String { rawValue }
    var title: String {
        switch self {
        case .breakdown: return "Breakdown"
        case .byStage: return "By stage"
        case .waste: return "Waste"
        case .topRuns: return "Top runs"
        case .overTime: return "Over time"
        case .experiments: return "Experiments"
        case .reviewYield: return "Review yield"
        case .routing: return "Routing"
        case .capacity: return "Capacity"
        }
    }

    /// Both tabs render the stage breakdown reply.
    var usesStageBreakdown: Bool { self == .byStage || self == .waste }
}

/// The Estimated USD toggle is shared between this window and the work-item
/// cost section, so one switch governs every estimate the app shows.
enum TokenUsageEstimatePreference {
    static let key = "boss.tokenUsage.estimateUsd"
}

enum TokenUsageCaptureScene: String, Equatable, Sendable {
    case tree
    case grouped
    case endReason = "end-reason"
    case captureBoundary = "capture-boundary"
    case inspector
    case toolCounts = "tool-counts"
    case toolBytes = "tool-bytes"
    case toolTime = "tool-time"
    case toolInspector = "tool-inspector"
    case toolUnknown = "tool-unknown"
    /// Breakdown grouped by experiment arm for historical `batched_search` arms.
    case byArm = "by-arm"
    /// Breakdown grouped by experiment arm, then pipeline stage.
    case armThenStage = "arm-then-stage"
    /// Toolbar with the experiment picker hidden (empty observed-experiments list).
    case noExperiments = "no-experiments"
    /// Over time tab, ungrouped, every card including estimated USD.
    case overTime = "over-time"
    /// Over time tab grouped by driver, normalized per active hour.
    case overTimeGrouped = "over-time-grouped"
    /// Over time tab grouped by execution kind, showing Coordinator alongside worker kinds.
    case overTimeByKind = "over-time-by-kind"
    /// Over time tab grouped by experiment arm for historical `batched_search` arms, normalized per run.
    case overTimeByArm = "over-time-by-arm"
    /// Over time tab over all history, showing the shaded pre-capture region.
    case overTimeAll = "over-time-all"
    /// Over time tab with the pointer readout on the normalized card.
    case overTimeHover = "over-time-hover"
    /// Fixture Over time tab grouped by driver, with `agy-3p` as its own
    /// series and the USD hover showing the subscription note.
    case overTimeAgy3p = "over-time-agy-3p"
    /// Experiments tab comparing historical `batched_search` Treatment vs Control.
    case experiments = "experiments"
    /// Cold Experiments tab selecting the first entry returned by the engine registry.
    case experimentsRegistry = "experiments-registry"
    /// Experiments tab comparing historical `batched_search` with per-first-driver split open.
    case experimentsPerDriver = "experiments-per-driver"
    /// Experiments tab showing the Sol vs Astra Codex comparison adapter.
    case experimentsSol = "experiments-sol"
    /// Experiments tab with a fixture snapshot of mixed better/worse deltas.
    case experimentsDeltaColors = "experiments-delta-colors"
    /// Experiments tab before the first comparison has arrived (loading state, no snapshot).
    case experimentsLoading = "experiments-loading"
    /// Top runs tab with the first row selected and its run inspector open.
    case topRuns = "top-runs"
    /// By stage tab with a fixture report: every stage, grouped, collapsed.
    case byStage = "by-stage"
    /// By stage tab for a window with no measured runs.
    case byStageEmpty = "by-stage-empty"
    /// By stage tab with unmeasured and credit-billed runs excluded.
    case byStagePartial = "by-stage-partial"
    /// By stage tab with the per-driver split of the largest stages expanded.
    case byStageDrivers = "by-stage-drivers"
    /// By stage tab for a window where no run was measured.
    case byStageUnmeasured = "by-stage-unmeasured"
    /// By stage tab for a range that starts before token capture, every driver shown.
    case byStageEarly = "by-stage-early"
    /// Waste tab with a fixture report, every category collapsed.
    case waste
    /// Waste tab for a window with no runs.
    case wasteEmpty = "waste-empty"
    /// Waste tab with the failed-executions category expanded to its top cards.
    case wasteExpanded = "waste-expanded"
    /// Breakdown with a credit-billed Kiro run selected so credits show in
    /// the table, inspector and estimated-dollar cell.
    case creditRow = "credit-row"
    /// The work-item cost section on its own, for the item named by
    /// `--capture-work-item-id`.
    case workItemCost = "work-item-cost"
    /// Breakdown duration detail with mixed drivers, sleep uncertainty and a long duration.
    case duration
    /// Breakdown duration detail with partial coverage.
    case durationPartial = "duration-partial"
    /// Breakdown duration detail when the engine omitted duration entirely.
    case durationUnavailable = "duration-unavailable"
    /// Breakdown duration detail with a present report and no measured samples.
    case durationEmpty = "duration-empty"
    /// Experiments tab with actual-driver duration, guardrails and deltas.
    case experimentsDuration = "experiments-duration"
    /// Experiments duration card while outcomes are still loading.
    case experimentsDurationLoading = "experiments-duration-loading"
    /// Experiments duration card after the outcomes request failed.
    case experimentsDurationFailed = "experiments-duration-failed"
    /// Experiments tab when an older engine omitted execution durations.
    case experimentsDurationUnavailable = "experiments-duration-unavailable"
    /// Routing tab with a populated decision list.
    case routing
    /// Routing tab with no decisions.
    case routingEmpty = "routing-empty"
    /// Routing tab after the list request failed.
    case routingError = "routing-error"
    /// Routing tab with the first row expanded.
    case routingExpanded = "routing-expanded"
    /// Capacity tab with a populated router-state report.
    case capacity
    /// Capacity tab before the first router-state reply.
    case capacityEmpty = "capacity-empty"
    /// Capacity tab after the router-state request failed.
    case capacityError = "capacity-error"

    var isOverTime: Bool {
        switch self {
        case .overTime, .overTimeGrouped, .overTimeByKind, .overTimeByArm, .overTimeAll, .overTimeHover, .overTimeAgy3p: return true
        default: return false
        }
    }

    var isByStage: Bool {
        switch self {
        case .byStage, .byStageEmpty, .byStagePartial, .byStageDrivers, .byStageUnmeasured, .byStageEarly:
            return true
        default: return false
        }
    }

    /// Stages whose per-driver split starts expanded in the capture.
    var byStageExpandedStages: Set<String> {
        switch self {
        case .byStageDrivers: return ["filed_work", "review_finding_revision", "pre_merge_review"]
        case .byStageEarly: return ["filed_work"]
        default: return []
        }
    }

    var isWaste: Bool {
        self == .waste || self == .wasteEmpty || self == .wasteExpanded
    }

    var wasteExpandedCategories: Set<String> {
        self == .wasteExpanded ? ["failed_executions"] : []
    }

    var isDurationFixture: Bool {
        switch self {
        case .duration, .durationPartial, .durationUnavailable, .durationEmpty: return true
        default: return false
        }
    }

    var isExperiments: Bool {
        switch self {
        case .experiments, .experimentsPerDriver, .experimentsSol, .experimentsDeltaColors, .experimentsRegistry, .experimentsLoading, .experimentsDuration, .experimentsDurationLoading, .experimentsDurationFailed, .experimentsDurationUnavailable: return true
        default: return false
        }
    }

    var isRouting: Bool {
        switch self {
        case .routing, .routingEmpty, .routingError, .routingExpanded: return true
        default: return false
        }
    }

    var isCapacity: Bool {
        switch self {
        case .capacity, .capacityEmpty, .capacityError: return true
        default: return false
        }
    }

    var initialTab: TokenUsageTab {
        if isOverTime { return .overTime }
        if isExperiments { return .experiments }
        if self == .topRuns { return .topRuns }
        if isByStage { return .byStage }
        if isWaste { return .waste }
        if isRouting { return .routing }
        if isCapacity { return .capacity }
        return .breakdown
    }
}

/// Window → Token Usage. Thin client of `get_token_usage_rows`: the engine
/// owns every total, and this view only lays out, filters and formats.
struct TokenUsageWindow: View {
    @StateObject private var store: TokenUsageWindowStore
    private var chatModel: ChatViewModel { store.model }
    @State private var comparisonMemo: ExperimentComparisonMemo
    @AppStorage("boss.tokenUsage.visible", store: BossDefaults.store) private var isOpen = false

    @State private var toolColumns: TokenUsageColumnSet = .tokens
    @State private var tab: TokenUsageTab
    @State private var range: TokenUsageRangePreset
    @State private var customSince: Date
    @State private var customUntil: Date
    @State private var groupPrimary: UsageDimension?
    @State private var groupSecondary: UsageDimension?
    @State private var reviewProduct: String?
    @State private var selectedExperiment: String?
    @State private var selectedComparisonTarget: ExperimentComparisonTarget?
    @State private var requestedExperimentUsageKey: String?
    @State private var reachedStageOnly = false
    /// The Experiments tab reads an experiment over its whole life unless told
    /// to follow the window's range.
    @State private var experimentPeriod: ExperimentPeriod = .wholeLife
    @State private var selectedExperimentDriver: String? = nil
    @State private var preserveFiltersOnNextExperimentChange = false
    @State private var rollUpRevisions: Bool
    @AppStorage(TokenUsageEstimatePreference.key, store: BossDefaults.store) private var storedEstimateUsd = false
    /// Capture scenes use a fixed estimate setting, independent of the
    /// saved preference.
    @State private var captureEstimateUsd: Bool
    /// A work item the window was asked to show (from a work-item cost
    /// section), held until the breakdown that contains it arrives.
    @State private var pendingFocus: TokenUsageFocusRequest?
    /// Query last sent for rows, and the generation that sent it, so a jump
    /// settles only against the reply for that query — never a leftover
    /// filtered all-history tree.
    @State private var lastIssuedRowsQuery: TokenUsageQuery?
    @State private var lastIssuedRowsGeneration: UInt64 = 0
    @State private var lastAcceptedRowsGeneration: UInt64 = 0
    /// Set when the jump's matching report is truncated and the item is absent.
    @State private var focusMissedBecauseTruncated = false
    @State private var selectedFilterValues: [UsageDimension: Set<String>] = [:]
    @State private var selection: Set<TokenUsageTableNode.ID> = []
    @State private var sortOrder: [KeyPathComparator<TokenUsageTableNode>] = [
        KeyPathComparator(\.sortName, order: .forward),
    ]
    @State private var roots: [TokenUsageTableNode] = []
    @State private var debounceTask: Task<Void, Never>?
    @State private var hasAppeared = false
    /// Series inputs last sent, so a change that cannot alter the series
    /// (such as the revision roll-up) neither re-requests it nor drops its
    /// in-flight reply.
    @State private var lastSeriesFingerprint = ""
    /// Set whenever an in-flight series request is invalidated, so toggling an
    /// input and back within the debounce window still re-issues the request
    /// instead of leaving the spinner stuck.
    @State private var seriesInvalidated = false
    @State private var lastExperimentsFingerprint = ""
    @State private var experimentsInvalidated = false
    @State private var windowVisible = true
    @State private var refreshGate = TokenUsageRefreshGate()
    @State private var refreshTask: Task<Void, Never>?
    @State private var routingDriver: String?
    @State private var routingClass: String?
    @State private var routingBasis: String?
    @State private var routingMode: String?

    private let captureScene: TokenUsageCaptureScene?
    private let staleClockPeriod: TimeInterval
    private let pollTimer = Timer.publish(every: 60, on: .main, in: .common).autoconnect()

    init(
        chatModel: ChatViewModel,
        captureScene: TokenUsageCaptureScene? = nil,
        comparisonMemo: ExperimentComparisonMemo = ExperimentComparisonMemo(),
        staleClockPeriod: TimeInterval = 15
    ) {
        _store = StateObject(wrappedValue: TokenUsageWindowStore(model: chatModel))
        _comparisonMemo = State(initialValue: comparisonMemo)
        self.captureScene = captureScene
        self.staleClockPeriod = staleClockPeriod
        switch captureScene {
        case .toolCounts, .toolInspector, .toolUnknown: _toolColumns = State(initialValue: .toolCounts)
        case .toolBytes: _toolColumns = State(initialValue: .toolBytes)
        case .toolTime: _toolColumns = State(initialValue: .toolTime)
        default: break
        }
        let now = Date()
        if captureScene == .noExperiments {
            // Window covering only the pre-capture seed row (1784000000), before
            // any run recorded experiment_arms, so observed_experiments is empty.
            _customSince = State(initialValue: Date(timeIntervalSince1970: 1_783_900_000))
            _customUntil = State(initialValue: Date(timeIntervalSince1970: 1_784_100_000))
        } else {
            _customUntil = State(initialValue: now)
            _customSince = State(initialValue: now.addingTimeInterval(-7 * 86_400))
        }
        _tab = State(initialValue: captureScene?.initialTab ?? .breakdown)
        switch captureScene {
        case .captureBoundary, .overTimeAll:
            _range = State(initialValue: .all)
        case .overTime, .overTimeGrouped, .overTimeByKind, .overTimeByArm, .overTimeHover:
            _range = State(initialValue: .d30)
        case .experiments, .experimentsPerDriver, .experimentsSol, .experimentsDeltaColors, .experimentsRegistry:
            _range = State(initialValue: .d90)
        case .noExperiments:
            _range = State(initialValue: .custom)
        default:
            _range = State(initialValue: .d7)
        }
        switch captureScene {
        case .toolCounts, .toolBytes, .toolTime:
            _groupPrimary = State(initialValue: .driver)
            _groupSecondary = State(initialValue: nil)
            _selectedExperiment = State(initialValue: nil)
            _selectedComparisonTarget = State(initialValue: nil)
        case .grouped:
            _groupPrimary = State(initialValue: .driver)
            _groupSecondary = State(initialValue: .model)
            _selectedExperiment = State(initialValue: nil)
            _selectedComparisonTarget = State(initialValue: nil)
        case .creditRow:
            _groupPrimary = State(initialValue: .driver)
            _groupSecondary = State(initialValue: nil)
            _selectedExperiment = State(initialValue: nil)
            _selectedComparisonTarget = State(initialValue: nil)
        case .endReason:
            _groupPrimary = State(initialValue: .endReason)
            _groupSecondary = State(initialValue: nil)
            _selectedExperiment = State(initialValue: nil)
            _selectedComparisonTarget = State(initialValue: nil)
        case .overTimeGrouped:
            _groupPrimary = State(initialValue: .driver)
            _groupSecondary = State(initialValue: nil)
            _selectedExperiment = State(initialValue: nil)
            _selectedComparisonTarget = State(initialValue: nil)
        case .overTimeByKind:
            _groupPrimary = State(initialValue: .executionKind)
            _groupSecondary = State(initialValue: nil)
            _selectedExperiment = State(initialValue: nil)
            _selectedComparisonTarget = State(initialValue: nil)
        case .overTimeByArm:
            _groupPrimary = State(initialValue: .experimentArm)
            _groupSecondary = State(initialValue: nil)
            _selectedExperiment = State(initialValue: "batched_search")
            _selectedComparisonTarget = State(initialValue: .experiment("batched_search"))
        case .byArm:
            _groupPrimary = State(initialValue: .experimentArm)
            _groupSecondary = State(initialValue: nil)
            _selectedExperiment = State(initialValue: "batched_search")
            _selectedComparisonTarget = State(initialValue: .experiment("batched_search"))
        case .armThenStage:
            _groupPrimary = State(initialValue: .experimentArm)
            _groupSecondary = State(initialValue: .pipelineStage)
            _selectedExperiment = State(initialValue: "batched_search")
            _selectedComparisonTarget = State(initialValue: .experiment("batched_search"))
        case .experiments, .experimentsPerDriver:
            _groupPrimary = State(initialValue: nil)
            _groupSecondary = State(initialValue: nil)
            _selectedExperiment = State(initialValue: "batched_search")
            _selectedComparisonTarget = State(initialValue: .experiment("batched_search"))
        case .experimentsSol:
            _groupPrimary = State(initialValue: nil)
            _groupSecondary = State(initialValue: nil)
            _selectedExperiment = State(initialValue: nil)
            _selectedComparisonTarget = State(initialValue: .sol)
        default:
            _groupPrimary = State(initialValue: nil)
            _groupSecondary = State(initialValue: nil)
            _selectedExperiment = State(initialValue: nil)
            _selectedComparisonTarget = State(initialValue: nil)
        }
        _rollUpRevisions = State(initialValue: true)
        _captureEstimateUsd = State(initialValue: captureScene == .inspector || captureScene == .overTime || captureScene == .topRuns || captureScene == .creditRow || captureScene?.isByStage == true || captureScene?.isWaste == true)
        if captureScene == .creditRow {
            _sortOrder = State(initialValue: [KeyPathComparator(\.sortCredits, order: .reverse)])
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            toolbar
            Divider()
            switch tab {
            case .breakdown:
                breakdownContent
            case .byStage:
                byStageContent
            case .waste:
                wasteContent
            case .topRuns:
                topRunsContent
            case .overTime:
                overTimeContent
            case .experiments:
                experimentsContent
            case .reviewYield:
                reviewYieldContent
            case .routing:
                routingContent
            case .capacity:
                capacityContent
            }
        }
        .frame(minWidth: 900, minHeight: 520)
        .onAppear {
            isOpen = true
            hasAppeared = true
            applyFocusRequest()
            // Rows fetched by an earlier opening are not re-read.
            chatModel.invalidatePendingTokenUsage()
            chatModel.setTokenUsageWindowVisible(true)
            requestAll()
        }
        .onChange(of: chatModel.tokenUsageFocus) { _, _ in
            applyFocusRequest()
        }
        .onDisappear {
            isOpen = false
            chatModel.setTokenUsageWindowVisible(false)
            debounceTask?.cancel()
            refreshTask?.cancel()
        }
        .onReceive(pollTimer) { _ in
            // An engine that pages also says when usage changes, so only one
            // that sends every row is polled. Review outcomes land without a
            // usage change, so their tab polls either way.
            guard isOpen, chatModel.isConnected, windowVisible else { return }
            if chatModel.tokenUsage.report?.listing == nil {
                requestAll()
            } else if tab == .reviewYield {
                requestReviews()
            } else if tab == .routing {
                requestRouteDecisions()
            } else if tab == .capacity {
                requestRouterState()
            }
        }
        .onChange(of: chatModel.tokenUsage.invalidations) { _, _ in
            refreshGate.invalidated()
            scheduleInvalidationRefresh()
        }
        .onChange(of: chatModel.tokenUsage.loading) { _, loading in
            if !loading { scheduleInvalidationRefresh() }
        }
        .onChange(of: chatModel.tokenUsage.failures) { _, _ in
            refreshGate.failed(now: Date())
            scheduleInvalidationRefresh()
        }
        .onChange(of: selection) { _, _ in
            chatModel.tokenUsage.paging.focus(focusedWorkItemId)
        }
        .onChange(of: chatModel.tokenUsage.paging.revision) { _, _ in
            rebuildTree(from: chatModel.tokenUsage.report)
            applyCaptureSelection()
        }
        .background(
            WindowVisibilityProbe { visible in
                windowVisible = visible
                store.setWindowVisible(visible)
                chatModel.setTokenUsageWindowVisible(visible)
                scheduleInvalidationRefresh()
            }
            .frame(width: 0, height: 0)
            .allowsHitTesting(false)
        )
        .onChange(of: chatModel.isConnected) { _, connected in
            guard connected, isOpen else { return }
            guard windowVisible else {
                refreshGate.invalidated()
                return
            }
            requestAll()
        }
        .onChange(of: tab) { _, newTab in
            // The series and experiment-outcomes scans are requested lazily so
            // the Breakdown tab never pays for them.
            if newTab == .overTime { requestSeries() }
            if newTab == .topRuns { requestTopRuns() }
            if newTab.usesStageBreakdown { requestStageBreakdown() }
            if newTab == .reviewYield { requestReviews() }
            if newTab == .experiments {
                if selectedComparisonTarget == nil, let selectedExperiment {
                    selectedComparisonTarget = .experiment(selectedExperiment)
                }
                requestExperimentComparison()
            }
            if newTab == .routing { requestRouteDecisions() }
            if newTab == .capacity { requestRouterState() }
        }
        .onChange(of: routingFingerprint) { _, _ in
            guard hasAppeared, tab == .routing else { return }
            requestRouteDecisions()
        }
        .onChange(of: queryFingerprint) { _, _ in
            focusMissedBecauseTruncated = false
            guard hasAppeared else { return }
            debounceRefresh()
        }
        .onChange(of: reviewProduct) { _, _ in
            chatModel.findingRejections.invalidatePending(clearingReport: true)
            guard hasAppeared, tab == .reviewYield else { return }
            let query = makeQuery()
            chatModel.requestFindingRejections(since: query.sinceEpochS, until: query.untilEpochS, product: reviewProduct)
        }
        .onChange(of: selectedComparisonTarget) { _, newTarget in
            selectedExperimentDriver = nil
            if newTarget == .sol || primaryStageForTarget(newTarget) == nil {
                reachedStageOnly = false
            }
            guard hasAppeared, tab == .experiments else { return }
            requestExperimentComparison()
        }
        .onChange(of: experimentPeriod) { _, _ in
            guard hasAppeared, tab == .experiments else { return }
            requestExperimentComparison()
        }
        .onChange(of: reachedStageOnly) { _, _ in
            guard hasAppeared, tab == .experiments else { return }
            requestExperimentComparison()
        }
        .onChange(of: selectedExperimentDriver) { _, _ in
            guard hasAppeared, tab == .experiments else { return }
            requestExperimentComparison()
        }
        .onChange(of: selectedExperiment) { _, newValue in
            selectedComparisonTarget = ExperimentNavigation.comparisonTarget(afterSelecting: newValue, current: selectedComparisonTarget)
            if preserveFiltersOnNextExperimentChange {
                preserveFiltersOnNextExperimentChange = false
            } else {
                selectedFilterValues = TokenUsageTree.filtersAfterExperimentChange(selectedFilterValues)
            }
        }
        .onChange(of: chatModel.tokenUsageSeries.report) { _, report in
            // The Over time picker lists the series reply's experiments, so a
            // selection that reply no longer observes resets like Breakdown's.
            guard tab == .overTime, let report else { return }
            let reconciled = TokenUsageTree.reconciledExperiment(
                selected: selectedExperiment,
                observed: report.observedExperiments
            )
            if reconciled != selectedExperiment {
                selectedExperiment = reconciled
            }
        }
        .onChange(of: chatModel.tokenUsage.report) { _, report in
            rebuildTree(from: report)
            if chatModel.tokenUsage.generation == lastIssuedRowsGeneration {
                lastAcceptedRowsGeneration = lastIssuedRowsGeneration
            }
            applyCaptureSelection()
            applyPendingFocus(report)
            if tab == .breakdown, let report {
                let reconciled = TokenUsageTree.reconciledExperiment(
                    selected: selectedExperiment,
                    observed: report.observedExperiments
                )
                if reconciled != selectedExperiment {
                    selectedExperiment = reconciled
                }
            }
        }
        .onChange(of: chatModel.experimentRegistry.entries) { _, entries in
            guard tab == .experiments, selectedComparisonTarget == nil, let entries else { return }
            let options = ExperimentComparisonBuilder.pickerOptions(
                registered: entries,
                finished: chatModel.experimentRegistry.finished,
                observed: toolbarExperiments
            )
            if let first = options.first?.target {
                selectedComparisonTarget = first
                if let key = first.experimentKey {
                    selectedExperiment = key
                }
            }
        }
        .onChange(of: sortOrder) { _, _ in
            roots = TokenUsageTree.sort(roots, by: sortOrder)
            // The engine picked which rows each page holds by the old order.
            guard chatModel.tokenUsage.report?.listing != nil else { return }
            chatModel.invalidatePendingTokenUsage()
            resortRows()
        }
        .background(TokenUsageOutlineExpander(expand: captureScene == .tree || captureScene == .inspector || captureScene == .endReason || captureScene == .byArm || captureScene == .armThenStage))
    }

    @ViewBuilder
    private var breakdownContent: some View {
        if let message = chatModel.tokenUsage.error {
            inlineBanner(message) { chatModel.tokenUsage.error = nil }
        }
        if TokenUsageTree.mixesInputConventions(roots) {
            mixedConventionNote
        }
        if chatModel.tokenUsage.report != nil {
            TokenUsageDurationDetailView(
                report: chatModel.tokenUsage.report?.duration
            )
        }
        if toolColumns != .tokens {
            Text("Groups, tasks and executions show averages over recorded runs; run rows show totals. Unknown means no measurement. ≈ marks approximate shell classification.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .padding(.horizontal, 14)
                .padding(.vertical, 4)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        HSplitView {
            table
                .opacity(chatModel.tokenUsage.error != nil && chatModel.tokenUsage.report != nil ? 0.55 : 1)
            if let node = selectedNode {
                TokenUsageInspector(node: node, spansCaptureBoundary: spansCaptureBoundary) {
                    revealOnBoard(node)
                }
                .frame(minWidth: 280, idealWidth: 320, maxWidth: 420)
            }
        }
        Divider()
        footer
    }

    @ViewBuilder
    private var overTimeContent: some View {
        if let message = chatModel.tokenUsageSeries.error {
            inlineBanner(message) { chatModel.tokenUsageSeries.error = nil }
        }
        TokenUsageOverTimeView(
            report: chatModel.tokenUsageSeries.report,
            loading: chatModel.tokenUsageSeries.loading,
            estimateUsd: estimateUsd,
            connected: chatModel.isConnected,
            requestedGroupBy: groupPrimary,
            initial: overTimeInitial
        )
        .opacity(chatModel.tokenUsageSeries.error != nil && chatModel.tokenUsageSeries.report != nil ? 0.55 : 1)
    }

    @ViewBuilder
    private var wasteContent: some View {
        if let message = chatModel.tokenUsageStageBreakdown.error {
            inlineBanner(message) { chatModel.tokenUsageStageBreakdown.error = nil }
        }
        TokenUsageWasteView(
            report: chatModel.tokenUsageStageBreakdown.report,
            loading: chatModel.tokenUsageStageBreakdown.loading,
            estimateUsd: estimateUsd,
            connected: chatModel.isConnected,
            initiallyExpanded: captureScene?.wasteExpandedCategories ?? [],
            openCard: { taskId, productId in
                _ = chatModel.revealWorkCard(taskId, productID: productId)
            }
        )
        .opacity(chatModel.tokenUsageStageBreakdown.error != nil && chatModel.tokenUsageStageBreakdown.report != nil ? 0.55 : 1)
    }

    @ViewBuilder
    private var byStageContent: some View {
        if let message = chatModel.tokenUsageStageBreakdown.error {
            inlineBanner(message) { chatModel.tokenUsageStageBreakdown.error = nil }
        }
        TokenUsageByStageView(
            report: chatModel.tokenUsageStageBreakdown.report,
            loading: chatModel.tokenUsageStageBreakdown.loading,
            estimateUsd: estimateUsd,
            connected: chatModel.isConnected,
            initiallyExpanded: captureScene?.byStageExpandedStages ?? []
        )
        .opacity(chatModel.tokenUsageStageBreakdown.error != nil && chatModel.tokenUsageStageBreakdown.report != nil ? 0.55 : 1)
    }

    @ViewBuilder
    private var topRunsContent: some View {
        if let message = chatModel.topRuns.error {
            inlineBanner(message) { chatModel.topRuns.error = nil }
        }
        TokenUsageTopRunsView(
            report: chatModel.topRuns.report,
            loading: chatModel.topRuns.loading,
            estimateUsd: estimateUsd,
            connected: chatModel.isConnected,
            roots: roots + TokenUsageTree.fetchedRunRows(chatModel.tokenUsage.paging),
            spansCaptureBoundary: spansCaptureBoundary,
            selectFirstOnLoad: captureScene == .topRuns,
            onSelectRun: { chatModel.requestTokenUsagePage(.run(runId: $0)) }
        )
        .opacity(chatModel.topRuns.error != nil && chatModel.topRuns.report != nil ? 0.55 : 1)
    }

    @ViewBuilder
    private var experimentsContent: some View {
        if let message = experimentComparisonError {
            inlineBanner(message) {
                let rows = makeQuery()
                let sinceOpt: Int64? = range == .all ? nil : rows.sinceEpochS
                let untilOpt: Int64? = range == .all ? nil : rows.untilEpochS
                chatModel.dismissExperimentComparisonError(sinceEpochS: sinceOpt, untilEpochS: untilOpt)
            }
        }
        let snapshot = comparisonMemo.snapshot(for: experimentComparisonInputs)
        TokenUsageExperimentsView(
            snapshot: snapshot,
            loading: experimentComparisonLoading,
            connected: chatModel.isConnected,
            initialSplitByDriver: captureScene == .experimentsPerDriver,
            onDrillDown: { experiment, arm in
                applyDrillDown(experiment: experiment, arm: arm)
            },
            onJumpToOverTime: { experiment in
                applyJumpToOverTime(experiment: experiment)
            }
        )
        .opacity(experimentComparisonError != nil && snapshot != nil ? 0.55 : 1)
    }

    private var reviewYieldContent: some View {
        TokenUsageReviewView(
            state: chatModel.reviewYield,
            rejections: chatModel.findingRejections,
            connected: chatModel.isConnected,
            product: $reviewProduct,
            products: reviewProducts,
            reveal: { workItem, product in _ = chatModel.revealWorkCard(workItem, productID: product) }
        )
    }

    private var routingContent: some View {
        let decisions = chatModel.routeDecisions.report ?? []
        return TokenUsageRoutingView(
            decisions: decisions,
            loading: chatModel.routeDecisions.loading,
            error: chatModel.routeDecisions.error,
            connected: chatModel.isConnected || chatModel.routeDecisions.report != nil,
            driver: $routingDriver,
            workClass: $routingClass,
            basis: $routingBasis,
            mode: $routingMode,
            expandedIDs: captureScene == .routingExpanded
                ? Set(decisions.prefix(1).map(\.id))
                : []
        )
    }

    private var capacityContent: some View {
        TokenUsageCapacityView(
            report: chatModel.routerState.report,
            loading: chatModel.routerState.loading,
            error: chatModel.routerState.error,
            connected: chatModel.isConnected || chatModel.routerState.report != nil
        )
    }

    private var reviewProducts: [(id: String, name: String)] {
        var names = Dictionary(chatModel.products.map { ($0.id, $0.name) }, uniquingKeysWith: { first, _ in first })
        for product in chatModel.reviewYield.report?.scopeDecisions?.products ?? [] {
            names[product.productId] = product.productName
        }
        for product in chatModel.findingRejections.report?.stats.byProduct ?? [] where names[product.key] == nil {
            names[product.key] = product.key
        }
        return names.map { (id: $0.key, name: $0.value) }.sorted { $0.name < $1.name }
    }

    private var overTimeInitial: TokenUsageOverTimeInitial {
        switch captureScene {
        case .overTimeGrouped:
            return TokenUsageOverTimeInitial(normalizer: .perActiveHour)
        case .overTimeHover:
            return TokenUsageOverTimeInitial(normalizer: .perRun, hover: TokenUsageHover(bucketIndex: 3, card: .normalized))
        default:
            return TokenUsageOverTimeInitial()
        }
    }

    // MARK: - Toolbar

    private var toolbar: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 10) {
                Text("Token Usage")
                    .font(.headline)
                NativeSegmentedPicker(
                    "View",
                    selection: $tab,
                    options: TokenUsageTab.allCases,
                    title: \.title
                )
                .frame(width: 720)
                Spacer(minLength: 0)
            }
            // The view picker takes most of the minimum window width, so the
            // range and the tab's controls sit on their own row.
            HStack(spacing: 10) {
                if tab != .capacity {
                    NativeSegmentedPicker(
                        "Range",
                        selection: $range,
                        options: TokenUsageRangePreset.allCases,
                        title: \.title
                    )
                    .frame(width: 320)
                }
                Spacer()
                if tab == .breakdown {
                    Toggle("Roll up revisions", isOn: $rollUpRevisions)
                        .toggleStyle(.checkbox)
                }
                if tab != .reviewYield && tab != .routing && tab != .capacity {
                    Toggle("Estimated USD", isOn: estimateUsdBinding)
                        .toggleStyle(.checkbox)
                }
                stalePill
                Button(action: requestAll) {
                    Image(systemName: "arrow.clockwise")
                }
                .buttonStyle(.borderless)
                .disabled(!chatModel.isConnected)
                .help(chatModel.isConnected ? "Refresh token usage" : "Waiting for engine connection")
            }
            if tab != .capacity && range == .custom {
                HStack(spacing: 10) {
                    DatePicker("From", selection: $customSince, displayedComponents: [.date, .hourAndMinute])
                        .labelsHidden()
                    Text("–")
                        .foregroundStyle(.secondary)
                    DatePicker("To", selection: $customUntil, displayedComponents: [.date, .hourAndMinute])
                        .labelsHidden()
                }
            }
            if tab.usesStageBreakdown {
                HStack {
                    Text(tab == .waste
                        ? "Token spend that produced nothing, or was spent again, across the whole range. Grouping and filters apply to the other tabs."
                        : "Spend per pipeline stage and driver across the whole range. Grouping and filters apply to the other tabs.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    if chatModel.tokenUsageStageBreakdown.loading {
                        ProgressView()
                            .controlSize(.small)
                    }
                }
            } else if tab == .topRuns {
                HStack {
                    Text("Ranks individual runs across the whole range. Grouping and filters apply to the other tabs.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    if chatModel.topRuns.loading {
                        ProgressView()
                            .controlSize(.small)
                    }
                }
            } else if tab == .reviewYield {
                HStack {
                    experimentPicker
                    Text("Experiment splits apply to yield and Deep criteria. Process metrics use all experiments.")
                        .font(.caption).foregroundStyle(.secondary)
                    Spacer()
                }
            } else if tab == .experiments {
                HStack(spacing: 8) {
                    experimentsTabPicker
                    ExperimentPeriodPicker(selection: $experimentPeriod)
                    if let stage = activeExperimentPrimaryStage {
                        experimentsCohortPicker(stage: stage)
                    }
                    if !availableExperimentDrivers.isEmpty {
                        experimentsDriverPicker
                    }
                    Spacer()
                    if experimentComparisonLoading {
                        ProgressView()
                            .controlSize(.small)
                    }
                }
            } else if tab == .routing {
                HStack {
                    Text("Each row is a stored routing decision. Grouping applies to the other tabs.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    if chatModel.routeDecisions.loading {
                        ProgressView()
                            .controlSize(.small)
                    }
                }
            } else if tab == .capacity {
                HStack {
                    Text("Live router capacity from engine observations; no provider probes. Grouping and range apply to the other tabs.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    if chatModel.routerState.loading {
                        ProgressView()
                            .controlSize(.small)
                    }
                }
            } else {
                HStack(spacing: 8) {
                    groupPicker(
                        "Group by",
                        selection: Binding(
                            get: { groupPrimary },
                            set: { newValue in
                                groupPrimary = newValue
                                if let newValue, newValue == groupSecondary {
                                    groupSecondary = nil
                                }
                            }
                        ),
                        excluding: tab == .breakdown ? groupSecondary : nil
                    )
                    if tab == .breakdown {
                        groupPicker("Then by", selection: $groupSecondary, excluding: groupPrimary)
                            .disabled(groupPrimary == nil)
                    }
                    if !toolbarExperiments.isEmpty {
                        experimentPicker
                    }
                    if groupPrimary != nil {
                        Button("Clear grouping") {
                            groupPrimary = nil
                            groupSecondary = nil
                        }
                        .buttonStyle(.borderless)
                    }
                    Spacer()
                    if tab == .breakdown {
                        Picker("Columns", selection: $toolColumns) {
                            ForEach(TokenUsageColumnSet.allCases) { columns in
                                Text(columns.rawValue).tag(columns)
                            }
                        }
                        .frame(width: 215)
                    }
                    if chatModel.tokenUsage.loading || (tab == .overTime && chatModel.tokenUsageSeries.loading) {
                        ProgressView()
                            .controlSize(.small)
                    }
                }
                filterChips
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    private func groupPicker(_ title: String, selection: Binding<UsageDimension?>, excluding: UsageDimension?) -> some View {
        Picker(title, selection: selection) {
            Text("None").tag(Optional<UsageDimension>.none)
            ForEach(UsageDimension.allCases) { dimension in
                if dimension != excluding {
                    Text(dimension.pickerLabel).tag(Optional(dimension))
                }
            }
        }
        .frame(maxWidth: 220)
    }

    private var toolbarExperiments: [UsageObservedExperiment] {
        TokenUsageTree.toolbarExperiments(
            overTime: tab == .overTime,
            rows: chatModel.tokenUsage.report?.observedExperiments ?? [],
            series: chatModel.tokenUsageSeries.report?.observedExperiments ?? []
        )
    }

    private var experimentPicker: some View {
        Picker("Experiment", selection: $selectedExperiment) {
            Text("All recorded sets").tag(Optional<String>.none)
            ForEach(toolbarExperiments) { experiment in
                Text(experiment.experiment).tag(Optional(experiment.experiment))
            }
        }
        .frame(maxWidth: 240)
        .help("Selects which experiment the Experiment arm grouping refers to")
    }

    private var comparisonOptions: [ExperimentPickerOption] {
        chatModel.experimentPickerOptions(observed: toolbarExperiments)
    }

    private var effectiveComparisonTarget: ExperimentComparisonTarget? {
        selectedComparisonTarget ?? selectedExperiment.map(ExperimentComparisonTarget.experiment) ?? comparisonOptions.first?.target
    }

    private var experimentsTabPicker: some View {
        ExperimentComparisonPicker(
            options: comparisonOptions,
            selection: Binding(
                get: { comparisonOptions.isEmpty ? nil : effectiveComparisonTarget },
                set: { newTarget in
                    selectedComparisonTarget = newTarget
                    if let key = newTarget?.experimentKey { selectedExperiment = key }
                }
            ),
            error: chatModel.experimentRegistry.error
        )
    }

    private var experimentsReadAllTime: Bool {
        experimentPeriod.isAllTime(range: range)
    }

    private func primaryStageForTarget(_ target: ExperimentComparisonTarget?) -> String? {
        guard let key = target?.experimentKey else { return nil }
        if let outcomes = chatModel.experimentOutcomes.report?.outcomes, outcomes.experiment == key,
           let stage = outcomes.primaryStage
        {
            return stage
        }
        return chatModel.experimentRegistry.listedEntries?.first(where: { $0.key == key })?.primaryStage
    }

    private var activeExperimentPrimaryStage: String? {
        primaryStageForTarget(effectiveComparisonTarget)
    }

    private var effectiveReachedStage: Bool {
        reachedStageOnly && activeExperimentPrimaryStage != nil
    }

    private var availableExperimentDrivers: [String] {
        guard let key = effectiveComparisonTarget?.experimentKey else { return [] }
        let entry = chatModel.experimentRegistry.listedEntries?.first(where: { $0.key == key })
        let outcomes = chatModel.experimentOutcomes.report?.outcomes
        let matched = outcomes?.experiment == key ? outcomes : nil
        let treatmentDrivers = matched?.arms.first(where: { $0.arm == "treatment" })?.byDriver.map(\.driver) ?? []
        let controlDrivers = matched?.arms.first(where: { $0.arm == "control" })?.byDriver.map(\.driver) ?? []
        let applicable = matched?.applicableDrivers ?? entry?.applicableDrivers ?? []
        return Array(Set(applicable).union(treatmentDrivers).union(controlDrivers)).sorted()
    }

    private func experimentsCohortPicker(stage: String) -> some View {
        Picker("Cohort", selection: $reachedStageOnly) {
            Text("All enrolled families").tag(false)
            Text("Families that reached \(stage)").tag(true)
        }
        .frame(maxWidth: 280)
        .help("Switch between all enrolled families and families that reached stage \(stage)")
    }

    private var experimentsDriverPicker: some View {
        Picker("Driver", selection: $selectedExperimentDriver) {
            Text("All drivers").tag(Optional<String>.none)
            ForEach(availableExperimentDrivers, id: \.self) { driver in
                Text(TokenUsageFormatter.experimentDriverLabel(driver)).tag(Optional(driver))
            }
        }
        .frame(maxWidth: 180)
        .help("Filter Treatment vs Control comparison by first launched driver")
    }

    @ViewBuilder
    private var filterChips: some View {
        let dimensions = chatModel.tokenUsage.report?.dimensionValues ?? []
        if !dimensions.isEmpty {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(alignment: .top, spacing: 12) {
                    ForEach(dimensions) { dim in
                        VStack(alignment: .leading, spacing: 4) {
                            Text(dim.dimension.pickerLabel)
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(.secondary)
                            HStack(spacing: 4) {
                                ForEach(dim.values) { value in
                                    filterChip(dimension: dim.dimension, value: value)
                                }
                            }
                        }
                    }
                    if !selectedFilterValues.isEmpty {
                        Button("Clear filters") { selectedFilterValues = [:] }
                            .font(.caption)
                            .buttonStyle(.borderless)
                    }
                }
            }
        }
    }

    private func filterChipLabel(dimension: UsageDimension, value: UsageDimensionValue) -> String {
        if dimension == .driver {
            return TokenUsageFormatter.driverGroupLabel(value: value.value, engineLabel: value.label)
        }
        return value.label
    }

    private func filterChip(dimension: UsageDimension, value: UsageDimensionValue) -> some View {
        let selected = selectedFilterValues[dimension, default: []].contains(value.value)
        return Button {
            var set = selectedFilterValues[dimension, default: []]
            if selected { set.remove(value.value) } else { set.insert(value.value) }
            if set.isEmpty {
                selectedFilterValues[dimension] = nil
            } else {
                selectedFilterValues[dimension] = set
            }
        } label: {
            Text("\(filterChipLabel(dimension: dimension, value: value)) \(value.runs)")
                .font(.caption)
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(selected ? Color.accentColor.opacity(0.22) : Color.secondary.opacity(0.12), in: Capsule())
        }
        .buttonStyle(.plain)
        .help("\(filterChipLabel(dimension: dimension, value: value)) — \(value.runs) run\(value.runs == 1 ? "" : "s")")
    }

    private func stalePillLabel(received: Date) -> some View {
        let age = Date().timeIntervalSince(received)
        // Where the engine pushes changes, data is current until
        // it says otherwise, however old the last read is.
        let pushed = tab != .reviewYield && tab != .routing && tab != .capacity && chatModel.isConnected
            && chatModel.tokenUsage.report?.listing != nil
        let stale = pushed
            ? refreshGate.dirty || chatModel.tokenUsage.lastReadFailed
            : age >= 60
        return Text(stale ? "stale" : "live")
            .font(.caption2.weight(.semibold))
            .foregroundStyle(stale ? Color.orange : Color.secondary)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background((stale ? Color.orange : Color.secondary).opacity(0.12), in: Capsule())
            .help("Last updated \(Int(age))s ago")
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(stale ? "stale" : "live")
            .accessibilityIdentifier("token-usage-freshness-pill")
    }

    private var stalePill: some View {
        Group {
            let received: Date? = {
                switch tab {
                case .breakdown: return chatModel.tokenUsage.receivedAt
                case .overTime: return chatModel.tokenUsageSeries.receivedAt
                case .byStage, .waste: return chatModel.tokenUsageStageBreakdown.receivedAt
                case .topRuns: return chatModel.topRuns.receivedAt
                case .reviewYield: return chatModel.reviewYield.receivedAt
                case .routing: return chatModel.routeDecisions.receivedAt
                case .capacity: return chatModel.routerState.receivedAt
                case .experiments:
                    if effectiveComparisonTarget == .sol {
                        return chatModel.solComparison.receivedAt
                    }
                    return chatModel.experimentOutcomes.receivedAt ?? chatModel.experimentUsage.receivedAt
                }
            }()
            if let received {
                // The pill ages on its own clock: nothing else is guaranteed
                // to redraw the window while the data sits unchanged. Pause
                // that clock while the window cannot be seen.
                Group {
                    if windowVisible {
                        TimelineView(.periodic(from: received, by: staleClockPeriod)) { _ in
                            let _ = HiddenWindowTimelineDiagnostics.tokenUsageStaleTicks += 1
                            stalePillLabel(received: received)
                        }
                    } else {
                        stalePillLabel(received: received)
                    }
                }
                .fixedSize()
            }
        }
    }

    private func inlineBanner(_ message: String, dismiss: @escaping () -> Void) -> some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.orange)
            Text(message)
                .font(.callout)
                .textSelection(.enabled)
            Spacer()
            Button("Dismiss", action: dismiss)
                .buttonStyle(.borderless)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.orange.opacity(0.12))
        .accessibilityIdentifier("token-usage-error-banner")
    }

    private var mixedConventionNote: some View {
        Text("Totals mix net and gross input; Codex input already includes cache reads, so ranking by Total is not comparable across drivers.")
            .font(.caption)
            .foregroundStyle(.orange)
            .padding(.horizontal, 14)
            .padding(.vertical, 6)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color.orange.opacity(0.08))
    }

    // MARK: - Table

    @ViewBuilder
    private var table: some View {
        if toolColumns != .tokens {
            TokenUsageToolCallTable(nodes: roots, columns: toolColumns, selection: $selection) {
                chatModel.requestTokenUsagePage($0)
            }
        } else {
            tokenTable
        }
    }

    private var tokenTable: some View {
        // SwiftUI's TableColumnBuilder accepts at most 10 columns per
        // buildBlock, so columns are split across four builder groups.
        Table(roots, children: \.children, selection: $selection, sortOrder: $sortOrder) {
            identityColumns
            tokenColumns
            callColumns
            coverageColumns
        }
    }

    @TableColumnBuilder<TokenUsageTableNode, KeyPathComparator<TokenUsageTableNode>>
    private var identityColumns: some TableColumnContent<TokenUsageTableNode, KeyPathComparator<TokenUsageTableNode>> {
        TableColumn("Name", value: \.sortName) { node in
            nameCell(node)
        }
        .width(min: 180, ideal: 260)
        TableColumn("Driver", value: \.sortDriver) { node in
            Text(node.kind == .tasklessHeader || node.kind == .tasklessKind || node.kind == .group ? "" : node.driver)
                .help(driverHelp(node))
        }
        .width(min: 80, ideal: 110)
        TableColumn("Model", value: \.sortModel) { node in
            modelCell(node)
        }
        .width(min: 100, ideal: 140)
        TableColumn("Effort", value: \.sortEffort) { node in
            Text(node.effort)
        }
        .width(min: 60, ideal: 70)
        TableColumn("Reasoning", value: \.sortReasoning) { node in
            Text(node.reasoning)
                .help(node.kind == .task || node.kind == .revision ? "Current setting" : "")
        }
        .width(min: 80, ideal: 90)
        TableColumn("Status", value: \.sortStatus) { node in
            Text(node.status)
        }
        .width(min: 70, ideal: 80)
        TableColumn("Runs", value: \.sortRuns) { node in
            if node.isLabelOnly {
                EmptyView()
            } else {
                Text(TokenUsageFormatter.runsRatio(
                    measured: node.runsMeasured,
                    total: node.runsTotal,
                    outsideWindow: node.runsOutsideWindow,
                    creditBilled: node.runsExcludedCreditBilled
                ))
                .monospacedDigit()
            }
        }
        .width(min: 70, ideal: 90)
        TableColumn("Input", value: \.sortInput) { node in
            tokenCell(node.inputTokens, node: node)
        }
        .width(min: 70, ideal: 80)
    }

    @TableColumnBuilder<TokenUsageTableNode, KeyPathComparator<TokenUsageTableNode>>
    private var tokenColumns: some TableColumnContent<TokenUsageTableNode, KeyPathComparator<TokenUsageTableNode>> {
        TableColumn("Output", value: \.sortOutput) { node in
            tokenCell(node.outputTokens, node: node)
        }
        .width(min: 70, ideal: 80)
        TableColumn("Cache write", value: \.sortCacheWrite) { node in
            tokenCell(node.cacheCreationTokens, node: node)
                .help(cacheWriteHelp(node))
        }
        .width(min: 80, ideal: 90)
        TableColumn("Cache read", value: \.sortCacheRead) { node in
            tokenCell(node.cacheReadTokens, node: node)
        }
        .width(min: 80, ideal: 90)
        TableColumn("Total", value: \.sortTotal) { node in
            totalCell(node)
        }
        .width(min: 90, ideal: 110)
        TableColumn("Credits", value: \.sortCredits) { node in
            if node.isLabelOnly {
                EmptyView()
            } else {
                Text(TokenUsageFormatter.creditsCell(for: node))
                    .monospacedDigit()
                    .foregroundStyle(node.hasCredits ? .primary : .secondary)
            }
        }
        .width(min: TokenUsageTree.containsCredits(roots) ? 110 : 1, ideal: TokenUsageTree.containsCredits(roots) ? 160 : 1)
        TableColumn("Active", value: \.sortActive) { node in
            Text(node.isLabelOnly ? "" : node.activeTimeDisplay)
                .monospacedDigit()
        }
        .width(min: 150, ideal: 180)
        TableColumn("Est. USD", value: \.sortUsd) { node in
            if estimateUsd {
                usdCell(node)
            } else {
                EmptyView()
            }
        }
        .width(min: estimateUsd ? usdColumnWidth.min : 1, ideal: estimateUsd ? usdColumnWidth.ideal : 1)
    }

    @TableColumnBuilder<TokenUsageTableNode, KeyPathComparator<TokenUsageTableNode>>
    private var callColumns: some TableColumnContent<TokenUsageTableNode, KeyPathComparator<TokenUsageTableNode>> {
        TableColumn("Rounds", value: \.sortRounds) { node in
            callStatCell(roundsFigure(node), node: node)
        }
        .width(min: 70, ideal: 90)
        TableColumn("Tok/round", value: \.sortTokensPerRound) { node in
            callStatCell(tokensPerRoundFigure(node), node: node)
        }
        .width(min: 75, ideal: 95)
        TableColumn("First ctx", value: \.sortFirstCallContext) { node in
            callStatCell(firstCallContextFigure(node), node: node)
        }
        .width(min: 80, ideal: 105)
        TableColumn("Med peak", value: \.sortMedianPeakContext) { node in
            callStatCell(medianPeakContextFigure(node), node: node)
        }
        .width(min: 80, ideal: 105)
        TableColumn("Peak ctx", value: \.sortPeakContext) { node in
            callStatCell(peakContextFigure(node), node: node)
        }
        .width(min: 80, ideal: 105)
        TableColumn("Compact", value: \.sortCompactions) { node in
            callStatCell(compactFigure(node), node: node)
        }
        .width(min: 70, ideal: 90)
        TableColumn("Inbound", value: \.sortInboundTurns) { node in
            callStatCell(inboundTurnsFigure(node), node: node)
        }
        .width(min: 65, ideal: 80)
    }

    @TableColumnBuilder<TokenUsageTableNode, KeyPathComparator<TokenUsageTableNode>>
    private var coverageColumns: some TableColumnContent<TokenUsageTableNode, KeyPathComparator<TokenUsageTableNode>> {
        TableColumn("Coverage", value: \.sortCoverage) { node in
            Text(coverageText(node))
                .font(.caption)
        }
        .width(min: 80, ideal: 100)
        TableColumn("Caveats") { node in
            caveatsCell(node)
        }
        .width(min: 100, ideal: 220)
    }

    @ViewBuilder
    private func nameCell(_ node: TokenUsageTableNode) -> some View {
        if node.kind == .placeholder {
            TokenUsagePlaceholderCell(name: node.name, node: node.pageRequest, failed: node.pageFailed) {
                chatModel.requestTokenUsagePage($0)
            }
            // A reused cell view must still appear for its new row.
            .id(node.id)
        } else {
            namedCell(node)
        }
    }

    private func namedCell(_ node: TokenUsageTableNode) -> some View {
        let timestampHelp: String = {
            guard node.kind == .run, node.coordinatorContext != nil else { return "" }
            return FriendlyDate.absolute(epochSeconds: node.startedAtEpochS ?? node.createdAtEpochS) ?? ""
        }()
        return HStack(spacing: 6) {
            Text(node.name)
                .font(node.kind == .tasklessHeader || node.kind == .coordinator ? .headline : .body)
                .lineLimit(1)
                .help(timestampHelp)
            if node.kind == .task || node.kind == .revision || node.kind == .coordinator {
                Text(node.kindLabel)
                    .font(.caption2)
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1)
                    .background(.quaternary, in: Capsule())
            }
        }
    }

    private func modelCell(_ node: TokenUsageTableNode) -> some View {
        HStack(spacing: 4) {
            Text(node.model)
                .lineLimit(1)
            if node.modelIsSynthetic {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
                    .help("Observed model is the literal <synthetic> marker. Launched: \(node.launchedModel ?? "none")")
            }
        }
        .help(modelHelp(node))
    }

    @ViewBuilder
    private func tokenCell(_ value: Int64?, node: TokenUsageTableNode) -> some View {
        if node.kind == .tasklessHeader || node.kind == .tasklessKind {
            EmptyView()
        } else if let coverage = node.coverage {
            let figure = TokenUsageFormatter.tokenClass(
                value,
                coverage: coverage,
                spansCaptureBoundary: spansCaptureBoundary,
                creditBilled: node.creditBilled
            )
            Text(figure.display)
                .foregroundStyle(figure.isUnknown ? .secondary : .primary)
                .monospacedDigit()
                .help(figure.annotation ?? "")
        } else if let measurement = node.measurement {
            let figure = TokenUsageFormatter.measurementClass(
                value,
                measurement: measurement,
                spansCaptureBoundary: spansCaptureBoundary,
                dominantCaveat: node.dominantCaveat
            )
            Text(figure.display)
                .foregroundStyle(figure.isUnknown ? .secondary : .primary)
                .monospacedDigit()
        } else {
            Text("")
        }
    }

    @ViewBuilder
    private func totalCell(_ node: TokenUsageTableNode) -> some View {
        if node.kind == .tasklessHeader || node.kind == .tasklessKind {
            EmptyView()
        } else if let coverage = node.coverage {
            Text(TokenUsageFormatter.runTotal(
                tokens: node.totalTokens,
                coverage: coverage,
                caveats: node.caveats,
                inputConvention: node.inputConvention ?? .unknown,
                spansCaptureBoundary: spansCaptureBoundary,
                creditBilled: node.creditBilled
            ).display)
            .monospacedDigit()
        } else if let measurement = node.measurement {
            Text(TokenUsageFormatter.measurementTotal(
                measurement,
                spansCaptureBoundary: spansCaptureBoundary,
                containsGross: node.containsGross,
                dominantCaveat: node.dominantCaveat
            ).display)
            .monospacedDigit()
        } else {
            Text("")
        }
    }

    @ViewBuilder
    private func usdCell(_ node: TokenUsageTableNode) -> some View {
        if node.kind != .placeholder, let figure = TokenUsageFormatter.usd(node: node) {
            Text(figure.display)
                .help(figure.display)
                .foregroundStyle(figure.isUnknown ? .secondary : .primary)
                .monospacedDigit()
        } else {
            Text("")
        }
    }

    private func coverageText(_ node: TokenUsageTableNode) -> String {
        if node.kind == .tasklessHeader || node.kind == .tasklessKind { return "" }
        if let coverage = node.coverage {
            return TokenUsageFormatter.runCoverageBadge(
                coverage,
                reason: TokenUsageFormatter.unmeasuredReason(caveats: node.caveats),
                creditBilled: node.creditBilled
            )
        }
        if let measurement = node.measurement {
            let applicable = measurement.tokenApplicableRuns
            let reason = measurement.runsUnmeasured == applicable && applicable > 0
                ? TokenUsageFormatter.noMeasuredReason(measurement, dominantCaveat: node.dominantCaveat)
                : node.usageUnavailable
            return TokenUsageFormatter.coverageBadge(
                measurement: measurement,
                reason: reason
            )
        }
        return ""
    }

    private func caveatsCell(_ node: TokenUsageTableNode) -> some View {
        let caveats = TokenUsageFormatter.uniqueCaveats(node.caveats)
        return HStack(spacing: 4) {
            ForEach(caveats, id: \.code) { caveat in
                Image(systemName: caveatIcon(caveat.code))
                    .foregroundStyle(.orange)
                    .help(TokenUsageFormatter.caveatSentence(caveat))
            }
            if let overlap = caveats.first(where: { $0.code == "overlapping_execution" }) {
                Text(TokenUsageFormatter.caveatSentence(overlap))
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .lineLimit(1)
                    .truncationMode(.tail)
            }
        }
        .help(TokenUsageFormatter.caveatColumnTooltip(for: caveats))
    }

    private func caveatIcon(_ code: String) -> String {
        TokenUsageFormatter.caveatSymbol(code)
    }

    // MARK: - Footer

    private var footer: some View {
        VStack(alignment: .leading, spacing: 4) {
            if let report = chatModel.tokenUsage.report {
                let overall = TokenUsageFormatter.measurementTotal(
                    report.overall,
                    spansCaptureBoundary: report.spansCaptureBoundary,
                    containsGross: TokenUsageTree.containsGrossInput(roots),
                    dominantCaveat: TokenUsageFormatter.dominantCaveatCode(from: report.coverage.byCaveat)
                )
                HStack(spacing: 12) {
                    Text("Overall (direct): \(overall.display)")
                        .font(.callout.monospacedDigit())
                    Text(TokenUsageFormatter.coverageSummary(report.coverage))
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                    Spacer()
                }
                if let overallCalls = TokenUsageFormatter.overallCallsSummary(report.overallCalls) {
                    Text(overallCalls)
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
                ForEach(TokenUsageFormatter.creditTotalsSummary(report.overall.providerCredits), id: \.self) { line in
                    Text(line)
                        .font(.caption.monospacedDigit())
                }
                if estimateUsd {
                    TokenUsageUnpricedNotice(drivers: report.coverage.byDriver)
                }
                if !report.coverage.byDriver.isEmpty {
                    TokenUsageDriverCoverageView(drivers: report.coverage.byDriver)
                }
                if report.spansCaptureBoundary {
                    let floorDate = TokenUsageFormatter.localDateString(epochS: report.captureStartEpochS)
                    Text("Totals are a floor: runs before \(floorDate) have no token data.")
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .help(FriendlyDate.absolute(epochSeconds: report.captureStartEpochS) ?? "")
                }
                if report.truncated {
                    Text("More than \(report.runCap) runs matched; only the most recent are listed. Totals and group figures cover all of them. Narrow the range or add a filter to list the rest.")
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
                if focusMissedBecauseTruncated {
                    Text("The work item is not among the newest \(report.runCap) runs shown, so it cannot be selected. Narrow the range or add a filter.")
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
                if let overlapNote = TokenUsageFormatter.overlappingExecutionFooterSentence(for: report.coverage) {
                    Text(overlapNote)
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
                ForEach(TokenUsageFormatter.footerNotes(for: report), id: \.code) { note in
                    EngineText(note.detail)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            } else if chatModel.tokenUsage.loading {
                Text("Loading token usage…")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else if !chatModel.isConnected {
                Text("Waiting for engine connection…")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                Text("No usage loaded yet.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
    }

    // MARK: - Query / tree

    private var queryFingerprint: String {
        "\(range.rawValue)-\(customSince.timeIntervalSince1970)-\(customUntil.timeIntervalSince1970)-\(groupPrimary?.rawValue ?? "")-\(groupSecondary?.rawValue ?? "")-\(rollUpRevisions)-\(estimateUsd)-\(selectedExperiment ?? "")-\(selectedFilterValues.map { "\($0.key.rawValue):\($0.value.sorted().joined(separator: ","))" }.sorted().joined(separator: "|"))"
    }

    /// Range plus Routing-tab filters. Kept off `queryFingerprint` so changing
    /// a routing filter does not re-request the rows the other tabs share.
    private var routingFingerprint: String {
        // Custom dates count only while the custom range is selected.
        let custom = range == .custom ? "\(customSince.timeIntervalSince1970)-\(customUntil.timeIntervalSince1970)" : ""
        return "\(range.rawValue)-\(custom)-\(routingDriver ?? "")-\(routingClass ?? "")-\(routingBasis ?? "")-\(routingMode ?? "")"
    }

    private var seriesFingerprint: String {
        "\(range.rawValue)-\(customSince.timeIntervalSince1970)-\(customUntil.timeIntervalSince1970)-\(groupPrimary?.rawValue ?? "")-\(estimateUsd)-\(selectedExperiment ?? "")-\(selectedFilterValues.map { "\($0.key.rawValue):\($0.value.sorted().joined(separator: ","))" }.sorted().joined(separator: "|"))"
    }

    private var experimentsFingerprint: String {
        // The window's range only matters while the tab follows it.
        let period = experimentPeriod == .wholeLife
            ? experimentPeriod.rawValue
            : "\(range.rawValue)-\(customSince.timeIntervalSince1970)-\(customUntil.timeIntervalSince1970)"
        return "\(period)-\(estimateUsd)-\(effectiveComparisonTarget?.id ?? "")-\(effectiveReachedStage)-\(selectedExperimentDriver ?? "")"
    }

    private var experimentComparisonLoading: Bool {
        if effectiveComparisonTarget == .sol {
            return chatModel.solComparison.loading
        }
        return chatModel.experimentUsage.loading || chatModel.experimentOutcomes.loading
    }

    private var experimentComparisonError: String? {
        if effectiveComparisonTarget == .sol {
            return chatModel.solComparison.error ?? chatModel.experimentRegistry.error
        }
        return chatModel.experimentOutcomes.error ?? chatModel.experimentUsage.error ?? chatModel.experimentRegistry.error
    }

    private var experimentComparisonInputs: ExperimentComparisonInputs? {
        guard let target = effectiveComparisonTarget else { return nil }
        switch target {
        case .sol:
            guard let report = chatModel.solComparison.report else { return nil }
            return .sol(report: report, isAllTime: experimentsReadAllTime)
        case .experiment(let key):
            let matchingUsage = requestedExperimentUsageKey == key ? chatModel.experimentUsage.report : nil
            let outcomesReport = chatModel.experimentOutcomes.report
            let hasMatchingOutcomes = outcomesReport?.outcomes.experiment == key
            let registryEntries = chatModel.experimentRegistry.listedEntries
            guard registryEntries != nil || outcomesReport != nil,
                  matchingUsage != nil || hasMatchingOutcomes
            else { return nil }
            return .experiment(
                key: key,
                usageReport: matchingUsage,
                outcomesReport: outcomesReport,
                registryEntries: registryEntries,
                masterSwitchOn: chatModel.experimentRegistry.masterSwitchOn,
                estimateUsd: estimateUsd,
                driverFilter: selectedExperimentDriver,
                outcomesLoading: chatModel.experimentOutcomes.loading,
                outcomesError: chatModel.experimentOutcomes.error,
                isAllTime: experimentsReadAllTime
            )
        }
    }

    private var estimateUsd: Bool {
        captureScene == nil ? storedEstimateUsd : captureEstimateUsd
    }

    private var estimateUsdBinding: Binding<Bool> {
        Binding(
            get: { estimateUsd },
            set: { newValue in
                if captureScene == nil {
                    storedEstimateUsd = newValue
                } else {
                    captureEstimateUsd = newValue
                }
            }
        )
    }

    /// Wider when a row has to show the "≥" mark, its excluded share, or a
    /// derived Kiro credit-to-dollar label.
    private var usdColumnWidth: (min: CGFloat, ideal: CGFloat) {
        if TokenUsageTree.firstNode(in: roots, where: { !$0.creditDerivedUsd.isEmpty }) != nil {
            return (280, 340)
        }
        return roots.contains(where: \.estimatedUsdPartial) ? (240, 270) : (90, 110)
    }

    private var spansCaptureBoundary: Bool {
        chatModel.tokenUsage.report?.spansCaptureBoundary ?? false
    }

    private var selectedNode: TokenUsageTableNode? {
        guard let id = selection.first else { return nil }
        let node = TokenUsageTree.node(id: id, in: roots)
        return node?.kind == .placeholder ? nil : node
    }

    private func makeQuery() -> TokenUsageQuery {
        let now = Date()
        let (since, until) = range.queryInterval(now: now, customSince: customSince, customUntil: customUntil)
        var groupBy: [UsageDimension] = []
        if let groupPrimary { groupBy.append(groupPrimary) }
        if groupPrimary != nil, let groupSecondary { groupBy.append(groupSecondary) }
        let filters: [UsageFilter] = selectedFilterValues.compactMap { dimension, values in
            values.isEmpty ? nil : UsageFilter(dimension: dimension, values: values.sorted())
        }
        return TokenUsageQuery(
            sinceEpochS: Int64(since.timeIntervalSince1970),
            untilEpochS: Int64(until.timeIntervalSince1970),
            filters: filters,
            groupBy: groupBy,
            rollUpRevisions: rollUpRevisions,
            estimateUsd: estimateUsd,
            experiment: selectedExperiment,
            page: UsagePageRequest(
                limit: UInt32(TokenUsagePaging.pageSize),
                sort: sortedColumn,
                ascending: sortOrder.first?.order != .reverse,
                focusWorkItemId: focusedWorkItemId
            )
        )
    }

    private var focusedWorkItemId: String? {
        TokenUsageFocus.workItemId(pending: pendingFocus, selection: selection)
    }

    /// The sorted column as the engine names it: it picks each page's rows.
    private var sortedColumn: UsageSortColumn {
        let columns: [PartialKeyPath<TokenUsageTableNode>: UsageSortColumn] = [
            \.sortName: .name,
            \.sortDriver: .driver,
            \.sortModel: .model,
            \.sortEffort: .effort,
            \.sortReasoning: .reasoning,
            \.sortStatus: .status,
            \.sortRuns: .runs,
            \.sortInput: .input,
            \.sortOutput: .output,
            \.sortCacheWrite: .cacheWrite,
            \.sortCacheRead: .cacheRead,
            \.sortTotal: .total,
            \.sortCredits: .credits,
            \.sortActive: .active,
            \.sortUsd: .usd,
            \.sortRounds: .rounds,
            \.sortTokensPerRound: .tokensPerRound,
            \.sortFirstCallContext: .firstContext,
            \.sortMedianPeakContext: .medianPeak,
            \.sortPeakContext: .peakContext,
            \.sortCompactions: .compactions,
            \.sortInboundTurns: .inboundTurns,
            \.sortCoverage: .coverage,
        ]
        return sortOrder.first.flatMap { columns[$0.keyPath] } ?? .name
    }

    private func debounceRefresh() {
        chatModel.invalidatePendingTokenUsage()
        // Filters are shared across tabs; discard the old review cohort even
        // when another tab is visible so it cannot reappear on return.
        chatModel.reviewYield.invalidatePending(clearingReport: true)
        chatModel.findingRejections.invalidatePending(clearingReport: true)
        if tab == .topRuns { chatModel.invalidatePendingTopRuns() }
        if tab.usesStageBreakdown { chatModel.invalidatePendingTokenUsageStageBreakdown() }
        let needsSeries = tab == .overTime && (seriesInvalidated || seriesFingerprint != lastSeriesFingerprint)
        if needsSeries {
            seriesInvalidated = true
            chatModel.invalidatePendingTokenUsageSeries()
        }
        let needsExperiments = tab == .experiments && (experimentsInvalidated || experimentsFingerprint != lastExperimentsFingerprint)
        if needsExperiments {
            experimentsInvalidated = true
            chatModel.invalidatePendingExperimentComparison()
        }
        debounceTask?.cancel()
        debounceTask = Task { @MainActor in
            try? await Task.sleep(nanoseconds: 150_000_000)
            guard !Task.isCancelled else { return }
            guard chatModel.isConnected else { return }
            issueRowsQuery()
            if tab == .topRuns { requestTopRuns() }
            if tab.usesStageBreakdown { requestStageBreakdown() }
            if tab == .reviewYield { requestReviews() }
            if tab == .overTime && (seriesInvalidated || seriesFingerprint != lastSeriesFingerprint) {
                requestSeries()
            }
            if tab == .experiments && (experimentsInvalidated || experimentsFingerprint != lastExperimentsFingerprint) {
                requestExperimentComparison()
            }
        }
    }

    /// Rows always (they feed the filter chips and observed experiments); the
    /// series and experiment outcomes only while their respective tabs show.
    private func requestAll() {
        guard chatModel.isConnected else { return }
        refreshGate.read(now: Date())
        issueRowsQuery()
        if tab == .overTime { requestSeries() }
        if tab == .topRuns { requestTopRuns() }
        if tab.usesStageBreakdown { requestStageBreakdown() }
        if tab == .experiments { requestExperimentComparison() }
        if tab == .reviewYield { requestReviews() }
        if tab == .routing { requestRouteDecisions() }
        if tab == .capacity { requestRouterState() }
    }

    /// Re-read after the engine reported a change, once the gate allows it.
    private func scheduleInvalidationRefresh() {
        refreshTask?.cancel()
        guard isOpen, chatModel.isConnected,
              let delay = refreshGate.delay(visible: windowVisible, inFlight: chatModel.tokenUsage.loading, now: Date())
        else { return }
        refreshTask = Task { @MainActor in
            if delay > 0 {
                try? await Task.sleep(nanoseconds: UInt64(delay * 1_000_000_000))
            }
            guard !Task.isCancelled else { return }
            requestAll()
        }
    }

    private func requestReviews() {
        let query = makeQuery()
        chatModel.requestReviewYield(since: query.sinceEpochS, until: query.untilEpochS, experiment: selectedExperiment)
        chatModel.requestFindingRejections(since: query.sinceEpochS, until: query.untilEpochS, product: reviewProduct)
    }

    private func requestRouteDecisions() {
        let rows = makeQuery()
        chatModel.requestRouteDecisions(RouteDecisionFilter(
            driver: routingDriver,
            workClass: routingClass,
            basis: routingBasis,
            mode: routingMode,
            sinceEpochS: range == .all ? nil : rows.sinceEpochS,
            untilEpochS: range == .all ? nil : rows.untilEpochS,
            limit: RouteFormatter.listLimit
        ), selection: routingFingerprint)
    }

    private func requestRouterState() {
        chatModel.requestRouterState()
    }

    private func issueRowsQuery() {
        issueRowsQuery(makeQuery())
    }

    /// The engine orders paged rows, so a new sort is a read, but of the build
    /// already on screen.
    private func resortRows() {
        issueRowsQuery(TokenUsagePaging.resortQuery(
            issued: lastIssuedRowsQuery,
            current: makeQuery(),
            snapshot: chatModel.tokenUsage.report?.listing?.snapshot
        ))
    }

    private func issueRowsQuery(_ query: TokenUsageQuery) {
        chatModel.requestTokenUsage(query)
        guard chatModel.tokenUsage.pendingRequestId != nil else { return }
        lastIssuedRowsQuery = query
        lastIssuedRowsGeneration = chatModel.tokenUsage.generation
    }

    /// Top runs share the window's range and estimate toggle and nothing else.
    private func requestTopRuns() {
        guard chatModel.isConnected else { return }
        let rows = makeQuery()
        chatModel.requestTopRuns(TopCostQuery(
            sinceEpochS: rows.sinceEpochS,
            untilEpochS: rows.untilEpochS,
            estimateUsd: estimateUsd
        ))
    }

    /// The By stage and Waste tabs share the window's range and estimate toggle and
    /// nothing else; the engine answers it without the rows report's run cap.
    private func requestStageBreakdown() {
        guard chatModel.isConnected else { return }
        chatModel.requestTokenUsageStageBreakdown(makeQuery())
    }

    private func requestSeries() {
        guard chatModel.isConnected else { return }
        seriesInvalidated = false
        lastSeriesFingerprint = seriesFingerprint
        chatModel.requestTokenUsageSeries(makeSeriesQuery())
    }

    private func requestExperimentComparison() {
        guard chatModel.isConnected else { return }
        let clearingReports = experimentsInvalidated || experimentsFingerprint != lastExperimentsFingerprint
        experimentsInvalidated = false
        lastExperimentsFingerprint = experimentsFingerprint
        let rows = makeQuery()
        // The roster-only reads keep the window's bounds: nothing they count is shown.
        let sinceOpt: Int64? = range == .all ? nil : rows.sinceEpochS
        let untilOpt: Int64? = range == .all ? nil : rows.untilEpochS
        let shown = experimentPeriod.bounds(range: range, rows: rows, now: Date())

        switch effectiveComparisonTarget {
        case .sol:
            chatModel.requestSolComparison(since: shown.since, until: shown.until, clearingReport: clearingReports)
            if chatModel.experimentRegistry.entries == nil {
                chatModel.requestExperimentOutcomes(ExperimentOutcomesQuery(
                    experiment: nil,
                    sinceEpochS: sinceOpt,
                    untilEpochS: untilOpt
                ), clearingReport: clearingReports)
            }
        case .experiment(let key):
            requestedExperimentUsageKey = key
            let driverFilters: [UsageFilter] = selectedExperimentDriver.map {
                [UsageFilter(dimension: .driver, values: [$0])]
            } ?? []
            chatModel.requestExperimentUsage(TokenUsageQuery(
                sinceEpochS: shown.usageSince,
                untilEpochS: shown.usageUntil,
                filters: driverFilters,
                groupBy: [.experimentArm],
                rollUpRevisions: true,
                estimateUsd: estimateUsd,
                experiment: key,
                // The comparison reads group figures only.
                page: UsagePageRequest()
            ), clearingReport: clearingReports)
            chatModel.requestExperimentOutcomes(ExperimentOutcomesQuery(
                experiment: key,
                sinceEpochS: shown.since,
                untilEpochS: shown.until,
                reachedStage: effectiveReachedStage
            ), clearingReport: clearingReports)
        case nil:
            chatModel.requestExperimentOutcomes(ExperimentOutcomesQuery(
                experiment: nil,
                sinceEpochS: sinceOpt,
                untilEpochS: untilOpt
            ), clearingReport: clearingReports)
        }
    }

    private func applyDrillDown(experiment: String, arm: String) {
        let next = ExperimentNavigation.drillDownToBreakdown(
            experiment: experiment,
            arm: arm,
            period: experimentPeriod,
            currentRange: range
        )
        preserveFiltersOnNextExperimentChange = selectedExperiment != next.selectedExperiment
        selectedExperiment = next.selectedExperiment
        groupPrimary = next.groupPrimary
        groupSecondary = next.groupSecondary
        selectedFilterValues = next.selectedFilterValues
        range = next.range
        tab = next.tab
    }

    private func applyJumpToOverTime(experiment: String) {
        let next = ExperimentNavigation.jumpToOverTime(
            experiment: experiment,
            existingFilters: selectedFilterValues,
            period: experimentPeriod,
            currentRange: range
        )
        selectedExperiment = next.selectedExperiment
        groupPrimary = next.groupPrimary
        groupSecondary = next.groupSecondary
        selectedFilterValues = next.selectedFilterValues
        range = next.range
        tab = next.tab
    }

    private func makeSeriesQuery() -> TokenUsageSeriesQuery {
        let rows = makeQuery()
        return TokenUsageSeriesQuery(
            sinceEpochS: rows.sinceEpochS,
            untilEpochS: rows.untilEpochS,
            filters: rows.filters,
            groupBy: groupPrimary,
            estimateUsd: estimateUsd,
            experiment: rows.experiment
        )
    }

    private func rebuildTree(from report: TokenUsageRowsReport?) {
        guard let report else {
            roots = []
            return
        }
        roots = TokenUsageTree.sort(TokenUsageTree.build(report, paging: chatModel.tokenUsage.paging), by: sortOrder)
    }

    private func applyCaptureSelection() {
        switch captureScene {
        case .toolInspector, .toolUnknown:
            let measured = captureScene == .toolInspector
            if let run = TokenUsageTree.firstNode(in: roots, where: {
                $0.kind == .run && (measured
                    ? $0.runToolCalls?.waitWallGapMs != nil && $0.runToolCalls?.pollWallGapMs != nil
                    : $0.runToolCalls == nil)
            }) {
                selection = [run.id]
            }
        case .inspector:
            if let synthetic = TokenUsageTree.firstNode(in: roots, where: { $0.modelIsSynthetic && $0.kind == .run }) {
                selection = [synthetic.id]
            }
        case .endReason:
            if let overlap = TokenUsageTree.firstNode(in: roots, where: {
                $0.kind == .run && $0.caveats.contains(where: { $0.code == "overlapping_execution" })
            }) {
                selection = [overlap.id]
            }
        case .creditRow:
            if let credit = TokenUsageTree.firstNode(in: roots, where: { $0.hasCredits }) {
                selection = [credit.id]
            }
        default:
            break
        }
    }

    /// Take a request from a work-item cost section: show the Breakdown over the
    /// item's run span (or all history when the report has no runs) with no
    /// grouping or filters and revisions rolled up, then select the item once
    /// that tree arrives.
    private func applyFocusRequest() {
        guard let request = chatModel.tokenUsageFocus else { return }
        chatModel.tokenUsageFocus = nil
        pendingFocus = request
        focusMissedBecauseTruncated = false
        tab = .breakdown
        if let bounds = TokenUsageFocus.jumpBounds(from: request) {
            range = .custom
            customSince = Date(timeIntervalSince1970: TimeInterval(bounds.since))
            customUntil = Date(timeIntervalSince1970: TimeInterval(bounds.until))
        } else {
            range = .all
        }
        groupPrimary = nil
        groupSecondary = nil
        selectedExperiment = nil
        selectedComparisonTarget = nil
        selectedFilterValues = [:]
        rollUpRevisions = true
        selection = []
        applyPendingFocus(chatModel.tokenUsage.report)
    }

    /// Select the pending item only once a report for the jump's own query
    /// has been accepted and its tree rebuilt. A leftover report (filtered,
    /// grouped, roll-up off, or from before this window issued a query) is
    /// ignored. Absence in a truncated matching report is not treated as
    /// "the item has no runs".
    private func applyPendingFocus(_ report: TokenUsageRowsReport?) {
        guard let pending = pendingFocus else { return }
        let matchesIntendedQuery = lastAcceptedRowsGeneration == lastIssuedRowsGeneration
            && lastIssuedRowsQuery.map { TokenUsageFocus.queryMatchesJump($0, request: pending) } == true
            && TokenUsageFocus.queryMatchesJump(makeQuery(), request: pending)
        let itemPresent = TokenUsageTree.workItemNode(workItemId: pending.workItemId, in: roots) != nil
        switch TokenUsageFocus.outcome(
            itemPresent: itemPresent,
            report: report,
            matchesIntendedQuery: matchesIntendedQuery,
            requestNamedItem: lastIssuedRowsQuery?.page?.focusWorkItemId == pending.workItemId
        ) {
        case .wait:
            return
        case .read:
            // Nothing in the query changed, so nothing else will ask.
            issueRowsQuery()
        case .select:
            if let node = TokenUsageTree.workItemNode(workItemId: pending.workItemId, in: roots) {
                selection = [node.id]
            }
            pendingFocus = nil
            focusMissedBecauseTruncated = false
        case .drop:
            pendingFocus = nil
            focusMissedBecauseTruncated = false
        case .truncated:
            pendingFocus = nil
            focusMissedBecauseTruncated = true
        }
    }

    private func revealOnBoard(_ node: TokenUsageTableNode) {
        guard let taskId = node.taskId, let productId = node.productId else { return }
        _ = chatModel.revealWorkCard(taskId, productID: productId)
    }

    private func driverHelp(_ node: TokenUsageTableNode) -> String {
        switch node.driverSource {
        case .launchTuple: return "Recorded at spawn"
        case .resolved: return "Current routing; the launch tuple was empty"
        case .unknown: return "Not recorded"
        case nil: return ""
        }
    }

    private func modelHelp(_ node: TokenUsageTableNode) -> String {
        var parts: [String] = []
        if let launched = node.launchedModel { parts.append("Launched: \(launched)") }
        if let effort = node.launchedEffort { parts.append("Effort: \(effort)") }
        return parts.joined(separator: " · ")
    }

    private func cacheWriteHelp(_ node: TokenUsageTableNode) -> String {
        switch (node.cacheCreation5m, node.cacheCreation1h) {
        case (let five?, let hour?):
            return "5m \(TokenUsageFormatter.grouped(five)) · 1h \(TokenUsageFormatter.grouped(hour))"
        default:
            return ""
        }
    }

    private func roundsFigure(_ node: TokenUsageTableNode) -> TokenUsageFormatter.Figure? {
        if node.kind == .run {
            return TokenUsageFormatter.recordedCount(node.rounds)
        }
        guard let calls = node.calls else { return nil }
        return TokenUsageFormatter.roundsPerRun(calls)
    }

    private func tokensPerRoundFigure(_ node: TokenUsageTableNode) -> TokenUsageFormatter.Figure? {
        if node.kind == .run { return nil }
        guard let calls = node.calls else { return nil }
        return TokenUsageFormatter.tokensPerRound(calls)
    }

    private func firstCallContextFigure(_ node: TokenUsageTableNode) -> TokenUsageFormatter.Figure? {
        if node.kind == .run {
            return TokenUsageFormatter.recordedCount(node.firstCallContextTokens)
        }
        guard let calls = node.calls else { return nil }
        return TokenUsageFormatter.medianFirstCallContext(calls)
    }

    private func medianPeakContextFigure(_ node: TokenUsageTableNode) -> TokenUsageFormatter.Figure? {
        if node.kind == .run {
            return TokenUsageFormatter.recordedCount(node.peakContextTokens)
        }
        guard let calls = node.calls else { return nil }
        return TokenUsageFormatter.medianPeakContext(calls)
    }

    private func peakContextFigure(_ node: TokenUsageTableNode) -> TokenUsageFormatter.Figure? {
        TokenUsageFormatter.peakContextCell(for: node)
    }

    private func compactFigure(_ node: TokenUsageTableNode) -> TokenUsageFormatter.Figure? {
        TokenUsageFormatter.compactionsCell(for: node)
    }

    private func inboundTurnsFigure(_ node: TokenUsageTableNode) -> TokenUsageFormatter.Figure? {
        TokenUsageFormatter.inboundTurnsCell(for: node)
    }

    @ViewBuilder
    private func callStatCell(_ figure: TokenUsageFormatter.Figure?, node: TokenUsageTableNode) -> some View {
        if node.isLabelOnly {
            EmptyView()
        } else if let figure {
            Text(figure.display)
                .foregroundStyle(figure.isUnknown ? .secondary : .primary)
                .monospacedDigit()
                .help(figure.annotation ?? "")
        } else {
            Text("")
        }
    }
}

struct TokenUsageInspector: View {
    let node: TokenUsageTableNode
    let spansCaptureBoundary: Bool
    let onReveal: () -> Void

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                Text(inspectorTitle)
                    .font(.headline)
                switch node.kind {
                case .task, .revision:
                    taskInspector
                case .execution:
                    executionInspector
                case .run:
                    runInspector
                case .group:
                    if let measurement = node.measurement {
                        measurementBlock(
                            "Group",
                            measurement,
                            containsGross: node.containsGross,
                            dominantCaveat: node.dominantCaveat
                        )
                    }
                case .coordinator:
                    if let measurement = node.measurement {
                        measurementBlock(
                            node.name,
                            measurement,
                            containsGross: node.containsGross,
                            dominantCaveat: node.dominantCaveat
                        )
                    }
                    Text(coordinatorRowCaption)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    coordinatorContextBlock
                case .tasklessHeader, .tasklessKind:
                    Text("Executions with no task row (answer agent, review guide, automation triage). Totals live on each execution so this header does not add token counts.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                case .placeholder:
                    EmptyView()
                }
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private var inspectorTitle: String {
        switch node.kind {
        case .task: return node.name
        case .revision: return "Revision · \(node.name)"
        case .execution: return node.kindLabel
        case .run: return "Run \(node.name)"
        case .group: return node.name
        case .coordinator, .placeholder: return node.name
        case .tasklessHeader: return TokenUsageTree.tasklessHeaderName
        case .tasklessKind: return node.name
        }
    }

    private var coordinatorRowCaption: String {
        node.kindLabel == TokenUsageTree.bgCoordinatorKind
            ? "Sums token usage across background coordinator sessions (including background coordinator subagents) in this range."
            : "Sums token usage across Boss coordinator sessions (including coordinator subagents) in this range."
    }

    @ViewBuilder
    private var taskInspector: some View {
        if let direct = node.measurement {
            measurementBlock(
                "Direct",
                direct,
                containsGross: node.containsGross,
                dominantCaveat: node.dominantCaveat
            )
        }
        if let inclusive = node.inclusive {
            measurementBlock(
                "Inclusive (chain)",
                inclusive,
                containsGross: node.inclusiveContainsGross,
                dominantCaveat: node.inclusiveDominantCaveat,
                emphasize: true
            )
        }
        if !node.bySpendClass.isEmpty {
            Text("Spend class")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            ForEach(node.bySpendClass, id: \.label) { bucket in
                HStack {
                    Text(bucket.label)
                    Spacer()
                    Text(TokenUsageFormatter.measurementTotal(bucket.measurement, spansCaptureBoundary: spansCaptureBoundary).display)
                        .monospacedDigit()
                }
            }
        }
        if node.runsOutsideWindow > 0 {
            Text("\(node.runsOutsideWindow) more runs outside this range")
                .font(.callout)
                .foregroundStyle(.orange)
        }
        if let url = node.prUrl, let parsed = URL(string: url) {
            Link("Pull request", destination: parsed)
        }
        if node.taskId != nil, node.productId != nil {
            Button("Reveal on board", action: onReveal)
        }
    }

    /// The coordinator's context shape: the engine's peak, compaction and
    /// inbound-turn figures for this row, and for a session its per-day lines
    /// with the experiment arms in force.
    @ViewBuilder
    private var coordinatorContextBlock: some View {
        if let context = node.coordinatorContext {
            Text("Context")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            if let sessions = context.sessions {
                labeled("Sessions", "\(sessions)")
            }
            if node.kind != .run {
                labeled("Peak context", TokenUsageFormatter.peakContext(context.peakContextTokens))
                labeled("Compactions", TokenUsageFormatter.contextCount(context.compactions))
            }
            if let inboundTurns = context.inboundTurns {
                labeled(
                    TokenUsageFormatter.inboundTurnsInspectorLabel(usageKind: context.usageKind),
                    TokenUsageFormatter.contextCount(inboundTurns)
                )
            }
            if !context.days.isEmpty {
                ForEach(context.days) { day in
                    VStack(alignment: .leading, spacing: 2) {
                        Text(TokenUsageFormatter.coordinatorDayLine(day, usageKind: context.usageKind))
                            .font(.callout)
                            .monospacedDigit()
                            .help(FriendlyDate.absolute(epochSeconds: day.dayStartEpochS) ?? "")
                        Text("Experiments: \(TokenUsageFormatter.coordinatorArms(day.experimentArms))")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var executionInspector: some View {
        labeled("Driver", node.driver)
        labeled("Launched model", node.launchedModel ?? "not recorded")
        labeled("Launched effort", node.launchedEffort ?? "not recorded")
        labeled("Host", node.hostId ?? "not recorded")
        labeled("Experiment arms", TokenUsageFormatter.experimentArms(node.experimentArms))
        labeled("Created", epoch(node.createdAtEpochS), help: FriendlyDate.absolute(epochSeconds: node.createdAtEpochS))
        labeled("Started", epoch(node.startedAtEpochS), help: FriendlyDate.absolute(epochSeconds: node.startedAtEpochS))
        labeled("Finished", epoch(node.finishedAtEpochS), help: FriendlyDate.absolute(epochSeconds: node.finishedAtEpochS))
        if let url = node.prUrl, let parsed = URL(string: url) {
            Link("Pull request", destination: parsed)
        }
        if let measurement = node.measurement {
            measurementBlock(
                "Tokens",
                measurement,
                containsGross: node.containsGross,
                dominantCaveat: node.dominantCaveat
            )
        }
        coordinatorContextBlock
        let caveats = TokenUsageFormatter.uniqueCaveats(node.caveats)
        if !caveats.isEmpty {
            Text("Caveats")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            ForEach(caveats, id: \.code) { caveat in
                Text(TokenUsageFormatter.caveatSentence(caveat))
                    .font(.callout)
            }
        }
    }

    @ViewBuilder
    private var runInspector: some View {
        TokenUsageToolCallInspector(calls: node.runToolCalls)
        Divider()
        labeled("Status", node.status)
        labeled("Model", node.model)
        if node.hasCredits {
            Text("Credits")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text(TokenUsageFormatter.creditsCell(for: node))
                .font(.callout.monospacedDigit())
        }
        labeled("Host", node.hostId ?? "not recorded")
        labeled("Experiment arms", TokenUsageFormatter.experimentArms(node.experimentArms))
        labeled("Rounds", TokenUsageFormatter.recordedCount(node.rounds).display)
        labeled("Peak context", TokenUsageFormatter.recordedCount(node.peakContextTokens).display)
        labeled("Compactions", TokenUsageFormatter.recordedCount(node.compactions).display)
        labeled("First-call context", TokenUsageFormatter.recordedCount(node.firstCallContextTokens).display)
        labeled("First-call cache write", TokenUsageFormatter.recordedCount(node.firstCallCacheWriteTokens).display)
        coordinatorContextBlock
        labeled("Active time", node.activeTimeDisplay)
        if !node.caveats.isEmpty {
            Text("Caveats")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            ForEach(Array(node.caveats.enumerated()), id: \.offset) { _, caveat in
                Text(TokenUsageFormatter.caveatSentence(caveat))
                    .font(.callout)
                    .foregroundStyle(caveat.code == "overlapping_execution" ? .orange : .primary)
            }
        }
        labeled("Usage unavailable", node.usageUnavailable ?? "not recorded")
        if let tokens = node.tokens, let coverage = node.coverage {
            Text("Token classes")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            classRow("Input", tokens.input, coverage)
            classRow("Output", tokens.output, coverage)
            classRow("Cache write", tokens.cacheCreation, coverage)
            classRow("Cache write (5m)", tokens.cacheCreation5m, coverage)
            classRow("Cache write (1h)", tokens.cacheCreation1h, coverage)
            classRow("Cache read", tokens.cacheRead, coverage)
        }
        if !node.models.isEmpty {
            Text("Per model")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            ForEach(node.models, id: \.model) { model in
                Text(model.model)
                    .font(.callout.monospaced())
            }
        }
        if let usd = estimateUsdFigure {
            usd
        }
    }

    private var estimateUsdFigure: Text? {
        TokenUsageFormatter.usd(node: node).map { Text($0.display) }
    }

    private func classRow(_ title: String, _ value: Int64?, _ coverage: RunCoverage) -> some View {
        let figure = TokenUsageFormatter.tokenClass(
            value,
            coverage: coverage,
            spansCaptureBoundary: spansCaptureBoundary
        )
        return HStack {
            Text(title)
            Spacer()
            Text(figure.display)
                .foregroundStyle(figure.isUnknown ? .secondary : .primary)
                .monospacedDigit()
        }
    }

    /// Preserve the inspector's concise estimate; subscription detail is shown elsewhere.
    static func usdFigure(_ measurement: CostMeasurement) -> TokenUsageFormatter.Figure? {
        TokenUsageFormatter.usd(
            estimated: measurement.estimatedUsd,
            partial: measurement.estimatedUsdPartial,
            unpriceableCause: nil,
            unpricedCauses: measurement.unpricedCauses,
            unpricedShare: measurement.unpricedTokenShare,
            creditDerived: measurement.creditDerivedUsd
        )
    }

    private func measurementBlock(
        _ title: String,
        _ measurement: CostMeasurement,
        containsGross: Bool,
        dominantCaveat: String?,
        emphasize: Bool = false
    ) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text(TokenUsageFormatter.measurementTotal(
                measurement,
                spansCaptureBoundary: spansCaptureBoundary,
                containsGross: containsGross,
                dominantCaveat: dominantCaveat
            ).display)
                .font(emphasize ? .title3.weight(.semibold) : .body)
                .monospacedDigit()
            Text(TokenUsageFormatter.runsRatio(
                measured: measurement.runsMeasured,
                total: measurement.runsTotal,
                creditBilled: measurement.runsExcludedCreditBilled
            ))
                .font(.caption)
                .foregroundStyle(.secondary)
            if measurement.hasCredits {
                Text(TokenUsageFormatter.measurementCreditsCell(measurement))
                    .font(.callout.monospacedDigit())
                ForEach(TokenUsageFormatter.creditTotalsSummary(measurement.providerCredits), id: \.self) { line in
                    Text(line)
                        .font(.caption.monospacedDigit())
                }
            }
            if let usd = Self.usdFigure(measurement) {
                Text(usd.display)
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(usd.isUnknown ? .secondary : .primary)
            }
        }
    }

    private func labeled(_ title: String, _ value: String, help: String? = nil) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text(value)
                .font(.callout)
                .textSelection(.enabled)
                .help(help ?? "")
        }
    }

    private func epoch(_ value: Int64?) -> String {
        FriendlyDate.format(epochSeconds: value) ?? "—"
    }
}

/// Walks the hosted Table's NSOutlineView after a capture scene loads so a
/// revision chain is actually expanded in the screenshot.
private struct TokenUsageOutlineExpander: NSViewRepresentable {
    var expand: Bool

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        view.setFrameSize(.zero)
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {
        guard expand else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) {
            var window: NSWindow? = nsView.window
            if window == nil {
                window = NSApp.windows.first { $0.title.contains("Token Usage") }
            }
            guard let content = window?.contentView else { return }
            TokenUsageCapture.expandOutlines(in: content)
        }
    }
}
