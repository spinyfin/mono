import AppKit
import Charts
import SwiftUI
import XCTest
@testable import Boss

private struct PlotFrames: PreferenceKey {
    static let defaultValue: [String: CGRect] = [:]

    static func reduce(value: inout [String: CGRect], nextValue: () -> [String: CGRect]) {
        value.merge(nextValue(), uniquingKeysWith: { _, new in new })
    }
}

@MainActor
final class UsageChartLayoutTests: XCTestCase {
    private func host<V: View>(_ view: V, width: CGFloat) -> NSWindow {
        let window = NSWindow(
            contentRect: CGRect(x: 0, y: 0, width: width, height: 1150),
            styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.contentView = NSHostingView(rootView: view)
        window.appearance = NSAppearance(named: .aqua)
        return window
    }

    private func settle(_ window: NSWindow) {
        for _ in 0..<12 {
            window.contentView?.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.03))
        }
        XCTAssertFalse(window.isVisible)
    }

    private func card(_ title: String, subtitle: String) -> some View {
        UsageChartCard(title: title, subtitle: subtitle) {
            if title == "Work volume" {
                Picker("Measure", selection: .constant(0)) { Text("All").tag(0) }
                    .labelsHidden().frame(width: 190)
            }
        } content: {
            Chart {
                BarMark(x: .value("Bucket", "Mon"), y: .value("Tokens", 100))
                BarMark(x: .value("Bucket", "Tue"), y: .value("Tokens", 200))
            }
            .chartOverlay { chart in
                GeometryReader { geometry in
                    if let plot = chart.plotFrame {
                        Color.clear.preference(
                            key: PlotFrames.self,
                            value: [title: geometry[plot].offsetBy(
                                dx: geometry.frame(in: .named("grid")).minX,
                                dy: geometry.frame(in: .named("grid")).minY)])
                    }
                }
            }
            .frame(height: 200)
        }
    }

    func testWrappedHeadersAlignPlotOriginsAndResize() throws {
        var frames: [String: CGRect] = [:]
        let root = GeometryReader { geometry in
            UsageChartGrid {
                Grid(alignment: .topLeading, horizontalSpacing: 12, verticalSpacing: 12) {
                    GridRow {
                        self.card("Tokens", subtitle: "Measured tokens of runs created in each bucket")
                        self.card("Work volume", subtitle: "Runs created in each bucket. Completed executions and tasks are counted when they finish.")
                    }
                }
            }
            .environment(\.usageChartColumnWidth, (geometry.size.width - 40) / 2)
            .padding(14)
            .coordinateSpace(name: "grid")
            .onPreferenceChange(PlotFrames.self) { frames = $0 }
        }
        let window = host(root, width: 900)
        // Reuse the same view state so header heights must also shrink on resize.
        var origins: [CGFloat] = []
        var widths: [CGFloat] = []
        for width: CGFloat in [900, 1400, 900] {
            window.setContentSize(CGSize(width: width, height: 1150))
            settle(window)
            let left = try XCTUnwrap(frames["Tokens"])
            let right = try XCTUnwrap(frames["Work volume"])
            XCTAssertGreaterThan(left.width, 200)
            XCTAssertEqual(left.minY, right.minY, accuracy: 0.5)
            XCTAssertEqual(left.maxY, right.maxY, accuracy: 0.5)
            XCTAssertEqual(left.width, right.width, accuracy: 0.5)
            if let output = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"], let host = window.contentView, let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
                host.cacheDisplay(in: host.bounds, to: rep)
                try rep.representation(using: .png, properties: [:])?.write(to: URL(fileURLWithPath: output).appendingPathComponent("resize-\(Int(width)).png"))
            }
            print("plot at window width \(width): \(left) / \(right)")
            origins.append(left.minY)
            widths.append(left.width)
        }
        XCTAssertGreaterThan(widths[1], widths[0])
        XCTAssertLessThan(origins[1], origins[0], "Headers should shrink when less wrapping is needed")
        XCTAssertEqual(origins[0], origins[2], accuracy: 0.5)
    }

    func testPopulatedOverTimeCaptures() throws {
        for grouped in [false, true] {
            for width: CGFloat in [900, 1400] {
                let view = TokenUsageOverTimeView(
                    report: report(grouped: grouped), loading: false, estimateUsd: true, connected: true)
                    .background(Color(nsColor: .windowBackgroundColor))
                let window = host(view, width: width)
                settle(window)
                let host = try XCTUnwrap(window.contentView)
                let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
                host.cacheDisplay(in: host.bounds, to: rep)
                let png = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
                if let output = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] {
                    try png.write(to: URL(fileURLWithPath: output)
                        .appendingPathComponent("usage-\(grouped ? "grouped" : "default")-\(Int(width)).png"))
                }
            }
        }
    }

    private func report(grouped: Bool) -> TokenUsageSeriesReport {
        let start: Int64 = 1_793_577_600
        let groups = grouped ? ["codex", "claude"] : ["(all)"]
        let measurement = CostMeasurement(
            usageUnavailable: [], tokensPartial: false, agentActiveMs: 3_600_000,
            cacheCreationTokens: 100, cacheReadTokens: 200, estimatedUsdPartial: false,
            inputTokens: 400, outputTokens: 300, runsMeasured: 2, runsTotal: 2,
            runsUnmeasured: 0, runsZero: 0, totalTokens: 1000, estimatedUsd: 0.2)
        return TokenUsageSeriesReport(
            bucketSecs: 86400, bucketWidth: .day, captureStartEpochS: start,
            coverage: UsageSeriesCoverage(byCaveat: [], notes: [], runsExcludedFromActiveHour: 0),
            generatedAtEpochS: start + 5 * 86400, sinceEpochS: start, spansCaptureBoundary: false,
            untilEpochS: start + 5 * 86400,
            buckets: (0..<5).map { day in
                UsageBucket(startEpochS: start + Int64(day) * 86400, cells: groups.map { group in
                    UsageCell(
                        distinctPrs: 1, executionsCompleted: 2, group: group, measurement: measurement,
                        ratios: UsageRatios(tokensPerRun: Double(500 + day * 50)), tasksCompleted: 1,
                        tasksCompletedCost: measurement, shareOfBucketTotalTokens: grouped ? 0.5 : 1)
                })
            }, groups: groups, pricingGaps: [], groupBy: grouped ? .driver : nil)
    }
}
