import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Covers the pre-merge code-review driver pair model, `ChatViewModel` event
/// and mutation handling, and the `CodeReviewDriversSection` SwiftUI control.
final class ReviewDriversTests: XCTestCase {
    func testEngineDefaultAndDecodeValidation() {
        XCTAssertEqual(ReviewDrivers.engineDefault, ReviewDrivers(first: "claude", second: "codex"))
        XCTAssertEqual(ReviewDrivers.engineDefault.drivers, ["claude", "codex"])
        XCTAssertTrue(ReviewDrivers.engineDefault.isValid)

        XCTAssertEqual(
            ReviewDrivers.decode(["drivers": ["claude", "agy"]]),
            ReviewDrivers(first: "claude", second: "agy")
        )
        XCTAssertEqual(
            ReviewDrivers.decode(["drivers": ["codex", "agy"]]),
            ReviewDrivers(first: "codex", second: "agy")
        )

        // Malformed, wrong-length, empty, and duplicate payloads must fail closed.
        XCTAssertNil(ReviewDrivers.decode([:]))
        XCTAssertNil(ReviewDrivers.decode(["drivers": ["claude"]]))
        XCTAssertNil(ReviewDrivers.decode(["drivers": ["claude", "codex", "agy"]]))
        XCTAssertNil(ReviewDrivers.decode(["drivers": ["claude", "claude"]]))
        XCTAssertNil(ReviewDrivers.decode(["drivers": ["", "codex"]]))
        XCTAssertNil(ReviewDrivers.decode(["drivers": ["claude", ""]]))
    }

    func testAvailableOptionsAndSettingPreventDuplicatesAndUnavailableDrivers() {
        let eligible = ["agy", "claude", "codex"]
        let initial = ReviewDrivers.engineDefault

        // Each slot excludes the driver currently occupying the other slot.
        XCTAssertEqual(initial.availableOptions(for: .first, eligible: eligible), ["agy", "claude"])
        XCTAssertEqual(initial.availableOptions(for: .second, eligible: eligible), ["agy", "codex"])

        // Selecting the other slot's driver is rejected.
        XCTAssertNil(initial.setting(.first, to: "codex", eligible: eligible))
        XCTAssertNil(initial.setting(.second, to: "claude", eligible: eligible))

        // Selecting an unavailable / ineligible driver is rejected.
        XCTAssertNil(initial.setting(.first, to: "grok", eligible: eligible))
        XCTAssertNil(initial.setting(.second, to: "kiro", eligible: eligible))
        XCTAssertNil(initial.setting(.second, to: "agy-3p", eligible: eligible))
        XCTAssertNil(initial.setting(.second, to: "agy", eligible: ["claude", "codex"]))

        // Every valid pair transition works.
        let claudeAgy = try? XCTUnwrap(initial.setting(.second, to: "agy", eligible: eligible))
        XCTAssertEqual(claudeAgy, ReviewDrivers(first: "claude", second: "agy"))

        let codexAgy = try? XCTUnwrap(claudeAgy?.setting(.first, to: "codex", eligible: eligible))
        XCTAssertEqual(codexAgy, ReviewDrivers(first: "codex", second: "agy"))

        XCTAssertEqual(ReviewDrivers.displayName(for: "agy"), "Antigravity")
        XCTAssertEqual(ReviewDrivers.displayName(for: "claude"), "Claude")
        XCTAssertEqual(ReviewDrivers.displayName(for: "codex"), "Codex")
        XCTAssertEqual(ReviewDrivers.displayName(for: "custom"), "custom")

        XCTAssertFalse(ReviewDrivers.canEdit(eligible: []))
        XCTAssertFalse(ReviewDrivers.canEdit(eligible: ["claude"]))
        XCTAssertFalse(ReviewDrivers.canEdit(eligible: ["claude", "claude"]))
        XCTAssertTrue(ReviewDrivers.canEdit(eligible: ["claude", "codex"]))
        XCTAssertTrue(ReviewDrivers.canEdit(eligible: eligible))
    }

    @MainActor
    func testViewModelAppliesEventsAndGuardsOutboundUpdates() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-review-drivers-\(UUID().uuidString).sock")
        var sent: [[String: Any]] = []
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { sent.append($0) }
        defer { model.engine.outboundRecorder = nil }

        // Before the engine reports eligible drivers, edits are ignored.
        XCTAssertEqual(model.reviewDrivers, .engineDefault)
        XCTAssertTrue(model.eligibleReviewDrivers.isEmpty)
        model.setReviewDriver(.second, to: "agy")
        XCTAssertEqual(model.reviewDrivers, .engineDefault)
        XCTAssertTrue(sent.isEmpty)

        // Apply engine snapshot.
        model.applyEventForTest(.reviewDriversResult(
            current: ReviewDrivers(first: "claude", second: "codex"),
            eligible: ["agy", "claude", "codex"]
        ))
        XCTAssertEqual(model.reviewDrivers, ReviewDrivers(first: "claude", second: "codex"))
        XCTAssertEqual(model.eligibleReviewDrivers, ["agy", "claude", "codex"])

        // Duplicate and ineligible edits send nothing.
        model.setReviewDriver(.first, to: "codex")
        model.setReviewDriver(.second, to: "grok")
        model.setReviewDriver(.first, to: "claude")
        XCTAssertTrue(sent.isEmpty)
        XCTAssertEqual(model.reviewDrivers, ReviewDrivers(first: "claude", second: "codex"))

        // Valid change updates optimistically and sends set_review_drivers.
        model.setReviewDriver(.second, to: "agy")
        XCTAssertEqual(model.reviewDrivers, ReviewDrivers(first: "claude", second: "agy"))
        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent[0]["type"] as? String, "set_review_drivers")
        let payloadDrivers = (sent[0]["drivers"] as? [String: Any])?["drivers"] as? [String]
        XCTAssertEqual(payloadDrivers, ["claude", "agy"])
        let rejectedID = try XCTUnwrap(model.pendingReviewDriversRequestId)

        // A matching work_error restores the confirmed pair so the same
        // value can be chosen again.
        model.applyEventForTest(.workError(message: "review_drivers: duplicate", requestId: rejectedID))
        XCTAssertEqual(model.reviewDrivers, ReviewDrivers(first: "claude", second: "codex"))
        XCTAssertEqual(model.confirmedReviewDrivers, ReviewDrivers(first: "claude", second: "codex"))
        XCTAssertNil(model.pendingReviewDriversRequestId)

        model.setReviewDriver(.second, to: "agy")
        XCTAssertEqual(model.reviewDrivers, ReviewDrivers(first: "claude", second: "agy"))
        XCTAssertEqual(sent.count, 2)
        XCTAssertEqual(sent[1]["type"] as? String, "set_review_drivers")

        // Live push from another client reconciles state.
        model.applyEventForTest(.reviewDriversResult(
            current: ReviewDrivers(first: "codex", second: "agy"),
            eligible: ["agy", "claude", "codex"]
        ))
        XCTAssertEqual(model.reviewDrivers, ReviewDrivers(first: "codex", second: "agy"))
        XCTAssertEqual(model.confirmedReviewDrivers, ReviewDrivers(first: "codex", second: "agy"))
        XCTAssertNil(model.pendingReviewDriversRequestId)
    }

    @MainActor
    func testConnectSubscribesToReviewDriversTopicAndFetchesInitialPair() {
        let model = ChatViewModel(socketPath: "/tmp/boss-review-drivers-connect-\(UUID().uuidString).sock")
        var sent: [[String: Any]] = []
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { sent.append($0) }
        defer { model.engine.outboundRecorder = nil }

        model.applyEventForTest(.connected)
        let verbs = sent.compactMap { $0["type"] as? String }
        XCTAssertTrue(verbs.contains("get_review_drivers"))
        let subscribed = Set(
            sent.filter { $0["type"] as? String == "subscribe" }
                .flatMap { ($0["topics"] as? [String]) ?? [] }
        )
        XCTAssertTrue(subscribed.contains("review.drivers"))
    }

    @MainActor
    func testSettingsSectionRendersDistinctSnapshotsForPairsAndDisabledState() throws {
        let defaultPng = try renderSection(
            pair: .engineDefault,
            eligible: ["agy", "claude", "codex"],
            outputFilename: "review-drivers-default.png"
        )
        let claudeAgyPng = try renderSection(
            pair: ReviewDrivers(first: "claude", second: "agy"),
            eligible: ["agy", "claude", "codex"],
            outputFilename: "review-drivers-claude-agy.png"
        )
        let codexAgyPng = try renderSection(
            pair: ReviewDrivers(first: "codex", second: "agy"),
            eligible: ["agy", "claude", "codex"],
            outputFilename: "review-drivers-codex-agy.png"
        )
        let loadingPng = try renderSection(
            pair: .engineDefault,
            eligible: [],
            outputFilename: "review-drivers-loading.png"
        )
        XCTAssertNotEqual(defaultPng, claudeAgyPng, "Switching Reviewer 2 to Antigravity must update the rendered section")
        XCTAssertNotEqual(claudeAgyPng, codexAgyPng, "Switching Reviewer 1 to Codex must update the rendered section")
        XCTAssertNotEqual(defaultPng, loadingPng, "Disabled loading state must visually differ from enabled pickers")
    }

    @MainActor
    private func renderSection(
        pair: ReviewDrivers,
        eligible: [String],
        outputFilename: String
    ) throws -> Data {
        let model = ChatViewModel(socketPath: "/tmp/boss-review-drivers-ui-\(UUID().uuidString).sock")
        model.reviewDrivers = pair
        model.eligibleReviewDrivers = eligible
        let view = AnyView(
            Form {
                CodeReviewDriversSection()
            }
            .formStyle(.grouped)
            .environmentObject(model)
            .frame(width: 620, height: 240)
            .background(Color(nsColor: .windowBackgroundColor))
        )
        let host = NSHostingView(rootView: view)
        host.appearance = NSAppearance(named: .aqua)
        host.frame = NSRect(x: 0, y: 0, width: 620, height: 240)
        // Grouped SwiftUI Form uses an NSTableView that only materializes rows
        // once hosted inside an NSWindow and laid out.
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 620, height: 240),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.appearance = NSAppearance(named: .aqua)
        window.contentView = host
        window.layoutIfNeeded()
        host.layoutSubtreeIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(0.05))
        host.layoutSubtreeIfNeeded()

        let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: bitmap)
        let png = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
        XCTAssertGreaterThan(png.count, 4000, "Rendered CodeReviewDriversSection PNG must contain visible content")
        if let output = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] {
            try png.write(to: URL(fileURLWithPath: output).appendingPathComponent(outputFilename))
        }
        window.contentView = nil
        return png
    }
}
