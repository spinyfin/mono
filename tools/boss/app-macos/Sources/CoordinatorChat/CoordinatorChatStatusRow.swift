import SwiftUI

// MARK: - Status Summary

/// What the status row says, derived from engine state and the app's own
/// record of what it sent. Pure so tests can exercise every case.
struct CoordinatorChatStatusSummary: Equatable, Sendable {
    enum Activity: Equatable, Sendable {
        case disconnected
        case starting
        case idle
        case working
        case waitingForPermission
        case stopping
        case failed
    }

    let activity: Activity
    let unknownRunningAgentCount: Int
    let backgroundAgentCount: Int
    let isWaitingOnAgent: Bool
    /// Messages the engine accepted that the conversation has not shown yet.
    let queuedCount: Int
    let usage: CoordinatorChatUsage?
    let effectiveContextWindow: UInt64?

    init(
        connectionState: CoordinatorChatConnectionState,
        isConnected: Bool,
        queuedCount: Int,
        isStopPending: Bool,
        unknownRunningAgentCount: Int = 0,
        backgroundAgentCount: Int = 0,
        isWaitingOnAgent: Bool = false
    ) {
        self.unknownRunningAgentCount = unknownRunningAgentCount
        self.backgroundAgentCount = backgroundAgentCount
        self.isWaitingOnAgent = isWaitingOnAgent
        self.queuedCount = queuedCount
        self.usage = connectionState.usage
        // claude-agent-acp v0.110.0 seeds size with DEFAULT_CONTEXT_WINDOW,
        // then overwrites it with result.modelUsage.contextWindow. Neither
        // identifies the effective session limit, and the adapter exposes no
        // provenance on the wire. Do not turn that model capacity into a meter.
        // Keep the raw usage intact for cost and transcript consumers.
        let isClaudeAdapter = connectionState.agentName == "@agentclientprotocol/claude-agent-acp"
            || connectionState.agentName == "claude-agent-acp"
        self.effectiveContextWindow = isClaudeAdapter ? nil
            : connectionState.usage.flatMap { $0.size > 0 ? $0.size : nil }
        if !isConnected {
            activity = .disconnected
            return
        }
        switch connectionState.phase {
        case .starting, .initializing, .unknown:
            activity = .starting
        case .idle:
            activity = .idle
        case .working:
            activity = isStopPending || connectionState.cancelRequested ? .stopping : .working
        case .waitingForPermission:
            activity = isStopPending || connectionState.cancelRequested ? .stopping : .waitingForPermission
        case .failed:
            activity = .failed
        }
    }

    var title: String {
        switch activity {
        case .disconnected: "Disconnected"
        case .starting: "Starting…"
        case .idle: "Idle"
        case .working: isWaitingOnAgent ? "Working (waiting on agent)" : "Working"
        case .waitingForPermission: "Waiting for permission"
        case .stopping: "Stopping…"
        case .failed: "Stopped"
        }
    }

    /// "1 queued", "3 queued", or nil when nothing is queued.
    var queuedLabel: String? {
        queuedCount > 0 ? "\(queuedCount) queued" : nil
    }

    var runningAgentsLabel: String? {
        var labels: [String] = []
        if backgroundAgentCount > 0 {
            labels.append("\(backgroundAgentCount) background agent\(backgroundAgentCount == 1 ? "" : "s") running")
        }
        if unknownRunningAgentCount > 0 {
            labels.append("\(unknownRunningAgentCount) agent\(unknownRunningAgentCount == 1 ? "" : "s") running (launch mode unavailable)")
        }
        return labels.isEmpty ? nil : labels.joined(separator: " · ")
    }

    /// Stop applies while a turn is running or blocked on a permission answer,
    /// and not again once a stop is already on its way.
    var canStop: Bool {
        activity == .working || activity == .waitingForPermission
    }

    /// "Context 45% · 91k of 200k", or nil when the agent has not reported usage.
    var contextLabel: String? {
        guard let usage else { return nil }
        guard let window = effectiveContextWindow else {
            return "Context \(Self.compactTokens(usage.used)) used · effective limit not reported"
        }
        let percent = min(999, Int((Double(usage.used) / Double(window) * 100).rounded()))
        return "Context \(percent)% · \(Self.compactTokens(usage.used)) of \(Self.compactTokens(window))"
    }

    /// Fraction of the context window used, clamped for a progress display.
    var contextFraction: Double? {
        guard let usage, let window = effectiveContextWindow else { return nil }
        return min(1, Double(usage.used) / Double(window))
    }

    static func compactTokens(_ count: UInt64) -> String {
        switch count {
        case 0..<1_000:
            return "\(count)"
        case 1_000..<1_000_000:
            return "\(Int((Double(count) / 1_000).rounded()))k"
        default:
            let millions = (Double(count) / 1_000_000 * 10).rounded() / 10
            return millions == millions.rounded() ? "\(Int(millions))M" : String(format: "%.1fM", millions)
        }
    }
}

// MARK: - Status Row

/// One line under the conversation: what the coordinator is doing, how many
/// messages are queued, context usage, and the Stop control.
struct CoordinatorChatStatusRow: View {
    @ObservedObject var model: CoordinatorChatModel

    var body: some View {
        let summary = model.statusSummary
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 8) {
                activityIndicator(summary.activity)
                Text(summary.title)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.primary)
                    .accessibilityIdentifier("coordinator-chat-status-title")
                if let queued = summary.queuedLabel {
                    Text("· \(queued)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("coordinator-chat-status-queued")
                }

                if let agents = summary.runningAgentsLabel {
                    Text("· \(agents)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("coordinator-chat-running-agents")
                }

                Spacer(minLength: 8)

                if let context = summary.contextLabel {
                    Text(context)
                        .font(.caption2)
                        .monospacedDigit()
                        .foregroundStyle(contextColor(summary))
                        .lineLimit(1)
                        .help("Tokens in the coordinator's context window")
                        .accessibilityIdentifier("coordinator-chat-status-context")
                }

                if summary.canStop {
                    Button {
                        model.requestStop()
                    } label: {
                        Label("Stop", systemImage: "stop.fill")
                            .font(.caption.weight(.medium))
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .help("Stop the current turn (Esc)")
                    .accessibilityIdentifier("coordinator-chat-stop")
                }
            }

            if let retry = model.apiRetryStatus {
                Label(retry.title, systemImage: "arrow.clockwise")
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
                    .help("Reported retry delay: \(retry.retryDelayMs) ms")
                    .accessibilityIdentifier("coordinator-chat-api-retry")
            }

            if let stopError = model.stopErrorMessage {
                Label(stopError, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption2)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("coordinator-chat-stop-error")
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("coordinator-chat-status-row")
    }

    @ViewBuilder
    private func activityIndicator(_ activity: CoordinatorChatStatusSummary.Activity) -> some View {
        switch activity {
        case .working, .stopping, .starting:
            ProgressView().controlSize(.mini)
        case .waitingForPermission:
            Image(systemName: "hand.raised.fill")
                .font(.caption2)
                .foregroundStyle(.orange)
        case .idle:
            Circle().fill(Color.green.opacity(0.8)).frame(width: 7, height: 7)
        case .disconnected:
            Image(systemName: "bolt.slash")
                .font(.caption2)
                .foregroundStyle(.secondary)
        case .failed:
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.caption2)
                .foregroundStyle(.orange)
        }
    }

    private func contextColor(_ summary: CoordinatorChatStatusSummary) -> Color {
        guard let fraction = summary.contextFraction else { return .secondary }
        return fraction >= 0.9 ? .orange : .secondary
    }
}
