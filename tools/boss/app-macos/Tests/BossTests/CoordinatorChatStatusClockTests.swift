import AppKit
import Combine
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatStatusClockTests: XCTestCase {
    func testClockUpdatesDuringParentChangesAndStopsAfterUnmount() throws {
        let model = StatusClockFixtureModel()
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 240, height: 100),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer {
            window.contentView = nil
            window.close()
        }
        var host: NSHostingView<StatusClockFixtureView>? = NSHostingView(rootView: StatusClockFixtureView(model: model))
        window.contentView = host
        host?.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.2))
        model.dates.removeAll()
        model.secondDates.removeAll()
        for index in 0..<50 {
            model.text = "Streaming update \(index)"
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
        XCTAssertGreaterThanOrEqual(model.dates.count, 2, "The status clock must keep ticking while its parent updates")
        let first = try XCTUnwrap(model.dates.first)
        let last = try XCTUnwrap(model.dates.last)
        XCTAssertGreaterThan(last, first)
        XCTAssertEqual(model.dates, model.secondDates,
                       "Mounted statuses must receive the same tick, rather than staggered row timers")

        window.contentView = nil
        host = nil
        RunLoop.current.run(until: Date().addingTimeInterval(0.2))
        let probe = try AppIdleMeasurement()
        RunLoop.current.run(until: Date().addingTimeInterval(1.2))
        let result = try probe.finish()
        XCTAssertEqual(result["chat_agent_clock_tick", default: 0], 0, "Unmounting must cancel the clock")
    }

    func testEngineFlagRollsBackInExistingModel() {
        let app = ComponentCaptureContext.makeDisconnectedModel()
        XCTAssertTrue(app.coordinatorChat.usesAgentStatusClock)
        let flag = FeatureFlag(name: CoordinatorChatClockPolicy.featureFlag,
            description: "Agent status clock", category: "app", defaultEnabled: true,
            enabled: false, capabilityPresent: nil)
        app.applyEventForTest(.featureFlagsList(flags: [flag], experiments: []))
        XCTAssertFalse(app.coordinatorChat.usesAgentStatusClock)
        app.applyEventForTest(.featureFlagSet(name: flag.name, enabled: true))
        XCTAssertTrue(app.coordinatorChat.usesAgentStatusClock)
    }
}

@MainActor
private final class StatusClockFixtureModel: ObservableObject {
    @Published var text = "Initial status"
    var dates: [Date] = []
    var secondDates: [Date] = []
}

private struct StatusClockFixtureView: View {
    @ObservedObject var model: StatusClockFixtureModel

    var body: some View {
        VStack {
            Text(model.text)
            CoordinatorChatStatusClock { date in
                Text(date, format: .dateTime.hour().minute().second())
                    .onAppear { model.dates.append(date) }
                    .onChange(of: date) { _, next in model.dates.append(next) }
            }
            CoordinatorChatStatusClock { date in
                Text(date, format: .dateTime.hour().minute().second())
                    .onAppear { model.secondDates.append(date) }
                    .onChange(of: date) { _, next in model.secondDates.append(next) }
            }
        }
    }
}
