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
            VStack(alignment: .leading, spacing: 18) {
                if showAppLocalSection {
                    AppFeatureFlagsSection(visibleKeys: visibleAppLocalKeys)
                }
                if store.featureFlags.isEmpty && !query.isActive {
                    emptyEngineState
                } else if groupedFlags.isEmpty && !showAppLocalSection {
                    emptyFilterState
                } else {
                    ForEach(groupedFlags, id: \.0) { (category, flagsInCategory) in
                        FeatureFlagSection(
                            category: category,
                            flags: flagsInCategory,
                            experiments: store.featureFlagExperiments,
                            referenceDate: referenceDate
                        ) { name, enabled in
                            store.setFeatureFlag(name: name, enabled: enabled)
                        }
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(14)
        }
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

/// Section for app-local feature flags (stored in UserDefaults via @AppStorage,
/// not engine state). These take effect immediately without a restart.
private struct AppFeatureFlagsSection: View {
    let visibleKeys: Set<String>
    /// Master switch for [[MainThreadStallMonitor]]. Default off = zero cost
    /// (no timers, no watchdog queue). Live start/stop is applied by
    /// AppDelegate's UserDefaults observer — no relaunch required.
    @AppStorage(MainThreadStallMonitor.enabledKey, store: BossDefaults.store) private var stallMonitoring: Bool = false
    @AppStorage(EngineProcessController.lockRecoveryEnabledKey, store: BossDefaults.store) private var lockRecoveryEnabled: Bool = true

    static let flagDescription =
        "Main-thread hang watchdog. When ON, samples heartbeats and records stalls with backtraces (UI Stalls window, Cmd-Shift-U). Default OFF: no timers and no watchdog queue."

    static let lockRecoveryDescription =
        "When engine launch fails because the instance lock is held, adopt a healthy compatible lock holder or retry with backoff. Default ON."

    private var showStallMonitoring: Bool {
        visibleKeys.contains(MainThreadStallMonitor.enabledKey)
    }

    private var showLockRecovery: Bool {
        visibleKeys.contains(EngineProcessController.lockRecoveryEnabledKey)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("APP (LOCAL)")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
                .tracking(0.5)
            VStack(spacing: 0) {
                if showStallMonitoring {
                    appFlagRow(
                        name: MainThreadStallMonitor.enabledKey,
                        description: Self.flagDescription,
                        defaultEnabled: false,
                        isOn: $stallMonitoring
                    )
                }
                if showStallMonitoring && showLockRecovery {
                    Divider()
                        .padding(.leading, 12)
                }
                if showLockRecovery {
                    appFlagRow(
                        name: EngineProcessController.lockRecoveryEnabledKey,
                        description: Self.lockRecoveryDescription,
                        defaultEnabled: true,
                        isOn: $lockRecoveryEnabled
                    )
                }
            }
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(Color.gray.opacity(0.06))
            )
        }
    }

    @ViewBuilder
    private func appFlagRow(
        name: String,
        description: String,
        defaultEnabled: Bool,
        isOn: Binding<Bool>
    ) -> some View {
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

private struct FeatureFlagSection: View {
    let category: String
    let flags: [FeatureFlag]
    let experiments: [ExperimentListEntry]
    let referenceDate: Date?
    let onToggle: (String, Bool) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(category.uppercased())
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
                .tracking(0.5)
            VStack(spacing: 0) {
                ForEach(Array(flags.enumerated()), id: \.element.name) { idx, flag in
                    if idx > 0 {
                        Divider().padding(.leading, 12)
                    }
                    FeatureFlagRow(flag: flag, experiments: experiments, referenceDate: referenceDate) { enabled in
                        onToggle(flag.name, enabled)
                    }
                }
            }
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(Color.gray.opacity(0.06))
            )
        }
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
                        if let referenceDate {
                            durationText(now: referenceDate)
                        } else {
                            TimelineView(.periodic(from: .now, by: 60)) { context in
                                durationText(now: context.date)
                            }
                        }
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
        if let label = FeatureFlagDuration.label(for: flag, now: now) {
            Text(label)
                .font(.caption2)
                .foregroundStyle(.secondary)
                .help(FeatureFlagDuration.tooltip(for: flag) ?? "")
        }
    }
}
