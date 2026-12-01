import SwiftUI

/// A work item's lifetime cost, from the engine's `get_work_item_cost_report`
/// with the item's revisions rolled up: tokens by class, runs, and an estimated
/// USD figure when the shared Estimated USD toggle is on. The engine computes
/// every number; this view formats them and says what is unknown or estimated.
struct WorkItemCostSection: View {
    @ObservedObject var model: ChatViewModel
    let workItemId: String

    @AppStorage(TokenUsageEstimatePreference.key, store: BossDefaults.store) private var estimateUsd = false
    @Environment(\.openWindow) private var openWindow

    private var state: WorkItemCostSessionState {
        model.workItemCosts[workItemId] ?? WorkItemCostSessionState()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            header
            if let message = state.error {
                Label(message, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .accessibilityIdentifier("work-item-cost-error")
            }
            if let report = state.report {
                // While a re-request is in flight the estimate is hidden rather than shown as
                // "no estimate": the cached reply may predate the toggle's current setting.
                content(TokenUsageFormatter.workItemCostSummary(report, estimateUsd: estimateUsd && !state.loading))
                    .opacity(state.error != nil ? 0.55 : 1)
            } else if state.loading {
                ProgressView().controlSize(.small)
            } else if !model.isConnected {
                Text("Waiting for engine connection…")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else if state.error == nil {
                Text("No cost loaded yet.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .accessibilityIdentifier("work-item-cost-section")
        .onAppear { request() }
        .onChange(of: workItemId) { _, _ in request() }
        .onChange(of: estimateUsd) { _, _ in request() }
        .onChange(of: model.isConnected) { _, connected in
            if connected { request() }
        }
    }

    private func request() {
        model.requestWorkItemCost(workItemId: workItemId, estimateUsd: estimateUsd)
    }

    private var openTokenUsageHelp: String {
        if state.report == nil {
            if state.loading {
                return "Waiting for this item's cost report"
            }
            if state.error != nil {
                return "Cost report failed; refresh before opening Token Usage"
            }
            return "Cost has not loaded yet"
        }
        if state.report?.firstRunCreatedAtEpochS == nil {
            return "This item has no recorded runs; Token Usage will open unscoped"
        }
        return "Show this item's runs in the Token Usage window"
    }

    private var header: some View {
        HStack(spacing: 8) {
            Text("Cost").font(.headline)
            Spacer()
            Toggle("Estimated USD", isOn: $estimateUsd)
                .toggleStyle(.checkbox)
                .font(.caption)
            Button {
                request()
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.borderless)
            .disabled(!model.isConnected)
            .help(model.isConnected ? "Refresh cost" : "Waiting for engine connection")
            Button("Open in Token Usage") {
                model.openWorkItemInTokenUsage(workItemId: workItemId)
                openWindow(id: "token-usage")
            }
            .buttonStyle(.link)
            .font(.caption)
            .disabled(state.report == nil)
            .help(openTokenUsageHelp)
            .accessibilityIdentifier("work-item-cost-open-token-usage")
        }
    }

    @ViewBuilder
    private func content(_ summary: TokenUsageFormatter.WorkItemCostSummary) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline) {
                Text("Total tokens")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
                Text(summary.total.display)
                    .font(.title3.weight(.semibold))
                    .foregroundStyle(summary.total.isUnknown ? .secondary : .primary)
                    .monospacedDigit()
            }
            ForEach(summary.classes, id: \.title) { item in
                HStack {
                    Text(item.title)
                    Spacer()
                    Text(item.figure.display)
                        .foregroundStyle(item.figure.isUnknown ? .secondary : .primary)
                        .monospacedDigit()
                }
                .font(.callout)
            }
            if let usd = summary.usd {
                HStack {
                    Text("Estimated cost")
                    Spacer()
                    Text(usd.display)
                        .foregroundStyle(usd.isUnknown ? .secondary : .primary)
                        .monospacedDigit()
                }
                .font(.callout)
                if let note = summary.usdNote {
                    Text(note)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            Divider()
            HStack {
                Text(summary.runs)
                Spacer()
                Text(summary.revisions)
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            if let detail = summary.runsDetail {
                Text(detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Text("Active time \(summary.activeTime)")
                .font(.caption)
                .foregroundStyle(.secondary)
            ForEach(summary.notes, id: \.self) { note in
                Text(note)
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            if !summary.executions.isEmpty {
                Text("By execution")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .padding(.top, 2)
                ForEach(summary.executions) { execution in
                    HStack(alignment: .firstTextBaseline) {
                        VStack(alignment: .leading, spacing: 0) {
                            Text(execution.kind).font(.callout)
                            Text("\(execution.status) · \(execution.models) · runs \(execution.runs)")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                        Spacer()
                        Text(execution.total.display)
                            .font(.callout)
                            .foregroundStyle(execution.total.isUnknown ? .secondary : .primary)
                            .monospacedDigit()
                    }
                }
            }
        }
        .padding(10)
        .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
    }
}
