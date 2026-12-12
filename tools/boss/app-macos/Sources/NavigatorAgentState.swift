import Foundation

/// What the Agent tab tells the human about the selected root's agent run.
/// Every case is derived from what the engine and the live worker store report
/// right now, so a stale "starting" cannot outlive the run it described.
enum NavigatorAgentState: Equatable {
    /// A worker is running; the pane shows it.
    case live
    /// A run is genuinely being spawned and has no worker to show yet.
    case spawning
    /// The engine lists a run but the worker store has not reported on it, so
    /// nothing says whether it is starting, running or gone.
    case connecting
    /// The engine still lists a running execution, but no live worker appeared
    /// before the connection deadline. `reason` says what was observed.
    case unavailable(reason: String)
    /// The last run finished or its worker is gone.
    case ended(transcript: TranscriptViewerRef?)
    /// The last run failed. `summary` is the engine's recorded error, if any.
    case failed(summary: String?, transcript: TranscriptViewerRef?)
    /// No run has ever been recorded for this task.
    case neverStarted

    /// How long a listed running execution may have no live-worker entry before
    /// the Agent tab stops claiming it is still connecting.
    ///
    /// This is a spinner bound, not a measured attach latency. No headless
    /// measurement of a normal attach was available, so no representative
    /// `viewer_attach_ms` sample backs it. It is derived from the engine's 30 s
    /// per-attempt attach ceiling in `pane_spawn.rs`, doubled so one attach has
    /// more than a single ceiling to report. Attaches are serialized across
    /// concurrent spawns (`worker-prompt-delivery.md`), so a queued attach can
    /// exceed one 30 s window; the bound does not guarantee that every queued
    /// attach has landed, only that the spinner ends.
    static let connectingTimeoutSeconds = 60
    static let connectingTimeout: Duration = .seconds(connectingTimeoutSeconds)

    static var connectingTimeoutReason: String {
        "The engine still lists this run, but no live worker reported its pane within "
            + "\(connectingTimeoutSeconds) seconds. The worker may have exited or lost its "
            + "connection before the pane could attach."
    }

    /// Whether the embedded pane (terminal or remote viewer) belongs on screen.
    var showsPane: Bool {
        switch self {
        case .live, .spawning: true
        case .connecting, .unavailable, .ended, .failed, .neverStarted: false
        }
    }
}

/// The facts `NavigatorAgentState` is derived from, gathered by the view so
/// the rule itself stays a pure function.
struct NavigatorAgentInputs {
    /// The run in view: the picker's sticky choice, else the first live one.
    var selected: NavigatorActivity?
    /// Whether the engine still lists `selected` among the live activities.
    var selectedIsListed = false
    /// The live worker store's report for `selected`; nil while none exists.
    var worker: WorkerActivity?
    /// The engine says a run is being started (the "starting" wait).
    var starting = false
    /// The engine says the last execution failed or was interrupted.
    var failedWait = false
    /// The selected listed run has had no live-worker entry for the whole
    /// connecting bound. Only meaningful while `selectedIsListed` and `worker`
    /// is nil; the view owns the timer that sets it.
    var connectingTimedOut = false
    var failureSummary: String?
    var failureTranscript: TranscriptViewerRef?
    /// The newest execution recorded for the task family, for the link when
    /// nothing is selected.
    var lastRun: NavigatorActivity?
    var lastRunFailed = false
}

extension NavigatorAgentState {
    static func resolve(_ inputs: NavigatorAgentInputs) -> NavigatorAgentState {
        if let selected = inputs.selected, inputs.selectedIsListed {
            let transcript = Self.transcript(selected)
            switch inputs.worker {
            case .spawning: return .spawning
            // Absence from the worker store is not evidence of anything: only
            // an engine failure or a "starting" wait says more than "unknown".
            case nil:
                if inputs.failedWait {
                    return .failed(summary: inputs.failureSummary, transcript: inputs.failureTranscript ?? transcript)
                }
                // A "starting" wait is positive evidence from the engine, and
                // legitimately outlasts the short connecting bound while a
                // workspace is provisioned. Only an otherwise unexplained
                // missing worker times out.
                if inputs.starting { return .spawning }
                if inputs.connectingTimedOut {
                    return .unavailable(reason: Self.connectingTimeoutReason)
                }
                return .connecting
            case .errored: return .failed(summary: inputs.failureSummary, transcript: transcript)
            case .terminated: return .ended(transcript: transcript)
            case .working, .waitingForInput, .waitingOnWork, .waitOverdue, .idle: return .live
            }
        }
        // A new run starting takes precedence over the one that ended before it.
        if inputs.starting { return .spawning }
        if inputs.failedWait {
            return .failed(summary: inputs.failureSummary, transcript: inputs.failureTranscript)
        }
        if let ref = inputs.selected ?? inputs.lastRun {
            let transcript = Self.transcript(ref)
            let failed = inputs.selected == nil && inputs.lastRunFailed
            return failed
                ? .failed(summary: inputs.failureSummary, transcript: transcript)
                : .ended(transcript: transcript)
        }
        return .neverStarted
    }

    private static func transcript(_ activity: NavigatorActivity) -> TranscriptViewerRef {
        TranscriptViewerRef(taskId: activity.taskId, preselectExecutionId: activity.executionId)
    }
}

/// Which tab a root opens on when it is selected. The engine's own choice
/// (Review for an item in review, Attention for open questions) wins; only the
/// Activity default is upgraded, and only while a run is live or starting.
enum NavigatorDefaultTab {
    static func slot(for projection: NavigatorRoot, section: NavigatorSection) -> NavigatorDetailSlot {
        let engineChoice = NavigatorDetailSlot(rawValue: projection.defaultDetail) ?? .activity
        guard engineChoice == .activity, hasWorkingRun(projection, section: section) else { return engineChoice }
        return .agent
    }

    /// Working with a live activity, or a run the engine reports as starting.
    static func hasWorkingRun(_ projection: NavigatorRoot, section: NavigatorSection) -> Bool {
        if section == .working, !projection.activities.isEmpty { return true }
        return projection.reason.wait?.kind == "starting"
    }
}
