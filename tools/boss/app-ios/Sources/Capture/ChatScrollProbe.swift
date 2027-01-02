#if targetEnvironment(simulator)
import BossClientProtocol
import Foundation
import SwiftUI
import UIKit

/// Opt-in, network-free Simulator exercise of the real chat scroll view.
/// Run with --capture-scene chat-scroll-stress --capture-scroll-probe.
@MainActor
enum ChatScrollProbe {
    static var deliver: (@MainActor () async -> Bool)?
    static var deliverDelta: (@MainActor (_ offset: Int, _ text: String) async -> Bool)?
    static var imageRequests: [String] = []

    static func recordImageRequest(_ imageID: String) {
        imageRequests.append(imageID)
    }

    static func run(chat: CoordinatorChatViewModel? = nil) async {
        try? await Task.sleep(for: .seconds(3))
        let windows = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.flatMap(\.windows)
        guard let scroll = windows.flatMap({ descendants($0) }).compactMap({ $0 as? UIScrollView })
            .max(by: { $0.contentSize.height < $1.contentSize.height }) else { return }

        imageRequests = []
        var historyPagesLoaded = 0
        if let chat, deliverDelta != nil {
            for _ in 0..<3 {
                guard let load = chat.loadOlder() else { break }
                await load.value
                historyPagesLoaded += 1
                try? await Task.sleep(for: .milliseconds(100))
            }
        }
        let imageRequestsAfterHistory = imageRequests.count

        var selectionLength = 0
        var sourceLength = 0
        if let textView = scroll as? UITextView {
            sourceLength = textView.text.utf16.count
            textView.selectedRange = NSRange(location: 0, length: sourceLength)
            selectionLength = textView.selectedRange.length
            textView.selectedRange = NSRange(location: 0, length: 0)
        }
        var samples: [[String: Double]] = []
        for destination in [CGFloat.zero, max(0, scroll.contentSize.height - scroll.bounds.height)] {
            let direction: CGFloat = destination < scroll.contentOffset.y ? -1 : 1
            var steps = 0
            while abs(scroll.contentOffset.y - destination) > 1, steps < 4000 {
                let requested = direction < 0
                    ? max(destination, scroll.contentOffset.y - 400)
                    : min(destination, scroll.contentOffset.y + 400)
                let start = ContinuousClock.now
                scroll.setContentOffset(CGPoint(x: 0, y: requested), animated: false)
                try? await Task.sleep(for: .milliseconds(16))
                let elapsed = start.duration(to: .now).components
                samples.append([
                    "requested": requested, "actual": scroll.contentOffset.y,
                    "height": scroll.contentSize.height,
                    "milliseconds": Double(elapsed.seconds) * 1000 + Double(elapsed.attoseconds) / 1e15,
                ])
                steps += 1
            }
        }
        // Read in the middle, then deliver a real stream frame at the tail.
        scroll.setContentOffset(CGPoint(x: 0, y: scroll.contentSize.height / 2), animated: false)
        try? await Task.sleep(for: .milliseconds(300))
        let before = scroll.contentOffset.y
        let beforeHeight = scroll.contentSize.height
        var accepted = false
        if let deliver { accepted = await deliver() }
        try? await Task.sleep(for: .seconds(1))

        var deltaSamples: [[String: Double]] = []
        if let deliverDelta {
            var offset = 0
            for index in 1...40 {
                let fragment = "Streaming chunk \(index): "
                    + String(repeating: "detail ", count: 24) + "\n"
                let start = ContinuousClock.now
                let delivered = await deliverDelta(offset, fragment)
                offset += fragment.utf8.count
                try? await Task.sleep(for: .milliseconds(16))
                let elapsed = start.duration(to: .now).components
                deltaSamples.append([
                    "chunk": Double(index),
                    "accepted": delivered ? 1 : 0,
                    "offset": scroll.contentOffset.y,
                    "height": scroll.contentSize.height,
                    "milliseconds": Double(elapsed.seconds) * 1000 + Double(elapsed.attoseconds) / 1e15,
                ])
            }
        }

        // The same scrolled-up reader must be able to return to the live tail.
        scroll.setContentOffset(CGPoint(x: 0, y: scroll.contentSize.height / 2), animated: false)
        try? await Task.sleep(for: .milliseconds(500))
        let returnBefore = scroll.contentOffset.y
        let returnButton = findReturnButton(in: windows)
        let returnActivated = returnButton?.accessibilityActivate() ?? false
        try? await Task.sleep(for: .milliseconds(700))
        let returnAfter = scroll.contentOffset.y
        let returnButtonStillPresent = findReturnButton(in: windows) != nil

        let agentHeightBefore = scroll.contentSize.height
        let agent = findAgentRow(in: windows)
        let agentActivated = agent?.accessibilityActivate() ?? false
        try? await Task.sleep(for: .milliseconds(700))
        let agentHeightAfter = scroll.contentSize.height

        let report: [String: Any] = [
            "samples": samples,
            "arrivalBefore": before,
            "arrivalAfter": scroll.contentOffset.y,
            "sourceLength": sourceLength,
            "selectionLength": selectionLength,
            "arrivalHeightBefore": beforeHeight,
            "arrivalHeightAfter": scroll.contentSize.height,
            "appendAccepted": accepted,
            "historyPagesLoaded": historyPagesLoaded,
            "imageRequestsAfterHistory": imageRequestsAfterHistory,
            "imageRequests": imageRequests,
            "deltaSamples": deltaSamples,
            "returnButtonFound": returnButton != nil,
            "returnButtonActivated": returnActivated,
            "returnBefore": returnBefore,
            "returnAfter": returnAfter,
            "returnButtonStillPresent": returnButtonStillPresent,
            "agentExpandFound": agent != nil,
            "agentExpandActivated": agentActivated,
            "agentHeightBefore": agentHeightBefore,
            "agentHeightAfter": agentHeightAfter,
        ]
        if let data = try? JSONSerialization.data(withJSONObject: report, options: [.prettyPrinted, .sortedKeys]) {
            try? data.write(to: URL.documentsDirectory.appending(path: "chat-scroll-probe.json"))
        }
        if let textView = scroll as? UITextView, sourceLength > 0 {
            textView.scrollRangeToVisible(NSRange(location: sourceLength - 1, length: 1))
        }
        if deliverDelta != nil {
            scroll.setContentOffset(CGPoint(x: 0, y: scroll.contentSize.height / 2), animated: false)
            try? await Task.sleep(for: .milliseconds(500))
            let ready: [String: Any] = [
                "offset": scroll.contentOffset.y,
                "height": scroll.contentSize.height,
                "returnButtonVisible": findReturnButton(in: windows) != nil,
            ]
            if let data = try? JSONSerialization.data(withJSONObject: ready) {
                try? data.write(to: URL.documentsDirectory.appending(path: "chat-scroll-button-ready.json"))
            }
        }
    }

    private static func findReturnButton(in windows: [UIWindow]) -> NSObject? {
        findAccessibilityElement(in: windows) { element in
            let identifier = (element as? UIAccessibilityIdentification)?.accessibilityIdentifier
            return identifier == "chat-return-to-newest"
                || element.accessibilityLabel == "Return to newest message"
        }
    }

    private static func findAgentRow(in windows: [UIWindow]) -> NSObject? {
        findAccessibilityElement(in: windows) { element in
            element.accessibilityLabel?.contains("scroll-expander") == true
        }
    }

    private static func findAccessibilityElement(
        in windows: [UIWindow], matching matches: (NSObject) -> Bool
    ) -> NSObject? {
        func find(in elements: [Any]) -> NSObject? {
            for case let element as NSObject in elements {
                if matches(element) { return element }
                if let children = element.accessibilityElements, let found = find(in: children) {
                    return found
                }
            }
            return nil
        }
        for window in windows {
            for view in descendants(window) {
                if matches(view) { return view }
                if let elements = view.accessibilityElements, let found = find(in: elements) {
                    return found
                }
            }
        }
        return nil
    }

    private static func descendants(_ view: UIView) -> [UIView] {
        [view] + view.subviews.flatMap(descendants)
    }
}

/// Opens the software keyboard in the long-message scene, then waits for the
/// host to request a send. The host captures before and after screenshots.
/// Add --capture-composer-probe for the automated marked-text regression report.
@MainActor
enum ChatKeyboardSendProbe {
    static var sendFromComposer: (@MainActor () -> Void)?

    static func run(chat: CoordinatorChatViewModel) async {
        try? await Task.sleep(for: .seconds(3))
        let windows = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.flatMap(\.windows)
        let inputs = windows.flatMap(descendants).compactMap { view -> UIResponder? in
            if let field = view as? UITextField { return field }
            if let textView = view as? UITextView, textView.isEditable { return textView }
            return nil
        }
        let input = inputs.first
        input?.becomeFirstResponder()
        try? await Task.sleep(for: .seconds(2))

        if ProcessInfo.processInfo.arguments.contains("--capture-composer-probe") {
            await verifyComposer(chat: chat, input: input)
            return
        }

        let ready: [String: Any] = [
            "inputFound": input != nil,
            "keyboardVisible": input?.isFirstResponder == true,
            "draft": chat.draft,
        ]
        write(ready, name: "chat-keyboard-send-ready.json")

        let trigger = URL.documentsDirectory.appending(path: "chat-keyboard-send-trigger")
        let deadline = ContinuousClock.now + .seconds(180)
        while !FileManager.default.fileExists(atPath: trigger.path), ContinuousClock.now < deadline {
            try? await Task.sleep(for: .milliseconds(100))
        }
        guard FileManager.default.fileExists(atPath: trigger.path) else { return }

        let scroll = windows.flatMap(descendants).compactMap { $0 as? UIScrollView }
            .max(by: { $0.contentSize.height < $1.contentSize.height })
        let beforeOffset = scroll?.contentOffset.y ?? 0
        let beforeHeight = scroll?.contentSize.height ?? 0
        let delivery = chat.send()
        await delivery?.value
        try? await Task.sleep(for: .seconds(1))
        let report: [String: Any] = [
            "inputFound": input != nil,
            "keyboardVisible": input?.isFirstResponder == true,
            "beforeOffset": beforeOffset,
            "beforeHeight": beforeHeight,
            "afterOffset": scroll?.contentOffset.y ?? 0,
            "afterHeight": scroll?.contentSize.height ?? 0,
            "pendingCount": chat.pendingMessages.count,
            "rowCount": chat.rows.count,
            "containsSentMessage": chat.rows.contains { row in
                if case .message(let message) = row.content {
                    return message.text.contains("Continue from the long brief")
                }
                return false
            },
            "containsReply": chat.rows.contains { row in
                if case .message(let message) = row.content {
                    return message.text.hasPrefix("Received:")
                }
                return false
            },
        ]
        write(report, name: "chat-keyboard-send-report.json")
    }

    private static func write(_ value: [String: Any], name: String) {
        if let data = try? JSONSerialization.data(withJSONObject: value, options: [.prettyPrinted, .sortedKeys]) {
            try? data.write(to: URL.documentsDirectory.appending(path: name))
        }
    }

    /// Drives the real editor with an unfinished keyboard composition, then
    /// invokes the Send button's action. Failures remain visible in the report.
    private static func verifyComposer(
        chat: CoordinatorChatViewModel, input: UIResponder?
    ) async {
        guard let view = input as? UITextView else {
            write(["passed": false, "error": "editable UITextView missing"], name: "composer-probe.json")
            return
        }
        view.selectedRange = NSRange(location: 0, length: view.text.utf16.count)
        view.insertText("Use ")
        view.setMarkedText("jj", selectedRange: NSRange(location: 2, length: 0))
        let hadMarkedText = view.markedTextRange != nil
        try? await Task.sleep(for: .milliseconds(100))
        let activated = sendFromComposer != nil
        sendFromComposer?()
        let clearedSynchronously = view.text.isEmpty && chat.draft.isEmpty && view.markedTextRange == nil
        // This edit arrives before SwiftUI renders the cleared draft.
        view.insertText("Next message")
        try? await Task.sleep(for: .milliseconds(300))
        let keptNextEdit = chat.draft == "Next message" && view.text == chat.draft
        chat.prefillDraft("Returned message")
        try? await Task.sleep(for: .milliseconds(100))
        let restored = view.text == "Next message\nReturned message"
        chat.select(.main)
        try? await Task.sleep(for: .milliseconds(100))
        let mainEmpty = view.text.isEmpty
        view.insertText("Main draft")
        chat.select(.mobile)
        try? await Task.sleep(for: .milliseconds(100))
        let keptMobile = view.text == "Next message\nReturned message"
        chat.select(.main)
        try? await Task.sleep(for: .milliseconds(100))
        let keptMain = view.text == "Main draft"
        let results = [
            "hadMarkedText": hadMarkedText, "sendActivated": activated,
            "clearedSynchronously": clearedSynchronously, "keptNextEdit": keptNextEdit,
            "restoredText": restored, "mainStartedEmpty": mainEmpty,
            "keptMobileDraft": keptMobile, "keptMainDraft": keptMain,
            "keptFocus": view.isFirstResponder,
        ]
        write(results.merging(["passed": results.values.allSatisfy { $0 }]) { _, new in new },
              name: "composer-probe.json")
    }

    private static func descendants(_ view: UIView) -> [UIView] {
        [view] + view.subviews.flatMap(descendants)
    }
}

/// Opt-in Simulator probe for task links in the chat timeline. It invokes the
/// `openURL` action as the hosted timeline content sees it, inside
/// `ChatStableScrollView`'s `UIHostingController`, and succeeds only if the
/// detail sheet for the requested task appears.
/// Run with --capture-scene tabs-chat --capture-task-link-probe.
@MainActor
enum ChatTaskLinkProbe {
    /// The `slug/T<n>` of the last detail sheet presented from a chat link.
    static var presentedTask: String?

    static func run(openURL: OpenURLAction, url: URL) async {
        presentedTask = nil
        var resultName = "unknown"
        openURL(url) { accepted in
            resultName = accepted ? "handled" : "systemAction"
        }
        try? await Task.sleep(for: .seconds(2))
        let requested = ChatTaskDestination.taskReference(from: url)
        let report: [String: Any] = [
            "url": url.absoluteString,
            "openURLCallbackResult": resultName,
            "presentedTask": presentedTask ?? "",
            "requestedTaskSheetPresented": requested != nil && presentedTask == requested,
        ]
        if let data = try? JSONSerialization.data(withJSONObject: report, options: [.prettyPrinted, .sortedKeys]) {
            try? data.write(to: URL.documentsDirectory.appending(path: "chat-task-link-probe.json"))
        }
    }
}

/// Reads `openURL` from wherever it is applied, so the probe sees the action
/// that links rendered at that point receive, not an enclosing view's.
struct ChatTaskLinkProbeModifier: ViewModifier {
    @Environment(\.openURL) private var openURL

    func body(content: Content) -> some View {
        content.task {
            guard ProcessInfo.processInfo.arguments.contains("--capture-task-link-probe") else { return }
            try? await Task.sleep(for: .seconds(2))
            await ChatTaskLinkProbe.run(
                openURL: openURL, url: URL(string: "boss-work-item://reveal/mono/T" + "1609")!)
        }
    }
}
#endif
