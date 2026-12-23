import SwiftUI
import XCTest
@testable import Boss

/// Several busy worker panes on screen at once: what a live update and a
/// keystroke cost the main thread. Timings are printed, not asserted; what is
/// asserted is how much of the transcript gets re-evaluated, which does not
/// depend on the machine.
@MainActor
final class WorkerConversationPerformanceTests: XCTestCase {
    private static let paneCount = 6
    private static let historyCount = 200
    private static let rounds = 20

    func testSeveralBusyPanesReevaluateOnlyWhatChanged() {
        measurePanes(count: 1)
        measurePanes(count: Self.paneCount)
    }

    private func measurePanes(count paneCount: Int) {
        // Test files land in different shards, so this one carries its own
        // one-line stand-in for the engine.
        let store = WorkerConversationStore()
        store.transport = WorkerConversationTransport(requestPage: { runId, _ in "page-\(runId)" })
        let runIds = (0..<paneCount).map { "run-\($0)" }
        for runId in runIds {
            let model = store.model(runId: runId)
            model.load()
            model.receivePage(history(runId), requestId: "page-\(runId)")
        }
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: PaneGrid(store: store, runIds: runIds)
            .environment(\.coordinatorChatRenderProbe, probe))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1500, height: 900),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)

        var seq = UInt64(Self.historyCount)
        probe.messageEvaluations = 0
        let updates = (0..<Self.rounds).map { _ in
            seq += 1
            return measure(host) {
                for runId in runIds {
                    store.model(runId: runId).receiveUpdate(WorkerConversationSnapshot(
                        items: [self.item(runId, seq: seq)]
                    ))
                }
            }
        }
        settle(host)
        let evaluationsForUpdates = probe.messageEvaluations

        probe.messageEvaluations = 0
        let typed = store.model(runId: runIds[0])
        let keystrokes = (0..<Self.rounds).map { _ in
            measure(host) { typed.draft += "a" }
        }
        let evaluationsForTyping = probe.messageEvaluations

        let transcript = scrollViews(in: host).max { overflow($0) < overflow($1) }
        XCTAssertGreaterThan(transcript.map(overflow) ?? 0, 0, "expected a scrollable transcript")
        let scrolls = (1...Self.rounds).map { step in
            measure(host) {
                guard let transcript else { return }
                let clip = transcript.contentView
                clip.scroll(to: NSPoint(x: 0, y: max(0, overflow(transcript) - CGFloat(step) * 40)))
                transcript.reflectScrolledClipView(clip)
            }
        }

        let label = "WORKER_CONVERSATION_PERF panes=\(paneCount) history=\(Self.historyCount)"
        print("""
        \(label) push_to_every_pane_ms \(summary(updates))
        \(label) keystroke_ms \(summary(keystrokes))
        \(label) scroll_step_ms \(summary(scrolls))
        \(label) message_rows_evaluated updates=\(evaluationsForUpdates) typing=\(evaluationsForTyping)
        """)
        XCTAssertEqual(evaluationsForTyping, 0, "typing must not re-render transcript rows")
        // Every other appended item is a message; allow each a few passes, far
        // below the hundred rows per pane a full re-render would cost.
        XCTAssertLessThan(evaluationsForUpdates, Self.rounds * paneCount * 4)
    }

    private func scrollViews(in view: NSView) -> [NSScrollView] {
        (view as? NSScrollView).map { [$0] } ?? view.subviews.flatMap(scrollViews)
    }

    private func overflow(_ scroll: NSScrollView) -> CGFloat {
        (scroll.documentView?.frame.height ?? 0) - scroll.contentView.bounds.height
    }

    private func history(_ runId: String) -> WorkerConversationSnapshot {
        WorkerConversationSnapshot(
            items: (1...Self.historyCount).map { item(runId, seq: UInt64($0)) },
            runStatus: "running"
        )
    }

    private func item(_ runId: String, seq: UInt64) -> CoordinatorChatItem {
        let kind: CoordinatorChatItemKind = seq.isMultiple(of: 2)
            ? .message(CoordinatorChatMessageItem(
                role: .coordinator,
                text: "Step \(seq): checked **the parser** and `lib.rs`; the next test run decides it.",
                clientMessageId: nil, messageId: nil, sender: nil
            ))
            : .toolCall(CoordinatorChatToolCallItem(
                toolCallId: "call-\(seq)", blockedByAutoMode: false, status: .completed,
                title: "bazel test //tools/example:test_\(seq)", toolKind: .execute,
                input: nil, nonExecutionKind: nil, output: "PASSED", parentToolCallId: nil, toolName: "bash"
            ))
        return CoordinatorChatItem(id: "\(runId)-\(seq)", seq: seq, updatedSeq: seq, tsMs: 0, kind: kind)
    }

    private func measure(_ host: NSView, _ change: () -> Void) -> Double {
        let start = ContinuousClock.now
        change()
        RunLoop.main.run(until: Date())
        host.layoutSubtreeIfNeeded()
        host.displayIfNeeded()
        let elapsed = start.duration(to: .now).components
        return Double(elapsed.seconds) * 1000 + Double(elapsed.attoseconds) / 1e15
    }

    private func settle(_ host: NSView) {
        for _ in 0..<20 {
            host.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        }
    }

    private func summary(_ samples: [Double]) -> String {
        let sorted = samples.sorted()
        return String(
            format: "median=%.1f p95=%.1f max=%.1f",
            sorted[sorted.count / 2], sorted[sorted.count * 95 / 100], sorted[sorted.count - 1]
        )
    }

    private struct PaneGrid: View {
        let store: WorkerConversationStore
        let runIds: [String]
        private let live = WorkerSlotLiveSlice(WorkerLiveState(
            slotId: 1, runId: "run-0", model: "claude-opus-5-6", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
            liveStatus: "Running tests", liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
            conversationFeed: true
        ))

        var body: some View {
            Grid(horizontalSpacing: 4, verticalSpacing: 4) {
                ForEach(Array(stride(from: 0, to: runIds.count, by: 3)), id: \.self) { first in
                    GridRow {
                        ForEach(runIds[first..<min(first + 3, runIds.count)], id: \.self) { runId in
                            WorkerConversationPane(store: store, runId: runId, live: live)
                        }
                    }
                }
            }
        }
    }
}
