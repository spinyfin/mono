import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation
import SwiftUI

/// Presentation helpers shared by the read-only work list rows and detail sheet.
enum WorkPresentation {
    enum BadgeTone: Equatable, Sendable {
        case neutral
        case info
        case positive
        case warning
        case negative

        var color: Color {
            switch self {
            case .neutral: .secondary
            case .info: .blue
            case .positive: .green
            case .warning: .orange
            case .negative: .red
            }
        }
    }

    struct StatusBadge: Equatable, Sendable {
        let label: String
        let systemImage: String
        let tone: BadgeTone
    }

    /// Formats a card or work-item short id as `#123`. Returns `nil` when unset or zero.
    static func shortIDLabel(_ shortID: UInt64?) -> String? {
        guard let shortID, shortID > 0 else { return nil }
        return "#\(shortID)"
    }

    /// Parses a PR URL only when it uses `http` or `https` with a host.
    static func safeWebURL(_ raw: String?) -> URL? {
        guard let raw else { return nil }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
            let components = URLComponents(string: trimmed),
            let scheme = components.scheme?.lowercased(),
            scheme == "http" || scheme == "https",
            let host = components.host, !host.isEmpty
        else { return nil }
        return components.url
    }

    /// Compact pull request label, e.g. `PR #42` for GitHub URLs or `View PR`.
    static func prLinkLabel(_ raw: String?) -> String {
        guard let url = safeWebURL(raw) else { return "View PR" }
        let parts = url.pathComponents
        if let pullIndex = parts.firstIndex(of: "pull"),
            pullIndex + 1 < parts.count,
            let number = Int(parts[pullIndex + 1])
        {
            return "PR #\(number)"
        }
        return "View PR"
    }

    /// Compact CI status badge for `NavigatorCard.ciStatus`.
    static func ciBadge(_ raw: String) -> StatusBadge? {
        let value = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty else { return nil }
        switch value.lowercased() {
        case "passing", "success", "green", "passed":
            return StatusBadge(label: "CI passing", systemImage: "checkmark.circle.fill", tone: .positive)
        case "failing", "failure", "failed", "error", "red":
            return StatusBadge(label: "CI failing", systemImage: "xmark.octagon.fill", tone: .negative)
        case "running", "pending", "in_progress", "queued", "yellow":
            return StatusBadge(label: "CI running", systemImage: "clock.fill", tone: .warning)
        case "cancelled", "canceled", "skipped", "neutral":
            return StatusBadge(label: "CI \(value.lowercased())", systemImage: "minus.circle", tone: .neutral)
        default:
            return StatusBadge(label: "CI: \(value)", systemImage: "circle.dotted", tone: .neutral)
        }
    }

    /// Compact merge readiness badge for `NavigatorCard.mergeReadiness`.
    /// Matches exact summary strings emitted by `engine/work-db/src/merge/merge_popover.rs`
    /// rather than guessing tone from substrings (for example, `"Merge: no conflicts"`
    /// is positive, not a conflict warning).
    static func mergeBadge(_ raw: String) -> StatusBadge? {
        let value = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty else { return nil }
        switch value {
        case "Merge: no conflicts", "Merge: merged", "Merge: merged before pause":
            return StatusBadge(label: value, systemImage: "checkmark.circle.fill", tone: .positive)
        case "Merge: conflict cleared",
             "Merge: resolving conflicts",
             "Merge: repairing checks",
             "Merge: retrying checks",
             "Merge: reviewing automatic fix",
             "Merge: updating the pull request",
             "Merge: waiting for AI review",
             "Merge: waiting for checks",
             "Merge: waiting for Boss",
             "Merge: in queue",
             "Merge: requested",
             "Merge: continued":
            return StatusBadge(label: value, systemImage: "arrow.triangle.branch", tone: .info)
        case "Merge: review needed",
             "Merge: held for review fix",
             "Merge: approval required",
             "Merge: GitHub rate limit",
             "Merge: GitHub unavailable",
             "Merge: paused",
             "Merge: AI review has not started":
            return StatusBadge(label: value, systemImage: "hourglass", tone: .warning)
        case "Merge: checks failed",
             "Merge: changes requested",
             "Merge: changes need attention",
             "Merge: conflict needs attention",
             "Merge: conflict fix failed",
             "Merge: conflict fix stopped",
             "Merge: review findings need attention",
             "Merge: AI review needs attention",
             "Merge: automatic repair review needs attention",
             "Merge: could not pause merging",
             "Merge: could not resume merging",
             "Merge: needs attention",
             "Merge: retry limit reached",
             "Merge: removed from queue",
             "Merge: request ended":
            return StatusBadge(label: value, systemImage: "exclamationmark.triangle.fill", tone: .negative)
        default:
            return StatusBadge(label: value, systemImage: "arrow.triangle.branch", tone: .neutral)
        }
    }

    /// Friendly display label for `NavigatorSection`.
    static func sectionLabel(_ section: Boss_Client_V1_NavigatorSection) -> String? {
        switch section {
        case .working: "In Progress"
        case .ready: "Ready to Merge"
        case .unspecified, .UNRECOGNIZED: nil
        }
    }

    /// Compact elapsed duration string from a Unix epoch millisecond timestamp.
    static func elapsedLabel(startedAtMs: UInt64?, now: Date = Date()) -> String? {
        guard let startedAtMs, startedAtMs > 0 else { return nil }
        let started = Date(timeIntervalSince1970: Double(startedAtMs) / 1000)
        let seconds = max(0, Int(now.timeIntervalSince(started)))
        if seconds < 60 { return "\(seconds)s" }
        let minutes = seconds / 60
        if minutes < 60 { return "\(minutes)m" }
        let hours = minutes / 60
        let remainingMinutes = minutes % 60
        if hours < 24 {
            return remainingMinutes == 0 ? "\(hours)h" : "\(hours)h \(remainingMinutes)m"
        }
        let days = hours / 24
        let remainingHours = hours % 24
        return remainingHours == 0 ? "\(days)d" : "\(days)d \(remainingHours)h"
    }

    /// Short contextual prompt inserted into the coordinator chat composer.
    static func askCoordinatorPrompt(
        title: String,
        shortID: UInt64?,
        workItemID: String,
        prURL: String?
    ) -> String {
        let prefix = shortIDLabel(shortID).map { "\($0) " } ?? ""
        var summary = "About \(prefix)\"\(title)\" (\(workItemID))"
        if let pr = safeWebURL(prURL) {
            summary += " (\(pr.absoluteString))"
        }
        return "\(summary): "
    }

    /// Friendly error message for `GetWorkItem` failures.
    static func describe(_ error: any Error) -> String {
        guard let rpc = error as? RPCError else {
            return "Could not load work item details."
        }
        switch rpc.code {
        case .notFound:
            return "This work item is no longer available."
        case .unavailable, .resourceExhausted, .deadlineExceeded:
            return "Could not reach the engine."
        case .unauthenticated, .permissionDenied:
            return "This iPhone is no longer authorized to view this work item."
        default:
            return rpc.message.isEmpty ? "Could not load work item details." : rpc.message
        }
    }
}
