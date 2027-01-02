#if os(iOS)
import SwiftUI
import UIKit

/// Keeps programmatic draft changes in the active editor, including while
/// the keyboard has marked text. The editor itself is never replaced.
struct ChatComposerInput: UIViewRepresentable {
    @Binding var text: String
    let editor: Editor

    @MainActor
    final class Editor: NSObject, UITextViewDelegate {
        weak var view: UITextView?
        var draft: Binding<String>?
        private var synchronizing = false

        func synchronize(_ text: String) {
            guard let view, view.text != text else { return }
            synchronizing = true
            defer { synchronizing = false }
            view.unmarkText()
            view.text = text
            view.invalidateIntrinsicContentSize()
        }

        func textViewDidChange(_ textView: UITextView) {
            guard !synchronizing else { return }
            draft?.wrappedValue = textView.text
            textView.invalidateIntrinsicContentSize()
        }
    }

    func makeUIView(context: Context) -> UITextView {
        let view = UITextView()
        view.font = .preferredFont(forTextStyle: .body)
        view.adjustsFontForContentSizeCategory = true
        view.backgroundColor = .clear
        view.textColor = .label
        view.scrollsToTop = false
        view.textContainerInset = UIEdgeInsets(top: 5, left: 2, bottom: 5, right: 2)
        view.accessibilityLabel = "Message"
        view.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        view.delegate = editor
        editor.view = view
        return view
    }

    func updateUIView(_ view: UITextView, context: Context) {
        editor.draft = $text
        editor.synchronize(text)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, uiView: UITextView, context: Context) -> CGSize? {
        guard let width = proposal.width else { return nil }
        let line = uiView.font?.lineHeight ?? 20
        let insets = uiView.textContainerInset.top + uiView.textContainerInset.bottom
        let height = uiView.sizeThatFits(CGSize(width: width, height: .greatestFiniteMagnitude)).height
        return CGSize(width: width, height: min(max(height, line + insets), line * 6 + insets))
    }
}
#endif
