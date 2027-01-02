import AppKit
import SwiftUI
import GhosttyKit
import os

private extension NSScreen {
    var ghosttyDisplayID: UInt32 {
        guard let screenNumber = deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber else {
            return 0
        }
        return screenNumber.uint32Value
    }
}

/// Output of `GhosttyTerminalHostView.submissionPlan(for:)` — the body
/// to deliver via the paste path (`ghostty_surface_text`) plus a flag
/// for whether a Return keystroke should follow. Carried as a struct
/// (rather than a tuple) so the helper has a stable, testable shape.
struct PaneSubmissionPlan: Equatable {
    let body: String
    let sendReturn: Bool
}

/// Home container for a Ghostty surface so Navigator can reparent the
/// host view without SwiftUI dismantling it (and freeing the PTY).
final class GhosttyTerminalAnchorView: NSView {
    private(set) var host: GhosttyTerminalHostView?

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.cgColor
    }

    required init?(coder: NSCoder) { nil }

    func install(_ host: GhosttyTerminalHostView) {
        self.host = host
        host.autoresizingMask = [.width, .height]
        host.frame = bounds
        addSubview(host)
    }

    func reuseHost(of session: TerminalPaneSession) -> Bool {
        // A host whose libghostty surface creation failed is installed on
        // this anchor but never attached to the session, so `session.hostView`
        // stays nil. Reuse the live host the anchor already holds rather
        // than stacking a second host (and later a second tmux client) on
        // the same anchor each time the pane is re-shown.
        let anchored = host.flatMap { candidate -> GhosttyTerminalHostView? in
            guard !candidate.isTornDown, candidate.session === session else { return nil }
            return candidate
        }
        guard let existing = anchored ?? session.hostView, !existing.isTornDown else { return false }
        if existing.superview == nil || existing.superview is GhosttyTerminalAnchorView {
            (existing.superview as? GhosttyTerminalAnchorView)?.forget()
            install(existing)
        } else if existing.superview is GhosttyTerminalClaimView {
            remember(existing)
        } else {
            existing.tearDown()
            return false
        }
        return true
    }

    func forget() { host = nil }

    func remember(_ host: GhosttyTerminalHostView) {
        self.host = host
    }
}

struct GhosttyTerminalView: NSViewRepresentable {
    let runtime: GhosttyRuntime
    let session: TerminalPaneSession
    let launchSpec: TerminalLaunchSpec
    /// Gate for the per-pane 0.5s viewport screen-scrape that drives
    /// `paneMonitorState`. Flows in as a plain SwiftUI input — `updateNSView`
    /// reconciles the timer against it — rather than a `@Published` on
    /// the session that a parent mutates mid-render. Worker panes pass
    /// `liveState == nil` (the scrape is the pre-hook fallback; once the
    /// engine pushes a `LiveWorkerState` the pill renders hook-driven
    /// activity and the scrape is redundant); Boss panes pass `false`
    /// (they never display `paneMonitorState`).
    let paneMonitorEnabled: Bool
    /// Whether SwiftUI has this surface on show: its screen is the current
    /// one, its page is selected and its container is not collapsed. The
    /// host view combines it with the window and app state; a surface that
    /// cannot be seen stops drawing while its PTY keeps being read.
    var isSurfaceVisible: Bool = true
    /// Tests disable libghostty surface creation while still exercising host
    /// install, teardown, and replacement.
    var surfaceCreationEnabled: Bool = true

    func makeNSView(context: Context) -> GhosttyTerminalAnchorView {
        let anchor = GhosttyTerminalAnchorView()
        session.homeAnchor = anchor
        bindReplacementInstaller()
        installHostIfAllowed(into: anchor)
        return anchor
    }

    func updateNSView(_ view: GhosttyTerminalAnchorView, context: Context) {
        session.homeAnchor = view
        bindReplacementInstaller()
        if let host = liveHost(in: view) {
            host.isInsideViewUpdate = true
            defer { host.isInsideViewUpdate = false }
            host.setSurfaceVisible(isSurfaceVisible)
            host.syncGeometry()
            host.reconcilePaneMonitor(enabled: paneMonitorEnabled)
        } else {
            // Recreate even when SwiftUI never observed `surfaceRequested`
            // go false (a same-turn return after off-screen release).
            installHostIfAllowed(into: view)
        }
    }

    private func liveHost(in view: GhosttyTerminalAnchorView) -> GhosttyTerminalHostView? {
        let host = view.host ?? session.hostView
        guard let host, !host.isTornDown else { return nil }
        return host
    }

    private func bindReplacementInstaller() {
        let runtime = runtime
        let launchSpec = launchSpec
        let paneMonitorEnabled = paneMonitorEnabled
        let isSurfaceVisible = isSurfaceVisible
        let surfaceCreationEnabled = surfaceCreationEnabled
        session.installReplacementHost = { [weak session] in
            guard let session else { return }
            guard let anchor = session.homeAnchor as? GhosttyTerminalAnchorView else { return }
            GhosttyTerminalView.installHostIfAllowed(
                session: session,
                runtime: runtime,
                launchSpec: launchSpec,
                paneMonitorEnabled: paneMonitorEnabled,
                isSurfaceVisible: session.isSurfaceDrawn || isSurfaceVisible,
                surfaceCreationEnabled: surfaceCreationEnabled,
                into: anchor
            )
        }
    }

    private func installHostIfAllowed(into anchor: GhosttyTerminalAnchorView) {
        Self.installHostIfAllowed(
            session: session,
            runtime: runtime,
            launchSpec: launchSpec,
            paneMonitorEnabled: paneMonitorEnabled,
            isSurfaceVisible: isSurfaceVisible,
            surfaceCreationEnabled: surfaceCreationEnabled,
            into: anchor
        )
    }

    fileprivate static func installHostIfAllowed(
        session: TerminalPaneSession,
        runtime: GhosttyRuntime,
        launchSpec: TerminalLaunchSpec,
        paneMonitorEnabled: Bool,
        isSurfaceVisible: Bool,
        surfaceCreationEnabled: Bool,
        into anchor: GhosttyTerminalAnchorView
    ) {
        guard !session.isReleased, !session.isSurfaceTeardownPending else { return }
        if anchor.reuseHost(of: session) {
            if let host = anchor.host ?? session.hostView {
                host.isInsideViewUpdate = true
                host.setSurfaceVisible(isSurfaceVisible)
                host.isInsideViewUpdate = false
            }
            return
        }
        let host = GhosttyTerminalHostView(
            runtime: runtime,
            session: session,
            launchSpec: launchSpec,
            paneMonitorEnabled: paneMonitorEnabled,
            isSurfaceVisible: isSurfaceVisible,
            surfaceCreationEnabled: surfaceCreationEnabled,
            isHostedByRepresentable: true
        )
        host.isInsideViewUpdate = true
        anchor.install(host)
        if !surfaceCreationEnabled {
            // Production attach happens when the libghostty surface is
            // created. Tests that skip creation still need the session to
            // know its host so off-screen release can tear it down.
            session.attach(hostView: host, deferPublish: true)
        }
        host.isInsideViewUpdate = false
    }

    /// SwiftUI removes the representable here — while it still holds a
    /// strong reference to `view`, before the view is released. That makes
    /// this (not `deinit`) the right place to free the libghostty surface:
    /// the host view stays alive across the off-main free, so a surface
    /// callback can't resolve a half-deallocated view. Freeing on the main
    /// thread inside `deinit` is what deadlocked against the full
    /// `App.Message` mailbox in #961 — see `GhosttyTerminalHostView.tearDown`.
    static func dismantleNSView(_ view: GhosttyTerminalAnchorView, coordinator: ()) {
        guard let host = view.host else { return }
        // Navigator may have claimed the host. Tearing it down here would
        // kill the live PTY while the Activity slot is still showing it.
        if host.superview === view || host.superview == nil || host.session.isReleased {
            host.tearDown()
        }
        if host.session.homeAnchor === view { host.session.homeAnchor = nil }
        view.forget()
    }
}

/// Window and app state a terminal surface's visibility depends on. Tests
/// supply one directly: they run without a window server, so they cannot
/// occlude, miniaturize or hide for real.
struct HostWindowVisibilityOverride: Equatable {
    var hasWindow: Bool
    var isWindowVisible: Bool
    var isMiniaturized: Bool
    var isAppHidden: Bool

    /// Whether a surface SwiftUI has on show can be drawn in this window.
    ///
    /// A quiet capture instance is the exception to the window rules: it
    /// renders its view tree off screen, and its window is ordered in but
    /// never brought forward, so it usually sits covered by other apps'
    /// windows. What the window server can see says nothing about what gets
    /// captured, and a stopped surface would be captured blank.
    func allowsDrawing(isCaptureMode: Bool) -> Bool {
        guard hasWindow else { return false }
        if isCaptureMode { return true }
        return isWindowVisible && !isMiniaturized && !isAppHidden
    }
}

final class GhosttyTerminalHostView: NSView {
    private let runtimeProvider: () -> GhosttyRuntime
    var runtime: GhosttyRuntime { runtimeProvider() }
    /// Allows ownership tests to exercise real host views without starting a PTY.
    private let surfaceCreationEnabled: Bool
    let session: TerminalPaneSession
    let launchSpec: TerminalLaunchSpec
    private(set) var isTornDown = false
    private(set) var surface: ghostty_surface_t?
    private var reportedCoordinatorGeometry = false
    private var reportedCoordinatorVisibility = false

    /// What SwiftUI last asked for (`GhosttyTerminalView.isSurfaceVisible`).
    private var logicalSurfaceVisible: Bool
    /// True while a container outside the Agents grid shows this host (the
    /// Work screen's embedded worker terminal). A claimed host is on show
    /// there even though its home screen is not.
    private(set) var isClaimedInAuxiliaryContainer = false
    /// Whether this surface can be seen right now.
    private(set) var effectiveIsVisible = false
    /// The visibility last handed to libghostty; `nil` before the first one.
    private(set) var lastDispatchedOcclusionVisible: Bool?
    private var appVisibilityObservers: [NSObjectProtocol] = []
    private var windowVisibilityObservers: [NSObjectProtocol] = []
    private weak var observedWindow: NSWindow?
    var windowVisibilityOverrideForTesting: HostWindowVisibilityOverride? {
        didSet {
            if windowVisibilityOverrideForTesting != oldValue {
                reconcileVisibility()
            }
        }
    }

    private var trackingAreaRef: NSTrackingArea?
    private var currentCursor: NSCursor = .iBeam
    private var cursorVisible = true
    private var backgroundColor = NSColor.black
    private var paneMonitorTimer: Timer?
    /// Latest value of the SwiftUI `paneMonitorEnabled` input. Stored
    /// so the internal reconcile callers (surface creation,
    /// `viewDidMoveToWindow`) can converge the timer without a value
    /// argument; `updateNSView` refreshes it whenever the input changes.
    private var paneMonitorEnabled: Bool
    /// Tokens for the display-retry observers installed only while
    /// surface creation has failed. GhosttyKit tolerates a temporarily
    /// unavailable display link with vsync enabled, but other environment-
    /// tied failures can still resolve when displays change. Installed and
    /// removed together — see
    /// `installScreenObserverIfNeeded()` / `removeScreenObserver()`.
    private var screenObserver: NSObjectProtocol?
    private var wakeObserver: NSObjectProtocol?

    /// Set once we have written a `surface_failed` JSONL record for this
    /// attach attempt. Dedupes retries: `attemptSurfaceCreation` can run
    /// several times for one viewer (init, `viewDidMoveToWindow`, the
    /// screen-change and display-wake observers), but one spawn should
    /// produce one `surface_failed` line. Reset to `false` on a successful
    /// attach so a later teardown/recreate can record a fresh failure.
    private var reportedSurfaceCreationFailure = false

    /// os_signpost interval state for an in-flight left-button selection
    /// drag (mouseDown→mouseUp), plus the dropped-frame counter that runs
    /// only for that span. See [[UISignpost]] / [[InteractionFrameCounter]]
    /// — instrumentation for the pane-sluggishness shake.
    private var dragSignpostState: OSSignpostIntervalState?
    private let frameCounter = InteractionFrameCounter()

    private var lastSyncedBackingSize: CGSize = .zero
    private var lastAppliedContentScale: CGFloat = 0
    private var lastSizeSyncTimestamp: TimeInterval = 0
    private var pendingGeometrySync: DispatchWorkItem?
    /// Hash of the last viewport read taken by the deep-mode event-loop
    /// probe ([[TerminalLoopMonitor]]). Lets the probe report whether the
    /// pane's rendered content is still flowing (genuine output) or frozen
    /// (consistent with a dead-fd spin). nil until the first deep sample.
    private var lastLoopContentHash: Int?
    /// Cap on how often we forward layout-driven size changes to
    /// libghostty. Reflowing the scrollback inside
    /// `ghostty_surface_set_size` is O(history); without a cap, a
    /// pane-divider drag fires the call on every layout tick (60–
    /// 120 Hz) and blocks the main thread for the whole drag.
    private static let geometrySyncMinInterval: TimeInterval = 1.0 / 30.0
    /// Serial background queue for `ghostty_surface_set_focus` calls.
    ///
    /// libghostty's `focusCallback` acquires `renderer_state.mutex`
    /// (shared with the IO thread that processes PTY output) and pushes
    /// a message to the renderer thread's 64-slot mailbox with a
    /// `.forever` timeout. Both operations block the calling thread when
    /// contended: the mutex blocks while an IO thread is writing PTY
    /// output, and the mailbox push blocks when the renderer's
    /// CVDisplayLink is paused in background while active Claude sessions
    /// continue generating render requests.
    ///
    /// Blocking the main thread inside `becomeFirstResponder` causes the
    /// CMD-Tab-back beachball. Dispatching through this serial queue lets
    /// AppKit's first-responder switch return immediately while the
    /// potentially-blocking libghostty handshake completes off the main
    /// run-loop.
    ///
    /// Lifetime note: worker terminal surfaces that stay off screen past the
    /// idle delay are torn down via `tearDown()`, which clears `self.surface`
    /// synchronously on the main actor before draining `focusQueue` on
    /// `teardownQueue` and calling `ghostty_surface_free`. No new block can
    /// capture a cleared surface pointer, and in-flight calls finish before
    /// the free begins.
    private static let focusQueue = DispatchQueue(
        label: "boss.terminal.focus",
        qos: .userInitiated
    )

    /// Serial background queue for `ghostty_surface_free` calls — see
    /// `tearDown()` for why the free must not run on the main thread.
    ///
    /// `ghostty_surface_free` joins the surface's IO-reader threads
    /// (`Surface.deinit` → `Thread.join`). Those readers can be parked
    /// inside `BlockingQueue(App.Message, 64).push`: the app mailbox is
    /// bounded at 64 slots and drained *only* by the main thread via
    /// `ghostty_app_tick`. Freeing on the main thread makes the join
    /// block the very thread that drains the mailbox — the readers can
    /// never deliver their pending message, never reach their "should I
    /// exit?" check, and the join never returns. That is the 250-second
    /// beachball in #961.
    ///
    /// Separate from `focusQueue` so a long teardown join can't
    /// head-of-line-block focus handshakes for other live panes.
    private static let teardownQueue = DispatchQueue(
        label: "boss.terminal.teardown",
        qos: .userInitiated
    )

    /// `@Sendable`-safe wrapper around a libghostty surface pointer so
    /// the dispatched focus call can capture it without producing a
    /// Swift 6 strict-concurrency warning. `ghostty_surface_t` is
    /// `void*` (UnsafeMutableRawPointer), which is intentionally not
    /// `Sendable`; the unchecked conformance is correct here because
    /// libghostty's surface pointer is opaque, immutable for the
    /// lifetime of the host view, and serial-queue dispatch already
    /// provides the required happens-before ordering between
    /// `ghostty_surface_set_focus` calls.
    private struct SurfaceBox: @unchecked Sendable {
        let surface: ghostty_surface_t
    }

    /// True when owned by `GhosttyTerminalView` (`NSViewRepresentable`) so
    /// `@Published` mutations on `session` during `makeNSView`, `updateNSView`,
    /// or `NSHostingView`-driven `viewDidMoveToWindow` are deferred out of
    /// SwiftUI's view-update pass.
    let isHostedByRepresentable: Bool
    var isInsideViewUpdate = false

    init(
        runtime: @autoclosure @escaping () -> GhosttyRuntime,
        session: TerminalPaneSession,
        launchSpec: TerminalLaunchSpec,
        paneMonitorEnabled: Bool,
        isSurfaceVisible: Bool = true,
        surfaceCreationEnabled: Bool = true,
        isHostedByRepresentable: Bool = false
    ) {
        self.runtimeProvider = runtime
        self.surfaceCreationEnabled = surfaceCreationEnabled
        self.session = session
        self.launchSpec = launchSpec
        self.paneMonitorEnabled = paneMonitorEnabled
        self.logicalSurfaceVisible = isSurfaceVisible
        self.isHostedByRepresentable = isHostedByRepresentable
        self.isInsideViewUpdate = isHostedByRepresentable
        super.init(frame: NSRect(x: 0, y: 0, width: 320, height: 820))

        wantsLayer = true
        layer?.backgroundColor = backgroundColor.cgColor

        installAppVisibilityObserversIfNeeded()
        attemptSurfaceCreation()
        reconcileVisibility(force: true)
        self.isInsideViewUpdate = false
    }

    /// Create the libghostty surface if we don't already have one, and
    /// finalize the view on success. Idempotent: a no-op once `surface`
    /// is set, so it is safe to call from `init`, the display-change
    /// observer, and `viewDidMoveToWindow`.
    ///
    /// On failure we do **not** `fatalError` — a NULL surface is most
    /// often the transient "no active display" condition (#800), which
    /// must not take the whole app down. Instead we leave the pane in a
    /// surface-less placeholder state (the view's black background) and
    /// arm a display-change observer so the next display reconfiguration
    /// retries.
    private func attemptSurfaceCreation() {
        guard surfaceCreationEnabled, surface == nil, !isTornDown else { return }
        // The viewer may have been detached while this view's
        // display-change retry was still armed. Creating a surface now
        // would start a tmux client for a released viewer —
        // bail and drop the observer instead.
        guard !session.isReleased, !session.isSurfaceTeardownPending else {
            removeScreenObserver()
            return
        }

        let creationStarted = ProcessInfo.processInfo.systemUptime
        switch makeSurface() {
        case .created(let surface):
            if session.role == .boss {
                CoordinatorStartupTrace.mark("surface_created", session: session.id,
                                             duration: ProcessInfo.processInfo.systemUptime - creationStarted)
            }
            self.surface = surface
            removeScreenObserver()
            // A surface came up: clear the failure latch so a later teardown
            // and recreation can record a new `surface_failed`.
            reportedSurfaceCreationFailure = false
            session.setSurfaceStatus(failure: nil, message: nil, deferPublish: isInsideViewUpdate)
            session.attach(hostView: self, deferPublish: isInsideViewUpdate)
            if case .worker(let slotId) = session.role, session.id.hasPrefix("run-") {
                let runId = String(session.id.dropFirst(4))
                let pid = foregroundPid
                if pid > 0 {
                    SpawnDiagnosticsLog.shared.surfaceAttached(
                        runId: runId, slotId: slotId, shellPid: pid
                    )
                } else {
                    // The tmux client may not have called tcsetpgrp yet;
                    // re-read after a short delay so a healthy attach is
                    // not recorded as shell_pid 0.
                    Task { @MainActor [weak self] in
                        try? await Task.sleep(nanoseconds: 250_000_000)
                        guard let self, self.surface != nil, !self.session.isReleased else { return }
                        let retryPid = self.foregroundPid
                        guard retryPid > 0 else { return }
                        SpawnDiagnosticsLog.shared.surfaceAttached(
                            runId: runId, slotId: slotId, shellPid: retryPid
                        )
                    }
                }
            }
            // Register with the event-loop diagnostics so the 1 Hz sampler can
            // probe this pane's pty/EOF/pid liveness (idempotent; safe across
            // restarts). See [[TerminalLoopMonitor]].
            TerminalLoopMonitor.shared.register(self)
            syncGeometry()
            reconcilePaneMonitor()
            // A new surface starts out drawing; tell it where it stands.
            reconcileVisibility(force: true)

        case .failed(let host, let diagnostic):
            if session.role == .boss {
                CoordinatorStartupTrace.mark("surface_failed", session: session.id,
                                             duration: ProcessInfo.processInfo.systemUptime - creationStarted)
            }
            if case .worker = session.role, session.id.hasPrefix("run-"),
               !reportedSurfaceCreationFailure
            {
                reportedSurfaceCreationFailure = true
                SpawnDiagnosticsLog.shared.surfaceFailed(
                    runId: String(session.id.dropFirst(4)),
                    reason: Self.surfaceFailureReason(host: host),
                    host: host,
                    diagnostic: diagnostic
                )
            }
            session.setSurfaceStatus(
                failure: Self.surfaceFailureReason(host: host),
                message: host.activeDisplayCount == 0
                    ? "Waiting for an active display…"
                    : "Surface creation failed…",
                deferPublish: isInsideViewUpdate
            )
            installScreenObserverIfNeeded()
            // The pane stays in its surface-less placeholder; if the display
            // returns, the screen-change / window-move retries above recreate
            // the surface.
        }
    }

    /// Outcome of one `ghostty_surface_new` attempt. Failure carries the
    /// single host snapshot and diagnostic block measured at rejection time.
    private enum SurfaceCreationOutcome {
        case created(ghostty_surface_t)
        case failed(host: HostDisplaySnapshot, diagnostic: String)
    }

    /// Human-facing viewer failure explanation measured from CoreGraphics and
    /// session state. Stored with the rejected inputs in the durable
    /// surface_failed record exposed by bossctl logs spawn; it does not
    /// change the engine's execution state or emit a lifecycle RPC.
    /// Static so the measured-display diagnosis is testable without a surface.
    static func surfaceFailureReason(host: HostDisplaySnapshot) -> String {
        // Prefer the CG active-display count (what DisplayLink uses) over
        // AppKit's NSScreen.main, which remains non-nil across lock/sleep.
        let cause: String
        if host.activeDisplayCount == 0 {
            cause = "no active CG displays "
                + "(session_locked=\(host.sessionLocked), main_display_asleep=\(host.mainDisplayAsleep)); "
                + "libghostty DisplayLink/Metal surface init cannot bind a display link "
                + "over an empty set — measured \(host.summary)"
        } else {
            cause = "active CG displays present (count=\(host.activeDisplayCount)), so "
                + "display availability is not the cause; measured \(host.summary) "
                + "— inspect surface_failed host and diagnostic fields via "
                + "bossctl logs spawn (spawn JSONL under Application Support/Boss/diagnostics)"
        }
        return "libghostty surface creation failed (ghostty_surface_new returned NULL — \(cause))"
    }

    /// Build the surface config from `launchSpec` and call
    /// `ghostty_surface_new`. On rejection, returns the host snapshot and
    /// diagnostic measured once so reason + JSONL stay consistent.
    private func makeSurface() -> SurfaceCreationOutcome {
        // Build env_vars: each `ghostty_env_var_s` holds borrowed C
        // pointers, so we strdup every string and free them after
        // ghostty_surface_new returns (ghostty copies during init).
        var allocatedEnvStrings: [UnsafeMutablePointer<CChar>] = []
        var envVars: [ghostty_env_var_s] = launchSpec.env.map { (key, value) in
            let keyPtr = strdup(key)!
            let valPtr = strdup(value)!
            allocatedEnvStrings.append(keyPtr)
            allocatedEnvStrings.append(valPtr)
            return ghostty_env_var_s(key: keyPtr, value: valPtr)
        }
        defer {
            for ptr in allocatedEnvStrings {
                free(ptr)
            }
        }

        let surface = launchSpec.workingDirectory.withCString { workingDirectory in
            launchSpec.initialInput.withCString { initialInput in
                envVars.withUnsafeMutableBufferPointer { envBuf in
                    var config = ghostty_surface_config_new()
                    config.platform_tag = GHOSTTY_PLATFORM_MACOS
                    config.platform = ghostty_platform_u(macos: ghostty_platform_macos_s(
                        nsview: Unmanaged.passUnretained(self).toOpaque()
                    ))
                    config.userdata = Unmanaged.passUnretained(self).toOpaque()
                    config.scale_factor = Double(NSScreen.main?.backingScaleFactor ?? 2.0)
                    config.font_size = launchSpec.fontSize
                    config.working_directory = workingDirectory
                    config.initial_input = initialInput
                    config.env_vars = envBuf.baseAddress
                    config.env_var_count = envBuf.count
                    return ghostty_surface_new(runtime.app, &config)
                }
            }
        }

        guard let surface else {
            // libghostty's C API (as of 1.3.2) exposes no log callback and
            // ghostty_surface_new returns void* with no error code, so the
            // best we can do on failure is dump every input we control.
            // Mirror the block into spawn JSONL (`diagnostic` field) because
            // production fd 2 is /dev/null; also write stderr for local
            // `swift run` / os_log capture when present.
            let fm = FileManager.default
            var isDir: ObjCBool = false
            let cwdExists = fm.fileExists(atPath: launchSpec.workingDirectory, isDirectory: &isDir)
            let envSummary = launchSpec.env.prefix(8)
                .map { "\($0.0)=\($0.1.prefix(60))" }
                .joined(separator: ", ")
            let host = HostDisplaySnapshot.capture()
            let diagnostic = Self.surfaceFailureDiagnostic(
                appNonNil: runtime.app != nil,
                workingDirectory: launchSpec.workingDirectory,
                cwdExists: cwdExists,
                isDirectory: isDir.boolValue,
                fontSize: launchSpec.fontSize,
                scaleFactor: Double(NSScreen.main?.backingScaleFactor ?? 2.0),
                envVarCount: launchSpec.env.count,
                envSummary: envSummary,
                initialInputCount: launchSpec.initialInput.count,
                host: host
            )
            // `write(contentsOf:)`, not the exception-raising `write(_:)` — see
            // [[DiagnosticWrite]]. A closed/broken stderr must never abort the app.
            try? FileHandle.standardError.write(contentsOf: Data(diagnostic.utf8))
            return .failed(host: host, diagnostic: diagnostic)
        }

        return .created(surface)
    }

    /// Multi-line diagnostic block recorded on `surface_failed` (and also
    /// written to stderr when available) when `ghostty_surface_new` returns
    /// NULL. Pure and `static` so the failure-context contract is
    /// unit-testable without standing up a libghostty surface.
    static func surfaceFailureDiagnostic(
        appNonNil: Bool,
        workingDirectory: String,
        cwdExists: Bool,
        isDirectory: Bool,
        fontSize: Float32,
        scaleFactor: Double,
        envVarCount: Int,
        envSummary: String,
        initialInputCount: Int,
        host: HostDisplaySnapshot = .make(activeDisplayCount: -1)
    ) -> String {
        """
        [GhosttyTerminalView] ghostty_surface_new returned NULL. Context:
          runtime.app != nil:    \(appNonNil)
          workingDirectory:      \(workingDirectory)
            exists:              \(cwdExists)
            isDirectory:         \(isDirectory)
          fontSize:              \(fontSize)
          scale_factor:          \(scaleFactor)
          env_var_count:         \(envVarCount)
          env (first 8):         \(envSummary)
          initialInput (chars):  \(initialInputCount)
          host.active_displays:  \(host.activeDisplayCount)
          host.online_displays:  \(host.onlineDisplayCount)
          host.main_asleep:      \(host.mainDisplayAsleep)
          host.session_locked:   \(host.sessionLocked)
          host.session_console:  \(host.sessionOnConsole)
          host.ns_screens:       \(host.screenCount)
          host.ns_main_non_nil:  \(host.nsScreenMainNonNil)
          host.summary:          \(host.summary)

        """
    }

    /// Arm the display-retry observers (idempotent). Installed only while
    /// we have no surface. `didChangeScreenParametersNotification` fires
    /// when a display is connected/disconnected, woken, or the lid is
    /// opened; `.ghosttyDisplaysDidWake` fires whenever `GhosttyRuntime`
    /// observes a system/display wake, whether or not it also produced a
    /// screen-parameters change — both are events that can flip the
    /// active-display count back above 0 and let `ghostty_surface_new`
    /// succeed on retry.
    private func installScreenObserverIfNeeded() {
        guard screenObserver == nil else { return }
        let center = NotificationCenter.default
        // addObserver(queue: .main) guarantees main-thread delivery, so
        // asserting MainActor isolation here is sound.
        screenObserver = center.addObserver(
            forName: NSApplication.didChangeScreenParametersNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.attemptSurfaceCreation()
            }
        }
        wakeObserver = center.addObserver(
            forName: .ghosttyDisplaysDidWake,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.attemptSurfaceCreation()
            }
        }
    }

    private func removeScreenObserver() {
        if let screenObserver {
            NotificationCenter.default.removeObserver(screenObserver)
            self.screenObserver = nil
        }
        if let wakeObserver {
            NotificationCenter.default.removeObserver(wakeObserver)
            self.wakeObserver = nil
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    // Isolated to MainActor so Swift 6.3 strict concurrency lets us
    // touch `pendingGeometrySync` (a non-Sendable `DispatchWorkItem?`)
    // from deinit. The host view is always created and torn down on
    // the main thread (NSView lifecycle), so MainActor isolation is
    // accurate, not just convenient. Without this annotation Swift
    // 6.3 errors with "cannot access property 'pendingGeometrySync'
    // with a non-Sendable type 'DispatchWorkItem?' from nonisolated
    // deinit" — the build break PR #215 left on main.
    @MainActor
    deinit {
        pendingGeometrySync?.cancel()
        paneMonitorTimer?.invalidate()
        removeScreenObserver()
        removeAllVisibilityObservers()
        // Stop the event-loop sampler from probing a pane that's going
        // away (the bypass teardown path that skips `tearDown`).
        TerminalLoopMonitor.shared.unregister(self)
        // The normal teardown path frees the surface off the main thread in
        // `tearDown()` (driven by `GhosttyTerminalView.dismantleNSView` while
        // SwiftUI still holds a strong reference to this view) and nils
        // `surface`. If we still hold a surface here, `tearDown` was bypassed
        // — e.g. the whole view tree was discarded at app exit without a
        // dismantle pass. Free synchronously as a last resort: from `deinit`
        // we cannot move the free off-thread, because the view is already
        // being deallocated and can't be kept alive across an async free
        // (the surface's `userdata` points back at it — see `tearDown`).
        //
        // This synchronous free carries the #961 deadlock risk (a join
        // against the full App.Message mailbox), but it only runs on the
        // bypass path; the in-session pane-close path that triggered the
        // beachball goes through `tearDown`.
        if let surface {
            Self.focusQueue.sync {}
            ghostty_surface_set_focus(surface, false)
            ghostty_surface_free(surface)
        }
    }

    /// Free the libghostty surface without blocking the main thread.
    ///
    /// Callers: `GhosttyTerminalView.dismantleNSView` (SwiftUI is removing
    /// the representable but still holds a strong reference), and
    /// `TerminalPaneSession.markReleased`, `returnHostHome`,
    /// `GhosttyTerminalAnchorView.reuseHost` and the test seam. Those last
    /// paths run `removeFromSuperview()` themselves, so the anchor's strong
    /// reference is gone and only the caller's transient reference keeps the
    /// view alive. On every path the view is fully alive (refcount ≥ 1) on
    /// entry, unlike inside `deinit`.
    ///
    /// Why off the main thread: `ghostty_surface_free` joins the surface's
    /// IO-reader threads, which can be parked inside the bounded
    /// `App.Message` mailbox push (see `teardownQueue`). Freeing on the
    /// background queue lets the main runloop keep ticking
    /// (`ghostty_app_tick`) and draining that mailbox, so the readers make
    /// forward progress, hit EOF on the closed pty, exit, and the join
    /// returns. This mirrors the `focusQueue` precedent — another
    /// libghostty call that blocks on the same mailbox and so is dispatched
    /// off the main thread.
    ///
    /// Lifetime: the surface's `userdata` is this host view
    /// (`Unmanaged.passUnretained`). An `App.Message` for this surface that
    /// `ghostty_app_tick` processes while the free is in flight resolves
    /// that pointer back to `self`, so `self` must outlive the free. The
    /// teardown closure captures `self` strongly and releases that
    /// reference back on the main thread (an NSView's `deinit` must run on
    /// the main thread), so the surface can never outlive the host view and
    /// the view never deallocates off-main.
    ///
    /// Idempotent: nils `surface` up front, so a subsequent
    /// `dismantleNSView` or `deinit` is a no-op and the surface is never
    /// double-freed.
    func tearDown() {
        guard !isTornDown else { return }
        isTornDown = true
        if session.hostView === self { session.hostView = nil }
        if let anchor = session.homeAnchor as? GhosttyTerminalAnchorView, anchor.host === self {
            anchor.forget()
        }
        removeFromSuperview()
        pendingGeometrySync?.cancel()
        paneMonitorTimer?.invalidate()
        removeScreenObserver()
        removeAllVisibilityObservers()
        effectiveIsVisible = false

        let shouldNotify = session.isSurfaceTeardownPending
        guard let surface else {
            // No libghostty surface (tests, or a failed create). Still hop to
            // the main actor so a same-turn re-show cannot start a replacement
            // before teardown completion is delivered.
            if shouldNotify {
                DispatchQueue.main.async { [self] in
                    self.session.deliverPendingSurfaceTeardownCompletion()
                    withExtendedLifetime(self) {}
                }
            }
            return
        }
        self.surface = nil

        // Record the teardown for the tab-switch relayout instrumentation
        // (a teardown during a tab switch would refute the keep-alive
        // assumption) and stop probing this pane. See [[TerminalLoopMonitor]].
        TerminalLoopMonitor.shared.recordTeardown(paneId: session.id)
        TerminalLoopMonitor.shared.unregister(self)

        pendingGeometrySync?.cancel()
        pendingGeometrySync = nil
        paneMonitorTimer?.invalidate()
        paneMonitorTimer = nil
        removeScreenObserver()

        // Drain any in-flight async focus/occlusion call off the main thread
        // before freeing so `ghostty_surface_set_focus` / `set_occlusion`
        // can't run on a freed surface, and clear focus so libghostty's
        // focused-surface bookkeeping doesn't dangle into the surface we're
        // about to free. Running the drain on `teardownQueue` keeps the main
        // thread free to pump `ghostty_app_tick` even while an off-screen
        // pane's reader or renderer thread is blocked under heavy output.
        let box = SurfaceBox(surface: surface)
        let focusQueue = Self.focusQueue
        Self.teardownQueue.async {
            focusQueue.sync {
                ghostty_surface_set_focus(box.surface, false)
            }
            ghostty_surface_free(box.surface)
            // Release the keep-alive reference on the main thread so this
            // NSView's deinit runs on the main thread, never on teardownQueue.
            // Off-screen replacement waits for this hop so a re-shown pane
            // cannot start a second tmux client while the free is in flight.
            DispatchQueue.main.async { [self] in
                if shouldNotify {
                    self.session.deliverPendingSurfaceTeardownCompletion()
                }
                withExtendedLifetime(self) {}
            }
        }
    }

    /// True while this host view (or a descendant) holds window keyboard focus.
    var hasKeyboardFocus: Bool {
        guard let window, let responder = window.firstResponder as? NSView else { return false }
        return responder === self || responder.isDescendant(of: self)
    }

    override var acceptsFirstResponder: Bool { true }

    override func becomeFirstResponder() -> Bool {
        let accepted = super.becomeFirstResponder()
        if accepted, case .worker = session.role { runtime.onWorkerFocus?(session.id) }
        if accepted, let surface {
            UISignpost.signposter.emitEvent(UISignpost.Name.focusSwitch, "become")
            // Dispatch off the main thread — see focusQueue doc-comment above.
            let box = SurfaceBox(surface: surface)
            Self.focusQueue.async {
                ghostty_surface_set_focus(box.surface, true)
            }
        }
        return accepted
    }

    override func resignFirstResponder() -> Bool {
        let accepted = super.resignFirstResponder()
        if accepted {
            if let surface {
                UISignpost.signposter.emitEvent(UISignpost.Name.focusSwitch, "resign")
                // Dispatch off the main thread for symmetry with becomeFirstResponder.
                let box = SurfaceBox(surface: surface)
                Self.focusQueue.async {
                    ghostty_surface_set_focus(box.surface, false)
                }
            }
            // Wait a turn so `window.firstResponder` reflects the new owner
            // before checking whether this off-screen pane can be released.
            let session = self.session
            DispatchQueue.main.async { [weak session] in
                session?.scheduleOffscreenReleaseIfEligible()
            }
        }
        return accepted
    }

    func setSurfaceVisible(_ visible: Bool) {
        guard logicalSurfaceVisible != visible else { return }
        logicalSurfaceVisible = visible
        reconcileVisibility()
    }

    func setClaimedInAuxiliaryContainer(_ claimed: Bool) {
        guard isClaimedInAuxiliaryContainer != claimed else { return }
        isClaimedInAuxiliaryContainer = claimed
        reconcileVisibility()
    }

    private func computeEffectiveVisibility() -> Bool {
        guard !isTornDown, !session.isReleased else { return false }
        guard logicalSurfaceVisible || isClaimedInAuxiliaryContainer else { return false }

        if let override = windowVisibilityOverrideForTesting {
            return override.allowsDrawing(isCaptureMode: false)
        }

        guard let window else { return false }
        let state = HostWindowVisibilityOverride(
            hasWindow: true,
            isWindowVisible: window.isVisible && window.occlusionState.contains(.visible),
            isMiniaturized: window.isMiniaturized,
            isAppHidden: NSApp?.isHidden ?? false
        )
        return state.allowsDrawing(isCaptureMode: BossCaptureArgs.shared.isCaptureMode)
    }

    /// Tell libghostty whether this surface can be seen.
    ///
    /// A surface that cannot be seen stops its `CVDisplayLink`, and its
    /// renderer thread neither rebuilds cells nor draws. Its io thread is
    /// untouched: the PTY keeps being read into terminal state, so nothing
    /// is lost while hidden. On becoming visible the renderer rebuilds from
    /// that state and draws at once, before the display link restarts, so
    /// the pane is current on its first frame.
    ///
    /// Geometry is deliberately left alone while hidden. The PTY keeps its
    /// size, so output that arrives meanwhile is laid out for the pane it
    /// will be shown in and revealing it causes no reflow.
    private func reconcileVisibility(force: Bool = false) {
        let desired = computeEffectiveVisibility()
        effectiveIsVisible = desired
        guard force || lastDispatchedOcclusionVisible != desired else { return }
        lastDispatchedOcclusionVisible = desired
        guard let surface else { return }
        // Off the main thread, like focus changes (see `focusQueue`): the
        // call pushes to the renderer thread's mailbox and can block. The
        // queue is serial, so hide and show stay in order, and both teardown
        // paths drain it before freeing the surface.
        let box = SurfaceBox(surface: surface)
        if session.role == .boss, desired, !reportedCoordinatorVisibility {
            reportedCoordinatorVisibility = true
            CoordinatorStartupTrace.mark("surface_visible", session: session.id)
        }
        Self.focusQueue.async {
            ghostty_surface_set_occlusion(box.surface, desired)
        }
    }

    private func installAppVisibilityObserversIfNeeded() {
        guard appVisibilityObservers.isEmpty else { return }
        let center = NotificationCenter.default
        let names: [Notification.Name] = [
            NSApplication.didHideNotification,
            NSApplication.didUnhideNotification,
        ]
        for name in names {
            let token = center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.reconcileVisibility()
                }
            }
            appVisibilityObservers.append(token)
        }
    }

    private func updateWindowVisibilityObservers(for newWindow: NSWindow?) {
        guard observedWindow !== newWindow else { return }
        removeWindowVisibilityObservers()
        observedWindow = newWindow
        guard let newWindow else { return }
        let center = NotificationCenter.default
        let names: [Notification.Name] = [
            NSWindow.didChangeOcclusionStateNotification,
            NSWindow.didMiniaturizeNotification,
            NSWindow.didDeminiaturizeNotification,
        ]
        for name in names {
            let token = center.addObserver(forName: name, object: newWindow, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.reconcileVisibility()
                }
            }
            windowVisibilityObservers.append(token)
        }
    }

    private func removeWindowVisibilityObservers() {
        let center = NotificationCenter.default
        for token in windowVisibilityObservers {
            center.removeObserver(token)
        }
        windowVisibilityObservers.removeAll()
        observedWindow = nil
    }

    private func removeAllVisibilityObservers() {
        removeWindowVisibilityObservers()
        let center = NotificationCenter.default
        for token in appVisibilityObservers {
            center.removeObserver(token)
        }
        appVisibilityObservers.removeAll()
    }

    override func viewDidMoveToWindow() {
        let previousInUpdate = isInsideViewUpdate
        if isHostedByRepresentable {
            isInsideViewUpdate = true
        }
        defer { isInsideViewUpdate = previousInUpdate }
        super.viewDidMoveToWindow()
        updateWindowVisibilityObservers(for: window)

        // If surface creation failed earlier (e.g. no active display at
        // init time), gaining a window is a good moment to retry — the
        // window carries a screen once one is available.
        if surface == nil, window != nil {
            attemptSurfaceCreation()
        }

        reconcilePaneMonitor()
        reconcileVisibility()
        syncGeometry()
    }

    override func layout() {
        super.layout()
        syncGeometry()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()

        // Core Animation uses layer.contentsScale to decide whether to upscale
        // or downscale the layer contents during compositing. Without updating it
        // here, moving the window to a different-DPI display leaves the compositor
        // applying the wrong scale — the terminal content renders tiny/smooshed
        // because the old scale factor freezes the layer geometry.
        // Wrap in a CATransaction with animations disabled to suppress the implicit
        // scale animation CoreAnimation would otherwise play.
        // Ref: https://github.com/ghostty-org/ghostty/issues/2731
        if let window {
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            layer?.contentsScale = window.backingScaleFactor
            CATransaction.commit()
        }

        syncGeometry()
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()

        if let trackingAreaRef {
            removeTrackingArea(trackingAreaRef)
        }

        let trackingArea = NSTrackingArea(
            rect: bounds,
            options: [.activeAlways, .inVisibleRect, .mouseEnteredAndExited, .mouseMoved],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(trackingArea)
        trackingAreaRef = trackingArea
    }

    override func resetCursorRects() {
        discardCursorRects()
        addCursorRect(bounds, cursor: currentCursor)
    }

    override func mouseEntered(with event: NSEvent) {
        super.mouseEntered(with: event)
        currentCursor.set()
    }

    override func mouseMoved(with event: NSEvent) {
        sendMousePosition(event)
    }

    override func mouseDragged(with event: NSEvent) {
        UISignpost.signposter.emitEvent(UISignpost.Name.mouseMove, "drag")
        sendMousePosition(event)
    }

    override func rightMouseDragged(with event: NSEvent) {
        sendMousePosition(event)
    }

    override func otherMouseDragged(with event: NSEvent) {
        sendMousePosition(event)
    }

    override func mouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        // The left press→release span is the selection-drag interaction
        // the shake flagged. Bracket it with a signpost interval and run
        // the dropped-frame counter so a stuttery drag is measurable.
        dragSignpostState = UISignpost.signposter.beginInterval(UISignpost.Name.selectionDrag)
        frameCounter.begin(on: self)
        sendMouseButton(event, state: GHOSTTY_MOUSE_PRESS, button: GHOSTTY_MOUSE_LEFT)
    }

    override func mouseUp(with event: NSEvent) {
        sendMouseButton(event, state: GHOSTTY_MOUSE_RELEASE, button: GHOSTTY_MOUSE_LEFT)
        frameCounter.end(context: session.displayTitle)
        if let dragSignpostState {
            UISignpost.signposter.endInterval(UISignpost.Name.selectionDrag, dragSignpostState)
            self.dragSignpostState = nil
        }
    }

    override func rightMouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        NSMenu.popUpContextMenu(buildContextMenu(), with: event, for: self)
    }

    override func rightMouseUp(with event: NSEvent) {
        // Right-click shows a context menu; mouse events are not forwarded to the surface.
    }

    private func buildContextMenu() -> NSMenu {
        let menu = NSMenu()

        let hasSelection = surface.map { ghostty_surface_has_selection($0) } ?? false
        let hasClipboard = NSPasteboard.general.string(forType: .string) != nil

        let copyItem = NSMenuItem(
            title: "Copy",
            action: #selector(contextMenuCopy(_:)),
            keyEquivalent: ""
        )
        copyItem.target = self
        copyItem.isEnabled = hasSelection
        menu.addItem(copyItem)

        let pasteItem = NSMenuItem(
            title: "Paste",
            action: #selector(contextMenuPaste(_:)),
            keyEquivalent: ""
        )
        pasteItem.target = self
        pasteItem.isEnabled = hasClipboard
        menu.addItem(pasteItem)

        menu.addItem(.separator())

        let selectAllItem = NSMenuItem(
            title: "Select All",
            action: #selector(contextMenuSelectAll(_:)),
            keyEquivalent: ""
        )
        selectAllItem.target = self
        selectAllItem.isEnabled = surface != nil
        menu.addItem(selectAllItem)

        return menu
    }

    @objc private func contextMenuCopy(_ sender: Any?) {
        guard let surface else { return }
        var text = ghostty_text_s()
        guard ghostty_surface_read_selection(surface, &text) else { return }
        defer { ghostty_surface_free_text(surface, &text) }
        guard let textPtr = text.text else { return }
        let string = String(cString: textPtr)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(string, forType: .string)
    }

    @objc private func contextMenuPaste(_ sender: Any?) {
        guard let surface else { return }
        guard let text = NSPasteboard.general.string(forType: .string) else { return }
        text.withCString { ptr in
            ghostty_surface_text(surface, ptr, UInt(strlen(ptr)))
        }
    }

    @objc private func contextMenuSelectAll(_ sender: Any?) {
        guard let surface else { return }
        var keyEvent = ghostty_input_key_s()
        keyEvent.action = GHOSTTY_ACTION_PRESS
        keyEvent.mods = GHOSTTY_MODS_SUPER
        keyEvent.consumed_mods = GHOSTTY_MODS_SUPER
        keyEvent.keycode = 0x00  // kVK_ANSI_A
        keyEvent.text = nil
        keyEvent.composing = false
        keyEvent.unshifted_codepoint = 0x61  // 'a'
        _ = ghostty_surface_key(surface, keyEvent)
    }

    override func otherMouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        sendMouseButton(event, state: GHOSTTY_MOUSE_PRESS, button: otherButton(for: event))
    }

    override func otherMouseUp(with event: NSEvent) {
        sendMouseButton(event, state: GHOSTTY_MOUSE_RELEASE, button: otherButton(for: event))
    }

    override func scrollWheel(with event: NSEvent) {
        guard let surface else { return }
        var mods = Int32(0)
        if event.hasPreciseScrollingDeltas {
            mods |= 1
        }
        ghostty_surface_mouse_scroll(surface, event.scrollingDeltaX, event.scrollingDeltaY, mods)
    }

    override func keyDown(with event: NSEvent) {
        UISignpost.signposter.emitEvent(UISignpost.Name.keystroke)
        sendKey(event, action: event.isARepeat ? GHOSTTY_ACTION_REPEAT : GHOSTTY_ACTION_PRESS)
    }

    override func keyUp(with event: NSEvent) {
        sendKey(event, action: GHOSTTY_ACTION_RELEASE, includeText: false)
    }

    func syncGeometry() {
        guard surface != nil else { return }

        let now = ProcessInfo.processInfo.systemUptime
        let elapsed = now - lastSizeSyncTimestamp

        if elapsed >= Self.geometrySyncMinInterval {
            pendingGeometrySync?.cancel()
            pendingGeometrySync = nil
            applyGeometryNow(timestamp: now)
            return
        }

        // We synced recently; coalesce until the throttle window
        // expires so a rapid drag results in one trailing reflow
        // rather than dozens.
        if pendingGeometrySync != nil {
            return
        }

        let work = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.pendingGeometrySync = nil
            self.applyGeometryNow(timestamp: ProcessInfo.processInfo.systemUptime)
        }
        pendingGeometrySync = work
        let delay = Self.geometrySyncMinInterval - elapsed
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: work)
    }

    private func applyGeometryNow(timestamp: TimeInterval) {
        guard let surface else { return }

        let size = convertToBacking(bounds.size)
        let target = CGSize(
            width: max(size.width, 1).rounded(.up),
            height: max(size.height, 1).rounded(.up)
        )

        let currentScale = window?.backingScaleFactor ?? 1.0
        let sizeChanged = target != lastSyncedBackingSize
        let scaleChanged = currentScale != lastAppliedContentScale

        if sizeChanged || scaleChanged {
            lastSyncedBackingSize = target
            lastAppliedContentScale = currentScale

            // Set content scale BEFORE set_size so libghostty uses the correct
            // DPI when computing font metrics / cell geometry for the new layout.
            // Without this ordering, a DPI change would reflow at the old scale
            // and then receive a scale update with no subsequent reflow.
            if let window {
                ghostty_surface_set_content_scale(surface, window.backingScaleFactor, window.backingScaleFactor)
                if let screen = window.screen {
                    ghostty_surface_set_display_id(surface, screen.ghosttyDisplayID)
                }
            }

            // Reflowing the scrollback here is O(history) and runs on the
            // main thread; signpost it so a long reflow lines up with any
            // recorded stall in Instruments (pane-sluggishness shake).
            let reflow = UISignpost.signposter.beginInterval(UISignpost.Name.geometryReflow)
            ghostty_surface_set_size(surface, UInt32(target.width), UInt32(target.height))
            UISignpost.signposter.endInterval(UISignpost.Name.geometryReflow, reflow)
            if session.role == .boss, !reportedCoordinatorGeometry, window != nil,
               target.width > 1, target.height > 1 {
                reportedCoordinatorGeometry = true
                CoordinatorStartupTrace.mark("first_geometry", session: session.id,
                                             duration: ProcessInfo.processInfo.systemUptime - timestamp)
            }

            // Attribute this reflow to an in-flight tab switch, if any, so
            // the tab-switch relayout cost is measurable (no-op otherwise).
            TerminalLoopMonitor.shared.recordRelayout(paneId: session.id)
        }

        lastSizeSyncTimestamp = timestamp
    }

    func applyInitialSize(_ size: ghostty_action_initial_size_s) {
        session.statusMessage = "Initial size \(size.width)x\(size.height)"
    }

    /// The foreground pid of the PTY from `ghostty_surface_foreground_pid`,
    /// clamped to `Int32` range. Returns 0 when the surface is nil or the
    /// pid is unavailable. Used by the Boss-session trust-root registration
    /// path to obtain the coordinator pane's shell pid.
    var foregroundPid: Int32 {
        guard let surface else { return 0 }
        let raw = ghostty_surface_foreground_pid(surface)
        guard raw > 0, raw <= UInt64(Int32.max) else { return 0 }
        return Int32(raw)
    }

    /// Type `text` into the surface and submit it, as if the user had
    /// pasted the body and then pressed Return. Used by Ideas
    /// "Send to Coordinator" (`ChatViewModel.sendIdeaDraftToCoordinator`).
    ///
    /// The submit step is essential: Claude Code's TUI reads input
    /// through libghostty's bracketed-paste path, which delivers the
    /// payload to the pty but does *not* synthesize an Enter keypress
    /// — a literal `\n` inside paste content lands as a newline in the
    /// input field, not as "submit". Without an explicit Return key
    /// after the paste the prompt sits in the worker's input buffer
    /// until a human focuses the pane, which defeats the whole point
    /// of an intervene. Trailing newline characters in the body are
    /// stripped first so the input field doesn't end up with a stray
    /// blank line before submission.
    func submitText(_ text: String) {
        guard let surface else { return }
        let plan = Self.submissionPlan(for: text)
        if !plan.body.isEmpty {
            plan.body.withCString { ptr in
                ghostty_surface_text(surface, ptr, UInt(strlen(ptr)))
            }
        }
        if plan.sendReturn {
            sendReturnKey()
        }
    }

    /// Pure helper that decides how to break a submitted payload
    /// into (a) the body that should be pasted via
    /// `ghostty_surface_text` and (b) whether a Return keystroke
    /// should follow. Factored out so the trailing-newline stripping
    /// is unit-testable without standing up a libghostty surface.
    static func submissionPlan(for raw: String) -> PaneSubmissionPlan {
        // Swift collapses a CRLF pair into a single extended grapheme
        // cluster, so working on `Character`s here would miss a lone
        // `\r` that a mid-pasted line had left behind. Step through
        // Unicode scalars instead so every trailing CR/LF byte gets
        // stripped — including a `\r` the grapheme view had stitched
        // together with a preceding `\n`.
        var scalars = raw.unicodeScalars
        while let last = scalars.last, last == "\n" || last == "\r" {
            scalars.removeLast()
        }
        return PaneSubmissionPlan(body: String(scalars), sendReturn: true)
    }

    /// Synthesise a Return keypress on the surface (programmatic
    /// `ghostty_surface_key` call with the macOS hardware keycode and
    /// the unshifted code point) so libghostty's keymap path produces
    /// the same byte sequence the TUI sees from a real keystroke.
    /// `ghostty_surface_text` is the paste pathway and intentionally
    /// drops control characters, so it cannot stand in for a real Enter.
    private func sendReturnKey() {
        guard let surface else { return }
        var keyEvent = ghostty_input_key_s()
        keyEvent.action = GHOSTTY_ACTION_PRESS
        keyEvent.mods = GHOSTTY_MODS_NONE
        keyEvent.consumed_mods = GHOSTTY_MODS_NONE
        // macOS hardware keycode for Return (kVK_Return = 0x24).
        keyEvent.keycode = 0x24
        keyEvent.text = nil
        keyEvent.composing = false
        // 0x0D is carriage return — what a TUI sees from a real Enter.
        keyEvent.unshifted_codepoint = 0x0D
        _ = ghostty_surface_key(surface, keyEvent)
    }

    func setCellSize(_ size: ghostty_action_cell_size_s) {
        session.statusMessage = "Cell \(size.width)x\(size.height)"
    }

    func applyColorChange(_ change: ghostty_action_color_change_s) {
        guard change.kind == GHOSTTY_ACTION_COLOR_KIND_BACKGROUND else { return }
        backgroundColor = NSColor(
            calibratedRed: CGFloat(change.r) / 255.0,
            green: CGFloat(change.g) / 255.0,
            blue: CGFloat(change.b) / 255.0,
            alpha: 1.0
        )
        layer?.backgroundColor = backgroundColor.cgColor
    }

    func setCursorShape(_ shape: ghostty_action_mouse_shape_e) {
        currentCursor = switch shape {
        case GHOSTTY_MOUSE_SHAPE_POINTER:
            .pointingHand
        case GHOSTTY_MOUSE_SHAPE_TEXT:
            .iBeam
        case GHOSTTY_MOUSE_SHAPE_CROSSHAIR:
            .crosshair
        case GHOSTTY_MOUSE_SHAPE_NOT_ALLOWED:
            .operationNotAllowed
        case GHOSTTY_MOUSE_SHAPE_W_RESIZE, GHOSTTY_MOUSE_SHAPE_E_RESIZE, GHOSTTY_MOUSE_SHAPE_EW_RESIZE:
            .resizeLeftRight
        case GHOSTTY_MOUSE_SHAPE_N_RESIZE, GHOSTTY_MOUSE_SHAPE_S_RESIZE, GHOSTTY_MOUSE_SHAPE_NS_RESIZE:
            .resizeUpDown
        default:
            .arrow
        }

        window?.invalidateCursorRects(for: self)
    }

    func setCursorVisible(_ visible: Bool) {
        guard cursorVisible != visible else { return }
        cursorVisible = visible
        NSCursor.setHiddenUntilMouseMoves(!visible)
    }

    /// Converge `paneMonitorTimer` on the desired state given the
    /// pane's window attachment and the `paneMonitorEnabled` gate.
    /// `updateNSView` passes the latest SwiftUI input via `enabled:`;
    /// the internal callers (surface creation, `viewDidMoveToWindow`)
    /// omit it and reconcile against the last-known value. Idempotent:
    /// safe to call from `init`, `viewDidMoveToWindow`, and
    /// `NSViewRepresentable.updateNSView` without duplicating work. The
    /// screen-scrape is the only main-thread cost in this view that runs
    /// on a regular timer, so a worker pane drops to ~zero baseline once
    /// the engine starts pushing `LiveWorkerState`.
    func reconcilePaneMonitor(enabled: Bool? = nil) {
        if let enabled {
            paneMonitorEnabled = enabled
        }
        let shouldRun = window != nil && paneMonitorEnabled
        if shouldRun {
            if paneMonitorTimer == nil {
                startPaneMonitor()
            }
        } else if paneMonitorTimer != nil {
            stopPaneMonitor()
        }
    }

    private func startPaneMonitor() {
        paneMonitorTimer?.invalidate()
        paneMonitorTimer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.updatePaneMonitorState()
            }
        }
        paneMonitorTimer?.tolerance = 0.1
        updatePaneMonitorState()
    }

    private func stopPaneMonitor() {
        paneMonitorTimer?.invalidate()
        paneMonitorTimer = nil
        session.updatePaneMonitor(snapshot: nil, deferPublish: isInsideViewUpdate)
    }

    private func updatePaneMonitorState() {
        guard let surface else {
            session.updatePaneMonitor(snapshot: nil, deferPublish: isInsideViewUpdate)
            return
        }

        let visibleContents = readVisibleContents(from: surface)
        session.updatePaneMonitor(snapshot: makePaneSnapshot(from: visibleContents), deferPublish: isInsideViewUpdate)
    }

    var hasVisibleOutput: Bool {
        guard let surface else { return false }
        return !readVisibleContents(from: surface).trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    /// Capture probes can distinguish the attached tmux viewport from the
    /// shell's initial command echo without writing anything into the pane.
    func containsVisibleText(_ expected: String) -> Bool {
        guard let surface else { return false }
        return readVisibleContents(from: surface).contains(expected)
    }

    private func readVisibleContents(from surface: ghostty_surface_t) -> String {
        var text = ghostty_text_s()
        let selection = ghostty_selection_s(
            top_left: ghostty_point_s(
                tag: GHOSTTY_POINT_VIEWPORT,
                coord: GHOSTTY_POINT_COORD_TOP_LEFT,
                x: 0,
                y: 0
            ),
            bottom_right: ghostty_point_s(
                tag: GHOSTTY_POINT_VIEWPORT,
                coord: GHOSTTY_POINT_COORD_BOTTOM_RIGHT,
                x: 0,
                y: 0
            ),
            rectangle: false
        )

        guard ghostty_surface_read_text(surface, selection, &text) else {
            return ""
        }

        defer { ghostty_surface_free_text(surface, &text) }
        return String(cString: text.text)
    }

    private func makePaneSnapshot(from visibleContents: String) -> PaneMonitorSnapshot? {
        let trimmedContents = visibleContents.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedContents.isEmpty else { return nil }

        let spec = session.paneMonitorSpec
        let prompt = promptLine(in: visibleContents, prefixes: spec.promptPrefixes)
        // Agent / starting: case-sensitive substring (Claude's historical
        // behaviour). Busy: case-insensitive so Claude's "esc to interrupt"
        // still matches regardless of casing; Grok's "Esc:cancel" matches too.
        let agentVisible = spec.agentMarkers.contains { visibleContents.contains($0) }
        let busy = spec.busyMarkers.contains {
            visibleContents.localizedCaseInsensitiveContains($0)
        }
        let starting = spec.startingMarkers.contains { visibleContents.contains($0) }
        return PaneMonitorSnapshot(
            tail: extractTail(from: visibleContents, keepLines: 24),
            agentVisible: agentVisible,
            busy: busy,
            promptVisible: prompt != nil,
            promptLine: prompt,
            starting: starting
        )
    }

    private func extractTail(from text: String, keepLines: Int) -> String {
        let lines = text
            .split(whereSeparator: \.isNewline)
            .map(String.init)
            .filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }

        guard !lines.isEmpty else { return "" }
        return lines.suffix(keepLines).joined(separator: "\n")
    }

    private func promptLine(in text: String, prefixes: [String]) -> String? {
        for line in text.split(whereSeparator: \.isNewline).reversed() {
            let value = String(line)
            let trimmed = value.trimmingCharacters(in: .whitespaces)
            if prefixes.contains(where: { trimmed.hasPrefix($0) }) {
                return value
            }
        }

        return nil
    }

    private func sendMouseButton(
        _ event: NSEvent,
        state: ghostty_input_mouse_state_e,
        button: ghostty_input_mouse_button_e
    ) {
        guard let surface else { return }
        ghostty_surface_mouse_button(surface, state, button, ghosttyMods(event.modifierFlags))
        sendMousePosition(event)
    }

    private func sendMousePosition(_ event: NSEvent) {
        guard let surface else { return }
        let point = convert(event.locationInWindow, from: nil)
        ghostty_surface_mouse_pos(
            surface,
            point.x,
            bounds.height - point.y,
            ghosttyMods(event.modifierFlags)
        )
    }

    private func sendKey(
        _ event: NSEvent,
        action: ghostty_input_action_e,
        includeText: Bool = true
    ) {
        guard let surface else { return }

        let translationMods = ghostty_surface_key_translation_mods(
            surface,
            ghosttyMods(event.modifierFlags)
        )

        var keyEvent = ghostty_input_key_s()
        keyEvent.action = action
        keyEvent.mods = ghosttyMods(event.modifierFlags)
        keyEvent.consumed_mods = ghostty_input_mods_e(
            rawValue: translationMods.rawValue & ~ghosttyMods([.control, .command]).rawValue
        )
        keyEvent.keycode = UInt32(event.keyCode)
        keyEvent.text = nil
        keyEvent.composing = false

        if let characters = event.characters(byApplyingModifiers: []),
           let scalar = characters.unicodeScalars.first {
            keyEvent.unshifted_codepoint = scalar.value
        } else {
            keyEvent.unshifted_codepoint = 0
        }

        guard includeText, let text = ghosttyCharacters(for: event), !text.isEmpty else {
            _ = ghostty_surface_key(surface, keyEvent)
            return
        }

        if let firstByte = text.utf8.first, firstByte >= 0x20 {
            text.withCString { ptr in
                keyEvent.text = ptr
                _ = ghostty_surface_key(surface, keyEvent)
            }
        } else {
            _ = ghostty_surface_key(surface, keyEvent)
        }
    }

    private func ghosttyCharacters(for event: NSEvent) -> String? {
        guard let characters = event.characters else { return nil }

        if characters.count == 1, let scalar = characters.unicodeScalars.first {
            if scalar.value < 0x20 {
                return event.characters(byApplyingModifiers: event.modifierFlags.subtracting(.control))
            }

            if scalar.value >= 0xF700 && scalar.value <= 0xF8FF {
                return nil
            }
        }

        return characters
    }

    private func ghosttyMods(_ flags: NSEvent.ModifierFlags) -> ghostty_input_mods_e {
        var rawValue = GHOSTTY_MODS_NONE.rawValue
        if flags.contains(.shift) { rawValue |= GHOSTTY_MODS_SHIFT.rawValue }
        if flags.contains(.control) { rawValue |= GHOSTTY_MODS_CTRL.rawValue }
        if flags.contains(.option) { rawValue |= GHOSTTY_MODS_ALT.rawValue }
        if flags.contains(.command) { rawValue |= GHOSTTY_MODS_SUPER.rawValue }
        if flags.contains(.capsLock) { rawValue |= GHOSTTY_MODS_CAPS.rawValue }
        if flags.contains(.numericPad) { rawValue |= GHOSTTY_MODS_NUM.rawValue }
        return ghostty_input_mods_e(rawValue: rawValue)
    }

    private func otherButton(for event: NSEvent) -> ghostty_input_mouse_button_e {
        switch event.buttonNumber {
        case 2:
            return GHOSTTY_MOUSE_MIDDLE
        case 3:
            return GHOSTTY_MOUSE_FOUR
        case 4:
            return GHOSTTY_MOUSE_FIVE
        default:
            return GHOSTTY_MOUSE_UNKNOWN
        }
    }
}

// MARK: - Event-loop diagnostics probe

extension GhosttyTerminalHostView: PaneLoopProbe {
    var loopPaneId: String { session.id }

    /// Capture this pane's current event-loop liveness for the 1 Hz
    /// sampler. Reads the libghostty surface state that pins the high-CPU
    /// hypothesis: `ghostty_surface_process_exited` (pty at EOF) and the
    /// foreground pid (which `pidIsAlive` checks). Correlates the surface
    /// back to its slot/worker via the session role + id. Returns nil when
    /// there is no live surface to probe.
    ///
    /// `includeContent` (deep mode) additionally reads the rendered
    /// viewport and compares a hash against the previous sample, so a
    /// frozen pane (spin) is distinguishable from one still producing
    /// output (flood). That read is the only non-trivial cost here, hence
    /// it is gated.
    func loopProbe(includeContent: Bool) -> PaneLoopSample? {
        guard let surface else { return nil }

        let role: String
        let slotId: Int?
        switch session.role {
        case .boss:
            role = "boss"
            slotId = nil
        case .worker(let slot):
            role = "worker"
            slotId = slot
        }
        let runId = session.id.hasPrefix("run-")
            ? String(session.id.dropFirst("run-".count))
            : nil

        let pid = foregroundPid
        let exited = ghostty_surface_process_exited(surface)

        var contentChanged: Bool?
        if includeContent {
            let hash = readVisibleContents(from: surface).hashValue
            contentChanged = lastLoopContentHash.map { $0 != hash }
            lastLoopContentHash = hash
        }

        return PaneLoopSample(
            paneId: session.id,
            role: role,
            slotId: slotId,
            runId: runId,
            title: session.displayTitle,
            foregroundPid: pid,
            pidAlive: pidIsAlive(pid),
            processExited: exited,
            contentChanged: contentChanged
        )
    }
}
