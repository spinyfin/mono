import AppKit
import Foundation
import GhosttyKit

/// Driver-supplied (or Claude-default) substrings the pane monitor uses
/// to screen-scrape a GhosttyKit viewport. Mirrors
/// `boss_protocol::PaneMonitorSpec`.
struct PaneMonitorSpec: Equatable, Sendable {
    let agentMarkers: [String]
    let busyMarkers: [String]
    let startingMarkers: [String]
    let promptPrefixes: [String]
    let idleDebouncePolls: Int

    /// Historical Claude literals from the pre-spec app. Used whenever no
    /// driver-specific spec is available so existing paths stay identical.
    static let claudeDefault = PaneMonitorSpec(
        agentMarkers: ["Claude Code", "auto mode on", "/effort"],
        busyMarkers: ["esc to interrupt"],
        startingMarkers: ["Accessing workspace:", "Quick safety check:"],
        promptPrefixes: ["❯"],
        idleDebouncePolls: 2
    )
}

enum PaneMonitorState: Equatable {
    case unavailable
    case notDetected
    case ready
    case working

    var label: String {
        switch self {
        case .unavailable:
            "Agent Unknown"
        case .notDetected:
            "Not Detected"
        case .ready:
            "Ready"
        case .working:
            "Working"
        }
    }
}

struct TerminalLaunchSpec {
    let fontSize: Float32
    let workingDirectory: String
    let initialInput: String
    /// Env vars to set on the spawned shell, layered over the app's
    /// inherited env. The engine builds a strict allowlist for worker
    /// spawns (sanitized PATH excluding `bossctl`, plus
    /// `BOSS_EVENTS_SOCKET` / `BOSS_LEASE_ID`). The Boss pane is only a
    /// tmux client; the engine configures the detached coordinator's
    /// environment when it creates the session. Ad-hoc test panes pass an
    /// empty array.
    let env: [(String, String)]

    init(
        fontSize: Float32,
        workingDirectory: String,
        initialInput: String,
        env: [(String, String)] = []
    ) {
        self.fontSize = fontSize
        self.workingDirectory = workingDirectory
        self.initialInput = initialInput
        self.env = env
    }
}

struct PaneMonitorSnapshot {
    let tail: String
    let agentVisible: Bool
    let busy: Bool
    let promptVisible: Bool
    let promptLine: String?
    let starting: Bool
}

struct PaneMonitorTracker {
    private let idleDebouncePolls: Int
    private let promptPrefixes: [String]
    private var lastTail: String?
    private var lastPromptLine: String?
    private var turnInFlight = false
    private var stablePromptPolls = 0

    init(spec: PaneMonitorSpec = .claudeDefault) {
        self.idleDebouncePolls = max(1, spec.idleDebouncePolls)
        self.promptPrefixes = spec.promptPrefixes
    }

    mutating func reset() {
        lastTail = nil
        lastPromptLine = nil
        turnInFlight = false
        stablePromptPolls = 0
    }

    mutating func evaluate(_ snapshot: PaneMonitorSnapshot?) -> PaneMonitorState {
        guard let snapshot else {
            reset()
            return .unavailable
        }

        guard snapshot.agentVisible else {
            reset()
            return .notDetected
        }

        let tailChanged = lastTail.map { $0 != snapshot.tail } ?? false
        let promptJustSubmitted =
            !turnInFlight &&
            tailChanged &&
            promptHasInput(lastPromptLine) &&
            snapshot.promptVisible &&
            !promptHasInput(snapshot.promptLine)

        defer {
            lastTail = snapshot.tail
            lastPromptLine = snapshot.promptLine
        }

        if snapshot.busy || snapshot.starting {
            turnInFlight = true
            stablePromptPolls = 0
            return .working
        }

        if promptJustSubmitted {
            turnInFlight = true
            stablePromptPolls = 0
        }

        if snapshot.promptVisible {
            guard turnInFlight else {
                stablePromptPolls = 0
                return .ready
            }

            stablePromptPolls = tailChanged ? 1 : stablePromptPolls + 1
            if stablePromptPolls >= idleDebouncePolls {
                turnInFlight = false
                stablePromptPolls = 0
                return .ready
            }

            return .working
        }

        turnInFlight = true
        stablePromptPolls = 0
        return .working
    }

    private func promptHasInput(_ promptLine: String?) -> Bool {
        guard let promptLine else { return false }
        let trimmed = promptLine.trimmingCharacters(in: .whitespaces)
        for prefix in promptPrefixes {
            if trimmed.hasPrefix(prefix) {
                let remainder = trimmed.dropFirst(prefix.count)
                return !remainder.trimmingCharacters(in: .whitespaces).isEmpty
            }
        }
        return false
    }
}

enum PaneRole: Equatable {
    case boss
    case worker(slot: Int)

    var defaultTitle: String {
        switch self {
        case .boss: "Picard"
        case .worker: "Worker"
        }
    }
}

@MainActor
final class TerminalPaneSession: ObservableObject, Identifiable {
    let id: String
    let role: PaneRole
    let launchSpec: TerminalLaunchSpec
    /// Driver-supplied (or Claude-default) markers for the pre-hook
    /// viewport screen-scrape.
    let paneMonitorSpec: PaneMonitorSpec

    @Published var displayTitle: String
    @Published var workingDirectory: String
    @Published var rendererHealthy = false
    @Published var statusMessage: String?
    @Published var terminalReady = false
    @Published var surfaceFailure: String?
    @Published var childExited = false
    @Published var paneMonitorState: PaneMonitorState = .unavailable
    /// Set while this pane needs a terminal surface mounted (on first draw,
    /// and cleared when an off-screen worker pane's surface is released after
    /// the idle delay so its tmux client and pseudo-terminal can be freed).
    /// A worker pane that was never shown has no terminal surface, so opening
    /// the Agents view costs one page of surfaces however many workers are
    /// running.
    @Published private(set) var surfaceRequested = false

    /// Feature flag that gates releasing off-screen worker terminal surfaces.
    static let offscreenReleaseFlag = "release_offscreen_terminal_surfaces"
    /// Delay before an off-screen, unused worker pane releases its surface.
    /// Cold re-attach of a single tmux client completes in a few hundred
    /// milliseconds, so two minutes avoids rebuilding surfaces during ordinary
    /// page flipping and brief tab switches while reclaiming idle PTYs.
    static let defaultOffscreenReleaseDelay: Duration = .seconds(120)

    /// Per-session off-screen release delay (tests shorten this).
    var offscreenReleaseDelay: Duration = TerminalPaneSession.defaultOffscreenReleaseDelay
    /// How `scheduleOffscreenReleaseIfEligible` waits. Tests replace this to
    /// drive the timer deterministically without real wall-clock waits.
    var offscreenReleaseSleep: @MainActor (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    /// Whether this pane's cell is currently drawn on screen.
    private(set) var isSurfaceDrawn = false
    /// True while an off-screen release has queued the previous surface's
    /// teardown and that teardown has not yet completed on the main actor.
    /// A replacement host must not start until this is false.
    private(set) var isSurfaceTeardownPending = false
    /// Current value of `release_offscreen_terminal_surfaces` for this pane.
    private var offscreenReleaseEnabled = true
    private var offscreenReleaseTask: Task<Void, Never>?
    /// Bound by `GhosttyTerminalView` so a released pane can recreate its
    /// host without waiting for SwiftUI to observe `surfaceRequested` go
    /// false and then true.
    var installReplacementHost: (@MainActor () -> Void)?
    /// Tests replace this to hold the main-actor completion of an off-screen
    /// surface teardown. The default delivers the completion immediately.
    var deliverSurfaceTeardownCompletion: (@MainActor @escaping () -> Void) -> Void = { $0() }

    weak var hostView: GhosttyTerminalHostView?
    /// Agents-owned container the host view returns to when Navigator
    /// releases an embedded session. Reparenting never creates a second PTY.
    weak var homeAnchor: NSView?
    /// Set by `WorkersWorkspaceModel.clearWorkerPane` the instant a slot is
    /// detached, before SwiftUI has necessarily torn down the host view.
    /// `GhosttyTerminalHostView.attemptSurfaceCreation` checks this so a
    /// display-change retry that fires after detach (e.g. while an
    /// `NSScreen` observer was still armed) can't create a fresh surface
    /// and spawn a duplicate viewer for a slot the engine has already given
    /// up on.
    private(set) var isReleased = false

    /// Whether the current surface must not be released (visible, focused,
    /// embedded in Navigator, or owned by the coordinator pane).
    var isSurfaceInUse: Bool {
        if role == .boss || isSurfaceDrawn { return true }
        guard let host = hostView else { return false }
        if host.isClaimedInAuxiliaryContainer || host.superview is GhosttyTerminalClaimView {
            return true
        }
        return host.hasKeyboardFocus
    }

    /// Mark this session as permanently released on detach. Idempotent.
    func markReleased() {
        cancelOffscreenRelease()
        isReleased = true
        hostView?.tearDown()
    }

    private var paneMonitorTracker: PaneMonitorTracker
    private var surfaceStatusGeneration: UInt64 = 0
    private var paneMonitorGeneration: UInt64 = 0
    /// Called on the main actor when the pane's child process exits. Only
    /// the coordinator pane uses it, to rebuild its local tmux client while
    /// the engine-owned detached coordinator session remains unaffected.
    var onChildExited: (() -> Void)?

    init(
        id: String,
        role: PaneRole,
        launchSpec: TerminalLaunchSpec,
        paneMonitorSpec: PaneMonitorSpec = .claudeDefault
    ) {
        self.id = id
        self.role = role
        self.launchSpec = launchSpec
        self.paneMonitorSpec = paneMonitorSpec
        self.paneMonitorTracker = PaneMonitorTracker(spec: paneMonitorSpec)
        self.displayTitle = role == .boss ? role.defaultTitle : "Worker \(id.hasPrefix("run-") ? String(id.dropFirst(4)) : id)"
        self.workingDirectory = launchSpec.workingDirectory
    }

    /// Ask for this pane's terminal surface to be created (or kept) and cancel
    /// any pending off-screen release. Recreates a missing host even when
    /// SwiftUI never observed `surfaceRequested` flip false then true.
    func requestSurface() {
        guard !isReleased else { return }
        cancelOffscreenRelease()
        if !surfaceRequested {
            surfaceRequested = true
        }
        recreateHostIfNeeded()
    }

    /// Update whether this pane is currently drawn on screen and whether
    /// off-screen release is enabled by its kill switch.
    func setSurfaceVisibilityState(isDrawn: Bool, releaseOffscreenEnabled: Bool) {
        isSurfaceDrawn = isDrawn
        offscreenReleaseEnabled = releaseOffscreenEnabled
        if isDrawn {
            requestSurface()
        } else if releaseOffscreenEnabled {
            scheduleOffscreenReleaseIfEligible()
        } else {
            cancelOffscreenRelease()
        }
    }

    /// Start the off-screen release countdown when this pane is an unused,
    /// off-screen worker with a requested surface. Safe to call repeatedly.
    func scheduleOffscreenReleaseIfEligible() {
        cancelOffscreenRelease()
        guard role != .boss, !isReleased, offscreenReleaseEnabled,
              !isSurfaceDrawn, surfaceRequested, !isSurfaceInUse else { return }
        let delay = offscreenReleaseDelay
        let sleep = offscreenReleaseSleep
        offscreenReleaseTask = Task { @MainActor [weak self] in
            do {
                try await sleep(delay)
            } catch {
                return
            }
            guard !Task.isCancelled else { return }
            self?.releaseOffscreenSurface()
        }
    }

    /// Reversible release for an off-screen, unused worker pane. Frees the
    /// libghostty surface (and its tmux client and pseudo-terminal) without
    /// marking the session permanently released or reporting a worker exit.
    /// Returns `true` when the surface was released.
    @discardableResult
    func releaseOffscreenSurface() -> Bool {
        cancelOffscreenRelease()
        guard role != .boss, !isReleased, offscreenReleaseEnabled,
              !isSurfaceDrawn, surfaceRequested, !isSurfaceInUse else { return false }
        surfaceRequested = false
        terminalReady = false
        isSurfaceTeardownPending = true
        if let host = hostView {
            host.tearDown()
        } else {
            DispatchQueue.main.async { [weak self] in
                self?.deliverPendingSurfaceTeardownCompletion()
            }
        }
        return true
    }

    /// Recreate a replacement host when the previous surface is gone and
    /// this pane still wants one. No-op while teardown is in flight.
    func recreateHostIfNeeded() {
        guard !isReleased, !isSurfaceTeardownPending else { return }
        guard surfaceRequested || isSurfaceDrawn else { return }
        guard hostView == nil || hostView?.isTornDown == true else { return }
        installReplacementHost?()
    }

    /// Main-actor delivery of a queued off-screen teardown. Tests park this
    /// through `deliverSurfaceTeardownCompletion`.
    func deliverPendingSurfaceTeardownCompletion() {
        deliverSurfaceTeardownCompletion { [weak self] in
            self?.finishSurfaceTeardownIfPending()
        }
    }

    func finishSurfaceTeardownIfPending() {
        guard isSurfaceTeardownPending else { return }
        isSurfaceTeardownPending = false
        recreateHostIfNeeded()
    }

    private func cancelOffscreenRelease() {
        offscreenReleaseTask?.cancel()
        offscreenReleaseTask = nil
    }

    func setTitle(_ title: String) {
        guard role == .boss else { return }
        displayTitle = title.isEmpty ? role.defaultTitle : title
    }

    func setWorkerName(_ name: String) {
        guard role != .boss else { return }
        if displayTitle != name { displayTitle = name }
    }

    func attach(hostView: GhosttyTerminalHostView, deferPublish: Bool = false) {
        self.hostView = hostView
        guard !terminalReady else { return }
        if deferPublish {
            DispatchQueue.main.async { [weak self, weak hostView] in
                guard let self, let hostView, self.hostView === hostView, !self.isReleased else { return }
                if !self.terminalReady {
                    self.terminalReady = true
                }
            }
        } else {
            terminalReady = true
        }
    }

    func setSurfaceStatus(failure: String?, message: String?, deferPublish: Bool = false) {
        // Even an unchanged immediate value supersedes an older queued update.
        surfaceStatusGeneration &+= 1
        let generation = surfaceStatusGeneration
        guard surfaceFailure != failure || statusMessage != message else { return }
        if deferPublish {
            DispatchQueue.main.async { [weak self] in
                guard let self, !self.isReleased, self.surfaceStatusGeneration == generation else { return }
                if self.surfaceFailure != failure {
                    self.surfaceFailure = failure
                }
                if self.statusMessage != message {
                    self.statusMessage = message
                }
            }
        } else {
            if surfaceFailure != failure {
                surfaceFailure = failure
            }
            if statusMessage != message {
                statusMessage = message
            }
        }
    }

    /// Move the existing surface into `container` without creating a PTY or
    /// taking keyboard focus unless this host already had it.
    func claimHost(into container: NSView) {
        guard !isReleased, let host = hostView, !host.isTornDown else { return }
        reparent(host, into: container)
        host.setClaimedInAuxiliaryContainer(true)
    }

    func returnHostHome() {
        guard let host = hostView else { return }
        host.setClaimedInAuxiliaryContainer(false)
        guard !isReleased, let home = homeAnchor else {
            host.tearDown()
            return
        }
        reparent(host, into: home)
        scheduleOffscreenReleaseIfEligible()
    }

    /// Reparent `view` without creating a PTY. Restores first responder only
    /// when this view already had it, so a brief editor keeps typing focus.
    func reparent(_ view: NSView, into container: NSView) {
        let wasFirst = view.window?.firstResponder === view
        guard view.superview !== container else { return }
        view.removeFromSuperview()
        view.frame = container.bounds
        view.autoresizingMask = [.width, .height]
        container.addSubview(view)
        if wasFirst {
            view.window?.makeFirstResponder(view)
        }
    }

    func updatePaneMonitor(snapshot: PaneMonitorSnapshot?, deferPublish: Bool = false) {
        paneMonitorGeneration &+= 1
        let generation = paneMonitorGeneration
        let next = paneMonitorTracker.evaluate(snapshot)
        guard paneMonitorState != next else { return }
        if deferPublish {
            DispatchQueue.main.async { [weak self] in
                guard let self, !self.isReleased, self.paneMonitorGeneration == generation,
                      self.paneMonitorState != next else { return }
                self.paneMonitorState = next
            }
        } else {
            paneMonitorState = next
        }
    }
}
