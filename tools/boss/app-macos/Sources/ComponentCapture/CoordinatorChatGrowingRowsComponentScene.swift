import AppKit
import SwiftUI

/// A long, working coordinator session whose newest rows grow after they are
/// first laid out: replies stream in, finish, and are followed by tool calls
/// and sent messages, the way a busy session delivers them.
@MainActor
enum CoordinatorChatGrowingRowsComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-chat-growing-rows",
        summary: "Working session with long markdown replies arriving at the tail",
        defaultSize: CGSize(width: 460, height: 640),
        states: ["history", "streaming", "failure", "grown-tail", "grown-scrollback", "restored-row"],
        prepareCapture: { host, context in
            guard context.state == "streaming" || context.state == "restored-row" || context.state?.hasPrefix("grown-") == true else { return }
            guard let driver = GrowingRowsDriver.find(in: host), let model = driver.model else {
                throw NSError(domain: "CoordinatorChatGrowingRows", code: 1,
                              userInfo: [NSLocalizedDescriptionKey: "Streaming fixture is not mounted"])
            }
            if context.state == "restored-row" {
                model.pendingScrollJump = .entry(id: "gen:fixture-gen-1:row-20", alignTop: true)
                for _ in 0..<40 { RunLoop.current.run(until: Date().addingTimeInterval(0.02)) }
                return
            }
            if context.state?.hasPrefix("grown-") == true {
                CoordinatorChatGrowingRowsFixture.growTail(model)
                for _ in 0..<25 { RunLoop.current.run(until: Date().addingTimeInterval(0.02)) }
                if context.state == "grown-scrollback",
                   let scroll = CoordinatorChatFollowFixture.findScroll(in: host) {
                    for _ in 0..<10 {
                        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 200)
                        for _ in 0..<15 { RunLoop.current.run(until: Date().addingTimeInterval(0.02)) }
                    }
                }
                return
            }
            // Match the regression test: grow the real rows without forcing
            // every view dirty between deltas, which hides stale lazy heights.
            for step in CoordinatorChatGrowingRowsFixture.liveSteps(turns: 3) {
                context.noteProgress(step.label)
                step.apply(model)
                if step.isDelta {
                    RunLoop.current.run(until: Date().addingTimeInterval(0.03))
                } else {
                    for _ in 0..<10 {
                        RunLoop.current.run(until: Date().addingTimeInterval(0.02))
                        host.layoutSubtreeIfNeeded()
                    }
                }
                if step.label == "turn 2 delta 2" {
                    for (id, frame) in driver.probe?.rowFrames.sorted(by: { $0.key < $1.key }) ?? []
                        where id.contains("live-reply-1") || id.contains("streaming-") {
                        print("Growing rows capture: \(id) \(frame)")
                    }
                    break
                }
            }
        }
    ) { context in
        let model = CoordinatorChatGrowingRowsFixture.model(
            historyItems: context.state == "failure" ? 4 : (context.state?.hasPrefix("grown-") == true ? 40 : 120),
            failureReason: context.state == "failure" ? "Coordinator connection interrupted" : nil
        )
        let probe = CoordinatorChatRenderProbe()
        guard context.state == "streaming" || context.state == "restored-row" || context.state?.hasPrefix("grown-") == true else {
            return AnyView(HostedCoordinatorChatPanel(model: model))
        }
        return AnyView(
            HostedCoordinatorChatPanel(model: model)
                .environment(\.coordinatorChatRenderProbe, probe)
                .background(GrowingRowsDriver(model: model, probe: probe))
        )
    }


}

/// Fixture shared by the component scene and the row-layout regression test.
@MainActor
enum CoordinatorChatGrowingRowsFixture {
    static let generation = "fixture-gen-1"

    static func growTail(_ model: CoordinatorChatModel) {
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
            CoordinatorChatItem(id: "row-39", seq: 40, updatedSeq: 41, tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(role: .coordinator,
                    text: CoordinatorChatGrowingRowsFixture.reply(39, sections: 5),
                    clientMessageId: nil, messageId: nil, sender: nil))))))
    }

    /// A model loaded with `historyItems` completed rows, ready to send.
    static func model(historyItems: Int = 120, failureReason: String? = nil) -> CoordinatorChatModel {
        let model = CoordinatorChatModel(publishInterval: .zero)
        model.appSessionRegistered()
        model.loadFixture(items: sessionItems(count: historyItems), failureReason: failureReason)
        model.sendMessage = { _, clientMessageId, _, _ in "request-\(clientMessageId)" }
        return model
    }

    /// One update to the live session, named for failure messages.
    struct Step {
        let label: String
        /// A streamed chunk of a reply. Chunks arrive faster than the panel
        /// settles; whole items arrive with time to settle in between.
        var isDelta = false
        let apply: @MainActor (CoordinatorChatModel) -> Void
    }

    /// Live turns, each streamed in 700-byte deltas, then finished, followed
    /// by a tool call and an operator message that stays pending. Every other
    /// reply is long enough to be kept mounted.
    static func liveSteps(turns: Int = 4) -> [Step] {
        var steps: [Step] = []
        var seq: UInt64 = 2_000
        func nextSeq() -> UInt64 {
            seq += 1
            return seq
        }
        for turn in 0..<turns {
            let itemId = "live-reply-\(turn)"
            let full = reply(200 + turn, sections: turn % 2 == 0 ? 9 : 3)
            let bytes = Array(full.utf8)
            var offset = 0
            var chunk = 0
            while offset < bytes.count {
                let end = min(bytes.count, offset + 700)
                let delta = CoordinatorChatMessageDelta(
                    itemId: itemId, seq: nextSeq(), offset: offset,
                    text: String(decoding: bytes[offset..<end], as: UTF8.self)
                )
                chunk += 1
                steps.append(Step(label: "turn \(turn) delta \(chunk)", isDelta: true) {
                    $0.apply(CoordinatorChatTopicEvent(generation: generation, update: .delta(delta)))
                })
                offset = end
            }
            let finished = CoordinatorChatItem(
                id: itemId, seq: nextSeq(), updatedSeq: seq, tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator, text: full, clientMessageId: nil, messageId: nil, sender: nil
                ))
            )
            steps.append(Step(label: "turn \(turn) finished") {
                $0.apply(CoordinatorChatTopicEvent(generation: generation, update: .item(finished)))
            })
            let tool = toolCall(id: "live-tool-\(turn)", seq: nextSeq())
            steps.append(Step(label: "turn \(turn) tool call") {
                $0.apply(CoordinatorChatTopicEvent(generation: generation, update: .item(tool)))
            })
            steps.append(Step(label: "turn \(turn) sent") {
                _ = $0.send(text: "Operator follow-up \(turn): keep going with the chores.")
            })
        }
        return steps
    }

    static func sessionItems(count: Int) -> [CoordinatorChatItem] {
        (0..<count).map { index in
            let seq = UInt64(index + 1)
            switch index % 4 {
            case 0:
                return message(id: "row-\(index)", seq: seq, role: .operator,
                               text: "Row \(index): let's do all the chores.")
            case 1:
                return toolCall(id: "row-\(index)", seq: seq)
            default:
                return message(id: "row-\(index)", seq: seq, role: .coordinator,
                               text: reply(index, sections: index % 30 == 14 ? 9 : 3))
            }
        }
    }

    /// Bold section headers over numbered lists with nested bullets, inline
    /// code and a table: the shapes that take several layout passes to reach
    /// their final height.
    static func reply(_ index: Int, sections: Int) -> String {
        (1...sections).map { section in
            "**Row \(index) section \(section): what's been seen**\n\n"
                + "1. The `workspace` decay shows in long sessions.\n"
                + "   - Nested detail with `inline code` and more words to wrap the line across the panel width.\n"
                + "   - Another nested detail that also wraps across the narrow coordinator chat panel.\n"
                + "2. Problems that follow from it, described at length so the paragraph wraps.\n"
                + "3. Proposed chores, all against Boss.\n\n"
                + "| Chore | Owner | Status |\n| --- | --- | --- |\n| Fix decay \(section) | Boss | Open |\n\n"
        }.joined()
    }

    private static func message(
        id: String, seq: UInt64, role: CoordinatorChatMessageRole, text: String
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id, seq: seq, updatedSeq: seq, tsMs: 0,
            kind: .message(CoordinatorChatMessageItem(
                role: role, text: text, clientMessageId: nil, messageId: nil, sender: nil
            ))
        )
    }

    private static func toolCall(id: String, seq: UInt64) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id, seq: seq, updatedSeq: seq, tsMs: 0,
            kind: .toolCall(CoordinatorChatToolCallItem(
                toolCallId: id, blockedByAutoMode: false, status: .completed,
                title: "boss handoff show \(id)", toolKind: .execute, input: "boss handoff show",
                nonExecutionKind: nil, output: "done", parentToolCallId: nil, toolName: "Bash"
            ))
        )
    }
}

/// Keeps the fixture model reachable from the harness's post-layout hook.
private struct GrowingRowsDriver: NSViewRepresentable {
    let model: CoordinatorChatModel
    let probe: CoordinatorChatRenderProbe

    final class Marker: NSView {
        var model: CoordinatorChatModel?
        var probe: CoordinatorChatRenderProbe?
    }

    func makeNSView(context: Context) -> Marker {
        let view = Marker()
        view.model = model
        view.probe = probe
        return view
    }

    func updateNSView(_ nsView: Marker, context: Context) {}

    static func find(in view: NSView) -> Marker? {
        if let marker = view as? Marker { return marker }
        return view.subviews.lazy.compactMap { find(in: $0) }.first
    }
}
