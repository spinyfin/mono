import AppKit
import SwiftUI
import UniformTypeIdentifiers

// MARK: - Composer

/// Multi-line input under the conversation. Return sends, Shift-Return
/// inserts a newline, Escape stops the turn. The draft lives in
/// `CoordinatorChatModel`, not in view state, so it survives the panel being
/// collapsed (the panel is unmounted then) and the app reconnecting.
struct CoordinatorChatComposer: View {
    @ObservedObject var model: CoordinatorChatModel
    @ObservedObject private var draft: CoordinatorChatDraft

    init(model: CoordinatorChatModel) {
        self.model = model
        self.draft = model.composerDraft
    }

    private static let placeholder = "Message the coordinator…"

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Divider()
            CoordinatorChatAttachmentChipStrip(attachments: draft.attachments) { id in
                model.removeDraftAttachment(id: id)
            }
            .padding(.horizontal, 10)
            .padding(.top, draft.attachments.isEmpty ? 0 : 8)
            if let message = model.draftAttachmentLimitMessage ?? model.draftAttachmentOversizeMessage {
                Text(message)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, 10)
            }
            HStack(alignment: .bottom, spacing: 8) {
                ZStack(alignment: .topLeading) {
                    CoordinatorChatComposerTextView(
                        text: $model.draft,
                        onSend: { model.submitDraft() },
                        onStop: { model.requestStop() },
                        onImages: { model.addDraftAttachments(from: $0) }
                    )
                    if draft.text.isEmpty {
                        Text(Self.placeholder)
                            .font(.system(size: 13))
                            .foregroundStyle(.tertiary)
                            .padding(.horizontal, CoordinatorChatComposerTextView.horizontalInset + 5)
                            .padding(.vertical, CoordinatorChatComposerTextView.verticalInset)
                            .allowsHitTesting(false)
                            .accessibilityHidden(true)
                    }
                }
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color(nsColor: .controlBackgroundColor))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .stroke(Color.secondary.opacity(0.25), lineWidth: 1)
                )

                Button {
                    model.submitDraft()
                } label: {
                    Image(systemName: "arrow.up.circle.fill")
                        .font(.system(size: 24))
                }
                .buttonStyle(.plain)
                .foregroundStyle(model.canSubmitDraft ? Color.accentColor : Color.secondary.opacity(0.5))
                .disabled(!model.canSubmitDraft)
                .help(sendHelp)
                .accessibilityLabel("Send")
                .accessibilityIdentifier("coordinator-chat-send")
            }
            .padding(10)
        }
        .onDrop(of: [.image, .fileURL], isTargeted: nil) { providers in
            let remaining = CoordinatorChatImagePaths.maxAttachments - model.draftAttachments.count
            Task { @MainActor in
                let added = await CoordinatorChatImageStaging.ingest(providers: providers, remaining: remaining)
                model.addDraftAttachments(added)
            }
            return remaining > 0
        }
    }

    private var sendHelp: String {
        if let reason = model.sendUnavailableReason {
            return reason
        }
        return "Send (Return). Shift-Return inserts a newline."
    }
}

// MARK: - Text View

/// `NSTextView` host that reports Return, Shift-Return and Escape through the
/// text view's command delegate. Commands are not delivered while an input
/// method is composing marked text, so confirming a composition with Return
/// never sends the message.
struct CoordinatorChatComposerTextView: NSViewRepresentable {
    static let horizontalInset: CGFloat = 6
    static let verticalInset: CGFloat = 7
    static let minimumHeight: CGFloat = 34
    static let maximumHeight: CGFloat = 150

    @Binding var text: String
    let onSend: () -> Void
    /// Handles Escape; returns whether it was consumed as a stop.
    let onStop: () -> Bool
    /// Paste or drop of images; the text view still pastes any accompanying text.
    var onImages: (NSPasteboard) -> Void = { _ in }

    func makeCoordinator() -> Coordinator {
        Coordinator(self)
    }

    func makeNSView(context: Context) -> NSScrollView {
        let scrollView = NSScrollView()
        scrollView.drawsBackground = false
        scrollView.borderType = .noBorder
        scrollView.hasVerticalScroller = true
        scrollView.hasHorizontalScroller = false
        scrollView.autohidesScrollers = true
        // Keep the wrapping width identical before and after reaching the cap.
        scrollView.scrollerStyle = .overlay

        let textView = CoordinatorChatComposerNSTextView()
        textView.imagePasteHandler = { [coordinator = context.coordinator] pasteboard in
            coordinator.parent.onImages(pasteboard)
        }
        textView.delegate = context.coordinator
        textView.isRichText = false
        textView.importsGraphics = false
        textView.registerForDraggedTypes(
            [.fileURL, .png, .tiff] + CoordinatorChatHEIF.types.map { NSPasteboard.PasteboardType($0.identifier) }
        )
        textView.allowsUndo = true
        textView.drawsBackground = false
        textView.font = .systemFont(ofSize: 13)
        textView.textColor = .labelColor
        textView.textContainerInset = NSSize(width: Self.horizontalInset, height: Self.verticalInset)
        // A message beginning with a slash must reach the coordinator exactly as
        // typed; automatic substitutions would rewrite quotes and dashes in it.
        textView.isAutomaticQuoteSubstitutionEnabled = false
        textView.isAutomaticDashSubstitutionEnabled = false
        textView.isAutomaticTextReplacementEnabled = false
        textView.isAutomaticSpellingCorrectionEnabled = false
        textView.isAutomaticLinkDetectionEnabled = false
        textView.isVerticallyResizable = true
        textView.isHorizontallyResizable = false
        textView.autoresizingMask = [.width]
        textView.textContainer?.widthTracksTextView = true
        textView.string = text
        textView.setAccessibilityIdentifier("coordinator-chat-composer")
        textView.setAccessibilityLabel("Message the coordinator")

        scrollView.documentView = textView
        return scrollView
    }

    func updateNSView(_ scrollView: NSScrollView, context: Context) {
        context.coordinator.parent = self
        guard let textView = scrollView.documentView as? CoordinatorChatComposerNSTextView else { return }
        textView.imagePasteHandler = { context.coordinator.parent.onImages($0) }
        // Only write when the model changed the draft (a restored or returned
        // draft); typing already updated the binding.
        if textView.string != text, !context.coordinator.isEditing {
            textView.string = text
            textView.setSelectedRange(NSRange(location: (text as NSString).length, length: 0))
            scrollView.invalidateIntrinsicContentSize()
        }
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView scrollView: NSScrollView, context: Context) -> CGSize? {
        AppIdleMeasurement.active?.work["composer_measure", default: 0] += 1
        let width = max(proposal.width ?? 280, 40)
        return context.coordinator.measurement.size(for: text, width: width)
    }

    @MainActor
    final class Coordinator: NSObject, NSTextViewDelegate {
        var parent: CoordinatorChatComposerTextView
        let measurement = CoordinatorChatComposerMeasurement()
        /// True while a text-view edit is being copied to the binding, so the
        /// resulting update does not write the same string back.
        var isEditing = false

        init(_ parent: CoordinatorChatComposerTextView) {
            self.parent = parent
        }

        func textDidChange(_ notification: Notification) {
            guard let textView = notification.object as? NSTextView else { return }
            isEditing = true
            parent.text = textView.string
            textView.enclosingScrollView?.invalidateIntrinsicContentSize()
            isEditing = false
        }

        func textView(_ textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
            let flags = NSApp.currentEvent?.modifierFlags ?? []
            let command = CoordinatorChatComposerCommand.resolve(
                selectorName: NSStringFromSelector(commandSelector),
                shift: flags.contains(.shift),
                option: flags.contains(.option),
                control: flags.contains(.control)
            )
            switch command {
            case .send:
                parent.onSend()
                return true
            case .insertNewline:
                textView.insertNewlineIgnoringFieldEditor(nil)
                return true
            case .stop:
                return parent.onStop()
            case .passthrough:
                return false
            }
        }
    }
}

/// Intercepts image paste and file drop so the composer can stage files
/// without inserting graphics into the text view.
@MainActor
final class CoordinatorChatComposerNSTextView: NSTextView {
    var imagePasteHandler: ((NSPasteboard) -> Void)?

    var pasteboardProvider: () -> NSPasteboard = { .general }

    override func validateUserInterfaceItem(_ item: any NSValidatedUserInterfaceItem) -> Bool {
        if item.action == #selector(paste(_:)),
           CoordinatorChatImageStaging.containsImage(pasteboardProvider()) {
            return true
        }
        return super.validateUserInterfaceItem(item)
    }

    override func draggingEntered(_ sender: any NSDraggingInfo) -> NSDragOperation {
        if CoordinatorChatImageStaging.containsImage(sender.draggingPasteboard) { return .copy }
        return super.draggingEntered(sender)
    }

    override func draggingUpdated(_ sender: any NSDraggingInfo) -> NSDragOperation {
        if CoordinatorChatImageStaging.containsImage(sender.draggingPasteboard) { return .copy }
        return super.draggingUpdated(sender)
    }

    override func paste(_ sender: Any?) {
        let pasteboard = pasteboardProvider()
        if CoordinatorChatImageStaging.containsImage(pasteboard) {
            imagePasteHandler?(pasteboard)
            // Mixed paste of image plus typed text still inserts the text.
            // Image-only paste (a screenshot, a Finder file) must not also
            // insert a path or a graphic into the composer.
            if CoordinatorChatImageStaging.containsOnlyImageFiles(pasteboard)
                || pasteboard.string(forType: .string) == nil {
                return
            }
        }
        super.paste(sender)
    }

    override func prepareForDragOperation(_ sender: any NSDraggingInfo) -> Bool {
        if CoordinatorChatImageStaging.containsImage(sender.draggingPasteboard) { return true }
        return super.prepareForDragOperation(sender)
    }

    override func performDragOperation(_ sender: any NSDraggingInfo) -> Bool {
        let pasteboard = sender.draggingPasteboard
        if CoordinatorChatImageStaging.containsImage(pasteboard) {
            imagePasteHandler?(pasteboard)
            return true
        }
        return super.performDragOperation(sender)
    }
}

// MARK: - Inline Send State

/// One message the app has sent that the conversation does not show yet:
/// pending, queued behind the running turn, or failed with a way back.
struct CoordinatorChatOutgoingRow: View {
    let message: CoordinatorChatOutgoingMessage
    var queuedLabel = "Queued — sent when the coordinator finishes its current turn"
    let onRetry: () -> Void
    let onEdit: () -> Void
    let onDismiss: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: "person.fill")
                    .font(.caption)
                    .foregroundStyle(Color.accentColor)
                Text("You")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer(minLength: 0)
            }
            if !message.text.isEmpty {
                Text(message.text)
                    .font(.callout)
                    .foregroundStyle(message.status.isFailed ? .secondary : .primary)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            CoordinatorChatSentImageStrip(urls: message.attachments.map(\.fileURL))

            statusFooter
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(backgroundColor)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(borderColor, style: StrokeStyle(lineWidth: 1, dash: message.status.isFailed ? [] : [4, 3]))
        )
        .opacity(message.status == .pending ? 0.7 : 1)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("coordinator-chat-outgoing-\(message.clientMessageId)")
    }

    @ViewBuilder
    private var statusFooter: some View {
        switch message.status {
        case .pending:
            HStack(spacing: 6) {
                ProgressView().controlSize(.mini)
                Text("Sending…")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .accessibilityIdentifier("coordinator-chat-outgoing-pending")
        case .queued:
            Label(queuedLabel, systemImage: "clock")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
                .accessibilityIdentifier("coordinator-chat-outgoing-queued")
        case let .failed(reason):
            VStack(alignment: .leading, spacing: 6) {
                Label(reason, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
                    .accessibilityIdentifier("coordinator-chat-outgoing-failed")
                HStack(spacing: 8) {
                    Button("Retry", action: onRetry)
                        .accessibilityIdentifier("coordinator-chat-outgoing-retry")
                    Button("Edit", action: onEdit)
                        .help("Move this message back into the composer")
                        .accessibilityIdentifier("coordinator-chat-outgoing-edit")
                    Button("Dismiss", action: onDismiss)
                        .accessibilityIdentifier("coordinator-chat-outgoing-dismiss")
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
            }
        }
    }

    private var backgroundColor: Color {
        message.status.isFailed ? Color.orange.opacity(0.08) : Color.accentColor.opacity(0.06)
    }

    private var borderColor: Color {
        message.status.isFailed ? Color.orange.opacity(0.4) : Color.accentColor.opacity(0.28)
    }
}
