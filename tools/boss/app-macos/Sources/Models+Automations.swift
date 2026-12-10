import Foundation

// ===========================================================================
// Automation models. Swift mirrors of `boss_protocol::Automation` and
// `boss_protocol::AutomationRun` — standing instructions that periodically ask
// whether a concrete maintenance task exists and, if so, spawn one via a triage
// agent. Also holds the app's top-level `NavigationMode` and the schedule-picker
// vocabulary backing the Automations pane. Split out of Models.swift to keep
// that file under the repo's file-size check.
// ===========================================================================

enum NavigationMode: String, CaseIterable, Identifiable {
    case agents = "Agents"
    case work = "Work"
    case designs = "Designs"
    case automations = "Automations"
    case ideas = "Ideas"

    var id: String { rawValue }
}

/// Which toolbar sidebar toggle is the one control for a top-level page.
///
/// The Work `NavigationSplitView` is always mounted (opacity 0 on other
/// tabs, so Ghostty surfaces stay alive). Its system `.sidebarToggle` is
/// the regular working control. Overlay pages that own a nested split
/// (Designs, Ideas) hide that control so AppKit does not show two; Agents
/// has no sidebar, so the control is hidden there too. Automations reuses
/// the Work control instead of contributing a second, disabled one.
enum WindowSidebarChrome {
    static func keepsWorkSplitSidebarToggle(_ mode: NavigationMode) -> Bool {
        switch mode {
        case .work, .automations: return true
        case .agents, .designs, .ideas: return false
        }
    }

    static func disablesWorkSplitView(_ mode: NavigationMode) -> Bool {
        !keepsWorkSplitSidebarToggle(mode)
    }

    static func isSidebarToggleEnabled(_ mode: NavigationMode) -> Bool {
        switch mode {
        case .agents: return false
        case .work, .designs, .automations, .ideas: return true
        }
    }
}

/// Trigger specification for an automation. Only the `schedule` variant
/// is implemented in v1; the enum mirrors the Rust `AutomationTrigger`
/// tagged-union shape so new variants can be decoded without a migration.
enum AppAutomationTrigger: Hashable {
    case schedule(cron: String, timezone: String)

    /// Short human-readable description of the schedule, e.g.
    /// "Every weekday at 2pm (America/Los_Angeles)".
    var humanReadable: String {
        switch self {
        case .schedule(let cron, let timezone):
            if let preset = SchedulePreset.preset(forCron: cron) {
                return "\(preset.label) (\(timezone))"
            }
            return "\(cron) (\(timezone))"
        }
    }

    var cronExpression: String {
        switch self {
        case .schedule(let cron, _): return cron
        }
    }

    var timezone: String {
        switch self {
        case .schedule(_, let tz): return tz
        }
    }
}

/// Swift mirror of `boss_protocol::Automation`. A standing instruction
/// that periodically asks whether a concrete maintenance task exists and,
/// if so, spawns one via a triage agent.
struct AppAutomation: Identifiable, Hashable {
    let id: String
    var shortID: Int?
    var productID: String
    var name: String
    var repoRemoteURL: String?
    var trigger: AppAutomationTrigger
    var standingInstruction: String
    var openTaskLimit: Int
    var catchUpWindowSecs: Int?
    var enabled: Bool
    var createdVia: String
    var createdAt: String
    var updatedAt: String
    var lastFiredAt: String?
    var lastOutcome: String?
    var nextDueAt: String?

    var shortLabel: String {
        shortID.map { ShortIDLabel.automation($0) } ?? id
    }

    var lastOutcomeLabel: String? {
        guard let outcome = lastOutcome else { return nil }
        switch outcome {
        case "produced_task": return "Produced task"
        case "skipped": return "Skipped"
        case "suppressed_at_limit": return "At limit"
        case "pool_throttled": return "Queued"
        case "triage_running": return "Running"
        case "failed_will_retry": return "Failed (retrying)"
        case "failed_gave_up": return "Failed"
        default: return outcome.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }
}

/// Swift mirror of `boss_protocol::AutomationRun`. One recorded fire
/// of an automation — includes no-ops and failures for a complete audit trail.
struct AppAutomationRun: Identifiable, Hashable {
    let id: String
    var automationID: String
    var scheduledFor: String
    var startedAt: String
    var finishedAt: String?
    var triageExecutionID: String?
    var outcome: String
    var producedTaskID: String?
    var detail: String?
    /// How many consecutive same-outcome runs this row represents (engine-side
    /// collapsing). `1` for an ungrouped run.
    ///
    /// This counts **occurrences**, not attempts. `automation_runs` is keyed
    /// `(automation_id, scheduled_for)`, so each collapsed row is one distinct
    /// cron occurrence that happened to land on the same outcome as its
    /// neighbours — an hourly automation showing 22 here means 22 separate
    /// hours, each recorded once. Labelling it "retried 22x" claimed it was an
    /// attempt counter for a single occurrence, which it never was.
    var repeatCount: Int = 1

    /// Preserve arbitrary triage explanations. Only the scheduler's exact
    /// legacy catch-up message is translated; newly recorded reasons already
    /// carry readable durations. This also fixes persisted run history.
    var displayDetail: String? {
        guard let detail else { return nil }
        let pattern = /^stale catch-up: occurrence was ([0-9]+)s late \(> catch-up window ([0-9]+)s\); advanced to next$/
        guard let match = detail.wholeMatch(of: pattern),
              let lateness = Int(match.1), let window = Int(match.2) else { return detail }
        return "\(WorkerStaleness.format(seconds: lateness)) late (catch-up window \(WorkerStaleness.format(seconds: window))); skipped to the next run"
    }

    var outcomeLabel: String {
        let base: String
        switch outcome {
        case "produced_task": base = "Produced task"
        case "skipped": base = "Skipped"
        case "suppressed_at_limit": base = "At limit"
        case "pool_throttled": base = "Queued"
        case "triage_running": base = "Running"
        case "failed_will_retry": base = "Failed (retrying)"
        case "failed_gave_up": base = "Failed"
        default: base = outcome.replacingOccurrences(of: "_", with: " ").capitalized
        }
        return repeatCount > 1 ? "\(base), \(repeatCount) occurrences" : base
    }
}

/// Schedule preset vocabulary for the UI picker. Each preset compiles
/// to a 5-field cron expression and a human-readable label. The `custom`
/// case bypasses the picker and lets the user type raw cron.
enum SchedulePreset: String, CaseIterable, Identifiable {
    case weekdayAfternoon = "weekday_afternoon"
    case nightly = "nightly"
    case weeklyMondayMorning = "weekly_monday_morning"
    case hourly = "hourly"
    case custom = "custom"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .weekdayAfternoon: return "Every weekday at 2pm"
        case .nightly: return "Every night at midnight"
        case .weeklyMondayMorning: return "Weekly on Monday at 9am"
        case .hourly: return "Every hour"
        case .custom: return "Custom…"
        }
    }

    /// 5-field cron expression for this preset. `nil` for `.custom`.
    var cronExpression: String? {
        switch self {
        case .weekdayAfternoon: return "0 14 * * 1-5"
        case .nightly: return "0 0 * * *"
        case .weeklyMondayMorning: return "0 9 * * 1"
        case .hourly: return "0 * * * *"
        case .custom: return nil
        }
    }

    /// Reverse-match a cron expression to the preset that produced it,
    /// or `nil` when the expression doesn't match any preset.
    static func preset(forCron cron: String) -> SchedulePreset? {
        SchedulePreset.allCases.first { $0.cronExpression == cron }
    }
}

/// Fetch state for the automations list, keyed by product id in
/// [[ChatViewModel.automationsFetchStateByProductID]]. `nil` (absent) means
/// no fetch has been issued for that product yet.
enum AutomationsFetchState {
    case loading
    case loaded
    case failed(String)
}
