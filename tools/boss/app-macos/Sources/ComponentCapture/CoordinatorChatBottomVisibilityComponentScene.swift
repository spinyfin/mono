import AppKit
import SwiftUI

@MainActor
enum CoordinatorChatBottomVisibilityComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-chat-bottom-visibility",
        summary: "Latest-content visibility after scrolling, streaming and resizing",
        defaultSize: CGSize(width: 520, height: 680),
        states: ["idle-at-bottom", "scrolled-up", "streaming", "streaming-up", "after-return", "resized", "single"],
        prepareCapture: { host, context in
            guard let driver = BottomVisibilityDriver.find(in: host), let fixture = driver.fixture else {
                throw NSError(domain: "BottomVisibilityCapture", code: 1)
            }
            let state = context.state ?? "idle-at-bottom"
            if state == "single" { return }
            if state == "streaming" {
                startReply(fixture.model)
            } else {
                // A small native scroll releases follow intent while the
                // last reply and divider remain visible. Larger movements read history.
                let pixels: CGFloat = state == "idle-at-bottom" ? 8 : (state == "resized" ? 80 : 300)
                try scrollTranscript(in: host, pixels: pixels)
                settle(host)
                if state == "streaming-up" { startReply(fixture.model) }
                if state == "after-return" {
                    try scrollTranscript(in: host, pixels: -100_000)
                }
                if state == "resized" { fixture.model.draft = "" }
            }
            settle(host)
            host.displayIfNeeded()
            if let scroll = CoordinatorChatFollowFixture.findScroll(in: host) {
                let gap = (scroll.documentView?.frame.height ?? 0) - scroll.documentVisibleRect.maxY
                let readsHistory = state == "scrolled-up" || state == "streaming-up"
                guard readsHistory ? gap > 20 : gap <= 20 else {
                    throw NSError(domain: "BottomVisibilityCapture", code: 2,
                        userInfo: [NSLocalizedDescriptionKey: "\(state) did not reach its intended position: gap=\(gap)"])
                }
                print("Bottom visibility capture \(state): offset=\(scroll.documentVisibleRect.minY) gap=\(gap)")
            }
        }
    ) { context in
        let fixture = CoordinatorChatFollowFixture(historyCount: context.state == "single" ? 1 : 12)
        fixture.model.draft = context.state == "resized" ? String(repeating: "Draft line\n", count: 15) : ""
        fixture.model.reconcilesBottomVisibility = !context.arguments.contains("--legacy-bottom-visibility")
        if context.state != "single" {
            fixture.stream()
            fixture.finish()
        }
        return AnyView(CoordinatorChatPanel(model: fixture.model)
            .background(BottomVisibilityDriver(fixture: fixture)))
    }

    /// Drive the native scrollbar path in a never-presented window, where
    /// synthetic wheel events do not reliably receive SwiftUI phase callbacks.
    /// All geometry and follow decisions still come from the real panel.
    private static func scrollTranscript(in host: NSView, pixels: CGFloat) throws {
        guard let scroll = CoordinatorChatFollowFixture.findScroll(in: host), let document = scroll.documentView else {
            throw NSError(domain: "BottomVisibilityCapture", code: 3)
        }
        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: scroll)
        let bottom = max(0, document.frame.height + scroll.contentInsets.bottom - scroll.contentView.bounds.height)
        let origin = scroll.contentView.bounds.origin
        scroll.contentView.scroll(to: NSPoint(x: origin.x, y: min(bottom, max(0, origin.y - pixels))))
        scroll.reflectScrolledClipView(scroll.contentView)
        NotificationCenter.default.post(name: NSScrollView.didLiveScrollNotification, object: scroll)
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: scroll)
    }

    private static func startReply(_ model: CoordinatorChatModel) {
        let state = model.connectionState
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .state(
            CoordinatorChatConnectionState(
                authState: state.authState, cancelRequested: false, lastSeq: state.lastSeq, phase: .working,
                supportsAsyncTasks: true, supportsBackgroundSubagents: true,
                agentName: state.agentName, agentVersion: state.agentVersion, mode: state.mode,
                model: state.model, sessionId: state.sessionId, usage: nil
            )
        )))
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
            CoordinatorChatMessageDelta(itemId: "next-reply", seq: 500, offset: 0,
                text: "A new reply is streaming.\n\n" + String(repeating: "Checking the next part of the project.\n\n", count: 4))
        )))
    }

    static func settle(_ host: NSView) {
        for _ in 0..<15 {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
    }
}

private struct BottomVisibilityDriver: NSViewRepresentable {
    let fixture: CoordinatorChatFollowFixture

    final class Marker: NSView {
        var fixture: CoordinatorChatFollowFixture?
    }

    func makeNSView(context: Context) -> Marker {
        let marker = Marker()
        marker.fixture = fixture
        return marker
    }

    func updateNSView(_ view: Marker, context: Context) {}

    static func find(in view: NSView) -> Marker? {
        if let marker = view as? Marker { return marker }
        return view.subviews.lazy.compactMap { find(in: $0) }.first
    }
}
