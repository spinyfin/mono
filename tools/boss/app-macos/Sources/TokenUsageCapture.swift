import AppKit
import SwiftUI

/// Capture the Token Usage window after the isolated app's cold connection.
/// Requires `--capture-to`, `--capture-token-usage`, and an isolated socket.
/// Optional `--capture-token-usage-scene=tree|grouped|end-reason|capture-boundary|inspector|
/// by-arm|arm-then-stage|no-experiments|experiments-loading|
/// over-time|over-time-grouped|over-time-by-kind|over-time-by-arm|over-time-all|over-time-hover|
/// over-time-agy-3p|
/// experiments|experiments-registry|experiments-per-driver|experiments-sol|experiments-delta-colors|
/// duration|duration-partial|duration-unavailable|duration-empty|
/// experiments-duration|experiments-duration-unavailable|experiments-duration-loading|
/// experiments-duration-failed|
/// top-runs|credit-row|work-item-cost|
/// by-stage|by-stage-empty|by-stage-partial|by-stage-drivers|
/// by-stage-unmeasured|by-stage-early`
/// selects which screenshot to take; default is `tree`. The Over time and
/// Experiments scenes use a taller window so cards fit without scrolling.
/// `work-item-cost` captures the work-item cost section alone, for the item
/// named by `--capture-work-item-id <id>`, with the estimate on.
@MainActor
enum TokenUsageCapture {
    private static var window: NSWindow?
    static var enabled: Bool {
        BossCaptureArgs.shared.isCaptureMode && CommandLine.arguments.contains("--capture-token-usage")
    }

    // The command-line WindowGroup can fail to mount on macOS. Share the
    // app's actual model even when its view task never reaches the delegate.
    static let model = ChatViewModel(paths: BossEnginePaths.production())

    static var scene: TokenUsageCaptureScene {
        parseScene(from: CommandLine.arguments) ?? .tree
    }

    nonisolated static func parseScene(from arguments: [String]) -> TokenUsageCaptureScene? {
        var i = 1
        while i < arguments.count {
            let arg = arguments[i]
            if arg == "--capture-token-usage-scene", i + 1 < arguments.count {
                return TokenUsageCaptureScene(rawValue: arguments[i + 1])
            }
            if arg.hasPrefix("--capture-token-usage-scene=") {
                let value = String(arg.dropFirst("--capture-token-usage-scene=".count))
                return TokenUsageCaptureScene(rawValue: value)
            }
            i += 1
        }
        return nil
    }

    nonisolated static func parseWorkItemId(from arguments: [String]) -> String? {
        guard let index = arguments.firstIndex(of: "--capture-work-item-id"), index + 1 < arguments.count else {
            return nil
        }
        return arguments[index + 1]
    }

    static func schedule(to path: String, after delay: TimeInterval) {
        guard BossEnginePaths.isIsolatedInstance else {
            fputs("token-usage capture requires an isolated socket\n", stderr)
            exit(1)
        }
        if let variant = CommandLine.arguments.first(where: { $0.hasPrefix("--capture-bedrock=") }) {
            TokenUsageBedrockCapture.schedule(to: path, after: delay, variant: String(variant.dropFirst("--capture-bedrock=".count)))
            return
        }
        let captureScene = Self.scene
        if captureScene == .topRuns, CommandLine.arguments.contains("--capture-unmeasured") {
            TokenUsageTopRunsCapture.schedule(to: path, after: delay)
            return
        }
        if captureScene.isByStage {
            scheduleByStageFixture(to: path, after: delay, scene: captureScene)
            return
        }
        if captureScene == .experimentsLoading {
            scheduleExperimentLoading(to: path, after: delay)
            return
        }
        if captureScene == .experimentsDeltaColors {
            scheduleDeltaColorFixture(to: path, after: delay)
            return
        }
        if captureScene.isDurationFixture {
            scheduleDurationFixture(to: path, after: delay, scene: captureScene)
            return
        }
        if captureScene == .experimentsDuration || captureScene == .experimentsDurationUnavailable
            || captureScene == .experimentsDurationLoading || captureScene == .experimentsDurationFailed
        {
            scheduleExperimentDurationFixture(to: path, after: delay, scene: captureScene)
            return
        }
        if captureScene == .overTimeAgy3p {
            scheduleAgy3pSeriesFixture(to: path, after: delay)
            return
        }
        model.startIfNeeded()
        if captureScene == .workItemCost {
            scheduleWorkItemCost(to: path, after: delay)
            return
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            let height: CGFloat
            if captureScene.isOverTime {
                height = 1200
            } else if captureScene.isExperiments {
                height = (captureScene == .experimentsPerDriver || captureScene == .experimentsDeltaColors) ? 1350 : 1080
            } else {
                height = 720
            }
            let width: CGFloat = captureScene == .creditRow ? 2000 : 1180
            let captureWindow = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: width, height: height),
                styleMask: [.titled, .closable, .resizable],
                backing: .buffered,
                defer: false
            )
            captureWindow.title = "Token Usage [agent capture]"
            captureWindow.contentView = NSHostingView(
                rootView: TokenUsageWindow(chatModel: model, captureScene: captureScene)
            )
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            Task { @MainActor in
                for _ in 0..<150 {
                    let ready: Bool
                    let failure: String?
                    if captureScene.isOverTime {
                        ready = model.tokenUsageSeries.report != nil
                        failure = model.tokenUsageSeries.error
                    } else if captureScene == .experimentsRegistry {
                        let expectedFirst = ExperimentComparisonBuilder.pickerOptions(
                            registered: model.experimentRegistry.entries,
                            finished: model.experimentRegistry.finished,
                            observed: []
                        ).first?.target.experimentKey
                        ready = expectedFirst != nil
                            && model.experimentOutcomes.report?.outcomes.experiment == expectedFirst
                            && model.experimentOutcomes.report != nil
                        failure = model.experimentRegistry.error ?? model.experimentOutcomes.error
                    } else if captureScene == .experimentsSol {
                        ready = model.solComparison.report != nil && model.experimentRegistry.entries != nil
                        failure = model.solComparison.error ?? model.experimentRegistry.error
                    } else if captureScene.isExperiments {
                        ready = model.experimentUsage.report != nil
                            && model.experimentOutcomes.report?.outcomes.experiment == "batched_search"
                        failure = model.experimentUsage.error ?? model.experimentOutcomes.error
                    } else if captureScene == .topRuns {
                        // The Breakdown rows feed the run inspector the ranking opens.
                        ready = model.topRuns.report != nil && model.tokenUsage.report != nil
                        failure = model.topRuns.error ?? model.tokenUsage.error
                    } else {
                        ready = model.tokenUsage.report != nil
                        failure = model.tokenUsage.error
                    }
                    if ready {
                        try? await Task.sleep(nanoseconds: 250_000_000)
                        if ![.toolCounts, .toolBytes, .toolTime].contains(captureScene) {
                            expandOutlines(in: captureWindow.contentView)
                        }
                        // Charts lay out a beat after the data arrives.
                        try? await Task.sleep(nanoseconds: captureScene.isOverTime ? 1_000_000_000 : 150_000_000)
                        do {
                            try BossWindowCapture.captureWindow(captureWindow, to: path)
                            NSApp.terminate(nil)
                            return
                        } catch {
                            fputs("token-usage capture failed: \(error)\n", stderr)
                            exit(1)
                        }
                    }
                    if let error = failure, !ready {
                        fputs("token-usage capture failed: \(error)\n", stderr)
                        exit(1)
                    }
                    try? await Task.sleep(nanoseconds: 100_000_000)
                }
                fputs("token-usage capture did not receive a usage reply\n", stderr)
                exit(1)
            }
        }
    }

    /// Host the whole Token Usage window on the By stage tab with a fixture
    /// reply seeded into the model. No engine is connected, so the window does
    /// not request anything and the fixture stays on screen.
    private static func scheduleByStageFixture(
        to path: String,
        after delay: TimeInterval,
        scene: TokenUsageCaptureScene
    ) {
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            let appearance = parseAppearance(from: CommandLine.arguments)
            NSApp.appearance = appearance
            let variant: TokenUsageByStageFixtures.Variant
            switch scene {
            case .byStageEmpty: variant = .empty
            case .byStagePartial: variant = .partial
            case .byStageUnmeasured: variant = .unmeasured
            case .byStageEarly: variant = .early
            default: variant = .complete
            }
            model.tokenUsageStageBreakdown.report = TokenUsageByStageFixtures.report(variant)
            model.tokenUsageStageBreakdown.receivedAt = Date()
            let height: CGFloat
            switch scene {
            case .byStageEmpty, .byStageUnmeasured: height = 420
            case .byStageDrivers: height = 1020
            default: height = 860
            }
            let captureWindow = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 1180, height: height),
                styleMask: [.titled, .closable, .resizable],
                backing: .buffered,
                defer: false
            )
            captureWindow.title = "Token Usage [agent capture]"
            captureWindow.appearance = appearance
            captureWindow.contentView = NSHostingView(
                rootView: TokenUsageWindow(chatModel: model, captureScene: scene)
            )
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            Task { @MainActor in
                try? await Task.sleep(nanoseconds: 500_000_000)
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("token-usage by-stage capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        }
    }

    private static func scheduleExperimentLoading(to path: String, after delay: TimeInterval) {
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            let captureWindow = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 900, height: 500),
                styleMask: [.titled, .closable], backing: .buffered, defer: false
            )
            captureWindow.title = "Token Usage [agent capture]"
            captureWindow.contentView = NSHostingView(rootView: TokenUsageExperimentsView(
                snapshot: nil, loading: true, connected: true,
                onDrillDown: { _, _ in }, onJumpToOverTime: { _ in }
            ))
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("experiment loading capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    /// Host the Over time charts with a fixture series so `agy-3p` labelling
    /// and the subscription USD note can be captured without live runs.
    private static func scheduleAgy3pSeriesFixture(to path: String, after delay: TimeInterval) {
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            let appearance = parseAppearance(from: CommandLine.arguments)
            NSApp.appearance = appearance
            let captureWindow = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 1180, height: 1200),
                styleMask: [.titled, .closable, .resizable],
                backing: .buffered,
                defer: false
            )
            captureWindow.title = "Token Usage [agent capture]"
            captureWindow.appearance = appearance
            var report = quotaFixtureReport()
            if CommandLine.arguments.contains("--capture-bucket-hover") {
                report.spansCaptureBoundary = true
                report.captureStartEpochS = report.sinceEpochS + 12 * 3600
            }
            if CommandLine.arguments.contains("--capture-quota-local-days") {
                report = quotaLocalDayFixture(report)
            } else if CommandLine.arguments.contains("--capture-local-days") {
                report.timeZone = TimeZone.current.identifier
                let start = UsageSeriesGeometry.plotDate(
                    Date(timeIntervalSince1970: TimeInterval(report.sinceEpochS)), in: .current
                )
                report.sinceEpochS = Int64(start.timeIntervalSince1970)
                report.untilEpochS = Int64(Calendar.current.dateInterval(of: .day, for: start)!.end.timeIntervalSince1970)
                report.buckets[0].startEpochS = report.sinceEpochS
            }
            let quotaState = quotaHistoryState()
            captureWindow.contentView = NSHostingView(
                rootView: TokenUsageOverTimeView(
                    report: report,
                    loading: false,
                    estimateUsd: true,
                    connected: true,
                    requestedGroupBy: .driver,
                    initial: TokenUsageOverTimeInitial(
                        workMetric: CommandLine.arguments.contains("--capture-local-days") ? .distinctPrs : nil,
                        tokensByClass: false,
                        hover: TokenUsageHover(bucketIndex: 0, card: CommandLine.arguments.contains("--capture-local-days") ? .work : (CommandLine.arguments.contains("--capture-bucket-hover") ? .tokens : .usd)),
                        quotaDriver: quotaState == "codex" ? "codex" : nil
                    )
                )
                .frame(width: 1180, height: 1200)
                .background(Color(nsColor: .windowBackgroundColor))
            )
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            Task { @MainActor in
                try? await Task.sleep(nanoseconds: 1_000_000_000)
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("token-usage capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        }
    }

    nonisolated static func agy3pFixtureReport() -> TokenUsageSeriesReport {
        let day: Int64 = 86_400
        let start: Int64 = 1_793_577_600
        func cell(
            _ group: String,
            tokens: Int64,
            usd: Double?,
            usdPartial: Bool
        ) -> UsageCell {
            UsageCell(
                distinctPrs: 1,
                executionsCompleted: 1,
                group: group,
                measurement: CostMeasurement(
                    usageUnavailable: [],
                    tokensPartial: group == "agy-3p",
                    agentActiveMs: 3_600_000,
                    cacheCreationTokens: group == "agy-3p" ? nil : 100,
                    cacheReadTokens: 200,
                    estimatedUsdPartial: usdPartial,
                    inputTokens: 400,
                    outputTokens: 300,
                    runsMeasured: 2,
                    runsTotal: 2,
                    runsUnmeasured: 0,
                    runsZero: 0,
                    totalTokens: tokens,
                    subscriptionEstimatedUsd: group == "agy-3p" ? usd : nil,
                    estimatedUsd: usd
                ),
                ratios: UsageRatios(tokensPerActiveHour: Double(tokens), tokensPerRun: Double(tokens) / 2),
                tasksCompleted: 1,
                tasksCompletedCost: .empty,
                shareOfBucketTotalTokens: tokens == 1_200 ? 0.55 : 0.45
            )
        }
        let claude = cell("claude", tokens: 1_200, usd: 1.5, usdPartial: false)
        let agy3p = cell("agy-3p", tokens: 1_000, usd: 0.8, usdPartial: false)
        return TokenUsageSeriesReport(
            bucketSecs: day,
            bucketWidth: .day,
            captureStartEpochS: start,
            coverage: UsageSeriesCoverage(
                byCaveat: [],
                notes: [],
                runsExcludedFromActiveHour: 0,
                dataFromEpochS: start,
                dimensionFromEpochS: start
            ),
            generatedAtEpochS: start + day,
            sinceEpochS: start,
            spansCaptureBoundary: false,
            untilEpochS: start + day,
            buckets: [
                UsageBucket(startEpochS: start, cells: [claude, agy3p]),
            ],
            groups: ["claude", "agy-3p"],
            pricingGaps: [],
            groupBy: .driver,
            groupLabels: ["claude": "claude", "agy-3p": "agy-3p"]
        )
    }

    /// Host the duration detail with a fixture report so coverage, mixed
    /// drivers, sleep uncertainty and long durations can be captured without
    /// a live engine.
    private static func scheduleDurationFixture(
        to path: String,
        after delay: TimeInterval,
        scene: TokenUsageCaptureScene
    ) {
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            let appearance = parseAppearance(from: CommandLine.arguments)
            NSApp.appearance = appearance
            let report: ExecutionDurationReport?
            switch scene {
            case .duration: report = TokenUsageDurationFixtures.mixedDriversReport()
            case .durationPartial: report = TokenUsageDurationFixtures.partialCoverageReport()
            case .durationEmpty: report = TokenUsageDurationFixtures.emptySamplesReport()
            default: report = nil
            }
            // Omitted-report is one disclosure line plus a short reason. A
            // 900pt canvas is almost all window background and fails the
            // capture blank-image check (~1% non-blank). Keep this tight.
            let height: CGFloat = report == nil ? 120 : 900
            let captureWindow = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 1180, height: height),
                styleMask: [.titled, .closable, .resizable],
                backing: .buffered,
                defer: false
            )
            captureWindow.title = "Token Usage duration [agent capture]"
            captureWindow.appearance = appearance
            captureWindow.contentView = NSHostingView(
                rootView: TokenUsageDurationDetailView(report: report, initiallyExpanded: true)
                    .frame(width: 1180, height: height, alignment: .top)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            Task { @MainActor in
                try? await Task.sleep(nanoseconds: 250_000_000)
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("token-usage duration capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        }
    }

    private static func scheduleExperimentDurationFixture(
        to path: String,
        after delay: TimeInterval,
        scene: TokenUsageCaptureScene
    ) {
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            let appearance = parseAppearance(from: CommandLine.arguments)
            NSApp.appearance = appearance
            let availability: ExperimentDurationAvailability
            switch scene {
            case .experimentsDuration:
                availability = .reported(TokenUsageDurationFixtures.experimentOutcomes())
            case .experimentsDurationLoading:
                availability = .loading
            case .experimentsDurationFailed:
                availability = .failed("engine unavailable")
            default:
                availability = .olderEngine
            }
            // Host the duration card itself. The full Experiments tab puts this
            // below usage and outcomes, so a window-sized grab would miss
            // driver/arm rows and guardrails. Omitted-report is a short card.
            let height: CGFloat = availability.outcomes == nil ? 260 : 1400
            let captureWindow = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 1180, height: height),
                styleMask: [.titled, .closable, .resizable],
                backing: .buffered,
                defer: false
            )
            captureWindow.title = "Token Usage experiment duration [agent capture]"
            captureWindow.appearance = appearance
            captureWindow.contentView = NSHostingView(
                rootView: TokenUsageExperimentDurationView(availability: availability)
                    .padding(14)
                    .frame(width: 1180, height: height, alignment: .top)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            Task { @MainActor in
                try? await Task.sleep(nanoseconds: 250_000_000)
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("token-usage experiment duration capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        }
    }

    nonisolated private static func quotaHistoryState() -> String {
        let prefix = "--capture-quota-history="
        guard let argument = CommandLine.arguments.first(where: { $0.hasPrefix(prefix) }) else {
            return ""
        }
        return String(argument.dropFirst(prefix.count))
    }

    nonisolated private static func quotaFixtureReport() -> TokenUsageSeriesReport {
        let state = quotaHistoryState()
        guard !state.isEmpty else { return agy3pFixtureReport() }
        return TokenUsageQuotaCapture.report(agy3pFixtureReport(), state: state)
    }

    /// Day-width quota fixture for checking that the quota card shares the
    /// report zone's local calendar days with the other Over time cards.
    nonisolated private static func quotaLocalDayFixture(_ original: TokenUsageSeriesReport) -> TokenUsageSeriesReport {
        var report = original
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = .current
        let firstDay = calendar.date(from: DateComponents(year: 2026, month: 3, day: 8))!
        func dayStart(_ index: Int) -> Int64 {
            Int64(calendar.date(byAdding: .day, value: index, to: firstDay)!.timeIntervalSince1970)
        }
        report.timeZone = TimeZone.current.identifier
        report.bucketWidth = .day
        report.bucketSecs = 86_400
        report.sinceEpochS = dayStart(0) + 2700
        report.untilEpochS = dayStart(6)
        let cells = original.buckets.first?.cells ?? []
        report.buckets = (0..<6).map { UsageBucket(startEpochS: dayStart($0), cells: cells) }
        report.quotaBuckets = report.quotaBuckets.enumerated().map { index, bucket in
            var bucket = bucket
            bucket.startEpochS = dayStart(index % 6)
            return bucket
        }
        return report
    }

    private static func qualificationCaptureSnapshot() -> ExperimentComparisonSnapshot {
        var snapshot = ExperimentComparisonBuilder.previewSnapshotForHealth()
        let cutoff = "2026-12-03T17:50:39Z"
        snapshot.health?.overall.arms[0].guardrailProjection = ExperimentGateProjection(
            requiredPerArm: 40, unit: "qualifying events", observed: 0, observedUnknown: true,
            notProjectedReason: "qualification not recorded before \(cutoff); select a window after measurement began with --since"
        )
        snapshot.notes = ["Launch-time eligibility in sample health is recorded per run since \(cutoff) (qualification not recorded before \(cutoff))."]
        return snapshot
    }
    /// Host the PR Family Outcomes table with a fixture snapshot so delta
    /// colouring can be captured in light or dark without a live engine.
    private static func scheduleDeltaColorFixture(to path: String, after delay: TimeInterval) {
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            let appearance = parseAppearance(from: CommandLine.arguments)
            NSApp.appearance = appearance
            let captureWindow = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 1180, height: 1600),
                styleMask: [.titled, .closable, .resizable],
                backing: .buffered,
                defer: false
            )
            captureWindow.title = "PR Family Outcomes [agent capture]"
            captureWindow.appearance = appearance
            captureWindow.contentView = NSHostingView(
                rootView: TokenUsageExperimentsView(
                    snapshot: CommandLine.arguments.contains("--capture-experiment-health")
                        ? qualificationCaptureSnapshot()
                        : ExperimentComparisonBuilder.previewSnapshotForDeltaColors(),
                    loading: false,
                    connected: true,
                    initialSplitByDriver: true,
                    initialHealthExpanded: CommandLine.arguments.contains("--capture-experiment-health"),
                    onDrillDown: { _, _ in },
                    onJumpToOverTime: { _ in }
                )
                .frame(width: 1180, height: 1600)
                .background(Color(nsColor: .windowBackgroundColor))
            )
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            Task { @MainActor in
                try? await Task.sleep(nanoseconds: 250_000_000)
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("token-usage capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        }
    }

    nonisolated static func parseAppearance(from arguments: [String]) -> NSAppearance {
        var i = 1
        while i < arguments.count {
            let arg = arguments[i]
            let value: String?
            if arg == "--capture-appearance", i + 1 < arguments.count {
                value = arguments[i + 1]
            } else if arg.hasPrefix("--capture-appearance=") {
                value = String(arg.dropFirst("--capture-appearance=".count))
            } else {
                value = nil
            }
            if let value {
                switch value {
                case "dark": return NSAppearance(named: .darkAqua)!
                case "light": return NSAppearance(named: .aqua)!
                default: break
                }
            }
            i += 1
        }
        return NSAppearance(named: .aqua)!
    }

    /// The cost section on its own: a work-item inspector column's worth of
    /// width, with the estimate toggle on so the USD row is in the shot.
    private static func scheduleWorkItemCost(to path: String, after delay: TimeInterval) {
        guard let workItemId = parseWorkItemId(from: CommandLine.arguments) else {
            fputs("work-item-cost capture requires --capture-work-item-id <id>\n", stderr)
            exit(1)
        }
        // The isolated defaults suite leaves the saved Estimated USD
        // preference unchanged.
        BossDefaults.store.set(true, forKey: TokenUsageEstimatePreference.key)
        BossDefaults.store.set(true, forKey: WorkItemCostDetailsPreference.key)
        model.startIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            let captureWindow = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 420, height: 640),
                styleMask: [.titled, .closable, .resizable],
                backing: .buffered,
                defer: false
            )
            captureWindow.title = "Work item cost [agent capture]"
            captureWindow.contentView = NSHostingView(
                rootView: WorkItemCostSection(model: model, workItemId: workItemId)
                    .padding(12)
                    .frame(maxHeight: .infinity, alignment: .top)
                    .background(Color(nsColor: .windowBackgroundColor))
                    .environmentObject(model)
            )
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            Task { @MainActor in
                for _ in 0..<150 {
                    if model.workItemCosts[workItemId]?.report != nil {
                        try? await Task.sleep(nanoseconds: 400_000_000)
                        do {
                            try BossWindowCapture.captureWindow(captureWindow, to: path)
                            NSApp.terminate(nil)
                            return
                        } catch {
                            fputs("work-item-cost capture failed: \(error)\n", stderr)
                            exit(1)
                        }
                    }
                    if let error = model.workItemCosts[workItemId]?.error {
                        fputs("work-item-cost capture failed: \(error)\n", stderr)
                        exit(1)
                    }
                    try? await Task.sleep(nanoseconds: 100_000_000)
                }
                fputs("work-item-cost capture did not receive a cost reply\n", stderr)
                exit(1)
            }
        }
    }

    static func expandOutlines(in view: NSView?) {
        guard let view else { return }
        if let outline = view as? NSOutlineView {
            outline.expandItem(nil, expandChildren: true)
            return
        }
        for sub in view.subviews {
            expandOutlines(in: sub)
        }
    }
}

// MARK: - By stage fixtures

/// Representative By stage replies for captures and tests. Shaped after a
/// seven-day window; the figures are illustrative, not real spend.
enum TokenUsageByStageFixtures {
    enum Variant {
        /// Every run measured.
        case complete
        /// Unmeasured and credit-billed runs excluded, one stage a floor.
        case partial
        /// A window with no runs.
        case empty
        /// Only unmeasured and credit-billed runs: nothing was measured.
        case unmeasured
        /// A range that starts before token capture, with every driver kind.
        case early
    }

    private static let stageShares: [(stage: String, permille: Int64)] = [
        ("filed_work", 450), ("review_finding_revision", 180), ("pre_merge_review", 110),
        ("conflict_revision", 60), ("coordinator_session", 50), ("post_merge_follow_up", 40),
        ("ci_fix_revision", 27), ("post_merge_review", 23), ("review_guide", 19),
        ("review_supervisor", 16), ("progression_minted_work", 12), ("answer_agent", 8),
        ("automation_triage", 5),
    ]

    private static let defaultDriverWeights: [(driver: String, label: String, weight: Int64)] = [
        ("codex", "Codex", 45), ("agy", "Agy", 26), ("claude", "Claude", 16), ("grok", "Grok", 13),
    ]

    private static let allDriverWeights: [(driver: String, label: String, weight: Int64)] = [
        ("codex", "codex", 24), ("agy", "agy", 16), ("agy-3p", "agy-3p", 16), ("bedrock", "bedrock", 16),
        ("claude", "claude", 14), ("(none)", "not recorded", 14),
    ]

    private static func driverWeights(for stage: String) -> [(driver: String, label: String, weight: Int64)] {
        switch stage {
        case "coordinator_session":
            return [("claude", "Claude", 100)]
        case "review_guide", "review_supervisor":
            return [("claude", "Claude", 70), ("codex", "Codex", 30)]
        case "pre_merge_review":
            return [("codex", "Codex", 60), ("claude", "Claude", 25), ("agy", "Agy", 15)]
        default:
            return defaultDriverWeights
        }
    }

    private static let tokensPerPermille: Int64 = 2_000_000
    private static let usdPerMillionTokens = 3.2

    static func measurement(
        tokens: Int64,
        runs: UInt32,
        unmeasured: UInt32 = 0,
        creditBilled: UInt32 = 0,
        partialTokens: Bool = false
    ) -> CostMeasurement {
        CostMeasurement(
            usageUnavailable: [],
            tokensPartial: partialTokens,
            agentActiveMs: nil,
            cacheCreationTokens: nil,
            cacheReadTokens: nil,
            estimatedUsdPartial: false,
            inputTokens: nil,
            outputTokens: nil,
            runsMeasured: runs,
            runsTotal: runs + unmeasured + creditBilled,
            runsUnmeasured: unmeasured,
            runsZero: 0,
            totalTokens: tokens,
            estimatedUsd: Double(tokens) / 1_000_000 * usdPerMillionTokens,
            runsExcludedCreditBilled: creditBilled
        )
    }

    /// The engine's buckets for these fixture stages, with its figures spelled
    /// out: the app itself never computes them.
    private static let stageBuckets: [(bucket: String, stages: [String])] = [
        ("implementation", ["filed_work", "progression_minted_work"]),
        ("revisions", ["review_finding_revision", "conflict_revision", "ci_fix_revision"]),
        ("review", ["pre_merge_review", "post_merge_review", "review_guide", "review_supervisor"]),
        ("coordinator", ["coordinator_session"]),
        ("post-merge-follow-ups", ["post_merge_follow_up"]),
        ("other", ["answer_agent", "automation_triage"]),
    ]

    private static func buckets(_ stages: [UsageStageRow]) -> [UsageStageBucketRow] {
        let windowTokens = stages.reduce(0) { $0 + $1.measurement.totalTokens }
        return stageBuckets.compactMap { entry in
            let rows = stages.filter { entry.stages.contains($0.stage) }
            guard !rows.isEmpty else { return nil }
            let tokens = rows.reduce(0) { $0 + $1.measurement.totalTokens }
            let runs = rows.reduce(0) { $0 + $1.measurement.runsMeasured }
            return UsageStageBucketRow(
                bucket: entry.bucket,
                stages: rows.map(\.stage),
                measurement: measurement(
                    tokens: tokens,
                    runs: runs,
                    unmeasured: rows.reduce(0) { $0 + $1.measurement.runsUnmeasured },
                    creditBilled: rows.reduce(0) { $0 + $1.measurement.runsExcludedCreditBilled },
                    partialTokens: rows.contains { $0.measurement.tokensPartial }
                ),
                shareOfTotalTokens: runs > 0 && windowTokens > 0 ? Double(tokens) / Double(windowTokens) : nil
            )
        }
    }

    static func report(_ variant: Variant) -> TokenUsageStageBreakdownReport {
        let since: Int64 = 1_796_428_800
        let until: Int64 = 1_797_033_600
        if variant == .empty {
            return TokenUsageStageBreakdownReport(
                captureStartEpochS: 1_780_000_000,
                coverage: UsageCoverage(
                    runsComplete: 0, runsPartial: 0, runsTotal: 0, runsUnmeasured: 0, runsZero: 0,
                    byCaveat: [], notes: [], runsPriceable: 0
                ),
                generatedAtEpochS: until,
                overall: .empty,
                sinceEpochS: since,
                spansCaptureBoundary: false,
                truncated: false,
                untilEpochS: until,
                pricingGaps: [],
                stages: [],
                buckets: []
            )
        }
        if variant == .unmeasured {
            let nothing = measurement(tokens: 0, runs: 0, unmeasured: 5, creditBilled: 7)
            var report = Self.report(.empty)
            report.coverage.runsTotal = 5
            report.coverage.runsUnmeasured = 5
            report.coverage.runsExcludedCreditBilled = 7
            report.overall = nothing
            report.stages = [UsageStageRow(
                stage: "filed_work",
                measurement: nothing,
                drivers: [UsageStageDriverRow(driver: "kiro", label: "Kiro", measurement: nothing)]
            )]
            report.buckets = buckets(report.stages)
            return report
        }
        if variant == .early {
            var report = Self.report(.complete)
            report.sinceEpochS = report.captureStartEpochS - 86_400
            report.spansCaptureBoundary = true
            if let index = report.stages.firstIndex(where: { $0.stage == "filed_work" }) {
                let tokens = report.stages[index].measurement.totalTokens
                report.stages[index].drivers = allDriverWeights.map { weight in
                    UsageStageDriverRow(
                        driver: weight.driver,
                        label: weight.label,
                        measurement: measurement(tokens: tokens * weight.weight / 100, runs: 1),
                        shareOfStageTokens: Double(weight.weight) / 100
                    )
                }
            }
            return report
        }
        let partial = variant == .partial
        var stages: [UsageStageRow] = []
        let windowTokens = stageShares.reduce(0) { $0 + $1.permille } * tokensPerPermille
        for (index, entry) in stageShares.enumerated() {
            let stageTokens = entry.permille * tokensPerPermille
            let weights = driverWeights(for: entry.stage)
            let weightSum = weights.reduce(0) { $0 + $1.weight }
            var remaining = stageTokens
            var drivers: [UsageStageDriverRow] = []
            for (position, weight) in weights.enumerated() {
                let tokens = position == weights.count - 1 ? remaining : stageTokens * weight.weight / weightSum
                remaining -= tokens
                drivers.append(UsageStageDriverRow(
                    driver: weight.driver,
                    label: weight.label,
                    measurement: measurement(tokens: tokens, runs: UInt32(max(1, tokens / 40_000_000))),
                    shareOfStageTokens: Double(tokens) / Double(stageTokens)
                ))
            }
            let unmeasured: UInt32 = partial && index % 4 == 0 ? 3 : 0
            let floor = partial && entry.stage == "conflict_revision"
            stages.append(UsageStageRow(
                stage: entry.stage,
                measurement: measurement(
                    tokens: stageTokens,
                    runs: UInt32(max(1, stageTokens / 40_000_000)),
                    unmeasured: unmeasured,
                    partialTokens: floor
                ),
                drivers: drivers,
                shareOfTotalTokens: Double(stageTokens) / Double(windowTokens)
            ))
        }
        let measuredRuns = stages.reduce(0) { $0 + $1.measurement.runsMeasured }
        let unmeasured = stages.reduce(0) { $0 + $1.measurement.runsUnmeasured }
        let creditBilled: UInt32 = partial ? 12 : 0
        let overall = measurement(
            tokens: stages.reduce(0) { $0 + $1.measurement.totalTokens },
            runs: measuredRuns,
            unmeasured: unmeasured,
            creditBilled: creditBilled,
            partialTokens: partial
        )
        return TokenUsageStageBreakdownReport(
            captureStartEpochS: 1_780_000_000,
            coverage: UsageCoverage(
                runsComplete: measuredRuns,
                runsPartial: 0,
                runsTotal: overall.runsTotal,
                runsUnmeasured: unmeasured,
                runsZero: 0,
                byCaveat: [],
                notes: [],
                runsPriceable: measuredRuns,
                runsExcludedCreditBilled: creditBilled
            ),
            generatedAtEpochS: until,
            overall: overall,
            sinceEpochS: since,
            spansCaptureBoundary: false,
            truncated: false,
            untilEpochS: until,
            pricingGaps: [],
            stages: stages,
            buckets: buckets(stages)
        )
    }
}
