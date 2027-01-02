import CryptoKit
import Foundation
import Textual

/// These types and helpers adapt the macOS comment viewer to the engine comments RPCs.
/// Codable mirrors follow `boss-protocol`'s `types.rs` and `wire.rs`.
///
/// The engine serialises every field under its verbatim `snake_case` Rust name
/// with no container `rename_all`, so these `CodingKeys` map 1:1. Every engine
/// `Option<T>` field is `skip_serializing_if = "Option::is_none"`, i.e. the key
/// is *absent* (never `null`) when unset — so all optionals decode with
/// `decodeIfPresent`. `plain_text_projection_version` defaults to `0` and
/// `status` defaults to `"active"` on the wire.

// MARK: - Constants (mirror the engine string constants)

/// `work_comments.status` values (`COMMENT_STATUS_*`, types.rs:892-923).
enum WireCommentStatus {
    static let active = "active"
    static let resolved = "resolved"
    static let orphaned = "orphaned"
    static let dismissed = "dismissed"
    static let inRevision = "in_revision"
    static let answering = "answering"
    static let answered = "answered"
    static let answerFailed = "answer_failed"
    static let awaitingFollowup = "awaiting_followup"
}

/// `CommentResolution.kind` / `work_comments.last_resolved_with` values
/// (`RESOLVED_WITH_*`, types.rs:927-929). `fuzzy` drives the ⚠ sidebar glyph.
enum WireResolvedWith {
    static let exact = "exact"
    static let fuzzy = "fuzzy"
    static let orphan = "orphan"
}

/// Artifact-kind discriminator (`work_comments.artifact_kind`).
enum WireArtifactKind {
    static let workItem = "work_item"
    static let prDoc = "pr_doc"
    static let reviewGuide = "pr_review_guide"
}

// MARK: - CommentResolution (types.rs:948-961)

/// The outcome of resolving one comment's anchor against a doc's current
/// plain-text projection. `start`/`length` are Unicode-scalar character offsets
/// of the `exact` span; both `nil` for an orphan. `score` is the fuzzy match
/// score (only set for `fuzzy`).
struct CommentResolution: Codable, Equatable, Sendable {
    /// `exact` | `fuzzy` | `orphan`.
    let kind: String
    let length: Int?
    let score: Double?
    let start: Int?

    var isFuzzy: Bool { kind == WireResolvedWith.fuzzy }
    var isOrphan: Bool { kind == WireResolvedWith.orphan }
}

// MARK: - WorkComment (types.rs:3398-3479)

/// The `work_comments` row. Anchor is embedded inline as a nested object.
struct GuideCommentContext: Codable, Equatable, Sendable {
    let versionId: String
    let comparisonId: String
    let packetHash: String
    let baseSha: String
    let mergeBaseSha: String
    let headSha: String

    enum CodingKeys: String, CodingKey {
        case versionId = "version_id", comparisonId = "comparison_id", packetHash = "packet_hash"
        case baseSha = "base_sha", mergeBaseSha = "merge_base_sha", headSha = "head_sha"
    }
}

struct WorkComment: Codable, Equatable, Sendable {
    let guideContext: GuideCommentContext?
    let id: String
    let artifactId: String
    let anchor: CommentAnchor
    let artifactKind: String
    let author: String
    let body: String
    let createdAt: String
    let docVersion: String
    let plainTextProjectionVersion: Int
    let status: String
    let updatedAt: String
    let dismissedAt: String?
    let lastResolvedWith: String?
    let statusActor: String?
    let intent: String?
    let intentConfidence: Double?
    let intentClassifiedAt: String?
    let intentOverriddenBy: String?
    let reviseTaskId: String?
    let intentClassificationFailedAt: String?
    let intentClassificationError: String?
    let reopenedAt: String?
    let reviseFailedAt: String?
    let reviseError: String?
    let reviseNeedsAttention: Bool

    enum CodingKeys: String, CodingKey {
        case guideContext = "guide_context"
        case id
        case artifactId = "artifact_id"
        case anchor
        case artifactKind = "artifact_kind"
        case author
        case body
        case createdAt = "created_at"
        case docVersion = "doc_version"
        case plainTextProjectionVersion = "plain_text_projection_version"
        case status
        case updatedAt = "updated_at"
        case dismissedAt = "dismissed_at"
        case lastResolvedWith = "last_resolved_with"
        case statusActor = "status_actor"
        case intent
        case intentConfidence = "intent_confidence"
        case intentClassifiedAt = "intent_classified_at"
        case intentOverriddenBy = "intent_overridden_by"
        case reviseTaskId = "revise_task_id"
        case intentClassificationFailedAt = "intent_classification_failed_at"
        case intentClassificationError = "intent_classification_error"
        case reopenedAt = "reopened_at"
        case reviseFailedAt = "revise_failed_at"
        case reviseError = "revise_error"
        case reviseNeedsAttention = "revise_needs_attention"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        guideContext = try c.decodeIfPresent(GuideCommentContext.self, forKey: .guideContext)
        id = try c.decode(String.self, forKey: .id)
        artifactId = try c.decode(String.self, forKey: .artifactId)
        anchor = try c.decode(CommentAnchor.self, forKey: .anchor)
        artifactKind = try c.decode(String.self, forKey: .artifactKind)
        author = try c.decode(String.self, forKey: .author)
        body = try c.decode(String.self, forKey: .body)
        createdAt = try c.decode(String.self, forKey: .createdAt)
        docVersion = try c.decode(String.self, forKey: .docVersion)
        // Defaults mirror the engine's `#[serde(default …)]` on these fields.
        plainTextProjectionVersion =
            try c.decodeIfPresent(Int.self, forKey: .plainTextProjectionVersion) ?? 0
        status = try c.decodeIfPresent(String.self, forKey: .status) ?? WireCommentStatus.active
        updatedAt = try c.decode(String.self, forKey: .updatedAt)
        dismissedAt = try c.decodeIfPresent(String.self, forKey: .dismissedAt)
        lastResolvedWith = try c.decodeIfPresent(String.self, forKey: .lastResolvedWith)
        statusActor = try c.decodeIfPresent(String.self, forKey: .statusActor)
        intent = try c.decodeIfPresent(String.self, forKey: .intent)
        intentConfidence = try c.decodeIfPresent(Double.self, forKey: .intentConfidence)
        intentClassifiedAt = try c.decodeIfPresent(String.self, forKey: .intentClassifiedAt)
        intentOverriddenBy = try c.decodeIfPresent(String.self, forKey: .intentOverriddenBy)
        reviseTaskId = try c.decodeIfPresent(String.self, forKey: .reviseTaskId)
        intentClassificationFailedAt = try c.decodeIfPresent(String.self, forKey: .intentClassificationFailedAt)
        intentClassificationError = try c.decodeIfPresent(String.self, forKey: .intentClassificationError)
        reopenedAt = try c.decodeIfPresent(String.self, forKey: .reopenedAt)
        reviseFailedAt = try c.decodeIfPresent(String.self, forKey: .reviseFailedAt)
        reviseError = try c.decodeIfPresent(String.self, forKey: .reviseError)
        reviseNeedsAttention = try c.decodeIfPresent(Bool.self, forKey: .reviseNeedsAttention) ?? false
    }

    /// Memberwise-style init for tests (the decoder is the production path).
    init(
        id: String,
        artifactId: String,
        anchor: CommentAnchor,
        artifactKind: String,
        author: String,
        body: String,
        createdAt: String,
        docVersion: String = "",
        plainTextProjectionVersion: Int = 0,
        status: String = WireCommentStatus.active,
        updatedAt: String = "",
        dismissedAt: String? = nil,
        lastResolvedWith: String? = nil,
        statusActor: String? = nil,
        intent: String? = nil,
        intentConfidence: Double? = nil,
        intentClassifiedAt: String? = nil,
        intentOverriddenBy: String? = nil,
        reviseTaskId: String? = nil,
        intentClassificationFailedAt: String? = nil,
        intentClassificationError: String? = nil,
        reopenedAt: String? = nil,
        reviseFailedAt: String? = nil,
        reviseError: String? = nil,
        reviseNeedsAttention: Bool = false,
        guideContext: GuideCommentContext? = nil
    ) {
        self.guideContext = guideContext
        self.id = id
        self.artifactId = artifactId
        self.anchor = anchor
        self.artifactKind = artifactKind
        self.author = author
        self.body = body
        self.createdAt = createdAt
        self.docVersion = docVersion
        self.plainTextProjectionVersion = plainTextProjectionVersion
        self.status = status
        self.updatedAt = updatedAt
        self.dismissedAt = dismissedAt
        self.lastResolvedWith = lastResolvedWith
        self.statusActor = statusActor
        self.intent = intent
        self.intentConfidence = intentConfidence
        self.intentClassifiedAt = intentClassifiedAt
        self.intentOverriddenBy = intentOverriddenBy
        self.reviseTaskId = reviseTaskId
        self.intentClassificationFailedAt = intentClassificationFailedAt
        self.intentClassificationError = intentClassificationError
        self.reopenedAt = reopenedAt
        self.reviseFailedAt = reviseFailedAt
        self.reviseError = reviseError
        self.reviseNeedsAttention = reviseNeedsAttention
    }
}

// MARK: - Wire thread entry (types.rs:2204-2222)

/// The `comment_thread_entries` row as it arrives on the wire. Mapped into the
/// UI-facing [`CommentThreadEntry`] (which keys on a `String` for `Identifiable`).
struct WireCommentThreadEntry: Codable, Equatable, Sendable {
    let id: String
    let commentId: String
    let entryKind: String
    let author: String
    let body: String
    let reviseTaskId: String?
    let answerAgentRunId: String?
    var proposedEdit: AnswerProposedEdit? = nil
    let createdAt: String

    enum CodingKeys: String, CodingKey {
        case id
        case commentId = "comment_id"
        case entryKind = "entry_kind"
        case author
        case body
        case reviseTaskId = "revise_task_id"
        case answerAgentRunId = "answer_agent_run_id"
        case proposedEdit = "proposed_edit"
        case createdAt = "created_at"
    }
}

// MARK: - CommentWithThread (types.rs:2535-2544) — the comments_list element

struct CommentWithThread: Codable, Equatable, Sendable {
    let comment: WorkComment
    let threadEntries: [WireCommentThreadEntry]
    let answerAgentRunning: Bool
    let answerAgentFailed: Bool

    enum CodingKeys: String, CodingKey {
        case comment
        case threadEntries = "thread_entries"
        case answerAgentRunning = "answer_agent_running"
        case answerAgentFailed = "answer_agent_failed"
    }
}

// MARK: - ResolvedComment (types.rs:2526-2530) — the comments_resolve element

struct ResolvedComment: Codable, Equatable, Sendable {
    let comment: WorkComment
    let resolution: CommentResolution
}

// MARK: - ReviseDocOutcome (types.rs ~2761) — the comments_revise_doc_result reply

/// Outcome of `CommentsReviseDoc`. The engine tags this
/// `#[serde(tag = "type", rename_all = "snake_case")]`, an internally-tagged
/// union `Decodable` can't synthesize for an enum with associated values —
/// hence the manual `init(from:)` below.
enum ReviseDocOutcome: Equatable, Sendable {
    /// A revision (open PR) or chore (merged/closed/no-PR) was created and
    /// the addressed comments were flipped to `in_revision`.
    ///
    /// `excludedCommentIds` are comments the sidebar badges
    /// `revision` that the batch did NOT address because
    /// their `status` disqualified them. The badge renders `intent` alone, so
    /// without surfacing these the operator sees an unqualified success for a
    /// batch that dropped comments they can see marked as revisable.
    case created(taskId: String, taskKind: String, addressedCommentIds: [String], excludedCommentIds: [String], prUrl: String?)
    /// No `active` comment on the artifact carries a `revision`
    /// intent — idempotent no-op.
    case noUnresolvedComments
    /// A prior `CommentsReviseDoc` call already claimed every candidate comment.
    case alreadyInFlight(taskId: String)
    /// `resolve_doc_owner` found no design/investigation-owned task for this
    /// artifact — not eligible for routing at all.
    case notApplicable(reason: String)
    /// Guide feedback whose canonical PR is merged, closed, or missing.
    case prClosed(reason: String)
}

extension ReviseDocOutcome: Decodable {
    private enum CodingKeys: String, CodingKey {
        case type
        case taskId = "task_id"
        case taskKind = "task_kind"
        case addressedCommentIds = "addressed_comment_ids"
        case excludedCommentIds = "excluded_comment_ids"
        case prUrl = "pr_url"
        case reason
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        switch try c.decode(String.self, forKey: .type) {
        case "created":
            self = .created(
                taskId: try c.decode(String.self, forKey: .taskId),
                taskKind: try c.decode(String.self, forKey: .taskKind),
                addressedCommentIds: try c.decode([String].self, forKey: .addressedCommentIds),
                // The engine omits the key entirely when nothing was excluded
                // (`skip_serializing_if = "Vec::is_empty"`), which is the
                // common case.
                excludedCommentIds: try c.decodeIfPresent([String].self, forKey: .excludedCommentIds) ?? [],
                prUrl: try c.decodeIfPresent(String.self, forKey: .prUrl)
            )
        case "no_unresolved_comments":
            self = .noUnresolvedComments
        case "already_in_flight":
            self = .alreadyInFlight(taskId: try c.decode(String.self, forKey: .taskId))
        case "not_applicable":
            self = .notApplicable(reason: try c.decode(String.self, forKey: .reason))
        case "pr_closed":
            self = .prClosed(reason: try c.decode(String.self, forKey: .reason))
        case let other:
            throw DecodingError.dataCorruptedError(
                forKey: .type, in: c, debugDescription: "unknown ReviseDocOutcome type: \(other)")
        }
    }
}

// MARK: - Plain-text projection + doc version

/// The renderer's plain-text projection of a markdown source, and the opaque
/// digest the engine stores as `doc_version`. Both the anchor-capture path and
/// the resolve-on-load path must compute the projection *identically* to what
/// [`HighlightingMarkdownParser`] paints against, so they share this helper —
/// it flattens the exact same Textual parse (`String(attributedString.characters)`)
/// the parser uses at `CommentHighlightingParser.swift:54-55`.
enum CommentProjection {
    /// Bump this whenever the projection algorithm changes so the engine can
    /// re-anchor everything once on a renderer upgrade (design § "Risks":
    /// "projection algorithm version"). Sent as `plain_text_projection_version`.
    static let version = 2

    /// The parse whose characters are the projection. Checklist markers are
    /// drawn as boxes, so they are not part of it.
    @MainActor
    static func parsed(for source: String, baseURL: URL? = nil) throws -> AttributedString {
        let parsed = try AttributedStringMarkdownParser(
            baseURL: baseURL, options: .init(appliesSourcePositionAttributes: true)
        ).attributedString(for: source)
        return MarkdownTaskItems.annotate(parsed, source: source)
    }

    /// Flatten `source` to the rendered plain text the user selects on. Falls
    /// back to the raw source if the Textual parse throws (degenerate but never
    /// crashes the viewer).
    @MainActor
    static func plainText(for source: String, baseURL: URL? = nil) -> String {
        if let attributed = try? parsed(for: source, baseURL: baseURL) {
            return String(attributed.characters)
        }
        return source
    }

    /// SHA-256 of the plain-text projection, hex-encoded and `sha256:`-prefixed.
    /// The engine treats this as opaque and only compares for equality.
    static func docVersion(forPlainText plainText: String) -> String {
        let digest = SHA256.hash(data: Data(plainText.utf8))
        let hex = digest.map { String(format: "%02x", $0) }.joined()
        return "sha256:\(hex)"
    }
}
