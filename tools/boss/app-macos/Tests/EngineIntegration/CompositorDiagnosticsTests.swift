import AppKit
import QuartzCore
import SwiftUI
import UpdateCore
import XCTest
@testable import Boss

@MainActor
final class CompositorDiagnosticsTests: XCTestCase {
    func testFixtureCannotPresentAWindow() {
        let window = makeWindow()
        defer { window.close() }
        window.orderFront(nil)
        window.orderFrontRegardless()
        window.makeKeyAndOrderFront(nil)
        window.order(.above, relativeTo: 0)
        XCTAssertFalse(window.isVisible)
    }

    func testInventoryFindsHiddenGroupedAnimationAndUnpathedShadow() throws {
        let window = makeWindow()
        defer { window.close() }
        let view = NSView(frame: window.contentLayoutRect)
        view.wantsLayer = true
        window.contentView = view
        let root = try XCTUnwrap(view.layer)
        root.shadowOpacity = 0.5
        root.shadowColor = NSColor.black.cgColor
        let hidden = CALayer()
        hidden.frame = root.bounds
        hidden.opacity = 0
        let child = CALayer()
        child.frame = CGRect(x: 0, y: 0, width: 10, height: 10)
        root.addSublayer(hidden)
        hidden.addSublayer(child)
        let pulse = CABasicAnimation(keyPath: "opacity")
        pulse.repeatCount = .infinity
        let group = CAAnimationGroup()
        group.animations = [pulse]
        child.add(group, forKey: "nested")
        let inventory = CompositorLayerInventory(window: window)
        let entry = try XCTUnwrap(inventory.entries.first { $0.layer === child })
        XCTAssertEqual(entry.opacity, 0)
        XCTAssertNotNil(entry.shadowAncestor)
        XCTAssertTrue(entry.owner.contains("NSView"))
        XCTAssertFalse(inventory.endlessAnimations.isEmpty)
        XCTAssertFalse(inventory.unpathedShadows.isEmpty)
        child.removeAllAnimations()
        root.shadowPath = CGPath(rect: root.bounds, transform: nil)
        let fixed = CompositorLayerInventory(window: window)
        XCTAssertTrue(fixed.endlessAnimations.isEmpty)
        XCTAssertTrue(fixed.unpathedShadows.isEmpty)
    }

    func testInventoryFindsTransparentUnpathedShadow() throws {
        let window = makeWindow()
        defer { window.close() }
        let view = NSView(frame: window.contentLayoutRect)
        view.wantsLayer = true
        window.contentView = view
        let root = try XCTUnwrap(view.layer)
        root.shadowOpacity = 0.5
        root.shadowColor = NSColor.black.withAlphaComponent(0).cgColor
        root.shadowRadius = 4
        XCTAssertFalse(CompositorLayerInventory(window: window).unpathedShadows.isEmpty)
        root.shadowRadius = 0
        XCTAssertTrue(CompositorLayerInventory(window: window).unpathedShadows.isEmpty)
    }

    func testExplicitShadowTracksResizeWithoutImplicitAnimation() throws {
        let view = CompositorShadowView()
        view.frame = CGRect(x: 0, y: 0, width: 100, height: 40)
        view.configure(opacity: 0.07, radius: 4, y: 1.5, cornerRadius: 12)
        view.layoutSubtreeIfNeeded()
        XCTAssertEqual(view.layer?.shadowPath?.boundingBoxOfPath, view.bounds)
        view.setFrameSize(CGSize(width: 260, height: 80))
        view.layoutSubtreeIfNeeded()
        XCTAssertEqual(view.layer?.shadowPath?.boundingBoxOfPath, view.bounds)
        XCTAssertTrue(view.layer?.animationKeys()?.isEmpty ?? true)
    }

    func testAppKitHiddenAncestorStopsAndRestoresRetainedPulse() {
        let parent = NSView()
        let symbol = ProgressSymbolView()
        parent.addSubview(symbol)
        symbol.configure(name: "person.crop.circle.fill", size: 13, weight: .semibold,
                         color: .systemBlue, pulsing: true)
        XCTAssertNotNil(symbol.layer?.animation(forKey: "progress"))
        parent.isHidden = true
        XCTAssertNil(symbol.layer?.animation(forKey: "progress"))
        parent.isHidden = false
        XCTAssertNotNil(symbol.layer?.animation(forKey: "progress"))
        parent.isHidden = true
        symbol.configure(name: "person.crop.circle.fill", size: 13, weight: .semibold,
                         color: .systemBlue, pulsing: true, suspendWhenHidden: false)
        XCTAssertNotNil(symbol.layer?.animation(forKey: "progress"))
        ProgressSymbol.dismantleNSView(symbol, coordinator: ())
        XCTAssertNil(symbol.layer?.animation(forKey: "progress"))
    }

    func testLivePulseAndVisibilitySwitchesAcrossNestedHostingGraph() async throws {
        let window = makeWindow()
        defer { window.contentView = nil; window.close() }
        let host = NSHostingView(rootView: probe(policy: CompositorPolicy(), visible: true))
        window.contentView = host
        await settle(window)
        XCTAssertTrue(inventory(window).endlessAnimations.isEmpty)
        let symbol = try XCTUnwrap(inventory(window).entries.first { $0.owner.contains("ProgressSymbolView") }?.layer)
        var policy = CompositorPolicy()
        policy.staticProgress = false
        host.rootView = probe(policy: policy, visible: true)
        await settle(window)
        XCTAssertNotNil(symbol.animation(forKey: "progress"), "Live switch must update the retained symbol")
        host.rootView = probe(policy: policy, visible: false)
        await settle(window)
        XCTAssertNil(symbol.animation(forKey: "progress"))
        XCTAssertTrue(inventory(window).endlessAnimations.isEmpty)
        policy.suspendHiddenAnimations = false
        host.rootView = probe(policy: policy, visible: false)
        await settle(window)
        XCTAssertNotNil(symbol.animation(forKey: "progress"), "Hidden-view rollback is independent of pulse rollback")
        host.rootView = probe(policy: policy, visible: true, reduceMotion: true)
        await settle(window)
        XCTAssertTrue(inventory(window).endlessAnimations.isEmpty, "Reduce Motion overrides both rollbacks")
        host.rootView = probe(policy: CompositorPolicy(), visible: true)
        await settle(window)
        XCTAssertNil(symbol.animation(forKey: "progress"))
    }

    func testRealWindowVisibleAndRetainedHiddenTreesHaveNoEndlessAnimationsOrUnpathedShadows() async throws {
        let scenario = BossIdleScenario(compositor: true)
        defer { scenario.close() }
        // Mount a running conversation before visiting other tabs.
        for surface in [BossIdleScenario.Surface.agents, .kanban, .navigator, .coordinator] {
            try await scenario.show(surface)
            await settle(scenario.window)
            assertQuietLayers(scenario.window, context: surface.rawValue)
        }
        scenario.model.setNavigationMode(.designs, refreshWorkOnEntry: false)
        await settle(scenario.window)
        assertQuietLayers(scenario.window, context: "Designs with retained Work and Agents")
        XCTAssertFalse(scenario.window.isVisible)
    }

    func testCardShadowAndPulseSwitchesAreIndependentAndReversible() async throws {
        let window = makeWindow()
        defer { window.contentView = nil; window.close() }
        let host = NSHostingView(rootView: cards(policy: CompositorPolicy()))
        window.contentView = host
        for shadows in [false, true] {
            for progress in [false, true] {
                var policy = CompositorPolicy()
                policy.explicitShadowPaths = shadows
                policy.staticProgress = progress
                host.rootView = cards(policy: policy)
                await settle(window)
                let result = inventory(window)
                XCTAssertEqual(result.unpathedShadows.isEmpty, shadows)
                XCTAssertEqual(result.endlessAnimations.isEmpty, progress)
                if shadows {
                    assertExplicitShadows(window)
                } else {
                    XCTAssertTrue(result.namedExplicitShadows.isEmpty)
                }
                print("COMPOSITOR_MATRIX explicitShadows=\(shadows) staticProgress=\(progress): endless=\(result.endlessAnimations.count), unpathed=\(result.unpathedShadows.count)")
                try saveInventory(result, name: "cards-shadows-\(shadows)-static-\(progress)")
            }
        }
        assertQuietLayers(window, context: "Both improvements restored")
    }

    func testHiddenWindowSurfacesStopAnimatingWithVisiblePulsesRestored() async throws {
        let scenario = BossIdleScenario(compositor: true)
        defer { scenario.close() }
        let flag = FeatureFlag(name: "macos_static_progress", description: "", category: "app",
            defaultEnabled: true, enabled: false, capabilityPresent: nil)
        scenario.model.applyEventForTest(.featureFlagsList(flags: [flag], experiments: []))
        for surface in [BossIdleScenario.Surface.agents, .kanban, .navigator, .coordinator] {
            try await scenario.show(surface)
            await settle(scenario.window)
            let result = inventory(scenario.window)
            let hiddenAnimations = result.entries.filter { $0.opacity == 0 }.filter { entry in
                (entry.layer.animationKeys() ?? []).contains { key in
                    entry.layer.animation(forKey: key).map(CompositorLayerInventory.isEndless) ?? false
                }
            }
            XCTAssertTrue(hiddenAnimations.isEmpty, "Hidden animations on \(surface): \(hiddenAnimations.map(\.owner))")
            try saveInventory(result, name: "visible-pulses-\(surface.rawValue)")
        }
        scenario.model.setNavigationMode(.designs, refreshWorkOnEntry: false)
        await settle(scenario.window)
        assertQuietLayers(scenario.window, context: "Designs with visible pulses restored")
    }

    func testEngineFlagSnapshotsUpdateAlreadyMountedWindow() async throws {
        let scenario = BossIdleScenario(compositor: true)
        defer { scenario.close() }
        try await scenario.show(.kanban)
        let root = scenario.window.contentView
        for enabled in [false, true] {
            let flag = FeatureFlag(name: "macos_explicit_shadow_paths", description: "", category: "app",
                defaultEnabled: true, enabled: enabled, capabilityPresent: nil)
            scenario.model.applyEventForTest(.featureFlagsList(flags: [flag], experiments: []))
            await settle(scenario.window)
            XCTAssertTrue(scenario.window.contentView === root)
            XCTAssertEqual(inventory(scenario.window).unpathedShadows.isEmpty, enabled)
            if enabled {
                assertExplicitShadows(scenario.window)
            } else {
                XCTAssertTrue(inventory(scenario.window).namedExplicitShadows.isEmpty)
            }
        }
    }

    func testCheckingToastFollowsWindowCompositorPolicyWithoutReplacingWindow() async throws {
        let defaultsName = "BossCompositorToast.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: defaultsName)!
        defer { UserDefaults.standard.removePersistentDomain(forName: defaultsName) }
        let model = ChatViewModel(socketPath: "/tmp/boss-toast-\(UUID().uuidString).sock", defaults: defaults)
        model.engine.simulateConnectedForTesting = true
        model.isConnected = true
        let updateModel = UpdateModel.placeholder()
        let window = makeWindow()
        defer { window.contentView = nil; window.close() }
        window.contentView = NSHostingView(rootView: ContentView(model: model)
            .environmentObject(model).environmentObject(updateModel))
        let root = window.contentView
        updateModel.setManualCheckFeedbackForTesting(.checking)
        await settle(window)
        XCTAssertTrue(inventory(window).endlessAnimations.isEmpty,
                      "checking toast must not spin with static progress on")
        assertExplicitShadows(window)

        model.applyEventForTest(.featureFlagsList(flags: [
            FeatureFlag(name: "macos_explicit_shadow_paths", description: "", category: "app",
                defaultEnabled: true, enabled: false, capabilityPresent: nil)
        ], experiments: []))
        await settle(window)
        XCTAssertTrue(window.contentView === root)
        XCTAssertTrue(inventory(window).namedExplicitShadows.isEmpty)
        XCTAssertFalse(inventory(window).unpathedShadows.isEmpty)

        model.applyEventForTest(.featureFlagsList(flags: [
            FeatureFlag(name: "macos_explicit_shadow_paths", description: "", category: "app",
                defaultEnabled: true, enabled: true, capabilityPresent: nil)
        ], experiments: []))
        await settle(window)
        XCTAssertTrue(window.contentView === root)
        assertExplicitShadows(window)
        XCTAssertTrue(inventory(window).unpathedShadows.isEmpty)
        XCTAssertTrue(inventory(window).endlessAnimations.isEmpty)
    }

    func testDocumentWindowRootRestoresThinkingPulseFromLiveFlags() async throws {
        let defaultsName = "BossCompositorDoc.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: defaultsName)!
        defer { UserDefaults.standard.removePersistentDomain(forName: defaultsName) }
        let model = ChatViewModel(socketPath: "/tmp/boss-doc-\(UUID().uuidString).sock", defaults: defaults)
        let window = makeWindow()
        defer { window.contentView = nil; window.close() }
        window.contentView = NSHostingView(rootView: AnimationProbe().liveCompositorPolicy(model))
        await settle(window)
        XCTAssertTrue(inventory(window).endlessAnimations.isEmpty)
        let symbol = try XCTUnwrap(inventory(window).entries.first { $0.owner.contains("ProgressSymbolView") }?.layer)
        XCTAssertNil(symbol.animation(forKey: "progress"))
        model.applyEventForTest(.featureFlagsList(flags: [
            FeatureFlag(name: "macos_static_progress", description: "", category: "app",
                defaultEnabled: true, enabled: false, capabilityPresent: nil)
        ], experiments: []))
        await settle(window)
        XCTAssertNotNil(symbol.animation(forKey: "progress"),
                        "document-window thinking pulse must follow macos_static_progress")
        XCTAssertFalse(inventory(window).endlessAnimations.isEmpty)
    }

    private func probe(policy: CompositorPolicy, visible: Bool, reduceMotion: Bool = false) -> some View {
        ParentSizedPanel(content: AnimationProbe())
            .compositorSurface(visible: true)
            .compositorSurface(visible: visible)
            .compositorPolicy(policy)
            .environment(\.compositorReduceMotion, reduceMotion)
            .opacity(visible ? 1 : 0)
    }

    private func cards(policy: CompositorPolicy) -> some View {
        CompositorStatusComponentScene.cards(state: "multiple").compositorPolicy(policy)
    }

    private func makeWindow() -> NSWindow {
        let window = CompositorTestWindow(contentRect: NSRect(x: 0, y: 0, width: 740, height: 400),
            styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        return window
    }

    private func settle(_ window: NSWindow) async {
        window.contentView?.layoutSubtreeIfNeeded()
        try? await Task.sleep(for: .milliseconds(300))
        window.contentView?.layoutSubtreeIfNeeded()
        CATransaction.flush()
    }

    private func inventory(_ window: NSWindow) -> CompositorLayerInventory {
        CompositorLayerInventory(window: window)
    }

    private func saveInventory(_ inventory: CompositorLayerInventory, name: String) throws {
        guard let directory = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] else { return }
        try inventory.write(to: "\(directory)/\(name).json")
    }

    private func assertQuietLayers(_ window: NSWindow, context: String, file: StaticString = #filePath, line: UInt = #line) {
        let result = inventory(window)
        XCTAssertFalse(result.entries.isEmpty, context, file: file, line: line)
        XCTAssertTrue(result.endlessAnimations.isEmpty,
            "\(context): \(result.endlessAnimations)", file: file, line: line)
        XCTAssertTrue(result.unpathedShadows.isEmpty,
            "\(context): \(result.unpathedShadows)", file: file, line: line)
        print("COMPOSITOR_LAYERS \(context): layers=\(result.entries.count), endless=\(result.endlessAnimations.count), unpathed=\(result.unpathedShadows.count)")
    }

    private func assertExplicitShadows(_ window: NSWindow, file: StaticString = #filePath, line: UInt = #line) {
        let named = inventory(window).namedExplicitShadows
        XCTAssertFalse(named.isEmpty, "expected Boss explicit shadow layers", file: file, line: line)
        for entry in named {
            XCTAssertGreaterThan(entry.layer.shadowOpacity, 0, file: file, line: line)
            XCTAssertNotNil(entry.layer.shadowPath, file: file, line: line)
            XCTAssertEqual(entry.layer.shadowPath?.boundingBoxOfPath, entry.layer.bounds, file: file, line: line)
        }
    }
}

private struct AnimationProbe: View, Equatable {
    var body: some View {
        HStack {
            ProgressSymbol(name: "person.crop.circle.fill", size: 13, color: .blue)
            ProgressView("Working")
            ThinkingIndicatorView()
        }
    }
}
