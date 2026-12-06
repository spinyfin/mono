import AppKit
import SwiftUI

/// A repeatable layout workload shared by before/after fault measurements.
/// Keeps both windows ordered out and leaves selection enabled throughout.
@MainActor
enum BossMarkdownLayoutCapture {
    static let markdown: String = {
        let rows = (1...24).map {
            "| Setting \($0) | `configuration_value_\($0)` | "
                + String(repeating: "A long description that wraps within the available column. ", count: 3) + " |"
        }.joined(separator: "\n")
        return "# Layout workload\n\n"
            + String(repeating: "Selectable prose before the table. ", count: 100)
            + "\n\n| Setting | Value | Description |\n| --- | --- | --- |\n"
            + rows + "\n\nSelectable text after the table.\n"
    }()

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = CoordinatorChatModel(publishInterval: .zero)
        model.appSessionRegistered()
        model.loadFixture(items: (1...12).map { index in
            CoordinatorChatItem(id: "layout-message-\(index)", seq: UInt64(index), updatedSeq: UInt64(index), tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator, text: markdown + String(repeating: "\n\nEarlier context.", count: index),
                    clientMessageId: nil, messageId: nil, sender: nil
                )))
        })
        let chat = CommandLine.arguments.contains("--capture-layout-no-chat") ? nil
            : window(width: 520, content: CoordinatorChatPanel(model: model))
        let document = CommandLine.arguments.contains("--capture-layout-no-document") ? nil
            : window(width: 760, content: documentContent(markdown))
        print("LAYOUT_REPRO pid=\(ProcessInfo.processInfo.processIdentifier) begin epoch=\(Date().timeIntervalSince1970)")
        Task { @MainActor in
            do {
                try await Task.sleep(for: .milliseconds(400))
                if let root = document?.contentView,
                   let scroll = CoordinatorChatFollowFixture.findScroll(in: root) {
                    scroll.contentView.scroll(to: NSPoint(x: 0, y: 700))
                    scroll.reflectScrolledClipView(scroll.contentView)
                }
                var reply = markdown
                for index in 0..<12 {
                    try await Task.sleep(for: .milliseconds(200))
                    model.draft += "Typing while a long table is visible. "
                    let delta = index == 0 ? markdown : "\n\nA new streamed paragraph \(index).\n"
                    model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                        CoordinatorChatMessageDelta(itemId: "streamed-table", seq: UInt64(index + 100),
                                                    offset: index == 0 ? 0 : reply.utf8.count, text: delta)
                    )))
                    if index > 0 { reply += delta }
                    chat?.setContentSize(NSSize(width: index.isMultiple(of: 2) ? 560 : 520, height: 700))
                    document?.setContentSize(NSSize(width: index.isMultiple(of: 2) ? 800 : 760, height: 700))
                    (document?.contentView as? NSHostingView<MarkdownDocumentChrome>)?.rootView = documentContent(reply)
                }
                model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                    CoordinatorChatItem(id: "streamed-table", seq: 112, updatedSeq: 112, tsMs: 0,
                        kind: .message(CoordinatorChatMessageItem(
                            role: .coordinator, text: reply, clientMessageId: nil, messageId: nil, sender: nil
                        )))
                )))
                try await Task.sleep(for: .milliseconds(400))
                try await Task.sleep(for: .milliseconds(200))
                reportScroll(chat, stage: "before selection")
                let selected = try chat.map { try selectText(in: $0) }
                chat?.setContentSize(NSSize(width: 540, height: 700))
                try await Task.sleep(for: .milliseconds(200))
                chat?.setContentSize(NSSize(width: 520, height: 700))
                try await Task.sleep(for: .milliseconds(400))
                print("LAYOUT_REPRO steady epoch=\(Date().timeIntervalSince1970)")
                try await Task.sleep(for: .seconds(max(3, BossCaptureArgs.shared.captureAfter)))
                reportScroll(chat, stage: "after resize")
                if let selected, selected.window !== chat || !canCopy(selected) {
                    throw NSError(domain: "LayoutCaptureSelectionLost", code: 1)
                }
                if selected != nil { print("LAYOUT_REPRO selection preserved after resize") }
                if let chat { try BossWindowCapture.captureWindow(chat, to: path) }
                if let document { try BossWindowCapture.captureWindow(document, to: path + ".document.png") }
                print("LAYOUT_REPRO end")
                NSApp.terminate(nil)
            } catch {
                if let chat { try? BossWindowCapture.captureWindow(chat, to: path) }
                if let document { try? BossWindowCapture.captureWindow(document, to: path + ".document.png") }
                fputs("layout capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func documentContent(_ source: String) -> MarkdownDocumentChrome {
        let introduction = (1...6).map { index in
            "## Section \(index)\n\n" + String(repeating: "Document context with selectable text. ", count: index * 5)
        }.joined(separator: "\n\n")
        return MarkdownDocumentChrome(title: "Layout workload", source: source + "\n\n" + introduction,
                                      commentsEnabled: false, projectShortID: "layout", clickStartTime: Date())
    }

    private static func canCopy(_ view: NSView) -> Bool {
        let item = NSMenuItem(title: "Copy", action: NSSelectorFromString("copy:"), keyEquivalent: "")
        return (view as? NSUserInterfaceValidations)?.validateUserInterfaceItem(item) == true
    }

    private static func reportScroll(_ window: NSWindow?, stage: String) {
        guard let root = window?.contentView,
              let scroll = CoordinatorChatFollowFixture.findScroll(in: root) else { return }
        print("LAYOUT_REPRO \(stage) epoch=\(Date().timeIntervalSince1970) visible=\(scroll.documentVisibleRect) document=\(String(describing: scroll.documentView?.frame))")
    }

    static func selectText(in window: NSWindow) throws -> NSView {
        func descendants(_ view: NSView) -> [NSView] {
            [view] + view.subviews.flatMap(descendants)
        }
        guard let root = window.contentView else {
            throw NSError(domain: "LayoutCaptureMissingContent", code: 1)
        }
        var candidates: [String] = []
        for view in descendants(root).reversed()
            where String(describing: type(of: view)).contains("NSTextInteractionView") {
            var ancestor = view.superview
            var scrollCount = 0
            var isVisible = true
            while let current = ancestor {
                if current is NSScrollView { scrollCount += 1 }
                if current is NSClipView, !current.convert(view.bounds, from: view).intersects(current.bounds) {
                    isVisible = false
                }
                ancestor = current.superview
            }
            candidates.append("scrolls=\(scrollCount), visible=\(isVisible), rect=\(root.convert(view.bounds, from: view))")
            guard scrollCount >= 2, isVisible else { continue }
            guard root.convert(view.bounds, from: view).intersects(root.bounds) else { continue }
            window.makeFirstResponder(view)
            if CommandLine.arguments.contains("--capture-layout-mouse-selection") {
                let visible = root.convert(view.bounds, from: view).intersection(root.bounds)
                let point = root.convert(NSPoint(x: visible.midX, y: visible.midY), to: nil)
                guard let event = NSEvent.mouseEvent(
                    with: .leftMouseDown, location: point, modifierFlags: [], timestamp: 0,
                    windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 2, pressure: 1
                ) else { throw NSError(domain: "LayoutCaptureMouseEvent", code: 1) }
                view.mouseDown(with: event)
                guard let release = NSEvent.mouseEvent(
                    with: .leftMouseUp, location: point, modifierFlags: [], timestamp: 0,
                    windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 2, pressure: 0
                ) else { throw NSError(domain: "LayoutCaptureMouseEvent", code: 1) }
                view.mouseUp(with: release)
                guard canCopy(view) else { throw NSError(domain: "LayoutCaptureMouseSelection", code: 1) }
                print("LAYOUT_REPRO table double-click selected text")
            }
            view.selectAll(nil)
            if canCopy(view) { return view }
        }
        throw NSError(domain: "LayoutCaptureSelectionUnavailable", code: 1,
                      userInfo: [NSLocalizedDescriptionKey: candidates.joined(separator: "; ")])
    }

    private static func window<Content: View>(width: CGFloat, content: Content) -> NSWindow {
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: width, height: 700),
                              styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.contentView = NSHostingView(rootView: content)
        window.contentView?.layoutSubtreeIfNeeded()
        return window
    }
}
