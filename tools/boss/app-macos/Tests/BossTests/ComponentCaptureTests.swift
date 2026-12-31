import AppKit
import Foundation
import XCTest
@testable import Boss

@MainActor
final class ComponentCaptureTests: XCTestCase {
    func testPlanDefaultsToLightAndDarkAndSuffixesOutputPaths() throws {
        let json = """
        {
          "timeoutSeconds": 90,
          "captures": [
            {
              "component": "work-history",
              "state": "populated",
              "output": "/tmp/work-history-populated.png",
              "size": "860x850"
            }
          ]
        }
        """
        let plan = try ComponentCapturePlan.parseJSON(data: Data(json.utf8))
        XCTAssertEqual(plan.timeout, 90)
        XCTAssertEqual(plan.entries.count, 1)

        let jobs = plan.jobs
        XCTAssertEqual(jobs.count, 2)
        XCTAssertEqual(jobs[0].component, "work-history")
        XCTAssertEqual(jobs[0].state, "populated")
        XCTAssertEqual(jobs[0].appearance, .light)
        XCTAssertEqual(jobs[0].output, "/tmp/work-history-populated-light.png")
        XCTAssertEqual(jobs[0].size, CGSize(width: 860, height: 850))

        XCTAssertEqual(jobs[1].appearance, .dark)
        XCTAssertEqual(jobs[1].output, "/tmp/work-history-populated-dark.png")
    }

    func testPlanExplicitSingleAppearanceWritesVerbatimPath() throws {
        let json = """
        {
          "captures": [
            {
              "component": "work-history",
              "state": "empty",
              "output": "/tmp/custom-name.png",
              "appearance": "dark",
              "after": 0.25,
              "expandDisclosures": true
            }
          ]
        }
        """
        let plan = try ComponentCapturePlan.parseJSON(data: Data(json.utf8))
        let jobs = plan.jobs
        XCTAssertEqual(jobs.count, 1)
        XCTAssertEqual(jobs[0].appearance, .dark)
        XCTAssertEqual(jobs[0].output, "/tmp/custom-name.png")
        XCTAssertEqual(jobs[0].after, 0.25, accuracy: 0.001)
        XCTAssertTrue(jobs[0].expandDisclosures)
    }

    func testPlanAcceptsAppearancesArrayAndDeduplicates() throws {
        let json = """
        {
          "captures": [
            {
              "component": "work-history",
              "output": "/tmp/history.png",
              "appearances": ["dark", "light", "dark"]
            }
          ]
        }
        """
        let plan = try ComponentCapturePlan.parseJSON(data: Data(json.utf8))
        let jobs = plan.jobs
        XCTAssertEqual(jobs.map(\.appearance), [.dark, .light])
        XCTAssertEqual(jobs.map(\.output), ["/tmp/history-dark.png", "/tmp/history-light.png"])
    }

    func testPlanRejectsInvalidEntries() {
        let cases: [(String, String)] = [
            (#"{"captures": []}"#, "empty"),
            (#"{"captures": [{"output": "/tmp/a.png"}]}"#, "component"),
            (#"{"captures": [{"component": "work-history"}]}"#, "output"),
            (
                #"{"captures": [{"component": "work-history", "output": "/tmp/a.png", "appearance": "light", "appearances": ["dark"]}]}"#,
                "not both"
            ),
            (
                #"{"captures": [{"component": "work-history", "output": "/tmp/a.png", "appearance": "sepia"}]}"#,
                "light"
            ),
            (
                #"{"captures": [{"component": "work-history", "output": "/tmp/a.png", "size": "bad"}]}"#,
                "WxH"
            ),
            (
                #"{"timeoutSeconds": 0, "captures": [{"component": "work-history", "output": "/tmp/a.png"}]}"#,
                "timeoutSeconds"
            ),
        ]
        for (json, expectedFragment) in cases {
            XCTAssertThrowsError(try ComponentCapturePlan.parseJSON(data: Data(json.utf8))) { error in
                XCTAssertTrue(
                    "\(error)".contains(expectedFragment),
                    "expected '\(expectedFragment)' in '\(error)' for \(json)"
                )
            }
        }
    }

    func testCLICommandParsing() {
        XCTAssertEqual(ComponentCaptureCommand.parse(["component_capture", "--list"]), .list)
        XCTAssertEqual(ComponentCaptureCommand.parse(["component_capture", "--help"]), .help)
        XCTAssertEqual(
            ComponentCaptureCommand.parse(["component_capture", "--plan", "/tmp/p.json", "--timeout=45"]),
            .runPlan(path: "/tmp/p.json", timeoutOverride: 45)
        )
        let single = ComponentCaptureCommand.parse([
            "component_capture",
            "--component=work-history",
            "--state=error",
            "--output=/tmp/err.png",
            "--appearance=both",
            "--size=800x600",
        ])
        guard case .runSingle(let entry, nil, nil) = single else {
            return XCTFail("expected .runSingle, got \(single)")
        }
        XCTAssertEqual(entry.component, "work-history")
        XCTAssertEqual(entry.state, "error")
        XCTAssertEqual(entry.appearances, [.light, .dark])
        XCTAssertEqual(entry.size, CGSize(width: 800, height: 600))
        XCTAssertEqual(
            entry.expandedJobs().map(\.output),
            ["/tmp/err-light.png", "/tmp/err-dark.png"]
        )
    }

    func testAttachFlagParsing() {
        XCTAssertEqual(
            ComponentCaptureCommand.parse([
                "component_capture", "--plan", "/tmp/p.json", "--attach", "--caption-prefix=After", "--dry-run",
            ]),
            .runPlan(
                path: "/tmp/p.json",
                timeoutOverride: nil,
                attach: ComponentCaptureAttachOptions(captionPrefix: "After", dryRun: true)
            )
        )
        for flags in [["--dry-run"], ["--caption-prefix", "After"]] {
            let command = ComponentCaptureCommand.parse(["component_capture", "--plan", "/tmp/p.json"] + flags)
            guard case .invalid = command else {
                return XCTFail("expected .invalid without --attach, got \(command)")
            }
        }
    }

    func testAttachCaptionsComeFromPlanEntryAndPrefix() throws {
        let json = """
        {
          "captures": [
            {"component": "work-history", "state": "empty", "output": "/tmp/a.png", "size": "860x850"},
            {"component": "work-history", "output": "/tmp/b.png", "appearance": "dark",
             "caption": "History with\\none row"}
          ]
        }
        """
        let plan = try ComponentCapturePlan.parseJSON(data: Data(json.utf8))
        let attachments = try ComponentCaptureAttach.attachments(for: plan.jobs, prefix: "After")
        XCTAssertEqual(attachments.map(\.path), ["/tmp/a-light.png", "/tmp/a-dark.png", "/tmp/b.png"])
        XCTAssertEqual(attachments.map(\.caption), [
            "After: work-history, empty state, 860x850 (light)",
            "After: work-history, empty state, 860x850 (dark)",
            "After: History with one row (dark)",
        ])
        XCTAssertEqual(
            ComponentCaptureAttach.caption(for: plan.jobs[2], prefix: nil),
            "History with one row (dark)"
        )
    }

    func testAttachRejectsAmbiguousOrLinkingPlans() throws {
        func jobs(_ outputs: [String]) throws -> [ComponentCaptureJob] {
            let captures = outputs.map { #"{"component": "work-history", "output": "\#($0)"}"# }
            let json = #"{"captures": [\#(captures.joined(separator: ","))]}"#
            return try ComponentCapturePlan.parseJSON(data: Data(json.utf8)).jobs
        }
        let cases: [([String], String?, String)] = [
            (["/tmp/a.png", "/tmp/b.png"], nil, "distinct 'caption'"),
            (["/tmp/a.png", "/tmp/a.png"], nil, "own 'output'"),
            (["/tmp/a.png"], "http://example.invalid/x", "URL"),
        ]
        for (outputs, prefix, expected) in cases {
            let planned = try jobs(outputs)
            XCTAssertThrowsError(try ComponentCaptureAttach.attachments(for: planned, prefix: prefix)) { error in
                XCTAssertTrue("\(error)".contains(expected), "\(error)")
            }
        }
    }

    func testAttachMarkdownListsCaptionsWithoutImagesOrLinks() {
        let block = ComponentCaptureAttach.markdownBlock(captions: ["After: one (light)", "After: one (dark)"])
        XCTAssertTrue(block.hasPrefix("## Screenshots\n"))
        XCTAssertTrue(block.contains("\n- After: one (light)\n- After: one (dark)\n"))
        XCTAssertTrue(block.contains("component_capture -- --attach"))
        XCTAssertFalse(block.contains("://"))
        XCTAssertFalse(block.contains("!["))
    }

    func testAttachListsTheStoredCaptionForAnIdenticalImage() {
        let output = Data(#"{"already_stored": true, "attachment": {"caption": "Before: x (light)"}}"#.utf8)
        XCTAssertEqual(
            ComponentCaptureAttach.listedCaption("After: x (light)", bossOutput: output),
            "After: x (light): identical image, attached as “Before: x (light)”"
        )
        XCTAssertEqual(
            ComponentCaptureAttach.listedCaption("Before: x (light)", bossOutput: output),
            "Before: x (light)"
        )
    }

    func testWorkHistorySceneBuildsEveryDocumentedState() throws {
        let scene = try XCTUnwrap(ComponentCaptureRegistry.scene(named: "work-history"))
        XCTAssertFalse(scene.states.isEmpty)
        for state in scene.states {
            let context = ComponentCaptureContext(
                state: state,
                fixtureFile: nil,
                arguments: [],
                size: scene.defaultSize,
                appearance: .light
            )
            _ = try scene.makeView(context)
        }
    }

    func testTokenUsageRoutingSceneBuildsEveryDocumentedState() throws {
        let scene = try XCTUnwrap(ComponentCaptureRegistry.scene(named: "token-usage-routing"))
        XCTAssertFalse(scene.states.isEmpty)
        for state in scene.states {
            let context = ComponentCaptureContext(
                state: state,
                fixtureFile: nil,
                arguments: [],
                size: scene.defaultSize,
                appearance: .light
            )
            _ = try scene.makeView(context)
        }
    }

    func testWorkItemRouteSceneBuildsEveryDocumentedState() throws {
        let scene = try XCTUnwrap(ComponentCaptureRegistry.scene(named: "work-item-route"))
        XCTAssertFalse(scene.states.isEmpty)
        for state in scene.states {
            let context = ComponentCaptureContext(
                state: state,
                fixtureFile: nil,
                arguments: [],
                size: scene.defaultSize,
                appearance: .light
            )
            _ = try scene.makeView(context)
        }
    }

    func testEngineHealthBannerSceneBuildsEveryDocumentedState() throws {
        let scene = try XCTUnwrap(ComponentCaptureRegistry.scene(named: "engine-health-banner"))
        XCTAssertFalse(scene.states.isEmpty)
        for state in scene.states {
            let context = ComponentCaptureContext(
                state: state,
                fixtureFile: nil,
                arguments: [],
                size: scene.defaultSize,
                appearance: .light
            )
            _ = try scene.makeView(context)
        }

        let tmpRoot = ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? "/tmp"
        let fixtureURL = URL(fileURLWithPath: tmpRoot)
            .appendingPathComponent("engine-health-banner-\(UUID().uuidString).json")
        defer { try? FileManager.default.removeItem(at: fixtureURL) }
        let fixture: [String: Any] = [
            "traffic": [
                "split": ["grok": 63, "claude": 0, "codex": 5, "agy": 16, "agy-3p": 16, "kiro": 0, "bedrock": 0],
                "effective": ["grok": 63, "claude": 0, "codex": 5, "agy": 16, "agy-3p": 16, "kiro": 0, "bedrock": 0],
                "exclusions": [],
                "all_unavailable": false,
                "custom": false,
                "levels": [
                    "claude": "off", "codex": "a_little", "grok": "a_lot",
                    "agy": "normal", "agy-3p": "normal", "kiro": "off", "bedrock": "off",
                ],
            ],
            "report": [
                "anthropic_api_key_present": true,
                "issues": [],
                "conditions": [],
                "conditions_enabled": true,
            ],
        ]
        let fixtureData = try JSONSerialization.data(withJSONObject: fixture)
        try fixtureData.write(to: fixtureURL)
        let fixtureContext = ComponentCaptureContext(
            state: nil,
            fixtureFile: fixtureURL.path,
            arguments: [],
            size: scene.defaultSize,
            appearance: .dark
        )
        _ = try scene.makeView(fixtureContext)
    }

    func testNavigatorSidebarSceneBuildsEveryDocumentedState() throws {
        let scene = try XCTUnwrap(ComponentCaptureRegistry.scene(named: "navigator-sidebar"))
        XCTAssertFalse(scene.states.isEmpty)
        for state in scene.states {
            let context = ComponentCaptureContext(
                state: state,
                fixtureFile: nil,
                arguments: [],
                size: scene.defaultSize,
                appearance: .light
            )
            _ = try scene.makeView(context)
        }
        // Fixtures switch the scene into Navigator mode. That must not
        // stick on the process defaults suite, or later kanban card tests
        // in this shard stop refreshing (hidden-while-navigator).
        let model = ChatViewModel(
            socketPath: "/tmp/boss-capture-isolation-\(UUID().uuidString).sock"
        )
        XCTAssertEqual(model.navigator.mode, .kanban)
    }

    func testWorkHistoryStateCanonicalization() {
        XCTAssertEqual(WorkHistoryComponentScene.canonicalFixtureState(from: nil), "history")
        XCTAssertEqual(WorkHistoryComponentScene.canonicalFixtureState(from: "populated"), "history")
        XCTAssertEqual(WorkHistoryComponentScene.canonicalFixtureState(from: "details"), "history-details")
        XCTAssertEqual(WorkHistoryComponentScene.canonicalFixtureState(from: "empty"), "history-empty")
        XCTAssertEqual(WorkHistoryComponentScene.canonicalFixtureState(from: "error"), "history-error")
        XCTAssertEqual(WorkHistoryComponentScene.canonicalFixtureState(from: "history-single"), "history-single")
        XCTAssertEqual(WorkHistoryComponentScene.canonicalFixtureState(from: "attempts"), "history-attempts")
        XCTAssertEqual(WorkHistoryComponentScene.canonicalFixtureState(from: "attempts-details"), "history-attempts-details")
    }

    func testDisconnectedModelNeverStarts() {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        // Run the startup that `commonInit` schedules, then ask again directly.
        RunLoop.main.run(until: Date().addingTimeInterval(0.1))
        model.startIfNeeded()
        XCTAssertFalse(model.didStart)
    }

    func testRenderRejectsUnsupportedState() throws {
        let entry = ComponentCapturePlanEntry(
            component: "work-history", state: "emtpy", output: "/tmp/unused.png",
            appearances: [.light], usesVerbatimOutputPath: true, size: nil, after: nil,
            fixtureFile: nil, arguments: [], expandDisclosures: false, includeWindowChrome: false
        )
        let job = try XCTUnwrap(entry.expandedJobs().first)
        XCTAssertThrowsError(try ComponentCaptureRenderer.render(job)) { error in
            XCTAssertTrue("\(error)".contains("no state 'emtpy'"), "\(error)")
        }
        let scene = try XCTUnwrap(ComponentCaptureRegistry.scene(named: "work-history"))
        for alias in ["history", "history-empty", "populated"] {
            XCTAssertTrue(scene.supports(state: alias), alias)
        }
        XCTAssertFalse(scene.supports(state: "history-emtpy"))
    }

    func testSampleNonBackgroundPixelsRejectsUniformAndAcceptsDarkTextOnWhite() throws {
        let uniform = try XCTUnwrap(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: 64, pixelsHigh: 64,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
        ))
        if let bytes = uniform.bitmapData {
            for i in 0..<(uniform.bytesPerRow * uniform.pixelsHigh) {
                bytes[i] = 250
            }
        }
        let uniformSample = ComponentCaptureRenderer.sampleNonBackgroundPixels(uniform)
        XCTAssertGreaterThan(uniformSample.total, 0)
        XCTAssertEqual(uniformSample.nonBackground, 0)

        // Paint a narrow strip of dark text pixels on the same near-white background.
        if let bytes = uniform.bitmapData {
            for y in 10..<20 {
                for x in 10..<30 {
                    let offset = y * uniform.bytesPerRow + x * uniform.samplesPerPixel
                    bytes[offset] = 15
                    bytes[offset + 1] = 15
                    bytes[offset + 2] = 15
                    bytes[offset + 3] = 255
                }
            }
        }
        let sparseSample = ComponentCaptureRenderer.sampleNonBackgroundPixels(uniform)
        XCTAssertGreaterThan(Double(sparseSample.nonBackground) / Double(sparseSample.total), 0.01)
    }

    func testDocumentedComponentBatchExampleLoads() throws {
        let env = ProcessInfo.processInfo.environment
        let root = try XCTUnwrap(env["TEST_SRCDIR"])
        let workspace = try XCTUnwrap(env["TEST_WORKSPACE"])
        let readmeURL = URL(fileURLWithPath: root).appendingPathComponent(workspace)
            .appendingPathComponent("tools/boss/app-macos/README.md")
        let readme = try String(contentsOf: readmeURL, encoding: .utf8)
        let harnessSection = try XCTUnwrap(
            readme.components(separatedBy: "## Component screenshot harness").dropFirst().first
        )
        let example = try XCTUnwrap(harnessSection.components(separatedBy: "```json\n").dropFirst().first)
            .components(separatedBy: "```")[0]
        let plan = try ComponentCapturePlan.parseJSON(data: Data(example.utf8), sourceLabel: "README.md")
        XCTAssertEqual(plan.entries.first?.component, "work-history")
        XCTAssertEqual(plan.entries.first?.state, "populated")
        XCTAssertEqual(plan.jobs.count, plan.entries.count * 2)
    }
}
