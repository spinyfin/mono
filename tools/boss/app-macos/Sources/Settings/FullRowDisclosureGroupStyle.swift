import SwiftUI

/// A `DisclosureGroupStyle` whose entire header row (chevron, label, and trailing space)
/// acts as the click and keyboard/VoiceOver target.
struct FullRowDisclosureGroupStyle: DisclosureGroupStyle {
    func makeBody(configuration: Configuration) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                withAnimation {
                    configuration.isExpanded.toggle()
                }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "chevron.right")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .rotationEffect(.degrees(configuration.isExpanded ? 90 : 0))
                        .frame(width: 10, alignment: .center)
                        .accessibilityHidden(true)
                    configuration.label
                    Spacer(minLength: 0)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityValue(configuration.isExpanded ? "expanded" : "collapsed")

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
