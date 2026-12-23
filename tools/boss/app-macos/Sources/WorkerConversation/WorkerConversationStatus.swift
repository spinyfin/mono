import Foundation

/// The one line above a worker's conversation that says what the worker is
/// doing now. Derived only from what the engine says about the run.
struct WorkerConversationStatus: Equatable {
    enum Kind: Equatable {
        case loading
        case unavailable
        case starting
        case working
        /// Backing off before the next request to the model provider.
        case retrying
        /// Parked on something expected to end by itself or with a reply.
        case waiting
        /// Nothing is expected to happen without someone looking.
        case stuck
        case idle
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

    /// Whether nothing more can be sent to the run.
    static func runIsOver(_ input: Input) -> Bool {
        if let runStatus = input.runStatus, terminalRunStatuses[runStatus] != nil { return true }
        return input.live == nil || input.live?.activity == .terminated
    }

    static func resolve(_ input: Input, now: Date = Date()) -> Self {
        if case let .failed(reason) = input.loadPhase {
            return Self(kind: .unavailable, title: "Conversation could not be loaded", detail: reason)
        }
        var failureReason: String?
        if case let .failed(reason) = input.phase { failureReason = reason }
        if let runStatus = input.runStatus, let (kind, title) = terminalRunStatuses[runStatus] {
            return Self(kind: kind, title: title, detail: failureReason)
        }
        guard let live = input.live else {
            return Self(kind: .finished, title: "Finished", detail: failureReason)
        }
        if live.activity == .terminated {
            return Self(kind: .finished, title: "Exited", detail: failureReason)
        }
        if let failureReason {
            return Self(kind: .failed, title: "Failed", detail: failureReason)
        }
        if live.activity == .errored {
            return Self(kind: .failed, title: "Stopped on an error")
        }
        if let retry = input.apiRetry, input.phase == .idle || input.phase == .working
            || input.phase == .waitingForPermission {
            let next = FriendlyDate.relative(elapsedSeconds: -Int(retry.retryDelayMs / 1000))
            return Self(
                kind: .retrying,
                title: "Waiting to retry (attempt \(retry.attempt) of \(retry.maxRetries))",
                detail: "\(retry.message) · next attempt \(next)"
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
        if !input.hasContent, input.loadPhase == .loading {
            return Self(kind: .loading, title: "Loading the conversation…")
        }
        if live.activity == .spawning || input.phase == .starting || input.phase == .initializing {
            return Self(kind: .starting, title: "Starting")
        }
        if !input.hasContent {
            return Self(kind: .starting, title: "Waiting for the first message")
        }
        switch live.activity {
        case .working:
            return Self(kind: .working, title: "Working", detail: live.liveStatus)
        case .waitingForInput:
            return Self(kind: .waiting, title: "Waiting for input", detail: live.liveStatus)
        default:
            return Self(kind: .idle, title: "Idle", detail: live.liveStatus)
        }
    }
}
