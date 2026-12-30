import Foundation

/// The banner above a worker's conversation, for a run that needs telling
/// about: something failed or is held up, or it ended in a way the pane does
/// not otherwise say. Derived only from what the engine says about the run.
struct WorkerConversationStatus: Equatable {
    enum Kind: Equatable {
        case unavailable
        /// Backing off before the next request to the model provider.
        case retrying
        /// Parked on something expected to end by itself or with a reply.
        case waiting
        /// Nothing is expected to happen without someone looking.
        case stuck
        case failed
        case finished
    }

    let kind: Kind
    let title: String
    var detail: String? = nil

    struct Input {
        var loadPhase: WorkerConversationLoadPhase = .loaded
        var runStatus: String? = nil
        var phase: CoordinatorChatConnectionPhase = .unknown
        var apiRetry: CoordinatorChatApiRetry? = nil
        /// Nil once the engine has released the run.
        var live: WorkerSlotLiveSlice? = nil
        var hasContent = true
    }

    private static let terminalRunStatuses: [String: (Kind, String)] = [
        "completed": (.finished, "Finished"),
        "failed": (.failed, "Failed"),
        "cancelled": (.finished, "Cancelled"),
        "abandoned": (.finished, "Abandoned"),
        "orphaned": (.failed, "Orphaned: the worker process was lost"),
    ]

    /// Whether the engine has recorded the run as over.
    static func hasEnded(runStatus: String?) -> Bool {
        runStatus.map { terminalRunStatuses[$0] != nil } ?? false
    }

    /// Whether nothing more can be sent to the run.
    static func runIsOver(_ input: Input) -> Bool {
        if hasEnded(runStatus: input.runStatus) { return true }
        return input.live == nil || input.live?.activity == .terminated
    }

    /// Nil when there is nothing to tell: the run is starting, working, idle
    /// or finished normally.
    static func resolve(_ input: Input, now: Date = Date()) -> Self? {
        if case let .failed(reason) = input.loadPhase {
            // With nothing to show, the timeline states the failure itself.
            guard input.hasContent else { return nil }
            return Self(kind: .unavailable, title: "Conversation could not be loaded", detail: reason)
        }
        var failureReason: String?
        if case let .failed(reason) = input.phase { failureReason = reason }
        if let runStatus = input.runStatus, let (kind, title) = terminalRunStatuses[runStatus] {
            // The composer already says that a completed run is over.
            if runStatus == "completed", failureReason == nil { return nil }
            return Self(kind: kind, title: title, detail: failureReason)
        }
        guard let live = input.live else {
            return failureReason.map { Self(kind: .finished, title: "Finished", detail: $0) }
        }
        if live.activity == .terminated {
            return failureReason.map { Self(kind: .finished, title: "Exited", detail: $0) }
        }
        if let failureReason {
            return Self(kind: .failed, title: "Failed", detail: failureReason)
        }
        if live.activity == .errored {
            return Self(kind: .failed, title: "Stopped on an error")
        }
        if let retry = input.apiRetry, input.phase == .idle || input.phase == .working
            || input.phase == .waitingForPermission {
            let delay = FriendlyDate.retryDelay(seconds: Int(retry.retryDelayMs / 1000))
            return Self(
                kind: .retrying,
                title: "Waiting to retry (attempt \(retry.attempt) of \(retry.maxRetries))",
                detail: "\(retry.message) · retrying \(delay)"
            )
        }
        if let recovery = live.recoveryCaption(now: now) {
            return Self(kind: .retrying, title: "Recovering", detail: recovery)
        }
        if let hungSince = live.hungSince {
            let flagged = FriendlyDate.relative(hungSince, now: now).map { "Flagged \($0)" }
            return Self(kind: .stuck, title: "Possibly stuck: no progress", detail: flagged)
        }
        if live.isWaitingOnJob {
            let kind: Kind = live.activity == .waitOverdue ? .stuck : .waiting
            return Self(kind: kind, title: live.waitCaption ?? "Waiting on a job")
        }
        if input.phase == .waitingForPermission {
            return Self(kind: .waiting, title: "Waiting for permission")
        }
        if live.activity == .waitingForInput {
            return Self(kind: .waiting, title: "Waiting for input")
        }
        return nil
    }
}
