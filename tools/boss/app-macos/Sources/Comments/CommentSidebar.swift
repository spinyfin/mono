import SwiftUI
import Textual

/// Fixed-width (280 pt) right-side panel listing the comments for the
/// currently open markdown doc (engine-backed and persisted when the doc has
/// an artifact identity, otherwise in-memory). Appears whenever the layer is
/// engine-backed, or once at least one comment exists. Clicking a row jumps
/// to its anchored text (flashes the highlighted span orange for ~900 ms).
/// Dismiss button is at the top-right of each card.
struct CommentSidebar: View {
    @Environment(\.commentsReadOnly) private var readOnly
    @ObservedObject var layer: CommentLayer
    /// Collapses the sidebar back to the rail. `nil` hides the collapse control
    /// (e.g. hosting tests that render the sidebar in isolation).
    var onCollapse: (() -> Void)? = nil

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            if layer.bannerState.revisable || layer.bannerState.inRevisionCount > 0 {
                ReviseBanner(layer: layer)
                Divider()
            }
            if let message = layer.reviseDocMessage {
                Text(message)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 6)
                Divider()
            }
            if layer.comments.isEmpty {
                Spacer()
                Text("No comments yet.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                Spacer()
            } else {
                ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(layer.currentVersionComments) { comment in
                            CommentRow(comment: comment, layer: layer)
                            Divider()
                        }
                        if !layer.otherVersionComments.isEmpty {
                            Text("Feedback on other guide versions (\(layer.otherVersionComments.count))")
                                .font(.caption.weight(.semibold))
                                .padding(12)
                            ForEach(layer.otherVersionComments) { comment in
                                CommentRow(comment: comment, layer: layer)
                                if let context = comment.guideContext {
                                    Text("Original revision: \(context.headSha.prefix(12))")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                    Button("Open original guide") { layer.jumpTo(comment) }
                                        .controlSize(.small)
                                        .padding(.bottom, 8)
                                }
                                Divider()
                            }
                        }
                    }
                }
            }
            if layer.bannerState.prClosed {
                Text("This PR can no longer be revised.")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .padding(12)
            }
            addCommentRow
        }
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("Comments")
                    .font(.callout.weight(.semibold))
                Spacer()
                Text("\(layer.currentVersionComments.count)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
                if let onCollapse {
                    Button(action: onCollapse) {
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                    }
                    .buttonStyle(.plain)
                    .help("Collapse comments")
                    .accessibilityIdentifier("comment-sidebar-collapse")
                }
            }
            // Soft-dismiss "show resolved" toggle. Only meaningful on an engine-backed viewer,
            // where resolved comments are retained.
            if layer.isEngineBacked {
                Toggle("Show resolved", isOn: $layer.showResolved)
                    .toggleStyle(.checkbox)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("comment-show-resolved")
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
    }

    private var addCommentRow: some View {
        VStack(alignment: .leading, spacing: 8) {
            Button {
                layer.requestNewComment()
            } label: {
                Label("Add Comment", systemImage: "plus.bubble")
                    .font(.callout)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .accessibilityIdentifier("comment-sidebar-add")
            if layer.guideDraft != nil {
                Button("Resume draft") { layer.resumeGuideDraft() }
                    .font(.callout)
            }
        }
        .buttonStyle(.borderless)
        .disabled(readOnly)
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }
}

/// The `[Revise]` banner: `"{n} unresolved comment(s). [Revise]"`, plus an
/// `in_revision` count when a batch is already in flight. Shown whenever
/// there's something to revise or something already revising — design §
/// "Buckets 1 & 3 — unified" / "2d. Banner state on the comment read path".
private struct ReviseBanner: View {
    @Environment(\.commentsReadOnly) private var readOnly
    @ObservedObject var layer: CommentLayer

    var body: some View {
        let state = layer.bannerState
        VStack(alignment: .leading, spacing: 4) {
            if state.revisable {
                HStack(spacing: 8) {
                    Text(unresolvedText(state.unresolvedCount))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button(layer.guideVersionId == nil ? "Revise" : "Revise PR") {
                        layer.reviseDoc()
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(readOnly)
                    .accessibilityIdentifier("comment-revise")
                    .help(layer.guideVersionId == nil
                          ? "Address these comments on the document"
                          : "Changes the PR implementation and tests")
                }
            }
            if state.inRevisionCount > 0 {
                Label(inRevisionText(state.inRevisionCount), systemImage: "arrow.triangle.2.circlepath")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }

    private func unresolvedText(_ count: Int) -> String {
        count == 1 ? "1 unresolved comment." : "\(count) unresolved comments."
    }

    private func inRevisionText(_ count: Int) -> String {
        count == 1 ? "1 comment in revision" : "\(count) comments in revision"
    }
}

/// The `[Revise]`-track state chip on a single comment row — the "current
/// state" counterpart to the thread entries' "conversational trace of why"
/// (design § "Reply/link mechanics").
private struct RevisionChip: View {
    let state: RevisionChipState

    var body: some View {
        Label(text, systemImage: symbolName)
            .font(.caption2)
            .foregroundStyle(color)
            .help(help)
    }

    private var text: String {
        switch state {
        case .inRevision: return "In revision"
        case .resolved: return "Resolved"
        case .reopened: return "Reopened"
        }
    }

    private var symbolName: String {
        switch state {
        case .inRevision: return "arrow.triangle.2.circlepath"
        case .resolved: return "checkmark.circle"
        case .reopened: return "arrow.uturn.backward.circle"
        }
    }

    private var color: Color {
        switch state {
        case .inRevision: return .blue
        case .resolved: return .green
        case .reopened: return .red
        }
    }

    private var help: String {
        switch state {
        case .inRevision(let taskId):
            return "Addressed by \(taskId)"
        case .resolved(let taskId):
            return "Resolved by \(taskId)"
        case .reopened:
            return "The task addressing this comment was abandoned — back on the [Revise] banner"
        }
    }
}

/// Renders a comment's `comment_thread_entries` inline, oldest first.
/// `answer` (bucket 2, engine-authored) gets a neutral background;
/// `operator_followup` gets an accent tint so the back-and-forth of a
/// bucket-2 conversation reads like a thread rather than a flat list. A
/// retired `nudge` entry (bucket 1&3, pre-existing threads only — the intent
/// badge already surfaces the same classification) never reaches this view:
/// `Comment.from` filters it out on load.
private struct ThreadEntriesView: View {
    let entries: [CommentThreadEntry]
    @ObservedObject var layer: CommentLayer

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(entries) { entry in
                HStack(alignment: .top, spacing: 4) {
                    Image(systemName: symbolName(for: entry.entryKind))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                    StructuredText(markdown: entry.body)
                        .bossMarkdown()
                        // Scale the shared 17pt-body-relative theme down to
                        // match this view's previous `.caption` (12pt) size.
                        .textual.fontScale(12.0 / 17.0)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    RoundedRectangle(cornerRadius: 4)
                        .fill(backgroundColor(for: entry.entryKind))
                )
                if let proposal = entry.proposedEdit {
                    ProposedEditCard(entryID: entry.id, edit: proposal, layer: layer)
                }
            }
        }
    }

    private func symbolName(for kind: ThreadEntryKind) -> String {
        switch kind {
        case .answer: return "text.bubble"
        case .operatorFollowup: return "arrowshape.turn.up.left"
        }
    }

    private func backgroundColor(for kind: ThreadEntryKind) -> Color {
        switch kind {
        case .answer: return Color.secondary.opacity(0.08)
        case .operatorFollowup: return Color.accentColor.opacity(0.1)
        }
    }
}

/// An answer in progress; shares the runtime animation and visibility policy.
struct ThinkingIndicatorView: View {
    @Environment(\.compositorPolicy) private var policy
    @Environment(\.compositorSurfaceVisible) private var visible
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.compositorReduceMotion) private var inheritedReduceMotion

    var body: some View {
        if policy.animates(visible: visible, reduceMotion: reduceMotion || inheritedReduceMotion) {
            LegacyThinkingIndicator()
        } else {
            Self.label
        }
    }

    static var label: some View {
        Label("Thinking…", systemImage: "ellipsis.bubble")
        .font(.caption2)
        .foregroundStyle(.secondary)
    }
}

/// Removed from the graph when hidden, static, or Reduce Motion is selected.
private struct LegacyThinkingIndicator: View {
    @State private var isPulsing = false

    var body: some View {
        ThinkingIndicatorView.label
            .opacity(isPulsing ? 0.35 : 1)
            .onAppear {
                withAnimation(.easeInOut(duration: 0.8).repeatForever(autoreverses: true)) {
                    isPulsing = true
                }
            }
    }
}

/// Shown when a comment's bucket-2 answer-agent spawn never made it to
/// `running` (or the run itself errored out) — `comment.answerAgentFailed`.
/// Distinguishes a genuine terminal failure from [`ThinkingIndicatorView`]'s
/// still-in-flight pulse, so a spawn skip (e.g. an unresolvable doc-owner
/// repo) reads as "this stopped" rather than an indicator that silently
/// runs forever with nothing behind it.
private struct AnswerFailedIndicatorView: View {
    var body: some View {
        Label("Couldn't answer", systemImage: "exclamationmark.bubble")
            .font(.caption2)
            .foregroundStyle(.orange)
            .help("The answer agent failed to start or run for this comment. Edit the comment or retry later.")
    }
}

/// The reply box under an `answered` bucket-2 thread — the UI half of the
/// engine's `CommentsPostFollowup` RPC (design § "Follow-up loop").
private struct FollowupComposer: View {
    @Environment(\.commentsReadOnly) private var readOnly
    let comment: Comment
    @ObservedObject var layer: CommentLayer
    @State private var text: String = ""

    var body: some View {
        HStack(spacing: 6) {
            TextField("Reply…", text: $text)
                .textFieldStyle(.roundedBorder)
                .font(.caption)
                .onSubmit(send)
                .accessibilityIdentifier("comment-reply")
            Button(action: send) {
                Image(systemName: "arrow.up.circle.fill")
            }
            .buttonStyle(.plain)
            .disabled(readOnly || text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        }
        .disabled(readOnly)
    }

    private func send() {
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        if layer.postFollowup(body: text, for: comment) { text = "" }
    }
}

/// Shown while a posted follow-up awaits the engine's async reclassifier
/// (design § "Follow-up loop"): the outcome — loop back into bucket 2
/// (`.answering`) or bridge onto the bucket-1&3 track (`.active`) — arrives
/// on the artifact's comment-topic push and reloads the layer; there is no
/// operator action here.
private struct FollowupClassifyingIndicator: View {
    var body: some View {
        Label("Reclassifying…", systemImage: "ellipsis.circle")
            .font(.caption2)
            .foregroundStyle(.tertiary)
    }
}

/// Classification and revision-status badge for a single comment.
///
/// Never renders `"Revision"` as though a revision had been accepted when none
/// exists: comments on the revision track show `"In revision"` / `"Resolved"`
/// once claimed, `"Needs attention"` / `"Revision failed"` / `"Revision reopened"`
/// when no revision exists, `"Queued for Revise PR"` on review guides, or
/// `"Starting revision…"` while dispatch is in flight.
private struct IntentBadge: View {
    @Environment(\.commentsReadOnly) private var readOnly
    let comment: Comment
    @ObservedObject var layer: CommentLayer

    var body: some View {
        Menu {
            ForEach(CommentIntent.allCases, id: \.self) { intent in
                Button {
                    layer.setIntent(intent, for: comment)
                } label: {
                    if comment.intent == intent {
                        Label(intent.menuTitle, systemImage: "checkmark")
                    } else {
                        Text(intent.menuTitle)
                    }
                }
            }
        } label: {
            badgeLabel
        }
        .menuStyle(.borderlessButton)
        .fixedSize()
        .disabled(readOnly)
        .accessibilityIdentifier("comment-intent")
        .help(helpText)
    }

    @ViewBuilder
    private var badgeLabel: some View {
        if let pending = layer.pendingIntent(for: comment) {
            switch pending {
            case .revision:
                Label("Starting revision…", systemImage: "ellipsis.circle")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            case .question:
                Label("Question…", systemImage: "questionmark.circle")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            }
        } else if layer.isRetryingRevision(for: comment) {
            Label("Retrying revision…", systemImage: "arrow.clockwise")
                .font(.caption2)
                .foregroundStyle(.tertiary)
        } else if let intent = comment.intent {
            switch intent {
            case .revision:
                revisionStateLabel
            case .question:
                Label(intent.displayName, systemImage: intent.symbolName)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
        } else if comment.intentClassificationError != nil {
            Label("Classification failed", systemImage: "exclamationmark.triangle.fill")
                .font(.caption2)
                .foregroundStyle(.orange)
        } else {
            Label("classifying…", systemImage: "ellipsis.circle")
                .font(.caption2)
                .foregroundStyle(.tertiary)
        }
    }

    @ViewBuilder
    private var revisionStateLabel: some View {
        if comment.status == .inRevision, comment.reviseTaskId != nil {
            Label("In revision", systemImage: "arrow.triangle.2.circlepath")
                .font(.caption2)
                .foregroundStyle(.blue)
        } else if comment.status == .resolved, comment.reviseTaskId != nil {
            Label("Resolved", systemImage: "checkmark.circle")
                .font(.caption2)
                .foregroundStyle(.green)
        } else if comment.reviseNeedsAttention {
            Label("Needs attention", systemImage: "exclamationmark.circle.fill")
                .font(.caption2)
                .foregroundStyle(.orange)
        } else if comment.reviseError != nil {
            Label("Revision failed", systemImage: "exclamationmark.triangle.fill")
                .font(.caption2)
                .foregroundStyle(.orange)
        } else if comment.reopenedAt != nil {
            Label("Revision reopened", systemImage: "arrow.uturn.backward.circle")
                .font(.caption2)
                .foregroundStyle(.red)
        } else if comment.artifactKind == WireArtifactKind.reviewGuide {
            Label("Queued for Revise PR", systemImage: "clock")
                .font(.caption2)
                .foregroundStyle(.secondary)
        } else if !layer.isEngineBacked {
            Label("Revision pending", systemImage: "clock")
                .font(.caption2)
                .foregroundStyle(.secondary)
        } else if !layer.bannerState.autoReviseEnabled {
            Label("Waiting for Revise", systemImage: "clock")
                .font(.caption2)
                .foregroundStyle(.secondary)
        } else {
            Label("Starting revision…", systemImage: "ellipsis.circle")
                .font(.caption2)
                .foregroundStyle(.tertiary)
        }
    }

    private var helpText: String {
        if comment.status == .inRevision, let taskId = comment.reviseTaskId {
            return "Addressed by \(taskId) — click to reclassify"
        }
        if comment.status == .resolved, let taskId = comment.reviseTaskId {
            return "Resolved by \(taskId)"
        }
        if let reason = comment.revisionFailureReason {
            return reason
        }
        if comment.intentOverriddenByUser {
            return "Manually classified as \(comment.intent?.displayName ?? "?") — click to reclassify"
        }
        return "Click to classify this comment"
    }
}

/// Inline notice rendered on any comment whose revision could not be created
/// (or was reopened, found stuck needing attention, or failed classification),
/// showing the concrete reason and a Retry control.
private struct RevisionFailureNotice: View {
    @Environment(\.commentsReadOnly) private var readOnly
    let comment: Comment
    @ObservedObject var layer: CommentLayer

    private var presentation: (reason: String, buttonTitle: String)? {
        if comment.intent == .revision,
           comment.reviseTaskId == nil,
           comment.status != .resolved,
           comment.status != .dismissed
        {
            if let reason = comment.revisionFailureReason {
                return (reason, "Retry")
            }
            if comment.reopenedAt != nil {
                return ("The revision addressing this comment closed without merging.", "Retry")
            }
        }
        if comment.intent == nil,
           comment.status != .resolved,
           comment.status != .dismissed,
           let classifyError = comment.intentClassificationError,
           !classifyError.isEmpty
        {
            return ("Could not classify comment: \(classifyError)", "Retry as revision")
        }
        return nil
    }

    var body: some View {
        if let presentation {
            let retrying = layer.isRetryingRevision(for: comment) || layer.pendingIntent(for: comment) != nil
            VStack(alignment: .leading, spacing: 6) {
                EngineText(presentation.reason)
                    .font(.caption2)
                    .foregroundStyle(.primary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("comment-revision-failure-reason")
                HStack {
                    Button(presentation.buttonTitle) {
                        layer.retryRevision(for: comment)
                    }
                    .controlSize(.small)
                    .buttonStyle(.bordered)
                    .disabled(readOnly || retrying)
                    .accessibilityIdentifier("comment-retry-revision")
                    Spacer(minLength: 0)
                }
            }
            .padding(8)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 6)
                    .fill(Color.orange.opacity(0.10))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 6)
                    .stroke(Color.orange.opacity(0.35), lineWidth: 0.75)
            )
        }
    }
}

/// The engine's reason for refusing the last kind change on a comment,
/// shown under the row's badge strip while `CommentLayer.intentRefusal(for:)`
/// holds one. Inline by design: the picker above it has already reverted,
/// and the reason belongs next to the control that sent the request.
private struct IntentRefusalNotice: View {
    let reason: String

    var body: some View {
        Label(reason, systemImage: "exclamationmark.circle")
            .font(.caption2)
            .foregroundStyle(.orange)
            .fixedSize(horizontal: false, vertical: true)
    }
}

/// The anchor-resolution glyph on a comment row: a ⚠ when the engine could only
/// re-anchor the comment via fuzzy match (so the highlight may sit on slightly
/// shifted text), or an "anchor lost" badge when the anchor could not be
/// resolved at all (the comment paints no doc highlight). Nothing when the anchor
/// resolved exactly. Mirrors `work_comments.last_resolved_with` (design §
/// "Re-anchoring on load").
private struct AnchorStatusBadge: View {
    let comment: Comment

    var body: some View {
        if comment.isOrphaned {
            Label("anchor lost", systemImage: "mappin.slash")
                .font(.caption2)
                .foregroundStyle(.orange)
                .help("This comment's anchor could not be found in the current document.")
        } else if comment.isFuzzyAnchored {
            Label("fuzzy", systemImage: "exclamationmark.triangle")
                .font(.caption2)
                .foregroundStyle(.yellow)
                .help("Re-anchored by fuzzy match — the document changed near this comment; double-check the highlighted text.")
        }
    }
}

/// The small grey elapsed-time chip in a comment row's footer. Coarse
/// ("2 minutes ago") rather than SwiftUI's built-in `Text(_:style:.relative)`,
/// which ticks at ~1s granularity and reads as ongoing activity even for a
/// long-`resolved` comment.
///
/// Static everywhere except `isLiveAnswering`, the one state where elapsed
/// time is genuinely informative (a live answer agent is working). There it
/// refreshes on a slow cadence — mirrors `WorkerWaitingIndicator`'s
/// `TimelineView(.periodic(from:by:))` — rather than SwiftUI's 1s tick.
private struct CommentAgeChip: View {
    let comment: Comment
    let isLiveAnswering: Bool

    var body: some View {
        // An unparseable `created_at` renders nothing rather than a
        // confidently wrong "now" — see `Comment.unparseableTimestampSentinel`.
        if comment.createdAt == Comment.unparseableTimestampSentinel {
            EmptyView()
        } else if isLiveAnswering {
            TimelineView(.periodic(from: .now, by: 30)) { context in
                chipText(now: context.date)
            }
        } else {
            chipText(now: Date())
        }
    }

    private func chipText(now: Date) -> some View {
        Text(FriendlyDate.relative(comment.createdAt, now: now))
            .help(FriendlyDate.absolute(comment.createdAt))
            .font(.caption2)
            .foregroundStyle(.tertiary)
    }
}

private struct CommentRow: View {
    @Environment(\.commentsReadOnly) private var readOnly
    let comment: Comment
    @ObservedObject var layer: CommentLayer

    var body: some View {
        // Entire row is tappable to jump to the comment's anchored span,
        // without wrapping child buttons (IntentBadge, Retry, Dismiss) inside
        // an outer Button that would swallow clicks and collapse accessibility.
        rowContent
            .contentShape(Rectangle())
            .onTapGesture {
                layer.jumpTo(comment)
            }
            .accessibilityAction(named: Text("Show in document")) {
                layer.jumpTo(comment)
            }
    }

    /// The bucket-2 thread-level indicators (design § "Comment/thread state
    /// machine"): a thinking indicator while the answer agent actually runs
    /// (`answer_agent_running`, not just the `.answering` status — see
    /// `Comment.answerAgentRunning`), an "Answered" checkmark + follow-up
    /// composer once it's replied, or a passive "reclassifying" indicator
    /// while a just-posted follow-up awaits the engine's async reclassifier.
    /// `resolved`/`inRevision`/`orphaned`/`dismissed` render nothing here —
    /// that track has its own `RevisionChip` instead.
    ///
    /// `.answerFailed` is its own terminal status (the engine's
    /// `transition_comment_to_answer_failed`) — a run that ended with no
    /// reply ever posted — and renders the failed indicator alongside a
    /// `FollowupComposer` so it isn't a dead end: posting a follow-up here
    /// drives the same `answered → awaiting_followup` engine transition
    /// (widened to also accept `answer_failed`, see
    /// `transition_comment_to_awaiting_followup`), which either re-spawns
    /// the answer agent or bridges into the revision path. This mirrors how
    /// the `answerAgentFailed` flag renders for the statuses a failed
    /// *spawn* (never even reaching `running`) can leave a comment sitting
    /// in: `answerAgentFailed` (`Comment.answerAgentFailed`) takes priority
    /// over each of those statuses' default rendering in
    /// `.answering`/`.awaitingFollowup`/`.active` (see
    /// `record_answer_agent_spawn_failure` in the engine), and without this
    /// check they'd render either nothing or a perpetual in-progress
    /// indicator for a run that already gave up.
    @ViewBuilder
    private var bucketTwoTrack: some View {
        switch comment.status {
        case .answering:
            if comment.answerAgentFailed {
                AnswerFailedIndicatorView()
            } else if comment.answerAgentRunning {
                ThinkingIndicatorView()
            }
        case .answered:
            VStack(alignment: .leading, spacing: 4) {
                Label("Answered", systemImage: "checkmark.circle")
                    .font(.caption2)
                    .foregroundStyle(.green)
                FollowupComposer(comment: comment, layer: layer)
            }
        case .answerFailed:
            VStack(alignment: .leading, spacing: 4) {
                AnswerFailedIndicatorView()
                FollowupComposer(comment: comment, layer: layer)
            }
        case .awaitingFollowup:
            if comment.answerAgentFailed {
                AnswerFailedIndicatorView()
            } else {
                FollowupClassifyingIndicator()
            }
        case .active:
            if comment.answerAgentFailed {
                AnswerFailedIndicatorView()
            }
        case .resolved, .inRevision, .orphaned, .dismissed:
            EmptyView()
        }
    }

    /// Whether this comment has a genuinely live answer agent running — the
    /// one case where the age chip's elapsed time is still informative.
    /// Mirrors the `bucketTwoTrack` `.answering` predicate above.
    private var isLiveAnswering: Bool {
        comment.status == .answering && !comment.answerAgentFailed && comment.answerAgentRunning
    }

    /// The stored quote is source text; show its dates as the document does.
    @ViewBuilder
    private var quoteText: some View {
        if layer.localizesDates {
            EngineText(comment.quotedText)
        } else {
            Text(comment.quotedText)
        }
    }

    private var rowContent: some View {
        ZStack(alignment: .topTrailing) {
            VStack(alignment: .leading, spacing: 8) {
                // Leave room for the dismiss button in the top-right.
                Color.clear.frame(height: 0)
                    .padding(.trailing, 28)

                if !comment.quotedText.isEmpty {
                    quoteText
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(3)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(
                            RoundedRectangle(cornerRadius: 4)
                                .fill(Color.accentColor.opacity(0.08))
                        )
                        .overlay(
                            RoundedRectangle(cornerRadius: 4)
                                .stroke(Color.accentColor.opacity(0.25), lineWidth: 0.5)
                        )
                        .padding(.trailing, 42)
                }

                StructuredText(markdown: comment.body)
                    .bossMarkdown()
                    // Scale the shared 17pt-body-relative theme down to match
                    // this row's previous `.callout` (13pt) size, so replies
                    // don't jump in size inside the narrow sidebar bubble.
                    .textual.fontScale(13.0 / 17.0)
                    .textual.textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)

                if !comment.threadEntries.isEmpty {
                    ThreadEntriesView(entries: comment.threadEntries, layer: layer)
                }

                bucketTwoTrack

                HStack(spacing: 8) {
                    // Guide threads carry the picker too: the kind is what
                    // routes a guide comment to Revise PR or to the answer
                    // agent, so it must be settable there as well.
                    IntentBadge(comment: comment, layer: layer)
                    if comment.intent != .revision, let chipState = comment.revisionChipState {
                        RevisionChip(state: chipState)
                    }
                    AnchorStatusBadge(comment: comment)
                    CommentAgeChip(comment: comment, isLiveAnswering: isLiveAnswering)
                }
                RevisionFailureNotice(comment: comment, layer: layer)
                if let reason = layer.intentRefusal(for: comment) {
                    IntentRefusalNotice(reason: reason)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 10)

            // Action buttons: show in document + dismiss, side-by-side at top-right.
            HStack(spacing: 6) {
                Button {
                    layer.jumpTo(comment)
                } label: {
                    Label("Show in document", systemImage: "text.magnifyingglass")
                        .labelStyle(.iconOnly)
                        .font(.caption)
                }
                .buttonStyle(.borderless)
                .foregroundStyle(.secondary)
                .help("Show in document")
                .accessibilityLabel("Show in document")
                .accessibilityIdentifier("comment-show-in-document")
                Button {
                    layer.dismiss(comment)
                } label: {
                    Label("Dismiss", systemImage: "xmark.circle")
                        .labelStyle(.iconOnly)
                        .font(.caption)
                }
                .buttonStyle(.borderless)
                .foregroundStyle(.secondary)
                .disabled(readOnly)
                .help("Dismiss comment")
                .accessibilityIdentifier("comment-dismiss")
            }
            .padding(.top, 12)
            .padding(.trailing, 10)
        }
    }
}

/// Controls the proposal card shows for a durable proposal state.
enum ProposedEditVisibleAction: String, Equatable {
    case approveAsRevision = "Approve as revision"
    case editThenApprove = "Edit then approve"
    case dismiss = "Dismiss"
    case openRevision = "Open revision"
}

/// All actions and editing stay in the comment thread; the engine owns the
/// transition and returns the durable state through comment invalidation.
struct ProposedEditCard: View {
    let entryID: String
    let edit: AnswerProposedEdit
    @ObservedObject var layer: CommentLayer
    @State private var editing = false
    @State private var instruction = ""

    static func visibleActions(for edit: AnswerProposedEdit) -> [ProposedEditVisibleAction] {
        var actions: [ProposedEditVisibleAction] = []
        if edit.canAct {
            actions.append(contentsOf: [.approveAsRevision, .editThenApprove, .dismiss])
        }
        if edit.state == "approved", edit.revisionID != nil {
            actions.append(.openRevision)
        }
        return actions
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(edit.stateLabel).font(.caption).foregroundStyle(.secondary)
            Text(edit.proposal.title).font(.headline).fixedSize(horizontal: false, vertical: true)
            Text(edit.proposal.instruction).fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
            ForEach(Array(edit.proposal.replacements.enumerated()), id: \.offset) { _, replacement in
                VStack(alignment: .leading, spacing: 4) {
                    Text(replacement.path).font(.caption)
                    Text("− \(replacement.oldText)").foregroundStyle(.red)
                    Text("+ \(replacement.newText)").foregroundStyle(.green)
                }
                .font(.system(.caption, design: .monospaced))
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
            }
            if edit.canAct,
               let comment = layer.comments.first(where: { $0.threadEntries.contains(where: { $0.id == entryID }) }),
               let reason = comment.reviseError, !reason.isEmpty
            {
                Label(reason, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if edit.canAct, editing {
                TextEditor(text: $instruction).frame(minHeight: 80)
                HStack {
                    Button("Approve edited instruction") {
                        if layer.approveEdit(entryID: entryID, instruction: instruction) { editing = false }
                    }
                    .disabled(instruction.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    Button("Cancel") { editing = false }
                }
            } else {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(Self.visibleActions(for: edit), id: \.rawValue) { action in
                        actionButton(action)
                    }
                }
            }
        }
        .font(.caption)
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(RoundedRectangle(cornerRadius: 6).fill(Color.accentColor.opacity(0.08)))
    }

    @ViewBuilder
    private func actionButton(_ action: ProposedEditVisibleAction) -> some View {
        switch action {
        case .approveAsRevision:
            Button(action.rawValue) { _ = layer.approveEdit(entryID: entryID, instruction: nil) }
        case .editThenApprove:
            Button(action.rawValue) {
                instruction = edit.proposal.instruction
                editing = true
            }
        case .dismiss:
            Button(action.rawValue) { layer.dismissEdit(entryID: entryID) }
        case .openRevision:
            Button(action.rawValue) {
                if let id = edit.revisionID { layer.revealRevision(id, productID: edit.revisionProductID) }
            }
            .buttonStyle(.link)
        }
    }
}
