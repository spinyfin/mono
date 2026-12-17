import AppKit
import SwiftUI

// ===========================================================================
// Live-status subtitle row (waiting indicator + free-text status).
//
// Equatable over its own slice of [[WorkCardSnapshot]] so a status flip
// re-lays-out only this row, not the whole card (design entry 9).
// ===========================================================================

/// Inputs the live-status row paints. Built only when the card has a
/// non-empty live status; `nil` collapses the row.
struct WorkBoardCardLiveStatusRowSlice: Equatable {
    let liveStatus: String
    let scheduledReason: String?
    let scheduledAt: Int64?
    let scheduledAction: String
    let tooltip: String
    let lineLimit: Int
    let liveStatusActivity: WorkerActivity?
    let liveStatusLastEventAt: String?
    let blocker: DispatchWaitBlocker?
    let failures: [DispatchFailureAttempt]

    init?(snapshot: WorkCardSnapshot) {
        guard snapshot.hasLiveStatus, let liveStatus = snapshot.liveStatus else {
            return nil
        }
        self.liveStatus = liveStatus
        self.scheduledReason = snapshot.scheduledAt != nil ? snapshot.scheduledReason : nil
        self.scheduledAt = snapshot.scheduledAt
        self.scheduledAction = snapshot.scheduledAction
        let prose = FriendlyDateProse.engine(snapshot.liveStatusTooltip ?? liveStatus)
        self.tooltip = [prose.text, prose.help, snapshot.liveStatusTimestamp?.tooltipLine]
            .compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: "\n")
        self.lineLimit = snapshot.scheduledAt != nil || snapshot.liveStatusTooltip != nil ? 4 : 2
        self.liveStatusActivity = snapshot.liveStatusActivity
        self.liveStatusLastEventAt = snapshot.liveStatusLastEventAt
        self.blocker = snapshot.dispatchWaitBlocker
        self.failures = snapshot.dispatchFailures
    }

    /// The engine's wait and queue phrases can carry instants, so the
    /// finished caption is localized as engine text.
    func caption(now: Date = Date()) -> String {
        let caption = scheduledReason.map {
            FriendlyDate.scheduledAction(reason: $0, epochSeconds: scheduledAt, action: scheduledAction, now: now)
        } ?? liveStatus
        return FriendlyDateProse.engine(caption, now: now).text
    }

    /// Hover text for the status line: the composed `tooltip`, plus the
    /// scheduled instant on its own labeled line while the caption still
    /// renders it (it is in the future) and `tooltip` does not carry it.
    func helpText(now: Date = Date()) -> String {
        guard scheduledReason != nil, let scheduledAt,
              TimeInterval(scheduledAt) > now.timeIntervalSince1970,
              let absolute = FriendlyDate.absolute(epochSeconds: scheduledAt),
              !tooltip.contains(absolute)
        else { return tooltip }
        let label = scheduledAction == "resumes" ? "Resumes" : "Retries"
        return "\(tooltip)\n\(label): \(absolute)"
    }

    var latestFailure: DispatchFailureAttempt? { failures.last }
}

/// Waiting indicator + caption under the title.
struct WorkBoardCardLiveStatusRow: View, @MainActor Equatable {
    let slice: WorkBoardCardLiveStatusRowSlice
    var onRevealBlocker: ((DispatchWaitBlocker) -> Void)? = nil
    @State private var showingFailures = false

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.slice == rhs.slice
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 4) {
            WorkerWaitingIndicator(
                activity: slice.liveStatusActivity,
                lastEventAt: slice.liveStatusLastEventAt
            )
            VStack(alignment: .leading, spacing: 2) {
                Group {
                    if let blocker = slice.blocker {
                        Button { onRevealBlocker?(blocker) } label: {
                            statusText
                        }
                        .buttonStyle(.plain)
                        .help("\(slice.helpText())\nReveal \(blocker.label)")
                    } else {
                        statusText
                    }
                }
                    .font(.caption)
                    .foregroundStyle(liveStatusColor)
                    .lineLimit(slice.lineLimit)
                    .truncationMode(.tail)
                    .help(slice.helpText())
                if let latest = slice.latestFailure {
                    Button { showingFailures = true } label: {
                        Text(failureCaption(latest))
                            .font(.caption2)
                            .foregroundStyle(.red)
                            .lineLimit(2)
                            .truncationMode(.tail)
                            .multilineTextAlignment(.leading)
                    }
                    .buttonStyle(.plain)
                    .help([FriendlyDateProse.engine(latest.errorText).text, FriendlyDate.absolute(latest.happenedAt)].compactMap { $0 }.joined(separator: "\n"))
                    .accessibilityLabel("Latest failure: \(FriendlyDateProse.engine(latest.errorText).text)")
                    .popover(isPresented: $showingFailures, arrowEdge: .bottom) {
                        DispatchFailureHistoryList(failures: slice.failures)
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func failureCaption(_ latest: DispatchFailureAttempt) -> String {
        let error = FriendlyDateProse.engine(latest.errorText).text
        if let when = formattedFailureTime(latest.happenedAt) {
            return "\(error) · \(when)"
        }
        return error
    }

    private var statusText: some View {
        Group {
            if slice.scheduledAt != nil {
                TimelineView(.periodic(from: .now, by: 15)) { context in
                    formattedStatus(now: context.date)
                }
            } else {
                formattedStatus(now: Date())
            }
        }
    }

    private func formattedStatus(now: Date) -> some View {
        let caption = slice.caption(now: now)
        var text = AttributedString(caption)
        if let blocker = slice.blocker, let range = text.range(of: blocker.label) {
            text[range].foregroundColor = .accentColor
            text[range].underlineStyle = .single
        }
        return Text(text).accessibilityLabel("Live status: \(caption)")
    }

    /// Tint for the live-status subtitle. Red for errored runs, a dimmer
    /// grey when the worker is idle, and the normal `.secondary` grey
    /// otherwise. The `waitingForInput` case is intentionally *not*
    /// tinted: it carries its meaning via the explicit
    /// `WorkerWaitingIndicator` icon + tooltip instead of an ambiguous
    /// accent-blue subtitle (hue alone is an accessibility problem).
    private var liveStatusColor: Color {
        switch slice.liveStatusActivity {
        case .errored:
            return .red
        case .idle:
            return Color(nsColor: .tertiaryLabelColor)
        default:
            return .secondary
        }
    }
}

private func formattedFailureTime(_ raw: String) -> String? {
    guard let date = AutomationTime.parse(raw) else { return nil }
    return FriendlyDate.format(date)
}

/// Earlier and latest failures that fed a `failure_backoff` wait.
private struct DispatchFailureHistoryList: View {
    let failures: [DispatchFailureAttempt]

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("Failed attempts")
                .font(.headline)
            ForEach(Array(failures.enumerated()), id: \.offset) { _, attempt in
                VStack(alignment: .leading, spacing: 2) {
                    Text(formattedFailureTime(attempt.happenedAt) ?? "Time not recorded")
                        .help(FriendlyDate.absolute(attempt.happenedAt) ?? "Time not recorded")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    EngineText(attempt.errorText)
                        .font(.callout)
                        .textSelection(.enabled)
                }
            }
        }
        .padding(12)
        .frame(maxWidth: 380, alignment: .leading)
    }
}
