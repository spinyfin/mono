import SwiftUI

/// Renders UI Stalls (empty, populated with ongoing + resolved + expanded rows)
/// and the Feature Flags app-local section for before/after visual verification.
@MainActor
enum UIStallsComponentScene {
    static let scene = ComponentCaptureScene(
        name: "ui-stalls",
        summary: "UI Stalls viewer (empty/populated, on/off) and Feature Flags app-local section (on/off)",
        defaultSize: CGSize(width: 780, height: 520),
        states: ["empty", "empty-off", "populated", "populated-off", "feature-flags", "feature-flags-off"],
        makeView: { context in
            AnyView(makeView(state: context.state ?? "populated", size: context.size))
        }
    )

    private static let resolvedID = UUID(uuidString: "00000000-0000-0000-0000-000000000011")!

    private static func makePopulatedLog(nowMs: Int64) -> StallLog {
        let log = StallLog(directory: nil, capacity: 8)
        log.record(StallRecord(
            id: UUID(uuidString: "00000000-0000-0000-0000-000000000012")!,
            tsEpochMs: nowMs - 8_000,
            durationMs: 1742,
            heartbeatIntervalMs: 100,
            thresholdMs: 250,
            context: "Boss",
            frameAddresses: [],
            backtrace: [
                "0   SwiftUI                        0x0000000190001234 StackLayout.sizeThatFits + 128",
                "1   AttributeGraph                 0x0000000190005678 AG::Graph::UpdateStack::update + 44",
            ],
            phase: StallRecord.phaseOngoing,
            ongoing: true,
            appVersion: "1.4.0-dev-abc123",
            uptimeSecs: 412,
            screen: "work/kanban",
            panel: "kanban+coordinator-chat",
            openWindows: 2,
            chatItems: 1240,
            mountedChatRows: 34,
            agents: 4,
            tasks: 38,
            mainCpuMs: 1620,
            mainCpuPct: 93,
            loadAvg1m: 4.12,
            processors: 10
        ))
        log.record(StallRecord(
            id: resolvedID,
            tsEpochMs: nowMs - 30_000,
            durationMs: 1180,
            heartbeatIntervalMs: 100,
            thresholdMs: 250,
            context: "Boss",
            frameAddresses: [],
            backtrace: [
                "0   Boss                           0x0000000100123456 CoordinatorChatPanel.body + 84",
                "1   SwiftUI                        0x0000000190009999 ViewBodyAccessor + 20",
            ],
            phase: StallRecord.phaseResolved,
            ongoing: false,
            appVersion: "1.4.0-dev-abc123",
            uptimeSecs: 390,
            screen: "work/kanban",
            panel: "coordinator-chat",
            openWindows: 2,
            chatItems: 1240,
            mountedChatRows: 34,
            agents: 4,
            tasks: 38,
            mainCpuMs: 1090,
            mainCpuPct: 92,
            loadAvg1m: 3.45,
            processors: 10
        ))
        return log
    }

    private static func makeView(state: String, size: CGSize) -> some View {
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
        return Group {
            switch state {
            case "empty":
                UIStallsViewer(
                    log: StallLog(directory: nil, capacity: 8),
                    monitoringEnabledOverride: true
                )
            case "empty-off":
                UIStallsViewer(
                    log: StallLog(directory: nil, capacity: 8),
                    monitoringEnabledOverride: false
                )
            case "populated-off":
                UIStallsViewer(
                    log: makePopulatedLog(nowMs: nowMs),
                    initialExpanded: [resolvedID],
                    monitoringEnabledOverride: false
                )
            case "feature-flags":
                let model = ComponentCaptureContext.makeDisconnectedModel()
                FeatureFlagsViewer(
                    initialQuery: FeatureFlagFilter.Query(text: "boss."),
                    refreshOnAppear: false,
                    stallMonitoringOverride: true
                )
                .environmentObject(model)
            case "feature-flags-off":
                let model = ComponentCaptureContext.makeDisconnectedModel()
                FeatureFlagsViewer(
                    initialQuery: FeatureFlagFilter.Query(text: "boss."),
                    refreshOnAppear: false,
                    stallMonitoringOverride: false
                )
                .environmentObject(model)
            default:
                UIStallsViewer(
                    log: makePopulatedLog(nowMs: nowMs),
                    initialExpanded: [resolvedID],
                    monitoringEnabledOverride: true
                )
            }
        }
        .frame(width: size.width, height: size.height)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
