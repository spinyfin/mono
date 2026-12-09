import SwiftUI

enum CoordinatorLane: Sendable {
    case interactive
    case background
}

/// Pure formatting helpers for coordinator model/effort controls and desired vs.
/// running status rows so UI wording stays consistent and directly unit-testable.
enum CoordinatorSettingsPresentation {
    static func modelOptionLabel(_ option: String, defaultValue: String) -> String {
        let base: String
        switch option {
        case "opus": base = "Opus"
        case "sonnet": base = "Sonnet"
        case "fable": base = "Fable"
        case "haiku": base = "Haiku"
        default: base = option
        }
        return option == defaultValue ? "\(base) (default)" : base
    }

    static func effortOptionLabel(_ option: String, defaultValue: String) -> String {
        if option == "default" {
            return "Default (Claude default)"
        }
        let base: String
        switch option {
        case "low": base = "Low"
        case "medium": base = "Medium"
        case "high": base = "High"
        case "xhigh": base = "Extra High (xhigh)"
        case "max": base = "Max"
        default: base = option
        }
        return option == defaultValue ? "\(base) (default)" : base
    }

    static func desiredSummary(_ status: CoordinatorConfigStatus) -> String {
        let base = "\(status.model) · effort: \(status.effort)"
        return status.hasEnvOverride ? "\(base) (env override)" : base
    }

    static func runningSummary(_ status: CoordinatorConfigStatus, lane: CoordinatorLane) -> String {
        if !status.enabled && !status.running {
            return "Disabled (not running)"
        }
        guard status.running else {
            return "Not running"
        }
        let model = status.runningModel ?? "unknown"
        let effort = status.runningEffort ?? (lane == .background ? "unspecified" : "default")
        return "\(model) · effort: \(effort)"
    }

    static func envOverrideNotice(_ status: CoordinatorConfigStatus) -> String? {
        guard let envVar = status.envOverrideVar, let envValue = status.envOverrideValue else {
            return nil
        }
        return "Overridden by \(envVar)=\(envValue). Saved setting (\(status.configuredModel)) applies when \(envVar) is unset."
    }

    static func backgroundStatusNote(_ status: CoordinatorConfigStatus) -> String {
        if !status.enabled {
            return "Background coordinator is disabled (enable via Feature Flags → background_coordinator). Changes are saved for when it is enabled."
        }
        if status.busy && status.restartPending {
            return "Evaluating an active event — changes will take effect once idle without interrupting active work."
        }
        if status.restartPending {
            return "Rotation pending — new settings will take effect at the next idle boundary."
        }
        if status.busy {
            return "Currently evaluating an active event. Changes apply at the next idle boundary."
        }
        return "Changes apply at the next idle boundary and never interrupt an active event."
    }
}

/// Model picker with preset options plus an engine-validated custom Claude
/// model entry. Rejections come back inline via `errorMessage` and never mutate
/// the persisted setting.
struct CoordinatorModelPickerRow: View {
    let title: String
    let setting: EngineStringSetting
    let isSaving: Bool
    let errorMessage: String?
    let envOverrideActive: Bool
    let onApply: (String) -> Void
    let onClearError: () -> Void

    private static let customTag = "__boss_custom_model__"

    @State private var customMode = false
    @State private var customDraft = ""

    private var isStoredCustom: Bool {
        !setting.allowedValues.contains(setting.value)
    }

    private var showingCustomField: Bool {
        setting.allowsCustom && (customMode || isStoredCustom)
    }

    private var pickerSelection: String {
        showingCustomField ? Self.customTag : setting.value
    }

    private var trimmedDraft: String {
        customDraft.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Picker(title, selection: Binding(
                    get: { pickerSelection },
                    set: { handleSelection($0) }
                )) {
                    ForEach(setting.allowedValues, id: \.self) { option in
                        Text(CoordinatorSettingsPresentation.modelOptionLabel(option, defaultValue: setting.defaultValue))
                            .tag(option)
                    }
                    if setting.allowsCustom {
                        Divider()
                        Text("Custom…").tag(Self.customTag)
                    }
                }
                .disabled(isSaving)
                if isSaving {
                    ProgressView()
                        .controlSize(.small)
                }
            }

            if envOverrideActive {
                Text("Saved setting (currently overridden by BOSS_COORDINATOR_MODEL).")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if showingCustomField {
                HStack(spacing: 8) {
                    TextField("e.g. haiku, opus[1m], claude-sonnet-4-6", text: $customDraft)
                        .textFieldStyle(.roundedBorder)
                        .font(.body.monospaced())
                        .disabled(isSaving)
                        .onSubmit { submitCustom() }
                        .onChange(of: customDraft) { _, _ in
                            if errorMessage != nil {
                                onClearError()
                            }
                        }
                    Button("Apply") {
                        submitCustom()
                    }
                    .disabled(trimmedDraft.isEmpty || trimmedDraft == setting.value || isSaving)
                    if !isStoredCustom {
                        Button("Cancel") {
                            customMode = false
                            customDraft = ""
                            onClearError()
                        }
                        .disabled(isSaving)
                    }
                }
                Text("Validated by the engine: opus, sonnet, fable, haiku, or a versioned claude-… model ID (optional [1m] or [200k] suffix).")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if let errorMessage {
                Text(errorMessage)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(.vertical, 2)
        .onAppear {
            syncCustomDraftFromSetting()
        }
        .onChange(of: setting.value) { _, _ in
            syncCustomDraftFromSetting()
        }
    }

    private func handleSelection(_ selection: String) {
        onClearError()
        if selection == Self.customTag {
            customMode = true
            if customDraft.isEmpty && isStoredCustom {
                customDraft = setting.value
            }
            return
        }
        customMode = false
        customDraft = ""
        if selection != setting.value {
            onApply(selection)
        }
    }

    private func submitCustom() {
        let candidate = trimmedDraft
        guard !candidate.isEmpty, candidate != setting.value else { return }
        onApply(candidate)
    }

    private func syncCustomDraftFromSetting() {
        if isStoredCustom {
            customMode = true
            customDraft = setting.value
        } else if !customMode {
            customDraft = ""
        }
    }
}

/// Picker for a coordinator's reasoning effort level (`coordinator.effort` or
/// `bg_coordinator.effort`).
struct CoordinatorEffortPickerRow: View {
    let title: String
    let setting: EngineStringSetting
    let isSaving: Bool
    let errorMessage: String?
    let onSelect: (String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Picker(title, selection: Binding(
                    get: { setting.value },
                    set: { newValue in
                        if newValue != setting.value {
                            onSelect(newValue)
                        }
                    }
                )) {
                    ForEach(setting.allowedValues, id: \.self) { option in
                        Text(CoordinatorSettingsPresentation.effortOptionLabel(option, defaultValue: setting.defaultValue))
                            .tag(option)
                    }
                }
                .disabled(isSaving)
                if isSaving {
                    ProgressView()
                        .controlSize(.small)
                }
            }
            if let errorMessage {
                Text(errorMessage)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(.vertical, 2)
    }
}

/// Desired vs. running summary block for one coordinator lane, showing
/// environment overrides, restart/rotation pending indicators, and active-event
/// status honestly.
struct CoordinatorStatusSummaryView: View {
    let status: CoordinatorConfigStatus
    let lane: CoordinatorLane
    var canApplyRestart: Bool = false
    var onRequestRestartApply: (() -> Void)? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let overrideNotice = CoordinatorSettingsPresentation.envOverrideNotice(status) {
                HStack(alignment: .top, spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                    Text(overrideNotice)
                        .font(.caption)
                        .foregroundStyle(.primary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            LabeledContent("Desired") {
                Text(CoordinatorSettingsPresentation.desiredSummary(status))
                    .font(.callout.monospaced())
            }
            LabeledContent("Running") {
                Text(CoordinatorSettingsPresentation.runningSummary(status, lane: lane))
                    .font(.callout.monospaced())
                    .foregroundStyle(status.running ? .primary : .secondary)
            }

            if lane == .interactive && status.restartPending {
                HStack(alignment: .center, spacing: 8) {
                    Label("Restart required to apply changes", systemImage: "arrow.triangle.2.circlepath.circle.fill")
                        .font(.caption)
                        .foregroundStyle(.orange)
                    Spacer()
                    if let onRequestRestartApply {
                        Button("Restart to Apply…") {
                            onRequestRestartApply()
                        }
                        .disabled(!canApplyRestart)
                    }
                }
                .padding(.top, 2)
            }

            if lane == .background {
                HStack(alignment: .top, spacing: 6) {
                    Image(systemName: backgroundStatusIcon)
                        .foregroundStyle(backgroundStatusColor)
                    Text(CoordinatorSettingsPresentation.backgroundStatusNote(status))
                        .font(.caption)
                        .foregroundStyle(status.enabled && status.restartPending ? .primary : .secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(.top, 2)
            }
        }
        .padding(.vertical, 2)
    }

    private var backgroundStatusIcon: String {
        if !status.enabled { return "pause.circle" }
        if status.busy && status.restartPending { return "clock.arrow.circlepath" }
        if status.restartPending { return "arrow.triangle.2.circlepath" }
        return "info.circle"
    }

    private var backgroundStatusColor: Color {
        if !status.enabled { return .secondary }
        if status.busy && status.restartPending { return .orange }
        if status.restartPending { return .accentColor }
        return .secondary
    }
}
