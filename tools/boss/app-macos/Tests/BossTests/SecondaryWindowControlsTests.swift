import AppKit
import SwiftUI
import UpdateCore
import XCTest
@testable import Boss

@MainActor
final class SecondaryWindowControlsTests: XCTestCase {
    private func boolProperty(_ obj: AnyObject, selector name: String) -> Bool? {
        let sel = NSSelectorFromString(name)
        guard obj.responds(to: sel) else { return nil }
        typealias Fn = @convention(c) (AnyObject, Selector) -> Bool
        let imp = obj.method(for: sel)
        return unsafeBitCast(imp, to: Fn.self)(obj, sel)
    }

    private func makeHostedSecondaryWindow<Content: View>(
        rootView: Content,
        size: NSSize = NSSize(width: 900, height: 640),
        initialCollectionBehavior: NSWindow.CollectionBehavior = [.auxiliary, .fullScreenAuxiliary],
        initialTabbingMode: NSWindow.TabbingMode = .automatic
    ) -> (NSWindow, SecondaryWindowCloseTracker) {
        let host = NSHostingController(rootView: rootView)
        host.sizingOptions = []
        let window = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: size.width, height: size.height),
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        window.alphaValue = 0
        window.isReleasedWhenClosed = false
        // Seed with SwiftUI's secondary-scene defaults before mounting the view
        // hierarchy so we verify `.secondaryWindowConfiguration()` actively
        // disallows tabbing on mount while preserving Space placement.
        window.collectionBehavior = initialCollectionBehavior
        window.tabbingMode = initialTabbingMode
        window.contentViewController = host
        window.setContentSize(size)
        window.contentView?.layoutSubtreeIfNeeded()
        let tracker = SecondaryWindowCloseTracker()
        window.delegate = tracker
        return (window, tracker)
    }

    private func assertIndependentSecondaryWindow(
        _ window: NSWindow, label: String,
        collectionBehavior: NSWindow.CollectionBehavior = [.auxiliary, .fullScreenAuxiliary]
    ) {
        XCTAssertEqual(
            window.tabbingMode,
            .disallowed,
            "\(label): tabbingMode must be .disallowed so AppKit never traps the window in _NSFullScreenModalStackController or auto-tabs it into a fullscreen Space"
        )
        XCTAssertEqual(window.collectionBehavior, collectionBehavior,
                       "\(label): preserve SwiftUI's Space placement")
        XCTAssertTrue(
            window.styleMask.isSuperset(of: [.titled, .closable, .miniaturizable, .resizable]),
            "\(label): styleMask must retain standard titled/closable/miniaturizable/resizable controls"
        )
        if let supportsTabbing = boolProperty(window, selector: "_supportsTabbing") {
            XCTAssertFalse(supportsTabbing, "\(label): _supportsTabbing must be false")
        }
        for buttonKind: NSWindow.ButtonType in [.closeButton, .miniaturizeButton, .zoomButton] {
            let button = window.standardWindowButton(buttonKind)
            XCTAssertNotNil(button, "\(label): standard button \(buttonKind.rawValue) must exist")
            XCTAssertEqual(button?.isEnabled, true, "\(label): standard button \(buttonKind.rawValue) must be enabled")
        }
    }

    private func clickCloseButton(_ window: NSWindow) throws {
        let closeBtn = try XCTUnwrap(window.standardWindowButton(.closeButton))
        let ptInWin = closeBtn.convert(NSPoint(x: closeBtn.bounds.midX, y: closeBtn.bounds.midY), to: nil)
        let now = ProcessInfo.processInfo.systemUptime
        let down = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: ptInWin, modifierFlags: [], timestamp: now,
            windowNumber: window.windowNumber, context: nil, eventNumber: 77, clickCount: 1, pressure: 1.0
        ))
        let up = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: ptInWin, modifierFlags: [], timestamp: now + 0.02,
            windowNumber: window.windowNumber, context: nil, eventNumber: 77, clickCount: 1, pressure: 0.0
        ))
        if closeBtn.gestureRecognizers.isEmpty {
            CFRunLoopPerformBlock(CFRunLoopGetMain(), CFRunLoopMode.commonModes.rawValue) {
                NSApp.postEvent(up, atStart: true)
            }
            CFRunLoopWakeUp(CFRunLoopGetMain())
            window.sendEvent(down)
        } else {
            window.sendEvent(down)
            window.sendEvent(up)
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
    }

    private func waitForMiniaturization(_ window: NSWindow) -> Bool {
        let deadline = Date().addingTimeInterval(2)
        while !window.isMiniaturized, Date() < deadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.01))
        }
        return window.isMiniaturized
    }

    /// A successful plain-window control is required before attributing a no-op
    /// to modal state rather than the runner's WindowServer capabilities.
    private func runnerCanMiniaturize() -> Bool {
        let (control, _) = makeHostedSecondaryWindow(rootView: Text("control"))
        control.orderBack(nil)
        defer { control.close() }
        control.performMiniaturize(nil)
        let supported = waitForMiniaturization(control)
        if !supported {
            print("Minimize behavior unverified: plain-window positive control cannot miniaturize on this runner")
        }
        return supported
    }

    private func assertMiniaturizesAndRestore(_ window: NSWindow) {
        window.performMiniaturize(nil)
        XCTAssertTrue(waitForMiniaturization(window))
        window.deminiaturize(nil)
        let deadline = Date().addingTimeInterval(2)
        while window.isMiniaturized, Date() < deadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.01))
        }
        XCTAssertFalse(window.isMiniaturized)
    }

    func testModalStateControlsAndTabbingOnlyConfiguration() throws {
        let oldPolicy = NSApp.activationPolicy()
        _ = NSApp.setActivationPolicy(.regular)
        defer { _ = NSApp.setActivationPolicy(oldPolicy) }
        let canMiniaturize = runnerCanMiniaturize()
        let cls = try XCTUnwrap(NSClassFromString("_NSFullScreenModalStackController") as? NSObject.Type)
        let selector = NSSelectorFromString("applyWindowStateForModalStackGroupToWindow:")
        // Exercise both public close paths on separate modal-state windows.
        for clickButton in [false, true] {
            let (window, tracker) = makeHostedSecondaryWindow(rootView: Text("modal control"))
            window.orderBack(nil)
            defer { window.close() }
            if canMiniaturize { assertMiniaturizesAndRestore(window) }
            let controller = cls.init()
            XCTAssertTrue(controller.responds(to: selector))
            guard controller.responds(to: selector) else { return }
            _ = controller.perform(selector, with: window)
            // Applying modal styling alone does not reproduce a disabled
            // Minimize action: restore before exercising the close button.
            if canMiniaturize { assertMiniaturizesAndRestore(window) }
            if clickButton {
                try clickCloseButton(window)
            } else {
                window.performClose(nil)
            }
            XCTAssertEqual(tracker.shouldCloseCount, 1)
            XCTAssertEqual(tracker.willCloseCount, 1)
            XCTAssertFalse(window.isVisible)
        }

        let (configured, _) = makeHostedSecondaryWindow(
            rootView: Text("configured").secondaryWindowConfiguration()
        )
        defer { configured.close() }
        // Disallowing tabs alone removes the tabbing precondition; collection
        // behavior remains auxiliary so opening does not request a new Space.
        assertIndependentSecondaryWindow(configured, label: "tabbing-only")
        if let supportsTabbing = boolProperty(configured, selector: "_supportsTabbing") {
            XCTAssertFalse(supportsTabbing)
        }
        configured.orderBack(nil)
        if canMiniaturize { assertMiniaturizesAndRestore(configured) }
    }

    func testAllSecondaryWindowsApplyIndependentConfigurationAndControls() {
        let app = NSApplication.shared
        let oldPolicy = app.activationPolicy()
        _ = app.setActivationPolicy(.regular)
        defer { _ = app.setActivationPolicy(oldPolicy) }

        let model = ChatViewModel(socketPath: "/tmp/boss-sec-win-\(UUID().uuidString).sock")
        let defaults = UserDefaults(suiteName: "test.secondary.windows.\(UUID().uuidString)")!
        let updateModel = UpdateModel.makeForApp(defaults: defaults)

        let attachmentRef: AttachmentViewerRef? = AttachmentViewerRef(taskId: "task-1")
        let transcriptRef: TranscriptViewerRef? = TranscriptViewerRef(taskId: "task-1")
        let designContent: DesignRendererContent? = DesignRendererContent.forLocalFile(path: "/tmp/nonexistent-doc.md")

        let scenes: [(String, AnyView)] = [
            ("async-markdown-viewer", AnyView(SecondaryWindowContent.asyncMarkdownViewer())),
            ("design-renderer", AnyView(SecondaryWindowContent.designRenderer(content: designContent))),
            ("transcript-viewer", AnyView(SecondaryWindowContent.transcriptViewer(chatModel: model, ref: transcriptRef))),
            ("attachment-viewer", AnyView(SecondaryWindowContent.attachmentViewer(chatModel: model, ref: attachmentRef))),
            ("review-terminal", AnyView(SecondaryWindowContent.reviewTerminal())),
            ("attentions", AnyView(SecondaryWindowContent.attentions())),
            ("activity", AnyView(SecondaryWindowContent.activity())),
            ("metrics", AnyView(SecondaryWindowContent.metrics())),
            ("token-usage", AnyView(SecondaryWindowContent.tokenUsage(chatModel: model))),
            ("gatekeeper-digest", AnyView(SecondaryWindowContent.gatekeeperDigest())),
            ("operational-health", AnyView(SecondaryWindowContent.operationalHealth())),
            ("ui-stalls", AnyView(SecondaryWindowContent.uiStalls())),
            ("terminal-loop", AnyView(SecondaryWindowContent.terminalLoop()))
        ]

        let canMiniaturize = runnerCanMiniaturize()
        for (label, view) in scenes {
            let (window, tracker) = makeHostedSecondaryWindow(rootView: view
                .environmentObject(model)
                .environmentObject(model.asyncMarkdownViewerVM)
                .environmentObject(model.reviewTerminalVM)
                .environment(\.commentBackend, model.commentBridge))
            window.orderBack(nil)
            assertIndependentSecondaryWindow(window, label: label)
            if canMiniaturize { assertMiniaturizesAndRestore(window) }
            window.performClose(nil)
            XCTAssertEqual(tracker.shouldCloseCount, 1, "\(label): performClose must invoke windowShouldClose")
            XCTAssertEqual(tracker.willCloseCount, 1, "\(label): performClose must close the window")
            XCTAssertFalse(window.isVisible, "\(label): window must order out on close")
        }

        let settingsController = SettingsWindowController(
            chatModel: model,
            updateModel: updateModel,
            defaults: defaults
        )
        let settingsWindow = try! XCTUnwrap(settingsController.window)
        settingsWindow.alphaValue = 0
        settingsWindow.orderBack(nil)
        defer { settingsWindow.close() }
        assertIndependentSecondaryWindow(settingsWindow, label: "settings", collectionBehavior: [])
        if canMiniaturize { assertMiniaturizesAndRestore(settingsWindow) }
        settingsWindow.performClose(nil)
        XCTAssertFalse(settingsWindow.isVisible)
    }

    func testScreenshotViewerSurvivesSwiftUIPreferenceOverwritesMaximizedAndMultipleViewers() throws {
        let oldPolicy = NSApp.activationPolicy()
        _ = NSApp.setActivationPolicy(.regular)
        defer { _ = NSApp.setActivationPolicy(oldPolicy) }

        let digest = UUID().uuidString
        let task1 = "task-shots-1"
        let task2 = "task-shots-2"
        let attachment1 = AttachmentVM(
            id: "att-1",
            executionId: "exec-1",
            workItemId: task1,
            caption: "distribution lesson — wide screenshot comparison in maximized viewer",
            contentDigest: digest,
            createdAt: "1700000000",
            mediaType: "png",
            pixelWidth: 3024,
            pixelHeight: 1964,
            sizeBytes: 4096,
            sourceName: "shot1.png",
            reclaimedAt: nil
        )
        let attachment2 = AttachmentVM(
            id: "att-2",
            executionId: "exec-2",
            workItemId: task2,
            caption: "second viewer opened while first viewer is maximized",
            contentDigest: digest,
            createdAt: "1700000001",
            mediaType: "png",
            pixelWidth: 3024,
            pixelHeight: 1964,
            sizeBytes: 4096,
            sourceName: "shot2.png",
            reclaimedAt: nil
        )
        let bitmap = try XCTUnwrap(NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: 3024,
            pixelsHigh: 1964,
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .deviceRGB,
            bytesPerRow: 0,
            bitsPerPixel: 0
        ))
        let blobURL = AttachmentBlobPaths.blobURL(for: attachment1)
        try FileManager.default.createDirectory(at: blobURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try XCTUnwrap(bitmap.representation(using: .png, properties: [:])).write(to: blobURL)
        defer { try? FileManager.default.removeItem(at: blobURL) }

        let model = ChatViewModel(socketPath: "/tmp/boss-shots-\(UUID().uuidString).sock")
        model.selectedAttachmentIDByTaskID[task1] = attachment1.id
        model.selectedAttachmentIDByTaskID[task2] = attachment2.id

        let ref1: AttachmentViewerRef? = AttachmentViewerRef(taskId: task1)
        let (viewer1, tracker1) = makeHostedSecondaryWindow(
            rootView: Group {
                if let ref1 {
                    AttachmentViewerView(ref: ref1).environmentObject(model)
                }
            }
            .secondaryWindowConfiguration(),
            size: NSSize(width: 1440, height: 900)
        )
        viewer1.orderBack(nil)
        defer { viewer1.close() }

        // Deliver async attachments list (which mounts AttachmentDetailView and
        // updates `.navigationTitle(attachment.displayTitle)`), then simulate
        // SwiftUI's `WindowBehaviorBridge` attempting to reset collectionBehavior
        // and tabbingMode back to secondary-scene defaults.
        model.applyEventForTest(.attachmentsList(taskId: task1, attachments: [attachment1]))
        viewer1.contentView?.layoutSubtreeIfNeeded()
        viewer1.collectionBehavior = [.auxiliary, .fullScreenAuxiliary]
        viewer1.tabbingMode = .automatic
        assertIndependentSecondaryWindow(viewer1, label: "viewer1-after-preference-overwrite")

        // Simulate fullscreen transition notifications: styleMask must not be
        // forcibly rewritten mid-transition, and must be restored cleanly after exit.
        NotificationCenter.default.post(name: NSWindow.willEnterFullScreenNotification, object: viewer1)
        NotificationCenter.default.post(name: NSWindow.didEnterFullScreenNotification, object: viewer1)
        NotificationCenter.default.post(name: NSWindow.willExitFullScreenNotification, object: viewer1)
        NotificationCenter.default.post(name: NSWindow.didExitFullScreenNotification, object: viewer1)
        viewer1.collectionBehavior = [.auxiliary, .fullScreenAuxiliary]
        assertIndependentSecondaryWindow(viewer1, label: "viewer1-after-fullscreen-cycle")

        // Maximize/zoom viewer1, then open a second screenshot viewer (viewer2):
        // viewer2 must remain an independent untabbed window, and both viewers'
        // minimize and close controls must function.
        let frameBeforeZoom = viewer1.frame
        viewer1.zoom(nil)
        XCTAssertNotEqual(viewer1.frame, frameBeforeZoom)
        viewer1.contentView?.layoutSubtreeIfNeeded()

        let ref2: AttachmentViewerRef? = AttachmentViewerRef(taskId: task2)
        let (viewer2, tracker2) = makeHostedSecondaryWindow(
            rootView: Group {
                if let ref2 {
                    AttachmentViewerView(ref: ref2).environmentObject(model)
                }
            }
            .secondaryWindowConfiguration()
        )
        viewer2.orderBack(nil)
        defer { viewer2.close() }
        model.applyEventForTest(.attachmentsList(taskId: task2, attachments: [attachment2]))
        viewer2.contentView?.layoutSubtreeIfNeeded()

        assertIndependentSecondaryWindow(viewer2, label: "viewer2-alongside-maximized-viewer1")
        XCTAssertNil(viewer1.tabGroup?.windows.first(where: { $0 === viewer2 }))
        if runnerCanMiniaturize() {
            assertMiniaturizesAndRestore(viewer1)
            assertMiniaturizesAndRestore(viewer2)
        }

        // Real mouse click on viewer1's close button in maximized state.
        try clickCloseButton(viewer1)
        XCTAssertEqual(tracker1.shouldCloseCount, 1)
        XCTAssertEqual(tracker1.willCloseCount, 1)
        XCTAssertFalse(viewer1.isVisible)

        // Close viewer2 via performClose as well.
        viewer2.performClose(nil)
        XCTAssertEqual(tracker2.shouldCloseCount, 1)
        XCTAssertEqual(tracker2.willCloseCount, 1)
        XCTAssertFalse(viewer2.isVisible)
    }


}

@MainActor
private final class SecondaryWindowCloseTracker: NSObject, NSWindowDelegate {
    var shouldCloseCount = 0
    var willCloseCount = 0

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        shouldCloseCount += 1
        return true
    }

    func windowWillClose(_ notification: Notification) {
        willCloseCount += 1
    }
}
