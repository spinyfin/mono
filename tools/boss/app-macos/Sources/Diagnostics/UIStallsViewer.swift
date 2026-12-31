import AppKit
import Combine
import SwiftUI

/// In-app surface for the main-thread stall log (the shake's "reviewing
/// stalls shouldn't require attaching Instruments"). Lists recent stalls
/// recorded by [[MainThreadStallMonitor]] with a since-window filter, an
/// expandable backtrace per row, and a "Copy UI stall log" button that
/// drops the plain-text report onto the pasteboard.
///
/// The log is a plain `@unchecked Sendable` class rather than an
/// `ObservableObject`, so this view polls a snapshot on a timer (the
/// same approach [[MetricsViewer]] uses for engine counters).
///
/// Backtraces are stored as raw addresses on each [[StallRecord]] and
/// symbolicated lazily here (and on export) — never on the capture path.
struct UIStallsViewer: View {
    @AppStorage("boss.uiStalls.visible", store: BossDefaults.store) private var isOpen = false
    /// Same `UserDefaults` key [[FeatureFlagsViewer]]'s Settings → Feature
    /// Flags row binds — the single source of truth for the master switch.
    /// AppDelegate observes this key and calls
    /// `MainThreadStallMonitor.applyEnabledFromDefaults` live, so toggling
    /// it here starts/stops the watchdog immediately, and toggling it in
    /// Settings while this pane is open updates this control too.
    @AppStorage(MainThreadStallMonitor.enabledKey, store: BossDefaults.store) private var monitoringEnabled = false
    @State private var records: [StallRecord] = []
    @State private var window: SinceWindow = .fiveMinutes
    @State private var expanded: Set<UUID> = []
    /// Memo of symbolicated frames per record id so expand/collapse and
    /// the 1 Hz poll do not re-enter `dladdr` for the same stall.
    @State private var symbolicatedCache: [UUID: [String]] = [:]
    @State private var windowVisible = true

    private let pollTimer = Timer.publish(every: 1, on: .main, in: .common).autoconnect()

    enum SinceWindow: String, CaseIterable, Identifiable {
        case oneMinute = "1m"
        case fiveMinutes = "5m"
        case fifteenMinutes = "15m"
        case all = "All"
        var id: String { rawValue }
        var seconds: TimeInterval? {
            switch self {
            case .oneMinute: 60
            case .fiveMinutes: 300
            case .fifteenMinutes: 900
            case .all: nil
            }
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            content
        }
        .frame(minWidth: 620, minHeight: 420)
        .onAppear { isOpen = true; refresh() }
        .onDisappear { isOpen = false }
        .onReceive(pollTimer) { _ in
            guard windowVisible else { return }
            refresh()
        }
        .onChange(of: window) { _, _ in
            guard windowVisible else { return }
            refresh()
        }
        .onChange(of: windowVisible) { _, visible in
            if visible { refresh() }
        }
        .background(
            WindowVisibilityProbe { visible in windowVisible = visible }
                .frame(width: 0, height: 0)
                .allowsHitTesting(false)
        )
    }

    private var header: some View {
        HStack(spacing: 12) {
            Text("UI Stalls")
                .font(.headline)
            Picker("Since", selection: $window) {
                ForEach(SinceWindow.allCases) { Text($0.rawValue).tag($0) }
            }
            .pickerStyle(.segmented)
            .fixedSize()
            Toggle("Enable stall monitoring", isOn: $monitoringEnabled)
                .toggleStyle(.switch)
            Spacer()
            Text("\(records.count) stall\(records.count == 1 ? "" : "s")")
                .font(.caption)
                .foregroundStyle(.secondary)
            Button {
                copyReport()
            } label: {
                Label("Copy UI stall log", systemImage: "doc.on.clipboard")
            }
            .help("Copy the plain-text stall report for the selected window")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    @ViewBuilder
    private var content: some View {
        if records.isEmpty {
            emptyState
        } else {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    // Newest first.
                    ForEach(records.reversed()) { rec in
                        StallRow(
                            record: rec,
                            isExpanded: expanded.contains(rec.id),
                            // Body only reads the cache — never symbolicating or
                            // writing @State during view evaluation.
                            frames: expanded.contains(rec.id) ? symbolicatedCache[rec.id] : nil
                        ) { toggle(rec) }
                        Divider().padding(.leading, 14)
                    }
                }
                .padding(.vertical, 4)
            }
        }
    }

    @ViewBuilder
    private var emptyState: some View {
        if monitoringEnabled {
            monitoringOnEmptyState
        } else {
            monitoringOffEmptyState
        }
    }

    private var monitoringOnEmptyState: some View {
        VStack(spacing: 10) {
            Image(systemName: "checkmark.seal")
                .font(.largeTitle)
                .foregroundStyle(.green)
            Text("Watching — no stalls in the last \(window.rawValue)")
                .font(.headline)
            Text("The main-thread watchdog is running and records here whenever a heartbeat lands more than \(Int(MainThreadStallMonitor.shared.thresholdMs)) ms late. An empty list for this window means the UI stayed responsive.")
                .multilineTextAlignment(.center)
                .foregroundStyle(.secondary)
                .frame(maxWidth: 420)
        }
        .padding()
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var monitoringOffEmptyState: some View {
        VStack(spacing: 10) {
            Image(systemName: "pause.circle")
                .font(.largeTitle)
                .foregroundStyle(.secondary)
            Text("Stall monitoring is off")
                .font(.headline)
            Text("Off is the default — zero cost, no timers. Turn it on to start the main-thread watchdog and see stalls here as they occur.")
                .multilineTextAlignment(.center)
                .foregroundStyle(.secondary)
                .frame(maxWidth: 420)
        }
        .padding()
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private func refresh() {
        let log = MainThreadStallMonitor.shared.log
        if let seconds = window.seconds {
            records = log.recent(since: Date().addingTimeInterval(-seconds))
        } else {
            records = log.snapshot()
        }
        // Drop cache/expansion for stalls that left the window (age-out or
        // since-filter tighten). Leaving `expanded` set while clearing the
        // cache produces a false "No backtrace captured" for still-expanded
        // rows after a widen, because body only *reads* the cache.
        let live = Set(records.map(\.id))
        symbolicatedCache = symbolicatedCache.filter { live.contains($0.key) }
        expanded = expanded.intersection(live)
        // Defensive re-seed: any still-expanded live row missing a cache
        // entry is filled on the refresh/action path (never in `body`).
        for rec in records where expanded.contains(rec.id) && symbolicatedCache[rec.id] == nil {
            symbolicatedCache[rec.id] = rec.symbolicatedBacktrace()
        }
    }

    /// Expand/collapse handler. Symbolication runs here (action path),
    /// never during `body` evaluation — mutating `@State` mid-body is
    /// undefined in SwiftUI and can re-enter layout.
    private func toggle(_ rec: StallRecord) {
        let id = rec.id
        if expanded.contains(id) {
            expanded.remove(id)
            return
        }
        expanded.insert(id)
        if symbolicatedCache[id] == nil {
            symbolicatedCache[id] = rec.symbolicatedBacktrace()
        }
    }

    private func copyReport() {
        let text = StallLog.formattedDump(records)
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(text, forType: .string)
    }
}

struct StallRow: View {
    let record: StallRecord
    let isExpanded: Bool
    /// Symbolicated frames when expanded; `nil` while collapsed so the
    /// parent defers `dladdr` until the row is opened.
    let frames: [String]?
    let onToggle: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            FullRowDisclosureHeader(isExpanded: Binding(get: { isExpanded }, set: { _ in onToggle() })) {
                HStack(alignment: .firstTextBaseline, spacing: 10) {
                    Text(String(format: "≥%.0f ms", record.durationMs))
                        .font(.system(.body, design: .monospaced).weight(.semibold))
                        .foregroundStyle(durationColor)
                    Text(record.context)
                        .font(.callout)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer()
                    Text(FriendlyDate.logTime(date))
                        .help(FriendlyDate.absolute(date))
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                        .monospacedDigit()
                }
            }
            .buttonStyle(.plain)

            if isExpanded {
                let shown = frames ?? []
                if shown.isEmpty {
                    Text("No backtrace captured (the frame walk failed — see MainThreadBacktrace).")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .padding(.leading, 24)
                } else {
                    Text(shown.joined(separator: "\n"))
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(8)
                        .background(Color.secondary.opacity(0.08))
                        .clipShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
                        .padding(.leading, 24)
                }
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .contentShape(Rectangle())
    }

    private var durationColor: Color {
        if record.durationMs >= 1000 { return .red }
        if record.durationMs >= 500 { return .orange }
        return .yellow
    }

    private var date: Date {
        Date(timeIntervalSince1970: Double(record.tsEpochMs) / 1000.0)
    }
}
