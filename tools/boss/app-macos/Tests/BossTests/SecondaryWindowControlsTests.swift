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
        // replaces them on mount.
        window.collectionBehavior = initialCollectionBehavior
        window.tabbingMode = initialTabbingMode
        window.contentViewController = host
        window.setContentSize(size)
        window.contentView?.layoutSubtreeIfNeeded()
        let tracker = SecondaryWindowCloseTracker()
        window.delegate = tracker
        return (window, tracker)
    }

    private func assertIndependentSecondaryWindow(_ window: NSWindow, label: String) {
        XCTAssertEqual(
            window.tabbingMode,
            .disallowed,
            "\(label): tabbingMode must be .disallowed so AppKit never traps the window in _NSFullScreenModalStackController or auto-tabs it into a fullscreen Space"
        )
        XCTAssertTrue(
            window.collectionBehavior.contains(.primary),
            "\(label): collectionBehavior must include .primary"
        )
        XCTAssertTrue(
            window.collectionBehavior.contains(.fullScreenPrimary),
            "\(label): collectionBehavior must include .fullScreenPrimary so native fullscreen remains available"
        )
        XCTAssertFalse(
            window.collectionBehavior.contains(.auxiliary),
            "\(label): collectionBehavior must not include .auxiliary"
        )
        XCTAssertFalse(
            window.collectionBehavior.contains(.fullScreenAuxiliary),
            "\(label): collectionBehavior must not include .fullScreenAuxiliary"
        )
        XCTAssertFalse(
            window.collectionBehavior.contains(.fullScreenNone),
            "\(label): collectionBehavior must not disable fullscreen"
        )
        XCTAssertTrue(
            window.styleMask.isSuperset(of: [.titled, .closable, .miniaturizable, .resizable]),
            "\(label): styleMask must retain standard titled/closable/miniaturizable/resizable controls"
        )
        if let supportsTabbing = boolProperty(window, selector: "_supportsTabbing") {
            XCTAssertFalse(supportsTabbing, "\(label): _supportsTabbing must be false")
        }
        if let opensNewFullScreenSpace = boolProperty(window, selector: "_shouldOpenInNewFullScreenSpace") {
            XCTAssertTrue(opensNewFullScreenSpace, "\(label): _shouldOpenInNewFullScreenSpace must be true")
        }
        for buttonKind: NSWindow.ButtonType in [.closeButton, .miniaturizeButton, .zoomButton] {
            let button = window.standardWindowButton(buttonKind)
            XCTAssertNotNil(button, "\(label): standard button \(buttonKind.rawValue) must exist")
            XCTAssertEqual(button?.isEnabled, true, "\(label): standard button \(buttonKind.rawValue) must be enabled")
        }
    }

    func testUnconfiguredSecondaryWindowDefaultsTriggerFullScreenModalStackTrap() {
        let oldPolicy = NSApp.activationPolicy()
        _ = NSApp.setActivationPolicy(.regular)
        defer { _ = NSApp.setActivationPolicy(oldPolicy) }

        let unconfigured = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: 900, height: 640),
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        unconfigured.alphaValue = 0
        unconfigured.isReleasedWhenClosed = false
        unconfigured.collectionBehavior = [.auxiliary, .fullScreenAuxiliary]
        unconfigured.tabbingMode = .automatic
        unconfigured.orderBack(nil)
        defer { unconfigured.close() }

        // SwiftUI's secondary WindowGroup defaults leave tabbing enabled and
        // disallow opening an independent fullscreen Space, which causes AppKit
        // to push the window into _NSFullScreenModalStackController when opened
        // while another Boss window is fullscreen.
        XCTAssertEqual(boolProperty(unconfigured, selector: "_supportsTabbing"), true)
        XCTAssertEqual(boolProperty(unconfigured, selector: "_shouldOpenInNewFullScreenSpace"), false)

        if let fsModalCls = NSClassFromString("_NSFullScreenModalStackController") as? NSObject.Type {
            let controller = fsModalCls.init()
            let applySel = NSSelectorFromString("applyWindowStateForModalStackGroupToWindow:")
            if controller.responds(to: applySel) {
                _ = controller.perform(applySel, with: unconfigured)
                // In modal-stack state the yellow minimize traffic-light button
                // remains visually enabled, yet performMiniaturize does nothing.
                XCTAssertEqual(unconfigured.standardWindowButton(.miniaturizeButton)?.isEnabled, true)
                unconfigured.performMiniaturize(nil)
                XCTAssertFalse(unconfigured.isMiniaturized)
            }
        }
    }

    func testAllSecondaryWindowsApplyIndependentConfigurationAndControls() {
        let oldPolicy = NSApp.activationPolicy()
        _ = NSApp.setActivationPolicy(.regular)
        defer { _ = NSApp.setActivationPolicy(oldPolicy) }

        let model = ChatViewModel(socketPath: "/tmp/boss-sec-win-\(UUID().uuidString).sock")
        let defaults = UserDefaults(suiteName: "test.secondary.windows.\(UUID().uuidString)")!
        let updateModel = UpdateModel.makeForApp(defaults: defaults)

        let attachmentRef: AttachmentViewerRef? = AttachmentViewerRef(taskId: "task-1")
        let transcriptRef: TranscriptViewerRef? = TranscriptViewerRef(taskId: "task-1")
        let designContent: DesignRendererContent? = DesignRendererContent.forLocalFile(path: "/tmp/nonexistent-doc.md")

        let scenes: [(String, AnyView)] = [
            (
                "attachment-viewer",
                AnyView(
                    Group {
                        if let attachmentRef {
                            AttachmentViewerView(ref: attachmentRef)
                                .environmentObject(model)
                        }
                    }
                    .secondaryWindowConfiguration()
                )
            ),
            (
                "transcript-viewer",
                AnyView(
                    Group {
                        if let transcriptRef {
                            TranscriptViewerView(ref: transcriptRef)
                                .environmentObject(model)
                        }
                    }
                    .secondaryWindowConfiguration()
                )
            ),
            (
                "design-renderer",
                AnyView(
                    Group {
                        if let designContent {
                            DesignRendererView(content: designContent)
                                .navigationTitle(designContent.title)
                        }
                    }
                    .secondaryWindowConfiguration()
                    .environmentObject(model)
                    .environment(\.commentBackend, model.commentBridge)
                )
            ),
            (
                "async-markdown-viewer",
                AnyView(
                    AsyncMarkdownViewerView()
                        .secondaryWindowConfiguration()
                        .environmentObject(model)
                        .environmentObject(model.asyncMarkdownViewerVM)
                        .environment(\.commentBackend, model.commentBridge)
                )
            ),
            (
                "review-terminal",
                AnyView(
                    ReviewTerminalView()
                        .secondaryWindowConfiguration()
                        .environmentObject(model)
                        .environmentObject(model.reviewTerminalVM)
                )
            ),
            (
                "attentions",
                AnyView(
                    AttentionsView()
                        .secondaryWindowConfiguration()
                        .environmentObject(model)
                )
            ),
            (
                "metrics",
                AnyView(
                    MetricsViewer()
                        .secondaryWindowConfiguration()
                        .environmentObject(model)
                )
            ),
            (
                "token-usage",
                AnyView(
                    TokenUsageWindow()
                        .secondaryWindowConfiguration()
                        .environmentObject(model)
                )
            ),
            (
                "gatekeeper-digest",
                AnyView(
                    GatekeeperDigestWindow()
                        .secondaryWindowConfiguration()
                        .environmentObject(model)
                )
            ),
            (
                "ui-stalls",
                AnyView(
                    UIStallsViewer()
                        .secondaryWindowConfiguration()
                )
            ),
            (
                "terminal-loop",
                AnyView(
                    TerminalLoopViewer()
                        .secondaryWindowConfiguration()
                )
            ),
        ]

        for (label, view) in scenes {
            let (window, tracker) = makeHostedSecondaryWindow(rootView: view)
            window.orderBack(nil)
            assertIndependentSecondaryWindow(window, label: label)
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
        assertIndependentSecondaryWindow(settingsWindow, label: "settings")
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
        viewer1.zoom(nil)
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

        // Real mouse click on viewer1's close button in maximized state.
        let closeBtn = try XCTUnwrap(viewer1.standardWindowButton(.closeButton))
        let ptInWin = closeBtn.convert(NSPoint(x: closeBtn.bounds.midX, y: closeBtn.bounds.midY), to: nil)
        let now = ProcessInfo.processInfo.systemUptime
        let down = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: ptInWin, modifierFlags: [], timestamp: now,
            windowNumber: viewer1.windowNumber, context: nil, eventNumber: 77, clickCount: 1, pressure: 1.0
        ))
        let up = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: ptInWin, modifierFlags: [], timestamp: now + 0.02,
            windowNumber: viewer1.windowNumber, context: nil, eventNumber: 77, clickCount: 1, pressure: 0.0
        ))
        if closeBtn.gestureRecognizers.isEmpty {
            CFRunLoopPerformBlock(CFRunLoopGetMain(), CFRunLoopMode.commonModes.rawValue) {
                NSApp.postEvent(up, atStart: true)
            }
            CFRunLoopWakeUp(CFRunLoopGetMain())
            viewer1.sendEvent(down)
        } else {
            viewer1.sendEvent(down)
            viewer1.sendEvent(up)
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
        XCTAssertEqual(tracker1.shouldCloseCount, 1)
        XCTAssertEqual(tracker1.willCloseCount, 1)
        XCTAssertFalse(viewer1.isVisible)

        // Close viewer2 via performClose as well.
        viewer2.performClose(nil)
        XCTAssertEqual(tracker2.shouldCloseCount, 1)
        XCTAssertEqual(tracker2.willCloseCount, 1)
        XCTAssertFalse(viewer2.isVisible)
    }

    func testAttachmentZoomScrollViewSettlesWithoutLayoutOscillationUnderLegacyScrollers() {
        let scrollView = AttachmentZoomScrollView(image: NSImage(size: NSSize(width: 3024, height: 1964)))
        scrollView.scrollerStyle = .legacy
        // Exact 2:1 scale match (1512x982) exercises the boundary where a 1-ULP
        // magnification rounding difference could otherwise toggle legacy scrollers.
        scrollView.frame = NSRect(x: 0, y: 0, width: 1512, height: 982)
        scrollView.layoutSubtreeIfNeeded()
        XCTAssertFalse(scrollView.needsLayout)

        scrollView.frame = NSRect(x: 0, y: 0, width: 1728, height: 1080)
        scrollView.layoutSubtreeIfNeeded()
        XCTAssertFalse(scrollView.needsLayout)

        scrollView.apply(.width)
        scrollView.layoutSubtreeIfNeeded()
        XCTAssertFalse(scrollView.needsLayout)

        scrollView.apply(.fit)
        scrollView.layoutSubtreeIfNeeded()
        XCTAssertFalse(scrollView.needsLayout)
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
