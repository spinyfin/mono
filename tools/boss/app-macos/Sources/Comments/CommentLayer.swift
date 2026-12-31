@preconcurrency import AppKit
import os.log
import SwiftUI
import Textual

private let anchorLog = Logger(subsystem: "com.boss.app", category: "CommentPopupAnchor")
/// Stable category for window↔view coordinate-bridge instrumentation. Both the comment
/// popover anchor and the right-click context menu funnel their NSEvent.locationInWindow
/// through `windowPointToView(_:in:)`, which logs here. Keep these lines in place — they
/// are the regression tripwire for the SwiftUI/AppKit isFlipped mismatch that produced
/// the FOURTH-report top↔bottom mirror in the markdown viewer.
///
/// Stream live with:
///   log stream --predicate 'subsystem == "com.boss.markdown" AND category == "coordinates"' --style compact
private let coordLog = Logger(subsystem: "com.boss.markdown", category: "coordinates")

/// Owns the comment array for a single markdown viewer instance and
/// coordinates the selection → authoring → sidebar → highlight flow.
///
/// The layer is engine-backed: when [`configure`] is given an
/// artifact id and a [`CommentBackend`], comments load via `comments_list`,
/// persist via `comments_create`/`comments_dismiss`, re-anchor via
/// `comments_resolve`, and stay live via the `comments.artifact.*` subscription
/// — so they survive the viewer closing and the app restarting. Absent an
/// artifact (an artifact-less viewer, or a unit test), it degrades to the
/// Phase-1 in-memory behaviour so those surfaces keep working unchanged.
@MainActor
final class CommentLayer: NSObject, ObservableObject {
    @Published var comments: [Comment] = []
    @Published var isShowingPopover: Bool = false
    @Published var pendingQuotedText: String = ""
    /// Keystrokes that opened the form (type-to-comment) plus any further characters
    /// typed before the popover text view exists. `CommentPopover` seeds its body from
    /// this; once the text view is live, additional dead-window keystrokes are inserted
    /// directly into the `NSTextView` instead (see `forwardKeystrokeToPendingComment`).
    @Published var pendingTypeahead: String = ""
    /// Anchor of the comment just clicked in the sidebar; clears after the flash.
    @Published var flashingAnchor: CommentAnchor? = nil
    /// Soft-dismiss "show resolved" sidebar toggle (design § "Soft-dismiss").
    /// Resolved/orphaned comments are hidden from the active sidebar unless this
    /// is on; flipping it re-lists with `include_resolved`.
    @Published var showResolved: Bool = false {
        didSet { if showResolved != oldValue { reload() } }
    }

    /// Explicit focus-contention escape hatch for the markdown find bar
    /// (`MarkdownFindBar`). Both it and this layer's type-to-comment key
    /// monitor want to consume plain-letter keystrokes: the monitor normally
    /// gates on "does the current first responder have a selection," which
    /// is not sufficient once a *different* control (the find field) has
    /// focus but the document still has a stale selection underneath. While
    /// the find bar has focus it sets this true via `\.suppressTypeToComment`
    /// (threaded through `WithCommentsModifier`'s environment), which
    /// unconditionally short-circuits `shouldConsumeKeyEvent` below.
    var suppressTypeToComment: Bool = false

    // MARK: - Engine backing

    /// The artifact these comments attach to (`work_item` / `pr_doc`). Empty on
    /// the artifact-less in-memory path.
    private(set) var artifactKind: String = ""
    private(set) var artifactId: String = ""
    private(set) var guideVersionId: String?
    var openOriginalGuide: ((String) -> Void)?
    /// The raw markdown the viewer renders; the plain-text projection (for
    /// anchoring + `doc_version`) is derived from it.
    private var source: String = ""
    private var baseURL: URL? = nil
    /// The engine facade. `nil` ⇒ in-memory fallback.
    private weak var backend: (any CommentBackend)? = nil
    var draftStore = GuideCommentDrafts(directory: nil)

    var isReadOnly = false {
        didSet { if isReadOnly { resetAuthoringState() } }
    }
    /// Whether the full comment sidebar is shown. Collapsed by default; the
    /// rail's expand control and the sidebar's collapse control write this.
    /// Stays writable while the layer is read-only so resolved comments can
    /// still be reached via "Show resolved".
    @Published var sidebarExpanded = false
    /// True when this layer is persisting through the engine.
    var isEngineBacked: Bool { backend != nil && !artifactId.isEmpty }

    /// Occurrence index computed at selection time; consumed by addComment().
    var pendingOccurrenceIndex: Int = 0
    /// Exact character offset range in the shown projection captured directly
    /// from Textual's `TextSelectionModel` at selection time, when available.
    var pendingShownRange: Range<Int>? = nil
    /// Text that precedes the selection in the Textual NSTextInteractionView path,
    /// captured at mouseUp. Used to count prior occurrences of the quoted text.
    private var anchorTextBeforeSelection: String? = nil
    /// The comment form's explicitly-designated typing target. Keeping this separate
    /// from `anchorTextView` avoids relying on the hosting view's subview order.
    private weak var commentTextView: NSTextView?

    /// True while the popover is open and the comment text view has not yet been
    /// observed as first responder. `CommentTextEditor` re-asserts focus on each
    /// `updateNSView` while this is set — same pattern as the find bar's
    /// `@FocusState`, which re-asserts on subsequent renders rather than firing once.
    /// Cleared the first time `claimCommentTextFocus` observes a successful claim.
    var needsCommentTextFocus: Bool = false

    /// The engine's `[Revise]`-banner summary, fetched via `CommentsBannerState`
    /// alongside every `reload()`. `nil` until the first fetch lands, or always
    /// on the artifact-less fallback (no engine to fetch from) — [`bannerState`]
    /// derives locally from `comments` in that case.
    @Published private var fetchedBannerState: CommentsBannerState? = nil
    /// Transient feedback from the last `CommentsReviseDoc` reply, for the
    /// outcomes that don't already show up via a comment reload
    /// (`NoUnresolvedComments` / `AlreadyInFlight` / `NotApplicable` — a
    /// `Created` outcome is reflected by the topic-invalidation-triggered
    /// reload instead). Clears itself a few seconds after being set.
    @Published private(set) var reviseDocMessage: String? = nil
    /// Kind picked for a comment whose `CommentsSetIntent` call
    /// has not been answered yet, by comment id. The badge renders it with a
    /// trailing ellipsis; it is never copied onto the comment — the engine's
    /// `comment_result` echo (`applyCommentResult`) or its refusal
    /// (`applyIntentRefusal`) is what settles the picker.
    @Published private(set) var pendingIntents: [String: CommentIntent] = [:]
    /// The engine's reason for refusing the last kind change, by comment id,
    /// rendered inline under the row's badges. Clears itself after a few
    /// seconds, or on the next pick.
    @Published private(set) var intentRefusals: [String: String] = [:]
    /// Comment IDs with an in-flight per-comment revision retry request.
    @Published private(set) var retryingRevisionCommentIDs: Set<String> = []

    // NSEvent monitor tokens; stored nonisolated(unsafe) because the opaque Any
    // tokens are installed/removed only on the main actor.
    nonisolated(unsafe) private var keyMonitor: Any?
    nonisolated(unsafe) private var rightClickMonitor: Any?
    nonisolated(unsafe) private var mouseUpMonitor: Any?

    /// The NSTextView whose selection seeded the pending comment request.
    /// Captured from NSTextView.didChangeSelectionNotification (the object is the text view).
    /// Queried at present-time via firstRect(forCharacterRange:) — never cached as screen coords.
    private weak var anchorTextView: NSTextView?

    // MARK: - Textual/NSTextInteractionView anchor
    //
    // Textual's NSTextInteractionView does NOT post NSTextView.didChangeSelectionNotification,
    // so anchorTextView is never populated from StructuredText selections. Instead we install
    // a leftMouseUp monitor and capture the mouse position (in screen coords) at the moment
    // the user finishes dragging/clicking to make a selection. resolveAnchor() uses this as
    // the popup anchor when anchorTextView is nil.

    /// Screen-space point saved on leftMouseUp while a non-NSTextView first-responder has a selection.
    private var anchorInteractionScreenPoint: NSPoint?
    /// The NSView (Textual's NSTextInteractionView) that owned the selection at mouseUp time.
    private weak var anchorInteractionView: NSView?

    /// The live NSPopover, if one is currently visible.
    private var activePopover: NSPopover?

    /// The NSWindow hosting this markdown viewer instance, bound once the SwiftUI
    /// view mounts (see `CommentLayerWindowBinder`). The monitors installed by
    /// `installMonitors()` are `NSEvent` *local* monitors, which — despite the
    /// name — fire for events delivered to any window in the app, not just this
    /// layer's own window. Every handler below must check the event's `window`
    /// against this before acting; skipping that check is exactly the
    /// cross-window "event bleed" bug where right-clicking a kanban card in the
    /// main window pops a markdown viewer's own context menu / comment popup
    /// because its monitor reacted to an event meant for a different window.
    private weak var hostWindow: NSWindow?

    /// Full-size view laid under the whole commented viewer (document, sidebar and
    /// rail). Its frame is the layer's own screen region: key and right-click
    /// handling only consider selections and clicks that fall inside it, so a viewer
    /// hosted in a window shared with other inputs does not hijack their events.
    /// The binder must fill the viewer — a zero-size frame would make every region
    /// check fail closed. `nil` (unbound / unit tests) leaves the region check open.
    private(set) weak var scopeView: NSView?

    /// False while the hosting slot is mounted but not shown; events are ignored.
    var isActive = true

    func setScopeView(_ view: NSView?) { scopeView = view }

    /// Apply the hosting slot's visibility. Closing the slot also closes the
    /// composer so keystrokes cannot keep flowing into a hidden Review tab.
    func applyActiveState(_ active: Bool) {
        isActive = active
        if !active { resetAuthoringState() }
    }

    /// Whether a point in window coordinates lies inside this layer's own region.
    func regionContains(windowPoint: NSPoint) -> Bool {
        guard isActive else { return false }
        guard let scopeView else { return true }
        guard scopeView.window != nil, !scopeView.isHiddenOrHasHiddenAncestor else { return false }
        return scopeView.convert(scopeView.bounds, to: nil).contains(windowPoint)
    }

    /// Whether the window's first responder sits inside this layer's own region.
    ///
    /// Uses the responder's *visible* rect, not the midpoint of its full bounds.
    /// Textual renders one interaction view per heading section (or one for a
    /// heading-less document); that view can be taller than the viewer. The
    /// geometric midpoint then falls outside the scope even though the user's
    /// selection is on screen, which would silently kill type-to-comment.
    private func firstResponderIsInRegion(_ window: NSWindow?) -> Bool {
        guard isActive else { return false }
        guard let scopeView else { return true }
        guard scopeView.window != nil, !scopeView.isHiddenOrHasHiddenAncestor else { return false }
        guard let view = window?.firstResponder as? NSView, view.window === scopeView.window else {
            return false
        }
        if let screenPoint = anchorInteractionScreenPoint, let window {
            let windowPoint = window.convertFromScreen(
                NSRect(origin: screenPoint, size: CGSize(width: 1, height: 1))
            ).origin
            if regionContains(windowPoint: windowPoint) { return true }
        }
        return viewIntersectsScope(view)
    }

    /// Whether `view`'s visible rect intersects this layer's bound scope.
    /// Unbound layers (`scopeView == nil`) treat every view as in-region.
    private func viewIntersectsScope(_ view: NSView) -> Bool {
        guard isActive else { return false }
        guard let scopeView else { return true }
        guard scopeView.window != nil, !scopeView.isHiddenOrHasHiddenAncestor else { return false }
        guard view.window === scopeView.window else { return false }
        let visible = view.convert(view.visibleRect, to: nil)
        let scope = scopeView.convert(scopeView.bounds, to: nil)
        return visible.intersects(scope)
    }

    /// Binds this layer to the NSWindow hosting its markdown viewer. Called by
    /// `CommentLayerWindowBinder` on mount and on every SwiftUI layout pass.
    /// Until this is set (or if it later becomes nil, e.g. window teardown),
    /// window-scoped monitors below intentionally match nothing rather than
    /// falling back to matching any window's events.
    func setHostWindow(_ window: NSWindow?) {
        hostWindow = window
        if window != nil, draftStore.hasPendingResume(for: guideVersionId) {
            resumeGuideDraft()
        }
    }

    // MARK: - Monitor lifecycle

    func installMonitors() {
        // ObjC selector form avoids the @Sendable closure constraint on the block-based
        // addObserver API, which would make `notification` a sending parameter and prevent
        // capturing the non-Sendable NSTextView inside assumeIsolated.
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(textViewSelectionDidChange(_:)),
            name: NSTextView.didChangeSelectionNotification,
            object: nil
        )
        keyMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            guard let self else { return event }
            let chars = event.charactersIgnoringModifiers
            let mods = event.modifierFlags
            let win = event.window
            let consume = MainActor.assumeIsolated {
                self.shouldConsumeKeyEvent(chars: chars, mods: mods, window: win)
            }
            return consume ? nil : event
        }
        rightClickMonitor = NSEvent.addLocalMonitorForEvents(matching: .rightMouseDown) { [weak self] event in
            guard let self else { return event }
            let loc = event.locationInWindow
            let win = event.window
            let consume = MainActor.assumeIsolated {
                self.handleRightClick(locationInWindow: loc, window: win)
            }
            return consume ? nil : event
        }
        // Capture selection endpoint for Textual's NSTextInteractionView, which does not
        // post NSTextView.didChangeSelectionNotification.
        mouseUpMonitor = NSEvent.addLocalMonitorForEvents(matching: .leftMouseUp) { [weak self] event in
            guard let self else { return event }
            let loc = event.locationInWindow
            let win = event.window
            MainActor.assumeIsolated {
                self.captureInteractionAnchor(locationInWindow: loc, window: win)
            }
            return event
        }
    }

    func removeMonitors() {
        if let m = keyMonitor { NSEvent.removeMonitor(m); keyMonitor = nil }
        if let m = rightClickMonitor { NSEvent.removeMonitor(m); rightClickMonitor = nil }
        if let m = mouseUpMonitor { NSEvent.removeMonitor(m); mouseUpMonitor = nil }
        NotificationCenter.default.removeObserver(
            self, name: NSTextView.didChangeSelectionNotification, object: nil)
        activePopover?.close()
        anchorInteractionScreenPoint = nil
        anchorInteractionView = nil
        anchorTextBeforeSelection = nil
        hostWindow = nil
    }

    /// Single coordinate-bridge between an NSEvent's window-space location and a target
    /// view's coordinate system. Both popover-anchor capture and the right-click context
    /// menu call this — any future surface that opens a popover/menu in response to a
    /// click MUST also route through here, never pass `event.locationInWindow` directly
    /// to APIs whose point argument is documented in view coords.
    ///
    /// Why this helper exists: when the window's contentView is SwiftUI's NSHostingView
    /// (`isFlipped == true`) but the NSWindow is bottom-left origin, passing
    /// `event.locationInWindow` straight to APIs like `NSMenu.popUp(at:in:)` — whose
    /// `at:` is in the receiving view's coordinate system — produces a `viewHeight - y`
    /// inversion. A click near the top of the document opens the menu near the bottom
    /// and vice versa (the top↔bottom mirror reported four times against the markdown
    /// viewer). `view.convert(_, from: nil)` is the AppKit-blessed bridge that walks
    /// the view hierarchy and applies every `isFlipped` along the way.
    private func windowPointToView(_ pointInWindow: NSPoint, in view: NSView) -> NSPoint {
        let pointInView = view.convert(pointInWindow, from: nil)
        coordLog.info("windowPointToView: window=\(NSStringFromPoint(pointInWindow)) → view=\(NSStringFromPoint(pointInView)) (\(NSStringFromClass(type(of: view))) isFlipped=\(view.isFlipped) bounds=\(NSStringFromRect(view.bounds)))")
        return pointInView
    }

    /// Called on leftMouseUp. If the current first responder is a non-NSTextView view
    /// (Textual's NSTextInteractionView) whose bounds contain the mouseUp point and there
    /// is a live selection, saves the screen-space anchor for use by resolveAnchor().
    /// The bounds-containment guard prevents the "Add Comment" button click (which lands
    /// outside the text view) from overwriting a valid earlier anchor.
    private func captureInteractionAnchor(locationInWindow: NSPoint, window: NSWindow?) {
        guard !isShowingPopover, let window, window === hostWindow else { return }
        guard let responder = window.firstResponder as? NSView,
              !(responder is NSTextView) else { return }
        let pointInResponder = windowPointToView(locationInWindow, in: responder)
        guard responder.bounds.contains(pointInResponder) else {
            anchorLog.info("captureInteractionAnchor: mouseUp outside responder bounds (\(NSStringFromClass(type(of: responder))) bounds=\(NSStringFromRect(responder.bounds)) point=\(NSStringFromPoint(pointInResponder))) — anchor not updated")
            return
        }
        guard hasCurrentSelection() else { return }
        let screenOrigin = window.convertToScreen(
            NSRect(origin: locationInWindow, size: CGSize(width: 1, height: 1))
        ).origin
        anchorInteractionScreenPoint = screenOrigin
        anchorInteractionView = responder
        anchorLog.info("captureInteractionAnchor: stored screen anchor \(NSStringFromPoint(screenOrigin)) responder=\(NSStringFromClass(type(of: responder))) bounds=\(NSStringFromRect(responder.bounds))")

        // Capture the projection text preceding the selection so
        // `computeOccurrenceIndex` has exact prior context even if selection is
        // cleared before `requestNewComment()` runs.
        anchorTextBeforeSelection = nil
        if let textualHost = responder as? (any TextualSelectionHost) {
            anchorTextBeforeSelection = textualHost.projectionTextBeforeSelection
        } else if let inputClient = responder as? NSTextInputClient {
            let selRange = inputClient.selectedRange()
            if selRange.location != NSNotFound, selRange.length > 0 {
                if selRange.location == 0 {
                    anchorTextBeforeSelection = ""
                } else {
                    let beforeRange = NSRange(location: 0, length: selRange.location)
                    anchorTextBeforeSelection = inputClient
                        .attributedSubstring(forProposedRange: beforeRange, actualRange: nil)?
                        .string
                }
            }
        }
    }

    /// Called by NotificationCenter on the main thread when any NSTextView changes selection.
    /// Using the ObjC selector form avoids @Sendable parameter constraints that prevent
    /// capturing the non-Sendable NSTextView across a @Sendable closure boundary.
    @objc nonisolated private func textViewSelectionDidChange(_ notification: Notification) {
        let textView = notification.object as? NSTextView
        MainActor.assumeIsolated { [weak self] in
            guard let self, !self.isShowingPopover else { return }
            // Only update while the popover is closed; the comment form's own
            // NSTextView (CommentTextEditor) would otherwise overwrite the anchor.
            self.anchorTextView = textView
            // An NSTextView firing means focus moved to an NSTextView area; clear the
            // Textual interaction anchor so the NSTextView path runs in resolveAnchor().
            self.anchorInteractionScreenPoint = nil
            self.anchorInteractionView = nil
            self.anchorTextBeforeSelection = nil
            if let tv = textView {
                let range = tv.selectedRange()
                anchorLog.info("textViewSelectionDidChange: NSTextView \(NSStringFromClass(type(of: tv))) range=\(NSStringFromRange(range))")
            }
        }
    }

    // MARK: - Authoring

    /// Unit-test seam for `requestNewComment`. When set, it is the live
    /// selection instead of a pasteboard copy. `nil` uses the real selection.
    var liveSelectionProvider: (() -> String?)?

    /// True while the open (or about-to-open) popover is restoring a saved
    /// guide draft rather than starting a new comment on the live selection.
    private(set) var pendingResumeDraft = false
    var ownsGuideDraft = false
    /// Identity of the current composer. A new comment mints a new id so a
    /// parked draft on this version is not overwritten.
    private(set) var composerId = UUID()

    struct CapturedSelection: Equatable {
        let text: String
        let shownRange: Range<Int>?
        let occurrenceIndex: Int
    }

    func requestNewComment(firstChar: Character? = nil) {
        guard isActive, !isReadOnly else { return }
        composerId = UUID()
        ownsGuideDraft = true
        // A live selection always starts a new comment, even when a draft
        // exists for this version. Resume is an explicit action.
        if let live = captureStructuredSelection(), !live.text.isEmpty {
            pendingQuotedText = live.text
            pendingShownRange = live.shownRange
            pendingOccurrenceIndex = live.occurrenceIndex
            pendingTypeahead = firstChar.map { String($0) } ?? ""
            pendingResumeDraft = false
        } else {
            pendingQuotedText = ""
            pendingShownRange = nil
            pendingOccurrenceIndex = 0
            pendingTypeahead = firstChar.map { String($0) } ?? ""
            pendingResumeDraft = false
        }
        presentCommentPopover()
    }

    /// Reopen the saved draft, adopting the live selection only when its quote is empty.
    /// Used by the sidebar "Resume draft" control and by the
    /// header's "Resume draft on original guide" path after that version
    /// is on screen.
    @discardableResult
    func resumeGuideDraft() -> Bool {
        guard !isReadOnly, let draft = guideDraft else { return false }
        composerId = draft.composerId
        applyGuideDraft(draft)
        let presented = presentCommentPopover()
        if presented, draftStore.hasPendingResume(for: guideVersionId) {
            draftStore.pendingResumeVersionId = nil
            draftStore.pendingResumeComposerId = nil
        }
        return presented
    }

    private func applyGuideDraft(_ draft: GuideCommentDraft) {
        ownsGuideDraft = true
        let live = draft.quote.isEmpty ? captureStructuredSelection() : nil
        pendingQuotedText = live?.text ?? draft.quote
        pendingShownRange = live?.shownRange
        pendingOccurrenceIndex = live?.occurrenceIndex ?? draft.occurrenceIndex
        pendingTypeahead = draft.body
        pendingResumeDraft = true
    }

    @discardableResult
    private func presentCommentPopover() -> Bool {
        commentTextView = nil
        needsCommentTextFocus = true

        if let existing = activePopover {
            existing.delegate = nil
            existing.close()
            activePopover = nil
            isShowingPopover = false
        }

        guard let (posRect, posView) = resolveAnchor() else {
            anchorLog.error("requestNewComment: resolveAnchor returned nil — popover not shown")
            needsCommentTextFocus = false
            return false
        }

        anchorLog.info("requestNewComment: showing popover relativeTo=\(NSStringFromRect(posRect)) of=\(NSStringFromClass(type(of: posView))) isFlipped=\(posView.isFlipped)")
        coordLog.info("requestNewComment: popover relativeTo \(NSStringFromRect(posRect)) of \(NSStringFromClass(type(of: posView))) isFlipped=\(posView.isFlipped) bounds=\(NSStringFromRect(posView.bounds))")

        let popover = NSPopover()
        popover.contentViewController = NSHostingController(
            rootView: CommentPopover(layer: self)
        )
        // Transient: clicks outside the popover dismiss it automatically, matching
        // the previous SwiftUI .popover default behaviour.
        popover.behavior = .transient
        // NSPopover.delegate is weak; self outlives the popover so this is safe.
        popover.delegate = self
        activePopover = popover
        isShowingPopover = true

        popover.show(relativeTo: posRect, of: posView, preferredEdge: .maxY)
        // Claim immediately if the text view was already created by the hosting
        // controller's synchronous view load. Usually the text view arrives a
        // moment later via `setCommentTextView`; either way we re-assert until
        // first responder sticks (see `needsCommentTextFocus`).
        claimCommentTextFocus()
        return true
    }

    /// Registers the comment form's text view and claims first responder immediately.
    /// Focus is also re-asserted from `CommentTextEditor.updateNSView` while
    /// `needsCommentTextFocus` remains true, and again from `popoverDidShow` after
    /// AppKit's key-window transition (which can reset first responder).
    func setCommentTextView(_ textView: NSTextView) {
        commentTextView = textView
        claimCommentTextFocus()
    }

    /// Returns all typeahead buffered before the form view existed, then clears
    /// it so later keystrokes have exactly one destination: the live text view.
    func drainPendingTypeahead() -> String {
        let typeahead = pendingTypeahead
        pendingTypeahead = ""
        return typeahead
    }

    /// Attempts to make the comment text view first responder. Safe to call
    /// repeatedly; no-ops until the text view has a window, and clears
    /// `needsCommentTextFocus` once the claim can receive events in its key window.
    ///
    /// - Parameter force: When true (e.g. from `popoverDidShow` after AppKit's
    ///   key-window transition may have reset first responder), re-open the
    ///   claim even if a prior call already cleared `needsCommentTextFocus`.
    ///   When false, a completed claim is left alone so the user can tab to
    ///   Cancel/Comment without the text view stealing focus back.
    func claimCommentTextFocus(force: Bool = false) {
        guard let textView = commentTextView else { return }
        guard let window = textView.window else { return }
        if window.firstResponder === textView {
            // A popover can accept a first-responder claim before it becomes key.
            // Keep buffering host-window events until AppKit can actually deliver
            // them to this text view.
            if window.isKeyWindow {
                needsCommentTextFocus = false
            }
            return
        }
        guard force || needsCommentTextFocus else { return }
        if force { needsCommentTextFocus = true }
        window.makeFirstResponder(textView)
        if window.firstResponder === textView, window.isKeyWindow {
            needsCommentTextFocus = false
        }
    }

    /// Whether the comment form's text view currently holds first responder in
    /// its window. The key monitor additionally verifies that its event targets
    /// that window before it stops buffering.
    var isCommentTextViewFirstResponder: Bool {
        guard let textView = commentTextView,
              let window = textView.window else { return false }
        return window.firstResponder === textView
    }

    func addComment(quoted: String, body: String) {
        guard !isReadOnly else { return }
        let trimmed = body.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !quoted.isEmpty else { return }
        // Leave the composer (and its draft) open when the retry queue is full.
        if backend != nil, !artifactId.isEmpty,
           backend?.canAcceptUserSubmission(describing: "Your comment") == false { return }

        // Build the W3C anchor from the plain-text projection: locate the
        // selected occurrence, take the verbatim `exact` span plus ~64 chars of
        // `prefix`/`suffix` context around it. Falls back to a bare `exact`
        // anchor when there is no projection (artifact-less tests).
        let projection = currentProjection()
        let anchor = captureAnchorFromSelection(quoted: quoted, projection: projection)

        if let version = guideVersionId {
            saveGuideDraft(body: body)
            if let parked = draftStore.drafts(for: version)
                .first(where: { $0.composerId == composerId })
            {
                draftStore.submitted[composerId] = parked.withQuote(anchor.exact)
            }
        }
        let ownedDraft = ownsGuideDraft
        resetAuthoringState()

        if let backend, !artifactId.isEmpty {
            // Engine-backed: persist and let the reload (triggered by the
            // engine's echo + topic invalidation) materialise the comment.
            backend.createComment(
                artifactKind: artifactKind,
                artifactId: artifactId,
                anchor: anchor,
                body: trimmed,
                docVersion: CommentProjection.docVersion(forPlainText: projection),
                guideVersionId: guideVersionId
            )
        } else {
            // In-memory fallback (artifact-less viewer / unit test).
            let comment = Comment(
                id: "local:\(UUID().uuidString)",
                anchor: anchor,
                body: trimmed,
                author: CommentAuthor.current,
                createdAt: Date()
            )
            comments.append(comment)
            if ownedDraft { discardCurrentComposerDraft() }
        }
    }

    /// Close the popover and clear the pending-authoring scratch state.
    private func resetAuthoringState() {
        activePopover?.close()
        activePopover = nil
        isShowingPopover = false
        pendingQuotedText = ""
        pendingShownRange = nil
        pendingOccurrenceIndex = 0
        pendingTypeahead = ""
        pendingResumeDraft = false
        ownsGuideDraft = false
        composerId = UUID()
        needsCommentTextFocus = false
        commentTextView = nil
    }

    func cancelNewComment() {
        if ownsGuideDraft { discardCurrentComposerDraft() }
        resetAuthoringState()
    }

    /// Soft-dismiss. Engine-backed comments transition to `resolved` (hidden
    /// unless `showResolved`) via `comments_dismiss`; in-memory comments are
    /// removed outright.
    func dismiss(_ comment: Comment) {
        guard !isReadOnly else { return }
        if let backend, isEngineBacked, !comment.id.hasPrefix("local:") {
            backend.dismissComment(commentId: comment.id)
        } else {
            comments.removeAll { $0.id == comment.id }
        }
    }

    // MARK: - Engine backing lifecycle

    /// Bind this layer to a viewer's document and (optionally) the engine.
    /// Called from the view modifier's `onAppear`. When `artifact` is non-nil the
    /// layer registers with the backend and loads persisted comments; otherwise
    /// it stays in in-memory mode.
    func configure(
        source: String,
        baseURL: URL?,
        artifact: CommentArtifactRef?,
        backend: (any CommentBackend)?
    ) {
        self.source = source
        self.baseURL = baseURL
        localizesDates = LocalizedMarkdown.applies(toArtifactKind: artifact?.kind)
        guard let artifact, let backend else { return }
        // Re-configuring the same artifact is a no-op beyond refreshing source.
        if artifactId == artifact.id, artifactKind == artifact.kind,
           guideVersionId == artifact.guideVersionId, self.backend != nil { return }
        self.backend?.unregisterCommentLayer(self)
        comments = []
        self.guideVersionId = artifact.guideVersionId
        self.artifactKind = artifact.kind
        self.artifactId = artifact.id
        self.backend = backend
        if let store = backend.guideCommentDrafts { draftStore = store }
        backend.registerCommentLayer(self, artifactKind: artifact.kind, artifactId: artifact.id)
        reload()
    }

    /// Unbind from the engine (view `onDisappear`). Keeps monitors teardown a
    /// separate concern so the modifier can order them.
    func unbindFromEngine() {
        backend?.unregisterCommentLayer(self)
    }

    /// Update the rendered source (the viewer may load it asynchronously, after
    /// `configure`). Always records the latest markdown so a guide that mounted
    /// before its body arrived still has a projection for authoring and later
    /// `reload()`. Re-resolves work-item comments against that projection;
    /// guide comments stay bound to the version they were authored against
    /// and are not re-resolved here.
    func updateSource(_ source: String, baseURL: URL?) {
        guard source != self.source else { return }
        self.source = source
        self.baseURL = baseURL
        guard guideVersionId == nil, let backend, isEngineBacked else { return }
        let projection = currentProjection()
        if !projection.isEmpty {
            backend.resolveComments(
                artifactKind: artifactKind, artifactId: artifactId, plainText: projection, guideVersionId: guideVersionId)
        }
    }

    /// Re-fetch the artifact's comments and re-resolve their anchors against the
    /// current projection. No-op when not engine-backed. Invoked on load, on the
    /// engine's single-comment echo, and on `comments.artifact.*` invalidations.
    func reload() {
        guard let backend, isEngineBacked else { return }
        backend.listComments(
            artifactKind: artifactKind, artifactId: artifactId, includeResolved: showResolved)
        backend.fetchBannerState(artifactKind: artifactKind, artifactId: artifactId)
        let projection = currentProjection()
        if !projection.isEmpty {
            backend.resolveComments(
                artifactKind: artifactKind, artifactId: artifactId, plainText: projection, guideVersionId: guideVersionId)
        }
    }

    /// Apply a `comments_banner_state` reply.
    func applyBannerState(_ state: CommentsBannerState) {
        fetchedBannerState = state
    }

    /// Apply a `comments_list` reply: rebuild the comment array from the engine's
    /// authoritative rows + thread entries.
    func applyList(_ wire: [CommentWithThread]) {
        // Resolution outcomes arrive on a separate `comments_resolved` reply;
        // preserve the last-known one per id so the ⚠/anchor-lost glyph doesn't
        // flicker off between a list refresh and the following resolve.
        let priorResolved: [String: ResolvedWith] = Dictionary(
            comments.compactMap { c in c.lastResolvedWith.map { (c.id, $0) } },
            uniquingKeysWith: { first, _ in first }
        )
        let priorDisplayAnchors = Dictionary(
            comments.compactMap { comment in comment.resolvedAnchor.map { (comment.id, $0) } },
            uniquingKeysWith: { first, _ in first })
        comments = wire.map { cw in
            var c = Comment.from(
                cw.comment,
                threadEntries: cw.threadEntries,
                answerAgentRunning: cw.answerAgentRunning,
                answerAgentFailed: cw.answerAgentFailed
            )
            if c.lastResolvedWith == nil { c.lastResolvedWith = priorResolved[c.id] }
            c.resolvedAnchor = priorDisplayAnchors[c.id]
            return c
        }
        retryingRevisionCommentIDs = retryingRevisionCommentIDs.filter { id in
            guard let c = comments.first(where: { $0.id == id }) else { return false }
            return c.status != .inRevision && c.status != .resolved && c.status != .dismissed
        }
    }

    /// Apply a `comments_resolved` reply: stamp each comment's anchor-resolution
    /// outcome (drives the ⚠ fuzzy glyph and the anchor-lost badge). The engine
    /// has already persisted fuzzy re-anchors and orphan flips server-side, so
    /// this only reflects them into the UI.
    func applyResolved(_ resolved: [ResolvedComment]) {
        let byId = Dictionary(resolved.map { ($0.comment.id, $0) }, uniquingKeysWith: { first, _ in first })
        for i in comments.indices {
            guard let rc = byId[comments[i].id],
                  rc.comment.guideContext?.versionId == guideVersionId else { continue }
            comments[i].lastResolvedWith = ResolvedWith(rawValue: rc.resolution.kind) ?? .exact
            if guideVersionId != nil {
                comments[i].resolvedAnchor = displayAnchor(for: rc.resolution)
            } else if rc.resolution.isOrphan, comments[i].status == .active {
                comments[i].status = .orphaned
            }
        }
    }

    /// The rendered plain-text projection of the current source — the space the
    /// W3C anchor and `doc_version` live in. Computed identically to what
    /// [`HighlightingMarkdownParser`] paints against.
    func currentProjection() -> String {
        guard !source.isEmpty else { return "" }
        return CommentProjection.plainText(for: source, baseURL: baseURL)
    }

    /// Whether this document's dates are shown in the viewer's local terms. The
    /// stored anchor and `doc_version` still describe the source text, which is
    /// what agents read.
    private(set) var localizesDates = false

    private func currentShownProjection() -> String {
        guard !source.isEmpty else { return "" }
        if localizesDates,
           let parsed = try? AttributedStringMarkdownParser.markdown(baseURL: baseURL)
               .attributedString(for: source)
        {
            return String(LocalizedMarkdown(parsed).content.characters)
        }
        return currentProjection()
    }

    private func captureAnchorFromSelection(quoted: String, projection: String) -> CommentAnchor {
        if let shownRange = pendingShownRange, quoted == pendingQuotedText {
            if localizesDates,
               let parsed = try? AttributedStringMarkdownParser.markdown(baseURL: baseURL)
                   .attributedString(for: source)
            {
                let mapped = LocalizedMarkdown(parsed).sourceRange(forShown: shownRange)
                if let direct = Self.anchor(forCharacterRange: mapped, in: projection) {
                    return direct
                }
            } else if let direct = Self.anchor(forCharacterRange: shownRange, in: projection) {
                return direct
            }
        }
        if localizesDates,
           let parsed = try? AttributedStringMarkdownParser.markdown(baseURL: baseURL)
               .attributedString(for: source)
        {
            return Self.captureAnchor(
                quoted: quoted, occurrenceIndex: pendingOccurrenceIndex,
                in: LocalizedMarkdown(parsed), source: projection)
        }
        return Self.captureAnchor(quoted: quoted, occurrenceIndex: pendingOccurrenceIndex, in: projection)
    }

    /// Anchor a selection made on localized text: find it in what was on screen,
    /// then express it against the `source` projection. A selection that touches
    /// part of a localized date covers the whole source stamp.
    static func captureAnchor(
        quoted: String, occurrenceIndex: Int, in localized: LocalizedMarkdown, source: String
    ) -> CommentAnchor {
        let shown = String(localized.content.characters)
        guard let range = matchRange(of: quoted, occurrenceIndex: occurrenceIndex, in: shown) else {
            return captureAnchor(quoted: quoted, occurrenceIndex: occurrenceIndex, in: source)
        }
        let lower = shown.distance(from: shown.startIndex, to: range.lowerBound)
        let upper = lower + shown.distance(from: range.lowerBound, to: range.upperBound)
        let mapped = localized.sourceRange(forShown: lower..<upper)
        return anchor(forCharacterRange: mapped, in: source) ?? CommentAnchor(exact: quoted)
    }

    /// Build a W3C `{exact, prefix, suffix}` anchor for the `occurrenceIndex`-th
    /// occurrence of `quoted` in the plain-text projection (`AttributedString.characters`).
    /// Both selection capture (`TextualSelectionHost.selectedProjectionText`) and
    /// matching operate directly on the unadorned projection form — the matcher
    /// never strips number-like or bullet-like prefixes, because prose can
    /// genuinely contain `"2. "` or `"• "`.
    static func captureAnchor(quoted: String, occurrenceIndex: Int, in plain: String) -> CommentAnchor {
        guard let range = matchRange(of: quoted, occurrenceIndex: occurrenceIndex, in: plain) else {
            return CommentAnchor(exact: quoted)
        }
        return anchor(for: range, in: plain)
    }

    private static func matchRange(
        of quoted: String, occurrenceIndex: Int, in plain: String
    ) -> Range<String.Index>? {
        guard !plain.isEmpty else { return nil }
        let ranges = HighlightingMarkdownParser.flexibleMatchRanges(of: quoted, in: plain)
        if occurrenceIndex >= 0, occurrenceIndex < ranges.count {
            return ranges[occurrenceIndex]
        }
        // Unknown occurrence (`-1` from a failed chunk map): still usable
        // when the quote appears exactly once. Ambiguous or absent quotes
        // keep the context-free `{exact}` fallback.
        if occurrenceIndex < 0, ranges.count == 1 {
            return ranges[0]
        }
        return nil
    }

    private static func anchor(forCharacterRange range: Range<Int>, in plain: String) -> CommentAnchor? {
        guard range.lowerBound >= 0, range.upperBound <= plain.count, !range.isEmpty else { return nil }
        let start = plain.index(plain.startIndex, offsetBy: range.lowerBound)
        let end = plain.index(start, offsetBy: range.count)
        return anchor(for: start..<end, in: plain)
    }

    private static func anchor(for range: Range<String.Index>, in plain: String) -> CommentAnchor {
        let contextLength = 64
        let exact = String(plain[range])
        let prefixStart = plain.index(range.lowerBound, offsetBy: -contextLength, limitedBy: plain.startIndex)
            ?? plain.startIndex
        let suffixEnd = plain.index(range.upperBound, offsetBy: contextLength, limitedBy: plain.endIndex)
            ?? plain.endIndex
        let prefix = String(plain[prefixStart..<range.lowerBound])
        let suffix = String(plain[range.upperBound..<suffixEnd])
        return CommentAnchor(exact: exact, prefix: prefix, suffix: suffix)
    }

    // MARK: - Intent classification badge

    /// Manually (re)classifies a comment. Engine-backed: calls the real
    /// `CommentsSetIntent` RPC, which sets `intent_overridden_by='user'` and
    /// re-runs routing from the new intent's entry point server-side — no
    /// local mutation here, since the RPC's `comment_result` echo (routed
    /// through `CommentEngineBridge.handleCommentResult`) reloads this layer,
    /// so the badge and revise banner both settle on the engine's
    /// authoritative state rather than a client-side guess. Artifact-less
    /// fallback (no persistence to defer to): simulates the same override +
    /// routing locally so that surface keeps working.
    func setIntent(_ intent: CommentIntent, for comment: Comment) {
        guard !isReadOnly else { return }
        if let backend, isEngineBacked {
            intentRefusals[comment.id] = nil
            pendingIntents[comment.id] = intent
            backend.setIntent(commentId: comment.id, intent: intent.rawValue)
            return
        }
        guard let index = comments.firstIndex(where: { $0.id == comment.id }) else { return }
        // Mirrors the engine's admission gate (`refuse_comment_reclassification`):
        // a claimed, terminal, or anchor-less comment cannot be re-homed, so
        // the fallback refuses with the same kind of reason instead of
        // relabelling a comment that routes nowhere.
        if let reason = Self.fallbackIntentRefusal(for: comments[index], requestedIntent: intent) {
            applyIntentRefusal(commentId: comment.id, reason: reason)
            return
        }
        comments[index].intent = intent
        comments[index].intentOverriddenByUser = true
        comments[index].intentClassificationError = nil
        comments[index].reviseError = nil
        comments[index].reviseFailedAt = nil
        comments[index].reviseNeedsAttention = false

        if intent == .revision {
            // Mirrors the engine's re-home (`override_comment_intent`): the
            // bucket-2 statuses only make sense for a question, so a comment
            // reclassified onto the revise track returns to `.active`
            // immediately — including from `.answering`, where the run is
            // stood down rather than waited on. `.inRevision` is deliberately
            // untouched: it's already claimed by a task whose directive is
            // immutable.
            if [.answering, .answered, .answerFailed, .awaitingFollowup].contains(comments[index].status) {
                comments[index].status = .active
                comments[index].statusActor = "user"
            }
        } else if intent == .question, comments[index].status == .active {
            // Mirrors the engine's `classifying` → `answering` transition
            // (design § "Comment/thread state machine"): classification as
            // `question` immediately spawns the answer agent. Guarded on
            // `.active`, mirroring the engine's `rehome_reclassified_comment`:
            // a comment already `.answering`/`.answered`/`.awaitingFollowup`
            // must not spawn a second run.
            comments[index].status = .answering
            runAnswerAgent(for: comment.id)
        }
    }

    /// The kind the picker is waiting on the engine to confirm for `comment`,
    /// or `nil` when nothing is in flight.
    func pendingIntent(for comment: Comment) -> CommentIntent? {
        pendingIntents[comment.id]
    }

    /// The engine's reason for refusing the last kind change on `comment`,
    /// while it is still worth showing.
    func intentRefusal(for comment: Comment) -> String? {
        intentRefusals[comment.id]
    }

    /// Settle the picker from the engine's single-comment echo: the row the
    /// engine replied with is authoritative, so copy its routing fields onto
    /// the local comment right away (the follow-up `reload()` brings thread
    /// entries and run state). Only the echo for the latest intent request
    /// settles its pending selection and clears its notice.
    func applyCommentResult(_ wire: WorkComment, settlesIntent: Bool = true) {
        if settlesIntent {
            pendingIntents[wire.id] = nil
            intentRefusals[wire.id] = nil
        }
        retryingRevisionCommentIDs.remove(wire.id)
        guard let index = comments.firstIndex(where: { $0.id == wire.id }) else { return }
        comments[index].intent = wire.intent.flatMap(CommentIntent.init(rawValue:))
        comments[index].intentOverriddenByUser = wire.intentOverriddenBy != nil
        comments[index].intentClassificationError = wire.intentClassificationError
        comments[index].status = CommentStatus(rawValue: wire.status) ?? comments[index].status
        comments[index].statusActor = wire.statusActor
        comments[index].reviseTaskId = wire.reviseTaskId
        comments[index].reopenedAt = wire.reopenedAt
        comments[index].reviseFailedAt = wire.reviseFailedAt
        comments[index].reviseError = wire.reviseError
        comments[index].reviseNeedsAttention = wire.reviseNeedsAttention
    }

    func showIntentRetryNotice(commentId: String) {
        intentRefusals[commentId] = "Will send on Retry."
    }

    func showReviseRetryNotice() {
        reviseDocMessage = "Will send on Retry."
    }

    func clearReviseRetryNotice() {
        if reviseDocMessage == "Will send on Retry." {
            reviseDocMessage = nil
        }
    }

    /// The engine refused the last kind change on `commentId`: the picker
    /// reverts (nothing was ever written locally, so dropping the pending
    /// kind is the revert) and `reason` shows inline until it ages out.
    func applyIntentRefusal(commentId: String, reason: String) {
        pendingIntents[commentId] = nil
        intentRefusals[commentId] = reason
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(8))
            if self?.intentRefusals[commentId] == reason { self?.intentRefusals[commentId] = nil }
        }
    }

    /// Why the artifact-less fallback cannot re-home `comment`, mirroring the
    /// engine's `refuse_comment_reclassification` case for case.
    static func fallbackIntentRefusal(
        for comment: Comment,
        requestedIntent: CommentIntent = .question
    ) -> String? {
        switch comment.status {
        case .inRevision:
            let task = comment.reviseTaskId.map { "revision \($0)" } ?? "a revision"
            return "Already being addressed by \(task). Its kind can change once that revision finishes or is abandoned."
        case .resolved:
            return "This comment is resolved. Reopen it before changing its kind."
        case .dismissed:
            return "This comment was dismissed; its kind can no longer be changed."
        case .orphaned:
            guard requestedIntent == .question else { return nil }
            return "This comment's anchor was lost in the current document. A question can't be answered until it re-anchors."
        case .active, .answering, .answered, .answerFailed, .awaitingFollowup:
            return nil
        }
    }

    // MARK: - Bucket 2: answer agent + follow-up loop

    /// Canned reply used only by the artifact-less fallback, which has no
    /// engine to run a real answer agent against. Mirrors an
    /// `entry_kind='answer'` thread entry (design § "Bucket 2").
    static let stubAnswerBody =
        "This is a stubbed answer — real answer-agent replies require an engine-backed artifact."

    /// Artifact-less-fallback-only simulation of the answer agent: after a
    /// short "thinking" delay, posts an `answer` thread entry and flips
    /// `answering → answered`. No-ops if the comment has moved off
    /// `.answering` in the meantime (e.g. dismissed, or manually reclassified
    /// away). Never called on the engine-backed path — there, answer entries
    /// arrive as real `comment_thread_entries` posted by the engine's answer
    /// agent via `CommentsPostAnswer` (worker-callable only), and ride in on
    /// the normal `reload()`/topic-invalidation path.
    private func runAnswerAgent(for commentId: String) {
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(1.5))
            guard let self, let index = self.comments.firstIndex(where: { $0.id == commentId }) else { return }
            guard self.comments[index].status == .answering else { return }
            self.comments[index].threadEntries.append(
                CommentThreadEntry(
                    id: UUID().uuidString,
                    entryKind: .answer,
                    author: "engine",
                    body: Self.stubAnswerBody,
                    createdAt: Date()
                )
            )
            self.comments[index].status = .answered
        }
    }

    /// Approve a structured answer-agent proposal as a same-PR revision.
    /// Returns whether the request was accepted; the inline editor keeps
    /// its text when it was not (retry queue full).
    @discardableResult
    func approveEdit(entryID: String, instruction: String?) -> Bool {
        guard let backend, backend.canAcceptUserSubmission(describing: "Approve proposed edit") else { return false }
        backend.approveEdit(entryID: entryID, instruction: instruction)
        return true
    }

    func dismissEdit(entryID: String) {
        guard let backend, backend.canAcceptUserSubmission(describing: "Dismiss proposed edit") else { return }
        backend.dismissEdit(entryID: entryID)
    }

    func revealRevision(_ id: String, productID: String?) { backend?.revealRevision(id, productID: productID) }

    /// The operator's reply in an `answered` bucket-2 thread. Engine-backed:
    /// calls the real `CommentsPostFollowup` RPC, which appends the
    /// `operator_followup` thread entry, transitions the comment to
    /// `awaiting_followup`, and kicks off the async reclassifier server-side
    /// — its loop-vs-bridge outcome arrives on the artifact's comment-topic
    /// push, which `reload()` picks up, so no local mutation is needed here.
    /// Artifact-less fallback (no engine to persist to): simulates the same
    /// transition locally so that surface keeps working.
    /// Returns whether the reply was accepted; the composer keeps its text
    /// when it was not (retry queue full).
    @discardableResult
    func postFollowup(body: String, for comment: Comment) -> Bool {
        guard !isReadOnly else { return false }
        let trimmed = body.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, comment.status == .answered else { return false }
        if let backend, isEngineBacked {
            guard backend.canAcceptUserSubmission(describing: "Your follow-up reply") else { return false }
            backend.postFollowup(commentId: comment.id, body: trimmed)
            return true
        }
        guard let index = comments.firstIndex(where: { $0.id == comment.id }) else { return false }
        comments[index].threadEntries.append(
            CommentThreadEntry(
                id: UUID().uuidString,
                entryKind: .operatorFollowup,
                author: "you",
                body: trimmed,
                createdAt: Date()
            )
        )
        comments[index].status = .awaitingFollowup
        return true
    }

    // MARK: - `[Revise]` banner + chips

    /// Local stand-in for the engine's `next_id("task")` allocator, used only
    /// by the artifact-less fallback path of `reviseDoc()` to synthesize a
    /// `revise_task_id` (there's no engine to mint a real one for).
    private var revisionCounter = 0

    /// Read-only `[Revise]`-banner summary. Engine-backed: the last
    /// `CommentsBannerState` fetched alongside `reload()`. Artifact-less
    /// fallback (no engine to fetch from): derived locally from `comments`,
    /// mirroring the RPC's own `revisable` rule (at least one active
    /// `revision` comment to batch).
    var bannerState: CommentsBannerState {
        if let fetchedBannerState { return fetchedBannerState }
        let unresolvedCount = comments.filter {
            ($0.status == .active || $0.status == .orphaned) && $0.intent == .revision
        }.count
        let inRevisionCount = comments.filter { $0.status == .inRevision }.count
        return CommentsBannerState(revisable: unresolvedCount > 0, unresolvedCount: unresolvedCount, inRevisionCount: inRevisionCount)
    }

    func isRetryingRevision(for comment: Comment) -> Bool {
        retryingRevisionCommentIDs.contains(comment.id)
    }

    /// Caption for an unclaimed revision comment that is not failed, reopened,
    /// or queued on a review guide. `IntentBadge` renders `"Starting revision…"`
    /// only for a `pendingIntent == .revision`, and `"Retrying revision…"`
    /// while a retry is in flight — never inferred from the global
    /// `auto_comment_revision` flag, which can be on while nothing is
    /// dispatching this comment.
    var unclaimedRevisionWaitingCaption: String {
        isEngineBacked ? "Waiting for Revise" : "Revision pending"
    }

    /// Retry creating a revision for a single comment whose revision creation
    /// failed, was reopened, or was found stuck needing attention.
    func retryRevision(for comment: Comment) {
        guard !isReadOnly else { return }
        if comment.intent == nil {
            setIntent(.revision, for: comment)
            return
        }
        if let backend, isEngineBacked {
            guard backend.canAcceptUserSubmission(describing: "Retry revision") else { return }
            retryingRevisionCommentIDs.insert(comment.id)
            backend.reviseDoc(artifactKind: artifactKind, artifactId: artifactId, commentIds: [comment.id])
            return
        }
        guard let index = comments.firstIndex(where: { $0.id == comment.id }),
              comments[index].status == .active || comments[index].status == .orphaned
        else { return }
        revisionCounter += 1
        let taskId = "rev-local-\(revisionCounter)"
        comments[index].status = .inRevision
        comments[index].reviseTaskId = taskId
        comments[index].statusActor = "engine"
        comments[index].reopenedAt = nil
        comments[index].reviseError = nil
        comments[index].reviseFailedAt = nil
        comments[index].reviseNeedsAttention = false
    }

    /// The `[Revise]`-banner action: batch-address every unaddressed
    /// `revision` comment. Engine-backed: calls the real
    /// `CommentsReviseDoc` RPC. On success the engine flips the addressed
    /// comments to `in_revision` and publishes a `comment_topic`
    /// invalidation, which reloads this layer with the real task id — no
    /// local mutation needed here; `applyReviseDocOutcome` handles the reply
    /// for the outcomes that don't already trigger a reload (nothing to
    /// address, or a race with another batch). Artifact-less fallback:
    /// simulates the same guarded `active`/`orphaned` → `in_revision` batch
    /// transition locally, since there's no engine to persist it.
    func reviseDoc() {
        guard !isReadOnly else { return }
        if let backend, isEngineBacked {
            guard backend.canAcceptUserSubmission(describing: "Revise document") else { return }
            backend.reviseDoc(artifactKind: artifactKind, artifactId: artifactId, commentIds: nil)
            return
        }
        let indices = comments.indices.filter {
            (comments[$0].status == .active || comments[$0].status == .orphaned)
                && comments[$0].intent == .revision
        }
        guard !indices.isEmpty else { return }
        revisionCounter += 1
        let taskId = "rev-local-\(revisionCounter)"
        for i in indices {
            comments[i].status = .inRevision
            comments[i].reviseTaskId = taskId
            comments[i].statusActor = "engine"
            comments[i].reopenedAt = nil
            comments[i].reviseError = nil
            comments[i].reviseFailedAt = nil
            comments[i].reviseNeedsAttention = false
        }
    }

    /// Applies the `CommentsReviseDoc` reply once it arrives.
    func applyReviseDocOutcome(_ outcome: ReviseDocOutcome, commentIds: [String]? = nil) {
        clearRetryingRevision(commentIds: commentIds)
        switch outcome {
        case .created(_, _, let addressedCommentIds, let excludedCommentIds, _):
            guard !excludedCommentIds.isEmpty else { return }
            let addressed = "Addressing \(addressedCommentIds.count) comment\(addressedCommentIds.count == 1 ? "" : "s")"
            let excluded = excludedCommentIds.count == 1
                ? "1 other comment was left out (already in a revision or still answering)."
                : "\(excludedCommentIds.count) other comments were left out (already in a revision or still answering)."
            reviseDocMessage = "\(addressed). \(excluded)"
        case .noUnresolvedComments:
            reviseDocMessage = "No unresolved comments to revise."
        case .alreadyInFlight(let taskId):
            reviseDocMessage = "Already being revised as \(taskId)."
        case .notApplicable(let reason):
            reviseDocMessage = "Can't revise this document: \(reason)"
        case .prClosed(let reason):
            reviseDocMessage = reason
        }
        Task { @MainActor [weak self, message = reviseDocMessage] in
            try? await Task.sleep(for: .seconds(4))
            if self?.reviseDocMessage == message { self?.reviseDocMessage = nil }
        }
    }

    /// Clears retrying state and surfaces `reason` when a `comments_revise_doc`
    /// request fails with a `work_error`, `error`, rejected send, reconnect,
    /// or discard (no `comments_revise_doc_result` will arrive).
    func applyReviseDocFailure(commentIds: [String]?, reason: String) {
        clearRetryingRevision(commentIds: commentIds)
        if let commentIds {
            for id in commentIds {
                if let index = comments.firstIndex(where: { $0.id == id }) {
                    comments[index].reviseError = reason
                    comments[index].reviseNeedsAttention = true
                }
            }
        }
        reviseDocMessage = reason
        Task { @MainActor [weak self, message = reason] in
            try? await Task.sleep(for: .seconds(4))
            if self?.reviseDocMessage == message { self?.reviseDocMessage = nil }
        }
    }

    private func clearRetryingRevision(commentIds: [String]?) {
        if let commentIds {
            retryingRevisionCommentIDs.subtract(commentIds)
        } else {
            retryingRevisionCommentIDs.removeAll()
        }
    }

    // MARK: - Click-to-jump

    func jumpTo(_ comment: Comment) {
        if let original = comment.guideContext?.versionId, original != guideVersionId {
            openOriginalGuide?(original)
            return
        }
        let anchor = comment.displayAnchor
        flashingAnchor = anchor
        Task {
            try? await Task.sleep(for: .milliseconds(900))
            if flashingAnchor == anchor { flashingAnchor = nil }
        }
    }

    // MARK: - Selection helpers

    /// Returns the 0-based occurrence index of `quotedText` that the user had selected.
    ///
    /// NSTextView path: reads the current selectedRange() directly — the selection is still
    /// live at this call site (inside requestNewComment, before the popover opens).
    ///
    /// Textual NSTextInteractionView path: uses `anchorTextBeforeSelection`, which was
    /// captured at mouseUp time via NSTextInputClient. Counts occurrences of `quotedText`
    /// in the prefix to get the index of the selected occurrence.
    ///
    /// Falls back to 0 when position information is unavailable (e.g. Textual's
    /// NSTextInteractionView does not expose NSTextInputClient on the current OS version).
    private func computeOccurrenceIndex(for quotedText: String) -> Int {
        guard !quotedText.isEmpty else { return 0 }

        // NSTextView path (header text fields and other non-Textual text views).
        if let tv = anchorTextView {
            let range = tv.selectedRange()
            if range.length > 0, range.location != NSNotFound {
                return countPriorOccurrences(of: quotedText, beforeNSOffset: range.location, in: tv.string)
            }
        }

        // Textual NSTextInteractionView path — pre-captured text before the selection.
        if let textBefore = anchorTextBeforeSelection {
            return countOccurrencesIn(prefix: textBefore, of: quotedText)
        }

        return 0
    }

    /// Counts occurrences of `text` that end strictly before `offset` (UTF-16) in `fullText`.
    private func countPriorOccurrences(of text: String, beforeNSOffset offset: Int, in fullText: String) -> Int {
        let nsText = fullText as NSString
        var count = 0
        var from = 0
        while from < offset {
            let found = nsText.range(of: text, options: [], range: NSRange(location: from, length: offset - from))
            if found.location == NSNotFound { break }
            count += 1
            from = found.location + found.length
        }
        return count
    }

    /// Counts non-overlapping occurrences of `text` in `prefix` (Swift string, Unicode-safe).
    private func countOccurrencesIn(prefix: String, of text: String) -> Int {
        var count = 0
        var from = prefix.startIndex
        while let range = prefix.range(of: text, range: from..<prefix.endIndex) {
            count += 1
            from = range.upperBound
        }
        return count
    }

    /// Non-destructively checks whether the current first responder has a text selection
    /// by asking it to validate the "Copy" UI item. Textual's NSTextInteractionView
    /// implements NSUserInterfaceValidations: validateUserInterfaceItem returns true for
    /// "copy" only when there is a non-empty selection.
    ///
    /// Checks `hostWindow` (this layer's own window) rather than `NSApp.keyWindow` when
    /// bound: the app-wide key window can still be a *different*, previously-frontmost
    /// window at the instant an NSEvent monitor callback runs, which is what let a
    /// stale selection in one markdown viewer leak a context menu/comment popup into
    /// whichever window the user actually clicked in. Falls back to `NSApp.keyWindow`
    /// when unbound (artifact-less unit tests, or the ⌘⇧K SwiftUI shortcut path, which
    /// SwiftUI only ever invokes while this layer's own window is already key).
    func hasCurrentSelection() -> Bool {
        if let provider = liveSelectionProvider { return !(provider()?.isEmpty ?? true) }
        if findActiveTextualSelectionHost() != nil { return true }
        guard let firstResponder = (hostWindow ?? NSApp.keyWindow)?.firstResponder else { return false }
        let copyItem = NSMenuItem(
            title: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
        var responder: NSResponder? = firstResponder
        while let current = responder {
            if let validator = current as? NSUserInterfaceValidations {
                return validator.validateUserInterfaceItem(copyItem)
            }
            responder = current.nextResponder
        }
        return false
    }

    /// Returns the positioning rect (in positioningView coords) and view for NSPopover.
    ///
    /// Priority order:
    ///   1. Textual NSTextInteractionView anchor — mouseUp screen point captured at
    ///      selection-end. Textual does not post NSTextView.didChangeSelectionNotification,
    ///      so the NSTextView path below never fires for StructuredText.
    ///   2. NSTextView anchor — standard path for non-Textual text views (header Text fields).
    ///   3. Fallback near the top of the key window.
    private func resolveAnchor() -> (NSRect, NSView)? {
        // --- 1. Textual NSTextInteractionView anchor ---
        if let view = anchorInteractionView,
           let window = view.window,
           let screenPoint = anchorInteractionScreenPoint {
            // Convert saved screen point → window coords → view (flipped) coords.
            let windowOrigin = window.convertFromScreen(
                NSRect(origin: screenPoint, size: CGSize(width: 1, height: 1))
            ).origin
            let viewPoint = view.convert(windowOrigin, from: nil)
            // A 1-pt-high rect so the popover arrow tip lands at the character baseline.
            let viewRect = NSRect(x: viewPoint.x - 20, y: viewPoint.y, width: 40, height: 1)
            anchorLog.info("resolveAnchor: Textual path — screenPoint=\(NSStringFromPoint(screenPoint)) windowOrigin=\(NSStringFromPoint(windowOrigin)) viewPoint=\(NSStringFromPoint(viewPoint)) viewRect=\(NSStringFromRect(viewRect)) view.isFlipped=\(view.isFlipped)")
            return (viewRect, view)
        }

        // --- 2. NSTextView anchor ---
        if let tv = anchorTextView, let window = tv.window {
            let range = tv.selectedRange()
            anchorLog.info("resolveAnchor: NSTextView path — range=\(NSStringFromRange(range))")
            if range.length > 0, range.location != NSNotFound {
                let lastCharRange = NSRange(location: range.upperBound - 1, length: 1)
                var actualRange = NSRange()
                let screenRect = tv.firstRect(forCharacterRange: lastCharRange, actualRange: &actualRange)
                if screenRect != .zero {
                    // screen → window → text-view coordinates; AppKit handles the conversion
                    // correctly for any display arrangement without explicit screen lookup.
                    let windowRect = window.convertFromScreen(screenRect)
                    let viewRect = tv.convert(windowRect, from: nil)
                    anchorLog.info("resolveAnchor: NSTextView anchor screenRect=\(NSStringFromRect(screenRect)) viewRect=\(NSStringFromRect(viewRect))")
                    return (viewRect, tv)
                }
            }
        }

        // --- 3. Fallback ---
        // Prefer the bound viewer window; guides must never open in a previous key window.
        // Uses minY (top in flipped SwiftUI hosting views) + small offset.
        if let contentView = (hostWindow ?? (guideVersionId == nil ? NSApp.keyWindow : nil))?.contentView {
            let topY: CGFloat = contentView.isFlipped
                ? 60                              // flipped: y=0 is top, increase down
                : contentView.bounds.maxY - 60    // non-flipped: maxY is top
            let fallback = NSRect(
                x: contentView.bounds.midX - 8,
                y: topY,
                width: 16,
                height: 16
            )
            anchorLog.warning("resolveAnchor: fallback — anchorTextView=\(String(describing: self.anchorTextView)) anchorInteractionView=\(String(describing: self.anchorInteractionView)) fallback=\(NSStringFromRect(fallback)) isFlipped=\(contentView.isFlipped)")
            return (fallback, contentView)
        }
        return nil
    }

    /// Captures the live selection directly in projection space from Textual's
    /// `TextualSelectionHost` (or `NSTextView`) without passing through
    /// `Formatter.plainText()`'s synthetic list markers or block newlines.
    func captureStructuredSelection() -> CapturedSelection? {
        if let provider = liveSelectionProvider {
            guard let text = provider(), !text.isEmpty else { return nil }
            return CapturedSelection(
                text: text,
                shownRange: nil,
                occurrenceIndex: computeOccurrenceIndex(for: text)
            )
        }

        if let host = findActiveTextualSelectionHost(),
           let rawSelected = host.selectedProjectionText,
           let parts = Self.trimWhitespace(from: rawSelected)
        {
            let effectiveBefore = (host.projectionTextBeforeSelection ?? "") + parts.leading
            let effectiveAfter = parts.trailing + (host.projectionTextAfterSelection ?? "")
            let chunkText = effectiveBefore + parts.trimmed + effectiveAfter
            let shownPlain = currentShownProjection()
            if !shownPlain.isEmpty {
                // Prefer the host's authoritative document chunk range (carried
                // by `MarkdownChunkRangeMarkerNSView`), which counts every chunk
                // in source order including collapsed and unmounted ones.
                if let chunkMarker = chunkRangeMarker(for: host),
                   let chunkRange = chunkProjectionRange(for: chunkMarker, in: shownPlain)
                {
                    let lower = Self.resolveSelectionOffset(
                        of: parts.trimmed,
                        effectiveBefore: effectiveBefore,
                        effectiveAfter: effectiveAfter,
                        host: host,
                        withinChunkRange: chunkRange,
                        chunkMarker: chunkMarker,
                        in: shownPlain,
                        root: (hostWindow ?? NSApp.keyWindow)?.contentView
                    )
                    if let lower, lower >= chunkRange.lowerBound, lower + parts.trimmed.count <= chunkRange.upperBound {
                        let upper = lower + parts.trimmed.count
                        let selStart = shownPlain.index(shownPlain.startIndex, offsetBy: lower)
                        let occ = countOccurrencesIn(prefix: String(shownPlain[..<selStart]), of: parts.trimmed)
                        return CapturedSelection(
                            text: parts.trimmed,
                            shownRange: lower..<upper,
                            occurrenceIndex: occ
                        )
                    }
                    // Never apply a host-local occurrence ordinal to the whole
                    // document when the host sits inside an authoritative chunk.
                    let chunkStartIdx = shownPlain.index(shownPlain.startIndex, offsetBy: chunkRange.lowerBound)
                    let chunkEndIdx = shownPlain.index(shownPlain.startIndex, offsetBy: chunkRange.upperBound)
                    let chunkSlice = String(shownPlain[chunkStartIdx..<chunkEndIdx])
                    let candidates = HighlightingMarkdownParser.flexibleMatchRanges(of: parts.trimmed, in: chunkSlice)
                    if let best = Self.bestMatchingRange(
                        in: candidates,
                        within: chunkSlice,
                        before: effectiveBefore,
                        after: effectiveAfter
                    ) {
                        let matchLower = chunkRange.lowerBound + chunkSlice.distance(from: chunkSlice.startIndex, to: best.lowerBound)
                        let matchUpper = chunkRange.lowerBound + chunkSlice.distance(from: chunkSlice.startIndex, to: best.upperBound)
                        let selStart = shownPlain.index(shownPlain.startIndex, offsetBy: matchLower)
                        let occ = countOccurrencesIn(prefix: String(shownPlain[..<selStart]), of: parts.trimmed)
                        return CapturedSelection(
                            text: parts.trimmed,
                            shownRange: matchLower..<matchUpper,
                            occurrenceIndex: occ
                        )
                    }
                    return CapturedSelection(text: parts.trimmed, shownRange: nil, occurrenceIndex: -1)
                } else if !hasChunkRangeMarkers(),
                          let chunkOccurrence = chunkOccurrenceIndexIfUnambiguous(of: host, matchingChunkText: chunkText),
                          let chunkRange = Self.nthOccurrenceRange(of: chunkText, index: chunkOccurrence, in: shownPlain)
                {
                    let lower = shownPlain.distance(from: shownPlain.startIndex, to: chunkRange.lowerBound)
                        + effectiveBefore.count
                    let upper = lower + parts.trimmed.count
                    if upper <= shownPlain.count {
                        let selStart = shownPlain.index(shownPlain.startIndex, offsetBy: lower)
                        let occ = countOccurrencesIn(prefix: String(shownPlain[..<selStart]), of: parts.trimmed)
                        return CapturedSelection(
                            text: parts.trimmed,
                            shownRange: lower..<upper,
                            occurrenceIndex: occ
                        )
                    }
                }
            }
            let occ = hasChunkRangeMarkers() ? -1 : countOccurrencesIn(prefix: effectiveBefore, of: parts.trimmed)
            return CapturedSelection(text: parts.trimmed, shownRange: nil, occurrenceIndex: occ)
        }

        let targetWindow = hostWindow ?? NSApp.keyWindow
        if let tv = (targetWindow?.firstResponder as? NSTextView) ?? anchorTextView,
           hostWindow == nil || tv.window === hostWindow
        {
            let range = tv.selectedRange()
            if range.location != NSNotFound, range.length > 0 {
                let nsText = tv.string as NSString
                if range.upperBound <= nsText.length {
                    let raw = nsText.substring(with: range)
                    if let parts = Self.trimWhitespace(from: raw) {
                        let leadUTF16 = (parts.leading as NSString).length
                        let occ = countPriorOccurrences(
                            of: parts.trimmed,
                            beforeNSOffset: range.location + leadUTF16,
                            in: tv.string
                        )
                        return CapturedSelection(text: parts.trimmed, shownRange: nil, occurrenceIndex: occ)
                    }
                }
            }
        }

        let before = NSPasteboard.general.changeCount
        let action = #selector(NSText.copy(_:))
        var responder = targetWindow?.firstResponder
        while let current = responder, !current.responds(to: action) {
            responder = current.nextResponder
        }
        guard let responder else { return nil }
        NSApp.sendAction(action, to: responder, from: nil)
        guard NSPasteboard.general.changeCount != before,
              let text = NSPasteboard.general.string(forType: .string),
              !text.isEmpty
        else { return nil }
        return CapturedSelection(
            text: text,
            shownRange: nil,
            occurrenceIndex: computeOccurrenceIndex(for: text)
        )
    }

    func captureCurrentSelection() -> String? {
        captureStructuredSelection()?.text
    }

    private func findActiveTextualSelectionHost() -> (any TextualSelectionHost)? {
        let targetWindow = hostWindow ?? NSApp.keyWindow
        if let responder = targetWindow?.firstResponder as? (any TextualSelectionHost),
           let selected = responder.selectedProjectionText,
           Self.trimWhitespace(from: selected) != nil
        {
            if scopeView == nil || firstResponderIsInRegion(targetWindow) {
                return responder
            }
        }
        // A focused text input (field editor, TextEditor, or a selectable
        // NSTextView) owns typing and its own selection. Never override it with
        // a document Textual host that retained a selection after focus moved.
        if targetWindow?.firstResponder is NSText {
            return nil
        }
        // Search the window content view, not `scopeView`: the binder view
        // has no descendants. Restrict hosts to this layer's region so a
        // sibling viewer in the same window cannot supply the selection.
        guard let root = targetWindow?.contentView,
              !root.isHiddenOrHasHiddenAncestor
        else { return nil }
        return root.descendants(as: (any TextualSelectionHost).self)
            .filter { host in
                guard !host.isHiddenOrHasHiddenAncestor,
                      let selected = host.selectedProjectionText,
                      Self.trimWhitespace(from: selected) != nil
                else { return false }
                return viewIntersectsScope(host)
            }
            .max(by: { $0.selectionOrder < $1.selectionOrder })
    }

    private func hasChunkRangeMarkers() -> Bool {
        let targetWindow = hostWindow ?? NSApp.keyWindow
        guard let root = targetWindow?.contentView else { return false }
        return !root.descendants(as: MarkdownChunkRangeMarkerNSView.self).isEmpty
    }

    /// Resolves the `MarkdownChunkRangeMarkerNSView` enclosing `targetHost`
    /// by matching its view frame against the markers placed behind each chunk.
    ///
    /// Searches `targetWindow.contentView` rather than `scopeView` because
    /// `scopeView` is the sibling window-binder view (it has no descendants).
    private func chunkRangeMarker(for targetHost: any TextualSelectionHost) -> MarkdownChunkRangeMarkerNSView? {
        let targetWindow = hostWindow ?? NSApp.keyWindow
        guard let root = targetWindow?.contentView else { return nil }
        return Self.chunkRangeMarker(for: targetHost, in: root)
    }

    private static func chunkRangeMarker(
        for targetHost: any TextualSelectionHost,
        in root: NSView
    ) -> MarkdownChunkRangeMarkerNSView? {
        let markers = root.descendants(as: MarkdownChunkRangeMarkerNSView.self)
            .filter { !$0.isHiddenOrHasHiddenAncestor && $0.projectionStartOffset != nil }
        guard !markers.isEmpty else { return nil }

        let hostRect = targetHost.convert(targetHost.bounds, to: root)
        let hostCenter = NSPoint(x: hostRect.midX, y: hostRect.midY)
        let containing = markers.compactMap { marker -> (marker: MarkdownChunkRangeMarkerNSView, area: CGFloat)? in
            let rect = marker.convert(marker.bounds, to: root)
            guard rect.contains(hostCenter) else { return nil }
            return (marker, max(0, rect.width * rect.height))
        }
        if let best = containing.min(by: { $0.area < $1.area }) {
            return best.marker
        }

        let intersecting = markers.compactMap { marker -> (marker: MarkdownChunkRangeMarkerNSView, overlap: CGFloat)? in
            let rect = marker.convert(marker.bounds, to: root)
            let inter = rect.intersection(hostRect)
            guard !inter.isNull, !inter.isEmpty else { return nil }
            return (marker, inter.width * inter.height)
        }
        return intersecting.max(by: { $0.overlap < $1.overlap })?.marker
    }

    private func chunkProjectionRange(
        for marker: MarkdownChunkRangeMarkerNSView,
        in shownPlain: String
    ) -> Range<Int>? {
        guard let start = marker.projectionStartOffset else { return nil }
        let rawEnd = marker.projectionEndOffset ?? shownPlain.count
        let clampedStart = max(0, min(start, shownPlain.count))
        let clampedEnd = max(clampedStart, min(rawEnd, shownPlain.count))
        return clampedStart..<clampedEnd
    }

    /// Maps a selection from a `TextualSelectionHost` strictly within its
    /// enclosing chunk's projection range `[chunkRange.lowerBound, chunkRange.upperBound)`.
    ///
    /// - For ordinary prose chunks and `Overflow`-wrapped sub-hosts (code blocks
    ///   and tables), `host.fullProjectionText` appears contiguously inside the
    ///   chunk slice. When it appears more than once in the same chunk, sibling
    ///   host order inside that marker disambiguates which occurrence it is.
    /// - For an outer prose host whose text omits nested code blocks or tables,
    ///   candidates within the chunk slice are scored by longest common suffix
    ///   with `effectiveBefore` and longest common prefix with `effectiveAfter`.
    private static func resolveSelectionOffset(
        of selected: String,
        effectiveBefore: String,
        effectiveAfter: String,
        host: any TextualSelectionHost,
        withinChunkRange chunkRange: Range<Int>,
        chunkMarker: MarkdownChunkRangeMarkerNSView,
        in shownPlain: String,
        root: NSView?
    ) -> Int? {
        let chunkStartIdx = shownPlain.index(shownPlain.startIndex, offsetBy: chunkRange.lowerBound)
        let chunkEndIdx = shownPlain.index(shownPlain.startIndex, offsetBy: chunkRange.upperBound)
        let chunkSlice = String(shownPlain[chunkStartIdx..<chunkEndIdx])
        let hostFullText = effectiveBefore + selected + effectiveAfter

        if !hostFullText.isEmpty {
            let hostMatches = allRanges(of: hostFullText, in: chunkSlice)
            if !hostMatches.isEmpty {
                let matchIndex: Int
                if hostMatches.count > 1, let root {
                    let matchingSiblings = root.descendants(as: (any TextualSelectionHost).self)
                        .filter { candidate in
                            !candidate.isHiddenOrHasHiddenAncestor
                                && candidate.fullProjectionText == hostFullText
                                && chunkRangeMarker(for: candidate, in: root) === chunkMarker
                        }
                        .sorted { lhs, rhs in
                            let lhsTop = lhs.convert(NSPoint(x: 0, y: lhs.isFlipped ? 0 : lhs.bounds.maxY), to: root)
                            let rhsTop = rhs.convert(NSPoint(x: 0, y: rhs.isFlipped ? 0 : rhs.bounds.maxY), to: root)
                            return root.isFlipped ? (lhsTop.y < rhsTop.y) : (lhsTop.y > rhsTop.y)
                        }
                    let idx = matchingSiblings.firstIndex(where: { $0 === host }) ?? 0
                    matchIndex = min(idx, hostMatches.count - 1)
                } else {
                    matchIndex = 0
                }
                let hostOffsetInChunk = chunkSlice.distance(
                    from: chunkSlice.startIndex,
                    to: hostMatches[matchIndex].lowerBound
                )
                let candidateLower = chunkRange.lowerBound + hostOffsetInChunk + effectiveBefore.count
                let candidateUpper = candidateLower + selected.count
                if candidateUpper <= chunkRange.upperBound {
                    let selStart = shownPlain.index(shownPlain.startIndex, offsetBy: candidateLower)
                    let selEnd = shownPlain.index(shownPlain.startIndex, offsetBy: candidateUpper)
                    if String(shownPlain[selStart..<selEnd]) == selected {
                        return candidateLower
                    }
                }
            }
        }

        // Outer prose host with gaps where nested Overflow hosts (code blocks /
        // tables) sit: pick the occurrence inside this chunk whose surrounding
        // text agrees best with `effectiveBefore` and `effectiveAfter`.
        let candidates = allRanges(of: selected, in: chunkSlice)
        guard let best = bestMatchingRange(
            in: candidates,
            within: chunkSlice,
            before: effectiveBefore,
            after: effectiveAfter
        ) else {
            return nil
        }
        return chunkRange.lowerBound + chunkSlice.distance(from: chunkSlice.startIndex, to: best.lowerBound)
    }

    private static func allRanges(of needle: String, in haystack: String) -> [Range<String.Index>] {
        guard !needle.isEmpty else { return [] }
        var ranges: [Range<String.Index>] = []
        var searchStart = haystack.startIndex
        while let found = haystack.range(of: needle, range: searchStart..<haystack.endIndex) {
            ranges.append(found)
            searchStart = found.upperBound
        }
        return ranges
    }

    private static func bestMatchingRange(
        in candidates: [Range<String.Index>],
        within haystack: String,
        before: String,
        after: String
    ) -> Range<String.Index>? {
        guard !candidates.isEmpty else { return nil }
        if candidates.count == 1 { return candidates[0] }
        let scored = candidates.map { range -> (range: Range<String.Index>, score: Int, prefixScore: Int, suffixScore: Int) in
            let prefixScore = commonSuffixLength(haystack[..<range.lowerBound], before)
            let suffixScore = commonPrefixLength(haystack[range.upperBound...], after)
            return (range, prefixScore + suffixScore, prefixScore, suffixScore)
        }
        return scored.max(by: { lhs, rhs in
            if lhs.score != rhs.score { return lhs.score < rhs.score }
            if lhs.prefixScore != rhs.prefixScore { return lhs.prefixScore < rhs.prefixScore }
            return lhs.suffixScore < rhs.suffixScore
        })?.range
    }

    private static func commonSuffixLength(_ lhs: Substring, _ rhs: String) -> Int {
        var count = 0
        var i = lhs.endIndex
        var j = rhs.endIndex
        while i > lhs.startIndex, j > rhs.startIndex {
            i = lhs.index(before: i)
            j = rhs.index(before: j)
            if lhs[i] != rhs[j] { break }
            count += 1
        }
        return count
    }

    private static func commonPrefixLength(_ lhs: Substring, _ rhs: String) -> Int {
        var count = 0
        var i = lhs.startIndex
        var j = rhs.startIndex
        while i < lhs.endIndex, j < rhs.endIndex {
            if lhs[i] != rhs[j] { break }
            i = lhs.index(after: i)
            j = rhs.index(after: j)
            count += 1
        }
        return count
    }

    private func chunkOccurrenceIndexIfUnambiguous(
        of targetHost: any TextualSelectionHost,
        matchingChunkText chunkText: String
    ) -> Int? {
        let targetWindow = hostWindow ?? NSApp.keyWindow
        guard let root = targetWindow?.contentView else { return nil }
        let matching = root.descendants(as: (any TextualSelectionHost).self)
            .filter { !$0.isHiddenOrHasHiddenAncestor && $0.fullProjectionText == chunkText }
            .sorted { lhs, rhs in
                let lhsTop = lhs.convert(NSPoint(x: 0, y: lhs.isFlipped ? 0 : lhs.bounds.maxY), to: root)
                let rhsTop = rhs.convert(NSPoint(x: 0, y: rhs.isFlipped ? 0 : rhs.bounds.maxY), to: root)
                return root.isFlipped ? (lhsTop.y < rhsTop.y) : (lhsTop.y > rhsTop.y)
            }
        return matching.firstIndex(where: { $0 === targetHost })
    }

    private static func nthOccurrenceRange(
        of needle: String,
        index: Int,
        in haystack: String
    ) -> Range<String.Index>? {
        guard !needle.isEmpty, index >= 0 else { return nil }
        var remaining = index
        var searchStart = haystack.startIndex
        while let found = haystack.range(of: needle, range: searchStart..<haystack.endIndex) {
            if remaining == 0 { return found }
            remaining -= 1
            searchStart = found.upperBound
        }
        return nil
    }

    private static func trimWhitespace(
        from text: String
    ) -> (leading: String, trimmed: String, trailing: String)? {
        guard let firstNonWS = text.firstIndex(where: { !$0.isWhitespace }),
              let lastNonWS = text.lastIndex(where: { !$0.isWhitespace })
        else { return nil }
        let afterLast = text.index(after: lastNonWS)
        return (
            leading: String(text[..<firstNonWS]),
            trimmed: String(text[firstNonWS..<afterLast]),
            trailing: String(text[afterLast...])
        )
    }

    // MARK: - Event handling (called from monitor closures via MainActor.assumeIsolated)

    /// Returns true if the key event should be consumed by this layer.
    ///
    /// Two roles, both required to close the show-animation dead window:
    /// 1. **Open** — with a live selection and no open popover, a typeable key
    ///    opens the comment form and seeds the first character.
    /// 2. **Forward** — while the popover is showing but the text view is not
    ///    yet first responder, further typeable keys are inserted into the
    ///    pending comment buffer (not dropped on the read-only document view).
    ///
    /// Once the comment text view is first responder, returns `false` so AppKit
    /// delivers keystrokes to it normally. Does not disable the monitor.
    func shouldConsumeKeyEvent(
        chars: String?,
        mods: NSEvent.ModifierFlags,
        window: NSWindow?
    ) -> Bool {
        guard isActive else { return false }
        guard isKeyEventForThisLayer(window) else { return false }
        guard !isReadOnly, !suppressTypeToComment else { return false }

        if isShowingPopover {
            // Stop intercepting only when this event will reach the focused text
            // view. During the popover animation its window may already have a
            // first responder but host-window events still need forwarding.
            if isCommentTextViewFirstResponder, commentTextView?.window === window {
                needsCommentTextFocus = false
                return false
            }
            // Host-window events keep forwarding only while the comment field or
            // this layer's document still owns focus. A sibling input in the same
            // window (or a tab that is no longer Review) must type normally.
            if window === hostWindow {
                let commentOwnsFocus = isCommentTextViewFirstResponder
                let documentOwnsFocus = firstResponderIsInRegion(window)
                guard commentOwnsFocus || documentOwnsFocus else { return false }
            }
            if isCommentTextViewFirstResponder {
                return forwardKeystrokeToPendingComment(chars: chars, mods: mods)
            }
            // Dead window: popover is up (or animating) but the form is not yet
            // first responder. Forward typeable characters into the buffer.
            guard needsCommentTextFocus else { return false }
            return forwardKeystrokeToPendingComment(chars: chars, mods: mods)
        }

        let cleanMods = mods.intersection(.deviceIndependentFlagsMask)
        guard cleanMods.isSubset(of: [.shift, .capsLock]) else { return false }
        guard
            let str = chars,
            str.count == 1,
            let char = str.first,
            Self.isTypeToCommentOpener(char)
        else { return false }
        guard firstResponderIsInRegion(window) else { return false }
        guard hasCurrentSelection() else { return false }
        requestNewComment(firstChar: char)
        return true
    }

    /// Whether a key event's window belongs to this layer's host or its open
    /// comment popover. Local monitors fire for every window in the app; during
    /// the show animation events still target the host, and once the popover
    /// becomes key they target the popover window.
    private func isKeyEventForThisLayer(_ window: NSWindow?) -> Bool {
        if window === hostWindow { return true }
        if isShowingPopover,
           let popoverWindow = activePopover?.contentViewController?.view.window,
           window === popoverWindow {
            return true
        }
        if isShowingPopover, window === commentTextView?.window { return true }
        return false
    }

    /// Characters that open the form via type-to-comment (selection + key).
    /// Space is excluded so it does not steal from normal document scrolling.
    private static func isTypeToCommentOpener(_ char: Character) -> Bool {
        char.isLetter || char.isNumber || char.isPunctuation || char.isSymbol
    }

    /// Characters accepted into the pending comment buffer during the dead window.
    /// Includes space so multi-word typing is preserved; excludes newlines (Return
    /// should not submit until the form actually has focus).
    private static func isPendingCommentChar(_ char: Character) -> Bool {
        isTypeToCommentOpener(char) || char == " "
    }

    /// Inserts a typeable keystroke into the comment form while the popover is
    /// visible but the text view is not yet first responder. Prefer a live
    /// `NSTextView.insertText` when the view exists (binding-independent);
    /// otherwise append to `pendingTypeahead` for the popover to seed from.
    @discardableResult
    func forwardKeystrokeToPendingComment(
        chars: String?,
        mods: NSEvent.ModifierFlags
    ) -> Bool {
        let cleanMods = mods.intersection(.deviceIndependentFlagsMask)
        guard cleanMods.isSubset(of: [.shift, .capsLock]) else { return false }
        guard
            let str = chars,
            str.count == 1,
            let char = str.first,
            Self.isPendingCommentChar(char)
        else { return false }

        if let textView = commentTextView {
            textView.insertText(
                String(char),
                replacementRange: NSRange(location: NSNotFound, length: 0)
            )
        } else {
            pendingTypeahead.append(char)
        }
        // Retry only while the initial focus claim is pending. Once it has landed,
        // do not steal focus back from Cancel or Comment after the user tabs away.
        claimCommentTextFocus()
        return true
    }

    /// Whether a right-click at `locationInWindow` belongs to this layer's
    /// document and should open the comment menu. Extracted so tests can assert
    /// consumption without running `NSMenu.popUp`'s nested tracking loop.
    func canHandleRightClick(locationInWindow: NSPoint, window: NSWindow?) -> Bool {
        guard let window, window === hostWindow else { return false }
        guard !isReadOnly, regionContains(windowPoint: locationInWindow) else { return false }
        guard !isShowingPopover, hasCurrentSelection() else { return false }
        return window.contentView != nil
    }

    /// Returns true if the right-click event is consumed (shows our custom context menu).
    ///
    /// `NSMenu.popUp(positioning:at:in:)` interprets `at:` in the *receiving view's*
    /// coordinate system. Under SwiftUI, `window.contentView` is an NSHostingView whose
    /// `isFlipped` is true, while `event.locationInWindow` is in the window's bottom-left
    /// space — passing the window point directly inverts Y and pops the menu at
    /// `viewHeight - clickY`. Route through `windowPointToView` to apply the flip.
    func handleRightClick(locationInWindow: NSPoint, window: NSWindow?) -> Bool {
        guard canHandleRightClick(locationInWindow: locationInWindow, window: window) else { return false }
        guard let window, let view = window.contentView else { return false }

        let menu = NSMenu()
        let target = CommentMenuTarget(layer: self)
        let addItem = NSMenuItem(
            title: "Add Comment",
            action: #selector(CommentMenuTarget.addCommentAction),
            keyEquivalent: ""
        )
        addItem.target = target
        addItem.representedObject = target   // keep target alive during menu
        menu.addItem(addItem)
        menu.addItem(.separator())
        menu.addItem(
            NSMenuItem(title: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c"))

        let pointInView = windowPointToView(locationInWindow, in: view)
        coordLog.info("handleRightClick: popUp at view-coords \(NSStringFromPoint(pointInView)) in \(NSStringFromClass(type(of: view))) (was: locationInWindow \(NSStringFromPoint(locationInWindow)) — passing window coords to a flipped contentView produced the top↔bottom mirror)")
        menu.popUp(positioning: nil, at: pointInView, in: view)
        return true
    }
}

// MARK: - NSPopoverDelegate

extension CommentLayer: NSPopoverDelegate {
    /// Re-asserts first responder after AppKit's popover key-window transition.
    /// Earlier claims (from `setCommentTextView` / `updateNSView`) can be reset by
    /// that transition; this is one of several claim sites, not the sole one-shot.
    /// Keystrokes arriving before this fires are preserved by
    /// `forwardKeystrokeToPendingComment`, not by waiting for this callback.
    nonisolated func popoverDidShow(_ notification: Notification) {
        MainActor.assumeIsolated {
            // Force: the key-window transition may have wiped an earlier claim
            // that already cleared needsCommentTextFocus.
            self.claimCommentTextFocus(force: true)
        }
    }

    /// Called by AppKit when the popover finishes closing, whether by user dismissal or
    /// programmatic close. Resets authoring state. The extension lives in the same file
    /// so it can access private members directly.
    nonisolated func popoverDidClose(_ notification: Notification) {
        let closed = notification.object as? NSPopover
        Task { @MainActor [weak self] in
            guard let self else { return }
            guard self.activePopover === closed else { return }
            self.isShowingPopover = false
            self.pendingTypeahead = ""
            self.pendingQuotedText = ""
            self.pendingShownRange = nil
            self.pendingOccurrenceIndex = 0
            self.pendingResumeDraft = false
            self.needsCommentTextFocus = false
            self.activePopover = nil
            self.commentTextView = nil
            self.anchorInteractionScreenPoint = nil
            self.anchorInteractionView = nil
            self.anchorTextBeforeSelection = nil
        }
    }
}

// MARK: - Menu action target

private final class CommentMenuTarget: NSObject, @unchecked Sendable {
    let layer: CommentLayer
    init(layer: CommentLayer) { self.layer = layer }

    @objc func addCommentAction(_ sender: Any?) {
        Task { @MainActor in layer.requestNewComment() }
    }
}

// MARK: - Artifact reference

/// Identifies the document a viewer's comments attach to. Mirrors the engine's
/// two-part `artifact_kind` + `artifact_id` key (`work_comments`). Threaded into
/// `.withComments(artifact:)` so comments land on the right document.
struct CommentArtifactRef: Equatable {
    let kind: String
    let id: String
    var guideVersionId: String? = nil

    static func reviewGuide(seriesID: String, versionID: String) -> CommentArtifactRef {
        CommentArtifactRef(kind: WireArtifactKind.reviewGuide, id: seriesID, guideVersionId: versionID)
    }

    /// A comment on an engine-owned work-item description. `artifact_id` is the
    /// raw work-item id.
    static func workItem(id: String) -> CommentArtifactRef {
        CommentArtifactRef(kind: WireArtifactKind.workItem, id: id)
    }

    /// A comment on a markdown file under a PR's branch. `artifact_id` is the
    /// synthetic `pr_doc:<repo_remote_url>:<branch>:<path>` composite the engine
    /// keys on (`design_detector.rs` / `products_design.rs`).
    static func prDoc(repoRemoteURL: String, branch: String, path: String) -> CommentArtifactRef {
        CommentArtifactRef(kind: WireArtifactKind.prDoc, id: "pr_doc:\(repoRemoteURL):\(branch):\(path)")
    }
}

// MARK: - Window binding

/// Full-size `NSView` that captures its hosting `NSWindow` and this viewer's
/// on-screen region, and forwards both to a `CommentLayer` so the layer's
/// NSEvent monitors can scope themselves to the right window and ignore
/// selections and clicks that belong to other inputs in the same window
/// (see `CommentLayer.hostWindow` and `CommentLayer.scopeView`). Mirrors the
/// deferred-capture pattern used by `WindowMenuRegistrar` in `DesignsView.swift`:
/// the view isn't attached to a window yet when `makeNSView` runs, so the first
/// capture is deferred one runloop tick. `updateNSView` re-applies on every
/// SwiftUI layout pass in case AppKit later reparents the hierarchy into a
/// different window (e.g. tab detachment).
///
/// The binder must fill the commented viewer. It is a SwiftUI background, so
/// its size comes from the viewer; a zero frame would make every region check
/// fail closed. Hits pass through so the binder never intercepts clicks meant
/// for the document, sidebar, or rail.
private struct CommentLayerWindowBinder: NSViewRepresentable {
    let layer: CommentLayer

    func makeNSView(context: Context) -> CommentLayerScopeView {
        let view = CommentLayerScopeView()
        DispatchQueue.main.async { [weak layer] in
            layer?.setScopeView(view)
            layer?.setHostWindow(view.window)
        }
        return view
    }

    func updateNSView(_ nsView: CommentLayerScopeView, context: Context) {
        layer.setScopeView(nsView)
        layer.setHostWindow(nsView.window)
    }
}

/// Transparent region probe. Must not participate in hit testing: it sits
/// behind the whole viewer as a SwiftUI background and would otherwise steal
/// clicks in gaps of the markdown, sidebar, or rail.
private final class CommentLayerScopeView: NSView {
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
}

// MARK: - View modifier

/// Wraps a markdown viewer with the full comment affordance:
/// sidebar, "Add Comment" button, popover authoring form, and three entry paths
/// (type-to-comment, right-click context menu, ⌘⇧K).
///
/// When `artifact` is non-nil and a [`CommentBackend`] is present in the
/// environment (injected as `\.commentBackend`), comments are engine-backed and
/// persist. Otherwise the layer runs in-memory (artifact-less viewers, tests).
///
/// Usage:
/// ```swift
/// MarkdownViewerView(...)
///     .withComments(artifact: .prDoc(repoRemoteURL: …, branch: …, path: …), source: markdown)
/// ```
struct WithCommentsModifier: ViewModifier {
    let artifact: CommentArtifactRef?
    let source: String
    let baseURL: URL?

    @Environment(\.commentBackend) private var commentBackend
    @Environment(\.commentsReadOnly) private var commentsReadOnly
    @Environment(\.commentsActive) private var commentsActive
    @Environment(\.openOriginalGuide) private var openOriginalGuide
    @StateObject private var layer = CommentLayer()
    /// The full comment sidebar is collapsed by default: an engine-backed doc
    /// with no comments no longer opens onto a wide empty sidebar. It
    /// auto-expands when the doc gains comments (a fresh add, or an
    /// engine-backed doc whose existing comments load) and can be toggled by
    /// hand via the collapsed rail's expand button / the sidebar's collapse
    /// button. Expansion lives on the layer so a read-only viewer can still
    /// reopen the sidebar to reach "Show resolved".
    ///
    /// Note the trap this avoids: keying visibility off `!layer.comments.isEmpty`
    /// alone would make a doc whose comments are all *resolved* (filtered out of
    /// `comments` unless `showResolved`) collapse and take the "Show resolved"
    /// toggle with it, leaving resolved comments unreachable. The rail's expand
    /// button is always present on engine-backed docs, so the full sidebar — and
    /// with it that toggle — is always one click away.

    func body(content: Content) -> some View {
        let commentedAnchors = layer.currentVersionComments.filter(\.isHighlightable).map(\.displayAnchor)
        let flashingAnchor = layer.flashingAnchor

        HStack(spacing: 0) {
            content
                .environment(\.commentedAnchors, commentedAnchors)
                .environment(\.commentFlashAnchor, flashingAnchor)

            Divider()
            if layer.sidebarExpanded {
                CommentSidebar(layer: layer, onCollapse: { layer.sidebarExpanded = false })
                    .frame(width: 280)
            } else {
                CollapsedCommentRail(
                    commentCount: layer.currentVersionComments.count,
                    isEngineBacked: layer.isEngineBacked,
                    onExpand: { layer.sidebarExpanded = true },
                    onAddComment: { layer.requestNewComment() }
                )
            }
        }
        // Auto-expand the first time the doc has comments to show — a just-added
        // comment, or an engine-backed doc's existing comments arriving. A
        // manual collapse afterwards sticks (no empty→non-empty transition to
        // re-trigger it) until comments next go from none to some.
        .onChange(of: layer.comments.isEmpty) { _, isEmpty in
            if !isEmpty { layer.sidebarExpanded = true }
        }
        // Hidden button for ⌘⇧K shortcut (⌘⇧M is already the Metrics panel shortcut).
        .background {
            Button("") {
                if layer.hasCurrentSelection() { layer.requestNewComment() }
            }
            .keyboardShortcut("k", modifiers: [.command, .shift])
            .frame(width: 0, height: 0)
            .hidden()
        }
        // Binds `layer.hostWindow` and `layer.scopeView`. The binder must fill
        // the viewer: its frame is the event region for type-to-comment and
        // right-click.
        .background(CommentLayerWindowBinder(layer: layer))
        .environment(\.suppressTypeToComment, Binding(
            get: { layer.suppressTypeToComment },
            set: { layer.suppressTypeToComment = $0 }
        ))
        .onAppear {
            layer.isReadOnly = commentsReadOnly
            layer.applyActiveState(commentsActive)
            layer.openOriginalGuide = openOriginalGuide
            layer.configure(source: source, baseURL: baseURL, artifact: artifact, backend: commentBackend)
            if layer.draftStore.hasPendingResume(for: layer.guideVersionId) {
                layer.sidebarExpanded = true
                layer.resumeGuideDraft()
            } else if layer.guideDraft != nil {
                layer.sidebarExpanded = true
            }
            layer.installMonitors()
        }
        .onChange(of: commentsReadOnly) { _, value in
            layer.isReadOnly = value
        }
        .onChange(of: commentsActive) { _, value in
            layer.applyActiveState(value)
        }
        .onChange(of: source) { _, newSource in
            layer.updateSource(newSource, baseURL: baseURL)
        }
        .onDisappear {
            layer.removeMonitors()
            layer.unbindFromEngine()
        }
    }
}

/// The collapsed state of the comment affordance: a slim vertical rail on the
/// right edge of a markdown viewer. Replaces the earlier floating "Add Comment"
/// overlay with an explicit, always-present expand affordance, so the full
/// sidebar (and its "Show resolved" toggle) is always reachable — including on a
/// doc whose comments are all resolved and therefore absent from `commentCount`.
struct CollapsedCommentRail: View {
    @Environment(\.commentsReadOnly) private var readOnly
    /// Number of currently-listed (unresolved, unless `showResolved`) comments,
    /// shown as a badge on the expand button when non-zero.
    let commentCount: Int
    /// Whether the layer persists through the engine. When true the expand
    /// button is always offered (resolved comments may exist even when
    /// `commentCount` is 0); when false it is offered only once in-memory
    /// comments exist.
    let isEngineBacked: Bool
    let onExpand: () -> Void
    let onAddComment: () -> Void

    /// Whether to offer the expand button. Engine-backed docs always offer it —
    /// resolved comments (absent from `commentCount`) may still be reachable only
    /// by expanding to the "Show resolved" toggle. In-memory docs offer it only
    /// once there is at least one comment to reveal. Pure so the
    /// resolved-reachability guarantee is unit-testable.
    static func shouldOfferExpand(commentCount: Int, isEngineBacked: Bool) -> Bool {
        isEngineBacked || commentCount > 0
    }

    /// Add Comment is the only rail control that mutates. Expand stays
    /// available while read-only so resolved comments remain reachable.
    static func addCommentDisabled(readOnly: Bool) -> Bool { readOnly }

    private var showExpandButton: Bool {
        Self.shouldOfferExpand(commentCount: commentCount, isEngineBacked: isEngineBacked)
    }

    var body: some View {
        VStack(spacing: 12) {
            Button(action: onAddComment) {
                Image(systemName: "bubble.left.and.text.bubble.right")
                    .font(.callout)
            }
            .buttonStyle(.plain)
            .disabled(Self.addCommentDisabled(readOnly: readOnly))
            .help("Select text, then click or press ⌘⇧K to add a comment")
            .accessibilityLabel("Add Comment")
            .accessibilityIdentifier("comment-rail-add")

            if showExpandButton {
                Button(action: onExpand) {
                    Image(systemName: "text.bubble")
                        .font(.callout)
                        .overlay(alignment: .topTrailing) {
                            if commentCount > 0 {
                                Text("\(commentCount)")
                                    .font(.system(size: 9, weight: .bold))
                                    .monospacedDigit()
                                    .foregroundStyle(.white)
                                    .padding(.horizontal, 3)
                                    .padding(.vertical, 1)
                                    .background(Capsule().fill(Color.accentColor))
                                    .offset(x: 8, y: -8)
                            }
                        }
                }
                .buttonStyle(.plain)
                .help("Show comments")
                .accessibilityLabel("Show comments")
                .accessibilityIdentifier("comment-rail-expand")
            }

            Spacer(minLength: 0)
        }
        .padding(.horizontal, 8)
        .padding(.top, 20)
        .frame(width: 36)
        .frame(maxHeight: .infinity, alignment: .top)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}

extension View {
    /// Attach the comment affordance. Pass the rendered markdown `source` (the
    /// anchor projection is derived from it) and, to persist through the engine,
    /// the `artifact` the doc corresponds to.
    func withComments(
        artifact: CommentArtifactRef? = nil,
        source: String = "",
        baseURL: URL? = nil
    ) -> some View {
        modifier(WithCommentsModifier(artifact: artifact, source: source, baseURL: baseURL))
    }
}

// MARK: - Environment keys

private struct CommentedAnchorsKey: EnvironmentKey {
    static var defaultValue: [CommentAnchor] { [] }
}

private struct CommentFlashAnchorKey: EnvironmentKey {
    static var defaultValue: CommentAnchor? { nil }
}

/// The engine facade the comment layer persists through. `nil` (the default)
/// leaves the layer in-memory; `BossMacApp` injects `chatModel.commentBridge`
/// into the markdown-viewer scenes. Using `@Environment` (not `@EnvironmentObject`)
/// means an un-injected host (e.g. a unit test) reads `nil` rather than crashing.
private struct CommentBackendKey: EnvironmentKey {
    static var defaultValue: (any CommentBackend)? { nil }
}

/// See `CommentLayer.suppressTypeToComment` for the focus-contention rule
/// this backs. Default is a no-op constant binding so a host with no
/// `WithCommentsModifier` in its ancestry (e.g. a unit test) reads/writes
/// harmlessly rather than crashing.
private struct SuppressTypeToCommentKey: EnvironmentKey {
    static var defaultValue: Binding<Bool> { .constant(false) }
}

private struct CommentsReadOnlyKey: EnvironmentKey {
    static let defaultValue = false
}

private struct CommentsActiveKey: EnvironmentKey {
    static let defaultValue = true
}

extension EnvironmentValues {
    /// False while a comment-enabled viewer is mounted but not the visible slot.
    var commentsActive: Bool {
        get { self[CommentsActiveKey.self] }
        set { self[CommentsActiveKey.self] = newValue }
    }

    var commentsReadOnly: Bool {
        get { self[CommentsReadOnlyKey.self] }
        set { self[CommentsReadOnlyKey.self] = newValue }
    }

    var commentedAnchors: [CommentAnchor] {
        get { self[CommentedAnchorsKey.self] }
        set { self[CommentedAnchorsKey.self] = newValue }
    }

    var commentFlashAnchor: CommentAnchor? {
        get { self[CommentFlashAnchorKey.self] }
        set { self[CommentFlashAnchorKey.self] = newValue }
    }

    var commentBackend: (any CommentBackend)? {
        get { self[CommentBackendKey.self] }
        set { self[CommentBackendKey.self] = newValue }
    }

    var suppressTypeToComment: Binding<Bool> {
        get { self[SuppressTypeToCommentKey.self] }
        set { self[SuppressTypeToCommentKey.self] = newValue }
    }
}
