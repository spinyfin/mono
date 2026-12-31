import AppKit
import SwiftUI

struct PassageHeading: View {
    @ObservedObject var state: ReviewState
    let passage: Passage
    let index: Int
    @State private var hovered = false

    var body: some View {
        Button {
            withAnimation(.easeInOut(duration: 0.2)) { state.openFromGuide(index) }
        } label: {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Text(String(format: "%02d", index + 1))
                    .font(.system(size: 11, weight: .semibold, design: .monospaced))
                    .foregroundStyle(ReviewStyle.accent)
                ReviewMarkdown(source: passage.title, size: ReviewStyle.headingSize,
                               weight: .semibold, leading: 0, selectable: false)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
            .background(ReviewStyle.accent.opacity(hovered ? 0.08 : 0), in: RoundedRectangle(cornerRadius: 4))
        }
        .buttonStyle(.plain)
        .onHover { inside in
            hovered = inside
            if inside { NSCursor.pointingHand.push() } else { NSCursor.pop() }
        }
        .onDisappear { if hovered { NSCursor.pop() } }
        .accessibilityLabel("\(index + 1). \(ReviewMarkdownParser.plain(passage.title))")
        .accessibilityHint("Opens this change")
        .accessibilityAddTraits(.isHeader)
        .accessibilityIdentifier("passage-heading-\(index)")
    }
}
