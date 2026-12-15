import SwiftUI

enum UsageChartRow: Hashable {
    case tokensAndWork, normalizedAndMix, estimate, quota
}

private struct UsageChartHeaderHeights: PreferenceKey {
    static let defaultValue: [UsageChartRow: CGFloat] = [:]

    static func reduce(value: inout [UsageChartRow: CGFloat], nextValue: () -> [UsageChartRow: CGFloat]) {
        value.merge(nextValue(), uniquingKeysWith: max)
    }
}

private struct UsageChartHeaderHeightsKey: EnvironmentKey {
    static let defaultValue: [UsageChartRow: CGFloat] = [:]
}

private struct UsageChartColumnWidthKey: EnvironmentKey {
    static let defaultValue: CGFloat? = nil
}

extension EnvironmentValues {
    fileprivate var usageChartHeaderHeights: [UsageChartRow: CGFloat] {
        get { self[UsageChartHeaderHeightsKey.self] }
        set { self[UsageChartHeaderHeightsKey.self] = newValue }
    }

    var usageChartColumnWidth: CGFloat? {
        get { self[UsageChartColumnWidthKey.self] }
        set { self[UsageChartColumnWidthKey.self] = newValue }
    }
}

/// Shares natural header heights per row, including wrapped titles and captions.
struct UsageChartGrid<Content: View>: View {
    @State private var headerHeights: [UsageChartRow: CGFloat] = [:]
    @ViewBuilder var content: () -> Content

    var body: some View {
        content()
            .environment(\.usageChartHeaderHeights, headerHeights)
            .onPreferenceChange(UsageChartHeaderHeights.self) { headerHeights = $0 }
    }
}

struct UsageChartCard<Accessory: View, Content: View>: View {
    var row: UsageChartRow = .tokensAndWork
    let title: String
    let subtitle: String
    @ViewBuilder var accessory: () -> Accessory
    @ViewBuilder var content: () -> Content
    @Environment(\.usageChartHeaderHeights) private var headerHeights
    @Environment(\.usageChartColumnWidth) private var columnWidth

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            VStack(alignment: .leading, spacing: 6) {
                HStack(alignment: .firstTextBaseline) {
                    Text(title).font(.headline)
                    Spacer()
                    accessory()
                }
                .frame(minHeight: 26)
                Text(subtitle)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(3)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .background {
                GeometryReader { geometry in
                    Color.clear.preference(key: UsageChartHeaderHeights.self, value: [row: geometry.size.height])
                }
            }
            .fixedSize(horizontal: false, vertical: true)
            .frame(minHeight: headerHeights[row], alignment: .topLeading)
            content()
        }
        .padding(12)
        .frame(width: columnWidth)
        .frame(maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 8))
        .overlay(RoundedRectangle(cornerRadius: 8).stroke(Color.secondary.opacity(0.2)))
    }
}
