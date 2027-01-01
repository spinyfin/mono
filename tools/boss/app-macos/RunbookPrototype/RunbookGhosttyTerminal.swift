import AppKit
import CrashWatchdog
import Foundation
import GhosttyKit
import ProcessExitGuard
import QuartzCore
import SwiftUI

private extension NSScreen {
    var runbookGhosttyDisplayID: UInt32 {
        guard let screenNumber = deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber else {
            return 0
        }
        return screenNumber.uint32Value
    }
}

private func runbookGhosttyWakeup(_ userdata: UnsafeMutableRawPointer?) {
    RunbookGhosttyRuntime.wakeup(userdata)
}

private func runbookGhosttyAction(
    _ app: ghostty_app_t?,
    _ target: ghostty_target_s,
    _ action: ghostty_action_s
) -> Bool {
    guard app != nil else { return false }
    return RunbookGhosttyRuntime.action(target: target, action: action)
}

private func runbookGhosttyReadClipboard(
    _ userdata: UnsafeMutableRawPointer?,
    _ location: ghostty_clipboard_e,
    _ state: UnsafeMutableRawPointer?
) -> Bool {
    RunbookGhosttyRuntime.readClipboard(userdata, location: location, state: state)
}

private func runbookGhosttyWriteClipboard(
    _ userdata: UnsafeMutableRawPointer?,
    _ location: ghostty_clipboard_e,
    _ content: UnsafePointer<ghostty_clipboard_content_s>?,
    _ len: Int,
    _ confirm: Bool
) {
    RunbookGhosttyRuntime.writeClipboard(userdata, location: location, content: content, len: len, confirm: confirm)
}

private func runbookGhosttyCloseSurface(_ userdata: UnsafeMutableRawPointer?, _ needsConfirmation: Bool) {
    RunbookGhosttyRuntime.closeSurface(userdata, needsConfirmation: needsConfirmation)
}

private enum RunbookGhosttyBootstrap {
    private static let initialized: Void = {
        stripInheritedGhosttyEnvVars()
        _ = boss_exception_ports_save()
        let result = ghostty_init(UInt(Swift.CommandLine.argc), Swift.CommandLine.unsafeArgv)
        guard result == GHOSTTY_SUCCESS else {
            fatalError("ghostty_init failed with status \(result)")
        }
        _ = boss_exception_ports_wait_for_handler(5_000)
        _ = boss_exception_ports_restore()
        _ = CrashWatchdog.install()
    }()

    static func ensureInitialized() {
        _ = initialized
    }

    private static func stripInheritedGhosttyEnvVars() {
        var toRemove: [String] = []
        var envp: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?> = environ
        while let raw = envp.pointee {
            if let entry = String(validatingCString: raw),
               let eq = entry.firstIndex(of: "="),
               entry[..<eq].hasPrefix("GHOSTTY_") {
                toRemove.append(String(entry[..<eq]))
            }
            envp = envp.successor()
        }
        for name in toRemove {
            unsetenv(name)
        }
    }
}

final class RunbookGhosttyRuntime: @unchecked Sendable {
    static let shared = RunbookGhosttyRuntime()

    private let config: ghostty_config_t
    private(set) var app: ghostty_app_t! = nil
    private var observers: [NSObjectProtocol] = []

    private init() {
        RunbookGhosttyBootstrap.ensureInitialized()

        guard let config = ghostty_config_new() else {
            fatalError("ghostty_config_new failed")
        }
        self.config = config
        ghostty_config_load_default_files(config)
        ghostty_config_load_recursive_files(config)
        ghostty_config_finalize(config)

        var runtimeConfig = ghostty_runtime_config_s(
            userdata: Unmanaged.passUnretained(self).toOpaque(),
            supports_selection_clipboard: false,
            wakeup_cb: runbookGhosttyWakeup,
            action_cb: runbookGhosttyAction,
            read_clipboard_cb: runbookGhosttyReadClipboard,
            confirm_read_clipboard_cb: { _, _, _, _ in },
            write_clipboard_cb: runbookGhosttyWriteClipboard,
            close_surface_cb: runbookGhosttyCloseSurface
        )

        guard let app = ghostty_app_new(&runtimeConfig, config) else {
            fatalError("ghostty_app_new failed")
        }
        self.app = app
        ghostty_app_set_focus(app, false)

        let center = NotificationCenter.default
        observers.append(
            center.addObserver(forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main) { [weak self] _ in
                guard let self else { return }
                ghostty_app_set_focus(self.app, true)
            }
        )
        observers.append(
            center.addObserver(forName: NSApplication.didResignActiveNotification, object: nil, queue: .main) { [weak self] _ in
                guard let self else { return }
                ghostty_app_set_focus(self.app, false)
            }
        )
    }

    deinit {
        for observer in observers {
            NotificationCenter.default.removeObserver(observer)
        }
        ghostty_app_free(app)
        ghostty_config_free(config)
    }

    func tick() {
        ghostty_app_tick(app)
    }

    private struct ResolvedAction: @unchecked Sendable {
        enum Kind {
            case setTitle(String)
            case setWorkingDirectory(String)
            case mouseShape(ghostty_action_mouse_shape_e)
            case mouseVisibility(Bool)
            case colorChange(ghostty_action_color_change_s)
            case openURL(String)
            case childExited(UInt32)
            case ignored
        }
        let host: RunbookGhosttyHostView?
        let kind: Kind
    }

    private static func runtime(from userdata: UnsafeMutableRawPointer?) -> RunbookGhosttyRuntime? {
        guard let userdata else { return nil }
        return Unmanaged<RunbookGhosttyRuntime>.fromOpaque(userdata).takeUnretainedValue()
    }

    private static func hostView(from userdata: UnsafeMutableRawPointer?) -> RunbookGhosttyHostView? {
        guard let userdata else { return nil }
        return Unmanaged<RunbookGhosttyHostView>.fromOpaque(userdata).takeUnretainedValue()
    }

    private static func hostView(for target: ghostty_target_s) -> RunbookGhosttyHostView? {
        guard target.tag == GHOSTTY_TARGET_SURFACE,
              let userdata = ghostty_surface_userdata(target.target.surface) else { return nil }
        return Unmanaged<RunbookGhosttyHostView>.fromOpaque(userdata).takeUnretainedValue()
    }

    private static func string(_ value: UnsafePointer<CChar>?) -> String {
        guard let value else { return "" }
        return String(cString: value)
    }

    fileprivate static func wakeup(_ userdata: UnsafeMutableRawPointer?) {
        guard let runtime = runtime(from: userdata) else { return }
        OperationQueue.main.addOperation {
            MainActor.assumeIsolated {
                runtime.tick()
            }
        }
    }

    fileprivate static func action(target: ghostty_target_s, action: ghostty_action_s) -> Bool {
        let host = hostView(for: target)
        let kind: ResolvedAction.Kind = switch action.tag {
        case GHOSTTY_ACTION_SET_TITLE:
            .setTitle(string(action.action.set_title.title))
        case GHOSTTY_ACTION_PWD:
            .setWorkingDirectory(string(action.action.pwd.pwd))
        case GHOSTTY_ACTION_MOUSE_SHAPE:
            .mouseShape(action.action.mouse_shape)
        case GHOSTTY_ACTION_MOUSE_VISIBILITY:
            .mouseVisibility(action.action.mouse_visibility == GHOSTTY_MOUSE_VISIBLE)
        case GHOSTTY_ACTION_COLOR_CHANGE:
            .colorChange(action.action.color_change)
        case GHOSTTY_ACTION_OPEN_URL:
            .openURL(string(action.action.open_url.url))
        case GHOSTTY_ACTION_SHOW_CHILD_EXITED:
            .childExited(action.action.child_exited.exit_code)
        default:
            .ignored
        }
        let resolved = ResolvedAction(host: host, kind: kind)
        DispatchQueue.main.async {
            MainActor.assumeIsolated {
                apply(resolved)
            }
        }
        return true
    }

    @MainActor
    private static func apply(_ resolved: ResolvedAction) {
        guard let host = resolved.host else { return }
        switch resolved.kind {
        case .setTitle(let title):
            host.onTitleChanged?(title)
        case .setWorkingDirectory(let pwd):
            host.onWorkingDirectoryChanged?(pwd)
        case .mouseShape(let shape):
            host.setCursorShape(shape)
        case .mouseVisibility(let visible):
            host.setCursorVisible(visible)
        case .colorChange(let change):
            host.applyColorChange(change)
        case .openURL(let raw):
            if let url = URL(string: raw), url.scheme != nil {
                NSWorkspace.shared.open(url)
            }
        case .childExited:
            host.onShellExited?()
        case .ignored:
            break
        }
    }

    fileprivate static func readClipboard(
        _ userdata: UnsafeMutableRawPointer?,
        location _: ghostty_clipboard_e,
        state: UnsafeMutableRawPointer?
    ) -> Bool {
        guard let host = hostView(from: userdata) else { return false }
        let stateAddress = UInt(bitPattern: state)
        return MainActor.assumeIsolated {
            guard let surface = host.surface,
                  let text = NSPasteboard.general.string(forType: .string) else {
                return false
            }
            let statePointer = UnsafeMutableRawPointer(bitPattern: stateAddress)
            text.withCString { ptr in
                ghostty_surface_complete_clipboard_request(surface, ptr, statePointer, false)
            }
            return true
        }
    }

    fileprivate static func writeClipboard(
        _ userdata: UnsafeMutableRawPointer?,
        location _: ghostty_clipboard_e,
        content: UnsafePointer<ghostty_clipboard_content_s>?,
        len: Int,
        confirm _: Bool
    ) {
        guard hostView(from: userdata) != nil, let content, len > 0 else { return }
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        for index in 0..<len {
            let item = content[index]
            guard let mime = item.mime, String(cString: mime) == "text/plain" else { continue }
            pasteboard.setString(String(cString: item.data), forType: .string)
            break
        }
    }

    fileprivate static func closeSurface(_ userdata: UnsafeMutableRawPointer?, needsConfirmation: Bool) {
        guard let host = hostView(from: userdata) else { return }
        OperationQueue.main.addOperation {
            MainActor.assumeIsolated {
                let exited = host.surface.map { ghostty_surface_process_exited($0) } ?? false
                if !needsConfirmation && exited {
                    host.onShellExited?()
                }
            }
        }
    }
}

/// Real GhosttyKit NSView running the owner's login shell.
/// Never reads or scrapes the terminal viewport (`ghostty_surface_read_text` is deliberately omitted):
/// only explicit user-highlighted text (`ghostty_surface_read_selection`) is read when the owner asks for help.
final class RunbookGhosttyHostView: NSView {
    private struct SurfaceBox: @unchecked Sendable {
        let surface: ghostty_surface_t
    }

    private static let focusQueue = DispatchQueue(label: "runbook.prototype.terminal.focus", qos: .userInitiated)
    private static let teardownQueue = DispatchQueue(label: "runbook.prototype.terminal.teardown", qos: .userInitiated)
    private static let geometrySyncMinInterval: TimeInterval = 1.0 / 30.0

    private let initialWorkingDirectory: String
    private let surfaceCreationEnabled: Bool
    private(set) var surface: ghostty_surface_t?
    private(set) var isTornDown = false

    var onTitleChanged: ((String) -> Void)?
    var onWorkingDirectoryChanged: ((String) -> Void)?
    var onAskAboutSelectionRequested: ((String) -> Void)?
    var onShellExited: (() -> Void)?
    var onSurfaceFailure: ((String) -> Void)?

    private var trackingAreaRef: NSTrackingArea?
    private var currentCursor: NSCursor = .iBeam
    private var cursorVisible = true
    private var backgroundColor = NSColor(srgbRed: 0.07, green: 0.08, blue: 0.11, alpha: 1.0)
    private var lastSyncedBackingSize: CGSize = .zero
    private var lastAppliedContentScale: CGFloat = 0
    private var lastSizeSyncTimestamp: TimeInterval = 0
    private var pendingGeometrySync: DispatchWorkItem?
    private var logicalVisible = true
    private var lastOcclusionVisible: Bool?

    private let environment: [String: String]

    init(workingDirectory: String, environment: [String: String] = [:], surfaceCreationEnabled: Bool = true) {
        self.environment = environment
        self.initialWorkingDirectory = workingDirectory
        self.surfaceCreationEnabled = surfaceCreationEnabled
        super.init(frame: NSRect(x: 0, y: 0, width: 640, height: 260))

        wantsLayer = true
        layer?.backgroundColor = backgroundColor.cgColor
        attemptSurfaceCreation()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    @MainActor
    deinit {
        pendingGeometrySync?.cancel()
        if let surface {
            Self.focusQueue.sync {}
            ghostty_surface_set_focus(surface, false)
            ghostty_surface_free(surface)
        }
    }

    func attemptSurfaceCreation() {
        guard surfaceCreationEnabled, surface == nil, !isTornDown else { return }
        let runtime = RunbookGhosttyRuntime.shared

        var envVars = environment.map {
            ghostty_env_var_s(key: UnsafePointer(strdup($0.key)), value: UnsafePointer(strdup($0.value)))
        }
        defer {
            for envVar in envVars {
                free(UnsafeMutablePointer(mutating: envVar.key))
                free(UnsafeMutablePointer(mutating: envVar.value))
            }
        }

        let created = initialWorkingDirectory.withCString { cwdPtr in
            "".withCString { emptyInput in
                var config = ghostty_surface_config_new()
                config.platform_tag = GHOSTTY_PLATFORM_MACOS
                config.platform = ghostty_platform_u(macos: ghostty_platform_macos_s(
                    nsview: Unmanaged.passUnretained(self).toOpaque()
                ))
                config.userdata = Unmanaged.passUnretained(self).toOpaque()
                config.scale_factor = Double(NSScreen.main?.backingScaleFactor ?? 2.0)
                config.font_size = 12.5
                config.working_directory = cwdPtr
                config.initial_input = emptyInput
                return envVars.withUnsafeMutableBufferPointer { env in
                    config.env_vars = env.baseAddress
                    config.env_var_count = env.count
                    return ghostty_surface_new(runtime.app, &config)
                }
            }
        }

        guard let created else {
            onSurfaceFailure?("GhosttyKit surface unavailable (no active display).")
            return
        }
        self.surface = created
        syncGeometry()
        setLogicalVisible(logicalVisible, force: true)
    }

    func tearDown() {
        guard !isTornDown else { return }
        isTornDown = true
        removeFromSuperview()
        pendingGeometrySync?.cancel()
        pendingGeometrySync = nil
        guard let surface else { return }
        self.surface = nil
        Self.focusQueue.sync {}
        ghostty_surface_set_focus(surface, false)
        let box = SurfaceBox(surface: surface)
        Self.teardownQueue.async {
            ghostty_surface_free(box.surface)
            DispatchQueue.main.async { withExtendedLifetime(self) {} }
        }
    }

    var hasSelection: Bool {
        guard let surface else { return false }
        return ghostty_surface_has_selection(surface)
    }

    /// Reads ONLY the characters explicitly selected by the owner.
    func readSelectedText() -> String? {
        guard let surface, ghostty_surface_has_selection(surface) else { return nil }
        var text = ghostty_text_s()
        guard ghostty_surface_read_selection(surface, &text) else { return nil }
        defer { ghostty_surface_free_text(surface, &text) }
        guard let ptr = text.text else { return nil }
        let value = String(cString: ptr)
        return value.isEmpty ? nil : value
    }

    /// Stages `body` into the terminal input buffer via `ghostty_surface_text` and NEVER presses Return.
    func stageTextWithoutReturn(_ body: String) {
        guard let surface, !body.isEmpty else { return }
        window?.makeFirstResponder(self)
        body.withCString { ptr in
            ghostty_surface_text(surface, ptr, UInt(strlen(ptr)))
        }
    }

    func setLogicalVisible(_ visible: Bool, force: Bool = false) {
        logicalVisible = visible
        let effective = visible && window != nil && !isTornDown
        guard force || lastOcclusionVisible != effective else { return }
        lastOcclusionVisible = effective
        guard let surface else { return }
        let box = SurfaceBox(surface: surface)
        Self.focusQueue.async {
            ghostty_surface_set_occlusion(box.surface, effective)
        }
    }

    override var acceptsFirstResponder: Bool { true }

    override func becomeFirstResponder() -> Bool {
        let accepted = super.becomeFirstResponder()
        if accepted, let surface {
            let box = SurfaceBox(surface: surface)
            Self.focusQueue.async {
                ghostty_surface_set_focus(box.surface, true)
            }
        }
        return accepted
    }

    override func resignFirstResponder() -> Bool {
        let accepted = super.resignFirstResponder()
        if accepted, let surface {
            let box = SurfaceBox(surface: surface)
            Self.focusQueue.async {
                ghostty_surface_set_focus(box.surface, false)
            }
        }
        return accepted
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if surface == nil, window != nil {
            attemptSurfaceCreation()
        }
        setLogicalVisible(logicalVisible, force: true)
        syncGeometry()
    }

    override func layout() {
        super.layout()
        syncGeometry()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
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
        let area = NSTrackingArea(
            rect: bounds,
            options: [.activeAlways, .inVisibleRect, .mouseEnteredAndExited, .mouseMoved],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(area)
        trackingAreaRef = area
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
        sendMouseButton(event, state: GHOSTTY_MOUSE_PRESS, button: GHOSTTY_MOUSE_LEFT)
    }

    override func mouseUp(with event: NSEvent) {
        sendMouseButton(event, state: GHOSTTY_MOUSE_RELEASE, button: GHOSTTY_MOUSE_LEFT)
    }

    override func rightMouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        NSMenu.popUpContextMenu(buildContextMenu(), with: event, for: self)
    }

    override func rightMouseUp(with event: NSEvent) {}

    private func buildContextMenu() -> NSMenu {
        let menu = NSMenu()
        let selected = hasSelection
        let hasClipboard = NSPasteboard.general.string(forType: .string) != nil

        let askItem = NSMenuItem(
            title: "Ask about Selected Output…",
            action: #selector(contextMenuAskAboutSelection(_:)),
            keyEquivalent: ""
        )
        askItem.target = self
        askItem.isEnabled = selected
        menu.addItem(askItem)

        menu.addItem(.separator())

        let copyItem = NSMenuItem(title: "Copy", action: #selector(contextMenuCopy(_:)), keyEquivalent: "")
        copyItem.target = self
        copyItem.isEnabled = selected
        menu.addItem(copyItem)

        let pasteItem = NSMenuItem(title: "Paste", action: #selector(contextMenuPaste(_:)), keyEquivalent: "")
        pasteItem.target = self
        pasteItem.isEnabled = hasClipboard
        menu.addItem(pasteItem)

        menu.addItem(.separator())

        let selectAllItem = NSMenuItem(title: "Select All", action: #selector(contextMenuSelectAll(_:)), keyEquivalent: "")
        selectAllItem.target = self
        selectAllItem.isEnabled = surface != nil
        menu.addItem(selectAllItem)

        return menu
    }

    @objc private func contextMenuAskAboutSelection(_ sender: Any?) {
        guard let selected = readSelectedText() else { return }
        onAskAboutSelectionRequested?(selected)
    }

    @objc private func contextMenuCopy(_ sender: Any?) {
        guard let selected = readSelectedText() else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(selected, forType: .string)
    }

    @objc private func contextMenuPaste(_ sender: Any?) {
        guard let surface, let text = NSPasteboard.general.string(forType: .string) else { return }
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
        keyEvent.keycode = 0x00
        keyEvent.text = nil
        keyEvent.composing = false
        keyEvent.unshifted_codepoint = 0x61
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
        if pendingGeometrySync != nil { return }
        let work = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.pendingGeometrySync = nil
            self.applyGeometryNow(timestamp: ProcessInfo.processInfo.systemUptime)
        }
        pendingGeometrySync = work
        DispatchQueue.main.asyncAfter(deadline: .now() + (Self.geometrySyncMinInterval - elapsed), execute: work)
    }

    private func applyGeometryNow(timestamp: TimeInterval) {
        guard let surface else { return }
        let size = convertToBacking(bounds.size)
        let target = CGSize(width: max(size.width, 1).rounded(.up), height: max(size.height, 1).rounded(.up))
        let currentScale = window?.backingScaleFactor ?? 1.0
        if target != lastSyncedBackingSize || currentScale != lastAppliedContentScale {
            lastSyncedBackingSize = target
            lastAppliedContentScale = currentScale
            if let window {
                ghostty_surface_set_content_scale(surface, window.backingScaleFactor, window.backingScaleFactor)
                if let screen = window.screen {
                    ghostty_surface_set_display_id(surface, screen.runbookGhosttyDisplayID)
                }
            }
            ghostty_surface_set_size(surface, UInt32(target.width), UInt32(target.height))
        }
        lastSizeSyncTimestamp = timestamp
    }

    fileprivate func applyColorChange(_ change: ghostty_action_color_change_s) {
        guard change.kind == GHOSTTY_ACTION_COLOR_KIND_BACKGROUND else { return }
        backgroundColor = NSColor(
            calibratedRed: CGFloat(change.r) / 255.0,
            green: CGFloat(change.g) / 255.0,
            blue: CGFloat(change.b) / 255.0,
            alpha: 1.0
        )
        layer?.backgroundColor = backgroundColor.cgColor
    }

    fileprivate func setCursorShape(_ shape: ghostty_action_mouse_shape_e) {
        currentCursor = switch shape {
        case GHOSTTY_MOUSE_SHAPE_POINTER: .pointingHand
        case GHOSTTY_MOUSE_SHAPE_TEXT: .iBeam
        case GHOSTTY_MOUSE_SHAPE_CROSSHAIR: .crosshair
        case GHOSTTY_MOUSE_SHAPE_NOT_ALLOWED: .operationNotAllowed
        case GHOSTTY_MOUSE_SHAPE_W_RESIZE, GHOSTTY_MOUSE_SHAPE_E_RESIZE, GHOSTTY_MOUSE_SHAPE_EW_RESIZE: .resizeLeftRight
        case GHOSTTY_MOUSE_SHAPE_N_RESIZE, GHOSTTY_MOUSE_SHAPE_S_RESIZE, GHOSTTY_MOUSE_SHAPE_NS_RESIZE: .resizeUpDown
        default: .arrow
        }
        window?.invalidateCursorRects(for: self)
    }

    fileprivate func setCursorVisible(_ visible: Bool) {
        guard cursorVisible != visible else { return }
        cursorVisible = visible
        NSCursor.setHiddenUntilMouseMoves(!visible)
    }

    private func sendMouseButton(_ event: NSEvent, state: ghostty_input_mouse_state_e, button: ghostty_input_mouse_button_e) {
        guard let surface else { return }
        ghostty_surface_mouse_button(surface, state, button, ghosttyMods(event.modifierFlags))
        sendMousePosition(event)
    }

    private func sendMousePosition(_ event: NSEvent) {
        guard let surface else { return }
        let point = convert(event.locationInWindow, from: nil)
        ghostty_surface_mouse_pos(surface, point.x, bounds.height - point.y, ghosttyMods(event.modifierFlags))
    }

    private func sendKey(_ event: NSEvent, action: ghostty_input_action_e, includeText: Bool = true) {
        guard let surface else { return }
        let translationMods = ghostty_surface_key_translation_mods(surface, ghosttyMods(event.modifierFlags))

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
        case 2: GHOSTTY_MOUSE_MIDDLE
        case 3: GHOSTTY_MOUSE_FOUR
        case 4: GHOSTTY_MOUSE_FIVE
        default: GHOSTTY_MOUSE_UNKNOWN
        }
    }
}

/// Reparenting container so moving the terminal between Below, Beside, and Drawer
/// or switching between the four workflow designs keeps the exact same live PTY alive.
final class RunbookTerminalContainerNSView: NSView {
    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        wantsLayer = true
        layer?.backgroundColor = NSColor(srgbRed: 0.07, green: 0.08, blue: 0.11, alpha: 1.0).cgColor
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    func claim(_ host: RunbookGhosttyHostView) {
        guard host.superview !== self else {
            host.frame = bounds
            host.syncGeometry()
            return
        }
        let hadFocus = host.window?.firstResponder === host
        host.removeFromSuperview()
        host.frame = bounds
        host.autoresizingMask = [.width, .height]
        addSubview(host)
        host.setLogicalVisible(true)
        host.syncGeometry()
        if hadFocus {
            window?.makeFirstResponder(host)
        }
    }
}

struct RunbookGhosttySurfaceView: NSViewRepresentable {
    @ObservedObject var controller: RunbookTerminalController

    func makeNSView(context: Context) -> RunbookTerminalContainerNSView {
        let container = RunbookTerminalContainerNSView()
        if let host = controller.ensureHostView() {
            container.claim(host)
        }
        return container
    }

    func updateNSView(_ container: RunbookTerminalContainerNSView, context: Context) {
        if let host = controller.ensureHostView() {
            container.claim(host)
        }
    }

    static func dismantleNSView(_ container: RunbookTerminalContainerNSView, coordinator: ()) {
        // Do NOT tear down the PTY here: hiding the pane or switching placement/design
        // keeps the owner's live login shell running until app close.
    }
}
