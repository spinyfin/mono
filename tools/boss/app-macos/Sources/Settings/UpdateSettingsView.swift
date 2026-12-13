import SwiftUI
import UpdateCore

/// "Updates" tab in the Boss Settings window.
///
/// Shows the update mode picker, current version, last-checked time, a
/// manual-check button, and the staged-update status line.
/// Reads and writes through `UpdateModel`; bypasses engine RPC entirely.
struct UpdateSettingsView: View {
    @ObservedObject var model: UpdateModel

    var body: some View {
        Form {
            Section {
                modePicker
            } header: {
                Text("Update Mode")
            }

            Section {
                LabeledContent("Current version", value: currentVersion)
                LabeledContent("Last checked", value: lastCheckedLabel)
                HStack(spacing: 8) {
                    Button("Check Now") {
                        Task { await model.checkNow() }
                    }
                    .disabled(model.isChecking)
                    if model.isChecking {
                        ProgressView()
                            .controlSize(.small)
                        Text("Checking…")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            } header: {
                Text("Status")
            }

            if let status = statusLine {
                Section {
                    HStack(spacing: 6) {
                        Image(systemName: statusIcon)
                            .foregroundStyle(statusColor)
                        Text(status)
                    }
                }
            }

            if let download = downloadStatusLine {
                Section {
                    HStack(spacing: 6) {
                        downloadStatusIcon
                        Text(download)
                    }
                    downloadProgressBar
                }
            }
        }
        .formStyle(.grouped)
        .padding()
    }

    // MARK: - Download status

    /// The download progress bar and its Cancel button, shown only while a download
    /// is in flight.
    /// Determinate when the server reported a content length, indeterminate
    /// otherwise. `EmptyView` for every other state.
    @ViewBuilder
    private var downloadProgressBar: some View {
        if case .downloading(_, let progress) = model.downloadState {
            HStack(spacing: 8) {
                if let fraction = progress.fraction {
                    ProgressView(value: fraction)
                } else {
                    ProgressView()
                }
                Button("Cancel") { model.cancelDownload() }
                    .help("Stop the download and discard the partial download")
            }
        }
    }

    /// Reflects the in-app download/stage step (``UpdateModel/downloadState``) so the
    /// user can see "Automatic" actually downloading and the "will install on quit"
    /// state. `nil` when idle.
    private var downloadStatusLine: String? {
        switch model.downloadState {
        case .idle:
            return nil
        case .downloading(let version, let progress):
            switch progress {
            case .determinate(let fraction):
                let pct = Int((fraction * 100).rounded())
                return pct > 0 ? "Downloading Boss \(version)… \(pct)%" : "Downloading Boss \(version)…"
            case .indeterminate:
                return "Downloading Boss \(version)…"
            case .retrying:
                return "Boss \(version): \(progress.retryNote ?? "Retrying…")"
            }
        case .readyToInstall(let version):
            return "Boss \(version) downloaded — will install on quit or relaunch."
        case .installedPendingRelaunch(let version, let willRelaunch):
            if let cancelled = model.quitCancelledStatusNote(for: version) {
                return cancelled
            }
            return willRelaunch
                ? "Boss \(version) installed — quit to finish; it will relaunch on the new version."
                : "Boss \(version) installed — quit and reopen to finish updating."
        case .failed(let version, let reason):
            return "Download of Boss \(version) failed: \(reason)"
        case .installFailed(let version, let reason):
            return "Install of Boss \(version) failed: \(reason)"
        }
    }

    @ViewBuilder
    private var downloadStatusIcon: some View {
        switch model.downloadState {
        case .downloading:
            ProgressView().controlSize(.small)
        case .readyToInstall, .installedPendingRelaunch:
            Image(systemName: "arrow.down.circle.fill").foregroundStyle(.green)
        case .failed, .installFailed:
            Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.orange)
        case .idle:
            EmptyView()
        }
    }

    // MARK: - Mode picker

    private var modePicker: some View {
        VStack(alignment: .leading, spacing: 8) {
            Picker("", selection: Binding(
                get: { model.mode },
                set: { model.setMode($0) }
            )) {
                Text("Manual only").tag(UpdateMode.manual)
                Text("Notify").tag(UpdateMode.notify)
                Text("Automatic").tag(UpdateMode.automatic)
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            Text(modeDescription)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(.vertical, 2)
    }

    private var modeDescription: String {
        switch model.mode {
        case .manual:
            return "No automatic polling. Use \"Check for Updates…\" in the Boss menu to check on demand."
        case .notify:
            return "Polls every 6 hours and shows a badge in the toolbar when an update is available."
        case .automatic:
            return "Polls every 6 hours. Downloads and installs updates automatically at the next safe boundary (quit or startup)."
        }
    }

    // MARK: - Status rows

    private var currentVersion: String {
        Bundle.main.object(forInfoDictionaryKey: "BossFullVersion") as? String
            ?? Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String
            ?? "Unknown"
    }

    private var lastCheckedLabel: String {
        guard let date = model.lastCheckDate else { return "Never" }
        let formatter = RelativeDateTimeFormatter()
        formatter.unitsStyle = .full
        return formatter.localizedString(for: date, relativeTo: Date())
    }

    // MARK: - Staged-status line

    private var statusLine: String? {
        guard let result = model.lastCheckResult else { return nil }
        switch result {
        case .upToDate:
            return "Boss is up to date."
        case .available(let update):
            return "Version \(update.version) is available."
        case .rateLimited(let retryAfter):
            let formatter = DateFormatter()
            formatter.timeStyle = .short
            formatter.dateStyle = .none
            return "Rate-limited by GitHub. Try again after \(formatter.string(from: retryAfter))."
        case .networkError(let message):
            return "Check failed: \(message)"
        }
    }

    private var statusIcon: String {
        switch model.lastCheckResult {
        case .upToDate:
            return "checkmark.circle.fill"
        case .available:
            return "arrow.down.circle.fill"
        case .rateLimited, .networkError:
            return "exclamationmark.triangle.fill"
        case nil:
            return "circle"
        }
    }

    private var statusColor: Color {
        switch model.lastCheckResult {
        case .upToDate:
            return .green
        case .available:
            return .accentColor
        case .rateLimited, .networkError:
            return .orange
        case nil:
            return .secondary
        }
    }
}
