import SwiftUI

struct AttentionHealthPane: View {
    @EnvironmentObject private var model: ChatViewModel
    var now: Date = Date()
    var skipLifecycleFetch = false

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            if let report = model.attentionHealthReport {
                reportContent(report)
            } else {
                VStack(spacing: 10) {
                    if model.attentionHealthRequestID != nil {
                        ProgressView()
                        Text("Loading attention health…")
                    } else {
                        Image(systemName: "chart.bar.doc.horizontal")
                            .font(.largeTitle)
                        Text("Attention health is unavailable")
                    }
                }
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .onAppear {
            model.isAttentionHealthVisible = true
            if !skipLifecycleFetch { model.refreshAttentionHealth() }
        }
        .onDisappear { model.isAttentionHealthVisible = false }
        .onChange(of: model.attentionHealthWindow) { _, _ in
            if !skipLifecycleFetch { model.refreshAttentionHealth() }
        }
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                VStack(alignment: .leading, spacing: 3) {
                    Text("Attention health").font(.headline)
                    Text("All products · Outcomes in the selected window; open backlog as of the report.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Picker("Report window", selection: $model.attentionHealthWindow) {
                    ForEach(AttentionHealthWindow.allCases) { window in
                        Text(window.label).tag(window)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .frame(width: 220)
                Button {
                    model.refreshAttentionHealth()
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise").labelStyle(.iconOnly)
                }
                .disabled(!model.isConnected || model.attentionHealthRequestID != nil)
                .help("Refresh attention health")
            }
            Text("Target lines are reference markers to revisit after four weeks. They gate nothing.")
                .font(.caption).foregroundStyle(.secondary)
            if let error = model.attentionHealthError {
                HStack {
                    Label(error, systemImage: "exclamationmark.triangle").foregroundStyle(.orange)
                    Spacer()
                    Button("Retry") { model.refreshAttentionHealth() }
                        .disabled(!model.isConnected || model.attentionHealthRequestID != nil)
                }
                .font(.caption)
            }
        }
        .padding(16)
    }

    private func reportContent(_ report: AttentionReport) -> some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 16) {
                let generated = Date(timeIntervalSince1970: TimeInterval(report.generatedAtEpochS))
                Text("Updated \(FriendlyDate.format(generated, now: now, includeTodayLabel: true))")
                    .font(.caption).foregroundStyle(.secondary)
                    .help(FriendlyDate.absolute(generated))
                if report.sections.isEmpty {
                    Text("No attention measurements in this report.")
                        .foregroundStyle(.secondary)
                }
                ForEach(report.sections) { section in
                    sectionCard(section)
                }
            }
            .padding(16)
        }
    }

    private func sectionCard(_ section: AttentionReportSection) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(section.title).font(.headline)
            if let description = section.description {
                Text(description).font(.caption).foregroundStyle(.secondary)
            }
            if section.values.isEmpty {
                Text("No measurements reported.").foregroundStyle(.secondary)
            }
            ForEach(Array(section.values.enumerated()), id: \.element.id) { index, row in
                if let group = row.group, index == 0 || section.values[index - 1].group != group {
                    Text(group).font(.subheadline.weight(.semibold)).padding(.top, 6)
                }
                VStack(alignment: .leading, spacing: 4) {
                    HStack(alignment: .firstTextBaseline, spacing: 24) {
                        Text(row.label).frame(maxWidth: .infinity, alignment: .leading)
                        Text(row.value.displayText)
                            .monospacedDigit()
                            .multilineTextAlignment(.trailing)
                            .textSelection(.enabled)
                    }
                    if let note = row.note {
                        Text(note).font(.caption).foregroundStyle(.secondary)
                    }
                    if let target = row.target {
                        HStack {
                            Rectangle().fill(.secondary).frame(height: 1)
                            Text("Target · \(target.displayText) · revisit in four weeks")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
                .font(.callout)
                .padding(.leading, row.group == nil ? 0 : 12)
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 10))
        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(Color(nsColor: .separatorColor)))
    }
}
