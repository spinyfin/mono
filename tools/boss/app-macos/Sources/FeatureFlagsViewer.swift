import SwiftUI

/// Debug pane that lists every engine feature flag and lets the human
/// flip its value without rebuilding the engine.
///
/// The pane is read/write — the toggle sends a `set_feature_flag` RPC
/// and renders an in-flight indicator until the engine's
/// `feature_flag_set` echo lands. Optimistic UI patches mean the
/// toggle feels instantaneous; engine errors surface via the standard
/// `work_error` channel.
struct FeatureFlagsViewer: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    private let initialQuery: FeatureFlagFilter.Query
    private let refreshOnAppear: Bool
    private let referenceDate: Date?
    @State private var store: FeatureFlagsStore?

    init(
        initialQuery: FeatureFlagFilter.Query = FeatureFlagFilter.Query(),
        refreshOnAppear: Bool = true,
        referenceDate: Date? = nil
    ) {
        self.initialQuery = initialQuery
        self.refreshOnAppear = refreshOnAppear
        self.referenceDate = referenceDate
    }

    var body: some View {
        Group {
            if let store {
                FeatureFlagsPageBoundary(
                    store: store,
                    initialQuery: initialQuery,
                    refreshOnAppear: refreshOnAppear,
                    referenceDate: referenceDate
                )
                .equatable()
            } else {
                Color.clear.onAppear {
                    store = FeatureFlagsStore(model: chatModel)
                }
            }
        }
    }
}

/// Equatable boundary so a parent that observes the broader settings model
/// does not re-evaluate the Feature Flags page on unrelated publishes. Flag
/// state updates still reach the page through its own store observation.
struct FeatureFlagsPageBoundary: View, @MainActor Equatable {
    let store: FeatureFlagsStore
    let initialQuery: FeatureFlagFilter.Query
    let refreshOnAppear: Bool
    let referenceDate: Date?

    var body: some View {
        FeatureFlagsPage(
            store: store,
            initialQuery: initialQuery,
            refreshOnAppear: refreshOnAppear,
            referenceDate: referenceDate
        )
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.store === rhs.store
            && lhs.initialQuery == rhs.initialQuery
            && lhs.refreshOnAppear == rhs.refreshOnAppear
            && lhs.referenceDate == rhs.referenceDate
    }
}

/// The Feature Flags settings page. It observes only [[FeatureFlagsStore]],
/// not the whole `ChatViewModel`.
struct FeatureFlagsPage: View {
    @ObservedObject var store: FeatureFlagsStore
    @AppStorage(MainThreadStallMonitor.enabledKey, store: BossDefaults.store)
    private var stallMonitoring: Bool = false
    @AppStorage(EngineProcessController.lockRecoveryEnabledKey, store: BossDefaults.store)
    private var lockRecoveryEnabled: Bool = true
    @FocusState private var searchFocused: Bool
    @State private var query: FeatureFlagFilter.Query
    private let refreshOnAppear: Bool
    private let referenceDate: Date?

    init(
        store: FeatureFlagsStore,
        initialQuery: FeatureFlagFilter.Query = FeatureFlagFilter.Query(),
        refreshOnAppear: Bool = true,
        referenceDate: Date? = nil
    ) {
        self.store = store
        self.refreshOnAppear = refreshOnAppear
        self.referenceDate = referenceDate
        _query = State(initialValue: initialQuery)
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            filterBar
            FlagCleanupFiledNoticeBar()
            Divider()
            content
        }
        .background {
            Button("Find flags") { searchFocused = true }
                .keyboardShortcut("f", modifiers: .command)
                .hidden()
                .accessibilityHidden(true)
        }
        .background {
            WindowVisibilityProbe { visible in
                store.setWindowVisible(visible)
            }
            .frame(width: 0, height: 0)
            .allowsHitTesting(false)
        }
        .environmentObject(store)
        .onAppear {
            if refreshOnAppear {
                store.refreshFeatureFlags()
            }
        }
        .onDisappear { store.clearFiledFlagCleanupNotice() }
    }

    private var header: some View {
        HStack(spacing: 12) {
            Text("Feature Flags")
                .font(.headline)
            Spacer()
            Text(countLabel)
                .font(.caption)
                .foregroundStyle(.secondary)
            Button(action: { store.refreshFeatureFlags() }) {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.borderless)
            .help("Re-read flags from the engine")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    private var filterBar: some View {
        HStack(spacing: 8) {
            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass")
                    .foregroundStyle(.secondary)
                TextField("Filter flags", text: $query.text)
                    .textFieldStyle(.plain)
                    .focused($searchFocused)
                    .onExitCommand { query.text = "" }
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 5)
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(Color.gray.opacity(0.12))
            )

            filterChip("Overridden", isOn: $query.overriddenOnly)
            filterChip("Experiments", isOn: $query.experimentsOnly)
        }
        .padding(.horizontal, 14)
        .padding(.bottom, 10)
    }

    private func filterChip(_ title: String, isOn: Binding<Bool>) -> some View {
        Toggle(title, isOn: isOn)
            .toggleStyle(.button)
            .controlSize(.small)
    }

    @ViewBuilder
    private var content: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(listEntries) { entry in
                    switch entry {
                    case .header(let title, let isFirst):
                        sectionHeader(title)
                            .padding(.top, isFirst ? 0 : 18)
                            .padding(.bottom, 10)
                    case .appLocal(let name, let index, let count):
                        groupedRow(index: index, count: count) {
                            AppLocalFlagRow(name: name)
                        }
                    case .flag(let flag, let index, let count):
                        groupedRow(index: index, count: count) {
                            FeatureFlagRow(
                                flag: flag,
                                experiments: store.featureFlagExperiments,
                                referenceDate: referenceDate
                            ) { enabled in
                                store.setFeatureFlag(name: flag.name, enabled: enabled)
                            }
                        }
                    }
                }
                if store.featureFlags.isEmpty && !query.isActive {
                    emptyEngineState.padding(.top, showAppLocalSection ? 18 : 0)
                } else if groupedFlags.isEmpty && !showAppLocalSection {
                    emptyFilterState
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(14)
        }
    }

    private enum ListEntry: Identifiable {
        case header(String, isFirst: Bool)
        case appLocal(name: String, index: Int, count: Int)
        case flag(FeatureFlag, index: Int, count: Int)

        var id: String {
            switch self {
            case .header(let title, _): return "header:\(title)"
            case .appLocal(let name, _, _): return "app:\(name)"
            case .flag(let flag, _, _): return "flag:\(flag.name)"
            }
        }
    }

    private var listEntries: [ListEntry] {
        var entries: [ListEntry] = []
        var isFirst = true
        if showAppLocalSection {
            entries.append(.header("APP (LOCAL)", isFirst: true))
            isFirst = false
            let keys = appLocalKeysInOrder
            for (index, name) in keys.enumerated() {
                entries.append(.appLocal(name: name, index: index, count: keys.count))
            }
        }
        if store.featureFlags.isEmpty && !query.isActive { return entries }
        if groupedFlags.isEmpty { return entries }
        for (category, flags) in groupedFlags {
            entries.append(.header(category, isFirst: isFirst))
            isFirst = false
            for (index, flag) in flags.enumerated() {
                entries.append(.flag(flag, index: index, count: flags.count))
            }
        }
        return entries
    }

    private var appLocalKeysInOrder: [String] {
        appLocalCandidates.map(\.name).filter { visibleAppLocalKeys.contains($0) }
    }

    private func sectionHeader(_ category: String) -> some View {
        Text(category.uppercased())
            .font(.caption.weight(.semibold))
            .foregroundStyle(.secondary)
            .tracking(0.5)
            .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func groupedRow<Row: View>(index: Int, count: Int, @ViewBuilder row: () -> Row) -> some View {
        VStack(spacing: 0) {
            if index > 0 {
                Divider().padding(.leading, 12)
            }
            row()
        }
        .background(
            UnevenRoundedRectangle(
                topLeadingRadius: index == 0 ? 8 : 0,
                bottomLeadingRadius: index == count - 1 ? 8 : 0,
                bottomTrailingRadius: index == count - 1 ? 8 : 0,
                topTrailingRadius: index == 0 ? 8 : 0,
                style: .continuous
            )
            .fill(Color.gray.opacity(0.06))
        )
    }

    /// Flags grouped by category after the live filter. Order is the
    /// registry's first-seen category order, unchanged by refresh.
    private var groupedFlags: [(String, [FeatureFlag])] {
        FeatureFlagFilter.grouped(visibleItems, query: FeatureFlagFilter.Query())
    }

    private var visibleItems: [FeatureFlag] {
        FeatureFlagFilter.items(store.featureFlags, experiments: store.featureFlagExperiments, query: query)
    }

    private var matchedEngineCount: Int {
        visibleItems.count
    }

    private var countLabel: String {
        FeatureFlagFilter.countLabel(
            matched: matchedEngineCount,
            total: FeatureFlagFilter.items(store.featureFlags, experiments: store.featureFlagExperiments,
                                           query: FeatureFlagFilter.Query()).count,
            filterActive: query.isActive
        )
    }

    private var visibleAppLocalKeys: Set<String> {
        Set(appLocalCandidates.filter { FeatureFlagFilter.matches($0, query: query) }.map(\.name))
    }

    private var showAppLocalSection: Bool {
        !visibleAppLocalKeys.isEmpty
    }

    private var appLocalCandidates: [FeatureFlagFilter.Candidate] {
        [
            FeatureFlagFilter.Candidate(
                name: MainThreadStallMonitor.enabledKey,
                description: AppFeatureFlagsSection.flagDescription,
                category: "app (local)",
                defaultEnabled: false,
                enabled: stallMonitoring
            ),
            FeatureFlagFilter.Candidate(
                name: EngineProcessController.lockRecoveryEnabledKey,
                description: AppFeatureFlagsSection.lockRecoveryDescription,
                category: "app (local)",
                defaultEnabled: true,
                enabled: lockRecoveryEnabled
            ),
        ]
    }

    private var emptyEngineState: some View {
        VStack(spacing: 10) {
            Text("No engine feature flags registered")
                .font(.headline)
            Text("The engine returned an empty flag set. This is unexpected — the registry should contain at least one entry. Try Refresh, or check the engine log.")
                .multilineTextAlignment(.center)
                .foregroundStyle(.secondary)
                .frame(maxWidth: 420)
        }
        .padding()
        .frame(maxWidth: .infinity)
    }

    private var emptyFilterState: some View {
        VStack(spacing: 10) {
            Text("No flags match this filter")
                .font(.headline)
            Text("Try a different name, or clear the search and quick filters. Refresh keeps the filter in place.")
                .multilineTextAlignment(.center)
                .foregroundStyle(.secondary)
                .frame(maxWidth: 420)
        }
        .padding()
        .frame(maxWidth: .infinity)
    }
}

enum AppFeatureFlagsSection {
    static let flagDescription =
        "Main-thread hang watchdog. When ON, samples heartbeats and records stalls with backtraces (UI Stalls window, Cmd-Shift-U). Default OFF: no timers and no watchdog queue."

    static let lockRecoveryDescription =
        "When engine launch fails because the instance lock is held, adopt a healthy compatible lock holder or retry with backoff. Default ON."
}

/// One app-local flag row. Kept as its own view so it can be a direct
/// `LazyVStack` child next to engine flag rows.
private struct AppLocalFlagRow: View {
    let name: String
    @AppStorage(MainThreadStallMonitor.enabledKey, store: BossDefaults.store) private var stallMonitoring: Bool = false
    @AppStorage(EngineProcessController.lockRecoveryEnabledKey, store: BossDefaults.store) private var lockRecoveryEnabled: Bool = true

    private var isStall: Bool { name == MainThreadStallMonitor.enabledKey }
    private var description: String {
        isStall ? AppFeatureFlagsSection.flagDescription : AppFeatureFlagsSection.lockRecoveryDescription
    }
    private var defaultEnabled: Bool { !isStall }
    private var isOn: Binding<Bool> {
        isStall ? $stallMonitoring : $lockRecoveryEnabled
    }

    var body: some View {
        HStack(alignment: .top, spacing: 14) {
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    Text(name)
                        .font(.system(.body, design: .monospaced).weight(.semibold))
                        .textSelection(.enabled)
                    if isOn.wrappedValue != defaultEnabled {
                        Text("override")
                            .font(.caption2.weight(.semibold))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .fill(Color.accentColor.opacity(0.2))
                            )
                            .foregroundStyle(Color.accentColor)
                    }
                }
                Text(description)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                Text("default: \(defaultEnabled ? "ON" : "OFF")")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            }
            Spacer(minLength: 8)
            FlagCleanupButton(name: name, appLocalEnabled: isOn.wrappedValue)
            Toggle("", isOn: isOn)
                .labelsHidden()
                .toggleStyle(.switch)
                .padding(.top, 2)
        }
        .padding(12)
    }
}

enum FeatureFlagExperimentState {
    enum Mode: String, CaseIterable {
        case off, split, all

        var label: String {
            switch self {
            case .off: return "Off"
            case .split: return "A/B"
            case .all: return "On"
            }
        }

        var requestState: String { rawValue }
    }

    static func options(splits: Bool) -> [Mode] {
        Mode.allCases.filter { splits || $0 != .split }
    }

    static func selection(flag: FeatureFlag, flags: [FeatureFlag]) -> String {
        guard flag.enabled else { return "off" }
        return flags.first { $0.name == "\(flag.name)_ab_split" }?.enabled == true ? "split" : "all"
    }

    static func status(_ entry: ExperimentListEntry, flags: [FeatureFlag] = []) -> String {
        if entry.state == "off",
           flags.contains(where: { $0.name == entry.key && $0.enabled }),
           flags.contains(where: { $0.name == "token_experiments" && !$0.enabled }) {
            return "waiting on token_experiments"
        }
        switch entry.state {
        case "held": return "held by \(entry.heldBy ?? "another experiment")"
        case "waiting": return "waiting on \(entry.waitingOn.joined(separator: ", "))"
        case "split": return "A/B · eligible work is split"
        case "all": return "On · all eligible work receives treatment"
        default: return "Off · no work receives treatment"
        }
    }

    /// Badge for an experiment flag that is on but inert because another
    /// experiment in its lane is splitting traffic.
    static func heldByBadge(flagName: String, experiments: [ExperimentListEntry]) -> String? {
        guard let entry = experiments.first(where: { $0.key == flagName }),
              entry.state == "held"
        else {
            return nil
        }
        return "held by \(entry.heldBy ?? "another experiment")"
    }
}

private struct FeatureFlagRow: View {
    @EnvironmentObject private var store: FeatureFlagsStore

    private var experiment: ExperimentListEntry? { experiments.first { $0.key == flag.name } }
    private var isOverridden: Bool {
        flag.enabled != flag.defaultEnabled || (experiment?.splits == true && store.featureFlags.contains {
            $0.name == "\(flag.name)_ab_split" && $0.enabled != $0.defaultEnabled
        })
    }
    let flag: FeatureFlag
    let experiments: [ExperimentListEntry]
    let referenceDate: Date?
    let onToggle: (Bool) -> Void

    var body: some View {
        let _ = FeatureFlagsPageDiagnostics.recordRowEvaluation()
        HStack(alignment: .top, spacing: 14) {
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    Text(flag.name)
                        .font(.system(.body, design: .monospaced).weight(.semibold))
                        .textSelection(.enabled)
                    if isOverridden {
                        Text("override")
                            .font(.caption2.weight(.semibold))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .fill(Color.accentColor.opacity(0.2))
                            )
                            .foregroundStyle(Color.accentColor)
                    }
                    if flag.enabled, flag.capabilityPresent == false {
                        Text("capability absent")
                            .font(.caption2.weight(.semibold))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .fill(Color.orange.opacity(0.2))
                            )
                            .foregroundStyle(Color.orange)
                            .help("This flag is ON but its backing implementation is not compiled into this build — the flag will have no effect.")
                    }
                }
                Text(flag.description)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                if let experiment {
                    Text("Lane: \(experiment.lane ?? "independent") · \(FeatureFlagExperimentState.status(experiment, flags: store.featureFlags))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text("Closed experiments require a new version before restarting with a changed basis.")
                        .font(.caption2)
                        .foregroundStyle(.tertiary)
                }
                HStack(spacing: 6) {
                    Text("default: \(flag.defaultEnabled ? "ON" : "OFF")")
                        .font(.caption2)
                        .foregroundStyle(.tertiary)
                    if flag.stateSinceEpochS != nil {
                        Text("·")
                            .font(.caption2)
                            .foregroundStyle(.tertiary)
                        durationText(now: referenceDate ?? store.now)
                    }
                }
            }
            Spacer(minLength: 8)
            FlagCleanupButton(name: flag.name)
            if let experiment {
                Picker("Experiment state", selection: Binding(
                    get: { FeatureFlagExperimentState.Mode(rawValue: FeatureFlagExperimentState.selection(flag: flag, flags: store.featureFlags)) ?? .off },
                    set: { store.setExperimentState(name: flag.name, state: $0.requestState) }
                )) {
                    ForEach(FeatureFlagExperimentState.options(splits: experiment.splits), id: \.self) { mode in
                        Text(mode.label).tag(mode)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .frame(width: 156)
                .help("Off: no treatment. A/B: split eligible work. On: treat all eligible work.")
            } else {
                Toggle("", isOn: Binding(
                    get: { flag.enabled },
                    set: { newValue in onToggle(newValue) }
                ))
                .labelsHidden()
                .toggleStyle(.switch)
                .padding(.top, 2)
            }
        }
        .padding(12)
    }

    @ViewBuilder
    private func durationText(now: Date) -> some View {
        let _ = FeatureFlagsPageDiagnostics.recordDurationLabelEvaluation()
        if let label = FeatureFlagDuration.label(for: flag, now: now) {
            Text(label)
                .font(.caption2)
                .foregroundStyle(.secondary)
                .background {
                    OnDemandTooltip(label: label) {
                        FeatureFlagDuration.tooltip(for: flag) ?? ""
                    }
                }
                .accessibilityRepresentation {
                    OnDemandTooltip(label: label) {
                        FeatureFlagDuration.tooltip(for: flag) ?? ""
                    }
                }
        }
    }
}

/// Formats detail only when AppKit asks for hover or accessibility help, not when the
/// SwiftUI row body is evaluated.
struct OnDemandTooltip: NSViewRepresentable {
    let label: String
    let makeText: () -> String

    func makeNSView(context: Context) -> TooltipView {
        let view = TooltipView()
        view.makeText = makeText
        view.setAccessibilityElement(true)
        view.setAccessibilityRole(.staticText)
        view.setAccessibilityLabel(label)
        return view
    }

    func updateNSView(_ view: TooltipView, context: Context) {
        view.makeText = makeText
        view.setAccessibilityElement(true)
        view.setAccessibilityRole(.staticText)
        view.setAccessibilityLabel(label)
    }

    final class TooltipView: NSView, NSViewToolTipOwner {
        var makeText: () -> String = { "" }
        override func accessibilityHelp() -> String? { makeText() }

        private var tooltipTag: NSView.ToolTipTag?

        override func setFrameSize(_ newSize: NSSize) {
            super.setFrameSize(newSize)
            refreshTooltipRect()
        }

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            refreshTooltipRect()
        }

        private func refreshTooltipRect() {
            if let tooltipTag {
                removeToolTip(tooltipTag)
                self.tooltipTag = nil
            }
            guard bounds.width > 0, bounds.height > 0 else { return }
            tooltipTag = addToolTip(bounds, owner: self, userData: nil)
        }

        func view(
            _ view: NSView,
            stringForToolTip tag: NSView.ToolTipTag,
            point: NSPoint,
            userData data: UnsafeMutableRawPointer?
        ) -> String {
            makeText()
        }
    }
}
