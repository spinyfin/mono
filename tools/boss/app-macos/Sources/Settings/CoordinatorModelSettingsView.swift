import SwiftUI

enum CoordinatorLane: Sendable {
    case interactive
    case background
}

/// Pure formatting helpers for coordinator driver/model/effort controls and desired vs.
/// running status rows so UI wording stays consistent and directly unit-testable.
enum CoordinatorSettingsPresentation {
    static func driverDisplayName(_ driver: String) -> String {
        switch driver {
        case "claude": return "Claude"
        case "codex": return "Codex"
        default: return driver
        }
    }

    static func driverOptionLabel(_ option: String, defaultValue: String) -> String {
        let base = driverDisplayName(option)
        return option == defaultValue ? "\(base) (default)" : base
    }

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

    static func effortOptionLabel(_ option: String, defaultValue: String, driver: String = "claude") -> String {
        if option == "default" {
            return driver == "codex" ? "Default (Codex default)" : "Default (Claude default)"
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

    private static func shouldShowDriverIdentity(_ status: CoordinatorConfigStatus, lane: CoordinatorLane) -> Bool {
        lane == .interactive
    }

    static func desiredSummary(_ status: CoordinatorConfigStatus, lane: CoordinatorLane = .interactive) -> String {
        let modelEffort = "\(status.model) · effort: \(status.effort)"
        let base = shouldShowDriverIdentity(status, lane: lane)
            ? "\(driverDisplayName(status.driver)) · \(modelEffort)"
            : modelEffort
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
        if shouldShowDriverIdentity(status, lane: lane), let runningDriver = status.runningDriver {
            return "\(driverDisplayName(runningDriver)) · \(model) · effort: \(effort)"
        }
        return "\(model) · effort: \(effort)"
    }

    static func codexGatingNotice(_ status: CoordinatorConfigStatus) -> String? {
        if status.codexGatedByNativeChat {
            return "Codex requires Feature Flags → coordinator_native_chat to be enabled. Claude remains active until native chat is enabled."
        }
        return nil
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

    static func intSettingUnitLabel(_ value: Int64, singular: String, plural: String) -> String {
        value == 1 ? singular : plural
    }

    /// True when applying `proposed` would start deleting history that is
    /// currently kept: any non-zero retention while the saved value is
    /// perpetual (`0`) or strictly longer than `proposed`. Lengthening
    /// retention or returning to `0` (keep forever) does not confirm.
    static func historyRetentionChangeRequiresConfirmation(saved: Int64, proposed: Int64) -> Bool {
        proposed != 0 && (saved == 0 || saved > proposed)
    }

    static let historyRetentionConfirmTitle = "Shorten history retention?"

    static let historyRetentionConfirmButtonTitle = "Delete older history"

    static func historyRetentionConfirmMessage(days: Int64) -> String {
        let unit = intSettingUnitLabel(days, singular: "day", plural: "days")
        return "Keep only \(days) \(unit) of coordinator chat history? Older turns, search rows, thread tags, and unreferenced images will be permanently deleted. Replay cannot restore them."
    }

    static func intSettingRangeHint(
        _ setting: EngineIntSetting,
        singularUnit: String,
        pluralUnit: String,
        zeroLabel: String? = nil,
        note: String? = nil
    ) -> String {
        let defaultUnit = intSettingUnitLabel(setting.defaultValue, singular: singularUnit, plural: pluralUnit)
        let defaultText: String
        if setting.defaultValue == 0, let zeroLabel {
            defaultText = "0 (\(zeroLabel))"
        } else {
            defaultText = "\(setting.defaultValue) \(defaultUnit)"
        }
        var parts: [String] = []
        if let zeroLabel {
            parts.append("0 = \(zeroLabel).")
        }
        parts.append("Default: \(defaultText) (\(setting.min)–\(setting.max)).")
        if let note, !note.isEmpty {
            parts.append(note)
        }
        return parts.joined(separator: " ")
    }
}

/// Driver picker for the interactive coordinator (`coordinator.driver`).
struct CoordinatorDriverPickerRow: View {
    let title: String
    let setting: EngineStringSetting
    let nativeChatEnabled: Bool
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
                        Text(CoordinatorSettingsPresentation.driverOptionLabel(option, defaultValue: setting.defaultValue))
                            .tag(option)
                    }
                }
                .disabled(isSaving)
                if isSaving {
                    ProgressView()
                        .controlSize(.small)
                }
            }
            if !nativeChatEnabled {
                Text("Codex requires Feature Flags → coordinator_native_chat to be enabled.")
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
    }
}

/// Model picker with preset options plus an engine-validated custom coordinator
/// model entry. Rejections come back inline via `errorMessage` and never mutate
/// the persisted setting.
struct CoordinatorModelPickerRow: View {
    let title: String
    let setting: EngineStringSetting
    let isSaving: Bool
    let errorMessage: String?
    let envOverrideActive: Bool
    var isCodex: Bool = false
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
                    TextField(
                        isCodex ? "e.g. gpt-6.3-astra, gpt-6.2-sol" : "e.g. haiku, opus[1m], claude-sonnet-4-6",
                        text: $customDraft
                    )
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
                Text(
                    isCodex
                        ? "Validated by the engine: lowercase versioned gpt-… Codex model ID."
                        : "Validated by the engine: opus, sonnet, fable, haiku, or a versioned claude-… model ID (optional [1m] or [200k] suffix)."
                )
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

/// Picker for a coordinator's reasoning effort level (`coordinator.effort`,
/// `coordinator.codex_effort`, or `bg_coordinator.effort`).
struct CoordinatorEffortPickerRow: View {
    let title: String
    let setting: EngineStringSetting
    let isSaving: Bool
    let errorMessage: String?
    var driver: String = "claude"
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
                        Text(CoordinatorSettingsPresentation.effortOptionLabel(option, defaultValue: setting.defaultValue, driver: driver))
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

            if let gatingNotice = lane == .interactive ? CoordinatorSettingsPresentation.codexGatingNotice(status) : nil {
                HStack(alignment: .top, spacing: 6) {
                    Image(systemName: "info.circle.fill")
                        .foregroundStyle(.orange)
                    Text(gatingNotice)
                        .font(.caption)
                        .foregroundStyle(.primary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            LabeledContent("Desired") {
                Text(CoordinatorSettingsPresentation.desiredSummary(status, lane: lane))
                    .font(.callout.monospaced())
            }
            LabeledContent("Running") {
                Text(CoordinatorSettingsPresentation.runningSummary(status, lane: lane))
                    .font(.callout.monospaced())
                    .foregroundStyle(status.running ? .primary : .secondary)
            }

            if lane == .interactive && status.restartPending {
                let driverChanging = status.runningDriver != nil && status.runningDriver != status.driver
                HStack(alignment: .center, spacing: 8) {
                    Label(
                        driverChanging ? "Switch required to apply driver change" : "Restart required to apply changes",
                        systemImage: "arrow.triangle.2.circlepath.circle.fill"
                    )
                        .font(.caption)
                        .foregroundStyle(.orange)
                    Spacer()
                    if let onRequestRestartApply {
                        Button(driverChanging ? "Switch Driver…" : "Restart to Apply…") {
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

/// Bounded integer setting row backed by `set_setting` (`int_value`). Deliberately
/// avoids optimistic mutation: edits commit via `Apply` (or Return), engine
/// rejections come back inline via `errorMessage`, and the saved value updates
/// only once `setting_set` confirms persistence.
struct CoordinatorIntSettingRow: View {
    let title: String
    let setting: EngineIntSetting
    let singularUnit: String
    let pluralUnit: String
    var zeroLabel: String? = nil
    var note: String? = nil
    let isSaving: Bool
    let errorMessage: String?
    let onApply: (Int64) -> Void
    let onClearError: () -> Void

    @State private var draftText = ""

    private var trimmedDraft: String {
        draftText.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var parsedDraft: Int64? {
        Int64(trimmedDraft)
    }

    private var hasUnappliedChange: Bool {
        guard let parsedDraft else { return false }
        return parsedDraft != setting.value
    }

    private var stepperValue: Binding<Int64> {
        Binding(
            get: {
                let candidate = parsedDraft ?? setting.value
                return min(max(candidate, setting.min), setting.max)
            },
            set: { next in
                draftText = String(next)
                if errorMessage != nil {
                    onClearError()
                }
            }
        )
    }

    private var displayUnit: String {
        let count = parsedDraft ?? setting.value
        return CoordinatorSettingsPresentation.intSettingUnitLabel(
            count,
            singular: singularUnit,
            plural: pluralUnit
        )
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Text(title)
                Spacer(minLength: 12)
                if let zeroLabel, parsedDraft == 0 {
                    Text(zeroLabel)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                TextField("", text: $draftText)
                    .labelsHidden()
                    .accessibilityIdentifier("settings-int-draft")
                    .textFieldStyle(.roundedBorder)
                    .font(.body.monospacedDigit())
                    .multilineTextAlignment(.trailing)
                    .frame(width: 72)
                    .disabled(isSaving)
                    .onSubmit { submit() }
                    .onChange(of: draftText) { oldValue, newValue in
                        if !oldValue.isEmpty, oldValue != newValue, errorMessage != nil {
                            onClearError()
                        }
                    }
                Stepper("", value: stepperValue, in: setting.min...setting.max)
                    .labelsHidden()
                    .disabled(isSaving)
                Text(displayUnit)
                    .foregroundStyle(.secondary)
                    .frame(minWidth: 38, alignment: .leading)
                Button("Apply") {
                    submit()
                }
                .disabled(!hasUnappliedChange || isSaving)
                if isSaving {
                    ProgressView()
                        .controlSize(.small)
                }
            }

            if !trimmedDraft.isEmpty && parsedDraft == nil {
                Text("Enter a whole number.")
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }

            Text(CoordinatorSettingsPresentation.intSettingRangeHint(
                setting,
                singularUnit: singularUnit,
                pluralUnit: pluralUnit,
                zeroLabel: zeroLabel,
                note: note
            ))
            .font(.caption)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)

            if let errorMessage {
                Text(errorMessage)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(.vertical, 2)
        .onAppear {
            draftText = String(setting.value)
        }
        .onChange(of: setting.value) { _, newValue in
            draftText = String(newValue)
        }
    }

    private func submit() {
        guard let candidate = parsedDraft, candidate != setting.value else { return }
        onApply(candidate)
    }
}
