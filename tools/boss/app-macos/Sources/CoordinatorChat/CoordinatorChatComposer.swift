import AppKit
import ObjectiveC.runtime
import SwiftUI
import UniformTypeIdentifiers

// MARK: - Composer

/// Multi-line input under the conversation. Return sends, Shift-Return
/// inserts a newline, Escape stops the turn. The draft lives in
/// `CoordinatorChatModel`, not in view state, so it survives the panel being
/// collapsed (the panel is unmounted then) and the app reconnecting.
struct CoordinatorChatComposer: View {
    let model: CoordinatorChatModel
    @ObservedObject private var draft: CoordinatorChatDraft

    init(model: CoordinatorChatModel) {
        self.model = model
        self.draft = model.composerDraft
    }

    private static let placeholder = "Message the coordinator…"

    private var draftBinding: Binding<String> {
        Binding(
            get: { model.draft },
            set: { model.draft = $0 }
        )
    }

    var body: some View {
        let composerState = model.viewSlices.composer
        let _ = draft.externalRevision
        let _ = draft.layoutRevision
        VStack(alignment: .leading, spacing: 0) {
            Divider()
            CoordinatorChatAttachmentChipStrip(attachments: draft.attachments) { id in
                model.removeDraftAttachment(id: id)
            }
            .padding(.horizontal, 10)
            .padding(.top, draft.attachments.isEmpty ? 0 : 8)
            if let message = composerState.attachmentIssueMessage {
                Text(message)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, 10)
            }
            HStack(alignment: .bottom, spacing: 8) {
                CoordinatorChatComposerField(
                    text: draftBinding,
                    showsPlaceholder: draft.isEmpty,
                    placeholder: Self.placeholder,
                    onSend: { model.submitDraft() },
                    onStop: { model.requestStop() },
                    onImages: { model.addDraftAttachments(from: $0) },
                    onEditorTextChange: { next, heightChanged in
                        model.updateDraftFromEditor(next, heightChanged: heightChanged)
                    }
                )

                CoordinatorChatComposerSendControl(model: model, draft: draft)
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
}

private struct CoordinatorChatComposerSendControl: View {
    let model: CoordinatorChatModel
    @ObservedObject var draft: CoordinatorChatDraft

    var body: some View {
        let composer = model.viewSlices.composer
        let sendHelp = composer.sendUnavailableReason ?? "Send (Return). Shift-Return inserts a newline."
        let isEnabled = composer.canSend
            && !composer.hasPreparingMessage
            && composer.attachmentIssueMessage == nil
            && !composer.hasConversionFailedAttachment
            && (draft.hasNonBlankText || !draft.attachments.isEmpty)
        CoordinatorChatSendButton(iconSize: 24, isEnabled: isEnabled) {
            model.submitDraft()
        }
        .help(sendHelp)
        .accessibilityIdentifier("coordinator-chat-send")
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
    var onEditorTextChange: ((String, Bool) -> Void)? = nil
    var accessibilityIdentifier = "coordinator-chat-composer"
    var accessibilityLabel = "Message the coordinator"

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
        textView.disableAutomaticTextChecking()
        textView.isVerticallyResizable = true
        textView.isHorizontallyResizable = false
        textView.autoresizingMask = [.width]
        textView.textContainer?.widthTracksTextView = true
        textView.string = text
        textView.setAccessibilityIdentifier(accessibilityIdentifier)
        textView.setAccessibilityLabel(accessibilityLabel)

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
            context.coordinator.lastMeasuredHeight = nil
            scrollView.invalidateIntrinsicContentSize()
        }
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView scrollView: NSScrollView, context: Context) -> CGSize? {
        AppIdleMeasurement.active?.work["composer_measure", default: 0] += 1
        let width = max(proposal.width ?? 280, 40)
        context.coordinator.lastProposedWidth = width
        let currentText = (scrollView.documentView as? NSTextView)?.string ?? text
        let measured = context.coordinator.measurement.size(for: currentText, width: width)
        context.coordinator.lastMeasuredHeight = measured.height
        return measured
    }

    @MainActor
    final class Coordinator: NSObject, NSTextViewDelegate {
        var parent: CoordinatorChatComposerTextView
        let measurement = CoordinatorChatComposerMeasurement()
        var lastProposedWidth: CGFloat?
        var lastMeasuredHeight: CGFloat?
        /// True while a text-view edit is being copied to the binding, so the
        /// resulting update does not write the same string back.
        var isEditing = false

        init(_ parent: CoordinatorChatComposerTextView) {
            self.parent = parent
        }

        func textDidChange(_ notification: Notification) {
            guard let textView = notification.object as? NSTextView else { return }
            let nextText = textView.string
            let width = max(lastProposedWidth ?? textView.enclosingScrollView?.bounds.width ?? 280, 40)
            let nextSize = measurement.size(for: nextText, width: width)
            let heightChanged = lastMeasuredHeight.map { abs(nextSize.height - $0) >= 0.5 } ?? true
            lastMeasuredHeight = nextSize.height
            isEditing = true
            if let onEditorTextChange = parent.onEditorTextChange {
                onEditorTextChange(nextText, heightChanged)
            } else {
                parent.text = nextText
            }
            if heightChanged {
                textView.enclosingScrollView?.invalidateIntrinsicContentSize()
            }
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
/// without inserting graphics into the text view, and suppresses AppKit's
/// `NSTextCheckingController` while automatic text checking is disabled.
///
/// Even when continuous spell checking, spelling correction, and text
/// completion are disabled, `-[NSTextView didChangeText]` messages
/// `[[self textCheckingController] didChangeTextInRange:]`, whose
/// `_showCorrectionIndicatorUnderlines` calls `+[NSSpellChecker sharedSpellChecker]`
/// synchronously on the main thread before checking whether any underline ranges
/// exist. `-[NSSpellChecker init]` performs synchronous IPC to
/// `com.apple.pbs.fetch_services`, `cfprefsd`, and `notifyd`, which can add a
/// first-key wait.
@MainActor
final class CoordinatorChatComposerNSTextView: NSTextView {
    private static let textCheckingControllerSelector = NSSelectorFromString("textCheckingController")
    private static let superTextCheckingControllerIMP: (@convention(c) (NSTextView, Selector) -> NSTextCheckingController?)? = {
        guard let method = class_getInstanceMethod(NSTextView.self, textCheckingControllerSelector) else {
            return nil
        }
        return unsafeBitCast(
            method_getImplementation(method),
            to: (@convention(c) (NSTextView, Selector) -> NSTextCheckingController?).self
        )
    }()

    var imagePasteHandler: ((NSPasteboard) -> Void)?

    var pasteboardProvider: () -> NSPasteboard = { .general }

    private var explicitTextCheckingRequested = false

    /// Disables automatic substitutions, linguistic checking, and completions so
    /// a slash-prefixed message reaches the coordinator verbatim and ordinary
    /// typing does not allocate `NSTextCheckingController`. Inline predictions,
    /// math completion, and Writing Tools are not explicitly disabled, but the
    /// first two need a text-checking controller and therefore cannot produce
    /// suggestions while `currentTextCheckingController()` returns nil.
    func disableAutomaticTextChecking() {
        isAutomaticQuoteSubstitutionEnabled = false
        isAutomaticDashSubstitutionEnabled = false
        isAutomaticTextReplacementEnabled = false
        isAutomaticSpellingCorrectionEnabled = false
        isAutomaticLinkDetectionEnabled = false
        isAutomaticDataDetectionEnabled = false
        isAutomaticTextCompletionEnabled = false
        isContinuousSpellCheckingEnabled = false
        isGrammarCheckingEnabled = false
        enabledTextCheckingTypes = 0
    }

    var isTextCheckingActive: Bool {
        explicitTextCheckingRequested
            || isContinuousSpellCheckingEnabled
            || isGrammarCheckingEnabled
            || isAutomaticSpellingCorrectionEnabled
            || isAutomaticTextReplacementEnabled
            || isAutomaticQuoteSubstitutionEnabled
            || isAutomaticDashSubstitutionEnabled
            || isAutomaticLinkDetectionEnabled
            || isAutomaticDataDetectionEnabled
            || isAutomaticTextCompletionEnabled
            || enabledTextCheckingTypes != 0
    }

    @objc(textCheckingController)
    func currentTextCheckingController() -> NSTextCheckingController? {
        guard isTextCheckingActive else { return nil }
        return Self.superTextCheckingControllerIMP?(self, Self.textCheckingControllerSelector)
    }

    override func checkSpelling(_ sender: Any?) {
        explicitTextCheckingRequested = true
        super.checkSpelling(sender)
    }

    override func showGuessPanel(_ sender: Any?) {
        explicitTextCheckingRequested = true
        super.showGuessPanel(sender)
    }

    override func checkTextInDocument(_ sender: Any?) {
        explicitTextCheckingRequested = true
        super.checkTextInDocument(sender)
    }

    override func checkTextInSelection(_ sender: Any?) {
        explicitTextCheckingRequested = true
        super.checkTextInSelection(sender)
    }

    override func orderFrontSubstitutionsPanel(_ sender: Any?) {
        explicitTextCheckingRequested = true
        super.orderFrontSubstitutionsPanel(sender)
    }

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
/// pending, waiting for receipt, or failed with a way back.
struct CoordinatorChatOutgoingRow: View {
    let message: CoordinatorChatOutgoingMessage
    var queuedLabel = "Queued — waiting for the coordinator to receive this message"
    let onRetry: () -> Void
    let onEdit: () -> Void
    let onDismiss: () -> Void
    var onCancel: () -> Void = {}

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
            CoordinatorChatWithdrawalFooter(message: message, queuedLabel: queuedLabel, onCancel: onCancel)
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
