import SwiftUI

// MARK: - Top-level Automations tab

struct AutomationsView: View {
    @ObservedObject var model: ChatViewModel
    @AppStorage private var sidebarWidth: Double

    init(model: ChatViewModel) {
        self.model = model
        _sidebarWidth = AppStorage(wrappedValue: 300, "boss.automations.sidebarWidth", store: model.defaults)
    }

    var body: some View {
        // The Work toolbar owns the sidebar toggle; this page owns its
        // persisted column width and draggable separator.
        HStack(spacing: 0) {
            if !model.isAutomationsSidebarHidden {
                AutomationsSidebar(model: model)
                    .frame(width: max(240, min(400, sidebarWidth)))
                    .frame(maxHeight: .infinity)
                    .accessibilityIdentifier("automations.sidebar")
            }
            Group {
                if let automation = model.selectedAutomation {
                    AutomationDetailView(model: model, automation: automation)
                } else {
                    AutomationsEmptyState(model: model)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .accessibilityIdentifier("automations.detail")
            .overlay(alignment: .leading) {
                if !model.isAutomationsSidebarHidden {
                    ResizeDivider(
                        currentWidth: max(240, min(400, sidebarWidth)),
                        minWidth: 240, maxWidth: 400, growsToRight: true,
                        onWidthChanged: { sidebarWidth = $0 }
                    )
                    .frame(width: 12)
                    .accessibilityIdentifier("automations.divider")
                }
            }
        }
        .navigationTitle("Automations")
        .onAppear { model.setAutomationsVisible(true) }
        .onDisappear { model.setAutomationsVisible(false) }
        .onChange(of: model.selectedAutomation?.id) { _, id in
            model.showAutomationHistory(id)
        }
        .onChange(of: model.currentSelectedProductID) { _, _ in
            model.refreshAutomations()
        }
    }
}

// MARK: - Sidebar

private struct AutomationsSidebar: View {
    @ObservedObject var model: ChatViewModel
    @State private var isCreating = false

    var body: some View {
        VStack(spacing: 0) {
            List(selection: Binding(
                get: { model.selectedAutomationID },
                set: { model.selectedAutomationID = $0 }
            )) {
                switch model.automationsFetchStateForSelectedProduct {
                case .none, .loading:
                    if model.automationsForSelectedProduct.isEmpty {
                        ProgressView()
                            .frame(maxWidth: .infinity, alignment: .center)
                            .listRowBackground(Color.clear)
                            .padding(.vertical, 8)
                    } else {
                        // Cached data visible while re-fetching
                        ForEach(model.automationsForSelectedProduct) { automation in
                            AutomationRowView(
                                automation: automation,
                                openCount: model.openTaskCountByAutomationID[automation.id],
                                latestRun: model.latestRunByAutomationID[automation.id]
                            )
                            .tag(automation.id)
                        }
                    }
                case .failed(_):
                    Text("Load failed — tap Refresh to retry.")
                        .foregroundStyle(.secondary)
                        .font(.callout)
                        .listRowBackground(Color.clear)
                case .loaded:
                    if model.automationsForSelectedProduct.isEmpty {
                        Text("No automations")
                            .foregroundStyle(.secondary)
                            .font(.callout)
                            .listRowBackground(Color.clear)
                    } else {
                        ForEach(model.automationsForSelectedProduct) { automation in
                            AutomationRowView(
                                automation: automation,
                                openCount: model.openTaskCountByAutomationID[automation.id],
                                latestRun: model.latestRunByAutomationID[automation.id]
                            )
                            .tag(automation.id)
                        }
                    }
                }
            }
            .listStyle(.sidebar)

            Divider()

            HStack {
                Button {
                    model.refreshVisibleAutomations()
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
                .buttonStyle(.borderless)
                Spacer()
                Button {
                    isCreating = true
                } label: {
                    Image(systemName: "plus")
                }
                .buttonStyle(.borderless)
                .disabled(model.selectedProduct == nil || !model.isConnected)
                .help("New Automation")
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
        }
        .navigationTitle("Automations")
        .sheet(isPresented: $isCreating) {
            if let product = model.selectedProduct {
                AutomationEditSheet(
                    mode: .create(productID: product.id),
                    onSave: { name, cron, tz, instruction, limit, enabled, repo in
                        guard model.canSubmitUserActions() else { return }
                        model.createAutomation(
                            productID: product.id,
                            name: name,
                            cron: cron,
                            timezone: tz,
                            standingInstruction: instruction,
                            openTaskLimit: limit,
                            enabled: enabled,
                            repoRemoteURL: repo
                        )
                        isCreating = false
                    },
                    onCancel: { isCreating = false }
                )
            }
        }
    }
}

// MARK: - Automation list row

private struct AutomationRowView: View {
    let automation: AppAutomation
    let openCount: Int?
    let latestRun: AppAutomationRun?

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                if let shortID = automation.shortID {
                    Text(ShortIDLabel.automation(shortID))
                        .font(.system(.caption2, design: .monospaced))
                        .foregroundStyle(.secondary)
                }
                Text(automation.name)
                    .font(.body)
                    .lineLimit(1)
                Spacer(minLength: 4)
                Circle()
                    .fill(automation.enabled ? Color.green : Color.secondary)
                    .frame(width: 7, height: 7)
                    .help(automation.enabled ? "Enabled" : "Disabled")
            }

            Text(automation.trigger.humanReadable)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)

            HStack(spacing: 6) {
                if let outcome = automation.lastOutcomeLabel {
                    Text(outcome)
                        .font(.caption2)
                        .foregroundStyle(outcomeColor(for: automation.lastOutcome))
                }
                Spacer(minLength: 0)
                if let open = openCount {
                    Text("\(open)/\(automation.openTaskLimit)")
                        .font(.system(.caption2, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .help("Open tasks / limit")
                }
            }

            // Level 2: one-liner reason from the most recent run's detail.
            if let detail = latestRun?.displayDetail, !detail.isEmpty {
                Text(detail)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
        }
        .padding(.vertical, 2)
    }

    private func outcomeColor(for outcome: String?) -> Color {
        switch outcome {
        case "produced_task": return .green
        case "skipped": return .secondary
        case "suppressed_at_limit": return .orange
        case "pool_throttled": return .secondary
        case "triage_running": return .blue
        case "failed_will_retry": return .orange
        case "failed_gave_up": return .red
        default: return .secondary
        }
    }
}

// MARK: - Empty state

private struct AutomationsEmptyState: View {
    @ObservedObject var model: ChatViewModel

    var body: some View {
        if model.selectedProduct == nil {
            VStack(spacing: 8) {
                Text("Select a product")
                    .font(.title3.weight(.semibold))
                Text("Choose a product from the Work tab first.")
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            switch model.automationsFetchStateForSelectedProduct {
            case .none, .loading:
                ProgressView("Loading automations…")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            case .failed(let reason):
                VStack(spacing: 8) {
                    Image(systemName: "exclamationmark.triangle")
                        .font(.system(size: 36))
                        .foregroundStyle(.secondary)
                    Text("Could not load automations")
                        .font(.title3.weight(.semibold))
                    Text(reason)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .padding(24)
            case .loaded:
                if model.automationsForSelectedProduct.isEmpty {
                    VStack(spacing: 8) {
                        Image(systemName: "clock.badge.checkmark")
                            .font(.system(size: 36))
                            .foregroundStyle(.secondary)
                        Text("No automations yet")
                            .font(.title3.weight(.semibold))
                        Text("Automations run on a schedule to check for maintenance work and spawn tasks automatically.")
                            .multilineTextAlignment(.center)
                            .foregroundStyle(.secondary)
                            .frame(maxWidth: 360)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .padding(24)
                } else {
                    Text("Select an automation")
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
        }
    }
}

// MARK: - Detail view

private struct AutomationDetailView: View {
    @ObservedObject var model: ChatViewModel
    let automation: AppAutomation

    private var runs: [AppAutomationRun] {
        model.automationRunsByID[automation.id] ?? []
    }

    private var latestRun: AppAutomationRun? {
        model.latestRunByAutomationID[automation.id] ?? runs.first
    }

    /// Whether `bossctl automation pause` is in effect. Derived from the
    /// engine's `automation_paused` health issue (same snapshot the
    /// toolbar toggle reads) — no second RPC, no local flag.
    private var isAutomationPaused: Bool {
        model.isAutomationPaused
    }

    @State private var isEditing = false
    @State private var showDeleteConfirmation = false

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                // Header
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    if let shortID = automation.shortID {
                        Text(ShortIDLabel.automation(shortID))
                            .font(.system(.body, design: .monospaced))
                            .foregroundStyle(.secondary)
                    }
                    Text(automation.name)
                        .font(.title2.weight(.semibold))
                    Spacer(minLength: 8)
                    Toggle("", isOn: Binding(
                        get: { automation.enabled },
                        set: { enabled in
                            if enabled {
                                model.enableAutomation(id: automation.id)
                            } else {
                                model.disableAutomation(id: automation.id)
                            }
                        }
                    ))
                    .labelsHidden()
                    .help(automation.enabled ? "Disable automation" : "Enable automation")
                    .disabled(!model.isConnected)
                }

                Divider()

                // Schedule
                AutomationDetailSection(title: "Schedule") {
                    LabeledContent("Schedule", value: automation.trigger.humanReadable)
                    LabeledContent("Cron", value: automation.trigger.cronExpression)
                    LabeledContent("Timezone", value: automation.trigger.timezone)
                }

                // Status
                AutomationDetailSection(title: "Status") {
                    LabeledContent("Enabled") {
                        Text(automation.enabled ? "Yes" : "No")
                            .foregroundStyle(automation.enabled ? .primary : .secondary)
                    }
                    if let outcome = automation.lastOutcomeLabel {
                        LabeledContent("Last outcome", value: outcome)
                    }
                    // Level 2: show the why from the most recent run's detail.
                    if let detail = latestRun?.displayDetail, !detail.isEmpty {
                        LabeledContent("Reason") {
                            VStack(alignment: .trailing, spacing: 2) {
                                Text(detail)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                                if let taskID = latestRun?.producedTaskID {
                                    ProducedTaskLink(model: model, taskID: taskID)
                                }
                            }
                        }
                    }
                    if let nextDue = automation.nextDueAt {
                        LabeledContent("Next fire") {
                            Text(AutomationTime.nextFire(nextDue, now: Date(), paused: isAutomationPaused))
                                .help(AutomationTime.absolute(nextDue) ?? nextDue)
                        }
                    } else if automation.enabled {
                        LabeledContent("Next fire", value: isAutomationPaused ? "Paused" : "Pending")
                    }
                    if let lastFired = automation.lastFiredAt {
                        LabeledContent("Last fired") {
                            Text(AutomationTime.relative(lastFired, now: Date()))
                                .help(AutomationTime.absolute(lastFired) ?? lastFired)
                        }
                    }
                    let openCount = model.openTaskCountByAutomationID[automation.id] ?? 0
                    LabeledContent("Open tasks", value: "\(openCount) / \(automation.openTaskLimit)")
                }

                // Level 3: run history (newest first).
                if !runs.isEmpty {
                    AutomationDetailSection(title: "Recent Runs") {
                        ForEach(runs) { run in
                            AutomationRunRow(model: model, run: run)
                        }
                    }
                }

                // Instruction
                AutomationDetailSection(title: "Standing Instruction") {
                    Text(automation.standingInstruction)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }

                // Settings
                AutomationDetailSection(title: "Settings") {
                    LabeledContent("Open task limit", value: "\(automation.openTaskLimit)")
                    if let repo = automation.repoRemoteURL {
                        LabeledContent("Repo", value: repo)
                    } else {
                        LabeledContent("Repo", value: "Product default")
                    }
                    if let windowSecs = automation.catchUpWindowSecs {
                        LabeledContent("Catch-up window", value: WorkerStaleness.format(seconds: windowSecs))
                    }
                }

                // Actions
                HStack(spacing: 12) {
                    Button("Edit") {
                        isEditing = true
                    }
                    .disabled(!model.isConnected)

                    Button("Delete…", role: .destructive) {
                        showDeleteConfirmation = true
                    }
                    .disabled(!model.isConnected)
                }
                .padding(.top, 4)
            }
            .padding(20)
            .frame(maxWidth: .infinity, alignment: .topLeading)
        }
        .sheet(isPresented: $isEditing) {
            AutomationEditSheet(
                mode: .edit(automation: automation),
                onSave: { name, cron, tz, instruction, limit, _, repo in
                    guard model.canSubmitUserActions() else { return }
                    model.updateAutomation(
                        id: automation.id,
                        name: name,
                        cron: cron,
                        timezone: tz,
                        standingInstruction: instruction,
                        openTaskLimit: limit
                    )
                    isEditing = false
                },
                onCancel: { isEditing = false }
            )
        }
        .confirmationDialog(
            "Delete Automation",
            isPresented: $showDeleteConfirmation,
            titleVisibility: .visible
        ) {
            Button("Delete \"\(automation.name)\"", role: .destructive) {
                model.deleteAutomation(id: automation.id)
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This will permanently delete the automation and its run history. Tasks already produced by this automation are not affected.")
        }
    }

}

/// Pure helpers for rendering an automation's scheduling timestamps
/// ("Next fire", "Last fired"). The engine stores both `next_due_at`
/// and `last_fired_at` as UTC epoch seconds serialised to a string
/// (e.g. "1780295100"), which is unreadable raw — so the primary
/// display is a relative form ("in 21 minutes", "2 hours ago") with the
/// absolute local time relegated to a hover tooltip. Kept free of
/// SwiftUI so the formatting contract can be unit-tested without
/// hosting a view (mirrors `WorkerStaleness`).
enum AutomationTime {
    /// Parse the engine's timestamp. Both fields are UTC epoch seconds
    /// as a string; an RFC 3339 / ISO 8601 string is accepted as a
    /// fallback in case a surface ever feeds this differently.
    static func parse(_ raw: String) -> Date? {
        let trimmed = raw.trimmingCharacters(in: .whitespaces)
        if trimmed.isEmpty { return nil }
        if let epoch = Int64(trimmed) {
            return Date(timeIntervalSince1970: TimeInterval(epoch))
        }
        for formatter in isoFormatters {
            if let date = formatter.date(from: trimmed) { return date }
        }
        return nil
    }

    /// The "Next fire" cell's text for an automation whose `next_due_at` is
    /// set. `next_due_at` on its own is not a prediction of the next fire:
    ///
    /// - **While automation is globally paused** the scheduler evaluates
    ///   nothing at all, so the parked timestamp says when the occurrence
    ///   *was* due, not when anything will happen. Rendering it produced
    ///   "Next fire in 18 minutes" for an automation that would not fire
    ///   until a human ran `bossctl automation resume`.
    /// - **A timestamp at or before now** means the occurrence has not been
    ///   consumed yet — it is being retried after a transient pre-start
    ///   failure, or the pass has not run since it came due. "2 hours ago"
    ///   under a "Next fire" label reads as a rendering bug rather than a
    ///   state; the "Reason" row directly above carries the why.
    static func nextFire(_ raw: String, now: Date, paused: Bool) -> String {
        if paused { return "Paused" }
        guard let date = parse(raw) else { return raw }
        return date <= now ? "Due now" : relative(raw, now: now)
    }

    /// Human-readable relative form ("in 21 minutes", "2 hours ago").
    /// Falls back to the raw string when unparseable so a future format
    /// change degrades to the old behaviour rather than rendering blank.
    static func relative(_ raw: String, now: Date) -> String {
        guard let date = parse(raw) else { return raw }
        let formatter = RelativeDateTimeFormatter()
        formatter.unitsStyle = .full
        return formatter.localizedString(for: date, relativeTo: now)
    }

    /// Absolute local time ("Jun 1, 2026 at 3:45 PM") for the secondary
    /// tooltip detail. Returns `nil` when unparseable.
    static func absolute(_ raw: String) -> String? {
        guard let date = parse(raw) else { return nil }
        let formatter = DateFormatter()
        formatter.dateStyle = .medium
        formatter.timeStyle = .short
        return formatter.string(from: date)
    }

    private nonisolated(unsafe) static let isoFormatters: [ISO8601DateFormatter] = {
        let plain = ISO8601DateFormatter()
        plain.formatOptions = [.withInternetDateTime]
        let fractional = ISO8601DateFormatter()
        fractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return [plain, fractional]
    }()
}

/// Tappable `"T<short id>"` badge for a produced task, mirroring the
/// attention association reveal-in-kanban affordance. Historical tasks omitted
/// from the board still offer a link; the engine resolves them on click.
private struct ProducedTaskLink: View {
    @ObservedObject var model: ChatViewModel
    let taskID: String

    var body: some View {
        if let task = model.task(withID: taskID), let shortID = task.shortID {
            Button {
                model.revealWorkCard(taskID, productID: task.productID)
            } label: {
                Text(ShortIDLabel.task(shortID))
                    .font(.system(.caption2, design: .monospaced))
            }
            .buttonStyle(.link)
            .help("Reveal task \(ShortIDLabel.task(shortID)) in the kanban")
        } else if model.missingProducedTaskIDs.contains(taskID) {
            Text("Task no longer exists")
                .font(.caption2)
                .foregroundStyle(.secondary)
        } else {
            Button("Open task") { model.openProducedTask(id: taskID) }
                .buttonStyle(.link)
                .help("Find this task and reveal it in the kanban")
        }
    }
}

private struct AutomationDetailSection<Content: View>: View {
    let title: String
    @ViewBuilder let content: () -> Content

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(title)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(.secondary)
            content()
        }
    }
}

// MARK: - Run history row

private struct AutomationRunRow: View {
    @ObservedObject var model: ChatViewModel
    let run: AppAutomationRun

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: 6) {
                Text(run.outcomeLabel)
                    .font(.caption)
                    .foregroundStyle(runOutcomeColor(for: run.outcome))
                if let taskID = run.producedTaskID {
                    ProducedTaskLink(model: model, taskID: taskID)
                }
                Spacer(minLength: 0)
                Text(AutomationTime.relative(run.scheduledFor, now: Date()))
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .help(AutomationTime.absolute(run.scheduledFor) ?? run.scheduledFor)
            }
            if let detail = run.displayDetail, !detail.isEmpty {
                Text(detail)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
        }
        .padding(.vertical, 2)
    }

    private func runOutcomeColor(for outcome: String) -> Color {
        switch outcome {
        case "produced_task": return .green
        case "skipped": return .secondary
        case "suppressed_at_limit": return .orange
        case "pool_throttled": return .secondary
        case "triage_running": return .blue
        case "failed_will_retry": return .orange
        case "failed_gave_up": return .red
        default: return .secondary
        }
    }
}

// MARK: - Create / Edit sheet

enum AutomationEditMode {
    case create(productID: String)
    case edit(automation: AppAutomation)
}

struct AutomationEditSheet: View {
    let mode: AutomationEditMode
    let onSave: (String, String, String, String, Int, Bool, String?) -> Void
    let onCancel: () -> Void

    @State private var name: String = ""
    @State private var selectedPreset: SchedulePreset = .weekdayAfternoon
    @State private var customCron: String = ""
    @State private var timezone: String = TimeZone.current.identifier
    @State private var standingInstruction: String = ""
    @State private var openTaskLimit: Int = 1
    @State private var enabled: Bool = true
    @State private var repoRemoteURL: String = ""

    private var isEdit: Bool {
        if case .edit = mode { return true }
        return false
    }

    private var effectiveCron: String {
        if selectedPreset == .custom {
            return customCron.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return selectedPreset.cronExpression ?? ""
    }

    private var isValid: Bool {
        let trimmedName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let cron = effectiveCron
        let trimmedInstruction = standingInstruction.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedName.isEmpty, !trimmedInstruction.isEmpty, !timezone.isEmpty else { return false }
        // Basic cron validation: 5 whitespace-separated fields
        let fields = cron.split(separator: " ", omittingEmptySubsequences: true)
        return fields.count == 5
    }

    var body: some View {
        VStack(spacing: 0) {
            // Header
            HStack {
                Text(isEdit ? "Edit Automation" : "New Automation")
                    .font(.headline)
                Spacer()
            }
            .padding(.horizontal, 20)
            .padding(.top, 20)
            .padding(.bottom, 16)

            Divider()

            ScrollView {
                VStack(alignment: .leading, spacing: 20) {
                    // Name
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Name")
                            .font(.subheadline.weight(.semibold))
                        TextField("e.g. Fix clippy warnings", text: $name)
                            .textFieldStyle(.roundedBorder)
                    }

                    // Schedule
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Schedule")
                            .font(.subheadline.weight(.semibold))

                        Picker("Preset", selection: $selectedPreset) {
                            ForEach(SchedulePreset.allCases) { preset in
                                Text(preset.label).tag(preset)
                            }
                        }
                        .labelsHidden()

                        if selectedPreset == .custom {
                            TextField("Cron expression (e.g. 0 14 * * 1-5)", text: $customCron)
                                .textFieldStyle(.roundedBorder)
                                .font(.system(.body, design: .monospaced))
                        } else {
                            Text(effectiveCron)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.secondary)
                                .padding(.horizontal, 8)
                                .padding(.vertical, 4)
                                .background(Color(nsColor: .quaternaryLabelColor).opacity(0.15))
                                .clipShape(RoundedRectangle(cornerRadius: 4))
                        }

                        VStack(alignment: .leading, spacing: 4) {
                            Text("Timezone")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            TimezonePicker(selection: $timezone)
                        }
                    }

                    // Standing instruction
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Standing Instruction")
                            .font(.subheadline.weight(.semibold))
                        Text("Describe the recurring maintenance task for the triage agent.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        TextEditor(text: $standingInstruction)
                            .font(.callout)
                            .frame(minHeight: 100, maxHeight: 200)
                            .overlay(
                                RoundedRectangle(cornerRadius: 6)
                                    .stroke(Color(nsColor: .separatorColor), lineWidth: 1)
                            )
                    }

                    // Settings
                    VStack(alignment: .leading, spacing: 10) {
                        Text("Settings")
                            .font(.subheadline.weight(.semibold))

                        HStack {
                            Text("Open task limit")
                                .font(.callout)
                            Spacer()
                            Stepper("\(openTaskLimit)", value: $openTaskLimit, in: 1...10)
                        }

                        if !isEdit {
                            Toggle("Start enabled", isOn: $enabled)
                        }

                        VStack(alignment: .leading, spacing: 4) {
                            Text("Repo (optional)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            TextField("Repo remote URL — leave blank to use product default", text: $repoRemoteURL)
                                .textFieldStyle(.roundedBorder)
                                .font(.callout)
                        }
                    }
                }
                .padding(20)
            }

            Divider()

            HStack {
                Button("Cancel", role: .cancel) { onCancel() }
                Spacer()
                Button(isEdit ? "Save" : "Create") {
                    let repoArg = repoRemoteURL.trimmingCharacters(in: .whitespacesAndNewlines)
                    onSave(
                        name.trimmingCharacters(in: .whitespacesAndNewlines),
                        effectiveCron,
                        timezone,
                        standingInstruction.trimmingCharacters(in: .whitespacesAndNewlines),
                        openTaskLimit,
                        enabled,
                        repoArg.isEmpty ? nil : repoArg
                    )
                }
                .buttonStyle(.borderedProminent)
                .disabled(!isValid)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 16)
        }
        .frame(width: 520)
        .onAppear { populateFromMode() }
    }

    private func populateFromMode() {
        guard case .edit(let automation) = mode else { return }
        name = automation.name
        standingInstruction = automation.standingInstruction
        openTaskLimit = automation.openTaskLimit
        enabled = automation.enabled
        repoRemoteURL = automation.repoRemoteURL ?? ""
        timezone = automation.trigger.timezone
        let cron = automation.trigger.cronExpression
        if let preset = SchedulePreset.preset(forCron: cron) {
            selectedPreset = preset
        } else {
            selectedPreset = .custom
            customCron = cron
        }
    }
}

// MARK: - Timezone picker

private struct TimezonePicker: View {
    @Binding var selection: String

    private let commonZones: [String] = {
        let preferred = [
            "America/Los_Angeles",
            "America/Denver",
            "America/Chicago",
            "America/New_York",
            "America/Sao_Paulo",
            "Europe/London",
            "Europe/Paris",
            "Europe/Berlin",
            "Asia/Tokyo",
            "Asia/Shanghai",
            "Asia/Kolkata",
            "Australia/Sydney",
            "UTC",
        ]
        let system = TimeZone.current.identifier
        var all = preferred
        if !all.contains(system) { all.insert(system, at: 0) }
        return all
    }()

    var body: some View {
        Picker("Timezone", selection: $selection) {
            ForEach(commonZones, id: \.self) { tz in
                Text(tz).tag(tz)
            }
            Divider()
            ForEach(otherZones, id: \.self) { tz in
                Text(tz).tag(tz)
            }
        }
        .labelsHidden()
    }

    private var otherZones: [String] {
        TimeZone.knownTimeZoneIdentifiers
            .filter { !commonZones.contains($0) }
            .sorted()
    }
}
