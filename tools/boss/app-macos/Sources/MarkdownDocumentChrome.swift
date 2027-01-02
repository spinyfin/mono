import AppKit
import Foundation
import os
import SwiftUI
import Textual

private let designDocTimingLog = Logger(subsystem: "com.boss.app", category: "DesignDocTiming")

/// Timing instrumentation must not invalidate the layout it is measuring.
/// Records initial layout timing at most once per view identity so a view
/// reappearing later does not emit a spurious ~0 ms parse log.
@MainActor
final class MarkdownInitialLayoutTiming {
    private var startTime: Date?
    private var hasHeight = false
    private(set) var hasLogged = false

    func viewAppeared(canLog: Bool, at now: Date = Date()) -> Int? {
        guard !hasLogged else { return nil }
        if startTime == nil { startTime = now }
        return completeIfReady(canLog: canLog, at: now)
    }

    func heightMeasured(_ hasHeight: Bool, canLog: Bool, at now: Date = Date()) -> Int? {
        self.hasHeight = hasHeight
        return completeIfReady(canLog: canLog, at: now)
    }

    private func completeIfReady(canLog: Bool, at now: Date) -> Int? {
        guard !hasLogged, canLog, hasHeight, let start = startTime else { return nil }
        hasLogged = true
        startTime = nil
        return Int(now.timeIntervalSince(start) * 1000)
    }
}

/// Selects how wide the document scroll column clamps to. Prose-only
/// documents keep today's centered reading column (`readable`); documents
/// containing a table widen the column (`wide`) so the table can use the
/// freed-up margin space, while `BossMarkdownStyle`'s per-block prose clamp
/// (not this container) is what keeps paragraphs at the readable measure
/// inside the wider column. A pure function of the source text — no view
/// state, no layout feedback — so widening never triggers a relayout loop.
enum MarkdownDocumentMeasure {
    /// The outer bound on the *padded* document column (see
    /// `MarkdownDocumentColumn.body`, `MarkdownDocumentLayout.horizontalPadding`)
    /// in a prose-only document. The actual glyph-rendering width is
    /// `proseContent`, this value minus the 80pt of horizontal padding, not
    /// this raw constant — see `proseContent` for the per-character math.
    static let readable: CGFloat = 720
    /// The document column width once a table is present.
    static let wide: CGFloat = 1440
    /// The actual glyph-rendering width prose gets: `readable` minus the
    /// padding that sits inside the outer `.frame(maxWidth:)`. Matched by
    /// `BossMarkdownStyle`'s per-block clamp so paragraphs stay this width
    /// even inside `wide` documents, where the outer column widens for a
    /// table and `readable` itself would no longer bound anything. This,
    /// not `readable`, is what must be passed to the per-block prose clamp
    /// (`markdownProseMeasure`) and to the header/divider frames, since
    /// those bound content directly rather than a padded column. Measured
    /// against the sans editorial body (`MarkdownEditorialMetrics.bodyScale`
    /// × the 17pt system body, i.e. 19.04pt) with `NSAttributedString.size()`
    /// over real technical-prose sentences: ~8.64pt/character, so the padded
    /// column yields about 74 characters per line, at the top of the 65-75
    /// reading-measure target.
    static let proseContent: CGFloat = readable - 2 * MarkdownDocumentLayout.horizontalPadding

    static func forSource(_ source: String) -> CGFloat {
        containsTable(source) ? wide : readable
    }

    /// Detects a GitHub-flavored Markdown table via its delimiter row (e.g.
    /// `| --- | --- |` or the equally legal `|-|-|`), not a bare `|`, since
    /// prose and inline code routinely contain pipes without forming a
    /// table. Skips fenced code blocks, since docs that show table syntax as
    /// an example (this repo's own docs included) shouldn't widen the
    /// column for it.
    static func containsTable(_ source: String) -> Bool {
        var previousRow: String? = nil
        var inFencedCode = false
        for line in source.components(separatedBy: "\n") {
            if isFenceDelimiter(line) {
                inFencedCode.toggle()
                previousRow = nil
                continue
            }
            guard !inFencedCode else { continue }
            if let previousRow, isTableDelimiterRow(line, precedingRow: previousRow) {
                return true
            }
            previousRow = line
        }
        return false
    }

    /// Fence detection for the lightweight table-width scan.
    static func isFenceDelimiter<S: StringProtocol>(_ line: S) -> Bool {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        return trimmed.hasPrefix("```") || trimmed.hasPrefix("~~~")
    }

    /// A delimiter row is only a *table* delimiter row when it is pipe-
    /// delimited and the row above it is a real, also pipe-delimited
    /// content row with a matching cell count — that's what actually
    /// distinguishes it from a thematic break (`---` alone on its own line)
    /// or a setext heading underline (`Heading\n---`), neither of which
    /// contains a `|`.
    private static func isTableDelimiterRow(_ line: String, precedingRow: String) -> Bool {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        guard trimmed.contains("-"), trimmed.contains("|") else { return false }
        let cells = trimmed
            .trimmingCharacters(in: CharacterSet(charactersIn: "|"))
            .components(separatedBy: "|")
        guard !cells.isEmpty else { return false }
        guard
            cells.allSatisfy({ cell in
                cell.range(of: #"^\s*:?-+:?\s*$"#, options: .regularExpression) != nil
            })
        else { return false }

        let precedingTrimmed = precedingRow.trimmingCharacters(in: .whitespaces)
        guard !precedingTrimmed.isEmpty, precedingTrimmed.contains("|") else { return false }
        let precedingCells = precedingTrimmed
            .trimmingCharacters(in: CharacterSet(charactersIn: "|"))
            .components(separatedBy: "|")
        return precedingCells.count == cells.count
    }
}

private enum MarkdownDocumentLayout {
    static let horizontalPadding: CGFloat = 40
    static let verticalPadding: CGFloat = 32
    static let compactHorizontalPadding: CGFloat = 4
    static let compactVerticalPadding: CGFloat = 8
}

/// The single reconciled chrome every in-app markdown document viewer renders
/// through. Previously the app had one markdown render core
/// (`StructuredText(...).bossMarkdown()`) wrapped in three independently
/// authored chromes that had drifted — File ▸ Open / project-pointer (disk,
/// document ground, rich header, questions panel), the kanban "Read full
/// description" + async design-doc viewer (string, ⌘F find, timing, no
/// background), and the Designs-tab reader (GitHub string, no find, no
/// background). Opening the same document two ways produced visibly different
/// windows. This view folds all of them together:
///
/// - **Background/foreground**: tokenized light/dark document ground,
///   applied to the scrolling document column so a comment sidebar / questions
///   panel to its right keeps its own `windowBackgroundColor` (the deliberate
///   layering from the original disk viewer).
/// - **⌘F find-in-document**: `MarkdownFindState` / `MarkdownFindBar` on every
///   surface, with `SearchHighlightingMarkdownParser` layered over the comment
///   highlighter so search and comment highlights coexist.
/// - **Header**: title, optional "Open on GitHub" link, optional repo chip and
///   monospaced subtitle line (absolute path, or `path @ sha`). Callers that
///   want a bare title (kanban description) simply pass none of the optionals.
/// - **`baseURL`**: threaded into the parser so relative links/images resolve
///   (the string viewers previously passed `nil`, silently breaking them).
/// - **Comments**: `.withComments(...)` when `commentsEnabled`, collapsed by
///   default (see `WithCommentsModifier`).
/// - **Questions panel**: the open-question sidebar for project-pointer docs.
/// - **Timing**: `phase=parse` / `phase=interactive` os_log, emitted only when
///   `projectShortID` is non-empty (the async design-doc click journey).
///
/// The chrome is a plain view, not a scene: the window scenes
/// (`async-markdown-viewer`, `design-renderer`) survive as-is because they
/// encode genuinely different open-semantics (open-immediately-then-fill
/// singleton vs. per-doc value payload). Only the drifted view code is
/// unified here.
struct MarkdownDocumentChrome: View {
    @Environment(\.markdownRepositoryContext) private var repositoryContext
    /// Title shown in the header row.
    let title: String
    /// `<owner>/<repo>` chip rendered before the subtitle. `nil`/empty hides it.
    var repoLabel: String? = nil
    /// Monospaced secondary line under the title — the on-disk absolute path or
    /// a `path @ sha` locator. `nil`/empty hides it.
    var subtitle: String? = nil
    /// GitHub permalink surfaced as an "Open on GitHub" affordance (and the
    /// fallback link in the error state). `nil`/empty hides it.
    var webURL: String? = nil
    /// The rendered markdown. Empty while a disk/async load is in flight.
    let source: String
    /// Non-nil renders an error affordance instead of the document body.
    var loadError: String? = nil
    /// Base for resolving relative links/images in `source`.
    var baseURL: URL? = nil
    var documentURL: URL? = nil
    var initialFragment: String? = nil
    /// The comment artifact this doc corresponds to; `nil` leaves comments
    /// in-memory. Ignored when `commentsEnabled` is false.
    var artifact: CommentArtifactRef? = nil
    /// Whether to attach the comment affordance at all. The standalone window
    /// viewers set this true; the embedded Designs-tab reader sets it false so
    /// the comment layer's window-scoped NSEvent monitors are never installed in
    /// the main application window.
    var commentsEnabled: Bool = true
    /// Open-question groups concerning this doc; renders the questions panel on
    /// the right when non-empty.
    var questionGroups: [AttentionGroup] = []
    /// Project short-ID for timing logs. Empty disables timing instrumentation.
    var projectShortID: String = ""
    /// Wall-clock time of the click that triggered this open, for the
    /// `phase=interactive` total. `nil` outside the async-design-doc flow.
    var clickStartTime: Date? = nil
    /// Exact heading text(s) — level markers and surrounding whitespace
    /// stripped, e.g. `"HARD RULE: no punting — do the actual work"` — that
    /// should render collapsed by default via `CollapsibleMarkdownSection`.
    /// Empty (the default) still splits `source` into one `StructuredText`
    /// per heading so lazy layout can skip off-screen sections. Only a
    /// caller that recognizes a specific document shape (e.g.
    /// `ChatViewModel.openTaskDescription`, which opts in when the
    /// description carries the engine's `## HARD RULE ...` heading — see
    /// `RevisionBriefCollapsibleHeadings.collapsedByDefault(in:)`) passes a
    /// non-empty set to fold those headings behind a disclosure.
    var collapsedByDefaultHeadings: Set<String> = []
    /// Embedded use: the caller already shows the document title, so the
    /// header and its rule are dropped and the side padding is tightened to
    /// match the surrounding pane.
    var compact: Bool = false
    /// Optional pre-parsed document prepared by the caller or fetched from
    /// `PreparedMarkdownCache`. When its key matches the current source,
    /// collapsed headings, and base URL, `MarkdownDocumentColumn` renders it
    /// directly without re-parsing on the main actor.
    var preparedDocument: PreparedMarkdownDocument? = nil
    /// Show timestamps in `source` as friendly local dates. For a work-item
    /// description shown without a comment artifact; a work-item `artifact`
    /// turns this on by itself.
    var localizesDates: Bool = false
    /// Ticks the checklist item on a line of `source`, which is passed back as
    /// it was on screen. Without this, task-list checkboxes show their state and
    /// do not respond.
    var onToggleTask: MarkdownTaskToggleHandler? = nil

    var body: some View {
        HStack(spacing: 0) {
            withOptionalComments(column)

            if !questionGroups.isEmpty {
                Divider()
                DesignQuestionsPanel(groups: questionGroups)
                    .frame(width: 320)
            }
        }
    }

    private var column: MarkdownDocumentColumn {
        MarkdownDocumentColumn(
            title: title,
            repoLabel: repoLabel,
            subtitle: subtitle,
            webURL: webURL,
            source: source,
            loadError: loadError,
            baseURL: repositoryContext?.documentURL.deletingLastPathComponent() ?? baseURL,
            documentURL: repositoryContext?.documentURL ?? documentURL,
            initialFragment: initialFragment,
            projectShortID: projectShortID,
            clickStartTime: clickStartTime,
            collapsedByDefaultHeadings: collapsedByDefaultHeadings,
            compact: compact,
            preparedDocument: preparedDocument,
            localizesDates: localizesDates || LocalizedMarkdown.applies(toArtifactKind: artifact?.kind),
            onToggleTask: onToggleTask
        )
    }

    /// Attaches `.withComments` only when enabled. The comment modifier injects
    /// the `commentedAnchors` / `commentFlashAnchor` environment the column's
    /// render core reads, and builds the collapsed-by-default sidebar/rail to the
    /// column's right.
    @ViewBuilder
    private func withOptionalComments(_ column: MarkdownDocumentColumn) -> some View {
        if commentsEnabled {
            column.withComments(artifact: artifact, source: source, baseURL: baseURL)
        } else {
            column
        }
    }
}

/// Test-only probe: `DocumentStructuredText` records its chunk index on
/// appear so a hosting test can observe that `LazyVStack` instantiates
/// only on-screen sections. Production callers leave this nil.
@MainActor
final class MarkdownChunkAppearProbe {
    private(set) var appeared: Set<Int> = []
    var columnAppearGenerations: [Int] = []
    /// Exact-local-time help of each chunk that appeared; non-empty entries
    /// mark chunks whose instants were localized.
    var appearedDateHelp: [String] = []
    /// The text each appeared chunk's parser renders, by chunk index.
    private(set) var shownText: [Int: String] = [:]
    func record(_ index: Int, shown: String) {
        appeared.insert(index)
        shownText[index] = shown
    }
}

private struct MarkdownChunkAppearProbeKey: EnvironmentKey {
    static var defaultValue: MarkdownChunkAppearProbe? { nil }
}

extension EnvironmentValues {
    var markdownChunkAppearProbe: MarkdownChunkAppearProbe? {
        get { self[MarkdownChunkAppearProbeKey.self] }
        set { self[MarkdownChunkAppearProbeKey.self] = newValue }
    }
}

/// Optional callback fired when the document's first chunk (plain or collapsed)
/// appears. Generic hook so callers can measure click-to-content time without
/// the renderer knowing about them.
struct MarkdownFirstChunkAppearance: Equatable {
    let signpost: NavigatorBriefSwitchSignpost
    let documentID: String

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.signpost === rhs.signpost && lhs.documentID == rhs.documentID
    }

    @MainActor func callAsFunction() {
        signpost.end(documentID: documentID)
    }
}

private struct MarkdownFirstChunkAppearKey: EnvironmentKey {
    static var defaultValue: MarkdownFirstChunkAppearance? { nil }
}

extension EnvironmentValues {
    var markdownFirstChunkAppear: MarkdownFirstChunkAppearance? {
        get { self[MarkdownFirstChunkAppearKey.self] }
        set { self[MarkdownFirstChunkAppearKey.self] = newValue }
    }
}

/// The scrolling document column: find bar, rich header, and the shared markdown
/// render core, over the tokenized document ground. Reads the comment
/// environment injected by an enclosing `.withComments()` (when present) and
/// feeds both comment and search highlights to the parser. Kept as a single view
/// (rather than split render-core / find-bar subviews) because highlight
/// generation, `findState`, and `StructuredText` must coordinate re-parses in
/// one place — StructuredText only re-parses when its markup string changes,
/// not when the parser instance is swapped.
private struct MarkdownDocumentColumn: View {
    let title: String
    let repoLabel: String?
    let subtitle: String?
    let webURL: String?
    let source: String
    let loadError: String?
    let baseURL: URL?
    let documentURL: URL?
    let initialFragment: String?
    @Environment(\.openWindow) private var openWindow
    @Environment(\.markdownFirstChunkAppear) private var firstChunkAppear
    @Environment(\.markdownChunkAppearProbe) private var columnProbe
    @Environment(\.markdownRepositoryContext) private var repositoryContext
    let projectShortID: String
    let clickStartTime: Date?
    let collapsedByDefaultHeadings: Set<String>
    var compact: Bool = false
    var preparedDocument: PreparedMarkdownDocument? = nil
    var localizesDates = false
    var onToggleTask: MarkdownTaskToggleHandler? = nil

    @Environment(\.commentedAnchors) private var commentedAnchors
    @Environment(\.commentFlashAnchor) private var commentFlashAnchor
    @Environment(\.suppressTypeToComment) private var suppressTypeToComment

    /// ⌘F find-in-document state, scoped to this viewer's lifetime.
    @StateObject private var findState = MarkdownFindState()
    /// Stable across re-renders via `@State` (a plain stored `let`/`var` would be
    /// reinitialized — losing the captured `NSScrollView` — every time SwiftUI
    /// reconstructs this view struct).
    @State private var scrollController = MarkdownScrollController()
    @FocusState private var findFieldFocused: Bool
    /// Headings (from `collapsedByDefaultHeadings`) the user has manually
    /// expanded, keyed by exact heading text. Everything named in
    /// `collapsedByDefaultHeadings` starts collapsed — i.e. absent here;
    /// toggling a section adds/removes its heading text.
    @State private var expandedSections: Set<String> = []
    @State private var headingTarget: Int?

    /// Bumped when comment or find highlights change. Threaded into each
    /// chunk's markup via `MarkdownHighlightRefreshParser` so StructuredText
    /// re-parses in place — it only watches the markup string, not the parser
    /// instance. Must not be used as a SwiftUI `.id()`: that tears down the
    /// whole parsed tree and resets scroll.
    @State private var highlightGeneration: Int = 0
    /// Heading-split chunks of `source`, refreshed only when `source` or
    /// `collapsedByDefaultHeadings` changes — not on every `body` evaluation.
    @State private var cachedChunks: [MarkdownDocumentChunk]? = nil
    @State private var cachedChunkSource: String? = nil
    @State private var cachedChunkHeadings: Set<String>? = nil
    @State private var cachedDocumentMeasure: CGFloat? = nil
    @State private var findCorpusKey: PreparedMarkdownKey? = nil
    @State private var parseTiming = MarkdownInitialLayoutTiming()
    /// Per-chunk comment-anchor partition, memoized across `body` evaluations.
    @State private var commentAnchorMapCache = MarkdownCommentAnchorMap.Cache()
    @State private var parsedDocumentCache = MarkdownParsedDocument.Cache()

    private var currentPreparedKey: PreparedMarkdownKey {
        PreparedMarkdownKey(
            source: source,
            collapsedHeadings: collapsedByDefaultHeadings,
            baseURL: baseURL
        )
    }

    private var matchingPrepared: PreparedMarkdownDocument? {
        guard let preparedDocument,
              preparedDocument.key.source == source,
              preparedDocument.key.collapsedHeadings == collapsedByDefaultHeadings,
              preparedDocument.key.baseURL == baseURL else { return nil }
        return preparedDocument
    }

    /// Tokenized document ground, applied to the scrolling column only, so a
    /// sibling comment sidebar / questions panel keeps `windowBackgroundColor`.
    private var viewerBackground: DynamicColor {
        BossMarkdownPalette.ground
    }

    private var viewerForeground: DynamicColor {
        BossMarkdownPalette.ink
    }

    /// What a checkbox in this column calls: it adds the source the item's line
    /// number was read from.
    private var taskToggle: MarkdownTaskToggle? {
        guard let onToggleTask else { return nil }
        let seen = source
        return MarkdownTaskToggle { line, checked in onToggleTask(line, checked, seen) }
    }

    var body: some View {
        let horizontalPadding = compact ? MarkdownDocumentLayout.compactHorizontalPadding : MarkdownDocumentLayout.horizontalPadding
        let verticalPadding = compact ? MarkdownDocumentLayout.compactVerticalPadding : MarkdownDocumentLayout.verticalPadding
        let documentMeasure = matchingPrepared?.documentMeasure ?? cachedDocumentMeasure ?? MarkdownDocumentMeasure.forSource(source)
        VStack(spacing: 0) {
            if findState.isActive {
                MarkdownFindBar(state: findState, isFocused: $findFieldFocused, onClose: closeFindBar)
                Divider().overlay(BossMarkdownPalette.hairline)
            }
            ScrollView {
                // LazyVStack must be the ScrollView's document content. Nesting
                // it inside a regular VStack would ask it for a full ideal
                // height and instantiate every chunk, which is the stall this
                // view is trying to avoid.
                LazyVStack(alignment: .leading, spacing: 0) {
                    // Chrome rows stay at the readable measure even when the
                    // document column widens for a table, and are centered
                    // on that same axis, so the title row and rule share the
                    // prose's centered column instead of hugging the wide
                    // document column's left edge. Stack spacing is 0 so
                    // `MarkdownChunkTopSpacing` owns the whole inter-chunk
                    // gap; the 12pt that used to live on the stack is
                    // explicit padding on these two chrome rows.
                    if !compact {
                        header
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .frame(maxWidth: MarkdownDocumentMeasure.proseContent)
                            .frame(maxWidth: .infinity, alignment: .center)
                            .padding(.bottom, 12)
                        Divider()
                            .overlay(BossMarkdownPalette.hairline)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .frame(maxWidth: MarkdownDocumentMeasure.proseContent)
                            .frame(maxWidth: .infinity, alignment: .center)
                            .padding(.bottom, 12)
                    }
                    if let loadError {
                        loadErrorView(loadError)
                    }
                    // ForEach is a direct LazyVStack child (not nested inside
                    // a @ViewBuilder conditional with the error branch) so
                    // the stack can instantiate only on-screen chunks.
                    ForEach(loadError == nil ? renderedChunks : []) { entry in
                        chunkView(entry)
                            .id(entry.id)
                            // Applied per chunk so BossMarkdownTheme does not wrap the
                            // ForEach as a single non-lazy child of LazyVStack.
                            .bossMarkdown()
                            .environment(\.markdownProseMeasure, MarkdownDocumentMeasure.proseContent)
                            .environment(\.markdownEditorialStyle, true)
                            .onGeometryChange(for: Bool.self) { proxy in
                                proxy.size.height > DocumentStructuredText.placeholderHeight
                            } action: { hasHeight in
                                if hasHeight {
                                    recordInitialParseIfNeeded(
                                        durationMs: parseTiming.heightMeasured(true, canLog: !projectShortID.isEmpty)
                                    )
                                }
                            }
                    }
                }
                .scrollTargetLayout()
                .padding(.horizontal, horizontalPadding)
                .padding(.vertical, verticalPadding)
                .frame(maxWidth: documentMeasure)
                .frame(maxWidth: .infinity)
                .background(MarkdownScrollViewCapture(controller: scrollController))
            }
            .scrollPosition(id: $headingTarget, anchor: .top)
            .environment(\.markdownTaskToggle, taskToggle)
            .environment(\.openURL, OpenURLAction { url in
                switch MarkdownLinkDestination.classify(url, documentURL: documentURL, baseURL: baseURL) {
                case .fragment(let fragment):
                    navigate(to: fragment)
                case .document(let url, let fragment):
                    if let repositoryContext {
                        repositoryContext.open(url, fragment)
                    } else {
                        var content = DesignRendererContent.forLocalFile(path: url.path)
                        content.fragment = fragment
                        openWindow(value: content)
                    }
                case .external:
                    return .systemAction
                case .ignored:
                    NSLog("Markdown link ignored: %@", url.absoluteString)
                }
                return .handled
            })
            .onChange(of: source) { _, _ in
                if let initialFragment { navigate(to: initialFragment) }
            }
            .onAppear {
                if let initialFragment { navigate(to: initialFragment) }
            }
            .background(viewerBackground)
            .foregroundStyle(viewerForeground)
        }
        .onAppear {
            // Geometry and appearance callbacks can arrive in either order.
            recordInitialParseIfNeeded(
                durationMs: parseTiming.viewAppeared(canLog: !projectShortID.isEmpty)
            )
            if matchingPrepared == nil {
                refreshCachedChunks(source: source, headings: collapsedByDefaultHeadings)
                highlightGeneration &+= 1
            }
            columnProbe?.columnAppearGenerations.append(highlightGeneration)
            if findState.isActive {
                syncFindState()
            }
        }
        .onChange(of: preparedDocument?.key) { _, _ in
            // StructuredText ignores parser-instance changes, so a chunk whose
            // text is unchanged but whose resolved attributes changed (for
            // example a reference-link definition elsewhere in the document)
            // only re-parses when its tagged markup changes.
            highlightGeneration &+= 1
        }
        .onChange(of: source) { _, newSource in
            highlightGeneration &+= 1
            findCorpusKey = nil
            if matchingPrepared == nil {
                refreshCachedChunks(source: newSource, headings: collapsedByDefaultHeadings)
            }
            if findState.isActive {
                syncFindState()
            }
        }
        .onChange(of: collapsedByDefaultHeadings) { _, headings in
            highlightGeneration &+= 1
            findCorpusKey = nil
            if matchingPrepared == nil {
                refreshCachedChunks(source: source, headings: headings)
            }
            if findState.isActive {
                syncFindState()
            }
        }
        .onChange(of: baseURL) { _, _ in
            highlightGeneration &+= 1
            findCorpusKey = nil
            if findState.isActive {
                syncFindState()
            }
        }
        .onChange(of: commentedAnchors) { _, _ in highlightGeneration &+= 1 }
        .onChange(of: commentFlashAnchor) { _, _ in highlightGeneration &+= 1 }
        .onChange(of: findState.navigationNonce) { _, _ in
            highlightGeneration &+= 1
            // Reveal a match that landed inside a still-collapsed section —
            // otherwise the find bar can report a hit whose highlight is
            // never in the view hierarchy to paint.
            if let heading = findState.currentCollapsibleHeadingToExpand {
                expandedSections.insert(heading)
            }
            guard findState.isActive, let fraction = findState.currentMatchScrollFraction else { return }
            scrollController.scrollToFraction(fraction)
        }
        // Hidden buttons for the standard macOS find shortcuts. ⌘⇧K (Add
        // Comment, WithCommentsModifier) doesn't collide with ⌘F/⌘G/⇧⌘G.
        // Next/Previous are disabled (rather than absent) while there's nothing
        // to navigate, so the keystroke falls through instead of being swallowed.
        .background {
            Group {
                Button("") { openFindBar() }
                    .keyboardShortcut("f", modifiers: .command)
                Button("") { findState.selectNext() }
                    .keyboardShortcut("g", modifiers: .command)
                    .disabled(!findState.isActive || findState.matches.isEmpty)
                Button("") { findState.selectPrevious() }
                    .keyboardShortcut("g", modifiers: [.command, .shift])
                    .disabled(!findState.isActive || findState.matches.isEmpty)
            }
            .frame(width: 0, height: 0)
            .hidden()
        }
    }

    private func recordInitialParseIfNeeded(durationMs: Int?) {
        guard let ms = durationMs, !projectShortID.isEmpty else { return }
        let bytes = source.utf8.count
        designDocTimingLog.info("phase=parse project=\(projectShortID, privacy: .public) duration_ms=\(ms, privacy: .public) bytes=\(bytes, privacy: .public)")
        if let clickStart = clickStartTime {
            let totalMs = Int(Date().timeIntervalSince(clickStart) * 1000)
            designDocTimingLog.info("phase=interactive project=\(projectShortID, privacy: .public) duration_ms=\(totalMs, privacy: .public)")
        }
    }

    @ViewBuilder
    private var header: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(title)
                    .font(.system(.title3, design: .default).weight(.semibold))
                    .foregroundStyle(BossMarkdownPalette.ink)
                    .tracking(-0.2)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
                Spacer(minLength: 12)
                if let url = githubURL {
                    Link(destination: url) {
                        Label("Open on GitHub", systemImage: "arrow.up.right.square")
                            .font(.callout)
                            .foregroundStyle(BossMarkdownPalette.accent)
                    }
                    .buttonStyle(.link)
                    .accessibilityIdentifier("markdown-doc-github-link")
                    .help(url.absoluteString)
                }
            }
            if hasSubtitleRow {
                HStack(spacing: 8) {
                    if let repoLabel, !repoLabel.isEmpty {
                        Text(repoLabel)
                            .font(.caption.monospaced())
                            .foregroundStyle(BossMarkdownPalette.muted)
                            .textSelection(.enabled)
                    }
                    if let subtitle, !subtitle.isEmpty {
                        Text(subtitle)
                            .font(.caption.monospaced())
                            .foregroundStyle(BossMarkdownPalette.muted)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .help(subtitle)
                            .textSelection(.enabled)
                    }
                }
            }
        }
    }

    private func navigate(to fragment: String) {
        guard let index = MarkdownHeadingAnchors.chunkIndex(for: fragment, source: source) else {
            NSLog("Markdown heading not found: %@", fragment)
            return
        }
        if case .collapsible(let heading, _) = documentChunks[index] {
            expandedSections.insert(heading)
        }
        // Re-selecting a heading must also work after scrolling within its section.
        headingTarget = nil
        DispatchQueue.main.async { headingTarget = index }
    }

    private var hasSubtitleRow: Bool {
        (repoLabel?.isEmpty == false) || (subtitle?.isEmpty == false)
    }

    private var githubURL: URL? {
        guard let webURL, !webURL.isEmpty else { return nil }
        return URL(string: webURL)
    }

    @ViewBuilder
    private func loadErrorView(_ loadError: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(loadError)
                .foregroundStyle(BossMarkdownPalette.alert)
                .font(.callout)
                .textSelection(.enabled)
            if let url = githubURL {
                Link("Open on GitHub instead", destination: url)
                    .font(.callout)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder
    private func chunkView(_ entry: RenderedMarkdownChunk) -> some View {
        chunkContent(entry)
            .onAppear {
                columnProbe?.appearedDateHelp.append(entry.dateHelp)
                if entry.id == 0 { firstChunkAppear?() }
            }
    }

    @ViewBuilder
    private func chunkContent(_ entry: RenderedMarkdownChunk) -> some View {
        switch entry.chunk {
        case .plain(let text):
            DocumentStructuredText(
                text: text,
                parser: entry.parser,
                highlightGeneration: highlightGeneration,
                chunkIndex: entry.id,
                projectionStartOffset: entry.projectionStartOffset,
                projectionEndOffset: entry.projectionEndOffset
            )
            .modifier(MarkdownChunkTopSpacing(isFirst: entry.id == 0, editorialTop: entry.editorialTopSpacing))
            .modifier(ExactDateHelp(entry.dateHelp))
        case .collapsible(let heading, let body):
            CollapsibleMarkdownSection(
                heading: heading,
                sectionBody: body,
                parser: entry.parser,
                highlightGeneration: highlightGeneration,
                chunkIndex: entry.id,
                projectionStartOffset: entry.projectionStartOffset,
                projectionEndOffset: entry.projectionEndOffset,
                isExpanded: expandedSectionsBinding(for: heading)
            )
            .modifier(ExactDateHelp(entry.dateHelp))
        }
    }

    private func expandedSectionsBinding(for heading: String) -> Binding<Bool> {
        Binding(
            get: { expandedSections.contains(heading) },
            set: { expanded in
                if expanded {
                    expandedSections.insert(heading)
                } else {
                    expandedSections.remove(heading)
                }
            }
        )
    }

    /// Splits `source` into chunks (see `MarkdownHeadingSections`) and builds
    /// each chunk's parser around cached, document-scoped content. Highlight
    /// wrappers can be rebuilt without resolving Markdown again.
    private var renderedChunks: [RenderedMarkdownChunk] {
        let chunks: [MarkdownDocumentChunk]
        let parsed: [AttributedString]
        let spacings: [CGFloat]?
        if let prepared = matchingPrepared {
            chunks = prepared.chunks
            parsed = prepared.parsed
            spacings = prepared.editorialTopSpacings
        } else {
            chunks = documentChunks
            parsed = parsedDocumentCache.parse(source: source, chunks: chunks, baseURL: baseURL)
            spacings = nil
        }
        let anchorMap = commentAnchorMapCache.partition(
            source: source,
            headings: collapsedByDefaultHeadings,
            chunks: chunks,
            parsed: parsed,
            highlighted: commentedAnchors,
            flashing: commentFlashAnchor,
            baseURL: baseURL
        )
        let sections = MarkdownHeadingSections.sections(
            in: source,
            collapsibleHeadings: collapsedByDefaultHeadings
        )
        var cursor = source.startIndex
        var projectionCursor = 0
        let chunkProjectionRanges: [Range<Int>?] = chunks.indices.map { index in
            guard index < sections.count else { return nil }
            let sectionStart = sections[index].range.lowerBound
            if sectionStart > cursor {
                let skipped = String(source[cursor..<sectionStart])
                let skippedShown: String
                if localizesDates,
                   let parsedSkipped = try? AttributedStringMarkdownParser.markdown(baseURL: baseURL)
                       .attributedString(for: skipped)
                {
                    skippedShown = String(LocalizedMarkdown(parsedSkipped).content.characters)
                } else {
                    skippedShown = CommentProjection.plainText(for: skipped, baseURL: baseURL)
                }
                projectionCursor += skippedShown.count
            }
            let start = projectionCursor
            let shownText: String
            if localizesDates {
                shownText = String(LocalizedMarkdown(parsed[index]).content.characters)
            } else {
                shownText = String(parsed[index].characters)
            }
            projectionCursor += shownText.count
            let end = projectionCursor
            cursor = sections[index].range.upperBound
            return start..<end
        }
        return chunks.enumerated().map { index, chunk in
            let localized = localizesDates ? LocalizedMarkdown(parsed[index]) : nil
            return RenderedMarkdownChunk(
                id: index,
                chunk: chunk,
                editorialTopSpacing: spacings?[index] ?? MarkdownEditorialMetrics.chunkTopSpacing(for: parsed[index]),
                parser: markdownParser(
                    forChunkAt: index,
                    content: parsed[index],
                    anchors: index < anchorMap.count ? anchorMap[index] : .empty
                ),
                dateHelp: localized?.help ?? "",
                projectionStartOffset: chunkProjectionRanges[index]?.lowerBound,
                projectionEndOffset: chunkProjectionRanges[index]?.upperBound
            )
        }
    }

    private var documentChunks: [MarkdownDocumentChunk] {
        if let prepared = matchingPrepared {
            return prepared.chunks
        }
        if let cachedChunks,
           cachedChunkSource == source,
           cachedChunkHeadings == collapsedByDefaultHeadings {
            return cachedChunks
        }
        return MarkdownHeadingSections.chunks(in: source, collapsibleHeadings: collapsedByDefaultHeadings)
    }

    private func refreshCachedChunks(source: String, headings: Set<String>) {
        cachedChunks = MarkdownHeadingSections.chunks(in: source, collapsibleHeadings: headings)
        cachedChunkSource = source
        cachedChunkHeadings = headings
        cachedDocumentMeasure = MarkdownDocumentMeasure.forSource(source)
    }

    private func syncFindState() {
        let key = currentPreparedKey
        guard findCorpusKey != key else { return }
        let chunks: [MarkdownDocumentChunk]
        let parsed: [AttributedString]
        if let prepared = matchingPrepared {
            chunks = prepared.chunks
            parsed = prepared.parsed
        } else {
            chunks = documentChunks
            parsed = parsedDocumentCache.parse(source: source, chunks: chunks, baseURL: baseURL)
        }
        // Find searches what is on screen.
        findState.updatePrepared(
            chunks: chunks,
            parsed: localizesDates ? parsed.map { LocalizedMarkdown($0).content } : parsed)
        findCorpusKey = key
    }

    /// Builds the parser for one rendered chunk: comment highlights already
    /// resolved against the whole-document projection and clipped to this
    /// chunk (see `MarkdownCommentAnchorMap`), plus search-match highlighting
    /// for exactly that chunk's own matches, read directly from `findState`.
    /// `baseURL` is threaded through the comment-highlighting base so
    /// relative links/images resolve.
    private func markdownParser(
        forChunkAt index: Int,
        content: AttributedString,
        anchors: MarkdownCommentAnchorMap.ChunkAnchors
    ) -> any MarkupParser {
        var base: any MarkupParser
        if anchors.highlighted.isEmpty && anchors.flashing == nil {
            base = ParsedMarkdownChunkParser(content: content)
        } else {
            base = HighlightingMarkdownParser(
                highlightedAnchors: anchors.highlighted,
                flashingAnchor: anchors.flashing,
                baseURL: baseURL,
                parsedContent: content
            )
        }
        if localizesDates {
            base = LocalizingMarkdownParser(inner: base)
        }
        guard findState.isActive, !findState.query.isEmpty else { return base }
        let (matches, currentLocalIndex) = findState.chunkMatches(index)
        guard !matches.isEmpty else { return base }
        return SearchHighlightingMarkdownParser(inner: base, matches: matches, currentMatchIndex: currentLocalIndex)
    }

    private func openFindBar() {
        syncFindState()
        findState.open()
        findFieldFocused = true
    }

    private func closeFindBar() {
        findState.close()
        findFieldFocused = false
        suppressTypeToComment.wrappedValue = false
    }
}

// MARK: - Collapsible sections

/// Heading text(s) `ChatViewModel.openTaskDescription` passes as
/// `MarkdownDocumentChrome.collapsedByDefaultHeadings` when opening a work
/// item whose description carries the engine's review-findings boilerplate.
/// `hardRule` must stay byte-for-byte identical to `REVISION_HARD_RULE_HEADING`
/// in `tools/boss/engine/pr-review/src/render.rs` — the heading
/// `render_revision_instructions` emits (after stripping the `## ` marker).
/// That Rust constant's doc comment carries the matching half of this
/// cross-language contract. A mismatch here doesn't corrupt anything a
/// worker reads (this constant never touches `task.description`); it just
/// silently stops the boilerplate from collapsing.
enum RevisionBriefCollapsibleHeadings {
    static let hardRule = "HARD RULE: no punting — do the actual work"

    /// The headings to fold by default for a work item whose description is
    /// `markdown`: `[hardRule]` when the description contains that exact
    /// heading as a real markdown heading line, otherwise empty.
    ///
    /// Detection is structural — the heading line itself, which both engine
    /// producers emit through the same `render_revision_instructions`
    /// template — and deliberately NOT keyed on `task.kind` or on the prose
    /// around the heading. A pre-merge findings brief is a `revision`, but
    /// the engine's post-merge follow-up (the same rendering behind a
    /// provenance preamble) is a `followup`, and a kind gate is exactly what
    /// left the latter rendering the boilerplate fully expanded. Keying on
    /// the heading means any future producer that reuses the template
    /// collapses the same way, and a description without the boilerplate
    /// (a human-written chore, a revision with a rewritten description)
    /// renders exactly as it always has.
    static func collapsedByDefault(in markdown: String) -> Set<String> {
        guard markdown.contains(hardRule) else { return [] }
        return MarkdownHeadingSections.containsHeading(hardRule, in: markdown) ? [hardRule] : []
    }
}

/// One chunk of a rendered markdown document: either ordinary content
/// (rendered exactly as `StructuredText` always has) or a heading-delimited
/// section a caller has opted into folding — see
/// `MarkdownDocumentChrome.collapsedByDefaultHeadings`.
enum MarkdownDocumentChunk: Equatable {
    case plain(String)
    case collapsible(heading: String, body: String)

    /// The text this chunk actually renders through its own parser — the
    /// full text for `.plain`, or just the body for `.collapsible` (never
    /// the heading label, which renders as a separate plain `Text`). This is
    /// also the exact corpus `MarkdownFindState` searches, so the counting
    /// corpus and the highlighting corpus can never drift apart.
    var renderedText: String {
        switch self {
        case .plain(let text): return text
        case .collapsible(_, let body): return body
        }
    }
}

/// One entry of `MarkdownDocumentColumn.renderedChunks`: a chunk paired with
/// the parser built for its own text. `Identifiable` via document order so
/// `ForEach` doesn't need `Equatable` on `any MarkupParser`.
private struct RenderedMarkdownChunk: Identifiable {
    let id: Int
    let chunk: MarkdownDocumentChunk
    let editorialTopSpacing: CGFloat
    let parser: any MarkupParser
    let dateHelp: String
    var projectionStartOffset: Int? = nil
    var projectionEndOffset: Int? = nil
}

/// Splits a markdown source into one `MarkdownDocumentChunk` per heading
/// so each section can be its own `StructuredText` (bounding layout
/// recursion and making `LazyVStack` effective). Headings whose exact text
/// (level markers and surrounding whitespace stripped) appears in
/// `collapsibleHeadings` become `.collapsible`. A collapsible body runs
/// until the next heading of any level, so nested headings stay visible
/// as their own sections. Other top-level headings start `.plain` chunks
/// with their heading line.
/// A pure function over `String` —
/// no Textual/StructuredText involvement — because Textual's block rendering
/// has no supported hook for grouping or hiding a run of blocks (see the
/// `HeadingStyle`/`BlockStyleConfiguration` types in `BossMarkdownStyle.swift`:
/// each block is styled in isolation, with no source range or sibling
/// awareness). Splitting the *source text* before it ever reaches
/// `StructuredText`, and rendering each collapsible chunk as its own
/// `StructuredText` behind a native SwiftUI disclosure control bounds layout.
/// `MarkdownParsedDocument` parses the full source first and partitions its
/// attributed content by these same source ranges, preserving document-wide
/// reference definitions.
enum MarkdownHeadingSections {
    /// Fold a heading through the next heading of any level. Nested headings
    /// stay outside the fold as their own sections, so a default-collapsed
    /// boilerplate heading does not hide the findings that follow it.
    static func chunks(
        in source: String,
        collapsibleHeadings: Set<String>
    ) -> [MarkdownDocumentChunk] {
        sections(
            in: source,
            collapsibleHeadings: collapsibleHeadings
        ).map { section in
            let text = String(source[section.range])
            if let heading = section.heading {
                return .collapsible(heading: heading, body: text)
            }
            return .plain(text)
        }
    }

    static func sections(
        in source: String,
        collapsibleHeadings: Set<String>
    ) -> [(heading: String?, range: Range<String.Index>)] {
        sections(
            in: source,
            headings: headingLines(in: source),
            collapsibleHeadings: collapsibleHeadings
        )
    }

    static func sections(
        in source: String,
        headings: [HeadingLine],
        collapsibleHeadings: Set<String>
    ) -> [(heading: String?, range: Range<String.Index>)] {
        guard !headings.isEmpty else { return [(nil, source.startIndex..<source.endIndex)] }
        var sections: [(heading: String?, range: Range<String.Index>)] = []
        if let first = headings.first, first.lineRange.lowerBound > source.startIndex {
            sections.append((nil, source.startIndex..<first.lineRange.lowerBound))
        }
        var i = 0
        while i < headings.count {
            let heading = headings[i]
            let next = i + 1
            let end = next < headings.count ? headings[next].lineRange.lowerBound : source.endIndex
            if collapsibleHeadings.contains(heading.text) {
                sections.append((heading.text, heading.lineRange.upperBound..<end))
            } else {
                sections.append((nil, heading.lineRange.lowerBound..<end))
            }
            i = next
        }
        return sections
    }

    /// Whether `source` contains a top-level Markdown heading whose rendered
    /// text is `text`. Uses
    /// the same heading scan as `chunks(in:collapsibleHeadings:)`, so a
    /// heading this reports present is one that scan will fold — and a
    /// look-alike inside a fenced code block counts for neither.
    static func containsHeading(_ text: String, in source: String) -> Bool {
        headingLines(in: source).contains { $0.text == text }
    }

    struct HeadingLine {
        let text: String
        /// Spans the heading's own line, INCLUDING its trailing newline (or
        /// through end-of-source if the heading is the last line) — so a
        /// section's body starts exactly at `lineRange.upperBound`.
        let lineRange: Range<String.Index>
    }

    private final class HeadingIndex {
        let headings: [HeadingLine]
        init(_ headings: [HeadingLine]) { self.headings = headings }
    }

    // NSCache supports concurrent access; entries are immutable and bounded so
    // find updates and default-fold detection reuse the same structural scan.
    nonisolated(unsafe) private static let headingCache: NSCache<NSString, HeadingIndex> = {
        let cache = NSCache<NSString, HeadingIndex>()
        cache.countLimit = 32
        cache.totalCostLimit = 4 * 1024 * 1024
        return cache
    }()

    static func headingLines(in source: String) -> [HeadingLine] {
        let key = source as NSString
        if let cached = headingCache.object(forKey: key) { return cached.headings }
        let headings = parseHeadingLines(in: source)
        headingCache.setObject(HeadingIndex(headings), forKey: key, cost: source.utf8.count)
        return headings
    }

    /// Use the CommonMark block tree so headings inside lists, block quotes,
    /// and fenced code cannot split a top-level paragraph or container.
    private static func parseHeadingLines(in source: String) -> [HeadingLine] {
        guard let document = try? AttributedString(
            markdown: source, options: .init(appliesSourcePositionAttributes: true)
        ) else { return [] }
        let starts = lineStarts(in: source)
        return extractHeadingLines(from: document, in: source, lineStarts: starts)
    }

    static func extractHeadingLines(
        from document: AttributedString,
        in source: String,
        lineStarts starts: [String.Index]
    ) -> [HeadingLine] {
        var results: [HeadingLine] = []
        for (intent, range) in document.runs[\.presentationIntent] {
            guard let intent, intent.components.count == 1,
                  case .header(_) = intent.components[0].kind else { continue }
            let content = document[range]
            let positions = content.runs.compactMap(\.markdownSourcePosition)
            guard let first = positions.first, let last = positions.last,
                  first.startLine > 0, last.endLine <= starts.count else { continue }
            let start = starts[first.startLine - 1]
            var endLine = last.endLine
            // Setext heading source positions cover the title, not its underline.
            let titleEnd = first.startLine < starts.count ? starts[first.startLine] : source.endIndex
            let titleLine = String(source[start..<titleEnd])
            let isATX = titleLine.range(of: #"^ {0,3}#{1,6}(?:[ \t\r\n]|$)"#, options: .regularExpression) != nil
            if endLine < starts.count, !isATX {
                let nextEnd = endLine + 1 < starts.count ? starts[endLine + 1] : source.endIndex
                let underline = source[starts[endLine]..<nextEnd].trimmingCharacters(in: .whitespacesAndNewlines)
                if !underline.isEmpty && (underline.allSatisfy { $0 == "=" } || underline.allSatisfy { $0 == "-" }) {
                    endLine += 1
                }
            }
            let end = endLine < starts.count ? starts[endLine] : source.endIndex
            results.append(HeadingLine(text: String(content.characters), lineRange: start..<end))
        }
        return results
    }

    /// CommonMark source positions count CRLF as one line ending.
    static func lineStarts(in source: String) -> [String.Index] {
        var starts = [source.startIndex]
        for index in source.indices where source[index] == "\n" || source[index] == "\r" || source[index] == "\r\n" {
            starts.append(source.index(after: index))
        }
        return starts
    }
}

/// AppKit marker view carrying a chunk's index and authoritative character
/// range in the document's shown projection (including collapsed and
/// unmounted chunks), so `CommentLayer` maps selections to the exact chunk
/// without text-searching the whole document.
final class MarkdownChunkRangeMarkerNSView: NSView {
    var chunkIndex: Int = 0
    var projectionStartOffset: Int?
    var projectionEndOffset: Int?

    override func hitTest(_ point: NSPoint) -> NSView? { nil }
}

private struct MarkdownChunkRangeMarker: NSViewRepresentable {
    let chunkIndex: Int
    let projectionStartOffset: Int?
    let projectionEndOffset: Int?

    func makeNSView(context: Context) -> MarkdownChunkRangeMarkerNSView {
        let view = MarkdownChunkRangeMarkerNSView()
        view.chunkIndex = chunkIndex
        view.projectionStartOffset = projectionStartOffset
        view.projectionEndOffset = projectionEndOffset
        return view
    }

    func updateNSView(_ nsView: MarkdownChunkRangeMarkerNSView, context: Context) {
        nsView.chunkIndex = chunkIndex
        nsView.projectionStartOffset = projectionStartOffset
        nsView.projectionEndOffset = projectionEndOffset
    }
}

/// One on-screen `StructuredText` for a document chunk. StructuredText
/// re-parses only when its markup string changes, so highlight updates
/// (comments, find) are expressed by tagging the markup with
/// `highlightGeneration` and stripping that tag inside the parser — never
/// by `.id()`, which would discard the parsed tree and reset scroll.
private struct DocumentStructuredText: View {
    nonisolated static let placeholderHeight: CGFloat = 1

    let text: String
    let parser: any MarkupParser
    let highlightGeneration: Int
    var chunkIndex: Int = 0
    var projectionStartOffset: Int? = nil
    var projectionEndOffset: Int? = nil
    @Environment(\.markdownChunkAppearProbe) private var appearProbe

    var body: some View {
        StructuredText(
            MarkdownHighlightRefreshParser.tagged(text, generation: highlightGeneration),
            parser: MarkdownHighlightRefreshParser(inner: parser)
        )
        .textual.textSelection(.enabled)
        .frame(maxWidth: .infinity, alignment: .leading)
        // StructuredText starts empty and parses on appearance. Keep that
        // initial row visible to LazyVStack so a short document can mount and
        // publish its parsed content without an unrelated state change.
        .frame(minHeight: Self.placeholderHeight, alignment: .topLeading)
        .background(
            MarkdownChunkRangeMarker(
                chunkIndex: chunkIndex,
                projectionStartOffset: projectionStartOffset,
                projectionEndOffset: projectionEndOffset
            )
        )
        .onAppear {
            appearProbe?.record(
                chunkIndex,
                shown: (try? parser.attributedString(for: text)).map { String($0.characters) } ?? "")
        }
    }
}

/// Restores the heading top-spacing that `BlockVStack` would have applied
/// between the previous section's last block and this chunk's first heading.
/// The enclosing `LazyVStack` uses spacing 0 so this modifier owns the whole
/// inter-chunk gap. Collapsible chunks already pad themselves; this is only
/// for `.plain` chunks after the first.
private struct MarkdownChunkTopSpacing: ViewModifier {
    let isFirst: Bool
    let editorialTop: CGFloat
    @Environment(\.markdownEditorialStyle) private var isEditorial
    @ScaledMetric(relativeTo: .body) private var bodySize: CGFloat = BossHeadingStyle.bodyPointSize

    func body(content: Content) -> some View {
        if isFirst {
            content
        } else {
            content.padding(.top, topGap)
        }
    }

    private var topGap: CGFloat {
        if isEditorial {
            return bodySize * editorialTop
        }
        return BossHeadingStyle.headingBlockSpacingTop
    }
}

/// StructuredText ignores parser-instance changes. A trailing nonce is
/// appended to the markup so `onChange(of: markup)` fires, then stripped
/// here so comment/search character offsets stay aligned with the real
/// source and the nonce never renders.
@MainActor
struct MarkdownHighlightRefreshParser: MarkupParser {
    let inner: any MarkupParser

    static let marker = "\n\n<!--boss-md-refresh:"

    func attributedString(for input: String) throws -> AttributedString {
        try inner.attributedString(for: Self.stripNonce(from: input))
    }

    static func stripNonce(from input: String) -> String {
        guard let range = input.range(of: marker, options: .backwards),
              input.hasSuffix("-->")
        else { return input }
        return String(input[..<range.lowerBound])
    }

    static func tagged(_ source: String, generation: Int) -> String {
        guard generation != 0 else { return source }
        return source + "\(marker)\(generation)-->"
    }
}

/// A heading-delimited section of a markdown document that folds behind a
/// disclosure affordance. Used only where a caller explicitly opts a
/// heading in via `MarkdownDocumentChrome.collapsedByDefaultHeadings`. The
/// heading text always renders as the summary label — so the section is
/// never invisible, and the collapsed state always names what's hidden
/// (never a bare triangle) — but deliberately at quiet, near-body
/// prominence rather than the source's real H2 size/weight: this is a
/// disclosure control the reader is meant to skip, not a section title
/// competing with the `###` findings nested beneath it. Styling it off the
/// heading level it happens to be built from (rather than shrinking H2s in
/// general) is the point — ordinary document H2s stay at full size.
private struct CollapsibleMarkdownSection: View {
    let heading: String
    let sectionBody: String
    let parser: any MarkupParser
    var highlightGeneration: Int = 0
    var chunkIndex: Int = -1
    var projectionStartOffset: Int? = nil
    var projectionEndOffset: Int? = nil
    @Binding var isExpanded: Bool
    @Environment(\.markdownEditorialStyle) private var isEditorial
    @ScaledMetric(relativeTo: .body) private var bodySize: CGFloat = BossHeadingStyle.bodyPointSize

    private var hiddenLineCount: Int {
        max(sectionBody.split(separator: "\n", omittingEmptySubsequences: true).count, 1)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            toggleButton
            Rectangle()
                .fill(BossMarkdownPalette.hairline)
                .frame(height: 1)
            if isExpanded {
                DocumentStructuredText(
                    text: sectionBody,
                    parser: parser,
                    highlightGeneration: highlightGeneration,
                    chunkIndex: chunkIndex,
                    projectionStartOffset: projectionStartOffset,
                    projectionEndOffset: projectionEndOffset
                )
            }
        }
        .padding(.top, headingSpacing.top)
        .padding(.bottom, headingSpacing.bottom)
    }

    private var toggleButton: some View {
        FullRowDisclosureHeader(isExpanded: $isExpanded) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                headingLabel
                Spacer(minLength: 8)
                Text(isExpanded ? "Collapse" : "Collapsed — \(hiddenLineCount) lines hidden. Click to expand.")
                    .font(.caption)
                    .foregroundStyle(BossMarkdownPalette.muted)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("markdown-collapsible-section-toggle")
        .accessibilityLabel(
            isExpanded
                ? "Collapse \(heading)"
                : "Expand \(heading) — \(hiddenLineCount) lines hidden"
        )
    }

    @ViewBuilder
    private var headingLabel: some View {
        // Same fixed body-size tracking in both editorial and compact mode —
        // unlike a real heading, this control doesn't scale with document
        // typography, so it needs no `EditorialHeadingTracking` derivation.
        Text(heading)
            .font(.system(size: headingPointSize, weight: headingWeight))
            .foregroundStyle(BossMarkdownPalette.ink)
            .tracking(-0.3)
    }

    /// Fixed at body size regardless of editorial/compact mode or the
    /// source heading's level — a disclosure control reads as skippable
    /// exactly because it does NOT scale up with document heading size.
    private var headingPointSize: CGFloat {
        BossHeadingStyle.bodyPointSize
    }

    /// Semibold (not the heavier editorial H1/H2 weight) is enough to read
    /// as an interactive control label without competing with real headings.
    private var headingWeight: Font.Weight {
        .semibold
    }

    private var headingSpacing: (top: CGFloat, bottom: CGFloat) {
        guard isEditorial else {
            return (
                top: BossHeadingStyle.headingBlockSpacingTop,
                bottom: BossHeadingStyle.headingBlockSpacingBottom
            )
        }
        return (
            top: bodySize * MarkdownEditorialMetrics.disclosureControlSpacing.top,
            bottom: bodySize * MarkdownEditorialMetrics.disclosureControlSpacing.bottom
        )
    }
}
