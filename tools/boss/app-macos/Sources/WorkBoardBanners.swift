import AppKit
import os.log
import SwiftUI
import UpdateCore

struct WorkDispatchFailureBanner: View {
    let reason: String
    let errorText: String?

    /// Mirrors `boss_engine_core::work::DELIBERATE_PARK_DISPATCH_FAILED_REASON`.
    /// A row carrying this reason is not broken — the worker did its job and
    /// escalated correctly (it declared itself blocked, or the auto-nudge
    /// breaker gave up waiting for a response) — so it must not share the
    /// red "Failed to start" treatment below, which reads as the engine
    /// having given up on a dispatch it could not get running. Both reasons
    /// share this one banner (same `dispatch_failed_reason` field, same
    /// Backlog placement, same clear-on-next-run behavior) because the
    /// underlying halted-state surface is deliberately the same; only the
    /// framing differs: the row is not broken, so it must not read as a failure.
    private static let deliberateParkReason = "deliberate_park"

    /// Mirrors `boss_work_db::EXECUTION_CANCELLED_DISPATCH_FAILED_REASON`.
    /// The row's governing execution was explicitly cancelled (a stop,
    /// `bossctl executions cancel`, a drag back to Backlog, or an engine
    /// transition) and the engine stopped it in Backlog so the board shows
    /// the stop instead of a card that reads as queued. Not a failure: the
    /// stored text names the execution, who cancelled it and why, and how to
    /// resume.
    private static let executionCancelledReason = "execution_cancelled"

    /// Mirrors `boss_engine_core::work::DELIBERATE_PARK_CHURN_COMBINED_MARKER`.
    /// A deliberately parked row that has ALSO tripped the churn guard
    /// carries this exact substring in its `dispatch_failed_error` body
    /// (`WorkDb::deliberate_park_text`). The engine unit test
    /// `combined_park_churn_marker_matches_swift_banner` `include_str!`s
    /// this file and asserts that constant appears here verbatim, so a
    /// wording change on either side fails that test instead of silently
    /// dropping the churn half of the card headline.
    static let combinedParkChurnMarker = "tripping the churn guard on top of the park"

    private var isDeliberatePark: Bool {
        reason == Self.deliberateParkReason
    }

    private var isExecutionCancelled: Bool {
        reason == Self.executionCancelledReason
    }

    private var reasonLabel: String {
        // Combined parks retain the human-only-clearable reason. Their stored
        // diagnostic text also names the churn guard, including older rows.
        if isDeliberatePark, errorText?.contains(Self.combinedParkChurnMarker) == true {
            return "deliberate park + churn guard"
        }
        return reason.replacingOccurrences(of: "_", with: " ")
    }

    var headline: String {
        if isDeliberatePark { return "Waiting on you — \(reasonLabel)" }
        if isExecutionCancelled { return "Stopped — \(reasonLabel)" }
        return "Failed to start — \(reasonLabel)"
    }

    var summary: String? {
        isDeliberatePark ? "Review the open attention item, then drag to Doing to resume." : errorText
    }

    /// Parked cards must show the full resume instruction; dispatch-failure
    /// cards cap the stored diagnostic at three lines. Consumed by `body`
    /// and asserted from tests so a hard 1-line cap cannot hide behind a
    /// structurally-unlike control view.
    var summaryLineLimit: Int? {
        (isDeliberatePark || isExecutionCancelled) ? nil : 3
    }

    private var tint: Color {
        if isDeliberatePark { return .blue }
        if isExecutionCancelled { return .gray }
        return .red
    }

    private var iconName: String {
        if isDeliberatePark { return "person.fill.questionmark" }
        if isExecutionCancelled { return "stop.circle.fill" }
        return "exclamationmark.triangle.fill"
    }

    var body: some View {
        HStack(alignment: .top, spacing: 6) {
            Image(systemName: iconName)
                .foregroundStyle(tint)
                .font(.caption)
                .padding(.top, 1)
            VStack(alignment: .leading, spacing: 2) {
                Text(headline)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.primary)
                    .fixedSize(horizontal: false, vertical: true)
                if let summary, !summary.isEmpty {
                    Text(summary)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(summaryLineLimit)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 4)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(tint.opacity(0.12))
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(tint.opacity(0.4), lineWidth: 1)
                )
        )
        .accessibilityElement(children: .combine)
        .help(errorText ?? reasonLabel)
    }
}

/// An engine-initiated stop that no human has acknowledged: the engine
/// turned autostart off, or withdrew a queued execution without replacing
/// it. Mirrors `AutoStopNotice` on the wire, which the engine derives from
/// the same audit rows `boss task show` lists.
struct AutoStopNotice: Hashable {
    /// Highest audit row the notice covers; sent back to acknowledge it.
    let auditId: Int64
    /// Stable code of the engine path behind the latest stop.
    let reasonCode: String
    let detail: String?
    /// Unix epoch seconds of the latest stop, as the engine sends it.
    let changedAt: String
    let autostartDisabled: Bool
    let executionAbandoned: Bool

    /// Patch sent on Acknowledge. The key must stay
    /// `acknowledge_auto_stop_through`; serde ignores unknown fields, so a
    /// typo would make the button a silent no-op.
    var acknowledgePatch: [String: Any] {
        ["acknowledge_auto_stop_through": auditId]
    }

    /// A dispatch-failure banner already explains why autostart is off, so
    /// the engine-stop banner stays hidden while that reason is set.
    static func visibleNotice(on task: WorkTask) -> AutoStopNotice? {
        guard task.dispatchFailedReason == nil else { return nil }
        return task.autoStopNotice
    }

    static func parse(_ value: Any?) -> AutoStopNotice? {
        guard let payload = value as? [String: Any],
              let auditId = (payload["audit_id"] as? NSNumber)?.int64Value,
              let reasonCode = payload["reason_code"] as? String
        else { return nil }
        return AutoStopNotice(
            auditId: auditId,
            reasonCode: reasonCode,
            detail: payload["detail"] as? String,
            changedAt: payload["changed_at"] as? String ?? "",
            autostartDisabled: payload["autostart_disabled"] as? Bool ?? false,
            executionAbandoned: payload["execution_abandoned"] as? Bool ?? false
        )
    }

    var headline: String {
        switch (autostartDisabled, executionAbandoned) {
        case (true, true): return "Engine stopped this — autostart off, queued run withdrawn"
        case (false, true): return "Engine withdrew this item's queued run"
        default: return "Engine turned off autostart"
        }
    }

    var reasonLabel: String {
        reasonCode.replacingOccurrences(of: "_", with: " ")
    }

    var summary: String {
        var parts = ["Reason: \(reasonLabel)"]
        if let seconds = TimeInterval(changedAt) {
            let when = Date(timeIntervalSince1970: seconds)
            parts.append(when.formatted(date: .abbreviated, time: .shortened))
        }
        return parts.joined(separator: " · ")
    }
}

/// Rendered on a kanban card while `task.autoStopNotice` is set. Persists
/// across status changes and reconnects (the engine re-sends it on every read)
/// and comes down when the user acknowledges it or the item starts a run.
struct WorkAutoStopBanner: View {
    let notice: AutoStopNotice
    let onAcknowledge: () -> Void

    var body: some View {
        HStack(alignment: .top, spacing: 6) {
            Image(systemName: "pause.circle.fill")
                .foregroundStyle(.orange)
                .font(.caption)
                .padding(.top, 1)
            VStack(alignment: .leading, spacing: 2) {
                Text(notice.headline)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.primary)
                    .fixedSize(horizontal: false, vertical: true)
                Text(notice.summary)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 4)
            Button(action: onAcknowledge) {
                Image(systemName: "xmark.circle.fill")
                    .foregroundStyle(.secondary)
                    .font(.caption)
            }
            .buttonStyle(.plain)
            .help("Acknowledge")
            .accessibilityLabel("Acknowledge engine stop")
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.orange.opacity(0.12))
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color.orange.opacity(0.4), lineWidth: 1)
                )
        )
        .help(notice.detail ?? notice.reasonLabel)
    }
}

struct WorkDragRefusalBanner: View {
    let message: String
    /// Title of the engine-suggested next step; nil hides the button.
    var actionTitle: String? = nil
    var onAction: () -> Void = {}
    let onDismiss: () -> Void

    var body: some View {
        HStack(alignment: .top, spacing: 6) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.orange)
                .font(.caption)
                .padding(.top, 1)
            Text(message)
                .font(.caption)
                .foregroundStyle(.primary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 4)
            if let actionTitle {
                Button(actionTitle, action: onAction)
                    .font(.caption)
                    .buttonStyle(.borderless)
                    .accessibilityLabel(actionTitle)
            }
            Button(action: onDismiss) {
                Image(systemName: "xmark.circle.fill")
                    .foregroundStyle(.secondary)
                    .font(.caption)
            }
            .buttonStyle(.plain)
            .help("Dismiss")
            .accessibilityLabel("Dismiss drag refusal")
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.orange.opacity(0.12))
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color.orange.opacity(0.4), lineWidth: 1)
                )
        )
        .accessibilityElement(children: .combine)
    }
}

/// Inline confirmation banner shown on the card whose
/// `merge_when_ready_accepted` reply just arrived (`ChatViewModel.mergeFeedbackNotice`),
/// e.g. "The merge request for this PR is already recorded." — typically already
/// routed into the Merging section by the engine's optimistic queue-state write
/// rather than still sitting in Review (see `mergeFeedbackNotice`'s doc comment).
/// Auto-dismissed after 5s; the close button lets the user clear it early. Uses a
/// neutral information notice for merge progress and duplicate requests.

struct WorkMergeFeedbackBanner: View {
    let message: String
    let onDismiss: () -> Void

    var body: some View {
        HStack(alignment: .top, spacing: 6) {
            Image(systemName: "info.circle")
                .foregroundStyle(.secondary)
                .font(.caption)
                .padding(.top, 1)
            Text(message)
                .font(.caption)
                .foregroundStyle(.primary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 4)
            Button(action: onDismiss) {
                Image(systemName: "xmark.circle.fill")
                    .foregroundStyle(.secondary)
                    .font(.caption)
            }
            .buttonStyle(.plain)
            .help("Dismiss")
            .accessibilityLabel("Dismiss merge confirmation")
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.secondary.opacity(0.12))
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color.secondary.opacity(0.4), lineWidth: 1)
                )
        )
        .accessibilityElement(children: .combine)
    }
}

/// Persistent banner shown across the top of the kanban whenever a search
/// filter is active. Non-matching cards are hidden while a search is in
/// effect, and without a standing indicator a stale query reads as an
/// empty or complete board — a card looks deleted when it is merely
/// filtered out (issue #1248). The banner states the view is filtered,
/// echoes the active query, and offers a one-click Clear affordance.

struct WorkFilterBanner: View {
    let query: String
    let onClear: () -> Void

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "line.3.horizontal.decrease.circle.fill")
                .foregroundStyle(Color.accentColor)
                .font(.callout)
            Text("Filtered view — showing matches for \(Text("“\(query)”").foregroundStyle(.primary).fontWeight(.semibold))")
            .foregroundStyle(.secondary)
            .font(.callout)
            .lineLimit(1)
            .truncationMode(.middle)
            Spacer(minLength: 8)
            Button(action: onClear) {
                Label("Clear filter", systemImage: "xmark.circle.fill")
                    .font(.callout.weight(.medium))
            }
            .buttonStyle(.plain)
            .foregroundStyle(Color.accentColor)
            .help("Clear the search filter and show all cards")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity)
        .background(Color.accentColor.opacity(0.12))
        .overlay(alignment: .bottom) {
            Rectangle()
                .fill(Color.accentColor.opacity(0.35))
                .frame(height: 1)
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Board is filtered by search query \(query). Activate to clear the filter.")
    }
}

/// A wrapping horizontal stack: lays subviews left-to-right and wraps to a
/// new line as soon as the next subview would overflow the proposed width.
///
/// Used for the kanban card's metadata/badge cluster. A plain `HStack` of
/// `.fixedSize` chips (effort, CI status, repo, work-item id, agent/action
/// chips) cannot compress and has no wrap behaviour, so a full badge set on
/// a card with a long title overflows past the lane's right edge and gets
/// clipped — the recurring regression in #1172. Flowing the cluster instead
/// constrains every chip to the lane width: the row grows downward rather
/// than running off the side.

/// Sheet for the "Add revision…" action on a refused board gesture: collects
/// what should change and hands it to `onSubmit`. Holds no model reference so
/// the card decides where the text goes.
struct WorkRevisionComposer: View {
    let taskName: String
    let onSubmit: (String) -> Void
    let onCancel: () -> Void

    @State private var text = ""

    private var trimmed: String {
        text.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("Add revision to \"\(taskName)\"")
                .font(.headline)
            Text("Describe what should change. The revision adds a commit to the existing PR.")
                .font(.caption)
                .foregroundStyle(.secondary)
            TextEditor(text: $text)
                .font(.body)
                .frame(minWidth: 360, minHeight: 120)
                .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(Color.secondary.opacity(0.3)))
                .accessibilityLabel("Revision description")
            HStack {
                Spacer()
                Button("Cancel", action: onCancel)
                    .keyboardShortcut(.cancelAction)
                Button("Add Revision") { onSubmit(trimmed) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(trimmed.isEmpty)
            }
        }
        .padding(16)
    }
}
