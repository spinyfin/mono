import SwiftUI

enum ReviewYieldSection: String, CaseIterable, Identifiable {
    case phases = "Phases and roles"
    case deep = "Deep criteria"
    case scope = "Scope decisions"
    case rejections = "Finding rejections"
    var id: String { rawValue }
}

struct TokenUsageReviewView: View {
    var state: UsageRequestState<ReviewYieldReport>
    var rejections: UsageRequestState<FindingDispositionReport>
    var connected: Bool
    @Binding var product: String?
    var products: [(id: String, name: String)]
    var reveal: (String, String) -> Void
    @State var section: ReviewYieldSection = .phases
    @State private var arm: String?
    @State private var phase: String?

    private var selectedArm: ReviewYieldArmReport? {
        state.report?.arms.first { $0.arm == arm } ?? state.report?.arms.first
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Picker("Review report", selection: $section) {
                ForEach(ReviewYieldSection.allCases) { Text($0.rawValue).tag($0) }
            }
            .pickerStyle(.segmented)
            .frame(maxWidth: 720)
            if section != .rejections, let error = state.error { Text(error).foregroundStyle(.orange) }
            if !connected { Text("Disconnected — showing the last received report, if available.").foregroundStyle(.secondary) }
            if section != .rejections, state.loading { ProgressView("Refreshing review yield…").controlSize(.small) }
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if section == .rejections {
                        productPicker
                        ReviewRejectionsView(state: rejections, products: products, reveal: reveal)
                    } else if let report = state.report {
                        Text(Self.dateLine(report))
                            .font(.caption).foregroundStyle(.secondary)
                            .help(Self.dateLine(report, exact: true))
                        if section == .scope {
                            productPicker
                            ReviewScopeView(report: report.scopeDecisions, product: product, reveal: reveal)
                        } else {
                            yieldContent(report)
                        }
                        ForEach(Array(report.notes.enumerated()), id: \.offset) { _, note in
                            Text(note).font(.caption).foregroundStyle(.secondary)
                        }
                    } else if !state.loading {
                        Text("Review yield is unavailable. Refresh after connecting to the engine.").foregroundStyle(.secondary)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.bottom)
            }
            .opacity(state.error != nil && state.report != nil ? 0.55 : 1)
        }
        .padding(14)
    }

    private var productPicker: some View {
        Picker("Product", selection: $product) {
            Text("All products").tag(String?.none)
            ForEach(products, id: \.id) { item in Text(item.name).tag(Optional(item.id)) }
        }
        .frame(maxWidth: 420)
    }

    @ViewBuilder private func yieldContent(_ report: ReviewYieldReport) -> some View {
        if report.arms.isEmpty {
            Text("No review batches were created in this window.").foregroundStyle(.secondary)
        } else {
            if let experiment = report.experiment {
                Text("Experiment: \(experiment). Reviewer rows follow each execution’s arm; batch outcomes use the consensus arm (mixed on disagreement).")
                    .font(.caption)
                Picker("Arm", selection: Binding(get: { selectedArm?.arm }, set: { arm = $0 })) {
                    ForEach(report.arms, id: \.arm) { item in
                        Text(TokenUsageReviewFormatter.label(item.arm ?? "all_reviews")).tag(item.arm)
                    }
                }
                .frame(maxWidth: 420)
                .onAppear { arm = selectedArm?.arm }
            }
            if let selectedArm {
                Text("\(TokenUsageReviewFormatter.label(selectedArm.arm ?? "all_reviews")): \(selectedArm.batches) review batches").font(.headline)
                if section == .deep {
                    deepContent(selectedArm)
                } else {
                    phaseContent(selectedArm)
                }
            }
        }
    }

    @ViewBuilder private func phaseContent(_ arm: ReviewYieldArmReport) -> some View {
        let selected = arm.phases.first { $0.phase == phase } ?? arm.phases.first
        Picker("Phase", selection: $phase) {
            ForEach(arm.phases, id: \.phase) { item in
                Text(TokenUsageReviewFormatter.label(item.phase)).tag(Optional(item.phase))
            }
        }
        .frame(maxWidth: 420)
        .onAppear { phase = selected?.phase }
        if let selected {
            Text("\(selected.batches) batches · \(selected.batchesWithoutVerdict) without an applied verdict")
            Text("Unreadable reports have unknown findings; finding counts cover readable reports only. Gate passes on reviewer rows describe what each report would do alone.")
                .font(.caption).foregroundStyle(.secondary)
            ReviewDataTable(data: TokenUsageReviewFormatter.roles(selected.roles))
            ReviewDataTable(data: TokenUsageReviewFormatter.roleRemediations(selected.roles))
            if let roleCategories = TokenUsageReviewFormatter.roleCategories(selected.roles) {
                Text("Categories by role").font(.headline)
                ReviewDataTable(data: roleCategories)
            }
            Text("Decisions").font(.headline)
            ReviewDataTable(data: TokenUsageReviewFormatter.decisions(selected.decisions))
            ReviewDataTable(data: TokenUsageReviewFormatter.decisionRemediations(selected.decisions))
            Text("Changed code and merged are positive evidence; still-open remediations are not counted as failures. Missing source attribution leaves role yield incomplete.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private func deepContent(_ arm: ReviewYieldArmReport) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Deep: \(arm.deep.preMergeBatches) pre-merge · \(arm.deep.postMergeBatches) post-merge · \(arm.deep.noCurrentCriterion) with no current criterion · \(arm.deep.unreadableClassifications) unreadable classifications")
            Text("Criteria use stored inputs and current thresholds. Several criteria can fire for one batch; rows do not sum to the batch count.")
                .font(.caption).foregroundStyle(.secondary)
            ReviewDataTable(data: TokenUsageReviewFormatter.deep(arm.deep))
            ReviewDataTable(data: TokenUsageReviewFormatter.deepRemediations(arm.deep))
            Text("Post-merge size eligibility").font(.headline)
            Text(arm.postMergeEligibility.rule).font(.caption)
            ReviewDataTable(data: TokenUsageReviewFormatter.eligibility(arm.postMergeEligibility))
            ReviewDataTable(data: TokenUsageReviewFormatter.eligibilityRemediations(arm.postMergeEligibility))
        }
    }

    static func dateLine(_ report: ReviewYieldReport, exact: Bool = false, now: Date = Date(), calendar: Calendar = .current) -> String {
        func label(_ epoch: Int64) -> String {
            let date = Date(timeIntervalSince1970: TimeInterval(epoch))
            return exact ? FriendlyDate.absolute(date, calendar: calendar) : FriendlyDate.format(date, now: now, calendar: calendar)
        }
        return "Reviews created \(label(report.sinceEpochS)) – \(label(report.untilEpochS)); outcomes as of \(label(report.generatedAtEpochS))."
    }
}

/// Columns size naturally to fit the window width without horizontal scrolling, and rows expand to fit wrapped text.
struct ReviewDataTable: View {
    var data: ReviewMetricTable
    var body: some View {
        Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 8) {
            GridRow(alignment: .bottom) {
                ForEach(Array(data.headers.enumerated()), id: \.offset) { _, header in
                    Text(header)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Divider()
            ForEach(Array(data.rows.enumerated()), id: \.offset) { rowIndex, row in
                GridRow(alignment: .top) {
                    ForEach(Array(row.enumerated()), id: \.offset) { colIndex, cell in
                        cellView(cell, tooltip: data.tooltip(row: rowIndex, column: colIndex))
                    }
                }
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 8))
    }

    @ViewBuilder
    private func cellView(_ text: String, tooltip: String?) -> some View {
        let base = Text(text)
            .font(.callout)
            .monospacedDigit()
            .textSelection(.enabled)
            .fixedSize(horizontal: false, vertical: true)
        if let tooltip {
            base.help(tooltip)
        } else {
            base
        }
    }
}
