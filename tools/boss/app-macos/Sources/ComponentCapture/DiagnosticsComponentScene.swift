import SwiftUI

/// The Diagnostics window's Events and Logs tabs, rendered without launching `Boss.app`.
@MainActor
enum DiagnosticsComponentScene {
    static let defaultSize = CGSize(width: 960, height: 520)

    static let scene = ComponentCaptureScene(
        name: "diagnostics",
        summary: "Diagnostics window: Events and Logs tabs",
        defaultSize: defaultSize,
        states: ["events", "logs"],
        makeView: { context in
            AnyView(makeView(state: context.state ?? "events", size: context.size))
        }
    )

    /// Invented entries: a capture never reads the machine's logs.
    static var logFixture: [LogEntry] {
        let base: Int64 = 1_790_000_000_000
        let rows: [(LogSource, LogLevel, String, String)] = [
            (.engine, .info, "boss_engine::dispatch", "Started work on an example task"),
            (.dispatch, .info, "dispatch/worker_spawned", "worker_spawned → ok"),
            (.engine, .warn, "boss_engine::merge_poller", "Example repository did not answer; will retry"),
            (.app, .info, "dev.example.boss/board", "Board loaded 12 items"),
            (.engine, .error, "boss_engine::ci_watch", "Example check failed on the sample branch"),
        ]
        return rows.enumerated().map { index, row in
            LogEntry(
                timestampMs: base - Int64(index) * 1_000, source: row.0, level: row.1,
                message: row.3, target: row.2, fields: [:])
        }
    }

    static func makeView(state: String, size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let content: AnyView
        switch state {
        case "logs":
            content = AnyView(LogViewer(fixtureEntries: logFixture))
        default:
            content = AnyView(WindowScopedContent(model: model) { ActivityLogView() })
        }
        return content
            .frame(width: size.width, height: size.height)
            .background(Color(nsColor: .windowBackgroundColor))
    }
}
