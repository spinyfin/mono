import BossChatPresentation
import BossClientProtocol
import Foundation
import SwiftUI

struct ChatLargeMessage: Equatable {
    let title: String
    let byteCount: Int

    init?(role: Boss_Client_V1_MessageRole, text: String) {
        switch role {
        case .user, .coordinator: return nil
        default: break
        }
        guard ChatMessageSize.isLarge(text, kind: .automatic) else { return nil }
        byteCount = text.utf8.count
        title = ChatMessageSize.extractTitle(from: text)
    }
}

struct ChatLargeMessageSheet: View {
    let text: String
    let title: String
    let author: String
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 8) {
                Text(author)
                    .font(.caption.bold())
                    .foregroundStyle(.secondary)
                    .padding(.horizontal)
                #if os(iOS)
                ChatDocumentText(text: text)
                #else
                ScrollView { Text(verbatim: text).textSelection(.enabled).padding() }
                #endif
            }
            .navigationTitle(title)
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
        }
    }
}

#if os(iOS)
import UIKit

/// TextKit lays out the visible portion of the complete source. A giant
/// SwiftUI Text/Markdown view would measure the whole document for its height.
private struct ChatDocumentText: UIViewRepresentable {
    let text: String

    func makeUIView(context: Context) -> UITextView {
        let view = UITextView(usingTextLayoutManager: true)
        view.isEditable = false
        view.isSelectable = true
        view.backgroundColor = .clear
        view.font = .preferredFont(forTextStyle: .body)
        view.adjustsFontForContentSizeCategory = true
        view.textContainerInset = UIEdgeInsets(top: 8, left: 12, bottom: 20, right: 12)
        return view
    }

    func updateUIView(_ view: UITextView, context: Context) {
        if view.text != text { view.text = text }
    }
}
#endif
