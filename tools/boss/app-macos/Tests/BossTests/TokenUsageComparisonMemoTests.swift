import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// The Experiments tab builds its comparison only when an input changes, and
/// the window ignores model publishes it does not render.
@MainActor
final class TokenUsageComparisonMemoTests: XCTestCase {
    private var model: ChatViewModel!

    override func setUp() {
        super.setUp()
        model = ChatViewModel(socketPath: "/tmp/boss-comparison-memo-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { _ in }
    }

    override func tearDown() {
        model.applyEventForTest(.disconnected)
        model.engine.outboundRecorder = nil
        model = nil
        super.tearDown()
    }

    func testHostedWindowRebuildsOnlyWhenAComparisonInputChanges() throws {
        let memo = ExperimentComparisonMemo()
        let host = NSHostingView(rootView: TokenUsageWindow(
            chatModel: model,
            captureScene: .experiments,
            comparisonMemo: memo
        ))
        host.frame = NSRect(x: 0, y: 0, width: 1180, height: 900)
        let window = NSWindow(contentRect: host.frame, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.alphaValue = 0
        WindowVisibility.testOcclusionVisible = true
        defer { WindowVisibility.resetTestOverrides() }
        window.orderBack(nil)
        defer { window.close() }

        // Appearing sends the outcomes request this reply answers.
        settle(host) { self.model.experimentOutcomes.pendingRequestId != nil }
        let requestId = try XCTUnwrap(model.experimentOutcomes.pendingRequestId)
        model.receiveExperimentOutcomes(try report(masterSwitchOn: true), requestId: requestId)
        settle(host) { memo.buildCount > 0 }
        settle(host)
        XCTAssertEqual(memo.buildCount, 1)

        let lookups = memo.lookupCount
        model.engineMetrics = []
        model.workErrorMessage = "unrelated"
        model.featureFlags = []
        // Re-publishing an equal value of a rendered property is also ignored.
        model.experimentRegistry = model.experimentRegistry
        settle(host)
        XCTAssertEqual(memo.lookupCount, lookups, "unrelated publishes re-evaluated the window body")
        XCTAssertEqual(memo.buildCount, 1)

        model.experimentRegistry.masterSwitchOn = false
        settle(host) { memo.buildCount > 1 }
        XCTAssertEqual(memo.buildCount, 2)
    }

    func testMemoRebuildsForEachChangedInput() throws {
        let outcomes = try report(masterSwitchOn: true)
        func inputs(
            key: String = "batched_search",
            outcomesReport: ExperimentOutcomesReport? = nil,
            estimateUsd: Bool = false,
            driverFilter: String? = nil
        ) -> ExperimentComparisonInputs {
            .experiment(
                key: key,
                usageReport: nil,
                outcomesReport: outcomesReport ?? outcomes,
                registryEntries: outcomes.experiments,
                masterSwitchOn: true,
                estimateUsd: estimateUsd,
                driverFilter: driverFilter,
                outcomesLoading: false,
                outcomesError: nil
            )
        }

        let memo = ExperimentComparisonMemo()
        let first = memo.snapshot(for: inputs())
        XCTAssertEqual(memo.snapshot(for: inputs()), first)
        XCTAssertEqual(memo.buildCount, 1)

        let changed = [
            inputs(estimateUsd: true),
            inputs(driverFilter: "codex"),
            inputs(key: "delta_rereview"),
            inputs(outcomesReport: try report(masterSwitchOn: false)),
        ]
        for (index, next) in changed.enumerated() {
            XCTAssertEqual(memo.snapshot(for: next), next.build())
            XCTAssertEqual(memo.buildCount, index + 2)
        }
    }

    private func report(masterSwitchOn: Bool) throws -> ExperimentOutcomesReport {
        let json = """
        {
          "master_switch_on": \(masterSwitchOn),
          "experiments": [{"key":"batched_search","state":"split","splits":true}],
          "outcomes": {"experiment":"batched_search","arms":[]}
        }
        """
        return try XCTUnwrap(ExperimentOutcomesReport.parse(data: Data(json.utf8)))
    }

    /// Run the main loop until `done`, or for a fixed spell when there is
    /// nothing to wait for.
    private func settle(_ view: NSView, until done: (() -> Bool)? = nil) {
        let deadline = Date().addingTimeInterval(done == nil ? 0.3 : 5)
        while Date() < deadline {
            RunLoop.main.run(until: Date().addingTimeInterval(0.02))
            view.layoutSubtreeIfNeeded()
            if done?() == true { return }
        }
    }
}
