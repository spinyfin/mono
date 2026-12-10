import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatBackgroundAgentsTests: XCTestCase {
    private let nowMs: UInt64 = 1_800_000_000_000
    private var now: Date { Date(timeIntervalSince1970: Double(nowMs) / 1_000) }

    private func agentItem(
        _ id: String,
        name: String? = nil,
        status: CoordinatorChatAgentStatus,
        mode: CoordinatorChatAgentLaunchMode = .background,
        startedAgoSec: UInt64,
        endedAgoSec: UInt64? = nil,
        durationMs: UInt64? = nil,
        activity: String? = nil,
        seq: UInt64 = 1
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: "item-\(id)", seq: seq, updatedSeq: seq, tsMs: nowMs - startedAgoSec * 1_000,
            kind: .agent(CoordinatorChatAgentItem(
                sessionId: id, name: name ?? "Agent \(id)", status: status, parentSessionId: nil,
                endedTsMs: endedAgoSec.map { nowMs - $0 * 1_000 }, latestActivity: activity,
                launchMode: mode, durationMs: durationMs
            ))
        )
    }

    private func toolItem(_ id: String, owner: String, title: String, seq: UInt64) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: "tool-\(id)", seq: seq, updatedSeq: seq, tsMs: nowMs,
            kind: .toolCall(CoordinatorChatToolCallItem(
                toolCallId: id, blockedByAutoMode: false, status: .inProgress, title: title,
                toolKind: .execute, input: nil, nonExecutionKind: nil, output: nil,
                parentToolCallId: nil, toolName: "Bash", agentSessionId: owner
            ))
        )
    }

    // MARK: - View model

    func testRunningAgentsAreListedOldestFirstWithTimingAndActivity() {
        let snapshot = CoordinatorChatBackgroundAgentsSnapshot.make(items: [
            agentItem("newer", name: "Review pull requests", status: .running, startedAgoSec: 30, activity: "Read diff"),
            agentItem("older", name: "Check build", status: .running, startedAgoSec: 185, seq: 2),
            toolItem("t1", owner: "older", title: "bazel test", seq: 3),
        ], nowMs: nowMs)

        XCTAssertEqual(snapshot.running.map(\.id), ["older", "newer"])
        XCTAssertTrue(snapshot.recent.isEmpty)
        XCTAssertFalse(snapshot.isEmpty)
        let older = snapshot.running[0]
        XCTAssertEqual(older.name, "Check build")
        XCTAssertEqual(older.elapsedSeconds(now: now), 185)
        XCTAssertEqual(older.durationLabel(now: now), "3m 5s elapsed")
        XCTAssertEqual(older.startedAt, Date(timeIntervalSince1970: Double(nowMs - 185_000) / 1_000))
        // No reported activity: fall back to the agent's latest tool call.
        XCTAssertEqual(older.latestActivity, "bazel test · \(CoordinatorChatToolStatus.inProgress.displayLabel)")
        XCTAssertEqual(snapshot.running[1].latestActivity, "Read diff")
    }

    func testRecentlyFinishedAgentsAreListedSeparatelyAndOldOnesDropOut() {
        let snapshot = CoordinatorChatBackgroundAgentsSnapshot.make(items: [
            agentItem("done", status: .completed, startedAgoSec: 600, endedAgoSec: 60, durationMs: 12_345),
            agentItem("failed", status: .failed, startedAgoSec: 900, endedAgoSec: 300, seq: 2),
            agentItem("stopped", status: .stopped, startedAgoSec: 1_000, endedAgoSec: 120, seq: 3),
            agentItem("stale", status: .completed, startedAgoSec: 4_000, endedAgoSec: 1_801, seq: 4),
            agentItem("no-end-time", status: .completed, startedAgoSec: 100, seq: 5),
            agentItem("running", status: .running, startedAgoSec: 10, seq: 6),
        ], nowMs: nowMs)

        XCTAssertEqual(snapshot.running.map(\.id), ["running"])
        // Most recently finished first; stale and undated finishes are excluded.
        XCTAssertEqual(snapshot.recent.map(\.id), ["done", "stopped", "failed"])
        XCTAssertEqual(snapshot.recent.map(\.status), [.completed, .stopped, .failed])
        XCTAssertEqual(snapshot.recent[0].durationLabel(now: now), "took 12s")
        XCTAssertEqual(snapshot.recent[2].durationLabel(now: now), "took 10m 0s")
    }

    func testForegroundAgentsAreExcludedAndUnknownLaunchModeCountsOnlyWhileRunning() {
        let snapshot = CoordinatorChatBackgroundAgentsSnapshot.make(items: [
            agentItem("fg", status: .running, mode: .foreground, startedAgoSec: 5),
            agentItem("fg-done", status: .completed, mode: .foreground, startedAgoSec: 50, endedAgoSec: 5, seq: 2),
            agentItem("unknown-running", status: .running, mode: .unknown, startedAgoSec: 8, seq: 3),
            agentItem("unknown-done", status: .completed, mode: .unknown, startedAgoSec: 80, endedAgoSec: 5, seq: 4),
        ], nowMs: nowMs)

        XCTAssertEqual(snapshot.running.map(\.id), ["unknown-running"])
        XCTAssertEqual(snapshot.running[0].launchMode, .unknown)
        XCTAssertTrue(snapshot.recent.isEmpty)
    }

    func testEmptySnapshotWhenNothingIsRunning() {
        XCTAssertTrue(CoordinatorChatBackgroundAgentsSnapshot.make(items: [], nowMs: nowMs).isEmpty)
        let finishedLongAgo = CoordinatorChatBackgroundAgentsSnapshot.make(items: [
            agentItem("old", status: .completed, startedAgoSec: 9_000, endedAgoSec: 8_000),
        ], nowMs: nowMs)
        XCTAssertTrue(finishedLongAgo.isEmpty)
    }

    func testSnapshotCountMatchesStatusRowLabelAndFollowsLiveUpdates() {
        let model = CoordinatorChatModel()
        model.loadFixture(generation: "agents", items: [
            agentItem("a", status: .running, startedAgoSec: 20),
            agentItem("b", status: .running, startedAgoSec: 10, seq: 2),
        ])
        XCTAssertEqual(model.statusSummary.runningAgentsLabel, "2 background agents running")
        XCTAssertEqual(model.backgroundAgentsSnapshot(now: now).running.count, model.backgroundAgentCount)

        // The engine reports one agent finishing; the same source updates.
        let finished = agentItem(
            "a", status: .completed, startedAgoSec: 20, endedAgoSec: 1, durationMs: 19_000, seq: 1
        )
        model.apply(CoordinatorChatTopicEvent(generation: "agents", update: .item(CoordinatorChatItem(
            id: finished.id, seq: 1, updatedSeq: 3, tsMs: finished.tsMs, kind: finished.kind
        ))))
        let snapshot = model.backgroundAgentsSnapshot(now: now)
        XCTAssertEqual(snapshot.running.map(\.id), ["b"])
        XCTAssertEqual(snapshot.recent.map(\.id), ["a"])
        XCTAssertEqual(model.statusSummary.runningAgentsLabel, "1 background agent running")
    }

    // MARK: - Popover render

    func testPopoverRendersRunningRecentAndEmptyStates() throws {
        let populated = CoordinatorChatBackgroundAgentsSnapshot.make(items: [
            agentItem("run-1", name: "Check the build and test results", status: .running,
                      startedAgoSec: 185, activity: "Read build output · running"),
            agentItem("run-2", name: "Review the open pull requests", status: .running,
                      startedAgoSec: 42, seq: 2),
            toolItem("t1", owner: "run-2", title: "gh pr list", seq: 3),
            agentItem("done", name: "Inspect source files", status: .completed, startedAgoSec: 600,
                      endedAgoSec: 120, durationMs: 480_000, activity: "Inspect source files · completed", seq: 4),
            agentItem("bad", name: "Check unavailable dependency", status: .failed, startedAgoSec: 900,
                      endedAgoSec: 400, durationMs: 500_000, activity: "Could not start dependency check", seq: 5),
        ], nowMs: nowMs)
        let empty = CoordinatorChatBackgroundAgentsSnapshot.make(items: [], nowMs: nowMs)

        let shots: [(String, CoordinatorChatBackgroundAgentsSnapshot, CGFloat)] = [
            ("background-agents-popover.png", populated, 430),
            ("background-agents-popover-empty.png", empty, 60),
        ]
        for (name, snapshot, height) in shots {
            let host = NSHostingView(rootView: CoordinatorChatBackgroundAgentsList(snapshot: snapshot, now: now)
                .background(Color(nsColor: .windowBackgroundColor))
                .frame(width: 400, height: height))
            host.appearance = NSAppearance(named: .aqua)
            host.frame = NSRect(x: 0, y: 0, width: 400, height: height)
            host.layoutSubtreeIfNeeded()
            guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else {
                throw XCTSkip("bitmapImageRepForCachingDisplay returned nil")
            }
            host.cacheDisplay(in: host.bounds, to: rep)
            if let dir = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"],
               let data = rep.representation(using: .png, properties: [:]) {
                try data.write(to: URL(fileURLWithPath: dir).appendingPathComponent(name))
            }
            guard !isUniformlyBlank(rep) else {
                throw XCTSkip("render came back uniformly blank; host does not support offscreen SwiftUI rendering")
            }
        }
        XCTAssertEqual(populated.running.count, 2)
        XCTAssertEqual(populated.recent.count, 2)
        XCTAssertTrue(empty.isEmpty)
        XCTAssertEqual(CoordinatorChatBackgroundAgentsList.emptyText, "No background agents running")
    }

    private func isUniformlyBlank(_ rep: NSBitmapImageRep) -> Bool {
        guard let bytes = rep.bitmapData, rep.samplesPerPixel >= 3 else { return true }
        var first: [UInt8]?
        for y in stride(from: 0, to: rep.pixelsHigh, by: 4) {
            for x in stride(from: 0, to: rep.pixelsWide, by: 4) {
                let offset = y * rep.bytesPerRow + x * rep.samplesPerPixel
                let pixel = [bytes[offset], bytes[offset + 1], bytes[offset + 2]]
                if let seen = first {
                    if pixel != seen { return false }
                } else {
                    first = pixel
                }
            }
        }
        return true
    }
}
