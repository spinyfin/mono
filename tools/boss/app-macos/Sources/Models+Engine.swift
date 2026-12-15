import Foundation

// ===========================================================================
// Engine introspection models. Rows backing the app's diagnostics surfaces —
// execution attempts, settings, health issues, hosts and their capabilities,
// feature flags, and metrics. Split out of Models.swift to keep that file under
// the repo's file-size check.
// ===========================================================================

/// Shared fields from the engine's unified attempt list. The list stays
/// intentionally shallow; Activity requests the source-specific record only
/// once a row is selected.
struct EngineAttemptListEntry: Identifiable, Hashable {
    let id: String
    let productID: String
    let createdAt: String
    let extra: [String: String]
    let kind: String
    let prURL: String
    let status: String
    let failureReason: String?
    let finishedAt: String?
    let startedAt: String?
    let workItemID: String?

    var kindLabel: String {
        switch kind {
        case "conflict": return "Conflict"
        case "ci":
            switch extra["attempt_kind"] {
            case "fix": return "CI fix"
            case "retrigger": return "CI retrigger"
            default: return "CI"
            }
        case "rebase": return "Rebase"
        default: return kind
        }
    }

    var detailRequestType: String? {
        switch kind {
        case "conflict": return "get_conflict_resolution"
        case "ci": return "get_ci_remediation"
        default: return nil
        }
    }

    var hasKindSpecificDetail: Bool {
        detailRequestType != nil
    }
}

/// The engine-owned sources that can surface in the toolbar's background-work
/// snapshot. Unknown source values remain visible so the toolbar count stays
/// faithful to the engine's snapshot.
enum BackgroundWorkKind: Hashable {
    case projectPlanner
    case conflictRemediation
    case unknown(String)

    init(rawValue: String) {
        switch rawValue {
        case "project_planner": self = .projectPlanner
        case "conflict_remediation": self = .conflictRemediation
        default: self = .unknown(rawValue)
        }
    }
}

/// One engine-authored item in the background-work snapshot returned alongside
/// the unified attempt list when requested.
struct BackgroundWorkItem: Identifiable, Hashable {
    let id: String
    let kind: BackgroundWorkKind
    let phase: String
    let productID: String
    let sourceID: String
    let title: String
    let projectID: String?
    let startedAt: String?
    let workItemID: String?

    /// `true` for the project-planner source. The project-card hourglass
    /// matches on this plus `projectID` / `sourceID`; other kinds stay
    /// in the snapshot for the toolbar count and must not drive planner UI.
    var isProjectPlanner: Bool {
        if case .projectPlanner = kind { return true }
        return false
    }
}

/// Source-specific detail for a selected unified attempt row. The list itself
/// uses `EngineAttemptListEntry`; this enum is populated only by a selected
/// row's kind-specific get request.
enum EngineAttemptRow: Hashable {
    case conflictResolution(WorkConflictResolution)
    case ciRemediation(WorkCiRemediation)

}

/// Snapshot of one per-installation setting, decoded from a
/// `settings_list` response. Mirrors `boss_protocol::SettingSnapshot`.
struct EngineSetting: Identifiable, Hashable {
    var id: String { key }
    let key: String
    let description: String
    let defaultEnabled: Bool
    let enabled: Bool
}

/// Stable keys for registered coordinator string/selection settings.
enum CoordinatorSettingKey {
    static let interactiveDriver = "coordinator.driver"
    static let interactiveModel = "coordinator.model"
    static let interactiveEffort = "coordinator.effort"
    static let interactiveCodexModel = "coordinator.codex_model"
    static let interactiveCodexEffort = "coordinator.codex_effort"
    static let backgroundModel = "bg_coordinator.model"
    static let backgroundEffort = "bg_coordinator.effort"
}

/// Snapshot of one per-installation string/selection setting, decoded from
/// `settings_list.string_settings`. Mirrors `boss_protocol::StringSettingSnapshot`.
struct EngineStringSetting: Identifiable, Hashable, Sendable {
    var id: String { key }
    let key: String
    let description: String
    let defaultValue: String
    let value: String
    let allowedValues: [String]
    let allowsCustom: Bool
}

/// Desired versus running driver, model, and effort state for one coordinator lane.
/// Mirrors `boss_protocol::CoordinatorConfigStatus`.
struct CoordinatorConfigStatus: Hashable, Sendable {
    let driver: String
    let configuredDriver: String
    let model: String
    let effort: String
    let configuredModel: String
    let envOverrideVar: String?
    let envOverrideValue: String?
    let running: Bool
    let runningDriver: String?
    let runningModel: String?
    let runningEffort: String?
    let restartPending: Bool
    let busy: Bool
    let enabled: Bool
    let codexFlagEnabled: Bool
    let nativeChatEnabled: Bool

    init(
        driver: String = "claude",
        configuredDriver: String = "claude",
        model: String,
        effort: String,
        configuredModel: String,
        envOverrideVar: String?,
        envOverrideValue: String?,
        running: Bool,
        runningDriver: String? = nil,
        runningModel: String?,
        runningEffort: String?,
        restartPending: Bool,
        busy: Bool,
        enabled: Bool,
        codexFlagEnabled: Bool = false,
        nativeChatEnabled: Bool = false
    ) {
        self.driver = driver
        self.configuredDriver = configuredDriver
        self.model = model
        self.effort = effort
        self.configuredModel = configuredModel
        self.envOverrideVar = envOverrideVar
        self.envOverrideValue = envOverrideValue
        self.running = running
        self.runningDriver = runningDriver
        self.runningModel = runningModel
        self.runningEffort = runningEffort
        self.restartPending = restartPending
        self.busy = busy
        self.enabled = enabled
        self.codexFlagEnabled = codexFlagEnabled
        self.nativeChatEnabled = nativeChatEnabled
    }

    var hasEnvOverride: Bool {
        envOverrideVar != nil && envOverrideValue != nil
    }

    var isCodexEffective: Bool {
        driver == "codex"
    }

    var isCodexConfigured: Bool {
        configuredDriver == "codex"
    }

    var codexGatedByKillSwitch: Bool {
        configuredDriver == "codex" && !codexFlagEnabled
    }

    var codexGatedByNativeChat: Bool {
        configuredDriver == "codex" && codexFlagEnabled && !nativeChatEnabled
    }
}

/// Combined desired-vs-running configuration snapshot for both coordinators.
/// Mirrors `boss_protocol::CoordinatorsConfigSnapshot`.
struct CoordinatorsConfigSnapshot: Hashable, Sendable {
    let interactive: CoordinatorConfigStatus
    let background: CoordinatorConfigStatus
}

/// The `[backup.offsite]` off-machine backup configuration, decoded from an
/// `offsite_backup_settings` response. Mirrors
/// `boss_protocol::OffsiteBackupSettings`.
struct OffsiteBackupSettings: Hashable {
    static let defaultKeepHourly = 24
    static let defaultKeepDaily = 14

    var enabled: Bool
    var destination: String?
    var keepHourly: Int
    var keepDaily: Int
    /// Set when the stored section could not be parsed; the other fields are
    /// then defaults and saving overwrites the bad section.
    var loadError: String?

    /// The reason the engine would reject this config, or nil when it would
    /// accept it. Mirrors `OffsiteConfig::destination_setting` and the
    /// zero-retention rule so the form can explain before the round trip.
    var validationProblem: String? {
        guard enabled else { return nil }
        let trimmed = (destination ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return "Choose a destination folder." }
        if !trimmed.hasPrefix("/") { return "The destination must be an absolute path." }
        if keepHourly == 0 && keepDaily == 0 { return "Keep at least one hourly or daily copy." }
        return nil
    }
}

/// One UI-actionable engine-health issue, decoded from an
/// `engine_health_result` response. Mirrors
/// `boss_protocol::EngineHealthIssue` one-for-one. Drives the
/// chrome-level banner and the Settings-pane warning that flag
/// missing/invalid engine config — introduced after #699 where a
/// missing `ANTHROPIC_API_KEY` silently broke summarization with no
/// UI affordance.
///
/// `automationPausedKind` is still reported here (the engine remains
/// authoritative) but is rendered by `AutomationPauseToolbarButton`,
/// not `EngineHealthBanner`.
struct EngineHealthIssue: Identifiable, Hashable {
    /// Stable lowercase snake_case kind id. Used as the `Identifiable`
    /// key so SwiftUI animations are stable across snapshots.
    var id: String { kind }
    let kind: String
    /// `"error"` or `"warning"` — drives banner color / icon.
    let severity: String
    let title: String
    let body: String

    /// Engine-emitted kind for a global automation pause. Kept on the
    /// health report; the toolbar toggle is the presentation surface.
    static let automationPausedKind = "automation_paused"
}

/// Live engine-known operational condition decoded from `engine_health_result`
/// (same read surface as `bossctl conditions`).
struct EngineCondition: Identifiable, Hashable, Sendable {
    var id: String { "\(kind):\(scopeKind):\(scopeTarget)" }
    let kind: String
    let scopeKind: String
    let scopeTarget: String
    let sinceEpochS: Int
    let lastSeenEpochS: Int
    let evidence: String
    let recommendedHandling: String
    /// Engine-owned attention decision. `false` means context only: render on
    /// the affected work items and in deliberately opened health views, never
    /// as an owner-facing interruption.
    var ownerActionRequired: Bool = false
    /// Short engine-authored handling phrase, e.g. "No action needed — retrying".
    var handlingSummary: String = ""
    /// Affected check names for the compact one-line notice.
    var checks: [String] = []
    /// Number of distinct PRs affected for the compact one-line notice.
    var affectedPRCount: Int = 0
    /// Background coordinator explanation, shown behind the same disclosure
    /// as the condition detail.
    var coordinatorExplanation: String? = nil

    var scopeBadge: String { "\(scopeKind):\(scopeTarget)" }

    /// One-line operational summary: host, check, affected PR count, and how
    /// long the condition has been active. Uses `FriendlyDate` so the instant
    /// is local, never a raw epoch or UTC string.
    func compactLine(now: Date = Date()) -> String {
        var parts: [String] = []
        if !scopeBadge.isEmpty { parts.append(scopeBadge) }
        if !checks.isEmpty { parts.append(checks.joined(separator: ", ")) }
        if affectedPRCount > 0 {
            parts.append("\(affectedPRCount) PR\(affectedPRCount == 1 ? "" : "s")")
        }
        if let since = FriendlyDate.relative(epochSeconds: sinceEpochS, now: now) {
            parts.append("since \(since)")
        }
        return parts.joined(separator: " · ")
    }

    /// Banner/notice title: the compact line prefixed by the condition name.
    func noticeTitle(now: Date = Date()) -> String {
        let compact = compactLine(now: now)
        return compact.isEmpty ? kindTitle : "\(kindTitle) — \(compact)"
    }

    var kindTitle: String {
        switch kind {
        case "driver_quota_exhausted": return "Driver Quota Exhausted"
        case "driver_credit_state": return "Driver Credits"
        case "driver_quota_near_limit": return "Driver Quota Near Limit"
        case "driver_credential_failure": return "Driver Credential Failure"
        case "driver_cli_admission_refused": return "Driver CLI Admission Refused"
        case "driver_spawn_failure_streak": return "Driver Spawn Failure Streak"
        case "driver_run_failure_streak": return "Driver Run Failure Streak"
        case "driver_rate_limited": return "Driver Rate Limited"
        case "driver_throttling_storm": return "Driver Throttling Storm"
        case "ci_infrastructure_failure": return "CI Infrastructure Failure"
        case "host_disk_headroom": return "Host Disk Headroom Low"
        default: return kind.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    var isErrorSeverity: Bool {
        switch kind {
        case "ci_infrastructure_failure", "driver_credential_failure", "driver_spawn_failure_streak", "driver_run_failure_streak", "driver_cli_admission_refused":
            return true
        default:
            return false
        }
    }

    static func decode(_ payload: [String: Any]) -> EngineCondition? {
        guard
            let kind = payload["kind"] as? String, !kind.isEmpty,
            let scope = payload["scope"] as? [String: Any],
            let scopeKind = scope["kind"] as? String, !scopeKind.isEmpty,
            let scopeTarget = scope["target"] as? String, !scopeTarget.isEmpty,
            let sinceEpochS = (payload["since_epoch_s"] as? NSNumber)?.intValue,
            let lastSeenEpochS = (payload["last_seen_epoch_s"] as? NSNumber)?.intValue,
            let evidence = payload["evidence"] as? String,
            let recommendedHandling = payload["recommended_handling"] as? String
        else {
            return nil
        }
        return EngineCondition(
            kind: kind,
            scopeKind: scopeKind,
            scopeTarget: scopeTarget,
            sinceEpochS: sinceEpochS,
            lastSeenEpochS: lastSeenEpochS,
            evidence: evidence,
            recommendedHandling: recommendedHandling,
            ownerActionRequired: payload["owner_action_required"] as? Bool ?? false,
            handlingSummary: payload["handling_summary"] as? String ?? "",
            checks: payload["checks"] as? [String] ?? [],
            affectedPRCount: (payload["affected_pr_count"] as? NSNumber)?.intValue ?? 0,
            coordinatorExplanation: payload["coordinator_explanation"] as? String
        )
    }
}

/// Live `getQueue` smoke-check outcome against a `trunk_queue`-mechanism
/// product's queue, decoded from a `trunk_status` response's `queue_check`.
/// Mirrors `boss_protocol::TrunkQueueCheckDto` one-for-one. `nil` when no
/// token is configured, or when there is no `trunk_queue`-mechanism product
/// yet to probe against.
struct TrunkQueueCheck: Hashable {
    let ok: Bool
    let detail: String
}

/// One registered host, decoded from a `hosts_list` / `host_result` /
/// `host_updated` response. Mirrors `boss_protocol::HostSnapshot`.
struct EngineHost: Identifiable, Hashable {
    var id: String { hostId }
    let hostId: String
    let sshTarget: String?
    let poolSize: Int
    let enabled: Bool
    let lastSeenAt: String?
    let lastErrorText: String?
    let createdAt: String
    let capabilities: [EngineHostCapability]

    var isLocal: Bool { hostId == "local" }
}

/// One capability on a registered host.
struct EngineHostCapability: Identifiable, Hashable {
    var id: String { "\(capability):\(source)" }
    let capability: String
    /// `"auto"` (engine-discovered) or `"user"` (manually tagged).
    let source: String
}

/// Snapshot of one engine feature flag, decoded from a
/// `feature_flags_list` response. Mirrors the engine's
/// `boss_protocol::FeatureFlagSnapshot` one-for-one.
struct FeatureFlag: Identifiable, Hashable {
    /// Stable flag identifier (lowercase snake_case). The toggle send
    /// path uses this verbatim; identifier for `Identifiable`.
    var id: String { name }
    let name: String
    let description: String
    let category: String
    let defaultEnabled: Bool
    let enabled: Bool
    /// `nil` when the flag has no backing capability requirement.
    /// `false` when the flag is enabled but its capability is absent
    /// from this build — the debug pane shows a warning badge.
    let capabilityPresent: Bool?
    /// Unix epoch seconds when the flag entered (or was first observed at)
    /// its current effective value. `nil` when talking to an older engine.
    let stateSinceEpochS: Int64?
    /// `true` when `stateSinceEpochS` is the exact time of the last effective
    /// value change; `false` when it is a lower bound (first seen).
    let stateSinceExact: Bool

    init(
        name: String,
        description: String,
        category: String,
        defaultEnabled: Bool,
        enabled: Bool,
        capabilityPresent: Bool?,
        stateSinceEpochS: Int64? = nil,
        stateSinceExact: Bool = false
    ) {
        self.name = name
        self.description = description
        self.category = category
        self.defaultEnabled = defaultEnabled
        self.enabled = enabled
        self.capabilityPresent = capabilityPresent
        self.stateSinceEpochS = stateSinceEpochS
        self.stateSinceExact = stateSinceExact
    }
}

/// Snapshot of one engine metric (counter or gauge), decoded from a
/// `metrics_list_live_result` response. Mirrors the engine's
/// `boss_protocol::MetricLiveEntry` one-for-one.
struct EngineMetric: Identifiable, Hashable {
    var id: String { name }
    let name: String
    let description: String
    /// `"counter"` or `"gauge"`.
    let kind: String
    let value: Int64
    /// Milliseconds since Unix epoch of the last update. 0 = never updated.
    let timestampMs: Int64
    /// True when this row was rehydrated from state.db but the current
    /// engine binary has no matching handle.
    let stale: Bool
}
