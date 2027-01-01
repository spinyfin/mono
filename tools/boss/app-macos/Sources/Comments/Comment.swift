import Foundation

/// Mirrors the engine's `INTENT_REVISION` / `INTENT_QUESTION` constants
/// (`boss-protocol/src/types.rs`). A `revision` classification routes to the
/// revision/update-task path; `question` routes to the read-only answer
/// agent. See `tools/boss/docs/designs/comment-triggered-document-revisions.md`.
///
/// Intent is a binary choice: "this wants a doc change" vs. "this is a
/// question" — no engine behavior or UI affordance distinguishes a small
/// edit from a substantive one.
enum CommentIntent: String, CaseIterable, Equatable {
    case revision
    case question

    var displayName: String {
        switch self {
        case .revision: return "Revision"
        case .question: return "Question"
        }
    }

    var menuTitle: String {
        switch self {
        case .revision: return "Request revision"
        case .question: return "Question"
        }
    }

    var symbolName: String {
        switch self {
        case .revision: return "arrow.right.circle"
        case .question: return "questionmark.circle"
        }
    }
}

/// Mirrors the engine's full `work_comments.status` domain
/// (`boss-protocol/src/types.rs` `COMMENT_STATUS_*`):
/// `active`/`resolved`/`inRevision` drive the bucket-1&3 `[Revise]`-track chip;
/// `answering`/`answered`/`awaitingFollowup` drive the bucket-2 thread's
/// thinking indicator and follow-up composer; `orphaned` (anchor lost) and
/// `dismissed` are terminal states the sidebar surfaces distinctly. The full
/// set is mirrored so a comment loaded from the engine in any state round-trips without
/// falling through to a default.
enum CommentStatus: String, Equatable {
    case active
    case resolved
    case inRevision = "in_revision"
    /// The answer agent is running for this comment (design § "Bucket 2" —
    /// "Thinking indicator").
    case answering
    /// The answer agent posted a real reply; awaiting an operator follow-up.
    case answered
    /// The answer-agent run assigned to this comment ended without ever
    /// posting a reply. Terminal and distinct from `.answered` — the apology
    /// thread entry standing in for the missing answer must not read as a
    /// real one.
    case answerFailed = "answer_failed"
    /// An operator follow-up was posted and awaits reclassification —
    /// loops back to `.answering` (another question) or bridges to
    /// `.active` (revision).
    case awaitingFollowup = "awaiting_followup"
    /// The renderer could no longer resolve this comment's anchor against the
    /// current doc; the engine recorded the flip. Shown in the sidebar with an
    /// "anchor lost" badge and no doc highlight.
    case orphaned
    /// Reserved for a future hard-dismiss (soft-dismiss uses `.resolved`).
    case dismissed
}

/// How a comment's anchor last resolved against the doc's plain-text
/// projection — mirrors the engine's `last_resolved_with` / `CommentResolution.kind`
/// (`RESOLVED_WITH_*`). `fuzzy` drives the ⚠ sidebar glyph.
enum ResolvedWith: String, Equatable {
    case exact
    case fuzzy
    case orphan
}

/// A [W3C Web Annotation `TextQuoteSelector`][wadm], mirroring the engine's
/// `CommentAnchor` (`boss-protocol/src/types.rs:863-877`). The three fields are
/// taken from the rendered *plain-text projection* of the markdown (not the raw
/// source), because the user selects on rendered text. `prefix`/`suffix`
/// (~64 chars each) disambiguate `exact` when it recurs and let the engine's
/// fuzzy resolver re-anchor through edits that touch the surrounding text —
/// replacing the Phase-1 `occurrenceIndex` scheme.
///
/// [wadm]: https://www.w3.org/TR/annotation-model/#text-quote-selector
struct CommentAnchor: Codable, Equatable, Sendable {
    /// The verbatim selected text.
    let exact: String
    /// Up to ~64 chars of plain text immediately preceding `exact`.
    let prefix: String
    /// Up to ~64 chars of plain text immediately following `exact`.
    let suffix: String

    init(exact: String, prefix: String = "", suffix: String = "") {
        self.exact = exact
        self.prefix = prefix
        self.suffix = suffix
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        exact = try c.decode(String.self, forKey: .exact)
        // `prefix`/`suffix` carry `#[serde(default)]` on the engine side.
        prefix = try c.decodeIfPresent(String.self, forKey: .prefix) ?? ""
        suffix = try c.decodeIfPresent(String.self, forKey: .suffix) ?? ""
    }
}

/// A comment attached to a markdown viewer. Comments are engine-backed: `id` is the
/// engine's `work_comments.id` (`cmt_…`) for a persisted comment, or a `local:` sentinel for
/// an in-memory comment on an artifact-less viewer. Anchoring is W3C `{exact, prefix, suffix}`.
struct Comment: Identifiable, Equatable {
    /// Engine `work_comments.id`, or a `local:<uuid>` sentinel for the
    /// artifact-less in-memory fallback path.
    let id: String
    /// The W3C anchor the comment is attached to.
    let anchor: CommentAnchor
    /// The comment body the user typed.
    let body: String
    let author: String
    let createdAt: Date

    /// `nil` while classification is pending. Set by the engine's classifier or
    /// a manual override.
    var intent: CommentIntent? = nil
    /// `true` once the operator has manually reclassified this comment via the
    /// badge's override control, mirroring the engine's `intent_overridden_by`.
    var intentOverriddenByUser: Bool = false
    /// Terminal classifier failure reason when `intent` could not be inferred.
    var intentClassificationError: String? = nil

    /// Mirrors `work_comments.status`. Defaults to `active`.
    var status: CommentStatus = .active
    /// Mirrors `work_comments.revise_task_id`.
    var reviseTaskId: String? = nil
    /// Mirrors `work_comments.status_actor`.
    var statusActor: String? = nil
    /// Mirrors `work_comments.reopened_at`: stamped by the engine when a
    /// claimed comment's task is abandoned and it's put back on the
    /// `[Revise]` banner. Drives the `Reopened` chip — see
    /// `revisionChipState`.
    var reopenedAt: String? = nil
    /// Mirrors `work_comments.revise_failed_at`.
    var reviseFailedAt: String? = nil
    /// Mirrors `work_comments.revise_error`: why a revision could not be created.
    var reviseError: String? = nil
    /// Mirrors `work_comments.revise_needs_attention`: pre-existing stuck
    /// revision comment surfaced without auto-starting an old revision.
    var reviseNeedsAttention: Bool = false
    /// How this comment's anchor last resolved on load (drives the ⚠/anchor-lost
    /// sidebar glyphs). `nil` until a `comments_resolve` round-trip lands.
    var lastResolvedWith: ResolvedWith? = nil
    /// Engine-authored answer/follow-up entries, oldest first. `Comment.from`
    /// filters out any retired `nudge` entry before it reaches this array.
    var threadEntries: [CommentThreadEntry] = []
    /// Mirrors `CommentWithThread.answer_agent_running` — whether an
    /// answer-agent run is actually in flight for this comment. Only
    /// meaningful while `status == .answering`; drives the sidebar's
    /// thinking indicator without trusting a possibly-stale status alone.
    /// Defaults to `true` for the artifact-less fallback, which has no such
    /// signal from the engine and relies on `status` alone.
    var answerAgentRunning: Bool = true
    /// Mirrors `CommentWithThread.answer_agent_failed` — the comment's
    /// latest answer-agent run ended `failed` (including a spawn that never
    /// made it to `running`, e.g. an unresolvable doc-owner repo). Drives
    /// the sidebar's failure state so a stuck spawn doesn't read as an
    /// indefinite "thinking" indicator.
    var answerAgentFailed: Bool = false

    // Persistence provenance carried so the layer can issue mutations without a
    // separate lookup. Empty on the artifact-less in-memory path.
    var artifactKind: String = ""
    var artifactId: String = ""
    var docVersion: String = ""
    var guideContext: GuideCommentContext? = nil
    /// Display-only anchor; the authored quote remains immutable.
    var resolvedAnchor: CommentAnchor? = nil
    var displayAnchor: CommentAnchor { resolvedAnchor ?? anchor }

    /// The selected text this comment is anchored to. Alias for `anchor.exact`,
    /// kept so the sidebar snippet and tests read naturally.
    var quotedText: String { anchor.exact }

    /// `true` when the engine could not re-anchor this comment on the current
    /// doc — either an explicit `orphaned` status or an `orphan` resolution.
    var isOrphaned: Bool {
        status == .orphaned || lastResolvedWith == .orphan
    }

    /// `true` when the anchor re-attached only via fuzzy match — the ⚠ glyph.
    var isFuzzyAnchored: Bool { lastResolvedWith == .fuzzy }

    /// Whether this comment should paint a highlight in the doc: it must have
    /// text to anchor to and be in a live, resolvable state (orphaned / resolved
    /// / dismissed comments carry no doc highlight).
    var isHighlightable: Bool {
        !anchor.exact.isEmpty && !isOrphaned && status != .resolved && status != .dismissed
    }

    /// The `[Revise]`-track chip state, derived from `status` /
    /// `reviseTaskId` / `reopenedAt` — mirrors the engine's comment state
    /// machine (design § "Comment/thread state machine"). `nil` when the
    /// comment isn't on the revision track at all, or when an unclaimed
    /// `revision`-classified comment is rendered by `IntentBadge`'s own
    /// status label (`"Waiting for Revise"`, `"Needs attention"`,
    /// `"Revision failed"`, `"Queued for Revise PR"`, or `"Starting revision…"`
    /// while a dispatch is in flight).
    var revisionChipState: RevisionChipState? {
        switch status {
        case .inRevision:
            guard let taskId = reviseTaskId else { return nil }
            return .inRevision(taskId: taskId)
        case .resolved:
            guard let taskId = reviseTaskId else { return nil }
            return .resolved(taskId: taskId)
        case .active, .orphaned:
            return reopenedAt != nil ? .reopened : nil
        case .answering, .answered, .answerFailed, .awaitingFollowup, .dismissed:
            return nil
        }
    }

    /// Non-nil explanation when this comment asked for a revision and none was
    /// created (either a creation failure or a pre-existing stuck comment).
    var revisionFailureReason: String? {
        guard intent == .revision, reviseTaskId == nil,
              status != .resolved, status != .dismissed else { return nil }
        if let reviseError, !reviseError.isEmpty {
            return reviseError
        }
        if reviseNeedsAttention {
            return "No revision was created for this comment. Retry to start one."
        }
        return nil
    }
}

// MARK: - Wire → UI mapping

extension Comment {
    /// Build a UI `Comment` from an engine `WorkComment`, its thread entries,
    /// and (optionally) the anchor resolution from `comments_resolve`.
    static func from(
        _ wc: WorkComment,
        threadEntries: [WireCommentThreadEntry] = [],
        answerAgentRunning: Bool = true,
        answerAgentFailed: Bool = false,
        resolution: CommentResolution? = nil
    ) -> Comment {
        var c = Comment(
            id: wc.id,
            anchor: wc.anchor,
            body: wc.body,
            author: wc.author,
            createdAt: parseWireTimestamp(wc.createdAt)
        )
        c.intent = wc.intent.flatMap(CommentIntent.init(rawValue:))
        c.intentOverriddenByUser = wc.intentOverriddenBy != nil
        c.intentClassificationError = wc.intentClassificationError
        c.status = CommentStatus(rawValue: wc.status) ?? .active
        c.reviseTaskId = wc.reviseTaskId
        c.statusActor = wc.statusActor
        c.reopenedAt = wc.reopenedAt
        c.reviseFailedAt = wc.reviseFailedAt
        c.reviseError = wc.reviseError
        c.reviseNeedsAttention = wc.reviseNeedsAttention
        // Prefer the fresh resolution kind when present, else the persisted
        // `last_resolved_with` the engine echoes on the row.
        c.lastResolvedWith =
            resolution.map { ResolvedWith(rawValue: $0.kind) ?? .exact }
            ?? wc.lastResolvedWith.flatMap(ResolvedWith.init(rawValue:))
        // A pre-existing thread may carry a retired `nudge` entry (the
        // engine no longer writes them, and `list_comment_thread_entries`
        // already excludes them, but this filters defensively on the wire
        // value itself); an unrecognized future kind is deliberately left to
        // reach `CommentThreadEntry.from`'s `.answer` fallback rather than
        // being dropped here.
        c.threadEntries = threadEntries
            .filter { $0.entryKind != retiredNudgeEntryKindWireValue }
            .map(CommentThreadEntry.from)
        c.answerAgentRunning = answerAgentRunning
        c.answerAgentFailed = answerAgentFailed
        c.artifactKind = wc.artifactKind
        c.artifactId = wc.artifactId
        c.docVersion = wc.docVersion
        c.guideContext = wc.guideContext
        return c
    }

    /// Sentinel returned by `parseWireTimestamp` when a value matches neither
    /// the epoch nor ISO-8601 shape. Never a valid `created_at`: real values
    /// are current UTC instants, orders of magnitude after `distantPast`. Lets
    /// call sites (e.g. `CommentAgeChip`) detect "unparseable" and render
    /// nothing rather than a confidently wrong "now".
    static let unparseableTimestampSentinel = Date.distantPast

    /// Lenient parse of an engine `created_at` timestamp; falls back to
    /// `unparseableTimestampSentinel` so a malformed value never drops the
    /// comment but is still distinguishable from a real timestamp. Shared
    /// with [`CommentThreadEntry.from`].
    static func parseWireTimestamp(_ s: String) -> Date {
        FriendlyDate.parse(s) ?? unparseableTimestampSentinel
    }
}

/// The `[Revise]`-track chip states 2f renders, per the design's
/// comment/thread state machine. A `revision`-classified comment that has
/// never been claimed renders no chip at all — the intent badge already
/// says "Revision", and the sidebar's `[Revise]` button is always visible
/// when there's something to revise, so a chip announcing the same fact
/// would be redundant.
enum RevisionChipState: Equatable {
    case inRevision(taskId: String)
    case resolved(taskId: String)
    /// The claiming task was abandoned; the comment is back on the banner.
    case reopened
}

/// Client mirror of the engine's `CommentsBannerState`
/// (`boss-protocol/src/types.rs`) — a read-only summary driving the
/// `[Revise]` banner. Decoded directly from the flattened `comments_banner_state`
/// reply (`{artifact_kind, artifact_id, revisable, unresolved_count,
/// in_revision_count, doc_kind}`); `doc_kind` isn't rendered client-side so it's
/// omitted here rather than decoded and discarded.
struct CommentsBannerState: Codable, Equatable {
    let revisable: Bool
    let unresolvedCount: Int
    let inRevisionCount: Int
    let prClosed: Bool
    let autoReviseEnabled: Bool

    enum CodingKeys: String, CodingKey {
        case revisable
        case unresolvedCount = "unresolved_count"
        case inRevisionCount = "in_revision_count"
        case prClosed = "pr_closed"
        case autoReviseEnabled = "auto_revise_enabled"
    }

    init(
        revisable: Bool,
        unresolvedCount: Int,
        inRevisionCount: Int,
        prClosed: Bool = false,
        autoReviseEnabled: Bool = true
    ) {
        self.revisable = revisable
        self.unresolvedCount = unresolvedCount
        self.inRevisionCount = inRevisionCount
        self.prClosed = prClosed
        self.autoReviseEnabled = autoReviseEnabled
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        revisable = try c.decode(Bool.self, forKey: .revisable)
        unresolvedCount = try c.decode(Int.self, forKey: .unresolvedCount)
        inRevisionCount = try c.decode(Int.self, forKey: .inRevisionCount)
        prClosed = try c.decodeIfPresent(Bool.self, forKey: .prClosed) ?? false
        autoReviseEnabled = try c.decodeIfPresent(Bool.self, forKey: .autoReviseEnabled) ?? true
    }
}
