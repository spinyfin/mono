import AppKit
import SwiftUI

/// Renders the real `CoordinatorChatPanel` with a session-start brief and a
/// sibling handoff update between ordinary conversation messages, covering the
/// default collapsed view, an opened automatic message, and a short inline
/// engine notice.
@MainActor
enum CoordinatorChatAutomaticMessagesComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-chat-automatic-messages",
        summary: "Coordinator chat session brief and handoff update between ordinary messages",
        defaultSize: CGSize(width: 480, height: 680),
        states: ["collapsed", "opened", "short-notice", "peer-collapsed", "peer-opened", "background-collapsed", "background-opened"],
        prepareCapture: { host, context in
            guard let driver = AutomaticMessagesDriver.find(in: host),
                  let probe = driver.probe
            else { return }
            settle(host)
            if context.state == "opened",
               let scroll = findTranscriptScroll(in: host),
               let document = scroll.documentView,
               let frame = probe.rowFrames["gen:fixture-gen-1:handoff-update"]
            {
                let maxOffset = max(0, document.frame.height + scroll.contentInsets.bottom - scroll.contentView.bounds.height)
                let targetY = min(maxOffset, max(0, frame.minY - 12))
                scroll.contentView.scroll(to: NSPoint(x: 0, y: targetY))
                scroll.reflectScrolledClipView(scroll.contentView)
                settle(host)
            }
            host.displayIfNeeded()
        }
    ) { context in
        let state = context.state ?? "collapsed"
        let model = makeModel(state: state)
        let probe = CoordinatorChatRenderProbe()
        return AnyView(
            HostedCoordinatorChatPanel(model: model)
                .environment(\.coordinatorChatRenderProbe, probe)
                .background(AutomaticMessagesDriver(model: model, probe: probe))
        )
    }

    static let sessionBriefText: String = {
        let header = """
        [Boss coordinator session start: automatic handoff brief from the engine]

        You are a fresh coordinator session; the engine rotated the previous coordinator session because its context size passed the rotation threshold. Everything the operator told the previous session is gone from your context. What follows is the engine's report on the session handoff.

        HANDOFF PRESENT: written by the session that just ended, 3 minutes ago. Facts in it are current as of that time, not now.
        --- handoff begins ---
        ## World state
        - Remote Bazel execution pool is healthy across all Darwin and Linux workers.
        - Merge queue is active on `main`; two PRs are awaiting CI verification.

        ## Decisions
        - Keep automatic engine briefs and handoff updates compact in the coordinator chat transcript so ordinary conversation stays readable.
        - Preserve full selectable Markdown text when an automatic message is opened.
        --- handoff ends ---

        """
        let guidance = (1...68).map { index in
            """
            ## Product coordinator guidance \(index)

            - Keep changes focused and verify behaviour with deterministic regression tests.
            - Report concrete observed evidence in every pull request description.
            - Preserve existing user and coordinator message presentation rules.

            """
        }.joined()
        return header + guidance
    }()

    static let handoffUpdateText: String = {
        let sections = (1...14).map { index in
            """
            ### Open work thread \(index)
            - Confirm transcript scroll stability across streaming replies, resizes, thread badge updates, and small scroll gestures.
            - Ensure collapsed automatic messages retain their open or closed state across transcript refreshes and row recycling.

            """
        }.joined()
        return """
        [Boss handoff update write_id=hw_9f2a1c from=main]
        Another coordinator instance (main) updated `coordinator.handoff` (2 minutes ago). Treat this as the current operator-stated handoff and pass `--expected-write-id hw_9f2a1c` on your next `boss handoff write`:
        --- handoff begins ---
        ## Current session handoff

        \(sections)--- handoff ends ---
        """
    }()

    static let shortEngineNoticeText =
        "Your coordinator instructions changed since this session started. Re-read CLAUDE.md now and follow the updated instructions."

    private static func makeModel(state: String) -> CoordinatorChatModel {
        let model = CoordinatorChatModel(publishInterval: .zero)
        model.appSessionRegistered()
        if state == "short-notice" {
            model.loadFixture(items: [
                message("op-1", seq: 1, role: .operator, text: "Did the new workspace rules take effect?"),
                message("eng-short", seq: 2, role: .engine, text: shortEngineNoticeText),
                message("coord-1", seq: 3, role: .coordinator, text: "Re-read the updated instructions — everything is active for this session."),
            ])
            return model
        }
        if state.hasPrefix("peer-") || state.hasPrefix("background-") {
            let content = "## Verification report\n\n" + String(repeating: "Checked transcript layout and preserved reading position.\n", count: 28)
            let item: CoordinatorChatItem
            if state.hasPrefix("peer-") {
                item = message("report", seq: 2, role: .peer, text: content)
            } else {
                let detail = try! JSONSerialization.data(withJSONObject: ["name": "Verification", "body": content])
                item = CoordinatorChatItem(id: "report", seq: 2, updatedSeq: 2, tsMs: 2000,
                    kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(agentInitiated: true, error: nil,
                        origin: .taskNotification, stopReason: nil, originDetail: String(data: detail, encoding: .utf8))))
            }
            model.loadFixture(items: [
                message("op-1", seq: 1, role: .operator, text: "Show the verification report."),
                item,
                message("coord-1", seq: 3, role: .coordinator, text: "The verification report is available."),
            ])
            if state.hasSuffix("opened") { model.setMessageExpanded("gen:fixture-gen-1:report", true) }
            return model
        }
        model.loadFixture(items: [
            message("op-1", seq: 1, role: .operator, text: "What changed since the last session?"),
            message("session-brief", seq: 2, role: .engine, text: sessionBriefText),
            message("coord-1", seq: 3, role: .coordinator, text: "The saved handoff is loaded and product guidance is current. Two PRs are in the merge queue."),
            message("handoff-update", seq: 4, role: .engine, text: handoffUpdateText),
            message("op-2", seq: 5, role: .operator, text: "Great — keep the handoff notes current while watching CI."),
            message("coord-2", seq: 6, role: .coordinator, text: "Will do. Monitoring the merge queue and keeping the handoff updated."),
        ])
        if state == "opened" {
            model.setMessageExpanded("gen:fixture-gen-1:handoff-update", true)
        }
        return model
    }

    private static func message(
        _ id: String,
        seq: UInt64,
        role: CoordinatorChatMessageRole,
        text: String
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id,
            seq: seq,
            updatedSeq: seq,
            tsMs: 1_700_000_000_000 + seq * 1_000,
            kind: .message(CoordinatorChatMessageItem(
                role: role,
                text: text,
                clientMessageId: nil,
                messageId: nil,
                sender: nil
            ))
        )
    }

    private static func findTranscriptScroll(in root: NSView) -> NSScrollView? {
        func allScrolls(_ view: NSView) -> [NSScrollView] {
            ((view as? NSScrollView).map { [$0] } ?? []) + view.subviews.flatMap(allScrolls)
        }
        return allScrolls(root).max {
            ($0.documentView?.frame.height ?? 0) < ($1.documentView?.frame.height ?? 0)
        }
    }

    private static func settle(_ host: NSView) {
        for _ in 0..<15 {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
    }
}

private struct AutomaticMessagesDriver: NSViewRepresentable {
    let model: CoordinatorChatModel
    let probe: CoordinatorChatRenderProbe

    final class Marker: NSView {
        var model: CoordinatorChatModel?
        var probe: CoordinatorChatRenderProbe?
    }

    func makeNSView(context: Context) -> Marker {
        let marker = Marker()
        marker.model = model
        marker.probe = probe
        return marker
    }

    func updateNSView(_ nsView: Marker, context: Context) {}

    static func find(in view: NSView) -> Marker? {
        if let marker = view as? Marker { return marker }
        return view.subviews.lazy.compactMap { find(in: $0) }.first
    }
}
