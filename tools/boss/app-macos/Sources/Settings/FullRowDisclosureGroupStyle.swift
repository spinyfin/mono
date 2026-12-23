import SwiftUI

private enum FullRowDisclosureMetrics {
    static let spacing: CGFloat = 6
    static let chevronWidth: CGFloat = 10
    static let animation: Animation = .easeInOut(duration: 0.18)
}

/// The shared header for Boss disclosures.
///
/// The whole row — chevron, label, and any trailing space — is one button, so
/// clicking the visible label is exactly as effective as clicking the chevron.
/// Custom controls that do not use `DisclosureGroup` should compose this header
/// rather than growing their own chevron and hit-target implementation.
struct FullRowDisclosureHeader<Label: View>: View {
    @Binding var isExpanded: Bool
    var isExpandable = true
    /// False leaves the rest of the row to whatever follows the header.
    var fillsWidth = true
    @ViewBuilder var label: () -> Label

    var body: some View {
        if isExpandable {
            disclosureButton
        } else {
            label().frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private var disclosureButton: some View {
        Button {
            withAnimation(FullRowDisclosureMetrics.animation) {
                isExpanded.toggle()
            }
        } label: {
            HStack(spacing: FullRowDisclosureMetrics.spacing) {
                Image(systemName: "chevron.right")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .rotationEffect(.degrees(isExpanded ? 90 : 0))
                    .animation(FullRowDisclosureMetrics.animation, value: isExpanded)
                    .frame(width: FullRowDisclosureMetrics.chevronWidth, alignment: .center)
                    .accessibilityHidden(true)
                label()
                if fillsWidth { Spacer(minLength: 0) }
            }
            .frame(maxWidth: fillsWidth ? .infinity : nil, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityValue(isExpanded ? "expanded" : "collapsed")
    }
}

/// A `DisclosureGroupStyle` whose entire header row (chevron, label, and trailing space)
/// acts as the click and keyboard/VoiceOver target.
struct FullRowDisclosureGroupStyle: DisclosureGroupStyle {
    func makeBody(configuration: Configuration) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            FullRowDisclosureHeader(isExpanded: configuration.$isExpanded) {
                configuration.label
            }

            if configuration.isExpanded {
                configuration.content
                    .disclosureGroupStyle(self)
                    .padding(.leading, 16)
            }
        }
    }
}

extension DisclosureGroupStyle where Self == FullRowDisclosureGroupStyle {
    static var fullRow: FullRowDisclosureGroupStyle { FullRowDisclosureGroupStyle() }
}

/// Keep short disclosure bodies compact while allowing long bodies to scroll.
struct DisclosureContentScrollView<Content: View>: View {
    let maxHeight: CGFloat
    @ViewBuilder var content: () -> Content
    @State private var contentHeight: CGFloat = 0

    var body: some View {
        ScrollView {
            content()
                .onGeometryChange(for: CGFloat.self, of: \.size.height) { height in
                    contentHeight = height
                }
        }
        .frame(maxHeight: min(contentHeight, maxHeight))
    }
}
