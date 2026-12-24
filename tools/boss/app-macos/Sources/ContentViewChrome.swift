import AppKit
import os.log
import SwiftUI
import UpdateCore

func shouldShowEngineUnreachableBanner(
    isConnected: Bool,
    showConnectionLostBanner: Bool,
    supervisionState: EngineSupervisionState
) -> Bool {
    !isConnected && (showConnectionLostBanner || supervisionState != .running)
}

/// Whether any titlebar chrome banner has something to show. The accessory is
/// installed and visible exactly when this is true.
func chromeBannersPresent(
    isConnected: Bool,
    showConnectionLostBanner: Bool,
    supervisionState: EngineSupervisionState,
    hasHealthIssues: Bool,
    hasDisconnectedActionNotice: Bool,
    hasWorkErrorMessage: Bool,
    hasRollbackNotice: Bool,
    hasConditionNotices: Bool = false
) -> Bool {
    shouldShowEngineUnreachableBanner(
        isConnected: isConnected,
        showConnectionLostBanner: showConnectionLostBanner,
        supervisionState: supervisionState
    )
        || (isConnected && (hasHealthIssues || hasConditionNotices))
        || hasDisconnectedActionNotice
        || hasWorkErrorMessage
        || hasRollbackNotice
}

struct ResizeDivider: NSViewRepresentable {
    let currentWidth: CGFloat
    let minWidth: CGFloat
    let maxWidth: CGFloat
    var growsToRight: Bool = false
    let onWidthChanged: (CGFloat) -> Void

    func makeNSView(context: Context) -> ResizeDividerView {
        let view = ResizeDividerView()
        view.minWidth = minWidth
        view.maxWidth = maxWidth
        view.currentWidth = currentWidth
        view.growsToRight = growsToRight
        view.onWidthChanged = onWidthChanged
        return view
    }

    func updateNSView(_ nsView: ResizeDividerView, context: Context) {
        nsView.minWidth = minWidth
        nsView.maxWidth = maxWidth
        nsView.currentWidth = currentWidth
        nsView.growsToRight = growsToRight
        nsView.onWidthChanged = onWidthChanged
    }
}

class ResizeDividerView: NSView {
    var minWidth: CGFloat = 280
    var maxWidth: CGFloat = 600
    /// The Boss panel's current width, mirrored from the SwiftUI
    /// model. The drag math anchors on this at mouseDown — see the
    /// note in `mouseDown`.
    var currentWidth: CGFloat = 0
    var growsToRight = false
    var onWidthChanged: ((CGFloat) -> Void)?

    private var dragStartWidth: CGFloat = 0
    private var dragStartMouseX: CGFloat = 0
    private var isHovering = false
    private var isDragging = false

    /// X offset of the visible 1pt separator line within the view's
    /// bounds. The strip is anchored at the Boss pane's leading edge,
    /// so x = 0 is the boundary and the rest of the strip extends
    /// into the Boss pane as an invisible grip area.
    private let visibleLineX: CGFloat = 0

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        for area in trackingAreas {
            removeTrackingArea(area)
        }
        // `.cursorUpdate` is what actually drives the resize cursor.
        // The SwiftUI overlay hosts this NSView inside the detail pane
        // of a NavigationSplitView (NSSplitView under the hood), and
        // that container intercepts the AppKit cursor-rect machinery —
        // `resetCursorRects` / `addCursorRect` is not called reliably
        // for descendant views, so the cursor never flips on hover.
        // Routing cursor swaps through the tracking area's
        // `cursorUpdate(_:)` event bypasses that and works regardless
        // of the parent container.
        let area = NSTrackingArea(
            rect: bounds,
            options: [.mouseEnteredAndExited, .cursorUpdate, .activeInKeyWindow, .inVisibleRect],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(area)
    }

    override func draw(_ dirtyRect: NSRect) {
        super.draw(dirtyRect)
        // Visible 1pt separator line at the boundary between the
        // worker grid and the Boss pane. The rest of the view bounds
        // is invisible grab strip — cursor + drag hit area, but not
        // painted.
        let lineX = visibleLineX
        NSColor.separatorColor.setFill()
        NSRect(x: lineX, y: 0, width: 1, height: bounds.height).fill()

        // Hover/active feedback: thicken and tint the line so the
        // user can see that the divider is grabbable / being dragged.
        // Drawn slightly inside the strip so it stays within bounds.
        if isDragging || isHovering {
            let alpha: CGFloat = isDragging ? 0.85 : 0.45
            NSColor.controlAccentColor.withAlphaComponent(alpha).setFill()
            NSRect(x: lineX, y: 0, width: 2, height: bounds.height).fill()
        }
    }

    /// Fires while the cursor is inside the tracking area. Setting
    /// the cursor here (instead of via `addCursorRect`) sidesteps the
    /// NSSplitView ancestor that would otherwise swallow cursor-rect
    /// management for descendant SwiftUI-hosted views. AppKit clears
    /// the cursor automatically when the pointer leaves the tracking
    /// area, so there's no stale-resize-cursor risk.
    override func cursorUpdate(with event: NSEvent) {
        NSCursor.resizeLeftRight.set()
    }

    override func mouseEntered(with event: NSEvent) {
        isHovering = true
        // Belt-and-suspenders: `cursorUpdate` is the primary path, but
        // setting on entry guarantees the swap fires on the first
        // hover even if the tracking area's initial `cursorUpdate`
        // hasn't been dispatched yet.
        NSCursor.resizeLeftRight.set()
        needsDisplay = true
    }

    override func mouseExited(with event: NSEvent) {
        isHovering = false
        // Restore the arrow on exit. Without this, the resize cursor
        // can linger on app-focus changes or when leaving via a route
        // that doesn't trigger another view's `cursorUpdate`.
        NSCursor.arrow.set()
        needsDisplay = true
    }

    override func mouseDown(with event: NSEvent) {
        // Anchor on the panel's width as reported by the SwiftUI model
        // rather than `superview.bounds.width` — the superview here is
        // the SwiftUI host of the (narrow) divider strip itself, not
        // the Boss panel. Using its width as the anchor produces a
        // tiny initial value (≈ the strip width) and clamps every
        // drag straight to `minWidth`, which is exactly the bug this
        // change fixes.
        dragStartWidth = currentWidth
        dragStartMouseX = event.locationInWindow.x
        isDragging = true
        needsDisplay = true
    }

    override func mouseDragged(with event: NSEvent) {
        let deltaX = event.locationInWindow.x - dragStartMouseX
        let deltaWidth = growsToRight ? deltaX : -deltaX
        let newWidth = max(minWidth, min(maxWidth, dragStartWidth + deltaWidth))
        onWidthChanged?(newWidth)
    }

    override func mouseUp(with event: NSEvent) {
        isDragging = false
        needsDisplay = true
    }
}

/// Persistent, full-width strip pinned to the top of the window when
/// the engine socket can't be reached. Replaces the prior "Work Error"
/// modal that re-popped every dismissal during a reconnect storm (see
/// `ChatViewModel.handle` for the matching transport-error suppression
/// path).
///
/// Carries a "Restart engine" affordance so a stale or hung engine
/// process can be recovered without a shell `pkill` (issue #697). The
/// button drives `ChatViewModel.restartEngine()`, which terminates the
/// engine via the token-auth shutdown RPC (falling back to SIGTERM/
/// SIGKILL when the socket is dead) and relaunches it; the reconnect
/// loop picks the new socket up automatically.

struct EngineUnreachableBanner: View {
    let isRestarting: Bool
    let supervisionState: EngineSupervisionState
    let onRestart: () -> Void

    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.white)
                .padding(.top, 2)
            Text(headlineText)
                .font(.callout.weight(.semibold))
                .foregroundStyle(.white)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
            Button(action: onRestart) {
                Text(isRestarting ? "Restarting…" : "Restart engine")
                    .font(.callout.weight(.semibold))
            }
            .buttonStyle(.bordered)
            .controlSize(.small)
            .tint(.white)
            .disabled(isRestarting)
            .help("Terminate the unresponsive engine and start a fresh one.")
            .accessibilityHint("Terminates the unresponsive engine and starts a fresh one.")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.red.opacity(0.85))
        .accessibilityElement(children: .contain)
    }

    private var headlineText: String {
        if isRestarting {
            return "Restarting Boss engine…"
        }
        switch supervisionState {
        case .running:
            return "Boss engine is unreachable — reconnecting…"
        case .restarting(let attempt, let retryAfter):
            return "Boss engine is unreachable — retrying (attempt \(attempt) in \(Int(retryAfter))s)…"
        case .restartFailed(let attempt, let message, _):
            if let attempt {
                return "Boss engine restart attempt \(attempt) failed: \(message)"
            }
            return "Boss engine failed to start: \(message)"
        case .gaveUp(let attempts, let lastError):
            if let lastError {
                return "Boss engine is unreachable after \(attempts) failed restart attempts: \(lastError)"
            }
            return "Boss engine is unreachable after \(attempts) restart attempts."
        }
    }
}

/// Chrome-level banner surfacing engine-health issues: missing
/// `ANTHROPIC_API_KEY`, dispatch paused, `syspolicyd` wedged, and any
/// future issue the engine emits. Introduced after #699. The first
/// issue's title renders inline; the chevron expands all issues with
/// their remediation bodies.

struct EngineHealthBanner: View {
    let issues: [EngineHealthIssue]
    /// Trigger for the `dispatch_paused` issue's "Unpause" affordance.
    /// Fires `ChatViewModel.resumeDispatch()`, the same
    /// `SetDispatchPaused { paused: false }` RPC `bossctl dispatch
    /// resume` uses — the engine owns the actual state change, this
    /// button is a thin trigger.
    let onUnpauseDispatch: () -> Void
    /// Engine conditions that meet the owner-attention bar. Context-only
    /// conditions are deliberately absent; they live on cards and in the
    /// CI & Host Health window.
    var conditions: [EngineCondition] = []
    @State private var isExpanded: Bool = false

    init(
        issues: [EngineHealthIssue],
        onUnpauseDispatch: @escaping () -> Void,
        conditions: [EngineCondition] = [],
        initiallyExpanded: Bool = false
    ) {
        self.issues = issues
        self.onUnpauseDispatch = onUnpauseDispatch
        self.conditions = conditions
        _isExpanded = State(initialValue: initiallyExpanded)
    }

    /// `true` when the paused-dispatch issue is present, driving the
    /// banner's "Unpause" button.
    private var isDispatchPaused: Bool {
        issues.contains { $0.kind == "dispatch_paused" }
    }

    /// Highest severity in the issue list — drives banner color so a
    /// single `error` row escalates an otherwise-warning banner.
    private var effectiveSeverity: String {
        if issues.contains(where: { $0.severity == "error" })
            || conditions.contains(where: { $0.isErrorSeverity }) {
            return "error"
        }
        return "warning"
    }

    private var background: Color {
        effectiveSeverity == "error"
            ? Color.red.opacity(0.85)
            : Color.orange.opacity(0.85)
    }

    private var iconName: String {
        effectiveSeverity == "error"
            ? "exclamationmark.octagon.fill"
            : "exclamationmark.triangle.fill"
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(alignment: .top, spacing: 8) {
                FullRowDisclosureHeader(isExpanded: $isExpanded) {
                    HStack(alignment: .top, spacing: 8) {
                        Image(systemName: iconName)
                            .foregroundStyle(.white)
                            .padding(.top, 2)
                        // No lineLimit: height grows with Dynamic Type and
                        // long pause-since strings so the parent VStack
                        // (ContentView) reserves real space instead of a
                        // hardcoded top padding.
                        Text(headlineText)
                            .font(.callout.weight(.semibold))
                            .foregroundStyle(.white)
                            .multilineTextAlignment(.leading)
                            .fixedSize(horizontal: false, vertical: true)
                        Spacer(minLength: 0)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .foregroundStyle(.white)
                .help(FriendlyDateProse.engine(issues.first?.body ?? conditions.first?.handlingSummary ?? "").text)

                if isDispatchPaused {
                    Button(action: onUnpauseDispatch) {
                        Text("Unpause")
                            .font(.callout.weight(.semibold))
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .tint(.white)
                    .help("Resume global dispatch (same as `bossctl dispatch resume`).")
                    .accessibilityHint("Resumes global dispatch.")
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
            .frame(maxWidth: .infinity, alignment: .leading)

            if isExpanded {
                VStack(alignment: .leading, spacing: 6) {
                    // Keyed by position, not `issue.id` (the kind): the engine
                    // can report several issues of one kind at once — one
                    // spawn-failure streak alert per driver and worker kind —
                    // and duplicate ids would render the first one repeatedly.
                    ForEach(Array(issues.enumerated()), id: \.offset) { _, issue in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(issue.title)
                                .font(.callout.weight(.semibold))
                                .foregroundStyle(.white)
                                .fixedSize(horizontal: false, vertical: true)
                            EngineText(issue.body)
                                .font(.caption)
                                .foregroundStyle(.white.opacity(0.92))
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    ForEach(conditions) { condition in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(condition.noticeTitle())
                                .font(.callout.weight(.semibold))
                                .foregroundStyle(.white)
                                .fixedSize(horizontal: false, vertical: true)
                            if !condition.handlingSummary.isEmpty {
                                EngineText(condition.handlingSummary)
                                    .font(.caption)
                                    .foregroundStyle(.white.opacity(0.92))
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                            EngineText(condition.evidence)
                                .font(.caption)
                                .foregroundStyle(.white.opacity(0.92))
                                .fixedSize(horizontal: false, vertical: true)
                            if let coordinator = condition.coordinatorExplanation, !coordinator.isEmpty {
                                EngineText("Background coordinator: \(coordinator)")
                                    .font(.caption)
                                    .foregroundStyle(.white.opacity(0.92))
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                            EngineText("Recommended: \(condition.recommendedHandling)")
                                .font(.caption)
                                .foregroundStyle(.white.opacity(0.92))
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 14)
                .padding(.bottom, 10)
            }
        }
        .background(background)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(accessibilityLabel)
    }

    private var headlineText: String { Self.headline(for: issues, conditions: conditions) }

    private var accessibilityLabel: String {
        Self.accessibilityLabel(for: issues, conditions: conditions)
    }

    /// The collapsed banner's one line: the first entry's engine-written
    /// title, verbatim, plus a count of the rest. The engine orders issues and
    /// conditions by priority and owns the wording; nothing here is inferred.
    /// Static so tests can pin the rendered text without hosting the view.
    static func headline(for issues: [EngineHealthIssue]) -> String {
        headline(for: issues, conditions: [])
    }

    static func headline(
        for issues: [EngineHealthIssue],
        conditions: [EngineCondition],
        now: Date = Date()
    ) -> String {
        let count = issues.count + conditions.count
        guard count > 0 else { return "" }
        let first = issues.first?.title ?? conditions.first?.noticeTitle(now: now) ?? ""
        if count == 1 {
            return first
        }
        return "\(first) (\(count - 1) more)"
    }

    /// Every entry's title and body with instants localized — the same text
    /// the expanded banner shows.
    static func accessibilityLabel(for issues: [EngineHealthIssue]) -> String {
        accessibilityLabel(for: issues, conditions: [])
    }

    static func accessibilityLabel(
        for issues: [EngineHealthIssue],
        conditions: [EngineCondition]
    ) -> String {
        let issueText = issues.map { "\($0.title). \($0.body)" }
        let conditionText = conditions.map { condition -> String in
            var parts = [condition.noticeTitle(), condition.handlingSummary, condition.evidence]
            if let coordinator = condition.coordinatorExplanation, !coordinator.isEmpty {
                parts.append("Background coordinator: \(coordinator)")
            }
            parts.append(condition.recommendedHandling)
            return parts.filter { !$0.isEmpty }.joined(separator: ". ")
        }
        return FriendlyDateProse.engine((issueText + conditionText).joined(separator: " ")).text
    }
}

/// Informational banner offering — never performing — a coordinator reset
/// when the engine reports a newer installed `claude` and/or `claude-agent-acp`
/// adapter than what the running coordinator session launched with.
/// Deliberately a separate view from `EngineHealthBanner`: that banner's color
/// represents operational fault severity (error/warning), and an available
/// update is neither. Rendered above the coordinator pane (the Picard column),
/// not as window chrome. Shown only while
/// `ChatViewModel.hasCoordinatorUpdateAvailable` is true; there is no dismiss —
/// it clears itself once a reset makes the versions match, never earlier.
struct CoordinatorUpdateBanner: View {
    let installedClaudeVersion: String?
    let installedAdapterVersion: String?
    var willAutoUpgradeWhenIdle: Bool = false
    let onReset: () -> Void
    var isCollapsed: Bool = false

    init(
        installedClaudeVersion: String?,
        installedAdapterVersion: String? = nil,
        willAutoUpgradeWhenIdle: Bool = false,
        onReset: @escaping () -> Void,
        isCollapsed: Bool = false
    ) {
        self.installedClaudeVersion = installedClaudeVersion
        self.installedAdapterVersion = installedAdapterVersion
        self.willAutoUpgradeWhenIdle = willAutoUpgradeWhenIdle
        self.onReset = onReset
        self.isCollapsed = isCollapsed
    }

    var copy: String {
        switch (installedClaudeVersion, installedAdapterVersion) {
        case (let claude?, let adapter?):
            "The coordinator is running older versions — Claude Code \(claude) and ACP adapter \(adapter) are installed."
        case (let claude?, nil):
            "The coordinator is running an older Claude Code — \(claude) is installed."
        case (nil, let adapter?):
            "The coordinator is running an older ACP adapter — \(adapter) is installed."
        case (nil, nil):
            "A newer coordinator version is installed."
        }
    }

    var autoUpgradeNote: String? {
        willAutoUpgradeWhenIdle
            ? "Will upgrade automatically once the coordinator is idle."
            : nil
    }

    private var collapsedSummary: String {
        guard let autoUpgradeNote else { return copy }
        return "\(copy) \(autoUpgradeNote)"
    }

    private var resetHelp: String {
        "Ends the coordinator's current session and starts a fresh one with the installed update, after confirming."
    }

    var body: some View {
        Group {
            if isCollapsed {
                collapsedBody
            } else {
                expandedBody
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.blue.opacity(0.85))
        .accessibilityElement(children: .contain)
    }

    /// The pane is 280...600pt wide — too narrow to keep the copy and an
    /// intrinsically-sized Reset button on one row, so the control sits
    /// under the copy; the text grows vertically via `fixedSize`.
    private var expandedBody: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .top, spacing: 8) {
                Image(systemName: "arrow.up.circle.fill")
                    .foregroundStyle(.white)
                    .padding(.top, 2)
                VStack(alignment: .leading, spacing: 4) {
                    Text(copy)
                        .font(.callout.weight(.semibold))
                        .foregroundStyle(.white)
                        .multilineTextAlignment(.leading)
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(minWidth: 0, maxWidth: .infinity, alignment: .leading)
                    if let autoUpgradeNote {
                        Text(autoUpgradeNote)
                            .font(.caption)
                            .foregroundStyle(.white.opacity(0.9))
                            .multilineTextAlignment(.leading)
                            .fixedSize(horizontal: false, vertical: true)
                            .frame(minWidth: 0, maxWidth: .infinity, alignment: .leading)
                    }
                }
            }
            HStack {
                Spacer(minLength: 0)
                Button(action: onReset) {
                    Text("Reset Coordinator…")
                        .font(.callout.weight(.semibold))
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .tint(.white)
                .fixedSize()
                .help(resetHelp)
                .accessibilityHint("Opens a confirmation to reset the coordinator session.")
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
    }

    /// The collapsed Picard strip is 88pt — not enough for the copy or
    /// Reset control. Keep the same trigger with a tappable glyph on the
    /// blue strip; hover and VoiceOver still carry the notice.
    private var collapsedBody: some View {
        Button(action: onReset) {
            Image(systemName: "arrow.up.circle.fill")
                .font(.system(size: 16, weight: .semibold))
                .foregroundStyle(.white)
                .frame(maxWidth: .infinity)
                .padding(.vertical, 8)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(collapsedSummary)
        .accessibilityLabel(collapsedSummary)
        .accessibilityHint("Opens a confirmation to reset the coordinator session.")
    }
}

// MARK: - Automation pause toggle

/// Operator-facing reason attached to a pause initiated from the toolbar.
/// The engine rejects an anonymous `SetAutomationPaused { paused: true }`;
/// this is the programmatic equivalent of `bossctl automation pause
/// --reason …` for the in-app control. Resume omits it.
enum AutomationPauseControl {
    static let toolbarReason = "Paused from Boss toolbar"

    /// Caption painted on the control. Distinct words so the two states
    /// cannot be told apart only by color or a tooltip.
    static func caption(isPaused: Bool) -> String {
        isPaused ? "Paused" : "Auto"
    }

    /// SF Symbol for the caption. Filled pause vs filled play — paired
    /// with `usesEngagedTreatment` so paused is not a quiet outline of
    /// the same glyph as running.
    static func symbolName(isPaused: Bool) -> String {
        isPaused ? "pause.fill" : "play.fill"
    }

    /// Paused is the engaged treatment (filled orange capsule). Running
    /// is a quiet outline. A glance must distinguish them without hover.
    static func usesEngagedTreatment(isPaused: Bool) -> Bool {
        isPaused
    }
}

/// Primary-toolbar control for the global automation pause. The engine
/// remains authoritative: appearance is derived from the
/// `automation_paused` health issue (the same snapshot
/// `bossctl automation state` reads), and a click sends
/// `SetAutomationPaused` — no local flag, no confirmation.
///
/// Paused vs running must be glanceable without a tooltip. The paused
/// state is an orange filled capsule (custom Text+Capsule, not a glass
/// bezel, so it survives cacheDisplay under FB20272917). The running
/// state is a quiet outline of the same size so the two cannot be
/// confused at a glance.
private struct AutomationPausePresentation: Equatable {
    let paused: Bool
    let connected: Bool
}

struct AutomationPauseToolbarButton: View {
    let model: ChatViewModel
    @StateObject private var presentation: WorkPresentationValue<AutomationPausePresentation>

    init(model: ChatViewModel) {
        self.model = model
        _presentation = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            AutomationPausePresentation(paused: model.isAutomationPaused, connected: model.isConnected)
        })
    }

    private var isPaused: Bool { presentation.value.paused }

    var body: some View {
        Button {
            model.toggleAutomationPaused()
        } label: {
            HStack(spacing: 4) {
                Image(systemName: AutomationPauseControl.symbolName(isPaused: isPaused))
                    .font(.caption.weight(.bold))
                Text(AutomationPauseControl.caption(isPaused: isPaused))
                    .font(.caption.weight(.semibold))
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 4)
            .frame(minHeight: ToolbarControlMetrics.minControlHeight)
            .background(labelBackground)
            .foregroundStyle(isPaused ? Color.white : Color.secondary)
            .overlay(labelOverlay)
        }
        .buttonStyle(.plain)
        .disabled(!presentation.value.connected)
        .help(isPaused
              ? "Automations are paused. Click to resume (same as `bossctl automation resume`)."
              : "Automations are running. Click to pause (same as `bossctl automation pause`).")
        .accessibilityLabel(isPaused ? "Automations paused" : "Automations running")
        .accessibilityHint(isPaused ? "Resumes automations." : "Pauses automations.")
        .accessibilityIdentifier("boss.automationPauseToggle")
        .accessibilityAddTraits(isPaused ? [.isSelected] : [])
    }

    @ViewBuilder
    private var labelBackground: some View {
        if AutomationPauseControl.usesEngagedTreatment(isPaused: isPaused) {
            Capsule().fill(Color.orange.opacity(0.95))
        } else {
            Capsule().fill(Color.clear)
        }
    }

    @ViewBuilder
    private var labelOverlay: some View {
        if AutomationPauseControl.usesEngagedTreatment(isPaused: isPaused) {
            EmptyView()
        } else {
            Capsule().strokeBorder(Color.secondary.opacity(0.55), lineWidth: 1)
        }
    }
}

// MARK: - Update badge

/// Trailing toolbar button that appears when an update is available in Notify or Automatic mode.
/// Visibility is driven by `UpdateModel`; clicking opens a popover with version info and actions.
/// Notifications bell in the primary toolbar (attentions.md — App UI). Shows
/// a count badge for the selected product's open attention groups and opens
/// the singleton Attentions window. Mirrors the `.badge(openGroupCount)`
/// pattern with an overlay (`.badge` only applies inside List/TabView).

/// Shared geometry constants for custom primary-toolbar controls.
enum ToolbarControlMetrics {
    /// Minimum height for custom toolbar controls (the automation-pause pill
    /// and badged toolbar icon buttons), matching the regular-size macOS
    /// segmented control (`NSSegmentedControl` / `WorkViewModePicker`, 24pt)
    /// so neighbouring toolbar groups share the same capsule height and
    /// vertical centering.
    static let minControlHeight: CGFloat = 24
}

/// Shared small numeric badge overlaid on a toolbar glyph. Caps its
/// displayed text using `BackgroundWorkToolbarChrome.badgeCap` so the
/// "99+" rule lives in one place across all toolbar badges.
struct ToolbarCountBadge: View {
    static let fontSize: CGFloat = 9
    static let horizontalPadding: CGFloat = 4
    static let verticalPadding: CGFloat = 1

    /// Top and bottom inset reserved around a badged toolbar glyph so the
    /// glyph stays vertically centered inside `ToolbarControlMetrics.minControlHeight`
    /// while keeping the badge inside the button's layout bounds.
    static let verticalReserve: CGFloat = 4
    /// Trailing inset reserved for 1- and 2-character badges (e.g. `"3"`, `"!"`).
    static let compactTrailingReserve: CGFloat = 16
    /// Trailing inset reserved for 3+ character badges (e.g. `"99+"`) so the
    /// wider capsule stays inside the button's bounds without covering the glyph.
    static let wideTrailingReserve: CGFloat = 22

    static func trailingReserve(for text: String?) -> CGFloat {
        guard let text else { return 0 }
        return text.count >= 3 ? wideTrailingReserve : compactTrailingReserve
    }

    let text: String
    var fill: Color

    var body: some View {
        Text(text)
            .font(.system(size: Self.fontSize, weight: .bold))
            .foregroundStyle(.white)
            .padding(.horizontal, Self.horizontalPadding)
            .padding(.vertical, Self.verticalPadding)
            .background(Capsule().fill(fill))
            .fixedSize()
    }
}

/// Overlays a `ToolbarCountBadge` at `.topTrailing` while reserving top,
/// bottom, and trailing layout space inside the button label whenever a badge
/// is present. Enforces `ToolbarControlMetrics.minControlHeight` so every
/// badged toolbar button matches neighbouring toolbar controls.
private struct ToolbarCountBadgeOverlay: ViewModifier {
    let text: String?
    let fill: Color

    func body(content: Content) -> some View {
        let hasBadge = text != nil
        content
            .padding(.top, hasBadge ? ToolbarCountBadge.verticalReserve : 0)
            .padding(.bottom, hasBadge ? ToolbarCountBadge.verticalReserve : 0)
            .padding(.trailing, ToolbarCountBadge.trailingReserve(for: text))
            .frame(minHeight: ToolbarControlMetrics.minControlHeight)
            .overlay(alignment: .topTrailing) {
                if let text {
                    ToolbarCountBadge(text: text, fill: fill)
                }
            }
    }
}

extension View {
    func toolbarCountBadge(_ text: String?, fill: Color) -> some View {
        modifier(ToolbarCountBadgeOverlay(text: text, fill: fill))
    }
}

struct NotificationsToolbarButton: View {
    @StateObject private var presentation: WorkPresentationValue<Int>

    init(model: ChatViewModel) {
        _presentation = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) { model.openAttentionGroupCount })
    }
    @Environment(\.openWindow) private var openWindow

    private var count: Int { presentation.value }

    var body: some View {
        let badge = BackgroundWorkToolbarChrome.badgeText(count: count)
        Button {
            openWindow(id: "attentions")
        } label: {
            Image(systemName: count > 0 ? "bell.badge" : "bell")
                .toolbarCountBadge(badge, fill: Color.red)
        }
        .help(count > 0
              ? "\(count) notification\(count == 1 ? "" : "s") need your attention"
              : "Notifications")
    }
}

struct UpdateBadgeToolbarButton: View {
    @ObservedObject var updateModel: UpdateModel
    @ObservedObject var quitRequest: UpdateQuitRequest
    @State private var isPopoverPresented = false

    private var popoverPresented: Binding<Bool> {
        Binding(
            get: { isPopoverPresented },
            set: { newValue in
                if newValue {
                    UpdateQuitSurfaceBinding.willPresent(quitRequest)
                }
                let wasPresented = isPopoverPresented
                isPopoverPresented = newValue
                if wasPresented && !newValue {
                    UpdateQuitSurfaceBinding.didDismiss(quitRequest)
                }
            }
        )
    }

    var body: some View {
        if let update = visibleUpdate {
            Button {
                popoverPresented.wrappedValue.toggle()
            } label: {
                Image(systemName: "arrow.down.circle.fill")
                    .foregroundStyle(Color.accentColor)
            }
            .help("Update available: Boss \(update.version.description)")
            .popover(isPresented: popoverPresented, arrowEdge: .bottom) {
                UpdateBadgePopover(
                    update: update,
                    updateModel: updateModel,
                    requestQuit: {
                        UpdateQuitSurfaceBinding.requestQuit(
                            quitRequest,
                            isPresented: isPopoverPresented
                        ) {
                            popoverPresented.wrappedValue = false
                        }
                    },
                    onDismiss: { popoverPresented.wrappedValue = false }
                )
            }
        }
    }

    private var visibleUpdate: AvailableUpdate? {
        guard updateModel.mode != .manual,
              case .available(let update) = updateModel.lastCheckResult,
              update.version.description != updateModel.skippedVersion
        else { return nil }
        return update
    }
}

private struct UpdateBadgePopover: View {
    let update: AvailableUpdate
    @ObservedObject var updateModel: UpdateModel
    let requestQuit: () -> Void
    let onDismiss: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .center, spacing: 8) {
                Image(systemName: "arrow.down.circle.fill")
                    .foregroundStyle(Color.accentColor)
                    .font(.title3)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Update Available")
                        .font(.headline)
                    Text("Boss \(update.version.description)")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 16)
            .padding(.top, 14)
            .padding(.bottom, 10)

            Divider()

            if !update.changelog.isEmpty || !update.releaseNotes.isEmpty {
                ScrollView {
                    ReleaseNotesContent(changelog: update.changelog, fallbackNotes: update.releaseNotes)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(16)
                }
                .frame(minHeight: 120, maxHeight: 320)

                Divider()
            }

            if let note = downloadStatusNote {
                Text(note)
                    .font(.caption)
                    .foregroundStyle(downloadFailed ? .orange : .secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, 16)
                    .padding(.bottom, 8)
            }
            downloadProgressBar

            HStack(spacing: 8) {
                Button("Skip This Version") {
                    updateModel.skipCurrentVersion()
                    onDismiss()
                }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                .font(.callout)

                Spacer(minLength: 0)

                Button("Later") {
                    onDismiss()
                }
                .keyboardShortcut(.cancelAction)

                UpdatePrimaryActionButton(
                    update: update,
                    updateModel: updateModel,
                    requestQuit: requestQuit,
                    onDevDownload: {
                        NSWorkspace.shared.open(releasePageURL ?? update.assetURL)
                        onDismiss()
                    }
                )
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 10)
        }
        .frame(minWidth: 300, maxWidth: 360)
    }

    /// The download progress bar, shown only while `update` is actively
    /// downloading. Determinate when the server reported a content length,
    /// indeterminate otherwise. Renders nothing for every other state.
    @ViewBuilder
    private var downloadProgressBar: some View {
        if case .downloading(let v, let progress) = updateModel.downloadState, v == update.version {
            Group {
                if let fraction = progress.fraction {
                    ProgressView(value: fraction)
                } else {
                    ProgressView()
                }
            }
            .padding(.horizontal, 16)
            .padding(.bottom, 8)
        }
    }

    private var downloadStatusNote: String? {
        if let cancelled = updateModel.quitCancelledStatusNote(for: update.version) {
            return cancelled
        }
        switch updateModel.downloadState {
        case .downloading(let v, let progress) where v == update.version:
            switch progress {
            case .determinate(let fraction):
                let pct = Int((fraction * 100).rounded())
                return pct > 0 ? "Downloading… \(pct)%" : "Downloading…"
            case .indeterminate:
                return "Downloading…"
            case .retrying:
                return progress.retryNote
            }
        case .readyToInstall(let v) where v == update.version:
            return "Downloaded and verified. Install & Relaunch to apply."
        case .installedPendingRelaunch(let v, let willRelaunch) where v == update.version:
            return willRelaunch
                ? "Installed. Quit Boss to finish — it will relaunch on the new version."
                : "Installed. Quit and reopen Boss to finish updating."
        case .failed(let v, let reason) where v == update.version:
            return "Download failed: \(reason)"
        case .installFailed(let v, let reason) where v == update.version:
            return "Install failed: \(reason)"
        default:
            return UpdateInstallAction.blockedStatusNote(for: update, updateModel: updateModel)
        }
    }

    private var downloadFailed: Bool {
        switch updateModel.downloadState {
        case .failed(let v, _) where v == update.version: return true
        case .installFailed(let v, _) where v == update.version: return true
        default: return updateModel.isBlocked(update.version)
        }
    }

    private var releasePageURL: URL? {
        URL(string: "https://github.com/spinyfin/mono/releases/tag/\(update.tagName)")
    }
}
