import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Offscreen light/dark renders of the PR Family Outcomes delta column so
/// better/worse colouring can be inspected without launching the live app.
@MainActor
final class TokenUsageExperimentDeltaRenderTests: XCTestCase {
    func testRendersExperimentVerdictScenarios() throws {
        let destinations = try outputDirectory()
        for scenario in ["clear", "early", "incomplete", "expanded", "inapplicable"] {
            let rep = try render(snapshot: ExperimentComparisonBuilder.previewSnapshotForVerdict(scenario),
                appearance: .aqua, healthExpanded: scenario == "expanded" || scenario == "inapplicable")
            XCTAssertFalse(isUniformlyBlank(rep), "Expected the experiment view for \(scenario)")
            let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
            try data.write(to: destinations.appendingPathComponent("experiment-\(scenario).png"))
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
