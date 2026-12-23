import SwiftUI

// ===========================================================================
// Parking: the owner's explicit "not now" for a task, chore or project.
//
// The engine owns the semantics (see `tools/boss/engine/work-db/src/parking.rs`
// and section 1 of `docs/designs/task-persistence-parking-and-autonomous-
// progression.md`): a parked row keeps its lifecycle status and is skipped by
// automatic dispatch and upkeep. This file is the app side only: the request
// the context menus raise, the confirmation sheet, the board filter's
// "is this row parked" answer, and the grey chip a parked card carries.
// ===========================================================================

/// What the park sheet is confirming. Projects park every open task in them.
struct ParkRequest: Identifiable, Equatable {
    /// `park` asks only for a reason. The other two pick the date the engine
    /// resumes a task or chore on; projects take no date.
    enum Mode: Equatable {
        case park
        case parkUntil
        case changeDate(current: Date)
    }

    let id: String
    let name: String
    let isProject: Bool
    var mode: Mode = .park
}

/// What the park sheet confirmed.
struct ParkSubmission: Equatable {
    var reason: String?
    var wakeAt: Date?
}

/// The `wake` field of the park request.
enum ParkWakeChange: Equatable {
    case at(Date)
    case clear

    var wireValue: Any {
        switch self {
        case .at(let date): return ["at": FriendlyDate.rfc3339(date)]
        case .clear: return "clear"
        }
    }
}

/// The park entries a card's context menu shows. Pure so each branch is
/// unit-tested.
enum ParkMenuAction: Equatable {
    /// "Park…" and "Park until…".
    case park
    /// Parked with no date: "Unpark" and "Park until…".
    case unpark
    /// Parked until a date: "Start now", "Change date…" and "Remove date".
    case dated(Date)
    case unparkDisabled(String)
    case none

    static func decide(
        kind: String, status: String, isParked: Bool, hasDirectStamp: Bool, projectParked: Bool,
        wakeAt: Date? = nil
    ) -> ParkMenuAction {
        if isParked {
            if kind == "revision" {
                return .unparkDisabled("A revision follows its parent PR. Unpark the parent instead.")
            }
            if projectParked || !hasDirectStamp {
                // The engine refuses a per-row un-park while the project is
                // parked, even when the row also carries its own stamp.
                return .unparkDisabled("Its project is parked. Unpark the project first.")
            }
            if let wakeAt { return .dated(wakeAt) }
            return .unpark
        }
        if kind != "revision", status != "done", status != "archived" { return .park }
        return .none
    }
}

/// The "Parked · <relative time or resume date> · <reason>" chip, with the
/// strings fixed at snapshot-build time so the card snapshot stays pure and `Equatable`.
struct ParkedChipPresentation: Equatable {
    /// Chip text, e.g. `Parked · 3 hr. ago · waiting on the design review`.
    let text: String
    /// Full, untruncated explanation for the tooltip.
    let tooltip: String
    /// The row still has a live execution that parking let run to its end.
    let finishingCurrentRun: Bool

    /// `parkedAt` and `parkedUntil` are the engine's epoch-seconds decimal
    /// strings. An unparseable stamp drops the time rather than the chip: the
    /// row is still parked.
    static func make(
        parkedAt: String?,
        reason: String?,
        viaProject: Bool,
        finishingCurrentRun: Bool,
        now: Date,
        parkedUntil: String? = nil,
        calendar: Calendar = .current
    ) -> ParkedChipPresentation {
        let wakeAt = parkedUntil.flatMap { FriendlyDate.parse($0) }
        var parts = ["Parked"]
        var tooltipParts = [viaProject ? "Parked with its project" : "Parked"]
        if let parkedAt, let date = FriendlyDate.parse(parkedAt) {
            // Clamp so clock skew between engine and app never reads "in 3 sec.".
            let relative = date >= now ? "just now" : FriendlyDate.relative(date, now: now)
            // A dated park says when it ends instead of when it began.
            if wakeAt == nil { parts.append(relative) }
            tooltipParts.append(FriendlyDate.absolute(date, calendar: calendar))
        }
        if let wakeAt {
            let at = calendar.isDate(wakeAt, inSameDayAs: now) ? "at " : ""
            let when = at + FriendlyDate.format(wakeAt, now: now, calendar: calendar)
            parts.append(wakeAt > now ? "resumes \(when)" : "was due \(when)")
            tooltipParts.append("Resumes \(FriendlyDate.absolute(wakeAt, calendar: calendar))")
        }
        let trimmed = reason?.trimmingCharacters(in: .whitespacesAndNewlines)
        if let trimmed, !trimmed.isEmpty {
            parts.append(trimmed)
            tooltipParts.append(trimmed)
        }
        let end = wakeAt == nil ? "it is un-parked" : "then, or until you start it"
        var tooltip = tooltipParts.joined(separator: " · ")
            + ". Hidden from the default board; no automatic dispatch, CI fixes, conflict resolution or review runs for it until \(end)."
        if finishingCurrentRun {
            tooltip += " Its current run is allowed to finish."
        }
        return ParkedChipPresentation(
            text: parts.joined(separator: " · "),
            tooltip: tooltip,
            finishingCurrentRun: finishingCurrentRun
        )
    }
}

/// Grey capsule in the style of `FutureScopeBadge`.
struct ParkedChip: View {
    let presentation: ParkedChipPresentation

    var body: some View {
        HStack(spacing: 3) {
            Image(systemName: "pause.circle.fill")
                .font(.caption2)
            Text(presentation.text)
                .font(.caption.weight(.semibold))
                .lineLimit(1)
                .truncationMode(.tail)
        }
        .foregroundStyle(Color.secondary)
        .padding(.horizontal, 6)
        .padding(.vertical, 3)
        .background(Color.secondary.opacity(0.12))
        .clipShape(Capsule())
        .help(presentation.tooltip)
        .accessibilityLabel(presentation.text)
        .accessibilityValue(presentation.tooltip)
    }
}

/// The chip, plus a "finishing current run" sub-label while the parked row
/// still has a live execution.
struct WorkBoardCardParkedRow: View, @MainActor Equatable {
    let presentation: ParkedChipPresentation

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.presentation == rhs.presentation
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            ParkedChip(presentation: presentation)
            if presentation.finishingCurrentRun {
                Text("Finishing current run")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .padding(.leading, 6)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Confirmation sheet for "Park…", "Park until…" and "Change date…": an
/// optional reason and, for the dated forms, when to resume. A confirmation of
/// an action the user just chose, which `AGENTS.md` allows.
struct ParkWorkItemSheet: View {
    let request: ParkRequest
    let onCancel: () -> Void
    let onPark: (ParkSubmission) -> Void

    @State private var reason = ""
    @State private var wakeAt: Date

    init(
        request: ParkRequest,
        onCancel: @escaping () -> Void,
        onPark: @escaping (ParkSubmission) -> Void,
        now: Date = Date()
    ) {
        self.request = request
        self.onCancel = onCancel
        self.onPark = onPark
        if case .changeDate(let current) = request.mode, current > now {
            _wakeAt = State(initialValue: current)
        } else {
            _wakeAt = State(initialValue: Self.defaultWakeAt(now: now))
        }
    }

    /// Tomorrow at 9 AM local: a date in the future that is easy to adjust.
    static func defaultWakeAt(now: Date, calendar: Calendar = .current) -> Date {
        let tomorrow = calendar.date(byAdding: .day, value: 1, to: now) ?? now.addingTimeInterval(86400)
        return calendar.date(bySettingHour: 9, minute: 0, second: 0, of: tomorrow) ?? tomorrow
    }

    private var isDated: Bool { request.mode != .park }

    private var isChange: Bool {
        if case .changeDate = request.mode { return true }
        return false
    }

    private var title: String {
        switch request.mode {
        case .park: return "Park \u{201C}\(request.name)\u{201D}?"
        case .parkUntil: return "Park \u{201C}\(request.name)\u{201D} until\u{2026}"
        case .changeDate: return "Change when \u{201C}\(request.name)\u{201D} resumes"
        }
    }

    private var explanation: String {
        let scope = request.isProject
            ? "every open task in this project"
            : "this item"
        let parking = "Parking hides \(scope) from the default board and stops automatic dispatch, CI fixes, conflict resolution and review for it."
        switch request.mode {
        case .park:
            return parking + " A run that is already in progress is allowed to finish. Un-park it any time; it is brought up to date before work resumes."
        case .parkUntil:
            return parking + " A run that is in progress is stopped. At the time you pick, it is queued again; the dispatch pause, focus, concurrency limits and unfinished prerequisites still apply."
        case .changeDate:
            return "It stays parked until the new time, then it is queued again."
        }
    }

    private var confirmTitle: String { isChange ? "Change Date" : "Park" }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(title)
                .font(.title3.weight(.semibold))
                .lineLimit(2)
            Text(explanation)
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if isDated {
                DatePicker(
                    "Resume", selection: $wakeAt, in: Date()...,
                    displayedComponents: [.date, .hourAndMinute]
                )
                .datePickerStyle(.compact)
                // Ticks so a sheet left open notices its time passing.
                TimelineView(.periodic(from: .now, by: 1)) { timeline in
                    if Self.hasPassed(wakeAt, now: timeline.date) {
                        Text("That time has passed. Pick a later one.")
                            .font(.caption)
                            .foregroundStyle(.red)
                    } else {
                        Text("Resumes \(FriendlyDate.format(wakeAt, includeTodayLabel: true)), \(FriendlyDate.relative(wakeAt))")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .help(FriendlyDate.absolute(wakeAt))
                    }
                }
            }
            if !isChange {
                TextField("Reason (optional)", text: $reason, axis: .vertical)
                    .textFieldStyle(.roundedBorder)
                    .lineLimit(1...4)
                    .onSubmit(park)
            }
            HStack {
                Spacer()
                Button("Cancel", role: .cancel, action: onCancel)
                    .keyboardShortcut(.cancelAction)
                TimelineView(.periodic(from: .now, by: 1)) { timeline in
                    Button(confirmTitle, action: park)
                        .keyboardShortcut(.defaultAction)
                        .disabled(!canSubmit(now: timeline.date))
                }
            }
        }
        .padding(20)
        .frame(width: 420)
    }

    static func hasPassed(_ wakeAt: Date, now: Date) -> Bool { wakeAt <= now }

    /// An undated park can always be sent; a dated one only for a future time,
    /// which the engine would otherwise refuse after the sheet had closed.
    func canSubmit(now: Date) -> Bool { !isDated || !Self.hasPassed(wakeAt, now: now) }

    private func park() {
        // Also reached by Return in the reason field, and between two ticks.
        guard canSubmit(now: Date()) else { return }
        let trimmed = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        onPark(ParkSubmission(reason: trimmed.isEmpty ? nil : trimmed, wakeAt: isDated ? wakeAt : nil))
    }
}

// MARK: - Model

extension ChatViewModel {
    /// Execution states in which a worker is still running for the row.
    /// Parking never kills a live execution (design section 1.3), so a parked
    /// card in one of these is "finishing its current run".
    static let liveExecutionStatuses: Set<String> = ["claimed", "running", "waiting_human"]

    /// Parked projects across every product, keyed by id. Cached across
    /// renders until work data changes, so per-row checks are dictionary
    /// lookups instead of a linear project scan per task.
    var parkedProjectsByID: [String: WorkProject] {
        if let cachedParkedProjects { return cachedParkedProjects }
        var result: [String: WorkProject] = [:]
        for projects in projectsByProductID.values {
            for project in projects where project.isParked { result[project.id] = project }
        }
        cachedParkedProjects = result
        return result
    }

    /// The park stamp that applies to `task`: its own, else its project's
    /// (the engine's predicate treats a row in a parked project as parked even
    /// before the cascade stamp lands). `nil` when the row is not parked.
    /// A revision relies on the stamp the engine inherits onto it from its
    /// chain root; the app does not resolve the root itself.
    /// Pass `parkedProjects` when checking many rows in one pass.
    func parkStamp(
        for task: WorkTask, parkedProjects: [String: WorkProject]? = nil
    ) -> (parkedAt: String?, reason: String?, viaProject: Bool)? {
        if task.hasOwnParkStamp {
            return (task.parkedAt, task.parkedReason, task.isParkedViaProject)
        }
        guard task.status != "done", task.status != "archived",
              let projectID = task.projectID,
              let project = (parkedProjects ?? parkedProjectsByID)[projectID]
        else { return nil }
        return (project.parkedAt, project.parkedReason, true)
    }

    /// Whether the default board leaves `task` off. Finished work is never
    /// parked, matching the engine.
    func isParked(_ task: WorkTask, parkedProjects: [String: WorkProject]? = nil) -> Bool {
        parkStamp(for: task, parkedProjects: parkedProjects) != nil
    }

    /// Parked open tasks and chores in `projectID`, for the sidebar count.
    /// Revision rows follow their parent and are not counted separately.
    func parkedTaskCount(forProjectID projectID: String) -> Int {
        sidebarCounts.projects[projectID, default: .init()].parked
    }

    /// What the card context menu offers for `task`.
    func parkMenuAction(for task: WorkTask) -> ParkMenuAction {
        let projectParked = task.projectID.map { parkedProjectsByID[$0] != nil } ?? false
        return ParkMenuAction.decide(
            kind: task.kind, status: task.status,
            isParked: isParked(task),
            hasDirectStamp: task.hasOwnParkStamp && !task.isParkedViaProject,
            projectParked: projectParked,
            wakeAt: task.parkedUntil.flatMap { FriendlyDate.parse($0) }
        )
    }

    func parkedChipPresentation(for task: WorkTask, now: Date = Date()) -> ParkedChipPresentation? {
        guard let stamp = parkStamp(for: task) else { return nil }
        let status = taskRuntime(for: task.id)?.executionStatus ?? ""
        // Under a parked project the item's own date cannot resume it.
        let projectParked = task.projectID.map { parkedProjectsByID[$0] != nil } ?? false
        return ParkedChipPresentation.make(
            parkedAt: stamp.parkedAt,
            reason: stamp.reason,
            viaProject: stamp.viaProject,
            finishingCurrentRun: Self.liveExecutionStatuses.contains(status),
            now: now,
            parkedUntil: projectParked ? nil : task.parkedUntil
        )
    }

    func requestPark(task: WorkTask) {
        pendingParkRequest = ParkRequest(id: task.id, name: task.name, isProject: false)
    }

    func requestParkUntil(task: WorkTask) {
        pendingParkRequest = ParkRequest(id: task.id, name: task.name, isProject: false, mode: .parkUntil)
    }

    func requestChangeParkDate(task: WorkTask, current: Date) {
        pendingParkRequest = ParkRequest(
            id: task.id, name: task.name, isProject: false, mode: .changeDate(current: current)
        )
    }

    /// Keep the item parked but stop it resuming by itself.
    func removeParkDate(id: String) {
        engine.sendParkWorkItem(id: id, parked: true, wake: .clear)
    }

    func requestPark(project: WorkProject) {
        pendingParkRequest = ParkRequest(id: project.id, name: project.name, isProject: true)
    }

    func dismissParkRequest() {
        pendingParkRequest = nil
    }

    func submitPark(_ request: ParkRequest, _ submission: ParkSubmission) {
        pendingParkRequest = nil
        // Engine refusals come back as an unattributed `workError` and land on
        // the passive `workErrorMessage` banner, so the request id is not kept.
        engine.sendParkWorkItem(
            id: request.id, parked: true, reason: submission.reason, wake: submission.wakeAt.map { .at($0) }
        )
    }

    /// Un-park a task, chore or project ("Start now" for a dated park). The
    /// engine's reply (and the
    /// invalidation push for a project's cascaded children) updates the board.
    func unpark(id: String) {
        engine.sendParkWorkItem(id: id, parked: false)
    }
}
