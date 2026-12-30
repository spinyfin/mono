import AppKit
import SwiftUI
import XCTest
@testable import Boss

final class CoordinatorChatToolRunGroupingTests: XCTestCase {
    func testMixedKindsBetweenTwoMessagesFoldIntoOneSentence() {
        let rows = group([
            message("before"),
            call("e1", kind: .edit, input: #"{"file_path":"/repo/src/a.rs"}"#, name: "Edit"),
            call("e2", kind: .edit, input: #"{"file_path":"/repo/src/b.rs"}"#, name: "Edit"),
            call("r1", kind: .read, input: #"{"file_path":"/repo/c.rs"}"#, name: "Read"),
            call("r2", kind: .read, input: #"{"file_path":"/repo/c.rs"}"#, name: "Read"),
            call("r3", kind: .read, input: #"{"file_path":"/repo/d.rs"}"#, name: "Read"),
            call("r4", kind: .read, input: #"{"file_path":"/repo/e.rs"}"#, name: "Read"),
            call("s1", kind: .search, input: #"{"pattern":"TODO"}"#, name: "Grep"),
            call("l1", kind: .other, input: #"{"path":"src"}"#, name: "LS"),
            call("x1", command: "ls -l"),
            call("x2", command: "pwd"),
            call("x3", command: "date"),
            message("after"),
        ])

        XCTAssertEqual(rows.shape, ["before", "run(11)", "after"])
        let summary = rows.summaries[0]
        // Repeated reads of one file count once, and the sentence gives up the
        // edited files' names to stay one line.
        XCTAssertEqual(
            summary.sentence,
            "Edited 2 files, read 3 files, searched for “TODO”, listed src, ran 3 shell commands"
        )
        XCTAssertEqual(summary.segments.filter { $0.style == .count }.map(\.text), ["2", "3", "3"])
    }

    func testOneOrTwoTargetsAreNamed() {
        let reads = group([
            call("r1", kind: .read, input: #"{"file_path":"/repo/a.rs"}"#, name: "Read"),
            call("r2", kind: .read, input: #"{"file_path":"/repo/b.rs"}"#, name: "Read"),
        ])
        XCTAssertEqual(reads.summaries.map(\.sentence), ["Read a.rs and b.rs"])
    }

    func testALoneCallIsOneRunNamingItself() {
        XCTAssertEqual(group([call("x", command: "ls -l")]).summaries.map(\.sentence), ["Ran ls -l"])
        let fetch = call("f", kind: .fetch, title: "Fetch https://example.com", name: "WebFetch")
        XCTAssertEqual(group([fetch]).summaries.map(\.sentence), ["Fetch https://example.com"])
    }

    func testACallWhoseInputWasCutOffIsNamedFromItsTitle() {
        let write = call("w", kind: .edit, title: "Write src/clock.rs", input: #"{"file_path":"src/cl"#, name: "Write")
        XCTAssertEqual(group([write]).summaries.map(\.sentence), ["Edited clock.rs"])
    }

    func testAFailureFollowedByMoreWorkOnlyCounts() {
        let rows = group([
            call("a", command: "make"),
            call("b", command: "cargo build", status: .failed),
            call("c", command: "ls"),
        ])
        let summary = rows.summaries[0]
        XCTAssertEqual(summary.sentence, "Ran 3 shell commands · 1 failed")
        XCTAssertEqual(summary.segments.filter { $0.style == .failure }.map(\.text), ["1 failed"])
    }

    func testAFailureAtTheEndIsNamed() {
        let one = group([call("a", command: "make"), call("b", command: "cargo build", status: .failed)])
        XCTAssertEqual(one.summaries[0].sentence, "Ran make and cargo build · 1 failed: cargo build")

        let two = group([
            call("a", command: "make", status: .failed),
            call("b", command: "ls"),
            call("c", command: "cargo build", status: .failed),
        ])
        XCTAssertEqual(two.summaries[0].sentence, "Ran 3 shell commands · 2 failed, last: cargo build")
    }

    func testAFailureBeforeACallStillRunningIsNotTheEndOfTheRun() {
        let rows = group([
            call("a", command: "make"),
            call("b", command: "cargo build", status: .failed),
            call("c", command: "cargo test", status: .inProgress),
        ])
        XCTAssertEqual(rows.summaries[0].sentence, "Ran make and cargo build · 1 failed")
    }

    func testACallThatNeverRanIsNotAFailure() {
        let rows = group([
            call("a", command: "make"),
            call("b", command: "rm -rf build", status: .failed, nonExecutionKind: "user-rejected"),
        ])
        let summary = rows.summaries[0]
        XCTAssertEqual(summary.sentence, "Ran make · 1 not run: rm -rf build")
        XCTAssertFalse(summary.segments.contains { $0.style == .failure })
    }

    func testRefusedCallsNeverClaimTheirActionsHappened() {
        let refused = call("edit", kind: .edit, input: #"{"file_path":"a.rs"}"#,
                           status: .failed, nonExecutionKind: "user-rejected", name: "Edit")
        XCTAssertEqual(group([refused]).summaries[0].sentence, "1 not run: a.rs")
        let mixed = group([call("ok", command: "pwd"), refused,
                           call("no", command: "rm -rf build", status: .failed, nonExecutionKind: "aborted")])
        XCTAssertEqual(mixed.summaries[0].sentence, "Ran pwd · 2 not run: a.rs, rm -rf build")
    }

    func testArchivedPendingAndRunningCallsAreUnfinished() {
        for status in [CoordinatorChatToolStatus.pending, .inProgress] {
            let unfinished = call("a", command: "make", status: status)
            XCTAssertEqual(group([unfinished], live: false).summaries[0].sentence, "1 unfinished: make")
            XCTAssertEqual(group([call("b", command: "pwd"), unfinished], live: false).summaries[0].sentence,
                           "Ran pwd · 1 unfinished: make")
        }
    }

    func testALongListOfUnfinishedCallsIsCountedPastWhatFits() {
        let items = [call("ok", command: "pwd"), call("bad", command: "make", status: .failed), thought("t")]
            + (0..<12).map { call("u\($0)", command: "bazel test //src:t\($0)", status: .inProgress) }
        XCTAssertEqual(
            group(items, live: false).summaries[0].sentence,
            "Ran pwd and make, thought · 1 failed · 12 unfinished: bazel test //src:t0, +11 more"
        )
    }

    func testALongFinishedCommandIsCountedBesideARefusedCall() {
        let long = "bazel test //src/... --test_output=errors --runs_per_test=100 --flaky_test_attempts=1"
        let refused = call("no", command: "rm -rf build", status: .failed, nonExecutionKind: "user-rejected")
        XCTAssertEqual(
            group([call("long", command: long), refused]).summaries[0].sentence,
            "Ran 1 shell command · 1 not run: rm -rf build"
        )
        XCTAssertEqual(group([call("long", command: long)]).summaries[0].sentence, "Ran \(long)")
    }

    func testThoughtsAreNotReadAsCallsThatDidNotRun() {
        let refused = call("no", command: "rm -rf build", status: .failed, nonExecutionKind: "user-rejected")
        XCTAssertEqual(
            group([call("ok", command: "pwd"), refused, thought("t")], tailCovered: true).summaries[0].sentence,
            "Ran pwd, thought · 1 not run: rm -rf build"
        )
        XCTAssertEqual(
            group([refused, thought("t")], tailCovered: true).summaries[0].sentence,
            "Thought · 1 not run: rm -rf build"
        )
        XCTAssertEqual(
            group([thought("t1"), refused, thought("t2")], tailCovered: true).summaries[0].sentence,
            "Thought 2 times · 1 not run: rm -rf build"
        )
    }

    func testRefusedFetchesAreNamedByTheirTargets() {
        let fetches = ["a", "b"].map {
            call($0, kind: .fetch, title: "Fetch https://\($0).example", status: .failed,
                 nonExecutionKind: "user-rejected", name: "WebFetch")
        }
        XCTAssertEqual(
            group(fetches).summaries[0].sentence,
            "2 not run: Fetch https://a.example, Fetch https://b.example"
        )
    }

    func testTheRunningLastCallKeepsItsOwnLineAfterTheSummary() {
        let items = [
            call("a", command: "make"),
            call("b", command: "ls"),
            call("c", command: "cargo test", status: .inProgress),
        ]
        XCTAssertEqual(group(items).shape, ["run(2)", "c"])
        // In an archived session nothing is still running.
        XCTAssertEqual(group(items, live: false).shape, ["run(3)"])
    }

    func testACallAwaitingPermissionStaysVisibleWithItsRequest() {
        let rows = group([
            call("a", command: "make"),
            call("b", command: "git push", status: .pending),
            permission("ask", toolCallId: "b", resolution: .pending),
        ])
        XCTAssertEqual(rows.shape, ["run(1)", "b", "ask"])

        let answered = group([
            call("a", command: "make"),
            call("b", command: "git push"),
            permission("ask", toolCallId: "b", resolution: .selected(optionId: "allow", optionName: "Allow")),
        ])
        XCTAssertEqual(answered.shape, ["run(2)", "ask"])
    }

    func testAnAgentInTheMiddleKeepsItsCardAndDoesNotSplitTheRun() {
        for agentItem in [agent("agent"), call("agent", kind: .think, title: "Explore", name: "Agent")] {
            let rows = group([call("a", command: "make"), agentItem, call("b", command: "ls")])
            XCTAssertEqual(rows.shape, ["run(2)", "agent"])
        }
    }

    func testVisibleTextSplitsRuns() {
        let rows = group([
            call("a", command: "make"), message("note"), call("b", command: "ls"),
        ])
        XCTAssertEqual(rows.shape, ["run(1)", "note", "run(1)"])
    }

    func testThinkingFoldsInOnceSomethingFollowsIt() {
        let items = [call("a", command: "make"), thought("t")]
        XCTAssertEqual(group(items).shape, ["run(1)", "t"])

        let covered = group(items, tailCovered: true)
        XCTAssertEqual(covered.shape, ["run(2)"])
        XCTAssertEqual(covered.summaries[0].sentence, "Ran make, thought")

        // With no call beside it, thinking stays its own short line.
        XCTAssertEqual(group([message("m"), thought("t"), message("n")]).shape, ["m", "t", "n"])
    }

    func testARunKeepsItsIdWhileCallsStreamIntoIt() {
        let started = group([message("m"), call("a", command: "make", status: .inProgress)])
        XCTAssertEqual(started.shape, ["m", "a"])

        let finished = group(
            [message("m"), call("a", command: "make"), call("b", command: "ls", status: .inProgress)],
            previousRunIDs: started.runIDs
        )
        XCTAssertEqual(finished.runs.map(\.id), ["a"])

        let joined = group(
            [message("m"), call("a", command: "make"), call("b", command: "ls")],
            previousRunIDs: finished.runIDs
        )
        XCTAssertEqual(joined.runs.map(\.id), ["a"])
        XCTAssertEqual(joined.runIDs, ["a": "a", "b": "a"])
    }

    func testAnEarlierCallFinishingLateDoesNotRenameTheRun() {
        let first = group([call("a", command: "make", status: .inProgress), call("b", command: "ls")])
        XCTAssertEqual(first.runs.map(\.id), ["b"])

        let second = group(
            [call("a", command: "make"), call("b", command: "ls")], previousRunIDs: first.runIDs
        )
        XCTAssertEqual(second.runs.map(\.id), ["b"])
    }

    func testSeveralHundredCallsAreOneRow() {
        let rows = group((0..<600).map { call("c\($0)", command: "echo \($0)") })
        XCTAssertEqual(rows.shape, ["run(600)"])
        XCTAssertEqual(rows.summaries[0].sentence, "Ran 600 shell commands")
    }

    func testRepeatedIdenticalShellCommandsUseCountedFormAsTheRunGrows() {
        XCTAssertEqual(group([call("c1", command: "git status")]).summaries[0].sentence, "Ran git status")
        XCTAssertEqual(
            group([call("c1", command: "git status"), call("c2", command: "git status")]).summaries[0].sentence,
            "Ran 2 shell commands"
        )
        XCTAssertEqual(
            group((1...3).map { call("c\($0)", command: "git status") }).summaries[0].sentence,
            "Ran 3 shell commands"
        )
        let ten = (1...10).map { call("c\($0)", command: "git status") }
        XCTAssertEqual(group(ten).summaries[0].sentence, "Ran 10 shell commands")

        let retry = [
            call("r1", command: "make", status: .failed),
            call("r2", command: "make", status: .failed),
            call("r3", command: "make", status: .failed),
            call("r4", command: "make", status: .failed),
        ]
        XCTAssertEqual(group(retry).summaries[0].sentence, "Ran 4 shell commands · 4 failed, last: make")
    }

    func testRepeatedOtherKindToolUsesCountedForm() {
        let two = [
            call("f1", kind: .fetch, title: "Fetch https://a.example", name: "WebFetch"),
            call("f2", kind: .fetch, title: "Fetch https://b.example", name: "WebFetch"),
        ]
        XCTAssertEqual(group(two).summaries[0].sentence, "Used 2 tools")

        let ten = (1...10).map {
            call("f\($0)", kind: .fetch, title: "Fetch https://example.com/\($0)", name: "WebFetch")
        }
        XCTAssertEqual(group(ten).summaries[0].sentence, "Used 10 tools")
    }

    func testDifferentMultilineCommandsWithSameFirstLineAreDistinctAndCounted() {
        let first = call(
            "m1",
            title: "python3 - <<'EOF'",
            input: #"{"command":"python3 - <<'EOF'\nprint(1)\nEOF"}"#
        )
        let second = call(
            "m2",
            title: "python3 - <<'EOF'",
            input: #"{"command":"python3 - <<'EOF'\nprint(2)\nEOF"}"#
        )
        XCTAssertEqual(group([first, second]).summaries[0].sentence, "Ran 2 shell commands")
    }

    // MARK: - Fixtures

    private struct Grouped {
        let rows: [CoordinatorChatToolRunGrouping.Row]
        let runIDs: [String: String]
        /// Each row as its item's id, or `run(member count)`.
        let shape: [String]
        var runs: [CoordinatorChatToolRun] {
            rows.compactMap { if case let .run(run, _) = $0 { run } else { nil } }
        }
        var summaries: [CoordinatorChatToolRunSummary] { runs.map(CoordinatorChatToolRunSummary.init) }
    }

    private func group(
        _ items: [CoordinatorChatItem],
        live: Bool = true,
        tailCovered: Bool = false,
        previousRunIDs: [String: String] = [:]
    ) -> Grouped {
        let result = CoordinatorChatToolRunGrouping.group(
            items.map { .init(id: $0.id, item: $0, isLive: live) },
            tailCovered: tailCovered,
            previousRunIDs: previousRunIDs
        )
        let shape = result.rows.map { row in
            switch row {
            case let .source(index): items[index].id
            case let .run(run, _): "run(\(run.members.count))"
            }
        }
        return Grouped(rows: result.rows, runIDs: result.runIDs, shape: shape)
    }
}

@MainActor
final class CoordinatorChatToolRunModelTests: XCTestCase {
    func testTheChatTimelineFoldsCallsAndRedirectsJumpsToTheRun() {
        let model = CoordinatorChatModel(publishInterval: .zero)
        model.loadFixture(
            generation: "g",
            items: [message("m"), call("a", command: "make"), call("b", command: "ls")].enumerated().map { index, item in
                CoordinatorChatItem(
                    id: item.id, seq: UInt64(index + 1), updatedSeq: UInt64(index + 1), tsMs: 0, kind: item.kind
                )
            },
            state: .initial
        )

        XCTAssertEqual(model.displayTimeline.entries.map(\.id), ["gen:g:m", "gen:g:a"])
        XCTAssertEqual(model.displayEntryID(for: "gen:g:b"), "gen:g:a")
        XCTAssertEqual(model.displayEntryID(for: "gen:g:m"), "gen:g:m")
    }

    func testThePanelSettlesAJumpToAFoldedMember() throws {
        let model = CoordinatorChatModel(publishInterval: .zero)
        let items = (0..<30).map { message("before\($0)") }
            + [call("a", command: "pwd"), call("b", command: "ls")]
            + (0..<30).map { message("after\($0)") }
        model.loadFixture(generation: "g", items: items.enumerated().map { index, item in
            CoordinatorChatItem(id: item.id, seq: UInt64(index + 1), updatedSeq: UInt64(index + 1),
                                tsMs: 0, kind: item.kind)
        }, state: .initial)
        let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: model))
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.close() }
        func settle(until condition: () -> Bool) {
            let deadline = Date().addingTimeInterval(5)
            repeat {
                host.layoutSubtreeIfNeeded()
                RunLoop.main.run(until: Date().addingTimeInterval(0.02))
            } while !condition() && Date() < deadline
        }
        let follow = model.followState
        settle { follow.rowFrames["gen:g:after29"] != nil }
        settle { false }

        model.pendingScrollJump = .entry(id: "gen:g:b", alignTop: true)
        settle { follow.savedReadingAnchor?.rowID == "gen:g:a" }

        XCTAssertNil(model.pendingScrollJump)
        XCTAssertEqual(follow.savedReadingAnchor?.rowID, "gen:g:a")
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        let run = try XCTUnwrap(follow.rowFrames["gen:g:a"])
        XCTAssertEqual(run.minY, scroll.contentView.bounds.minY, accuracy: 1)
    }

    func testNestedCallsAndThoughtsKeepTheRunHeadersSavedPosition() throws {
        let expansion = CoordinatorChatToolRunExpansion()
        let follow = CoordinatorChatFollowState()
        let control = CoordinatorChatTailFollowControl(state: follow)
        follow.currentScrollOffset = { 100 }
        follow.noteRowFrame("a", frame: CGRect(x: 0, y: 120, width: 300, height: 40))
        let run = CoordinatorChatToolRun(id: "a", members: [
            .init(id: "a", item: call("a", command: "pwd")),
            .init(id: "t", item: thought("t")),
        ], isFollowedByWork: false)
        expansion.binding(forRun: run, control: control).wrappedValue = true
        var restored: [(String, CoordinatorChatPreExpandPosition)] = []
        follow.scheduleCollapseRestore = { restored.append(($0, $1)) }
        follow.currentScrollOffset = { 700 }
        for id in ["a", "t"] {
            let binding = expansion.binding(forCall: id, entryID: run.id, control: control)
            binding.wrappedValue = true
            binding.wrappedValue = false
            XCTAssertEqual(restored.last?.0, run.id)
            XCTAssertEqual(restored.last?.1.offsetY, 700)
            XCTAssertEqual(restored.last?.1.wasFollowing, false)
        }
        control.pauseFollowing()
        expansion.showMore(run.id)
        expansion.binding(forRun: run, control: control).wrappedValue = false
        let header = try XCTUnwrap(restored.last)
        XCTAssertEqual(header.0, run.id)
        XCTAssertEqual(header.1.offsetY, 100)
        XCTAssertEqual(header.1.rowViewportOffset, 20)
        XCTAssertTrue(header.1.wasFollowing)
    }

    func testOpenedRunningCallStaysOpenWhenItFinishesAndFolds() {
        let model = CoordinatorChatModel(publishInterval: .zero)
        let base = [
            CoordinatorChatItem(id: "a", seq: 1, updatedSeq: 1, tsMs: 0, kind: call("a", command: "make").kind),
            CoordinatorChatItem(
                id: "b", seq: 2, updatedSeq: 2, tsMs: 0, kind: call("b", command: "ls", status: .inProgress).kind
            ),
        ]
        model.loadFixture(generation: "g", items: base, state: .initial)
        // Before `b` finishes, `a` is the run and `b` is pinned.
        XCTAssertEqual(model.displayTimeline.entries.map(\.id), ["gen:g:a", "gen:g:b"])

        // Reader opens the pinned running call `b`.
        model.toolRunExpansion.binding(forCall: "gen:g:b").wrappedValue = true
        XCTAssertFalse(model.toolRunExpansion.isRunOpen("gen:g:a"))
        XCTAssertTrue(model.toolRunExpansion.isCallOpen("gen:g:b"))

        // `b` finishes and folds into run `gen:g:a`.
        model.apply(CoordinatorChatTopicEvent(
            generation: "g",
            update: .item(CoordinatorChatItem(id: "b", seq: 2, updatedSeq: 3, tsMs: 0, kind: call("b", command: "ls").kind))
        ))
        XCTAssertEqual(model.displayTimeline.entries.map(\.id), ["gen:g:a"])
        XCTAssertTrue(model.toolRunExpansion.isRunOpen("gen:g:a"))
        XCTAssertTrue(model.toolRunExpansion.isCallOpen("gen:g:b"))

        // Reader collapses the run; a new closed call joining does not reopen it.
        model.toolRunExpansion.setRunOpen("gen:g:a", false)
        model.apply(CoordinatorChatTopicEvent(
            generation: "g",
            update: .item(CoordinatorChatItem(id: "c", seq: 3, updatedSeq: 4, tsMs: 0, kind: call("c", command: "pwd").kind))
        ))
        _ = model.displayTimeline
        XCTAssertFalse(model.toolRunExpansion.isRunOpen("gen:g:a"))
    }

    func testOpenedLatestThoughtStaysOpenWhenItFolds() {
        let model = CoordinatorChatModel(publishInterval: .zero)
        let items = [
            CoordinatorChatItem(id: "a", seq: 1, updatedSeq: 1, tsMs: 0, kind: call("a", command: "make").kind),
            CoordinatorChatItem(id: "t", seq: 2, updatedSeq: 2, tsMs: 0, kind: thought("t").kind),
        ]
        model.loadFixture(generation: "g", items: items, state: .initial)
        XCTAssertEqual(model.displayTimeline.entries.map(\.id), ["gen:g:a", "gen:g:t"])

        // Reader opens the pinned latest thought.
        model.toolRunExpansion.binding(forCall: "gen:g:t").wrappedValue = true
        XCTAssertFalse(model.toolRunExpansion.isRunOpen("gen:g:a"))

        // A message follows, so the thought folds into run `gen:g:a`.
        model.apply(CoordinatorChatTopicEvent(
            generation: "g",
            update: .item(CoordinatorChatItem(id: "m", seq: 3, updatedSeq: 3, tsMs: 0, kind: message("m").kind))
        ))
        XCTAssertEqual(model.displayTimeline.entries.map(\.id), ["gen:g:a", "gen:g:m"])
        XCTAssertTrue(model.toolRunExpansion.isRunOpen("gen:g:a"))
        XCTAssertTrue(model.toolRunExpansion.isCallOpen("gen:g:t"))
    }

    func testOpenedOneCallRunStaysOpenWithItsCallWhenASecondCallJoins() {
        let expansion = CoordinatorChatToolRunExpansion()
        let first = CoordinatorChatToolRun(
            id: "a",
            members: [.init(id: "a", item: call("a", command: "make"))],
            isFollowedByWork: false
        )

        // Open the one-call run via its binding.
        expansion.binding(forRun: first).wrappedValue = true
        XCTAssertTrue(expansion.isCallOpen("a"))
        XCTAssertTrue(expansion.isRunOpen("a"))

        // A second call joins the run; both the run and the first call remain open.
        let joined = CoordinatorChatToolRun(
            id: "a",
            members: [
                .init(id: "a", item: call("a", command: "make")),
                .init(id: "b", item: call("b", command: "ls")),
            ],
            isFollowedByWork: false
        )
        XCTAssertTrue(expansion.binding(forRun: joined).wrappedValue)
        XCTAssertTrue(expansion.binding(forCall: "a").wrappedValue)
        XCTAssertFalse(expansion.binding(forCall: "b").wrappedValue)
    }

    func testOpenedRunningCallPastPageLimitRemainsListedWhenItFolds() {
        let model = CoordinatorChatModel(publishInterval: .zero)
        let pageSize = CoordinatorChatToolRunExpansion.pageSize
        let finishedCount = pageSize + 5
        var items = (0..<finishedCount).map { index in
            CoordinatorChatItem(
                id: "c\(index)",
                seq: UInt64(index + 1),
                updatedSeq: UInt64(index + 1),
                tsMs: 0,
                kind: call("c\(index)", command: "cmd-\(index)").kind
            )
        }
        let runningID = "c\(finishedCount)"
        let runningSeq = UInt64(finishedCount + 1)
        items.append(CoordinatorChatItem(
            id: runningID,
            seq: runningSeq,
            updatedSeq: runningSeq,
            tsMs: 0,
            kind: call(runningID, command: "cmd-running", status: .inProgress).kind
        ))
        model.loadFixture(generation: "g", items: items, state: .initial)

        let runEntryID = "gen:g:c0"
        let fullRunningID = "gen:g:\(runningID)"
        XCTAssertEqual(model.displayTimeline.entries.map(\.id), [runEntryID, fullRunningID])

        // Reader opens the pinned running call beyond the first page.
        model.toolRunExpansion.binding(forCall: fullRunningID).wrappedValue = true
        XCTAssertFalse(model.toolRunExpansion.isRunOpen(runEntryID))

        // Running call finishes and folds into the long run.
        model.apply(CoordinatorChatTopicEvent(
            generation: "g",
            update: .item(CoordinatorChatItem(
                id: runningID,
                seq: runningSeq,
                updatedSeq: runningSeq + 1,
                tsMs: 0,
                kind: call(runningID, command: "cmd-running").kind
            ))
        ))
        XCTAssertEqual(model.displayTimeline.entries.map(\.id), [runEntryID])
        XCTAssertTrue(model.toolRunExpansion.isRunOpen(runEntryID))
        guard case let .item(entryItem) = model.displayTimeline.entries[0],
              let run = entryItem.toolRun
        else {
            return XCTFail("Expected a folded tool run entry")
        }
        XCTAssertEqual(run.members.count, finishedCount + 1)

        let listed = model.toolRunExpansion.listedMembers(for: run)
        XCTAssertEqual(listed.members.count, pageSize + 1)
        XCTAssertEqual(listed.members.prefix(pageSize).map(\.id), (0..<pageSize).map { "gen:g:c\($0)" })
        XCTAssertEqual(listed.members.last?.id, fullRunningID)
        XCTAssertEqual(listed.remaining, finishedCount - pageSize)
        XCTAssertEqual(model.toolRunExpansion.limit(for: run.id), pageSize)

        // Expanding the next page places the opened member once, in natural order.
        model.toolRunExpansion.showMore(run.id)
        let expanded = model.toolRunExpansion.listedMembers(for: run)
        XCTAssertEqual(expanded.members.map(\.id), run.members.map(\.id))
        XCTAssertEqual(expanded.remaining, 0)
    }
}

private func item(_ id: String, _ kind: CoordinatorChatItemKind) -> CoordinatorChatItem {
    CoordinatorChatItem(id: id, seq: 1, updatedSeq: 1, tsMs: 0, kind: kind)
}

private func message(_ id: String) -> CoordinatorChatItem {
    item(id, .message(CoordinatorChatMessageItem(
        role: .coordinator, text: id, clientMessageId: nil, messageId: nil, sender: nil
    )))
}

private func thought(_ id: String) -> CoordinatorChatItem {
    item(id, .thought(CoordinatorChatThoughtItem(text: "hmm")))
}

private func call(
    _ id: String,
    kind: CoordinatorChatToolKind = .execute,
    command: String? = nil,
    title: String? = nil,
    input: String? = nil,
    status: CoordinatorChatToolStatus = .completed,
    nonExecutionKind: String? = nil,
    name: String? = "Bash"
) -> CoordinatorChatItem {
    item(id, .toolCall(CoordinatorChatToolCallItem(
        toolCallId: id,
        blockedByAutoMode: false,
        status: status,
        title: title ?? command ?? id,
        toolKind: kind,
        input: input ?? command.map { "{\"command\":\"\($0)\"}" },
        nonExecutionKind: nonExecutionKind,
        output: nil,
        parentToolCallId: nil,
        toolName: name
    )))
}

private func permission(
    _ id: String, toolCallId: String, resolution: CoordinatorChatPermissionResolution
) -> CoordinatorChatItem {
    item(id, .permissionRequest(CoordinatorChatPermissionRequestItem(
        requestId: id, options: [], resolution: resolution, title: "Allow?",
        toolKind: .execute, input: nil, toolCallId: toolCallId
    )))
}

private func agent(_ id: String) -> CoordinatorChatItem {
    item(id, .agent(CoordinatorChatAgentItem(
        sessionId: id, name: "Explore", status: .running,
        parentSessionId: nil, endedTsMs: nil, latestActivity: nil
    )))
}
