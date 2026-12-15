import AppKit
import SwiftUI
import UniformTypeIdentifiers
import UpdateCore
import os.log

private let appUpdateLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "updater")
private let appOpenLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "open-document")

/// Public entry shim called by `BossAppMain.swift` so Bazel can link
/// `boss_mac_app_lib` into both `Boss.app` and the headless `component_capture`
/// binary without a duplicate `_main` symbol.
public enum BossAppEntry {
    @MainActor
    public static func run() {
        BossMacApp.main()
    }
}

struct BossMacApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @StateObject private var models = BossAppModels()
    private var chatModel: ChatViewModel { models.chat }

    var body: some Scene {
        let _ = BossTooltipCapture.recordSceneBody()
        WindowGroup {
            ContentView(model: chatModel)
                .background(MainWindowTagger())
                .task {
                    appDelegate.liveWorkerStates = chatModel.liveWorkerStates
                    appDelegate.chatModel = chatModel
                    chatModel.settingsWindowOpener = { [weak delegate = appDelegate, weak model = chatModel] in
                        guard let model else { return }
                        delegate?.settingsWindow(chatModel: model).showWindow(nil)
                    }
                    // Capture instances do not poll for updates — keep the
                    // quiet background launch free of network activity.
                    if !BossEnginePaths.isIsolatedInstance {
                        appDelegate.updateModel.startPollingIfNeeded()
                    }
                    if BossEnginePaths.isIsolatedInstance {
                        // Window title is invisible in-window under
                        // `.unified(showsTitle: false)` but shows in
                        // Mission Control and the Window menu.
                        for window in NSApp.windows where window.contentView != nil {
                            window.title = "Boss [agent capture]"
                        }
                    }
                }
        }
        .environmentObject(chatModel)
        .environmentObject(appDelegate.updateModel)
        .windowToolbarStyle(.unified(showsTitle: false))
        // Deterministic window creation for agent capture and cold launch.
        // `.presented` (not `.suppressed`) so the window exists to capture;
        // restoration off so a prior session frame cannot move the operator's
        // live window via the shared bundle id before defaults isolation kicks in.
        .defaultLaunchBehavior(.presented)
        .restorationBehavior(.disabled)
        .defaultSize(width: 1060, height: 680)
        .commands {
            TextEditingCommands()
            CommandGroup(after: .newItem) {
                OpenMarkdownFileCommand(chatModel: chatModel)
            }
            // Show BossFullVersion (e.g. "1.0.4-dev-f3be785") in the About panel
            // rather than CFBundleShortVersionString (numeric-only — plisttool
            // enforces Apple's format requirement for that key).
            CommandGroup(replacing: .appInfo) {
                Button("About Boss") {
                    let full = Bundle.main.object(forInfoDictionaryKey: "BossFullVersion")
                        as? String ?? Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? ""
                    NSApplication.shared.orderFrontStandardAboutPanel(options: [
                        .applicationVersion: full,
                    ])
                }
            }
            CommandGroup(replacing: .appSettings) {
                Button("Settings…") {
                    appDelegate.settingsWindow(chatModel: chatModel).showWindow(nil)
                }
                .keyboardShortcut(",", modifiers: .command)
            }
            CommandGroup(after: .appInfo) {
                CheckForUpdatesCommand(updateModel: appDelegate.updateModel)
            }
            CommandGroup(after: .toolbar) {
                Divider()
                Menu("Board Style") {
                    BoardStyleMenuItems()
                }
            }
            CommandGroup(after: .windowList) {
                Divider()
                LogViewerCommand()
                MetricsCommand()
                TokenUsageCommand()
                GatekeeperDigestCommand()
                CIHealthCommand()
                UIStallsCommand()
                TerminalLoopCommand()
            }
        }

        // Singleton markdown-document window. Two callers open it:
        // - A design-doc icon click opens it immediately in a loading state,
        //   then transitions to loaded/failed when the raw-content fetch
        //   settles ([[ChatViewModel.openProjectDesignDoc]] /
        //   [[ChatViewModel.openTaskDoc]]).
        // - "Read full description" on a kanban card ([[WorkCardPopoverView]])
        //   loads the already-in-memory task description straight into
        //   `.loaded` — no fetch, no loading state
        //   ([[ChatViewModel.openTaskDescription]]).
        // Deliberately a `Window`, not a value-keyed `WindowGroup`: it is a
        // single-instance surface (a second open replaces the current
        // document rather than spawning another window), which is also what
        // gives it the same NSWindow defaults as every other `Window` scene
        // in the app rather than a `WindowGroup`'s. Uses
        // [[ChatViewModel.asyncMarkdownViewerVM]] (injected via
        // environmentObject) rather than a value-type payload so the window
        // content can be updated after it opens.
        Window("Boss", id: "async-markdown-viewer") {
            SecondaryWindowContent.asyncMarkdownViewer()
        }
        // Inject the viewer VM directly so the window observes its
        // `.loading -> .loaded` transition immediately, rather than waiting
        // for the next incidental `chatModel` publish (see
        // [[AsyncMarkdownViewerView]]). `chatModel` stays injected for the
        // comment layer and other descendants.
        .environmentObject(chatModel)
        .environmentObject(chatModel.asyncMarkdownViewerVM)
        .environment(\.commentBackend, chatModel.commentBridge)
        .defaultSize(width: 760, height: 640)

        // In-app renderer for a project's design-doc pointer. Wired to
        // the kanban project-card affordance via
        // [[ChatViewModel.designRendererOpener]] so SameProduct /
        // OtherProduct + workspace-available pointers render in this
        // window instead of dispatching to the OS-registered `.md`
        // handler — chore #12 of `project-design-doc-pointer.md`.
        WindowGroup("Design Doc", id: "design-renderer", for: DesignRendererContent.self) { $content in
            SecondaryWindowContent.designRenderer(content: content)
        }
        .environmentObject(chatModel)
        .environment(\.commentBackend, chatModel.commentBridge)
        .defaultSize(width: 880, height: 700)

        // Canonical PR URLs key this window group so repeated card clicks focus it.
        WindowGroup("PR Diff", id: "pr-diff", for: String.self) { $url in
            if let url { PRDiffView(model: chatModel, url: url).id(url) }
        }
        .defaultSize(width: 960, height: 720)

        // Review-terminal window: opened from a Review-column card's
        // terminal button. Opens immediately in a loading state; transitions
        // to a live Ghostty surface once the engine finishes leasing the
        // workspace and checking out the PR branch (async-markdown-viewer
        // pattern).
        // Transcript viewer: shows all historical executions for one task
        // on the left and the selected execution's transcript on the right.
        // Keyed by TranscriptViewerRef (Hashable on taskId only) so
        // re-invoking "View transcripts" for the same task focuses the
        // existing window instead of spawning a duplicate.
        WindowGroup("Transcripts", id: "transcript-viewer", for: TranscriptViewerRef.self) { $ref in
            SecondaryWindowContent.transcriptViewer(chatModel: chatModel, ref: ref)
        }
        .defaultSize(width: 900, height: 640)

        // Screenshot viewer: shows every screenshot attached to one task's
        // revision chain, grouped and labelled the same way the transcript
        // viewer above groups executions. Keyed by AttachmentViewerRef
        // (Hashable on taskId only) so re-invoking "View screenshots" for
        // the same task focuses the existing window instead of spawning a
        // duplicate.
        WindowGroup("Screenshots", id: "attachment-viewer", for: AttachmentViewerRef.self) { $ref in
            SecondaryWindowContent.attachmentViewer(chatModel: chatModel, ref: ref)
        }
        .defaultSize(width: 900, height: 640)

        Window("Review Terminal", id: "review-terminal") {
            SecondaryWindowContent.reviewTerminal()
        }
        .environmentObject(chatModel)
        .environmentObject(chatModel.reviewTerminalVM)
        .defaultSize(width: 1000, height: 660)

        // Notifications (Attentions) window: opened from the bell toolbar item
        // (attentions.md — App UI). A singleton window driven by ChatViewModel
        // (mirrors Activity / Metrics) rather than a value-keyed WindowGroup —
        // there is one product-scoped notifications surface, not many.
        Window("Notifications", id: "attentions") {
            SecondaryWindowContent.attentions()
        }
        .environmentObject(chatModel)
        .defaultSize(width: 460, height: 560)

        Window("Activity", id: "activity") {
            SecondaryWindowContent.activity()
        }
        .environmentObject(chatModel)
        .defaultSize(width: 1100, height: 640)

        Window("Metrics", id: "metrics") {
            SecondaryWindowContent.metrics()
        }
        .environmentObject(chatModel)
        .defaultSize(width: 720, height: 520)

        Window("Token Usage", id: "token-usage") {
            SecondaryWindowContent.tokenUsage(chatModel: chatModel)
        }
        .defaultSize(width: 1180, height: 720)

        Window("Gatekeeper Digest", id: "gatekeeper-digest") {
            SecondaryWindowContent.gatekeeperDigest()
        }
        .environmentObject(chatModel)
        .defaultSize(width: 960, height: 680)

        Window("CI & Host Health", id: "ci-health") {
            SecondaryWindowContent.ciHealth()
        }
        .environmentObject(chatModel)
        .defaultSize(width: 720, height: 520)

        Window("UI Stalls", id: "ui-stalls") {
            SecondaryWindowContent.uiStalls()
        }
        .defaultSize(width: 720, height: 520)

        Window("Terminal Loop", id: "terminal-loop") {
            SecondaryWindowContent.terminalLoop()
        }
        .defaultSize(width: 720, height: 540)
    }
}

private struct CheckForUpdatesCommand: View {
    let updateModel: UpdateModel

    var body: some View {
        Button("Check for Updates…") {
            updateModel.presentUpdateSheet()
        }
    }
}

/// File ▸ Open (⌘O): shows an NSOpenPanel filtered to .md/.markdown and
/// opens the chosen file via [[ChatViewModel.openLocalMarkdownFile(url:)]]
/// — the same entry point used by the OS-registered open-document path
/// (see `AppDelegate.application(_:open:)`).
private struct OpenMarkdownFileCommand: View {
    let chatModel: ChatViewModel

    var body: some View {
        Button("Open…") {
            openMarkdownFile()
        }
        .keyboardShortcut("o", modifiers: .command)
    }

    private func openMarkdownFile() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.allowedContentTypes = [
            UTType(filenameExtension: "md") ?? .plainText,
            UTType(filenameExtension: "markdown") ?? .plainText,
            UTType(filenameExtension: "mdown") ?? .plainText,
        ]
        guard panel.runModal() == .OK, let url = panel.url else { return }
        chatModel.openLocalMarkdownFile(url: url)
    }
}

private struct LogViewerCommand: View {
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @AppStorage("boss.activity.visible", store: BossDefaults.store) private var isOpen = false

    var body: some View {
        Button("Show Activity") {
            if isOpen {
                isOpen = false
                dismissWindow(id: "activity")
            } else {
                isOpen = true
                openWindow(id: "activity")
            }
        }
        .keyboardShortcut("l", modifiers: [.command, .shift])
    }
}

struct ActivityView: View {
    @AppStorage("boss.activity.visible", store: BossDefaults.store) private var isOpen = false

    var body: some View {
        TabView {
            ActivityLogView()
                .tabItem { Label("Activity", systemImage: "list.bullet") }
            LogViewer()
                .tabItem { Label("Logs", systemImage: "doc.text.magnifyingglass") }
        }
        .onAppear { isOpen = true }
        .onDisappear { isOpen = false }
    }
}

private struct MetricsCommand: View {
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @AppStorage("boss.metricsViewer.visible", store: BossDefaults.store) private var isOpen = false

    var body: some View {
        Button("Metrics") {
            if isOpen {
                isOpen = false
                dismissWindow(id: "metrics")
            } else {
                isOpen = true
                openWindow(id: "metrics")
            }
        }
        .keyboardShortcut("m", modifiers: [.command, .shift])
    }
}

private struct TokenUsageCommand: View {
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @AppStorage("boss.tokenUsage.visible", store: BossDefaults.store) private var isOpen = false

    var body: some View {
        Button("Token Usage") {
            if isOpen {
                isOpen = false
                dismissWindow(id: "token-usage")
            } else {
                isOpen = true
                openWindow(id: "token-usage")
            }
        }
        .keyboardShortcut("o", modifiers: [.command, .shift])
    }
}

private struct GatekeeperDigestCommand: View {
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @AppStorage("boss.gatekeeperDigest.visible", store: BossDefaults.store) private var isOpen = false

    var body: some View {
        Button("Gatekeeper Digest") {
            if isOpen {
                isOpen = false
                dismissWindow(id: "gatekeeper-digest")
            } else {
                isOpen = true
                openWindow(id: "gatekeeper-digest")
            }
        }
        .keyboardShortcut("d", modifiers: [.command, .shift])
    }
}

private struct CIHealthCommand: View {
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @AppStorage("boss.ciHealth.visible", store: BossDefaults.store) private var isOpen = false

    var body: some View {
        Button("CI & Host Health") {
            if isOpen {
                isOpen = false
                dismissWindow(id: "ci-health")
            } else {
                isOpen = true
                openWindow(id: "ci-health")
            }
        }
        .keyboardShortcut("h", modifiers: [.command, .shift])
    }
}

private struct UIStallsCommand: View {
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @AppStorage("boss.uiStalls.visible", store: BossDefaults.store) private var isOpen = false

    var body: some View {
        Button("UI Stalls") {
            if isOpen {
                isOpen = false
                dismissWindow(id: "ui-stalls")
            } else {
                isOpen = true
                openWindow(id: "ui-stalls")
            }
        }
        .keyboardShortcut("u", modifiers: [.command, .shift])
    }
}

private struct TerminalLoopCommand: View {
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @AppStorage("boss.terminalLoopViewer.visible", store: BossDefaults.store) private var isOpen = false

    var body: some View {
        Button("Terminal Loop") {
            if isOpen {
                isOpen = false
                dismissWindow(id: "terminal-loop")
            } else {
                isOpen = true
                openWindow(id: "terminal-loop")
            }
        }
        .keyboardShortcut("t", modifiers: [.command, .shift])
    }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    /// Set by BossMacApp once the main window has appeared. Nil only in the
    /// brief window between launch and first-render — treated as "no agents
    /// working" so a very-early Cmd-Q is never held hostage.
    var liveWorkerStates: LiveWorkerStateStore?
    /// Owned here so the App struct can inject it into CheckForUpdatesCommand and
    /// environment objects before any view renders or menu fires.
    let updateModel: UpdateModel = UpdateModel.makeForApp(defaults: BossDefaults.store)

    /// Set by `BossMacApp.task` once `ContentView` has appeared. The
    /// flush that matters is gated on
    /// [[ChatViewModel.onDesignRendererWired]], not on this assignment —
    /// this setter and the `.task` that wires
    /// `chatModel.designRendererOpener` (in `ContentView`) are two
    /// independent SwiftUI tasks with no ordering guarantee, so gating
    /// the flush here could fire before the renderer is wired and fall
    /// through to the `NSWorkspace.shared.open` fallback — which, since
    /// Boss can now be the OS-registered `.md` handler, would bounce the
    /// file straight back to Boss's own `application(_:open:)`.
    var chatModel: ChatViewModel? {
        didSet {
            chatModel?.onDesignRendererWired = { [weak self] in
                self?.flushPendingMarkdownOpens()
            }
            // The renderer may already have been wired by the time
            // `chatModel` lands here (the inner `.task` won the race) —
            // in that case `onDesignRendererWired` already fired once
            // and won't fire again, so flush directly too.
            if chatModel?.designRendererOpener != nil {
                flushPendingMarkdownOpens()
            }
        }
    }
    private var settingsController: SettingsWindowController?

    func settingsWindow(chatModel: ChatViewModel) -> SettingsWindowController {
        if let settingsController { return settingsController }
        let controller = SettingsWindowController(chatModel: chatModel, updateModel: updateModel)
        settingsController = controller
        return controller
    }

    private var pendingMarkdownOpenURLs: [URL] = []

    /// Handles the open-document Apple Event — delivered when the app is
    /// launched via `open -a Boss foo.md`, double-clicking a `.md` file
    /// with Boss set as its handler, or Finder's "Open With ▸ Boss".
    /// Routes every markdown URL through
    /// [[ChatViewModel.openLocalMarkdownFile(url:)]], the same entry point
    /// File ▸ Open (⌘O) uses, so both surfaces render in the same
    /// design-renderer window. Passes `allowOSFallback: false` — an
    /// event that arrived from LaunchServices must never be handed back
    /// to `NSWorkspace.shared.open`.
    func application(_ application: NSApplication, open urls: [URL]) {
        let markdownURLs = urls.filter(Self.isMarkdownFile)
        let rejectedURLs = urls.filter { !Self.isMarkdownFile($0) }
        for url in rejectedURLs {
            appOpenLog.notice("Ignoring non-markdown open-document URL: \(url.path, privacy: .public)")
        }
        guard !markdownURLs.isEmpty else { return }
        guard let chatModel, chatModel.designRendererOpener != nil else {
            pendingMarkdownOpenURLs.append(contentsOf: markdownURLs)
            return
        }
        for url in markdownURLs {
            chatModel.openLocalMarkdownFile(url: url, allowOSFallback: false)
        }
    }

    private func flushPendingMarkdownOpens() {
        guard let chatModel, chatModel.designRendererOpener != nil, !pendingMarkdownOpenURLs.isEmpty else { return }
        let urls = pendingMarkdownOpenURLs
        pendingMarkdownOpenURLs.removeAll()
        for url in urls {
            chatModel.openLocalMarkdownFile(url: url, allowOSFallback: false)
        }
    }

    private static func isMarkdownFile(_ url: URL) -> Bool {
        let markdownExtensions: Set<String> = ["md", "markdown", "mdown"]
        if markdownExtensions.contains(url.pathExtension.lowercased()) {
            return true
        }
        guard let markdownType = UTType("net.daringfireball.markdown"),
              let type = UTType(filenameExtension: url.pathExtension)
        else { return false }
        return type.conforms(to: markdownType)
    }

    private let appNapActivity: AppNapActivityController

    /// AppKit instantiates the delegate via the Objective-C `init`
    /// selector. A Swift `init(appNapActivity:)` with a default argument
    /// is a different entry point and does not satisfy that call, so
    /// launch would trap with "Use of unimplemented initializer 'init()'".
    override init() {
        UpdateLifecycle.recordStartup("process-started", detail: ["pid": String(getpid()), "executable": Bundle.main.executableURL?.path ?? "", "runningVersion": Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "unknown"])
        self.appNapActivity = AppNapActivityController()
        super.init()
    }

    init(appNapActivity: AppNapActivityController) {
        self.appNapActivity = appNapActivity
        super.init()
    }

    /// Observes `UserDefaults.didChangeNotification` so flipping
    /// [[MainThreadStallMonitor.enabledKey]] in Settings starts/stops the
    /// stall watchdog live (no relaunch).
    private var stallMonitorDefaultsObserver: NSObjectProtocol?

    /// Quiet-launch policy for isolated / agent-capture instances.
    ///
    /// Must run in `applicationWillFinishLaunching` (not `didFinishLaunching`)
    /// and must never be toggled later — policy transitions are not reliably
    /// reversible on Sonoma+. `.accessory` returns true, gives no Dock icon
    /// and no focus theft, and still creates/renders the `WindowGroup` window.
    /// Never use `.prohibited` (may prevent window creation entirely).
    func applicationWillFinishLaunching(_ notification: Notification) {
        UpdateLifecycle.recordStartup("will-finish-launching")
        if BossEnginePaths.isIsolatedInstance {
            NSApp.setActivationPolicy(.accessory)
        }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        UpdateLifecycle.recordStartup("did-finish-launching")
        mainWindowCloseObserver = NotificationCenter.default.addObserver(
            forName: NSWindow.willCloseNotification, object: nil, queue: .main
        ) { [weak self] note in
            let identifier = (note.object as? NSWindow)?.identifier
            MainActor.assumeIsolated {
                guard let self,
                      MainWindowQuit.shouldQuit(
                          closingWindowIdentifier: identifier,
                          isTerminating: self.isTerminating
                      )
                else { return }
                // Same path as Cmd-Q (applicationShouldTerminate / WillTerminate).
                DispatchQueue.main.async { NSApp.terminate(nil) }
            }
        }
        // Keep this assertion for the complete process lifetime. A
        // `worker.live_states` snapshot reaches the main actor through the
        // same path as a spawn request, so it cannot safely be used to
        // reacquire the assertion after App Nap has delayed that path.
        beginAppNapActivityForApplicationLifetime()
        UpdateLifecycle.recordStartup("app-nap-assertion-acquired")

        // Isolated / capture instances: policy was already set to `.accessory`
        // in `applicationWillFinishLaunching`. Do **not** call
        // `NSApp.activate` at all — since macOS 14 the `ignoringOtherApps`
        // parameter is ignored (WWDC23 session 10054), so flipping it to
        // false changes nothing; the call itself must be skipped or the
        // app becomes frontmost and un-hides itself (measured).
        //
        // Interactive launches outside a regular .app bundle (e.g. `swift run`
        // for local dev) still need `.regular` + activate so the window becomes
        // key without the manual NSWindow setup #417 removed.
        if !BossEnginePaths.isIsolatedInstance {
            NSApp.setActivationPolicy(.regular)
            NSApp.activate(ignoringOtherApps: true)
        }

        // Self-updater: complete any pending bundle swap and write this version's
        // first-launch-OK flag (which the relaunch watchdog polls for). Runs before
        // anything else touches the update state so a relaunch helper from the swap
        // that brought us here sees a healthy launch promptly. The startup-swap
        // *fallback* (applying a not-yet-installed staged update) runs later, at the
        // engine-launch chokepoint in ChatViewModel.startIfNeeded(). See
        // [[UpdateLifecycle]] and design doc §4.
        if !BossEnginePaths.isIsolatedInstance {
            UpdateLifecycle.reconcileAtLaunch()
            // Surface a watchdog rollback the previous launch recorded ("Update to X
            // failed: <reason>; rolled back to Y") as a chrome banner with Retry/Dismiss.
            updateModel.refreshRollbackNotice()
        }

        // Main-thread hang watchdog — gated on Settings (default off).
        // When off: no timers, no watchdog queue (zero cost). Apply once
        // at launch, then re-apply on any UserDefaults change so the
        // Feature Flags toggle takes effect without a relaunch. Surfaced
        // via the "UI Stalls" window (Cmd-Shift-U). See
        // [[MainThreadStallMonitor]].
        MainThreadStallMonitor.shared.applyEnabledFromDefaults(BossDefaults.store)
        stallMonitorDefaultsObserver = NotificationCenter.default.addObserver(
            forName: UserDefaults.didChangeNotification,
            object: BossDefaults.store,
            queue: .main
        ) { _ in
            MainThreadStallMonitor.shared.applyEnabledFromDefaults(BossDefaults.store)
        }

        // Start the terminal event-loop diagnostics sampler (1 Hz). Counts
        // libghostty app-loop activity and probes each pane's pty/EOF/pid
        // liveness to verify/refute the busy-spin high-CPU hypothesis.
        // Surfaced via the "Terminal Loop" window (Cmd-Shift-T). See
        // [[TerminalLoopMonitor]].
        if !BossEnginePaths.isIsolatedInstance {
            TerminalLoopMonitor.shared.start()
            // Record display sleep/wake transitions into the same diagnostics
            // JSONL mirror (App Nap incident, 2026-07-15) — see
            // [[DisplayPowerMonitor]].
            DisplayPowerMonitor.shared.start()
            // Record AppKit menu-tracking begin/end into the same mirror, so
            // "a sample says a nested menu loop is running" can be checked
            // against whether a menu was actually open, and which control
            // owns it. Two notification observers while idle; the 1 Hz probe
            // exists only while a menu is open. See [[MenuTrackingMonitor]].
            MenuTrackingMonitor.shared.start()
            // 1 Hz flush of board fan-out counters (applyWorkTree, incremental
            // task updates, main-actor engine deliveries, card body evals).
            // Idle ticks are free; non-idle flushes emit `ui-update-rates` on
            // the population signposter. See [[UIUpdateCounters]].
            UIUpdateCounters.shared.start()
        }

        // Agent-capture path: self-render via cacheDisplay and exit.
        // Never ordered front, never takes focus, no screen-recording grant.
        // One launch may carry a whole capture plan; the runner applies
        // appearance per entry before SwiftUI's first layout for that entry.
        startCaptureIfRequested()
    }

    /// Build and start the capture plan for this launch. Existing
    /// `--capture-to` flags are replayed as a one-entry plan; `--capture-plan`
    /// runs every entry in-process so one `bazel run` produces all variants.
    private func startCaptureIfRequested() {
        let launchArgs = BossCaptureArgs.shared
        guard launchArgs.isCaptureMode else { return }
        if !launchArgs.parseErrors.isEmpty {
            BossWindowCapture.failWithInvalidArguments(launchArgs.parseErrors)
        }

        var plan: BossCapturePlan
        if let planPath = launchArgs.capturePlan {
            do {
                plan = try BossCapturePlan.load(path: planPath)
            } catch {
                fputs("Boss capture: \(error)\n", stderr)
                exit(1)
            }
            if let timeoutOverride = launchArgs.captureTimeout {
                plan.timeout = timeoutOverride
            }
        } else {
            plan = BossCapturePlan.singleCapture(
                arguments: CaptureInvocation.processArguments,
                timeout: launchArgs.captureTimeout
            )
        }

        let runner = BossCapturePlanRunner(
            plan: plan,
            hooks: BossCapturePlanRunner.Hooks(
                dispatch: { [weak self] entry in
                    self?.dispatchCaptureEntry(entry)
                },
                cleanup: { [weak self] in
                    BossWindowCapture.closeEphemeralCaptureWindows()
                    // SettingsWindowController caches its window; drop it
                    // so a later --capture-settings entry builds a fresh one
                    // instead of reusing the fixture window just closed.
                    self?.settingsController = nil
                },
                finish: { code in
                    if code == 0 {
                        NSApp.terminate(nil)
                    } else {
                        exit(code)
                    }
                },
                timeoutExit: { message in
                    fputs("Boss capture: \(message)\n", stderr)
                    exit(1)
                }
            )
        )
        BossCapturePlanRunner.shared = runner
        runner.start()
    }

    /// Dispatch one entry using the same capture-family selection the app used
    /// for a single `--capture-to` launch. `CaptureInvocation` has already been
    /// set to this entry's argv by the runner.
    private func dispatchCaptureEntry(_: BossCapturePlanEntry) {
        let args = BossCaptureArgs.shared
        if !args.parseErrors.isEmpty {
            BossWindowCapture.failWithInvalidArguments(args.parseErrors)
        }
        args.applyAppearanceIfRequested()
        BossCaptureWindowConfiguration.resetPrimaryWindow()
        if let state = BossRevealCapture.state, state.hasPrefix("disclosure-") {
            BossDisclosureCapture.start(path: args.captureTo ?? "", state: state)
        } else if BossRevealCapture.state != nil {
            BossRevealCapture.start(updateModel: updateModel)
        } else if let path = args.captureTo {
            if BossSettingsCapture.enabled {
                BossSettingsCapture.schedule(delegate: self, to: path, after: args.captureAfter)
            } else if BossMetricsCapture.enabled {
                BossMetricsCapture.schedule(to: path, after: args.captureAfter)
            } else if TokenUsageCapture.enabled {
                TokenUsageCapture.schedule(to: path, after: args.captureAfter)
            } else if BossGatekeeperDigestCapture.enabled {
                BossGatekeeperDigestCapture.schedule(to: path, after: args.captureAfter)
            } else {
                BossWindowCapture.scheduleCapture(to: path, after: args.captureAfter)
            }
        } else {
            fputs("Boss capture: entry has no output path\n", stderr)
            exit(1)
        }
    }

    private var mainWindowCloseObserver: NSObjectProtocol?
    private var isTerminating = false

    /// Dock click with no main window must bring one back.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        MainWindowQuit.handleReopen(windows: sender.windows)
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        // Capture code calls NSApp.terminate(nil) after each shot. During a
        // plan, consume that request so the next entry can run in-process.
        if BossCapturePlanRunner.shared?.interceptTerminate() == true {
            UpdateLifecycle.recordStartup("should-terminate", stage: "capture-next")
            return .terminateCancel
        }
        isTerminating = true
        UpdateLifecycle.recordStartup("should-terminate", stage: "quit")
        UpdateLifecycle.recordStartup("reply", stage: "quit", detail: ["reply": "terminate-now"])
        return .terminateNow
    }

    /// Swap-on-quit (design doc §4): once termination is confirmed, settle any pending
    /// update. Workers and the detached engine continue independently of the app.
    ///
    /// Two cases: if a user-initiated "Install & Relaunch" already applied the swap and
    /// parked a relaunch plan, arm the detached helper *now* — deferring the arm to this
    /// confirmed-quit point is what stops a vetoed quit from stranding an armed helper.
    /// Otherwise fall back to the best-effort automatic swap-on-quit. Non-blocking; a
    /// failed swap leaves the current bundle untouched and the startup path retries.
    func applicationWillTerminate(_ notification: Notification) {
        UpdateLifecycle.recordStartup("will-terminate-entry", stage: "quit")
        defer { UpdateLifecycle.recordStartup("will-terminate-exit", stage: "quit") }
        endAppNapActivityForApplicationLifetime()
        UpdateLifecycle.handleConfirmedTermination()
    }

    /// Kept separate from the AppKit callbacks so the lifetime wiring can be
    /// tested without creating an `NSApplication` in the test process.
    func beginAppNapActivityForApplicationLifetime() {
        appNapActivity.beginForProcessLifetime()
    }

    func endAppNapActivityForApplicationLifetime() {
        appNapActivity.release()
    }

    /// Keep the app available from the Dock when its last window closes while
    /// workers are active. Explicit quit always terminates the app immediately.
    /// A capture plan deliberately closes fixture windows between entries;
    /// that must not auto-terminate the app before the next entry runs.
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        if BossCapturePlanRunner.shared?.isActive == true { return false }
        return (liveWorkerStates?.activeAgentCount ?? 0) == 0
    }
}

/// View > Board Style: single-choice menu items that persist the selection
/// in UserDefaults and sync with the kanban board's @AppStorage binding.
private struct BoardStyleMenuItems: View {
    @AppStorage(KanbanBoardStyle.storageKey, store: BossDefaults.store) private var style: KanbanBoardStyle = .productDefault

    var body: some View {
        ForEach(KanbanBoardStyle.allCases) { boardStyle in
            Button {
                style = boardStyle
            } label: {
                if style == boardStyle {
                    Label(boardStyle.displayName, systemImage: "checkmark")
                } else {
                    Text(boardStyle.displayName)
                }
            }
        }
    }
}
