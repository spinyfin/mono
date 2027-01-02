import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation
import SwiftUI

/// Presentation helpers shared by the read-only work list rows and detail sheet.
enum WorkPresentation {
    /// Only abbreviate the commit in the revision-update status line.
    static func reviewGuideStatus(_ status: String) -> String {
        guard status.hasPrefix("Updated for "),
              let range = status.range(of: #"(?<= at )[0-9a-fA-F]{40}(?=$| — )"#, options: .regularExpression)
        else { return status }
        return status.replacingCharacters(in: range, with: status[range].prefix(8))
    }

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
        /// When true, compact list rows show only the symbol while keeping `label` for VoiceOver.
        let isIconOnly: Bool

        init(
            label: String,
            systemImage: String,
            tone: BadgeTone,
            isIconOnly: Bool = false
        ) {
            self.label = label
            self.systemImage = systemImage
            self.tone = tone
            self.isIconOnly = isIconOnly
        }
    }

    /// Formats a card or work-item short id with a `T` prefix. Returns `nil` when unset or zero.
    static func shortIDLabel(_ shortID: UInt64?) -> String? {
        guard let shortID, shortID > 0 else { return nil }
        return "T\(shortID)"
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
            return StatusBadge(
                label: "CI passing",
                systemImage: "checkmark.circle.fill",
                tone: .positive,
                isIconOnly: true
            )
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
    /// The engine decides the tone (`NavigatorCard.mergeReadinessTone`); this
    /// only translates its vocabulary, and the summary is shown verbatim.
    /// `"Merge: not requested"` is the default unrequested state and is hidden.
    static func mergeBadge(_ raw: String, tone: String) -> StatusBadge? {
        let value = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty else { return nil }
        if value.lowercased() == "merge: not requested" {
            return nil
        }
        let (badgeTone, systemImage, isIconOnly): (BadgeTone, String, Bool) =
            switch tone {
            case "good": (.positive, "arrow.triangle.merge", value.lowercased() == "merge: no conflicts")
            case "progress": (.info, "arrow.triangle.branch", false)
            case "pending": (.warning, "hourglass", false)
            case "attention": (.negative, "exclamationmark.triangle.fill", false)
            default: (.neutral, "arrow.triangle.branch", false)
            }
        return StatusBadge(
            label: value,
            systemImage: systemImage,
            tone: badgeTone,
            isIconOnly: isIconOnly
        )
    }

    /// Friendly display label for `NavigatorSection`.
    static func sectionLabel(_ section: Boss_Client_V1_NavigatorSection) -> String? {
        switch section {
        case .working: "In Progress"
        case .ready: "Ready to Merge"
        case .needsAttention: "Needs Attention"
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

    /// Which body the work-item sheet should lead with.
    enum DetailLead: Equatable, Sendable {
        case reviewGuide
        case document
        case brief
    }

    /// Ready items with a readable guide lead with that guide, including while
    /// a newer version is being written. In-progress items, engines without
    /// the capability, and items with no readable version keep the brief.
    static func detailLead(
        section: Boss_Client_V1_NavigatorSection,
        hasCapability: Bool,
        summary: Boss_Client_V1_ReviewGuideSummary?
    ) -> DetailLead {
        guard hasCapability, hasReadableGuide(summary) else {
            return .brief
        }
        return section == .ready ? .reviewGuide : .brief
    }

    /// What leads once the document is taken into account. A readable guide
    /// wins; a Ready item without one leads with its document. `guideMissing`
    /// is true when the engine turned out to have no guide to serve, whatever
    /// the summary said.
    static func detailLead(
        section: Boss_Client_V1_NavigatorSection,
        hasCapability: Bool,
        summary: Boss_Client_V1_ReviewGuideSummary?,
        guideMissing: Bool,
        offersDocument: Bool
    ) -> DetailLead {
        let guideLead = detailLead(section: section, hasCapability: hasCapability, summary: summary)
        if guideLead == .reviewGuide, !guideMissing {
            return .reviewGuide
        }
        let hasGuide = hasCapability && hasReadableGuide(summary) && !guideMissing
        return section == .ready && offersDocument && !hasGuide ? .document : .brief
    }

    /// A document is offered only by an engine that both names one on the item
    /// and advertises that it can serve it.
    static func offersDocument(hasCapability: Bool, item: Boss_Client_V1_WorkItem?) -> Bool {
        hasCapability && item?.hasDocument == true
    }

    /// Why the item has no review guide, in the engine's words.
    static func guideAbsenceReason(from item: Boss_Client_V1_WorkItem?) -> String? {
        guard let item, item.hasReviewGuideAbsenceReason, !item.reviewGuideAbsenceReason.isEmpty else {
            return nil
        }
        return item.reviewGuideAbsenceReason
    }

    /// Why the document could not be loaded, in plain words.
    static func describeWorkItemDocument(_ error: any Error) -> String {
        guard let rpc = error as? RPCError else {
            return "Could not load the document."
        }
        switch rpc.code {
        case .unimplemented:
            return "This engine does not serve documents."
        case .notFound:
            return "This item no longer has a document."
        case .unavailable, .resourceExhausted, .deadlineExceeded:
            return "Could not reach the engine."
        case .unauthenticated, .permissionDenied:
            return "This iPhone is no longer authorized to view this document."
        default:
            // Engine messages quote names in backticks, which a plain label would show literally.
            let message = rpc.message.replacingOccurrences(of: "`", with: "")
            return message.isEmpty ? "Could not load the document." : message
        }
    }

    static func isGuideWriting(_ summary: Boss_Client_V1_ReviewGuideSummary?) -> Bool {
        guard let summary else { return false }
        switch summary.state {
        case .queued, .generating: return true
        default: return false
        }
    }

    static func hasReadableGuide(_ summary: Boss_Client_V1_ReviewGuideSummary?) -> Bool {
        guard let summary else { return false }
        return summary.hasReadableVersionID && !summary.readableVersionID.isEmpty
    }

    /// Whether the detail sheet should show and fetch the screenshot section.
    enum ScreenshotLoadDecision: Equatable, Sendable {
        case hidden
        case load
    }

    static func screenshotLoadDecision(
        hasCapability: Bool,
        screenshotsAvailable: Bool
    ) -> ScreenshotLoadDecision {
        hasCapability && screenshotsAvailable ? .load : .hidden
    }

    /// When the sheet should fetch the guide body.
    enum GuideFetchMoment: Equatable, Sendable {
        case onAppear
        case onExpand
        case never
    }

    static func guideFetchMoment(
        section: Boss_Client_V1_NavigatorSection,
        hasCapability: Bool,
        summary: Boss_Client_V1_ReviewGuideSummary?
    ) -> GuideFetchMoment {
        guard hasCapability, hasReadableGuide(summary) else { return .never }
        return detailLead(section: section, hasCapability: hasCapability, summary: summary) == .reviewGuide
            ? .onAppear
            : .onExpand
    }

    /// The latest attempt failed and no earlier version is readable.
    static func isGuideFailedWithoutVersion(_ summary: Boss_Client_V1_ReviewGuideSummary?) -> Bool {
        guard let summary, !hasReadableGuide(summary) else { return false }
        return summary.state == .failed
    }

    /// Transport retry is unsafe for a counted open: a lost reply would record twice.
    static func reviewGuideRetryPolicy(onOpen: Bool) -> BackoffPolicy {
        onOpen ? .never : .interactive
    }

    static func reviewGuideSummary(from item: Boss_Client_V1_WorkItem?) -> Boss_Client_V1_ReviewGuideSummary? {
        guard let item, item.hasReviewGuide else { return nil }
        return item.reviewGuide
    }

    /// Friendly error message for `GetReviewGuide` failures.
    static func describeReviewGuide(_ error: any Error) -> String {
        guard let rpc = error as? RPCError else {
            return "Could not load the review guide."
        }
        switch rpc.code {
        case .unimplemented:
            return "This engine does not serve review guides."
        case .notFound:
            return "This review guide is no longer available."
        case .resourceExhausted:
            return rpc.message.contains("unary limit")
                ? "This review guide is too large to load."
                : "Could not reach the engine."
        case .unavailable, .deadlineExceeded:
            return "Could not reach the engine."
        case .unauthenticated, .permissionDenied:
            return "This iPhone is no longer authorized to view this review guide."
        default:
            return rpc.message.isEmpty ? "Could not load the review guide." : rpc.message
        }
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

    struct MergeConfirmationCopy: Equatable, Sendable {
        let dialogTitle: String
        let itemSummary: String
        let prSummary: String
        let message: String
    }

    /// Deliberate confirmation copy naming both the work item and its pull request.
    static func mergeConfirmationCopy(
        title: String,
        shortID: UInt64?,
        prURL: String?
    ) -> MergeConfirmationCopy {
        let cleanTitle = title.trimmingCharacters(in: .whitespacesAndNewlines)
        let displayTitle = cleanTitle.isEmpty ? "Untitled" : cleanTitle
        let itemSummary: String
        if let shortLabel = shortIDLabel(shortID) {
            itemSummary = "\(shortLabel) \"\(displayTitle)\""
        } else {
            itemSummary = "\"\(displayTitle)\""
        }
        let linkLabel = prLinkLabel(prURL)
        let prSummary = linkLabel == "View PR" ? "its pull request" : linkLabel
        let dialogTitle = linkLabel == "View PR"
            ? "Merge pull request when ready?"
            : "Merge \(linkLabel) when ready?"
        let message = "Queue \(itemSummary) (\(prSummary)) to merge once required checks pass."
        return MergeConfirmationCopy(
            dialogTitle: dialogTitle,
            itemSummary: itemSummary,
            prSummary: prSummary,
            message: message
        )
    }

    /// Plain-language headline for an active `WAITING` merge state.
    static func mergeWaitHeadline(_ reason: Boss_Client_V1_MergeWaitReason) -> String {
        switch reason {
        case .checks: "Waiting for checks"
        case .conflictResolution: "Resolving merge conflicts"
        case .ciRepair: "Repairing failing checks"
        case .aiReview: "Waiting for AI review"
        case .revision: "Waiting for revision"
        case .baseUpdate: "Updating base branch"
        case .githubRetry: "Retrying GitHub"
        case .humanReview: "Waiting on review"
        case .unspecified, .UNRECOGNIZED: "Waiting to merge"
        }
    }

    /// Plain-language headline for a `DROPPED_OUT` merge state.
    static func mergeDropHeadline(_ reason: Boss_Client_V1_MergeDropReason) -> String {
        switch reason {
        case .removedFromQueue: "Removed from merge queue"
        case .checksFailed: "Left merge queue: checks failed"
        case .conflict: "Left merge queue: merge conflict"
        case .prChanged: "Merge paused: pull request changed"
        case .changesRequested: "Merge stopped: changes requested"
        case .parked: "Merge stopped: item parked"
        case .blocked: "Merge paused"
        case .githubRefused: "GitHub refused the merge"
        case .unspecified, .UNRECOGNIZED: "Previous merge ended"
        }
    }

    /// Fallback plain-language explanation when `refusal_detail` is empty.
    static func mergeRefusalFallback(_ reason: Boss_Client_V1_MergeRefusalReason) -> String {
        switch reason {
        case .headChanged:
            "This pull request changed since you opened it; review the latest commit and try again."
        case .headUnknown:
            "Boss has not observed this pull request’s current commit yet; wait a moment and try again."
        case .noPullRequest:
            "This item has no pull request to merge."
        case .notInReview:
            "This pull request is not ready for review yet."
        case .parked:
            "Unpark this item before merging."
        case .changesRequested:
            "Address the requested review changes before merging."
        case .reviewFindings:
            "Address the open review findings before merging."
        case .openQuestion:
            "Answer the open question on this item before merging."
        case .deletionSignoff:
            "Sign off on the flagged file deletions before merging."
        case .prerequisitePending:
            "Wait for prerequisite work to finish before merging."
        case .checksFailing:
            "Required checks are failing; fix them before merging."
        case .openRevisions:
            "Wait for open revisions on this item to finish before merging."
        case .planApprovalRequired:
            "Review and approve this design’s plan disclosures on Mac before merging."
        case .repairInProgress:
            "Boss is repairing this PR; try again once it finishes."
        case .conflictMaintenanceDisabled:
            "Automatic PR repairs are turned off; resolve conflicts on GitHub before merging."
        case .prClosed:
            "This pull request is closed and cannot be merged."
        case .queueWithdrawalPending:
            "This pull request is still leaving the merge queue; try again shortly."
        case .mergeMechanismUnavailable:
            "Check this product’s merge settings before merging."
        case .githubRefused:
            "GitHub refused the merge request; check the pull request on GitHub."
        case .unspecified, .UNRECOGNIZED:
            "This item cannot be merged right now."
        }
    }

    /// True when a `MergeWhenReady` transport failure leaves the request outcome
    /// unknown (the engine may or may not have received and executed it).
    static func isUnknownMergeOutcomeError(_ error: any Error) -> Bool {
        guard let rpc = error as? RPCError else {
            return true
        }
        switch rpc.code {
        case .unavailable, .deadlineExceeded, .unknown, .cancelled, .aborted, .dataLoss, .resourceExhausted:
            return true
        case .unauthenticated, .permissionDenied, .unimplemented, .notFound, .invalidArgument,
            .alreadyExists, .failedPrecondition, .outOfRange:
            return false
        default:
            return true
        }
    }

    /// Plain-language error message for definite (non-ambiguous) `MergeWhenReady` errors.
    static func describeDefiniteMergeError(_ error: any Error) -> String {
        guard let rpc = error as? RPCError else {
            return "Could not request the merge."
        }
        switch rpc.code {
        case .unauthenticated, .permissionDenied:
            return "This iPhone is no longer authorized to request merges."
        case .unimplemented:
            return "Merge When Ready is not enabled on this engine."
        case .notFound:
            return "This work item is no longer available."
        case .alreadyExists:
            return "A merge request with this retry key is already recorded; refreshing status."
        default:
            return rpc.message.isEmpty ? "Could not request the merge." : rpc.message
        }
    }
}
