import AppKit
import Combine
import SwiftUI

/// In-app surface for the default-on main-thread responsiveness and stall log.
/// Lists recent stalls recorded by [[MainThreadStallMonitor]] with a
/// since-window filter, responsible screen/panel, ongoing status, metadata
/// (version, CPU, load, chat items/mounted rows), an expandable backtrace per
/// row, and a "Copy UI stall log" button.
struct UIStallsViewer: View {
    let log: StallLog
    @AppStorage("boss.uiStalls.visible", store: BossDefaults.store) private var isOpen = false
    @AppStorage(MainThreadStallMonitor.enabledKey, store: BossDefaults.store)
    private var storedMonitoringEnabled = true
    private let monitoringEnabledOverride: Bool?
    @State private var records: [StallRecord] = []
    @State private var window: SinceWindow = .fiveMinutes
    @State private var expanded: Set<UUID>
    /// Memo of symbolicated frames per record id so expand/collapse and
    /// the 1 Hz poll do not re-enter `dladdr` for the same stall.
    @State private var symbolicatedCache: [UUID: [String]] = [:]

    private var monitoringEnabled: Bool {
        monitoringEnabledOverride ?? storedMonitoringEnabled
    }

    init(
        log: StallLog = MainThreadStallMonitor.shared.log,
        initialExpanded: Set<UUID> = [],
        monitoringEnabledOverride: Bool? = nil
    ) {
        self.log = log
        self.monitoringEnabledOverride = monitoringEnabledOverride
        _expanded = State(initialValue: initialExpanded)
    }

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
        .onReceive(pollTimer) { _ in refresh() }
        .onChange(of: window) { _, _ in refresh() }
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
            HStack(spacing: 5) {
                Circle()
                    .fill(monitoringEnabled ? Color.green : Color.secondary.opacity(0.6))
                    .frame(width: 7, height: 7)
                Text(monitoringEnabled ? "Recording" : "Off")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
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
            VStack(spacing: 0) {
                if !monitoringEnabled {
                    HStack(spacing: 8) {
                        Image(systemName: "pause.circle.fill")
                            .foregroundStyle(.secondary)
                        Text("Recording is off. Turn on \(MainThreadStallMonitor.enabledKey) in Settings → Feature Flags (App, local) to resume.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Spacer()
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 8)
                    .background(Color.secondary.opacity(0.08))
                    Divider()
                }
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
    }

    private var emptyState: some View {
        VStack(spacing: 10) {
            if monitoringEnabled {
                Image(systemName: "checkmark.seal")
                    .font(.largeTitle)
                    .foregroundStyle(.green)
                Text("Watching — no stalls in the last \(window.rawValue)")
                    .font(.headline)
                Text("Responsiveness monitoring is on and records a minute summary plus any freeze over \(Int(MainThreadStallMonitor.shared.thresholdMs)) ms. Turn it off in Settings → Feature Flags (App, local) with \(MainThreadStallMonitor.enabledKey).")
                    .multilineTextAlignment(.center)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: 460)
            } else {
                Image(systemName: "pause.circle")
                    .font(.largeTitle)
                    .foregroundStyle(.secondary)
                Text("Recording is off")
                    .font(.headline)
                Text("Turn on \(MainThreadStallMonitor.enabledKey) in Settings → Feature Flags (App, local) to resume recording minute summaries and freezes. While off, no heartbeat or watchdog timers run and no watchdog queue is created.")
                    .multilineTextAlignment(.center)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: 460)
            }
        }
        .padding()
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private func refresh() {
        if let seconds = window.seconds {
            records = log.recent(since: Date().addingTimeInterval(-seconds))
        } else {
            records = log.snapshot()
        }
        let live = Set(records.map(\.id))
        symbolicatedCache = symbolicatedCache.filter { live.contains($0.key) }
        expanded = expanded.intersection(live)
        for rec in records where expanded.contains(rec.id) && symbolicatedCache[rec.id] == nil {
            symbolicatedCache[rec.id] = rec.symbolicatedBacktrace()
        }
    }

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
                    Text(durationLabel)
                        .font(.system(.body, design: .monospaced).weight(.semibold))
                        .foregroundStyle(durationColor)
                    if record.ongoing {
                        Text("ongoing")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.white)
                            .padding(.horizontal, 5)
                            .padding(.vertical, 1)
                            .background(Color.red, in: Capsule())
                    }
                    Text(record.displayLocation)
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
                if let meta = metadataLine {
                    Text(meta)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                        .padding(.leading, 24)
                }
                let shown = frames ?? []
                if shown.isEmpty {
                    let message: String = if let reason = record.stackOmittedReason {
                        "No backtrace captured (\(reason))."
                    } else {
                        "No backtrace captured (the frame walk failed — see MainThreadBacktrace)."
                    }
                    Text(message)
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

    private var durationLabel: String {
        record.ongoing
            ? String(format: "≥%.0f ms", record.durationMs)
            : String(format: "%.0f ms", record.durationMs)
    }

    private var metadataLine: String? {
        var parts: [String] = []
        if let v = record.appVersion, !v.isEmpty { parts.append("v\(v)") }
        if let cpuPct = record.mainCpuPct { parts.append(String(format: "main CPU %.0f%%", cpuPct)) }
        if let load = record.loadAvg1m {
            if let procs = record.processors {
                parts.append(String(format: "load %.2f (%d cores)", load, procs))
            } else {
                parts.append(String(format: "load %.2f", load))
            }
        }
        if let items = record.chatItems, items > 0 {
            if let mounted = record.mountedChatRows {
                parts.append("chat \(items) items / \(mounted) mounted")
            } else {
                parts.append("chat \(items) items")
            }
        }
        if let agents = record.agents, let tasks = record.tasks {
            parts.append("\(agents) agents · \(tasks) tasks")
        }
        return parts.isEmpty ? nil : parts.joined(separator: "  ·  ")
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
