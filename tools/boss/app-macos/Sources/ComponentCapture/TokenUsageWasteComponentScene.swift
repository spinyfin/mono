import SwiftUI

/// The whole Token Usage window on its Waste tab, with a fixture reply seeded
/// into a disconnected model so nothing is requested.
@MainActor
enum TokenUsageWasteComponentScene {
    static let defaultSize = CGSize(width: 1180, height: 820)

    static let scene = ComponentCaptureScene(
        name: "token-usage-waste",
        summary: "Token Usage window, Waste tab",
        defaultSize: defaultSize,
        states: ["populated", "unpriced", "empty", "expanded"],
        makeView: { context in
            let model = ComponentCaptureContext.makeDisconnectedModel()
            let captureScene: TokenUsageCaptureScene
            let unpriced = context.state == "unpriced"
            switch context.state {
            case "empty": captureScene = .wasteEmpty
            case "expanded": captureScene = .wasteExpanded
            default: captureScene = .waste
            }
            BossDefaults.store.set(true, forKey: TokenUsageEstimatePreference.key)
            model.tokenUsageStageBreakdown.report = TokenUsageWasteFixtures.report(
                empty: captureScene == .wasteEmpty,
                unpriced: unpriced
            )
            model.tokenUsageStageBreakdown.receivedAt = Date()
            return AnyView(
                TokenUsageWindow(chatModel: model, captureScene: captureScene)
                    .frame(width: context.size.width, height: context.size.height)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )
}

/// Engine-shaped fixture replies for the Waste tab. The shares follow a
/// seven-day audit of real usage; the cards are invented.
@MainActor
enum TokenUsageWasteFixtures {
    static func report(empty: Bool, unpriced: Bool = false) -> TokenUsageStageBreakdownReport {
        var report = TokenUsageByStageFixtures.report(empty ? .empty : .partial)
        if unpriced {
            report = TokenUsageUnpricedFixtures.apply(to: report)
        }
        let windowTokens = report.overall.totalTokens

        func measurement(permille: Int64, runs: UInt32) -> CostMeasurement {
            TokenUsageByStageFixtures.measurement(tokens: windowTokens * permille / 1000, runs: runs)
        }
        func share(_ permille: Int64) -> Double? {
            permille > 0 ? Double(permille) / 1000 : nil
        }
        func category(
            _ id: String,
            _ label: String,
            _ note: String,
            permille: Int64,
            runs: UInt32,
            soft: Bool = false
        ) -> UsageWasteCategoryRow {
            UsageWasteCategoryRow(
                id: id,
                label: label,
                note: note,
                soft: soft,
                measurement: measurement(permille: permille, runs: runs),
                shareOfTotalTokens: share(permille),
                endReasons: [],
                items: [],
                itemsTotal: 0
            )
        }

        let spend: [(permille: Int64, runs: UInt32)] = empty
            ? Array(repeating: (0, 0), count: 6)
            : [(103, 41), (37, 12), (17, 9), (5, 4), (24, 14), (8, 5)]
        var categories = [
            category(
                "failed_executions", "Failed / abandoned / cancelled executions",
                "Executions that ended failed, orphaned or cancelled (not those with the abandoned status). Work on items that later finished done may have been partly salvaged, so this is an upper bound.",
                permille: spend[0].permille, runs: spend[0].runs
            ),
            category(
                "discarded_output", "Discarded output",
                "Runs on work items that ended archived or deleted, or whose PR closed without merging.",
                permille: spend[1].permille, runs: spend[1].runs
            ),
            category(
                "repeat_conflict_revisions", "Repeat conflict-resolution revisions",
                "The second and later conflict resolutions on one PR.",
                permille: spend[2].permille, runs: spend[2].runs
            ),
            category(
                "repeat_ci_fix_revisions", "Repeat CI-fix revisions",
                "The second and later CI fixes on one PR.",
                permille: spend[3].permille, runs: spend[3].runs
            ),
            category(
                "repeat_review_revisions", "Repeat review-finding revisions",
                "The second and later review rounds on one PR. A soft figure: later rounds can merge real fixes.",
                permille: spend[4].permille, runs: spend[4].runs, soft: true
            ),
            category(
                "redo_rows", "Redo rows",
                "Work items created by Unstick or Restart to redo earlier work.",
                permille: spend[5].permille, runs: spend[5].runs
            ),
        ]
        if !empty {
            categories[0].endReasons = [
                ("failed:worker_error", "failed: worker error", Int64(58), UInt32(21)),
                ("orphaned:pane_exited", "orphaned: pane exited", 31, 13),
                ("cancelled:explicit_stop", "cancelled: explicit stop", 14, 7),
            ].map { entry in
                UsageWasteEndReasonRow(
                    value: entry.0,
                    label: entry.1,
                    measurement: measurement(permille: entry.2, runs: entry.3)
                )
            }
            categories[0].items = [
                ("Retry the artifact upload on a dropped connection", Int64(1204), Int64(24), UInt32(6), false),
                ("Cache the dependency graph between builds", 1187, 17, 5, false),
                ("Trial a streaming log viewer", 1150, 13, 4, true),
                ("Keep the sidebar width across launches", 1221, 10, 4, false),
                ("Report queue depth on the status page", 1233, 8, 3, false),
                ("Show the build host on each run row", 1240, 7, 3, false),
                ("Paginate the audit log export", 1244, 6, 3, false),
                ("Warn before discarding an unsaved draft", 1251, 5, 2, false),
                ("Index search results by project", 1258, 4, 2, false),
                ("Rotate the local debug log daily", 1262, 3, 2, false),
            ].map { entry in
                UsageWasteItemRow(
                    taskId: "fixture-\(entry.1)",
                    productId: "fixture",
                    shortId: entry.1,
                    name: entry.0,
                    deleted: entry.4,
                    measurement: measurement(permille: entry.2, runs: entry.3)
                )
            }
            categories[0].itemsTotal = 17
        }
        let permille = spend.reduce(0) { $0 + $1.permille }
        report.waste = UsageWasteBreakdown(
            total: measurement(permille: permille, runs: spend.reduce(0) { $0 + $1.runs }),
            shareOfTotalTokens: share(permille),
            categories: categories,
            notes: []
        )
        return report
    }
}
