import SwiftUI

extension WorkTask {
    /// Available only when the engine says this card is eligible (see
    /// `reviewGuideEligible`) and it carries a PR. The engine owns the
    /// eligibility rule — the app does not re-derive it from `kind`/`status`.
    var generateReviewGuideMenuTitle: String? {
        guard reviewGuideEligible == true || reviewGuideSkipReason != nil,
              let prURL,
              !prURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        else { return nil }
        return reviewGuideReadableVersionId == nil ? "Generate Review Guide" : "Regenerate Review Guide"
    }

    /// Whether the engine reports this PR as eligible for a review guide, as
    /// opposed to merely accepting an explicit request for one. A PR showing
    /// `reviewGuideSkipReason` is not eligible; its menus still offer the
    /// explicit override.
    var isEligibleForReviewGuide: Bool {
        reviewGuideEligible == true && generateReviewGuideMenuTitle != nil
    }
}

// ===========================================================================
// PR review-guide wire types and card/popover presentation.
//
// The card badge and popover row need the scalar `WorkTask` fields
// (`reviewGuideLifecycle` / `reviewGuideReadableVersionId` /
// `reviewGuideError`, mirroring the `Task.review_guide_*` wire fields) —
// they arrive on every normal task read/push, exactly like
// `ciRequiredState`, so no separate summary fetch is needed to paint the
// affordance. Only the async markdown viewer needs the version's full
// Markdown, fetched on demand via `GetReviewGuideContent`.
//
// See tools/boss/docs/designs/automatic-pr-review-guides.md, "Review card
// and viewer".
// ===========================================================================

/// One immutable, validated guide version's full content — the
/// `GetReviewGuideContent` RPC's reply payload. Mirrors
/// `boss_protocol::ReviewGuideVersion` field-for-field.
struct ReviewGuideVersionContent: Codable, Equatable {
    let id: String
    let seriesId: String
    let comparisonId: String
    let attemptId: String
    let markdown: String
    let contentHash: String
    let promptVersion: String
    let generatedAt: String

    enum CodingKeys: String, CodingKey {
        case id
        case seriesId = "series_id"
        case comparisonId = "comparison_id"
        case attemptId = "attempt_id"
        case markdown
        case contentHash = "content_hash"
        case promptVersion = "prompt_version"
        case generatedAt = "generated_at"
    }
}

/// One durable generation attempt's diagnostic state — the
/// `RetryReviewGuide` RPC's reply payload. Mirrors
/// `boss_protocol::ReviewGuideAttempt` field-for-field.
struct ReviewGuideAttempt: Codable, Equatable {
    let id: String
    let seriesId: String
    let comparisonId: String
    let requestEpoch: Int
    /// One of `"queued"` / `"running"` / `"succeeded"` / `"failed"` /
    /// `"cancelled"` / `"superseded"`.
    let status: String
    let error: String?

    enum CodingKeys: String, CodingKey {
        case id
        case seriesId = "series_id"
        case comparisonId = "comparison_id"
        case requestEpoch = "request_epoch"
        case status
        case error
    }
}

/// Engine lifecycle and source currentness, plus whether the card offers to
/// generate a guide for an eligible PR that has none.
struct ReviewGuideCardPresentation: Equatable {
    enum Kind: Equatable {
        case generate
        /// Queued or generating, no previous content — no document button,
        /// only an indeterminate spinner.
        case generating
        /// Queued or generating, but an earlier version remains open.
        case refreshing
        /// A readable version exists and generation is not in flight.
        case ready
        /// Generation failed and there is no previous content.
        case failed
        /// Generation failed but an earlier version remains open.
        case refreshFailed
    }

    let kind: Kind
    /// The version to open, when a document button should be shown at all
    /// (`ready`, `refreshing`, `refreshFailed`).
    let readableVersionId: String?
    /// The readable version covers an older PR comparison.
    var staleSource: Bool = false
    /// Engine-provided failure text (`WorkTask.reviewGuideError`). Rendered
    /// as-is; the app does not infer a cause. `nil` unless `kind` is a
    /// failed state and the engine stored a reason.
    var error: String? = nil
    /// Exact local timestamps for the instants `error` names, for hover.
    var errorHelp: String? = nil

    var showsDocumentButton: Bool { readableVersionId != nil }
    var showsProgress: Bool { kind == .generating || kind == .refreshing }
    var showsRetry: Bool { kind == .failed || kind == .refreshFailed }
    var showsGenerate: Bool { kind == .generate }

    /// First line of `error`, truncated for the summary chip. Full text
    /// stays on `error` for hover/expand.
    var errorSummary: String? {
        Self.summaryLine(of: error)
    }

    var accessibilityLabel: String {
        switch kind {
        case .generate: return "Generate review guide"
        case .generating: return "Generating review guide"
        case .refreshing: return "Open older review guide; updating"
        case .ready: return staleSource ? "Open stale review guide" : "Open review guide"
        case .failed:
            if let errorSummary { return "Review guide failed to generate: \(errorSummary)" }
            return "Review guide failed to generate"
        case .refreshFailed:
            if let errorSummary { return "Review guide refresh failed: \(errorSummary)" }
            return "Review guide refresh failed"
        }
    }

    /// Visible context-menu row when the last attempt failed. The Generate /
    /// Regenerate action title stays unchanged; this extra disabled row is
    /// the discoverable reason.
    var contextMenuFailureTitle: String? {
        guard showsRetry, let summary = errorSummary else { return nil }
        return "Last attempt failed: \(summary)"
    }

    var tooltip: String {
        [summaryTooltip, errorHelp].compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: "\n")
    }

    private var summaryTooltip: String {
        let fullError = error?.trimmingCharacters(in: .whitespacesAndNewlines)
        switch kind {
        case .generate:
            return "Generate a review guide for the current PR head."
        case .generating: return "Generating review guide\u{2026}"
        case .refreshing: return "Open older review guide; updating\u{2026}"
        case .ready: return staleSource ? "Open stale review guide" : "Open review guide"
        case .failed:
            if let fullError, !fullError.isEmpty {
                return "Review guide failed to generate. \(fullError)"
            }
            return "Review guide failed to generate. Retry?"
        case .refreshFailed:
            let prefix = staleSource
                ? "Guide covers an older revision \u{2014} refresh failed."
                : "Explanation refresh failed."
            if let fullError, !fullError.isEmpty {
                return "\(prefix) \(fullError)"
            }
            return "\(prefix) Retry?"
        }
    }

    /// Missing content offers generation only when `canGenerate`.
    static func from(
        lifecycle: String?,
        readableVersionId: String?,
        staleSource: Bool = false,
        error: String? = nil,
        canGenerate: Bool = false
    ) -> ReviewGuideCardPresentation? {
        let hasContent = readableVersionId != nil
        switch lifecycle {
        case "queued", "generating":
            return ReviewGuideCardPresentation(
                kind: hasContent ? .refreshing : .generating,
                readableVersionId: readableVersionId
            )
        case "ready":
            return ReviewGuideCardPresentation(kind: .ready, readableVersionId: readableVersionId, staleSource: staleSource)
        case "failed":
            let prose = error.map { FriendlyDateProse.engine($0) }
            return ReviewGuideCardPresentation(
                kind: hasContent ? .refreshFailed : .failed,
                readableVersionId: readableVersionId,
                staleSource: staleSource,
                error: prose?.text,
                errorHelp: prose?.help
            )
        default:
            if let readableVersionId {
                return ReviewGuideCardPresentation(kind: .ready, readableVersionId: readableVersionId, staleSource: staleSource)
            }
            return canGenerate
                ? ReviewGuideCardPresentation(kind: .generate, readableVersionId: nil)
                : nil
        }
    }

    static func summaryLine(of error: String?, limit: Int = 120) -> String? {
        guard let error else { return nil }
        let first = error.split(whereSeparator: \.isNewline).first.map(String.init) ?? error
        let trimmed = first.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        if trimmed.count <= limit { return trimmed }
        return String(trimmed.prefix(limit - 1)) + "\u{2026}"
    }
}

/// Currentness of the version currently on screen in the long-lived
/// review-guide viewer. Distinct from `ReviewGuideCardPresentation`:
/// the card describes the series' *current* readable version, while
/// the viewer may still be pinned on an older one. Displayed
/// source-staleness is `displayedComparisonId != selectedComparisonId`,
/// not `WorkTask.reviewGuideStaleSource` (that flag is about the
/// current readable version). Offering a different readable version
/// does not depend on the latest attempt's lifecycle being `"ready"`.
struct ReviewGuideViewerCurrentness: Equatable {
    enum Status: Equatable {
        case none
        case refreshing
        case refreshFailed(displayedStaleSource: Bool, error: String?)
        case failed(error: String?)
    }

    var showsOpenUpdatedGuide: Bool
    var status: Status

    static func from(
        lifecycle: String?,
        readableVersionId: String?,
        selectedComparisonId: String?,
        displayedVersionId: String?,
        displayedComparisonId: String?,
        error: String? = nil
    ) -> ReviewGuideViewerCurrentness {
        let showsOpenUpdatedGuide = readableVersionId != nil
            && readableVersionId != displayedVersionId
        let displayedStaleSource = displayedComparisonId != nil
            && selectedComparisonId != nil
            && displayedComparisonId != selectedComparisonId
        let status: Status
        switch lifecycle {
        case "queued", "generating":
            status = readableVersionId != nil ? .refreshing : .none
        case "failed":
            status = readableVersionId != nil
                ? .refreshFailed(displayedStaleSource: displayedStaleSource, error: error)
                : .failed(error: error)
        default:
            status = .none
        }
        return ReviewGuideViewerCurrentness(
            showsOpenUpdatedGuide: showsOpenUpdatedGuide,
            status: status
        )
    }
}

/// Engine-owned live supplement; the app does not interpret tracking status.
struct ReviewGuideFindings: Codable, Equatable {
    let statusText: String
    let addendumMarkdown: String

    enum CodingKeys: String, CodingKey {
        case statusText = "status_text"
        case addendumMarkdown = "addendum_markdown"
    }

    static func parse(_ payload: Any?) -> Self? {
        guard let payload, let data = try? JSONSerialization.data(withJSONObject: payload) else { return nil }
        return try? JSONDecoder().decode(Self.self, from: data)
    }
}

struct OpenMergeRevision: Codable, Equatable {
    let id: String
    let label: String
    let status: String
    let statusLabel: String

    enum CodingKeys: String, CodingKey {
        case id, label, status
        case statusLabel = "status_label"
    }

    init(id: String, label: String, status: String, statusLabel: String = "") {
        self.id = id
        self.label = label
        self.status = status
        self.statusLabel = statusLabel
    }

    var wirePayload: [String: String] { ["id": id, "label": label, "status": status, "status_label": statusLabel] }

    /// Dialog line: short id and a verb. The engine still sends the
    /// canonical status string; this is display-only.
    var confirmationLine: String { "\(label) — \(humanStatus)" }

    var humanStatus: String {
        switch status {
        case "todo": "queued"
        case "active": "running"
        case "blocked": "blocked"
        case "in_review": "in review"
        default: status.replacingOccurrences(of: "_", with: " ")
        }
    }
}
