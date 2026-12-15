import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Offscreen light/dark renders of the PR Family Outcomes delta column so
/// better/worse colouring can be inspected without launching the live app.
@MainActor
final class TokenUsageExperimentDeltaRenderTests: XCTestCase {
    func testRendersStandingBalanceScenarios() throws {
        let destinations = try outputDirectory()
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        for scenario in ["multiple-warning", "single-balanced", "empty", "unknown"] {
            func group(_ key: String?, _ label: String, _ treatment: Int, _ control: Int,
                       _ p: Double?, _ warning: Bool) -> [String: Any] {
                ["key": key as Any? ?? NSNull(), "label": label,
                 "sample_ratio": ["treatment_families": treatment, "control_families": control,
                                  "expected_treatment_share": scenario == "unknown" ? 1.0 : 0.5,
                                  "two_sided_p_value": p as Any? ?? NSNull(), "warning": warning]]
            }
            var drivers: [[String: Any]] = []
            var products: [[String: Any]] = []
            switch scenario {
            case "multiple-warning":
                drivers = [group("codex", "codex", 26, 57, 0.00087755178, true),
                           group("claude", "claude", 57, 26, 0.00087755178, true)]
                products = [group("boss", "Boss", 72, 82, 0.47, false),
                            group("other", "Other repositories", 11, 1, 0.00635, true)]
            case "single-balanced":
                drivers = [group("codex", "codex", 20, 20, 1, false)]
                products = [group("boss", "Boss", 20, 20, 1, false)]
            case "unknown":
                drivers = [group(nil, "unknown", 1, 0, nil, false)]
                products = [group(nil, "unknown", 1, 0, nil, false)]
            default:
                break
            }
            func count(_ group: [String: Any], _ arm: String) -> UInt64 {
                let ratio = group["sample_ratio"] as? [String: Any]
                return UInt64(ratio?["\(arm)_families"] as? Int ?? 0)
            }
            let treatment = drivers.reduce(UInt64(0)) { $0 + count($1, "treatment") }
            let control = drivers.reduce(UInt64(0)) { $0 + count($1, "control") }
            let overall = group(nil, "overall", Int(treatment), Int(control), treatment + control > 0 ? 1 : nil, false)
            let health: [String: Any] = [
                "overall": ["sample_ratio": overall["sample_ratio"]!, "arms": [], "excluded": []],
                "by_driver": drivers.map { ["driver": $0["key"]!, "sample_ratio": $0["sample_ratio"]!, "arms": [], "excluded": []] },
                "balance": ["by_first_driver": drivers, "by_product": products]
            ]
            let comparable = treatment >= 15 && control >= 15
            let key = "ci_as_build"
            var outcomes = ExperimentOutcomes(experiment: key,
                arms: [ArmOutcomes(arm: "treatment", outcomes: FamilyOutcomeMetrics(families: treatment, mergeRate: treatment > 0 ? 0 : nil), byDriver: []),
                       ArmOutcomes(arm: "control", outcomes: FamilyOutcomeMetrics(families: control, mergeRate: control > 0 ? 0 : nil), byDriver: [])],
                comparable: comparable, minComparableFamilies: 15,
                notComparableReason: comparable ? nil : "Need 15 families per arm",
                deltas: comparable ? ExperimentOutcomeDeltas(mergeRate: 0) : nil)
            outcomes.health = try decoder.decode(ExperimentHealth.self, from: JSONSerialization.data(withJSONObject: health))
            var snapshot = ExperimentComparisonBuilder.buildExperiment(key: key, usageReport: nil,
                outcomesReport: ExperimentOutcomesReport(masterSwitchOn: true, experiments: [], outcomes: outcomes), estimateUsd: false)
            snapshot.title = "Balance: \(scenario) (synthetic fixture)"
            let rep = try render(snapshot: snapshot, appearance: .aqua, healthExpanded: true)
            XCTAssertFalse(isUniformlyBlank(rep))
            let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
            try data.write(to: destinations.appendingPathComponent("balance-\(scenario).png"))
        }
    }

    func testRendersStandingDriverDeltaSummary() throws {
        let destinations = try outputDirectory()
        for scenario in ["multiple", "single", "empty"] {
            var snapshot = ExperimentComparisonBuilder.previewSnapshotForDeltaColors()
            let stageRow = ExperimentComparisonRow(id: "stage-runs-mean-tokens", metric: "Mean tokens / primary-stage run",
                treatment: .known("80,000"), control: .known("100,000"), delta: .known("-20,000"))
            snapshot.affectedStageRunRows = [stageRow]
            for index in snapshot.driverBreakdowns.indices {
                snapshot.driverBreakdowns[index].affectedStageRunRows = [stageRow]
            }
            if scenario == "single" { snapshot.driverBreakdowns = Array(snapshot.driverBreakdowns.prefix(1)) }
            if scenario == "empty" { snapshot.driverBreakdowns = [] }
            let root = ExperimentDriverDeltaSummary(snapshot: snapshot)
                .padding(20).frame(width: 1100, height: 1000, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
            let host = NSHostingView(rootView: root)
            host.appearance = NSAppearance(named: .aqua)
            host.frame = NSRect(x: 0, y: 0, width: 1100, height: 1000)
            host.layoutSubtreeIfNeeded()
            let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: rep)
            XCTAssertFalse(isUniformlyBlank(rep))
            try XCTUnwrap(rep.representation(using: .png, properties: [:]))
                .write(to: destinations.appendingPathComponent("driver-deltas-\(scenario).png"))
            let full = try render(snapshot: snapshot, appearance: .aqua)
            try XCTUnwrap(full.representation(using: .png, properties: [:]))
                .write(to: destinations.appendingPathComponent("driver-outcomes-\(scenario).png"))
        }
    }

    /// Representative engine reply states, rendered by the production view.
    /// The Rust outcome tests verify the transitions from the same run data.
    func testRendersSettledVerdictBeforeAndAfter() throws {
        let destinations = try outputDirectory()
        let scenarios = [
            ("before-live-gap", "clear", "no_clear_difference",
             "Incomplete token coverage (treatment: 1 run unmeasured/credit-billed, 0 families unmeasured merged, 0 runs partially measured; control: 0 runs unmeasured/credit-billed, 0 families unmeasured merged, 0 runs partially measured); measured-only interval cannot establish a clear signal."),
            ("after-live-gap", "clear", "promising", ""),
            ("before-pending-threshold", "clear", "promising", ""),
            ("after-pending-threshold", "early", "too_early", ""),
        ]
        for (name, scenario, state, detail) in scenarios {
            var snapshot = ExperimentComparisonBuilder.previewSnapshotForVerdict(scenario)
            snapshot.health?.overall.verdict?.state = state
            if !detail.isEmpty { snapshot.health?.overall.verdict?.detail = detail }
            let verdict = try XCTUnwrap(snapshot.health?.overall.verdict)
            let host = NSHostingView(rootView: TokenUsageExperimentVerdictView(verdict: verdict)
                .padding(20).frame(width: 1180, height: 250, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor)))
            host.appearance = NSAppearance(named: .aqua)
            host.frame = NSRect(x: 0, y: 0, width: 1180, height: 250)
            host.layoutSubtreeIfNeeded()
            let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: rep)
            XCTAssertFalse(isUniformlyBlank(rep), "Expected the experiment view for \(name)")
            let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
            try data.write(to: destinations.appendingPathComponent("experiment-\(name).png"))
        }
    }
    func testRendersExperimentVerdictScenarios() throws {
        let destinations = try outputDirectory()
        for scenario in ["clear", "early", "incomplete", "expanded", "inapplicable"] {
            let snapshot = ExperimentComparisonBuilder.previewSnapshotForVerdict(scenario)
            let rep = try render(snapshot: snapshot,
                appearance: .aqua, healthExpanded: scenario == "expanded" || scenario == "inapplicable")
            XCTAssertFalse(isUniformlyBlank(rep), "Expected the experiment view for \(scenario)")
            let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
            try data.write(to: destinations.appendingPathComponent("experiment-\(scenario).png"))
            if ["clear", "early", "incomplete"].contains(scenario) {
                var before = snapshot
                before.health?.overall.verdict?.explanation = nil
                let beforeRep = try render(snapshot: before, appearance: .aqua, healthExpanded: false)
                XCTAssertFalse(isUniformlyBlank(beforeRep), "Expected the before experiment view for \(scenario)")
                let beforeData = try XCTUnwrap(beforeRep.representation(using: .png, properties: [:]))
                try beforeData.write(to: destinations.appendingPathComponent("experiment-\(scenario)-before.png"))
            }
        }
    }

    func testRendersBetterWorseAndNeutralDeltasInLightAndDark() throws {
        let snapshot = ExperimentComparisonBuilder.previewSnapshotForDeltaColors()
        XCTAssertEqual(snapshot.outcomeRows.first { $0.id == "outcome-merge-rate" }?.displayedDeltaTone, .better)
        XCTAssertEqual(snapshot.outcomeRows.first { $0.id == "outcome-first-ci" }?.displayedDeltaTone, .worse)
        XCTAssertEqual(snapshot.outcomeRows.first { $0.id == "outcome-tokens-per-family" }?.displayedDeltaTone, .worse)
        XCTAssertEqual(snapshot.outcomeRows.first { $0.id == "outcome-review-batches" }?.displayedDeltaTone, .neutral)
        XCTAssertEqual(snapshot.outcomeRows.first { $0.id == "outcome-revisions-per-family" }?.displayedDeltaTone, .better)

        let destinations = try outputDirectory()
        let shots: [(NSAppearance.Name, String)] = [
            (.aqua, "pr-family-outcomes-delta-light.png"),
            (.darkAqua, "pr-family-outcomes-delta-dark.png"),
        ]
        for (appearance, name) in shots {
            let rep = try render(snapshot: snapshot, appearance: appearance)
            let url = destinations.appendingPathComponent(name)
            guard let data = rep.representation(using: .png, properties: [:]) else {
                XCTFail("PNG encode failed for \(name)")
                return
            }
            try data.write(to: url)
            guard !isUniformlyBlank(rep) else {
                throw XCTSkip("render came back uniformly blank; host does not support offscreen SwiftUI rendering")
            }
        }
    }

    func testRendersEmbeddedEngineDates() throws {
        let destination = try outputDirectory()
        var snapshot = ExperimentComparisonBuilder.previewSnapshotForVerdict("early")
        snapshot.notes = [
            "Qualification not recorded before 2026-12-03T17:50:39Z; select a window after 2026-12-03T17:50:39Z.",
            "Estimated USD uses pricing table (as of 2026-12-06).",
            "No comparison is available."
        ]
        for index in snapshot.health?.overall.arms.indices ?? 0..<0 {
            snapshot.health?.overall.arms[index].guardrailProjection?.daysRemaining = nil
            snapshot.health?.overall.arms[index].guardrailProjection?.notProjectedReason = index == 0
                ? "2 runs after 2026-12-03T17:50:39Z launched without a qualification record"
                : "1 run before 2026-12-03T17:50:39Z (qualification not recorded) and 1 run after 2026-12-03T17:50:39Z launched without a qualification record"
        }
        // Keep the footer visible alongside expanded health.
        snapshot.driverBreakdowns = []
        snapshot.usageRows = []
        snapshot.outcomeRows = []
        snapshot.affectedStageRunRows = []
        let rep = try render(snapshot: snapshot, appearance: .aqua, healthExpanded: true)
        XCTAssertFalse(isUniformlyBlank(rep))
        try XCTUnwrap(rep.representation(using: .png, properties: [:]))
            .write(to: destination.appendingPathComponent("engine-dates-experiments.png"))
        var report = TokenUsageDurationFixtures.emptySamplesReport()
        report.notes = [UsageNote(code: "predicate", detail: "Predicate recording began 2026-12-03T17:50:39Z.")]
        var outcomes = TokenUsageDurationFixtures.experimentOutcomes()
        outcomes.report = report
        outcomes.groups = []
        outcomes.comparisons = []
        outcomes.exclusions = []
        let host = NSHostingView(rootView: VStack(alignment: .leading, spacing: 20) {
            TokenUsageDurationReportBody(report: report)
            TokenUsageExperimentDurationView(outcomes: outcomes)
        }
            .padding(20).frame(width: 1180, height: 1600, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor)))
        host.frame = NSRect(x: 0, y: 0, width: 1180, height: 1600)
        host.layoutSubtreeIfNeeded()
        let duration = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: duration)
        XCTAssertFalse(isUniformlyBlank(duration))
        try XCTUnwrap(duration.representation(using: .png, properties: [:]))
            .write(to: destination.appendingPathComponent("engine-dates-duration.png"))
    }

    func testRendersHourBarsInKolkata() throws {
        let previous = NSTimeZone.default
        let zone = try XCTUnwrap(TimeZone(identifier: "Asia/Kolkata"))
        NSTimeZone.default = zone
        defer { NSTimeZone.default = previous }
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = zone
        for count in [1, 3] {
            var report = TokenUsageCapture.agy3pFixtureReport()
            report.bucketWidth = .hour
            report.bucketSecs = 3600
            var cells = report.buckets[0].cells
            if count > 1 {
                for index in cells.indices {
                    cells[index].ratios.usdPerRun = cells[index].measurement.estimatedUsd.map { $0 / 2 }
                }
            }
            report.buckets = (0..<count).map { index in
                UsageBucket(startEpochS: report.sinceEpochS + Int64(index) * 3600, cells: cells)
            }
            report.untilEpochS = report.sinceEpochS + Int64(report.buckets.count) * 3600
            report.spansCaptureBoundary = count > 1
            if count > 1 { report.captureStartEpochS = report.sinceEpochS + 1800 }
            let view = TokenUsageOverTimeView(report: report, loading: false, estimateUsd: count > 1, connected: true,
                initial: TokenUsageOverTimeInitial(hover: TokenUsageHover(bucketIndex: 0, card: .tokens)))
                .environment(\.calendar, calendar).environment(\.timeZone, zone)
                .padding(20).frame(width: 1180, height: 1800, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
            let host = NSHostingView(rootView: view)
            host.frame = NSRect(x: 0, y: 0, width: 1180, height: 1800)
            host.layoutSubtreeIfNeeded()
            let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: rep)
            XCTAssertFalse(isUniformlyBlank(rep))
            try XCTUnwrap(rep.representation(using: .png, properties: [:]))
                .write(to: outputDirectory().appendingPathComponent(count == 1 ? "hour-bars-kolkata.png" : "hour-bars-kolkata-multiple.png"))
        }
    }

    private func render(
        snapshot: ExperimentComparisonSnapshot,
        appearance: NSAppearance.Name,
        healthExpanded: Bool = false
    ) throws -> NSBitmapImageRep {
        let root = TokenUsageExperimentsView(
            snapshot: snapshot,
            loading: false,
            connected: true,
            initialSplitByDriver: true,
            initialHealthExpanded: healthExpanded,
            onDrillDown: { _, _ in },
            onJumpToOverTime: { _ in }
        )
        .frame(width: 1180, height: 1600)
        .background(Color(nsColor: .windowBackgroundColor))
        let host = NSHostingView(rootView: root)
        host.appearance = NSAppearance(named: appearance)
        host.frame = NSRect(x: 0, y: 0, width: 1180, height: 1600)
        host.layoutSubtreeIfNeeded()
        let bounds = host.bounds
        guard let rep = host.bitmapImageRepForCachingDisplay(in: bounds) else {
            throw XCTSkip("bitmapImageRepForCachingDisplay returned nil")
        }
        host.cacheDisplay(in: bounds, to: rep)
        return rep
    }

    private func outputDirectory() throws -> URL {
        if let undeclared = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"], !undeclared.isEmpty {
            let url = URL(fileURLWithPath: undeclared, isDirectory: true)
            try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
            return url
        }
        let temporaryDirectory = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        )
        let dest = temporaryDirectory.appendingPathComponent(
            "boss-pr-family-outcomes-\(UUID().uuidString)",
            isDirectory: true
        )
        try FileManager.default.createDirectory(at: dest, withIntermediateDirectories: true)
        return dest
    }

    private func isUniformlyBlank(_ rep: NSBitmapImageRep) -> Bool {
        guard let bytes = rep.bitmapData, rep.samplesPerPixel >= 3 else { return true }
        var first: [UInt8]?
        for y in stride(from: 0, to: rep.pixelsHigh, by: 8) {
            for x in stride(from: 0, to: rep.pixelsWide, by: 8) {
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
