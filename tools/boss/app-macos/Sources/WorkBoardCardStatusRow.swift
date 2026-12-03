import SwiftUI

extension WorkCardStatus.Tone {
    var color: Color {
        switch self {
        case .good: .green
        case .progress: .blue
        case .pending: .orange
        case .attention: .red
        case .neutral: .secondary
        }
    }
}

/// Status is always in CI / AI review / merge / worker / revision order.
/// Native help leaves tooltip timing to macOS; clicks reveal detail, not actions.
struct WorkBoardCardStatusRow: View, @MainActor Equatable {
    let statuses: [WorkCardStatus]
    var onFocusAgent: (() -> Void)? = nil
    var onRevealFindings: (() -> Void)? = nil
    var onRevealRevision: (() -> Void)? = nil
    var onRevisionHover: ((Bool) -> Void)? = nil
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var presented: WorkCardStatus.Kind?

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.statuses == rhs.statuses }

    var body: some View {
        HStack(spacing: 12) {
            ForEach(statuses) { status in
                Button { presented = status.id } label: {
                    Image(systemName: status.symbol)
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(status.tone.color)
                        // The default layer pulse leaves filled enclosed glyphs visually static.
                        // Pulse the whole symbol consistently for every progress status.
                        .symbolEffect(.pulse.wholeSymbol, options: .repeating, isActive: status.tone == .progress && !reduceMotion)
                        .overlay(alignment: .topTrailing) {
                            if let position = status.position {
                                Text(String(position)).font(.system(size: 8, weight: .bold))
                                    .padding(2).background(.background, in: Circle()).offset(x: 5, y: -5)
                            }
                        }
                        .frame(width: 24, height: 18)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(status.summary)
                .accessibilityLabel(status.summary)
                .accessibilityHint("Show status details")
                .popover(isPresented: Binding(
                    get: { presented == status.id },
                    set: { if !$0 { presented = nil } }
                )) {
                    VStack(alignment: .leading, spacing: 10) {
                        Label(status.summary, systemImage: status.symbol)
                            .font(.headline)
                            .foregroundStyle(status.tone.color)
                        if !status.detail.isEmpty && status.detail != status.summary {
                            Text(status.detail).font(.caption).textSelection(.enabled)
                        }
                        ForEach(status.builds, id: \.url) { build in
                            Link(build.name, destination: build.url)
                        }
                        if let url = status.link {
                            Link(status.linkTitle, destination: url)
                        }
                        if status.id == .worker, status.tone != .neutral, let onFocusAgent {
                            Button("View agent") { presented = nil; onFocusAgent() }
                        }
                        if status.id == .aiReview, let onRevealFindings {
                            Button("Read findings") { presented = nil; onRevealFindings() }
                        }
                        if status.id == .revision, status.tone != .neutral, let onRevealRevision {
                            Button("Show revisions") { presented = nil; onRevealRevision() }
                        }
                    }
                    .padding(14)
                    .frame(width: 320, alignment: .leading)
                }
                .onHover { hovering in
                    if status.id == .revision && status.tone != .neutral { onRevisionHover?(hovering) }
                }
            }
            Spacer(minLength: 0)
        }
    }
}
