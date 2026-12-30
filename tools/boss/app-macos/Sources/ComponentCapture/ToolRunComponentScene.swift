import SwiftUI

/// Runs of tool calls, drawn by the coordinator chat (left) and the worker
/// conversation pane (right) from the same fixture items.
@MainActor
enum ToolRunComponentScene {
    static let scene = ComponentCaptureScene(
        name: "tool-runs",
        summary: "Runs of tool calls in the coordinator chat and the worker pane, side by side",
        defaultSize: CGSize(width: 1040, height: 760),
        states: ["runs", "long", "running", "permission", "expanded", "older", "unfinished", "refused", "crowded"]
    ) { context in
        let fixture = Fixture(state: context.state ?? "runs")
        let paneSize = CGSize(width: (context.size.width - 1) / 2, height: context.size.height)
        let expanded = context.state == "expanded"
        return AnyView(
            HStack(spacing: 0) {
                HostedCoordinatorChatPanel(model: coordinatorModel(fixture, expanded: expanded))
                    .frame(width: paneSize.width, height: paneSize.height)
                Divider()
                workerPane(fixture, expanded: expanded)
                    .frame(width: paneSize.width, height: paneSize.height)
            }
        )
    }

    private static let generation = "fixture-gen-1"
    private static let runId = "capture"

    private static func connection(_ fixture: Fixture) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated, cancelRequested: false, lastSeq: UInt64(fixture.items.count),
            phase: fixture.phase, supportsAsyncTasks: true, supportsBackgroundSubagents: true,
            agentName: "claude-agent-acp", agentVersion: "0.110.0", mode: "auto", model: "claude-opus-4-6",
            sessionId: "fixture-session", usage: nil
        )
    }

    /// Opens each run, and the output of its first failed call, as a reader
    /// clicking would.
    private static func open(_ runs: [CoordinatorChatToolRun], in expansion: CoordinatorChatToolRunExpansion) {
        for run in runs {
            expansion.setRunOpen(run.id, true)
            let failed = run.members.first { member in
                if case let .toolCall(tool) = member.item.kind { return tool.status == .failed }
                return false
            }
            if let failed { expansion.setCallOpen(failed.id, true) }
        }
    }

    private static func coordinatorModel(_ fixture: Fixture, expanded: Bool) -> CoordinatorChatModel {
        let model = CoordinatorChatModel()
        model.fetchHistory = { _, _, _ in "hist-pending" }
        model.loadCrossSessionFixture(
            historyItems: [],
            sessionDividers: [],
            liveGeneration: generation,
            liveItems: fixture.items,
            state: connection(fixture)
        )
        if expanded {
            let runs = model.displayTimeline.entries.compactMap { entry -> CoordinatorChatToolRun? in
                if case let .item(item) = entry { return item.toolRun }
                return nil
            }
            open(runs, in: model.toolRunExpansion)
        }
        return model
    }

    private static func workerPane(_ fixture: Fixture, expanded: Bool) -> some View {
        let store = WorkerConversationStore()
        let snapshot = WorkerConversationSnapshot(
            items: fixture.items, state: connection(fixture), hasOlder: fixture.hasOlder, runStatus: fixture.runStatus
        )
        store.transport = WorkerConversationTransport(requestPage: { [weak store] _, _ in
            let requestId = UUID().uuidString
            DispatchQueue.main.async {
                guard let model = store?.model(runId: runId) else { return }
                model.receivePage(snapshot, requestId: requestId)
                if expanded { open(model.rows.compactMap(\.toolRun), in: model.toolRunExpansion) }
            }
            return requestId
        }, send: { _, _ in "send" })
        let live = WorkerLiveState(
            slotId: 1, runId: runId, model: "claude-opus-5-6", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
            liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
            waitReason: nil, hungSince: nil, conversationFeed: true
        )
        return WorkerConversationPane(store: store, runId: runId, live: WorkerSlotLiveSlice(live))
    }

    /// Builds one state's items, numbering them in the order they are added.
    private struct Fixture {
        private(set) var items: [CoordinatorChatItem] = []
        private(set) var hasOlder = false
        private(set) var runStatus = "running"
        private(set) var phase = CoordinatorChatConnectionPhase.idle
        /// Stamped moments ago, so elapsed times read like a live run.
        private let tsMs = UInt64(Date().timeIntervalSince1970 * 1000) - 90_000

        init(state: String) {
            switch state {
            case "older":
                for index in 0..<200 { run("echo \(index)") }
                hasOlder = true
            case "unfinished":
                run("pwd")
                run("bazel test //src:retry_test", status: .inProgress)
                run("bazel build //src/...", status: .pending)
                runStatus = "completed"
                phase = .idle
            case "refused":
                tool("Edit src/retry.rs", .edit, name: "Edit", status: .failed,
                     input: ["file_path": "src/retry.rs"], nonExecutionKind: "user-rejected")
                say(.coordinator, "The edit was declined.")
                run("pwd")
                tool("rm -rf build", .execute, name: "Bash", status: .failed,
                     input: ["command": "rm -rf build"], nonExecutionKind: "user-rejected")
            case "crowded":
                say(.operator, "Where did the sweep get to?")
                thought("Check which targets never reported.")
                for index in 0..<12 { run("bazel test //src:module_\(index)_test", status: .inProgress) }
                say(.coordinator, "Those never finished. The cleanup was declined.")
                run("bazel test //src/... --test_output=errors --runs_per_test=100 --flaky_test_attempts=1")
                tool("rm -rf build", .execute, name: "Bash", status: .failed,
                     input: ["command": "rm -rf build"], nonExecutionKind: "user-rejected")
                say(.coordinator, "Neither fetch ran either.")
                thought("The pages are not needed.")
                for page in ["retries", "clocks"] {
                    tool("Fetch https://example.com/\(page)", .fetch, name: "WebFetch", status: .failed,
                         nonExecutionKind: "user-rejected")
                }
                runStatus = "completed"
            case "runs":
                say(.operator, "Is the retry test still flaky?")
                say(.coordinator, "I'll check the test and its history.")
                shortRun()
                say(.coordinator, "It sleeps for a fixed 50 ms. Replacing that with a fake clock.")
                run("bazel test //src:retry_test")
                run("bazel test //src:retry_test --runs_per_test=100", status: .failed, output: "1 of 100 failed")
                edit("src/retry_test.rs")
                run("bazel test //src:retry_test --runs_per_test=100", output: "PASSED 100/100")
                say(.coordinator, "Passing now. Running the lint pass.")
                read("src/BUILD.bazel")
                run("bin/checkleft run", status: .failed, output: "rust/fmt: src/retry_test.rs is not formatted")
            case "long":
                say(.operator, "Sweep the crate for other fixed sleeps.")
                say(.coordinator, "Going through every module.")
                longRun()
                say(.coordinator, "Found three. All now use the fake clock.")
            case "running":
                say(.operator, "Run the whole suite.")
                say(.coordinator, "Starting now, with an audit of the other timing tests alongside.")
                shortRun()
                thought("The suite is slow. Audit the other tests while it runs.")
                add("agent", .agent(CoordinatorChatAgentItem(
                    sessionId: "sub", name: "Find other timing tests", status: .running,
                    parentSessionId: nil, endedTsMs: nil, latestActivity: "Searching src/", launchMode: .background
                )))
                read("src/lib.rs")
                run("bazel test //src/...", status: .inProgress)
                phase = .working
            case "permission":
                say(.operator, "Clear the stale cache probe.")
                say(.coordinator, "Checking what is there first.")
                shortRun()
                tool("Bash rm -rf /tmp/cache-probe", .execute, name: "Bash", status: .pending,
                     input: ["command": "rm -rf /tmp/cache-probe"], id: "toolu_perm")
                add("perm", .permissionRequest(CoordinatorChatPermissionRequestItem(
                    requestId: "perm-1",
                    options: [
                        CoordinatorChatPermissionOption(optionId: "allow", optionKind: .allowOnce, name: "Allow once"),
                        CoordinatorChatPermissionOption(optionId: "reject", optionKind: .rejectOnce, name: "Reject"),
                    ],
                    resolution: .pending, title: "rm -rf /tmp/cache-probe", toolKind: .execute,
                    input: "rm -rf /tmp/cache-probe", toolCallId: "toolu_perm"
                )))
                phase = .waitingForPermission
            default:
                say(.operator, "What did you change?")
                say(.coordinator, "Here is the work.")
                thought("Read the test, then make it deterministic.")
                shortRun()
                run("bazel test //src:retry_test", status: .failed, output: "1 of 100 failed")
                edit("src/retry.rs")
                say(.coordinator, "The sleep is gone.")
            }
        }

        private mutating func shortRun() {
            read("src/retry_test.rs")
            tool("Grep \"sleep(\"", .search, name: "Grep", input: ["pattern": "sleep("], output: "3 matches")
            run("jj log -r 'ancestors(@, 5)'")
            tool("Write src/clock.rs", .edit, name: "Write", input: ["file_path": "src/clock.rs"])
            run("bazel build //src/...", output: "Build completed successfully")
        }

        private mutating func longRun() {
            for index in 0 ..< 40 {
                read("src/module_\(index).rs")
                tool("Grep \"sleep_\(index % 7)\"", .search, name: "Grep",
                     input: ["pattern": "sleep_\(index % 7)"], output: "no matches")
                run("bazel test //src:module_\(index)_test", status: index == 17 ? .failed : .completed)
            }
            edit("src/module_3.rs")
            edit("src/module_9.rs")
        }

        private mutating func say(_ role: CoordinatorChatMessageRole, _ text: String) {
            add("msg", .message(CoordinatorChatMessageItem(
                role: role, text: text, clientMessageId: nil, messageId: nil, sender: nil
            )))
        }

        private mutating func thought(_ text: String) {
            add("thought", .thought(CoordinatorChatThoughtItem(text: text)))
        }

        private mutating func read(_ path: String) {
            tool("Read \(path)", .read, name: "Read", input: ["file_path": path], output: "// \(path)")
        }

        private mutating func edit(_ path: String) {
            tool("Edit \(path)", .edit, name: "Edit", input: ["file_path": path], output: "[diff] \(path)")
        }

        private mutating func run(
            _ command: String, status: CoordinatorChatToolStatus = .completed, output: String? = nil
        ) {
            tool(command, .execute, name: "Bash", status: status, input: ["command": command], output: output)
        }

        private mutating func tool(
            _ title: String, _ kind: CoordinatorChatToolKind, name: String,
            status: CoordinatorChatToolStatus = .completed, input: [String: String] = [:],
            output: String? = nil, id: String? = nil, nonExecutionKind: String? = nil
        ) {
            let encoded = try? JSONSerialization.data(
                withJSONObject: input, options: [.sortedKeys, .withoutEscapingSlashes]
            )
            add("tool", .toolCall(CoordinatorChatToolCallItem(
                toolCallId: id ?? "toolu_\(items.count)", blockedByAutoMode: false, status: status, title: title,
                toolKind: kind, input: encoded.flatMap { String(data: $0, encoding: .utf8) },
                nonExecutionKind: nonExecutionKind, output: output, parentToolCallId: nil, toolName: name
            )))
        }

        private mutating func add(_ prefix: String, _ kind: CoordinatorChatItemKind) {
            let seq = UInt64(items.count + 1)
            items.append(CoordinatorChatItem(
                id: "\(prefix)-\(seq)", seq: seq, updatedSeq: seq, tsMs: tsMs, kind: kind
            ))
        }
    }
}
