import SwiftUI
import UpdateCore

/// macOS Settings window for Boss (opened via Boss → Settings… or ⌘,).
///
/// Reads current values from the engine at appear time and writes back
/// through `SetSetting` RPCs so settings live in engine state rather
/// than `UserDefaults`. Different machines each carry their own
/// `state.db` and therefore their own independent settings.
struct SettingsView: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    @EnvironmentObject private var updateModel: UpdateModel

    var tab: SettingsTab = .workers

    var body: some View {
        pane
            .environmentObject(chatModel)
            .onAppear {
                chatModel.refreshSettings()
                chatModel.refreshOffsiteBackup()
                // Engine health is fetched on every reconnect, but the
                // user may open Settings against a long-lived session
                // where the API-key state changed (a restart with a new
                // env var). Re-poll on appear so the pane shows the
                // current truth, not a snapshot from minutes ago.
                chatModel.refreshEngineHealth()
                chatModel.refreshDriverTrafficSplit()
                chatModel.refreshReviewDrivers()
                // Cheap: the engine serves its cache unless the TTL has expired,
                // so this is not a round of provider calls per Settings open. It is
                // fire-and-forget either way — the window never waits on it.
                chatModel.refreshDriverQuota()
            }
            .frame(
                minWidth: SettingsWindowConfigurator.minContentSize.width,
                maxWidth: .infinity,
                minHeight: SettingsWindowConfigurator.minContentSize.height,
                maxHeight: .infinity
            )
    }

    @ViewBuilder private var pane: some View {
        switch tab {
        case .workers: WorkerSettingsPane()
        case .engine: EngineConfigPane()
        case .backups: BackupSettingsPane()
        case .hosts: HostRegistryPane()
        case .flags: FeatureFlagsViewer()
        case .trunk: TrunkSettingsPane()
        case .updates: UpdateSettingsView(model: updateModel)
        }
    }
}

/// "Engine" pane — engine-side configuration health.
/// Renders the same issues the chrome banner shows, plus the raw
/// `ANTHROPIC_API_KEY` presence bit so the user can confirm at a
/// glance the engine sees the env var. Also surfaces the
/// Keychain-backed override added in #735 so launching from
/// Finder/Spotlight no longer requires a launchd plist or shell-
/// inherited env.
private struct EngineConfigPane: View {
    @EnvironmentObject private var chatModel: ChatViewModel

    /// SecureField draft — never persisted, never inspected by other
    /// state. Cleared on save so a typed-then-cancelled value doesn't
    /// linger in memory longer than the pane is open.
    @State private var apiKeyDraft: String = ""

    /// Mirror of `APIKeyStore.readAnthropicApiKey() != nil` so the UI
    /// can render "stored" / "not stored" without re-querying the
    /// Keychain on every redraw. Refreshed on appear and after every
    /// save / clear.
    @State private var hasStoredApiKey: Bool = APIKeyStore.readAnthropicApiKey() != nil

    /// User-visible error message from the last save / clear attempt.
    /// `nil` means the last action succeeded (or none has happened).
    @State private var apiKeyError: String?

    /// Transient status line shown after a successful save / clear.
    @State private var apiKeyStatus: String?

    @State private var bedrockTokenDraft: String = ""
    @State private var hasStoredBedrockToken: Bool = APIKeyStore.readBedrockBearerToken() != nil
    @State private var bedrockTokenError: String?
    @State private var bedrockTokenStatus: String?

    /// Destination for the Settings HelpLinks: the reference detail that the
    /// one-sentence captions leave out. Points at the doc on main rather than a
    /// bundled copy, so there is one source of truth for it.
    private var settingsHelpURL: URL {
        URL(string: "https://github.com/spinyfin/mono/blob/main/tools/boss/docs/driver-traffic-and-api-key-settings.md")!
    }

    var body: some View {
        Form {
            Section {
                HStack(spacing: 6) {
                    Image(systemName: chatModel.engineAnthropicApiKeyPresent
                          ? "checkmark.circle.fill"
                          : "exclamationmark.triangle.fill")
                        .foregroundStyle(chatModel.engineAnthropicApiKeyPresent ? .green : .orange)
                    Text("ANTHROPIC_API_KEY")
                        .font(.body.weight(.medium))
                    Spacer()
                    Text(engineKeyStatusLabel)
                        .foregroundStyle(.secondary)
                }
                if !chatModel.engineAnthropicApiKeyPresent {
                    Text("Live summaries need a key — paste one below, or export ANTHROPIC_API_KEY and relaunch Boss.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }

                VStack(alignment: .leading, spacing: 8) {
                    SecureField("sk-ant-…", text: $apiKeyDraft)
                        .textFieldStyle(.roundedBorder)
                        .disabled(chatModel.isRestartingEngine)
                    HStack(spacing: 8) {
                        Button(hasStoredApiKey ? "Save & restart engine" : "Save") {
                            saveApiKey()
                        }
                        .disabled(apiKeyDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                  || chatModel.isRestartingEngine)
                        if hasStoredApiKey {
                            Button("Clear stored key") {
                                clearApiKey()
                            }
                            .disabled(chatModel.isRestartingEngine)
                        }
                        if chatModel.isRestartingEngine {
                            ProgressView()
                                .controlSize(.small)
                            Text("Restarting engine…")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    Text("Saving stores the key and restarts the engine, overriding any ANTHROPIC_API_KEY already in its environment.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    if let apiKeyError {
                        Text(apiKeyError)
                            .font(.caption)
                            .foregroundStyle(.red)
                            .fixedSize(horizontal: false, vertical: true)
                    } else if let apiKeyStatus {
                        Text(apiKeyStatus)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                .padding(.top, 4)
            } header: {
                Text("Required Configuration")
            }

            AmazonBedrockSettingsSection(
                tokenDraft: $bedrockTokenDraft,
                hasStoredToken: hasStoredBedrockToken,
                error: bedrockTokenError,
                status: bedrockTokenStatus,
                onSave: saveBedrockToken,
                onClear: clearBedrockToken
            )

            Section {
                if chatModel.isDriverTrafficLevelsEnabled {
                    DriverTrafficLevelsControl()
                } else {
                    DriverTrafficSplitRow()
                }
                BedrockMonthlyBudgetControl()
                Stepper(value: Binding(
                    get: { chatModel.codexSolPercentage },
                    set: { chatModel.setCodexSolPercentage($0) }
                ), in: 0...100, step: 5) {
                    Text("Sol for eligible Codex work: \(chatModel.codexSolPercentage)%")
                }
                Text("Sol is the standard model for eligible Codex work: standard small work and automated revisions. Lower this to send a share of that work to Astra instead; failed Sol work always retries on Astra.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } header: {
                Text("Driver Traffic")
            } footer: {
                HStack(alignment: .top) {
                    Text("Sets how much new work each driver receives. Quota exhaustion changes effective routing beside each driver without editing these shares. PR reviews use the Code Review Drivers below, not this split.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer()
                    HelpLink(destination: settingsHelpURL)
                }
            }

            CodeReviewDriversSection()

            DriverQuotaSection()

            CurrentConditionsSection(conditions: chatModel.engineConditions, enabled: chatModel.engineConditionsEnabled)

            if !chatModel.engineHealthIssues.isEmpty {
                Section {
                    // Keyed by position: several issues can share a kind
                    // (one spawn-failure streak alert per combination).
                    ForEach(Array(chatModel.engineHealthIssues.enumerated()), id: \.offset) { _, issue in
                        VStack(alignment: .leading, spacing: 4) {
                            HStack(spacing: 6) {
                                Image(systemName: issue.severity == "error"
                                      ? "exclamationmark.octagon.fill"
                                      : "exclamationmark.triangle.fill")
                                    .foregroundStyle(issue.severity == "error" ? .red : .orange)
                                Text(issue.title)
                                    .font(.body.weight(.medium))
                            }
                            Text(issue.body)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                        .padding(.vertical, 2)
                    }
                } header: {
                    Text("Health Issues")
                }
            }
        }
        .formStyle(.grouped)
        .padding()
        .onAppear {
            // Refresh the Keychain-backed state on every appear so the
            // "Stored" indicator reflects edits that happened outside
            // this pane (another session, manual Keychain Access edit).
            hasStoredApiKey = APIKeyStore.readAnthropicApiKey() != nil
            hasStoredBedrockToken = APIKeyStore.readBedrockBearerToken() != nil
            chatModel.refreshEngineHealth()
        }
    }

    /// Combined label for the presence row. Distinguishes "the engine
    /// currently sees a key" (the runtime truth) from "we have a key
    /// stored that will be applied at the next engine launch" (the
    /// Settings truth). The two diverge for a brief window after Save
    /// while the engine is restarting.
    private var engineKeyStatusLabel: String {
        if chatModel.engineAnthropicApiKeyPresent {
            return hasStoredApiKey ? "Detected (from Settings)" : "Detected"
        }
        return hasStoredApiKey ? "Stored — restart engine to apply" : "Not set"
    }

    private func saveApiKey() {
        let trimmed = apiKeyDraft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            apiKeyError = "API key cannot be empty."
            apiKeyStatus = nil
            return
        }
        do {
            try APIKeyStore.saveAnthropicApiKey(trimmed)
            apiKeyDraft = ""
            hasStoredApiKey = true
            apiKeyError = nil
            apiKeyStatus = "Saved. Restarting engine to apply…"
            // Bounce the engine so the freshly-stored key is injected
            // into its env on the next spawn (see
            // EngineProcessController.launchDetached).
            chatModel.restartEngine()
        } catch {
            apiKeyError = (error as? LocalizedError)?.errorDescription
                ?? error.localizedDescription
            apiKeyStatus = nil
        }
    }

    private func clearApiKey() {
        do {
            try APIKeyStore.clearAnthropicApiKey()
            hasStoredApiKey = false
            apiKeyError = nil
            apiKeyStatus = "Cleared. Restarting engine so summarization falls back to env / disabled."
            chatModel.restartEngine()
        } catch {
            apiKeyError = (error as? LocalizedError)?.errorDescription
                ?? error.localizedDescription
            apiKeyStatus = nil
        }
    }

    private func saveBedrockToken() {
        let trimmed = bedrockTokenDraft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            bedrockTokenError = "Bedrock token cannot be empty."
            bedrockTokenStatus = nil
            return
        }
        do {
            try APIKeyStore.saveBedrockBearerToken(trimmed)
            bedrockTokenDraft = ""
            hasStoredBedrockToken = true
            bedrockTokenError = nil
            bedrockTokenStatus = "Saved. The next Bedrock worker will use it."
        } catch {
            bedrockTokenError = (error as? LocalizedError)?.errorDescription
                ?? error.localizedDescription
            bedrockTokenStatus = nil
        }
    }

    private func clearBedrockToken() {
        do {
            try APIKeyStore.clearBedrockBearerToken()
            hasStoredBedrockToken = false
            bedrockTokenError = nil
            bedrockTokenStatus = "Cleared. The next Bedrock worker will have no stored token."
        } catch {
            bedrockTokenError = (error as? LocalizedError)?.errorDescription
                ?? error.localizedDescription
            bedrockTokenStatus = nil
        }
    }
}

/// Presence line for the Amazon Bedrock Settings section. The value is
/// read from the app's own secret store, so it stays accurate without
/// asking the engine (which does not receive the token at all).
enum BedrockTokenPresence {
    static func statusLabel(stored: Bool) -> String {
        stored ? "Stored" : "Not set"
    }

    static func statusSymbol(stored: Bool) -> String {
        stored ? "checkmark.circle.fill" : "circle"
    }

    static func statusColor(stored: Bool) -> Color {
        stored ? .green : .secondary
    }
}

/// Amazon Bedrock bearer-token controls in Settings → Engine.
///
/// The stored value is never shown after save: the SecureField is a
/// write-only draft, and the status line is driven by the store's own
/// presence bit. The engine reads the same store when it launches each
/// Bedrock worker, so no engine restart is involved.
struct AmazonBedrockSettingsSection: View {
    @Binding var tokenDraft: String
    let hasStoredToken: Bool
    let error: String?
    let status: String?
    let onSave: () -> Void
    let onClear: () -> Void

    var body: some View {
        Section {
            HStack(spacing: 6) {
                Image(systemName: BedrockTokenPresence.statusSymbol(stored: hasStoredToken))
                    .foregroundStyle(BedrockTokenPresence.statusColor(stored: hasStoredToken))
                Text("BOSS_BEDROCK_BEARER_TOKEN")
                    .font(.body.weight(.medium))
                Spacer()
                Text(BedrockTokenPresence.statusLabel(stored: hasStoredToken))
                    .foregroundStyle(.secondary)
            }

            VStack(alignment: .leading, spacing: 8) {
                SecureField("Bedrock bearer token", text: $tokenDraft)
                    .textFieldStyle(.roundedBorder)
                HStack(spacing: 8) {
                    Button("Save") {
                        onSave()
                    }
                    .disabled(tokenDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    if hasStoredToken {
                        Button("Clear stored token") {
                            onClear()
                        }
                    }
                }
                Text("Used by the Bedrock worker driver. The token is read from the secret store when each Bedrock worker starts, so saving or clearing it needs no engine restart. The token is never shown again after save.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                if let error {
                    Text(error)
                        .font(.caption)
                        .foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                } else if let status {
                    Text(status)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(.top, 4)
        } header: {
            Text("Amazon Bedrock")
        }
    }
}

/// The driver traffic split control in the "Engine" Settings tab: a
/// proportional bar plus one stepper per driver.
///
/// Seven interdependent values that must total 100 do not decompose into
/// seven independent steppers: independent steppers would require manual
/// enforcement of the sum constraint. They are not modelled as independent
/// here either: each stepper moves ONE share and
/// `DriverTrafficSplit.adjusting(_:to:)` makes the other six absorb the
/// difference (Claude gives way first — it is the engine's default driver,
/// so it holds the traffic nobody has deliberately claimed). The sum
/// invariant therefore holds at every intermediate step, which means:
///
/// - there is no "apply" button and no rejected intermediate state;
/// - every valid split is reachable by repeated single-share edits,
///   including up to six shares at 0 — raising a driver to 100 drains
///   the other six to zero in donor order;
/// - the engine's hard "shares must sum to exactly 100" rejection is a
///   backstop against a hand-written RPC, not something this UI can trip.
///
/// Reads/writes `chatModel.driverTrafficSplit`, which mirrors the engine's
/// persisted `state.db` value (fetched on Settings appear via
/// `refreshDriverTrafficSplit`).
struct DriverTrafficSplitRow: View {
    @EnvironmentObject private var chatModel: ChatViewModel

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            DriverTrafficSplitBar(split: chatModel.driverTrafficSplit)
            if chatModel.driverEffectiveRouting.allUnavailable {
                Text("Effective routing: none — every funded driver is exhausted; new work waits until a quota is available again.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityLabel("Effective routing unavailable")
            }
            Text("Work-kind capabilities and pins can restrict routing. Pins can use registered drivers at 0%. Kiro requires the local Mac.")
                .font(.caption).foregroundStyle(.secondary)
            ForEach(DriverSlug.allCases, id: \.self) { driver in
                Stepper(
                    value: Binding(
                        get: { chatModel.driverTrafficSplit.share(for: driver) },
                        set: { chatModel.setDriverTrafficShare(driver, to: $0) }
                    ),
                    in: 0...100,
                    step: 5
                ) {
                    HStack(spacing: 8) {
                        Circle()
                            .fill(driver.tint)
                            .frame(width: 8, height: 8)
                        Text(driver.displayName)
                            .frame(minWidth: 168, alignment: .leading)
                        Text("\(chatModel.driverTrafficSplit.share(for: driver))%")
                            .font(.body.monospacedDigit())
                            .frame(minWidth: 48, alignment: .leading)
                        if let effectiveLabel = effectiveShareLabel(for: driver) {
                            Text(effectiveLabel)
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                                .frame(minWidth: 96, alignment: .leading)
                        }
                    }
                }
                .accessibilityLabel(accessibilityLabel(for: driver))
            }
            BedrockConcurrencyControls()
        }
        .padding(.vertical, 2)
    }

    private func effectiveShareLabel(for driver: DriverSlug) -> String? {
        if chatModel.driverEffectiveRouting.allUnavailable {
            return "effective none"
        }
        guard let effective = chatModel.driverEffectiveRouting.effective else {
            return nil
        }
        return "effective \(effective.share(for: driver))%"
    }

    private func accessibilityLabel(for driver: DriverSlug) -> String {
        let configured = "\(driver.displayName) traffic share"
        guard let effectiveLabel = effectiveShareLabel(for: driver) else {
            return configured
        }
        return "\(configured), \(effectiveLabel)"
    }
}

/// Bedrock's live concurrency cap, read-only: for engines that do not report
/// the maximum workers setting.
struct BedrockConcurrencyNote: View {
    let concurrency: BedrockConcurrencyLimit

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("Bedrock concurrency: \(concurrency.summary)")
            if let note = concurrency.limitNote {
                Text(note)
            }
            if let line = concurrency.lastSignalLine(now: Date()) {
                Text(line)
                    .help(FriendlyDate.absolute(epochSeconds: concurrency.lastSignalEpochS) ?? "")
            }
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .fixedSize(horizontal: false, vertical: true)
        .accessibilityElement(children: .combine)
    }
}

/// Monthly Bedrock dollar limit editor and live list-price spend summary,
/// rendered beside the Bedrock concurrency status in Driver Traffic settings.
struct BedrockMonthlyBudgetControl: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    @State private var limitDraft = ""
    @State private var error: String?
    @State private var isEditing = false

    private var budget: BedrockMonthlyBudgetStatus? {
        chatModel.driverEffectiveRouting.bedrockBudget
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let budget {
                Text("Bedrock monthly limit: \(budget.summary)")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(statusColor(budget.state))
                    .fixedSize(horizontal: false, vertical: true)
                if let reason = budget.reason {
                    EngineText(reason)
                        .font(.caption)
                        .foregroundStyle(statusColor(budget.state))
                        .fixedSize(horizontal: false, vertical: true)
                }
            } else {
                Text("Bedrock monthly limit: unavailable from engine (estimate at list price, not the AWS bill)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            HStack(spacing: 8) {
                Text("Monthly limit (USD)")
                TextField("200", text: $limitDraft, onEditingChanged: { editing in
                    isEditing = editing
                })
                .labelsHidden()
                .accessibilityLabel("Bedrock monthly limit in USD")
                .textFieldStyle(.roundedBorder)
                .frame(width: 96)
                .monospacedDigit()
                Button("Save") {
                    save()
                }
                .disabled(parsedDraft == nil)
            }
            if let error {
                Text(error)
                    .font(.caption)
                    .foregroundStyle(.red)
            }
            Text("Estimated spend at API list price, not the AWS bill. Resets at midnight on the 1st of each calendar month in the host's local time zone. Zero stops all new Bedrock launches; there is no unlimited value. Runs already in progress finish, so spend can overshoot by the work in flight.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(.vertical, 2)
        .onAppear { syncDraft(from: budget?.limitUsd) }
        .onChange(of: budget?.limitUsd) { _, newValue in
            if !isEditing {
                syncDraft(from: newValue)
            }
        }
    }

    private var parsedDraft: Int? {
        let trimmed = limitDraft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.allSatisfy(\.isASCII), trimmed.allSatisfy(\.isNumber),
              let value = Int(trimmed), value >= 0, value <= Int(UInt32.max) else {
            return nil
        }
        return value
    }

    private func syncDraft(from limitUsd: Int?) {
        limitDraft = limitUsd.map(String.init) ?? ""
        error = nil
    }

    private func save() {
        guard let value = parsedDraft else {
            error = "Enter a non-negative whole dollar amount (0 stops all new Bedrock launches)."
            return
        }
        error = nil
        isEditing = false
        chatModel.setBedrockMonthlyBudget(limitUsd: value)
    }

    private func statusColor(_ state: BedrockBudgetState) -> Color {
        switch state {
        case .ok: return .secondary
        case .nearLimit: return .orange
        case .limitReached, .unavailable: return .red
        }
    }
}

/// The split rendered as one 100%-wide bar, segments in the same
/// `codex | claude | grok | agy | agy-3p | kiro | bedrock` order the engine lays its bucket line out in, so
/// the picture matches the mechanism. A driver at 0 has a zero-width segment
/// — visibly absent, which is the point.
struct DriverTrafficSplitBar: View {
    let split: DriverTrafficSplit

    var body: some View {
        GeometryReader { geo in
            HStack(spacing: 0) {
                ForEach(DriverSlug.allCases, id: \.self) { driver in
                    Rectangle()
                        .fill(driver.tint)
                        .frame(width: geo.size.width * CGFloat(split.share(for: driver)) / 100)
                }
            }
        }
        .frame(height: 8)
        .clipShape(RoundedRectangle(cornerRadius: 4))
        .accessibilityElement()
        .accessibilityLabel("Driver traffic split")
        .accessibilityValue(
            DriverSlug.allCases
                .map { "\($0.displayName) \(split.share(for: $0)) percent" }
                .joined(separator: ", ")
        )
    }
}

extension DriverSlug {
    /// Segment/legend colour. Distinct hues only — nothing here encodes
    /// preference or health, and the percentages are always spelled out
    /// alongside, so colour is never the sole carrier of the value.
    var tint: Color {
        switch self {
        case .codex: return .purple
        case .claude: return .accentColor
        case .grok: return .orange
        case .agy: return .green
        case .agy3p: return .teal
        case .kiro: return .brown
        case .bedrock: return .pink
        }
    }
}

/// Section in the Engine Settings pane for selecting the two pre-merge
/// code-review drivers.
///
/// Each picker is restricted to `eligibleReviewDrivers` minus the driver
/// occupying the other slot, so duplicate and unavailable choices cannot be
/// selected. Changing the pair affects newly dispatched pre-merge batches;
/// batches already collecting keep their persisted members.
struct CodeReviewDriversSection: View {
    @EnvironmentObject private var chatModel: ChatViewModel

    private var canEdit: Bool {
        ReviewDrivers.canEdit(eligible: chatModel.eligibleReviewDrivers)
    }

    var body: some View {
        Section {
            HStack(spacing: 8) {
                Text("Current pair")
                Spacer()
                driverChip(chatModel.reviewDrivers.first)
                Text("+")
                    .foregroundStyle(.secondary)
                driverChip(chatModel.reviewDrivers.second)
            }
            .accessibilityElement(children: .combine)
            .accessibilityLabel("Current review drivers pair")
            .accessibilityValue(
                "\(ReviewDrivers.displayName(for: chatModel.reviewDrivers.first)) and \(ReviewDrivers.displayName(for: chatModel.reviewDrivers.second))"
            )

            slotPicker(title: "Reviewer 1", slot: .first)
            slotPicker(title: "Reviewer 2", slot: .second)
        } header: {
            Text("Code Review Drivers")
        } footer: {
            Text("Two distinct drivers for pre-merge code reviews, independent of the traffic split. Changing this affects reviews dispatched afterwards; running reviews keep their assigned drivers. Light single-reviewer batches use Claude, falling back to agy when Claude quota is exhausted and the fallback is enabled.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func slotPicker(title: String, slot: ReviewDrivers.Slot) -> some View {
        let options = chatModel.reviewDrivers.pickerOptions(
            for: slot,
            eligible: chatModel.eligibleReviewDrivers
        )
        return Picker(
            title,
            selection: Binding(
                get: { chatModel.reviewDrivers.driver(for: slot) },
                set: { chatModel.setReviewDriver(slot, to: $0) }
            )
        ) {
            ForEach(options, id: \.self) { slug in
                Text(ReviewDrivers.displayName(for: slug)).tag(slug)
            }
        }
        .disabled(!canEdit)
        .accessibilityLabel(title)
    }

    private func driverChip(_ slug: String) -> some View {
        HStack(spacing: 5) {
            Circle()
                .fill(DriverSlug(rawValue: slug)?.tint ?? .secondary)
                .frame(width: 8, height: 8)
            Text(ReviewDrivers.displayName(for: slug))
                .font(.body.weight(.medium))
        }
    }
}

/// "Workers" pane — worker defaults grouped by concern.
struct WorkerSettingsPane: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    @State private var showCoordinatorResetConfirm = false
    @State private var pendingInteractiveApplyConfirmation: CoordinatorModelRecreateConfirmation?

    private var prSettings: [EngineSetting] {
        chatModel.engineSettings.filter { $0.key == "default_pr_draft_mode" }
    }

    private var permissionModeSetting: EngineSetting? {
        chatModel.engineSettings.first { $0.key == "workers.non_opus_permission_mode" }
    }

    private var coordinatorSettings: [EngineSetting] {
        chatModel.engineSettings.filter {
            $0.key == "coordinator.direct_developer_mode"
                || $0.key == "coordinator.auto_upgrade_when_idle"
        }
    }

    private var interactiveDriverSetting: EngineStringSetting? {
        chatModel.stringSetting(for: CoordinatorSettingKey.interactiveDriver)
    }

    private var interactiveModelSetting: EngineStringSetting? {
        chatModel.stringSetting(for: CoordinatorSettingKey.interactiveModel)
    }

    private var interactiveEffortSetting: EngineStringSetting? {
        chatModel.stringSetting(for: CoordinatorSettingKey.interactiveEffort)
    }

    private var interactiveCodexModelSetting: EngineStringSetting? {
        chatModel.stringSetting(for: CoordinatorSettingKey.interactiveCodexModel)
    }

    private var interactiveCodexEffortSetting: EngineStringSetting? {
        chatModel.stringSetting(for: CoordinatorSettingKey.interactiveCodexEffort)
    }

    private var threadInactivityHoursSetting: EngineIntSetting? {
        chatModel.intSetting(for: CoordinatorSettingKey.threadInactivityHours)
    }

    private var historyRetentionDaysSetting: EngineIntSetting? {
        chatModel.intSetting(for: CoordinatorSettingKey.historyRetentionDays)
    }

    private var selectedInteractiveDriver: String {
        interactiveDriverSetting?.value
            ?? chatModel.coordinatorsConfig?.interactive.configuredDriver
            ?? "claude"
    }

    private var backgroundModelSetting: EngineStringSetting? {
        chatModel.stringSetting(for: CoordinatorSettingKey.backgroundModel)
    }

    private var backgroundEffortSetting: EngineStringSetting? {
        chatModel.stringSetting(for: CoordinatorSettingKey.backgroundEffort)
    }

    private var hasBackgroundCoordinatorSection: Bool {
        backgroundModelSetting != nil || backgroundEffortSetting != nil || chatModel.coordinatorsConfig != nil
    }

    var body: some View {
        Form {
            if chatModel.engineSettings.isEmpty {
                Section {
                    ProgressView("Loading…")
                        .frame(maxWidth: .infinity, alignment: .center)
                        .padding()
                }
            } else {
                Section {
                    ForEach(prSettings) { setting in
                        SettingToggleRow(setting: setting) { enabled in
                            chatModel.setEngineSetting(key: setting.key, enabled: enabled)
                        }
                    }
                } header: {
                    Text("PR Conventions")
                }
                if let setting = permissionModeSetting {
                    Section {
                        PermissionModePickerRow(setting: setting) { enabled in
                            chatModel.setEngineSetting(key: setting.key, enabled: enabled)
                        }
                    } header: {
                        Text("Workers")
                    }
                }
                if let setting = chatModel.engineSettings.first(where: { $0.key == "workers.background_throttle" }) {
                    Section {
                        WorkerThrottlePickerRow(setting: setting) { enabled in
                            chatModel.setEngineSetting(key: setting.key, enabled: enabled)
                        }
                    } header: {
                        Text("Worker Priority")
                    }
                }
                Section {
                    if let setting = interactiveDriverSetting {
                        CoordinatorDriverPickerRow(
                            title: "Driver",
                            setting: setting,
                            nativeChatEnabled: chatModel.coordinatorsConfig?.interactive.nativeChatEnabled ?? false,
                            isSaving: chatModel.pendingStringSettingKeys.contains(setting.key),
                            errorMessage: chatModel.stringSettingErrors[setting.key],
                            onSelect: { value in
                                chatModel.setEngineStringSetting(key: setting.key, value: value)
                            }
                        )
                    }
                    if selectedInteractiveDriver == "codex" {
                        if let setting = interactiveCodexModelSetting {
                            CoordinatorModelPickerRow(
                                title: "Codex Model",
                                setting: setting,
                                isSaving: chatModel.pendingStringSettingKeys.contains(setting.key),
                                errorMessage: chatModel.stringSettingErrors[setting.key],
                                envOverrideActive: false,
                                isCodex: true,
                                onApply: { value in
                                    chatModel.setEngineStringSetting(key: setting.key, value: value)
                                },
                                onClearError: {
                                    chatModel.clearStringSettingError(for: setting.key)
                                }
                            )
                        }
                        if let setting = interactiveCodexEffortSetting {
                            CoordinatorEffortPickerRow(
                                title: "Codex Effort",
                                setting: setting,
                                isSaving: chatModel.pendingStringSettingKeys.contains(setting.key),
                                errorMessage: chatModel.stringSettingErrors[setting.key],
                                driver: "codex",
                                onSelect: { value in
                                    chatModel.setEngineStringSetting(key: setting.key, value: value)
                                }
                            )
                        }
                    } else {
                        if let setting = interactiveModelSetting {
                            CoordinatorModelPickerRow(
                                title: "Model",
                                setting: setting,
                                isSaving: chatModel.pendingStringSettingKeys.contains(setting.key),
                                errorMessage: chatModel.stringSettingErrors[setting.key],
                                envOverrideActive: chatModel.coordinatorsConfig?.interactive.hasEnvOverride ?? false,
                                onApply: { value in
                                    chatModel.setEngineStringSetting(key: setting.key, value: value)
                                },
                                onClearError: {
                                    chatModel.clearStringSettingError(for: setting.key)
                                }
                            )
                        }
                        if let setting = interactiveEffortSetting {
                            CoordinatorEffortPickerRow(
                                title: "Effort",
                                setting: setting,
                                isSaving: chatModel.pendingStringSettingKeys.contains(setting.key),
                                errorMessage: chatModel.stringSettingErrors[setting.key],
                                driver: "claude",
                                onSelect: { value in
                                    chatModel.setEngineStringSetting(key: setting.key, value: value)
                                }
                            )
                        }
                    }
                    if let status = chatModel.coordinatorsConfig?.interactive {
                        CoordinatorStatusSummaryView(
                            status: status,
                            lane: .interactive,
                            canApplyRestart: chatModel.attachedCoordinatorSpawnToken != nil
                                && !chatModel.coordinatorResetWaiting
                                && chatModel.pendingInteractiveConfigConfirmation != nil,
                            onRequestRestartApply: {
                                guard let confirmation = chatModel.pendingInteractiveConfigConfirmation else { return }
                                chatModel.dismissAutoCoordinatorRecreatePrompt()
                                pendingInteractiveApplyConfirmation = confirmation
                            }
                        )
                    }
                    ForEach(coordinatorSettings) { setting in
                        SettingToggleRow(setting: setting) { enabled in
                            chatModel.setEngineSetting(key: setting.key, enabled: enabled)
                        }
                    }
                    if let setting = threadInactivityHoursSetting {
                        CoordinatorIntSettingRow(
                            title: "Thread Inactivity",
                            setting: setting,
                            singularUnit: "hour",
                            pluralUnit: "hours",
                            note: "Inactive threads expire and remain searchable under Closed.",
                            isSaving: chatModel.pendingIntSettingKeys.contains(setting.key),
                            errorMessage: chatModel.intSettingErrors[setting.key],
                            onApply: { value in
                                chatModel.setEngineIntSetting(key: setting.key, value: value)
                            },
                            onClearError: {
                                chatModel.clearIntSettingError(for: setting.key)
                            }
                        )
                    }
                    if let setting = historyRetentionDaysSetting {
                        CoordinatorIntSettingRow(
                            title: "History Retention",
                            setting: setting,
                            singularUnit: "day",
                            pluralUnit: "days",
                            zeroLabel: "Keep forever",
                            note: "Non-zero values permanently delete older turns and unreferenced images.",
                            isSaving: chatModel.pendingIntSettingKeys.contains(setting.key),
                            errorMessage: chatModel.intSettingErrors[setting.key],
                            onApply: { value in
                                chatModel.setEngineIntSetting(key: setting.key, value: value)
                            },
                            onClearError: {
                                chatModel.clearIntSettingError(for: setting.key)
                            }
                        )
                    }
                    Button(role: .destructive) {
                        chatModel.logCoordinatorReset("gesture", source: "settings")
                        showCoordinatorResetConfirm = true
                    } label: {
                        Text("Reset Coordinator Session…")
                    }
                    .disabled(chatModel.attachedCoordinatorSpawnToken == nil || chatModel.coordinatorResetWaiting)
                } header: {
                    Text("Interactive Coordinator")
                } footer: {
                    Text(
                        "Driver, model, and effort changes take effect on the next interactive session and require confirmation before replacing a running session. " +
                        "Thread inactivity and history retention apply on the next lifecycle sweep without restarting. " +
                        "Reset ends the current session and starts a fresh one with the current driver runtime and instructions."
                    )
                    .font(.caption)
                    .foregroundStyle(.secondary)
                }
                if hasBackgroundCoordinatorSection {
                    Section {
                        if let setting = backgroundModelSetting {
                            CoordinatorModelPickerRow(
                                title: "Model",
                                setting: setting,
                                isSaving: chatModel.pendingStringSettingKeys.contains(setting.key),
                                errorMessage: chatModel.stringSettingErrors[setting.key],
                                envOverrideActive: false,
                                onApply: { value in
                                    chatModel.setEngineStringSetting(key: setting.key, value: value)
                                },
                                onClearError: {
                                    chatModel.clearStringSettingError(for: setting.key)
                                }
                            )
                        }
                        if let setting = backgroundEffortSetting {
                            CoordinatorEffortPickerRow(
                                title: "Effort",
                                setting: setting,
                                isSaving: chatModel.pendingStringSettingKeys.contains(setting.key),
                                errorMessage: chatModel.stringSettingErrors[setting.key],
                                onSelect: { value in
                                    chatModel.setEngineStringSetting(key: setting.key, value: value)
                                }
                            )
                        }
                        if let status = chatModel.coordinatorsConfig?.background {
                            CoordinatorStatusSummaryView(
                                status: status,
                                lane: .background
                            )
                        }
                    } header: {
                        Text("Background Coordinator")
                    }
                }
            }
        }
        .formStyle(.grouped)
        .padding()
        .confirmationDialog(
            CoordinatorResetCopy.title,
            isPresented: $showCoordinatorResetConfirm,
            titleVisibility: .visible
        ) {
            Button("Reset", role: .destructive) {
                chatModel.resetCoordinator()
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(CoordinatorResetCopy.message)
        }
        .confirmationDialog(
            pendingInteractiveApplyConfirmation?.dialogTitle ?? "Restart Picard with new settings?",
            isPresented: Binding(
                get: { pendingInteractiveApplyConfirmation != nil },
                set: { isPresented in
                    if !isPresented, let confirmation = pendingInteractiveApplyConfirmation {
                        pendingInteractiveApplyConfirmation = nil
                        chatModel.declineInteractiveConfigChange(confirmation)
                    }
                }
            ),
            titleVisibility: .visible
        ) {
            if let confirmation = pendingInteractiveApplyConfirmation {
                Button(confirmation.confirmButtonTitle, role: .destructive) {
                    pendingInteractiveApplyConfirmation = nil
                    chatModel.applyConfirmedInteractiveConfigChange(forceWithoutHandoff: false)
                }
                if confirmation.driverChanged {
                    Button(confirmation.forceSwitchButtonTitle, role: .destructive) {
                        pendingInteractiveApplyConfirmation = nil
                        chatModel.applyConfirmedInteractiveConfigChange(forceWithoutHandoff: true)
                    }
                }
            }
            Button("Keep current session", role: .cancel) {
                let confirmation = pendingInteractiveApplyConfirmation
                pendingInteractiveApplyConfirmation = nil
                chatModel.declineInteractiveConfigChange(confirmation)
            }
        } message: {
            if let confirmation = pendingInteractiveApplyConfirmation {
                Text(confirmation.dialogMessage)
            }
        }
        .modifier(CoordinatorResetStatus(model: chatModel))
    }
}

/// Confirmation copy shared by every entry point into the coordinator reset
/// flow (Settings ▸ Workers, and the update-available banner) so the two
/// dialogs can never drift apart in wording.
enum CoordinatorResetCopy {
    static let title = "Reset the coordinator?"
    static let message =
        "Boss will ask the coordinator to write a fresh handoff and wait up to 30 seconds after delivery. " +
        "Then its current conversation permanently ends and a new session starts with that handoff, " +
        "the current claude binary, and instructions. If no handoff arrives, Boss warns that context may be missing and restarts anyway."
}

private struct SettingToggleRow: View {
    let setting: EngineSetting
    let onToggle: (Bool) -> Void

    var body: some View {
        Toggle(isOn: Binding(
            get: { setting.enabled },
            set: { onToggle($0) }
        )) {
            VStack(alignment: .leading, spacing: 3) {
                Text(labelText(for: setting.key))
                    .font(.body)
                Text(setting.description)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .toggleStyle(.switch)
        .padding(.vertical, 2)
    }

    private func labelText(for key: String) -> String {
        switch key {
        case "default_pr_draft_mode":
            return "Default new PRs to draft mode"
        case "coordinator.direct_developer_mode":
            return "Direct Boss developer mode"
        case "coordinator.auto_upgrade_when_idle":
            return "Automatically upgrade coordinator when idle"
        default:
            return key
        }
    }
}

/// Segmented picker for the two-value `workers.non_opus_permission_mode` setting.
/// `false` (default) = --dangerously-skip-permissions (personal laptop).
/// `true` = --permission-mode auto (corp laptop).
private struct PermissionModePickerRow: View {
    let setting: EngineSetting
    let onChange: (Bool) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Permission mode for Sonnet/Haiku workers")
                .font(.body)
            Text(setting.description)
                .font(.caption)
                .foregroundStyle(.secondary)
            Picker("", selection: Binding(
                get: { setting.enabled },
                set: { onChange($0) }
            )) {
                Text("Skip permissions (default)").tag(false)
                Text("Auto mode").tag(true)
            }
            .pickerStyle(.segmented)
            .labelsHidden()
        }
        .padding(.vertical, 2)
    }
}

/// Section in the Engine state pane showing live operational conditions
/// aggregated by the engine (`bossctl conditions`).
struct CurrentConditionsSection: View {
    let conditions: [EngineCondition]
    let enabled: Bool

    var body: some View {
        Section {
            if !enabled {
                Label("Current conditions feed disabled", systemImage: "pause.circle")
                    .foregroundStyle(.secondary)
            } else if conditions.isEmpty {
                HStack(spacing: 6) {
                    Image(systemName: "info.circle")
                        .foregroundStyle(.secondary)
                    Text("No active conditions reported")
                        .foregroundStyle(.secondary)
                }
            } else {
                ForEach(conditions) { condition in
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 6) {
                            Image(systemName: condition.isErrorSeverity
                                  ? "exclamationmark.octagon.fill"
                                  : "exclamationmark.triangle.fill")
                                .foregroundStyle(condition.isErrorSeverity ? .red : .orange)
                            Text(condition.kindTitle)
                                .font(.body.weight(.medium))
                            Text(condition.scopeBadge)
                                .font(.caption.monospaced())
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(Color.secondary.opacity(0.15), in: Capsule())
                            Spacer()
                            Text(Self.timingPhrase(for: condition))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .help(Self.timingDetail(for: condition))
                        }
                        EngineText(condition.evidence)
                            .font(.caption)
                            .foregroundStyle(.primary)
                            .fixedSize(horizontal: false, vertical: true)
                        Text("Recommended: \(condition.recommendedHandling)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .padding(.vertical, 2)
                }
            }
        } header: {
            Text("Current Conditions")
        } footer: {
            Text("Live operational conditions shared with the coordinators (`bossctl conditions`). Entries clear automatically when the underlying signal resolves.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    static func timingPhrase(for condition: EngineCondition, now: Date = Date()) -> String {
        let since = FriendlyDate.relative(
            Date(timeIntervalSince1970: TimeInterval(condition.sinceEpochS)), now: now)
        if condition.lastSeenEpochS > condition.sinceEpochS {
            let seen = FriendlyDate.relative(
                Date(timeIntervalSince1970: TimeInterval(condition.lastSeenEpochS)), now: now)
            return "since \(since), last seen \(seen)"
        }
        return "since \(since)"
    }

    private static func timingDetail(for condition: EngineCondition) -> String {
        let since = FriendlyDate.absolute(
            Date(timeIntervalSince1970: TimeInterval(condition.sinceEpochS)))
        guard condition.lastSeenEpochS > condition.sinceEpochS else { return "Since \(since)" }
        let seen = FriendlyDate.absolute(
            Date(timeIntervalSince1970: TimeInterval(condition.lastSeenEpochS)))
        return "Since \(since)\nLast seen \(seen)"
    }
}
