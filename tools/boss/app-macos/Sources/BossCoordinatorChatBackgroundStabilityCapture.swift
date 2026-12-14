import AppKit

/// Observe every native offset during two minute-long full-app update bursts.
@MainActor
enum BossCoordinatorChatBackgroundStabilityCapture {
    static func run(model: CoordinatorChatModel, scroll: NSScrollView,
                    recorder: BossCoordinatorChatLiveTrace, path: String,
                    capture: @MainActor (String) throws -> Void) async throws {
        let started = UInt64(Date().timeIntervalSince1970 * 1000) - 55_000
        var sequence: UInt64 = 10_000
        func update(_ index: Int) {
            sequence += 1
            let agent = CoordinatorChatAgentItem(sessionId: "background", name: "Inspect build and test results",
                status: .running, parentSessionId: nil, endedTsMs: nil,
                latestActivity: index.isMultiple(of: 2) ? "Read build output" : "Inspect another command and report the latest test results",
                launchMode: .background)
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                CoordinatorChatItem(id: "background", seq: 9_000, updatedSeq: sequence,
                    tsMs: started, kind: .agent(agent)))))
            sequence += 1
            let tool = CoordinatorChatToolCallItem(toolCallId: "child-\(index)", blockedByAutoMode: false,
                status: .completed, title: "Read project files \(index)", toolKind: .read,
                input: nil, nonExecutionKind: nil, output: nil, parentToolCallId: nil,
                toolName: "Read", agentSessionId: "background")
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                CoordinatorChatItem(id: "child-\(index)", seq: sequence, updatedSeq: sequence,
                    tsMs: started, kind: .toolCall(tool)))))
            var connectionState = CoordinatorChatConnectionState(
                authState: .authenticated, cancelRequested: false, lastSeq: sequence,
                phase: index.isMultiple(of: 2) ? .working : .idle,
                supportsAsyncTasks: true, supportsBackgroundSubagents: true,
                agentName: nil, agentVersion: nil, mode: nil, model: nil, sessionId: nil,
                usage: CoordinatorChatUsage(size: 200_000, used: UInt64(40_000 + index * 120), limitKind: .autoCompact)
            )
            if index > 0, index.isMultiple(of: 10) {
                connectionState.apiRetry = CoordinatorChatApiRetry(
                    attempt: 1, maxRetries: 5, retryDelayMs: 1_000, message: "Temporary overload"
                )
            }
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .state(connectionState)))
        }
        update(0)
        try await Task.sleep(for: .seconds(3))
        // Exercise the gesture-return-to-bottom path before measuring at-bottom stability.
        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 300)
        try await Task.sleep(for: .milliseconds(300))
        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: -10_000)
        try await Task.sleep(for: .seconds(1))
        recorder.observe()
        var index = 1
        var results: [[String: Any]] = []
        for state in ["bottom", "history"] {
            if state == "history" {
                for _ in 0..<10 {
                    try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 100)
                    try await Task.sleep(for: .milliseconds(100))
                }
                try await Task.sleep(for: .seconds(1))
            }
            let offset = scroll.contentView.bounds.minY
            var offsets = [offset]
            let observer = NotificationCenter.default.addObserver(forName: NSView.boundsDidChangeNotification,
                object: scroll.contentView, queue: .main) { _ in
                MainActor.assumeIsolated { offsets.append(scroll.contentView.bounds.minY) }
            }
            let prefix = URL(fileURLWithPath: path).deletingPathExtension().path + "-" + state
            try capture(prefix + "-before.png")
            let start = ContinuousClock.now
            let firstIndex = index
            repeat {
                update(index)
                index += 1
                try await Task.sleep(for: .milliseconds(200))
                recorder.observe()
            } while start.duration(to: .now) < .seconds(61)
            NotificationCenter.default.removeObserver(observer)
            try capture(prefix + "-after.png")
            let result: [String: Any] = ["state": state, "offset": offset, "minimum": offsets.min()!,
                "maximum": offsets.max()!, "samples": offsets.count, "updates": index - firstIndex,
                "seconds": Double(start.duration(to: .now).components.seconds),
                "bottomGap": recorder.geometry?.bottomGap ?? -1]
            results.append(result)
            print("BACKGROUND_CAPTURE \(result)")
            fflush(stdout)
        }
        try recorder.write(to: path + ".trace.json")
        try JSONSerialization.data(withJSONObject: results, options: [.prettyPrinted, .sortedKeys])
            .write(to: URL(fileURLWithPath: path + ".json"))
        try capture(path)
    }
}
