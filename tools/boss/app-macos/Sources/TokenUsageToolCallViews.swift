import SwiftUI

struct TokenUsageToolCallTable: View {
    let nodes: [TokenUsageTableNode]
    let columns: TokenUsageColumnSet
    @Binding var selection: Set<TokenUsageTableNode.ID>
    let onLoadPage: @MainActor (UsageNodeRef) -> Void

    var body: some View {
        Table(nodes, children: \.children, selection: $selection) {
            TableColumn("Name") { node in
                if node.kind == .placeholder {
                    TokenUsagePlaceholderCell(
                        name: node.name,
                        node: node.pageRequest,
                        failed: node.pageFailed,
                        load: onLoadPage
                    )
                    // A reused cell view must still appear for its new row.
                    .id(node.id)
                } else {
                    Text(node.name).help(node.name)
                }
            }
            .width(min: 140, ideal: 180, max: 220)
            if columns == .toolTime {
                TableColumn("Poll requested yield") { node in
                    Text(node.isLabelOnly ? "" : TokenUsageFormatter.toolDuration(node.toolPollYield, approximate: node.toolClassesApproximate)).monospacedDigit()
                }
                TableColumn("Poll wall time") { node in
                    Text(node.isLabelOnly ? "" : TokenUsageFormatter.toolDuration(node.toolPollGap, approximate: node.toolClassesApproximate)).monospacedDigit()
                }
                TableColumn("Wait wall time") { node in
                    Text(node.isLabelOnly ? "" : TokenUsageFormatter.toolDuration(node.toolWaitGap, approximate: node.toolClassesApproximate)).monospacedDigit()
                }
            } else {
                classColumns
            }
        }
    }

    @TableColumnBuilder<TokenUsageTableNode, Never>
    private var classColumns: some TableColumnContent<TokenUsageTableNode, Never> {
        TableColumn("Reads") { cell($0, .fileRead) }
            .width(100)
        TableColumn("Searches") { cell($0, .search) }
            .width(100)
        TableColumn("Edits") { cell($0, .edit) }
            .width(100)
        TableColumn("Build / test") { cell($0, .buildOrTest) }
            .width(100)
        TableColumn("Polls") { cell($0, .poll) }
            .width(100)
        TableColumn("Waits") { cell($0, .wait) }
            .width(100)
        TableColumn("CI watches") { cell($0, .ciWatch) }
            .width(100)
        TableColumn("Other") { cell($0, .other) }
            .width(100)
    }

    private func cell(_ node: TokenUsageTableNode, _ tool: UsageToolClass) -> some View {
        let bytes = columns == .toolBytes
        return Text(node.kind == .placeholder ? "" : TokenUsageFormatter.toolFigure(
            node.toolValue(tool, bytes: bytes),
            unit: bytes ? " B" : "",
            approximate: node.toolClassesApproximate
        ))
        .font(.caption)
        .monospacedDigit()
        .help(bytes ? "Result bytes when first written; excludes reuse in later rounds." : "Calls classified by the engine.")
    }
}

struct TokenUsageToolCallInspector: View {
    let calls: RunToolCalls?

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Tool-call classes").font(.headline)
            if calls?.shellClassesApproximate == true {
                Text("Shell-derived classes are approximate (≈).")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Grid(alignment: .leading, horizontalSpacing: 14, verticalSpacing: 5) {
                GridRow {
                    Text("Class")
                    Text("Calls")
                    Text("Result bytes")
                }
                .font(.caption)
                .foregroundStyle(.secondary)
                ForEach(UsageToolClass.allCases) { tool in
                    let summary = calls?[keyPath: tool.runKey]
                    GridRow {
                        Text(tool.title)
                        Text(TokenUsageFormatter.toolFigure(summary?.calls.map(Double.init)))
                        Text(TokenUsageFormatter.toolFigure(summary?.resultBytes.map(Double.init), unit: " B"))
                    }
                    .font(.callout)
                    .monospacedDigit()
                }
            }
            Text("Result bytes are measured when first written, excluding reuse in later rounds.")
                .font(.caption)
                .foregroundStyle(.secondary)
            timing("Poll requested yield", calls?.pollRequestedYieldMs)
            timing("Poll wall time", calls?.pollWallGapMs)
            timing("Wait wall time", calls?.waitWallGapMs)
            Text("Timing sums recorded durations in this run. Unknown means no measurement.")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }

    private func timing(_ title: String, _ ms: Int64?) -> some View {
        HStack {
            Text(title)
            Spacer()
            Text(TokenUsageFormatter.toolDuration(ms.map(Double.init))).monospacedDigit()
        }
        .font(.callout)
    }
}
