import AppKit
import os.log
import SwiftUI
import UpdateCore

/// Capsule chip surfacing a repo's short name on a kanban card or
/// product header. Hover tooltip carries the full URL plus the
/// provenance string ("Inherited from product" vs "Repo set on this
/// card") so the reader can tell where the URL came from without
/// digging into the popover. Pure view — all the mode/provenance
/// logic lives on `RepoChipPresentation` so tests don't need a
/// SwiftUI host.
///
/// The chip uses a neutral style matching `WorkStatusBadge`. Per-card
/// chips appear only on rows with their own repo, so their presence
/// conveys the override without an accent color.
struct RepoChipView: View {
    let presentation: RepoChipPresentation
    var emphasized: Bool = false

    var body: some View {
        HStack(spacing: 3) {
            Image(systemName: "folder")
                .font(.caption2)
            Text(presentation.shortName)
                .font(.caption.weight(.semibold))
                .lineLimit(1)
                .truncationMode(.tail)
        }
        .fixedSize(horizontal: false, vertical: true)
        .foregroundStyle(Color(nsColor: .labelColor))
        .padding(.horizontal, 7)
        .padding(.vertical, 3)
        .background(Color(nsColor: .controlBackgroundColor))
        .clipShape(Capsule())
        .overlay(
            Capsule().strokeBorder(
                Color(nsColor: .separatorColor),
                lineWidth: 0.5
            )
        )
        .help(presentation.tooltip)
        .accessibilityLabel(presentation.accessibilityLabel)
    }
}

/// Upstream-link affordance rendered in the kanban card footer when
/// a work item carries an `externalRef`. Three visual states:
///
/// - **Bound** (`isStale == false`): accent-colored `↗ #N` link, opens the
///   upstream URL in the default browser.
/// - **Stale** (`isStale == true`): secondary-colored with strikethrough,
///   still clickable; tooltip explains the binding was cleared.
/// - **Absent** (`ExternalRefLinkPresentation.forTask` returns `nil`): no
///   view rendered at all (callers gate on nil).

struct ExternalRefLinkView: View {
    let presentation: ExternalRefLinkPresentation

    var body: some View {
        if let url = URL(string: presentation.url), url.scheme != nil {
            Link(destination: url) {
                labelText
            }
            .buttonStyle(.plain)
            .pointerStyle(.link)
            .help(presentation.tooltip)
        } else {
            labelText
                .help(presentation.tooltip)
        }
    }

    private var labelText: some View {
        Text(presentation.label)
            .font(.system(.caption2, design: .monospaced))
            .foregroundStyle(presentation.isStale ? Color.secondary : Color.accentColor)
            .strikethrough(presentation.isStale)
            .accessibilityLabel(presentation.isStale
                ? "Upstream issue (stale): \(presentation.label)"
                : "Open upstream issue: \(presentation.label)")
            .lineLimit(1)
            .fixedSize(horizontal: false, vertical: true)
    }
}

/// Parsed form of `WorkTask.mergeQueueDetail` — the JSON sub-state blob
/// (`{"position", "state", "enqueued_at", "section_order"}`) the merge
/// poller writes while a PR sits in GitHub's merge queue or has Merge When
/// Ready armed. Kept free of SwiftUI so the parsing contract can be
/// unit-tested without hosting a view (mirrors `AutomationTime`).

struct MergeQueueDetail: Equatable {
    /// 1-indexed queue position. `nil` while the PR is only Merge-When-Ready
    /// armed (not yet queued), or when GitHub/Trunk didn't report one.
    var position: Int?
    /// The entry's raw state — GitHub's `mergeQueueEntry.state` (e.g.
    /// `"AWAITING_CHECKS"`, `"MERGEABLE"`, `"LOCKED"`, `"QUEUED"`,
    /// `"UNMERGEABLE"`) for a GitHub-native entry, or Trunk's lowercase
    /// `TrunkPrState` (`"pending"`, `"testing"`, `"tests_passed"`,
    /// `"not_ready"`, `"failed"`, `"cancelled"`, `"pending_failure"`) when
    /// `source == "trunk"`. `nil` while not queued, or when neither
    /// reported one.
    var state: String?
    /// RFC 3339 timestamp of when the PR entered the queue. `nil` when
    /// GitHub/Trunk didn't report one.
    var enqueuedAt: String?
    /// Engine-computed sort key for the kanban "Merging" section — ascending
    /// order matches the real merge-queue order, with Merge-When-Ready cards
    /// (no queue position) always sorting below every queued card. `nil`
    /// only for a malformed/legacy payload; callers should sort those last.
    var sectionOrder: Int64?
    /// Which mechanism wrote this entry: `"trunk"` for a Trunk-queue
    /// product's `TrunkQueueProbe`, `nil` for the GitHub-native path (the
    /// GitHub probe never writes this key — see `trunk_queue_poller.rs`'s
    /// `live_entry_detail_json`). Disambiguates `state`'s vocabulary, since
    /// GitHub and Trunk use different (and overlapping-looking) strings.
    var source: String?
    /// Trunk's queue-level state (`"running"`, `"paused"`, `"draining"`,
    /// `"switching_modes"`), distinct from this entry's own `state`. `nil`
    /// for a GitHub-native entry, which has no equivalent concept.
    var queueState: String?
    /// A failed disarm means GitHub may still merge despite a paused request.
    var disarmError: String? = nil
    /// Engine-authored progress text; presentation does not infer merge state.
    var statusLabel: String? = nil
    /// Web URL of the merge queue holding (or about to hold) this PR,
    /// populated by the engine (`https://github.com/<owner>/<repo>/queue/<base>`
    /// for GitHub, `https://app.trunk.io/<org>/merge-queue/<uuid>` for Trunk).
    var queueURL: String? = nil

    var parsedQueueURL: URL? {
        guard let queueURL, !queueURL.isEmpty else { return nil }
        return URL(string: queueURL)
    }

    /// Parse the engine's JSON blob. Returns `nil` for `nil`/empty/
    /// unparseable input so the caller can fall back to a sane default
    /// rather than propagate a parse error into the view.
    static func parse(_ json: String?) -> MergeQueueDetail? {
        guard let json, let data = json.data(using: .utf8) else { return nil }
        guard let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
        return MergeQueueDetail(
            position: (obj["position"] as? NSNumber)?.intValue,
            state: obj["state"] as? String,
            enqueuedAt: obj["enqueued_at"] as? String,
            sectionOrder: (obj["section_order"] as? NSNumber)?.int64Value,
            source: obj["source"] as? String,
            queueState: obj["queue_state"] as? String,
            disarmError: obj["disarm_error"] as? String,
            statusLabel: obj["status_label"] as? String,
            queueURL: obj["queue_url"] as? String
        )
    }

    /// Whether this entry was written by the Trunk queue poller rather
    /// than the GitHub-native probe.
    var isTrunk: Bool { source == "trunk" }

    /// Badge text for a Trunk-sourced entry, mapping `TrunkPrState` to the
    /// short queue label: `pending` shows the queue
    /// position (`"#3"`, same convention as the GitHub path) or, during the
    /// optimistic-submit window before the poller has attached a position
    /// (engine writes `{"source":"trunk","state":"pending"}` with no
    /// `position` the instant the merge click lands), falls back to
    /// `"Queued"` so the card never reads as if it were still on the
    /// GitHub/Merge-When-Ready path. `testing`/`tests_passed` show a short
    /// verb phrase, `not_ready` explains the stall (readiness, not a
    /// queue-mechanics problem — design doc §"not_ready is not a failure").
    /// Any other/future state renders Trunk's raw string rather than hiding
    /// the card — but only for states not otherwise known: `cancelled`/
    /// `merged` are handled by `isTrunkTerminal` instead, same as
    /// `failed`/`pending_failure`, since all four are retired states rather
    /// than in-flight ones. `nil` for `failed`/`pending_failure`/
    /// `cancelled`/`merged` (see `isTrunkTerminal`) or a non-Trunk entry.
    var trunkBadgeText: String? {
        guard isTrunk, let state else { return nil }
        switch state {
        case "pending": return position.map { "#\($0)" } ?? "Queued"
        case "testing": return "Testing"
        case "tests_passed": return "Merging…"
        case "not_ready": return "Waiting on readiness"
        case "failed", "pending_failure", "cancelled", "merged": return nil
        default: return state
        }
    }

    /// Whether a Trunk-sourced entry has left the queue on a test failure,
    /// or otherwise retired without merging (`cancelled`) or completed
    /// (`merged`). All four states retire the merge intent — `failed`/
    /// `pending_failure` snap the card back to Review, `cancelled` does the
    /// same (design doc §"Trunk queue poller" task 5, §"Failure surfacing"),
    /// and `merged` means the card is about to leave the board entirely —
    /// before the badge would ever redraw with them, but the badge checks
    /// this defensively so a stale render never shows a retired entry as if
    /// it were still progressing.
    var isTrunkTerminal: Bool {
        guard isTrunk, let state else { return false }
        return ["failed", "pending_failure", "cancelled", "merged"].contains(state)
    }

    /// "Trunk queue paused/draining" banner text for the Merging section
    /// header (`ChatViewModel.mergingSection`). `nil` while the queue is
    /// `running` (the healthy default), for a non-Trunk entry, or when
    /// Trunk didn't report a queue state.
    var queueStateBanner: String? {
        guard isTrunk, let queueState, queueState != "running" else { return nil }
        switch queueState {
        case "paused": return "Trunk queue paused"
        case "draining": return "Trunk queue draining"
        case "switching_modes": return "Trunk queue switching modes"
        default: return "Trunk queue \(queueState.lowercased())"
        }
    }
}

/// Per-severity finding counts from the selected persisted review verdict.
struct AIReviewSeverityCounts: Hashable {
    var critical: Int = 0
    var high: Int = 0
    var medium: Int = 0
    var low: Int = 0

    static func parse(_ value: Any?) -> Self? {
        guard let value = value as? [String: Any] else { return nil }
        let critical = (value["critical"] as? NSNumber)?.intValue ?? 0
        let high = (value["high"] as? NSNumber)?.intValue ?? 0
        let medium = (value["medium"] as? NSNumber)?.intValue ?? 0
        let low = (value["low"] as? NSNumber)?.intValue ?? 0
        guard critical + high + medium + low > 0 else { return nil }
        return Self(critical: critical, high: high, medium: medium, low: low)
    }

    var formattedBreakdown: String? {
        let parts: [String] = [
            critical > 0 ? "\(critical) critical" : nil,
            high > 0 ? "\(high) high" : nil,
            medium > 0 ? "\(medium) medium" : nil,
            low > 0 ? "\(low) low" : nil,
        ].compactMap { $0 }
        return parts.isEmpty ? nil : parts.joined(separator: ", ")
    }
}

/// Displays the engine's current-head AI review projection. The visible
/// label distinguishes this result from the separate CI indicator.
struct AIReviewBadgePresentation: Hashable {
    let label: String
    let systemImage: String
    let tooltip: String
    var findingsMarkdown: String? = nil
    var findingCount: Int? = nil
    var findingsRevisionTitle: String? = nil
    var findingsRevisionStatus: String? = nil
    var severityCounts: AIReviewSeverityCounts? = nil
    var skipGateOutcome: String? = nil
    var lastReview: AIReviewLastReview? = nil
    var tooltipAfterReview: String? = nil

    /// The whole hover text, with the last-review line composed from its
    /// structured fields. Its instant is localized where the text is rendered.
    var composedTooltip: String {
        [tooltip, lastReview?.line, tooltipAfterReview].compactMap { $0 }.joined(separator: "\n")
    }

    static func parse(_ value: Any?) -> Self? {
        guard let value = value as? [String: Any],
              let label = value["label"] as? String,
              let systemImage = value["system_image"] as? String,
              let tooltip = value["tooltip"] as? String else { return nil }
        return Self(
            label: label, systemImage: systemImage, tooltip: tooltip,
            findingsMarkdown: value["findings_markdown"] as? String,
            findingCount: (value["finding_count"] as? NSNumber)?.intValue,
            findingsRevisionTitle: value["findings_revision_title"] as? String,
            findingsRevisionStatus: value["findings_revision_status"] as? String,
            severityCounts: AIReviewSeverityCounts.parse(value["severity_counts"]),
            skipGateOutcome: value["skip_gate_outcome"] as? String,
            lastReview: AIReviewLastReview.parse(value["last_review"]),
            tooltipAfterReview: value["tooltip_after_review"] as? String
        )
    }
}

/// Badge for a task filed as deferred / future scope (`deferred == true`).
/// Deliberately muted (secondary tint, "moon" glyph) so parked future work
/// reads as "set aside" at a glance and is visually distinct from a
/// genuinely-queued backlog card. Distinct from the AI `[deferred-scope]`
/// attention marker (`DeferredScopeCardBadge`) — this reflects the durable
/// per-row `deferred` classification, not a transient AI flag.

struct FutureScopeBadge: View {
    var body: some View {
        HStack(spacing: 3) {
            Image(systemName: "moon.zzz.fill")
                .font(.caption2)
            Text("Future")
                .font(.caption.weight(.semibold))
                .lineLimit(1)
                .truncationMode(.tail)
        }
        .foregroundStyle(Color.secondary)
        .padding(.horizontal, 6)
        .padding(.vertical, 3)
        .background(Color.secondary.opacity(0.12))
        .clipShape(Capsule())
        .layoutPriority(-1)
        .help("Filed as future scope — parked until explicitly approved. The engine keeps it visible and unblocks its dependencies, but never auto-dispatches it. Approve with a drag to Doing, `bossctl work start`, or `boss task update --deferred false`.")
        .accessibilityLabel("Deferred: future scope")
    }
}

/// Badge for a human-driven work item (`human_driven == true`).
/// Deliberately distinct from agent-work chrome so a card sitting in
/// Doing for days is never mistaken for a stalled agent run. Person
/// glyph + "Human" label; blue tint so it reads as "waiting on you".
struct HumanDrivenBadge: View {
    var body: some View {
        HStack(spacing: 3) {
            Image(systemName: "person.fill")
                .font(.caption2)
            Text("Human")
                .font(.caption.weight(.semibold))
                .lineLimit(1)
                .truncationMode(.tail)
        }
        .foregroundStyle(Color.blue)
        .padding(.horizontal, 6)
        .padding(.vertical, 3)
        .background(Color.blue.opacity(0.12))
        .clipShape(Capsule())
        .layoutPriority(-1)
        .help("Human-driven work — a person performs or judges this, not an agent. The card may sit in Doing for days by design. No worker is spawned. Close with `boss task complete --summary \"…\"`.")
        .accessibilityLabel("Human-driven work item")
    }
}

struct WorkStatusBadge: View {
    let text: String
    var emphasized: Bool = false
    /// Overrides the `.help()` hover tooltip. `nil` (the default) falls
    /// back to `text` itself, matching every pre-existing call site
    /// unchanged. Pass this when the visible label is a short/transformed
    /// stand-in for something longer — e.g. the blocked pill's verbatim
    /// detail.
    var tooltip: String? = nil
    /// Shows a small dot so a hovering user can tell there's more before
    /// the system tooltip delay fires, rather than discovering it by
    /// accident. Only meaningful when `tooltip` differs from `text`.
    var hasMoreInfo: Bool = false

    var body: some View {
        HStack(spacing: 3) {
            Text(text)
                .lineLimit(1)
                .truncationMode(.tail)
            if hasMoreInfo {
                Circle()
                    .fill(foregroundColor.opacity(0.55))
                    .frame(width: 4, height: 4)
                    .accessibilityHidden(true)
            }
        }
        .font(.caption.weight(.semibold))
        .foregroundStyle(foregroundColor)
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(backgroundColor)
        .clipShape(Capsule())
        .help(tooltip ?? text)
        .accessibilityHint(hasMoreInfo ? (tooltip ?? "") : "")
    }

    private var foregroundColor: Color {
        if emphasized {
            return .accentColor
        }
        return Color(nsColor: .labelColor)
    }

    private var backgroundColor: Color {
        if emphasized {
            return Color.white.opacity(0.96)
        }
        return Color(nsColor: .controlBackgroundColor)
    }
}

/// Compact count chip for the navigator project row. Shows the number
/// of unblocked (green `▶ N`) or dependency-blocked (red `⏸ N`) tasks
/// for a project. Color + symbol ensures the chip is meaningful for
/// color-blind users. Visual weight deliberately subordinate to the
/// project name — matches the `T<n>` / `P<n>` chip treatment.

struct ProjectTaskCountChip: View {
    enum Kind {
        case unblocked
        case blocked
    }

    let count: Int
    let kind: Kind

    var body: some View {
        Text(label)
            .font(.caption.weight(.semibold))
            .foregroundStyle(foregroundColor)
            .lineLimit(1)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(backgroundColor)
            .clipShape(Capsule())
            .help(helpText)
    }

    private var label: String {
        switch kind {
        case .unblocked: return "▶ \(count)"
        case .blocked: return "⏸ \(count)"
        }
    }

    private var helpText: String {
        switch kind {
        case .unblocked: return "\(count) unblocked task\(count == 1 ? "" : "s") ready to dispatch"
        case .blocked: return "\(count) task\(count == 1 ? "" : "s") gated by a dependency"
        }
    }

    private var foregroundColor: Color {
        switch kind {
        case .unblocked: return Color(nsColor: .systemGreen)
        case .blocked: return Color(nsColor: .systemRed)
        }
    }

    private var backgroundColor: Color {
        switch kind {
        case .unblocked: return Color(nsColor: .systemGreen).opacity(0.12)
        case .blocked: return Color(nsColor: .systemRed).opacity(0.12)
        }
    }
}

/// Color-coded chip for the kanban card footer. Reads as `H`/`M`/`L`
/// to keep the chip narrow at typical column widths; the full label
/// surfaces in the tooltip and detail popover. We render every
/// priority (medium included) rather than hiding the default so the
/// field is always visible — invisible defaults are exactly what
/// pushed authors to stuff `[MEDIUM]` into the name in the first
/// place. `critical` is deliberately not another letter: it is the
/// one level that changes dispatch behaviour, so it reads as a solid
/// red `CRIT` capsule that cannot be mistaken for the tinted `H`.

struct PriorityChip: View {
    let priority: WorkPriority

    var body: some View {
        Text(letter)
            .font(.caption.weight(.bold))
            .foregroundStyle(foregroundColor)
            .frame(minWidth: 18)
            .padding(.horizontal, 6)
            .padding(.vertical, 3)
            .background(backgroundColor)
            .clipShape(Capsule())
            .help("Priority: \(priority.label)")
            .accessibilityLabel("Priority \(priority.label)")
    }

    private var letter: String {
        switch priority {
        case .critical: return "CRIT"
        case .high: return "H"
        case .medium: return "M"
        case .low: return "L"
        }
    }

    private var backgroundColor: Color {
        switch priority {
        case .critical: return Color.red
        case .high: return Color.red.opacity(0.18)
        case .medium: return Color.gray.opacity(0.18)
        case .low: return Color.blue.opacity(0.14)
        }
    }

    private var foregroundColor: Color {
        switch priority {
        case .critical: return .white
        case .high: return .red
        case .medium: return Color(nsColor: .secondaryLabelColor)
        case .low: return .blue
        }
    }
}

/// Reasoning-mode chip rendered on kanban cards, and ONLY for
/// `investigation`. `standard` is the overwhelming majority and gets no chip:
/// a badge on nearly every card carries no information and just crowds the
/// footer. This chip means "this row is on the expensive tier", which is the
/// only thing worth a glance. Mirrors the CLI's `REASONING` column, which
/// renders on the same condition.
struct ReasoningChip: View {
    var body: some View {
        Text("INV")
            .font(.caption.weight(.bold))
            .foregroundStyle(Color.purple)
            .padding(.horizontal, 6)
            .padding(.vertical, 3)
            .background(Color.purple.opacity(0.14))
            .clipShape(Capsule())
            .help("Reasoning: Investigation — dispatches to the higher-capability model regardless of effort")
            .accessibilityLabel("Reasoning Investigation")
    }
}

/// Presentation helpers for free-form work-item tags on kanban cards.
/// Pure functions so unit tests can assert truncation / overflow / empty
/// collapse without standing up a SwiftUI hierarchy.
enum WorkTagPresentation {
    /// Engine write-path cap (mirrors `WORK_ITEM_TAG_MAX_LEN`). Chips still
    /// truncate display to this length in case a pre-cap row sneaks through.
    static let maxTagLength = 24
    /// Engine write-path cap (mirrors `WORK_ITEM_TAG_MAX_COUNT`).
    static let maxTagCount = 5
    /// Max chips rendered on a card; remaining collapse into a `+N` chip.
    static let maxVisibleChips = 5

    /// Truncate a single tag for chip display. Empty/whitespace-only → nil
    /// (caller drops it). Length is Unicode scalar count, matching the
    /// engine write validator.
    static func displayLabel(for raw: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        if trimmed.count <= maxTagLength { return trimmed }
        let end = trimmed.index(trimmed.startIndex, offsetBy: maxTagLength - 1)
        return String(trimmed[..<end]) + "…"
    }

    /// Visible chip labels plus optional overflow count for `+N`.
    /// Empty input → empty labels and nil overflow so the tag row
    /// collapses entirely (zero height, zero gap).
    static func chips(for tags: [String]) -> (labels: [String], overflow: Int?) {
        let labels = tags.compactMap(displayLabel(for:))
        guard !labels.isEmpty else { return ([], nil) }
        if labels.count <= maxVisibleChips {
            return (labels, nil)
        }
        let visible = Array(labels.prefix(maxVisibleChips))
        let overflow = labels.count - maxVisibleChips
        return (visible, overflow)
    }
}

/// Neutral free-form tag chip for kanban cards. Visually quieter than
/// status/priority chips so tags stay subordinate to title and status.
struct WorkTagChip: View {
    let text: String

    var body: some View {
        Text(text)
            .font(.caption2.weight(.medium))
            .foregroundStyle(Color(nsColor: .secondaryLabelColor))
            .lineLimit(1)
            .truncationMode(.tail)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(Color(nsColor: .quaternaryLabelColor).opacity(0.18))
            .clipShape(Capsule())
            .help(text)
            .accessibilityLabel("Tag \(text)")
    }
}

/// Effort-level chip rendered on kanban cards. Only shown when the
/// task carries a non-nil effort_level — unset rows must not masquerade
/// as medium.

/// Mapping and presence rules for [`EffortChip`]. Kept as a free-standing
/// type so tests, parse, and chip-presence code can call it without a View
/// (and without inheriting the chip's MainActor isolation).
enum EffortChipMapping {
    /// Blank or whitespace-only `effort_level` is treated as unset so the
    /// card does not render an empty gray pill.
    static func shouldRender(_ effortLevel: String?) -> Bool {
        normalized(effortLevel) != nil
    }

    /// Wire `effort_level` with surrounding whitespace stripped of meaning
    /// for presence: empty-after-trim becomes `nil`, anything else is kept
    /// as supplied (so parse and the chip presence rule cannot drift).
    static func normalized(_ effortLevel: String?) -> String? {
        guard let effortLevel,
              !effortLevel.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        return effortLevel
    }

    static func letter(for effortLevel: String) -> String {
        switch effortLevel {
        case "trivial": return "XS"
        case "small": return "S"
        case "medium": return "M"
        case "large": return "L"
        case "max": return "XL"
        default: return effortLevel.prefix(1).uppercased()
        }
    }

    static func label(for effortLevel: String) -> String {
        switch effortLevel {
        case "trivial": return "Trivial"
        case "small": return "Small"
        case "medium": return "Medium"
        case "large": return "Large"
        case "max": return "Max"
        default: return effortLevel.capitalized
        }
    }
}

struct EffortChip: View {
    let effortLevel: String

    var body: some View {
        Text(EffortChipMapping.letter(for: effortLevel))
            .font(.caption.weight(.bold))
            .foregroundStyle(foregroundColor)
            .padding(.horizontal, 6)
            .padding(.vertical, 3)
            .background(backgroundColor)
            .clipShape(Capsule())
            .help("Effort: \(EffortChipMapping.label(for: effortLevel))")
            .accessibilityLabel("Effort \(EffortChipMapping.label(for: effortLevel))")
    }

    private var backgroundColor: Color {
        switch effortLevel {
        case "trivial": return Color.blue.opacity(0.12)
        case "small": return Color.green.opacity(0.14)
        case "medium": return Color.gray.opacity(0.18)
        case "large": return Color.orange.opacity(0.18)
        case "max": return Color.red.opacity(0.14)
        default: return Color.gray.opacity(0.18)
        }
    }

    private var foregroundColor: Color {
        switch effortLevel {
        case "trivial": return .blue
        case "small": return Color(nsColor: .systemGreen)
        case "medium": return Color(nsColor: .secondaryLabelColor)
        case "large": return .orange
        case "max": return .red
        default: return Color(nsColor: .secondaryLabelColor)
        }
    }
}
