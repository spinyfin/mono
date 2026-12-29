import Foundation

/// Internal launch parameters for a worker-viewer libghostty surface.
/// `attachWorkerPane` builds this from an `EngineAttachRequest`.
struct WorkerViewerLaunch: Sendable {
    let runId: String
    /// 1-indexed slot the engine has claimed for this worker. The
    /// app must host the pane in this exact slot or fail with
    /// `.slotBusy`. The engine is the source of truth for slot
    /// allocation; the previous `firstIndex(where:)` heuristic in
    /// the app has been removed.
    let slotId: Int
    let initialInput: String
    /// Engine-supplied 2–4 word present-continuous gerund phrase
    /// describing what the worker is doing (e.g. "fixing the fencer
    /// scraper"). Present only when the engine successfully called
    /// Claude to generate the phrase. When nil, use `taskTitle` for
    /// the fallback format `"<AgentName>: <taskTitle>"`.
    let summary: String?
    /// Raw work-item title (the task's name column). Used as the
    /// fallback display label when `summary` is nil — rendered as
    /// `"<AgentName>: <taskTitle>"` rather than with a gerund "is".
    let taskTitle: String?
    /// Detached tmux session the viewer attaches to. Recorded on
    /// `spawn_requested` so the JSONL identifies the worker without a
    /// workspace path.
    let sessionName: String
    /// Absolute tmux `-S` socket path from the attach RPC. Recorded on
    /// `spawn_requested` alongside `sessionName`.
    let tmuxSocketPath: String
}

/// Shared failure type for `AttachWorkerPane` and `AttachCoordinatorPane`.
enum EngineSpawnError: Sendable {
    case noAvailableSlot
    /// Engine asked us to host the pane in a slot that already has a
    /// session. Surfaces engine↔app disagreement explicitly instead
    /// of silently re-allocating to a different slot, which would
    /// re-introduce the dual-allocator bug the engine-owns-slots
    /// refactor exists to fix. `occupyingRunId` is whatever run the
    /// slot is currently hosting, so the engine can log which pane
    /// caused the rejection instead of just "SlotBusy".
    case slotBusy(occupyingRunId: String?)
    case internalFailure(String)
}

enum EngineSpawnResult: Sendable {
    case success(slotId: Int)
    case failure(EngineSpawnError)
}

enum EngineReleaseError: Sendable {
    case unknownSlot
    case internalFailure(String)
}

enum EngineReleaseResult: Sendable {
    case success
    case failure(EngineReleaseError)
}

struct EngineAttachRequest: Sendable {
    let runId: String
    let slotId: Int
    let sessionName: String
    let tmuxSocketPath: String
    let summary: String?
    let taskTitle: String?
}

enum EngineAttachResult: Sendable {
    case success
    case failure(EngineSpawnError)
}

/// Mirrors `boss_protocol::CoordinatorBackend` on the wire.
enum CoordinatorBackend: String, Sendable, Equatable {
    case terminal
    case chat
}

struct EngineCoordinatorAttachRequest: Sendable, Equatable {
    let sessionName: String
    let spawnToken: String
    let model: String
    /// Effort level the coordinator session launched with, when explicitly set
    /// (`nil` for `"default"` or pre-effort records).
    let effort: String?
    let tmuxProgram: String
    /// Explicit tmux `-S` path for the engine-owned private server.
    let tmuxSocketPath: String
    /// The installed `claude` version, present only when the engine has
    /// confirmed it is newer than the one this session actually launched
    /// with. `nil` means "nothing to show" — never render an "up to date"
    /// state from its absence.
    let newerInstalledClaudeVersion: String?
    /// The installed `claude-agent-acp` adapter version, present only when the
    /// engine has confirmed it is newer than the version the running chat
    /// session initialized with. `nil` covers "no upgrade available", terminal
    /// backend, and "can't tell".
    let newerInstalledAdapterVersion: String?
    /// Which backend serves the coordinator session inside its tmux pane.
    /// Defaults to `.terminal` when omitted by an older engine.
    let backend: CoordinatorBackend

    init(
        sessionName: String,
        spawnToken: String,
        model: String,
        tmuxProgram: String,
        tmuxSocketPath: String,
        newerInstalledClaudeVersion: String?,
        newerInstalledAdapterVersion: String? = nil,
        backend: CoordinatorBackend = .terminal,
        effort: String? = nil
    ) {
        self.sessionName = sessionName
        self.spawnToken = spawnToken
        self.model = model
        self.effort = effort
        self.tmuxProgram = tmuxProgram
        self.tmuxSocketPath = tmuxSocketPath
        self.newerInstalledClaudeVersion = newerInstalledClaudeVersion
        self.newerInstalledAdapterVersion = newerInstalledAdapterVersion
        self.backend = backend
    }
}

enum EngineCoordinatorAttachResult: Sendable {
    case success
    case failure(EngineSpawnError)
}

struct CoordinatorModelRecreateConfirmation: Equatable {
    let currentDriver: String
    let requestedDriver: String
    let currentModel: String
    let requestedModel: String
    let currentEffort: String
    let requestedEffort: String
    let expectedSpawnToken: String

    init(
        currentDriver: String = "claude",
        requestedDriver: String = "claude",
        currentModel: String,
        requestedModel: String,
        currentEffort: String = "default",
        requestedEffort: String = "default",
        expectedSpawnToken: String
    ) {
        self.currentDriver = currentDriver
        self.requestedDriver = requestedDriver
        self.currentModel = currentModel
        self.requestedModel = requestedModel
        self.currentEffort = currentEffort
        self.requestedEffort = requestedEffort
        self.expectedSpawnToken = expectedSpawnToken
    }

    var driverChanged: Bool { currentDriver != requestedDriver }
    var modelChanged: Bool { currentModel != requestedModel }
    var effortChanged: Bool { currentEffort != requestedEffort }

    private static func driverLabel(_ driver: String) -> String {
        switch driver {
        case "codex": return "Codex"
        case "claude": return "Claude"
        default: return driver
        }
    }

    var dialogTitle: String {
        if driverChanged {
            return "Switch Picard to \(Self.driverLabel(requestedDriver))?"
        } else if modelChanged && effortChanged {
            return "Restart Picard with new model and effort?"
        } else if modelChanged {
            return "Restart Picard with a new model?"
        } else {
            return "Restart Picard with a new effort level?"
        }
    }

    var confirmButtonTitle: String {
        if driverChanged {
            return "Switch to \(Self.driverLabel(requestedDriver)) (\(requestedModel))"
        } else if modelChanged && effortChanged {
            return "Restart with \(requestedModel) (\(requestedEffort))"
        } else if modelChanged {
            return "Restart with \(requestedModel)"
        } else {
            return "Restart with \(requestedEffort) effort"
        }
    }

    var forceSwitchButtonTitle: String {
        "Switch now without fresh handoff"
    }

    var dialogMessage: String {
        if driverChanged {
            let fromLabel = Self.driverLabel(currentDriver)
            let toLabel = Self.driverLabel(requestedDriver)
            return "Picard is running \(fromLabel) (\(currentModel), effort: \(currentEffort)). Boss will preflight \(toLabel), ask \(fromLabel) for a fresh handoff, then switch to \(toLabel) (\(requestedModel), effort: \(requestedEffort)). Your composer draft and staged attachments stay intact. If \(fromLabel) quota is exhausted, choose \"Switch now without fresh handoff\" to switch with zero model calls to \(fromLabel) using the last saved handoff and sanitized recent conversation."
        } else if modelChanged && effortChanged {
            return "Picard is running \(currentModel) (effort: \(currentEffort)). Boss will request a fresh handoff first, then replace its session with \(requestedModel) (effort: \(requestedEffort)). The full conversation is permanently discarded."
        } else if modelChanged {
            return "Picard is running \(currentModel). Boss will request a fresh handoff first, then replace its session. The full conversation is permanently discarded."
        } else {
            return "Picard is running \(currentModel) with \(currentEffort) effort. Boss will request a fresh handoff first, then replace its session with \(requestedEffort) effort. The full conversation is permanently discarded."
        }
    }
}

/// Mirrors `boss_protocol::CoordinatorRecreateReason` on the wire. The
/// reason lets the engine's audit log and session-start brief distinguish
/// operator-initiated resets, model-mismatch replacements, and automatic
/// context-size rotations.
enum CoordinatorRecreateReason: String {
    case modelMismatch = "model_mismatch"
    case operatorReset = "operator_reset"
    case contextSizeRotation = "context_size_rotation"
}

enum EngineFocusError: Sendable {
    case unknownSlot
    case internalFailure(String)
}

enum EngineFocusResult: Sendable {
    case success
    case failure(EngineFocusError)
}

enum EngineRevealError: Sendable {
    case internalFailure(String)
}

enum EngineRevealResult: Sendable {
    case success
    case failure(EngineRevealError)
}

enum EngineOpenDocumentError: Sendable {
    case internalFailure(String)
}

enum EngineOpenDocumentResult: Sendable {
    case success
    case failure(EngineOpenDocumentError)
}

/// One slot the app reports as currently hosting a session, in reply
/// to `EngineRequestKind.listHostedPanes`. Mirrors the wire
/// `HostedPaneEntry` shape.
struct EngineHostedPaneEntry: Sendable {
    let slotId: Int
    let runId: String
    let summary: String?
    let taskTitle: String?
}

enum EngineRequestKind: Sendable {
    case attachWorkerPane(EngineAttachRequest)
    case attachCoordinatorPane(EngineCoordinatorAttachRequest)
    case detachWorkerPane(runId: String)
    case focusWorkerPane(runId: String)
    case revealWorkItem(workItemId: String, productId: String)
    /// Engine asks the app to open a markdown document — the
    /// `bossctl open` path. `path` is an absolute, engine-validated
    /// path; the handler renders it through the same design-renderer
    /// window File ▸ Open uses (see
    /// [[DesignRendererContent.forLocalFile(path:)]]).
    case openDocument(path: String)
    /// Read-only: engine asks which slots the app currently hosts a
    /// session in, regardless of whether the engine has a live-tracked
    /// run for them. Backs `bossctl agents list --all` — the engine
    /// diffs the reply against its own live-worker registry to surface
    /// "husk" panes.
    case listHostedPanes
    /// Engine asks the app to check, start, or report an in-app update.
    /// Powers `bossctl update`. One kind covers check, start, and status.
    case appUpdate(EngineAppUpdateOp)
}

enum EngineAppUpdateOp: String, Sendable {
    case check
    case start
    case status
}

enum EngineAppUpdatePhase: String, Sendable {
    case idle
    case checking
    case available
    case downloading
    case installing
    case restarting
    case upToDate = "up_to_date"
    case failed
    case rolledBack = "rolled_back"
    case refused
}

struct EngineAppUpdateSnapshot: Sendable {
    var status: EngineAppUpdatePhase
    var from: String?
    var to: String?
    var attempt: String?
    var reason: String?
    var appVersion: String

    static func idle(_ appVersion: String) -> EngineAppUpdateSnapshot {
        EngineAppUpdateSnapshot(
            status: .idle, from: nil, to: nil, attempt: nil, reason: nil, appVersion: appVersion
        )
    }
}
