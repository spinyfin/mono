import SwiftUI

/// Scene roots shared by the app and window-control tests.
@MainActor
enum SecondaryWindowContent {
    static func asyncMarkdownViewer() -> some View {
        AsyncMarkdownViewerView()
            .secondaryWindowConfiguration()
    }

    static func designRenderer(content: DesignRendererContent?) -> some View {
        Group {
            if let content {
                DesignRendererView(content: content)
                    .navigationTitle(content.title)
            }
        }
        .secondaryWindowConfiguration()
    }

    static func transcriptViewer(chatModel: ChatViewModel, ref: TranscriptViewerRef?) -> some View {
        Group {
            if let ref {
                TranscriptViewerView(ref: ref)
                    .environmentObject(chatModel)
            }
        }
        .secondaryWindowConfiguration()
    }

    static func attachmentViewer(chatModel: ChatViewModel, ref: AttachmentViewerRef?) -> some View {
        Group {
            if let ref {
                AttachmentViewerView(ref: ref)
                    .environmentObject(chatModel)
            }
        }
        .secondaryWindowConfiguration()
    }

    static func reviewTerminal() -> some View {
        ReviewTerminalView()
            .secondaryWindowConfiguration()
    }

    static func attentions() -> some View {
        AttentionsView()
            .secondaryWindowConfiguration()
    }

    static func activity() -> some View {
        ActivityView()
            .secondaryWindowConfiguration()
    }

    static func metrics() -> some View {
        MetricsViewer()
            .secondaryWindowConfiguration()
    }

    static func tokenUsage(chatModel: ChatViewModel) -> some View {
        TokenUsageWindow(chatModel: chatModel)
            .secondaryWindowConfiguration()
    }

    static func gatekeeperDigest() -> some View {
        GatekeeperDigestWindow()
            .secondaryWindowConfiguration()
    }

    static func uiStalls() -> some View {
        UIStallsViewer()
            .secondaryWindowConfiguration()
    }

    static func operationalHealth() -> some View {
        OperationalHealthView()
            .secondaryWindowConfiguration()
    }

    static func terminalLoop() -> some View {
        TerminalLoopViewer()
            .secondaryWindowConfiguration()
    }
}
