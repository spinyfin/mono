import SwiftUI
import WebKit

/// Shared by every markdown surface through BossCodeBlockStyle.
struct MermaidDiagramView: View {
    let source: String
    @Environment(\.colorScheme) private var colorScheme
    @StateObject private var renderer = MermaidRenderer()
    @State private var zoom = 1.0
    @State private var copied = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Mermaid").font(.caption).foregroundStyle(.secondary)
                Spacer()
                Button("Zoom out", systemImage: "minus.magnifyingglass") {
                    zoom = max(0.5, zoom - 0.25)
                }
                .labelStyle(.iconOnly)
                .disabled(zoom <= 0.5 || !renderer.ready)
                Button("Fit") {
                    zoom = 1
                    renderer.zoom(1)
                }
                    .disabled(!renderer.ready)
                Button("Zoom in", systemImage: "plus.magnifyingglass") {
                    zoom = min(4, zoom + 0.25)
                }
                .labelStyle(.iconOnly)
                .disabled(zoom >= 4 || !renderer.ready)
                Button(copied ? "Copied" : "Copy source") {
                    copied = CoordinatorChatCodeBlockCopy.copy(source, to: .general)
                }
                .accessibilityIdentifier("mermaid-copy-source")
            }
            .buttonStyle(.borderless)
            MermaidWebView(renderer: renderer)
                .frame(height: renderer.ready ? renderer.height : 1)
                .opacity(renderer.ready ? 1 : 0)
                .accessibilityHidden(!renderer.ready)
            if !renderer.ready {
                if let error = renderer.error {
                    Text(error).font(.caption).foregroundStyle(.secondary)
                        .accessibilityIdentifier("mermaid-error")
                } else {
                    Text("Rendering diagram…").font(.caption).foregroundStyle(.secondary)
                }
                ScrollView(.horizontal) {
                    Text(source).font(.system(.body, design: .monospaced))
                        .textSelection(.enabled).fixedSize(horizontal: true, vertical: true)
                }
                .accessibilityIdentifier("mermaid-source-fallback")
            }
        }
        .padding(12)
        .background(Color(nsColor: .textBackgroundColor))
        .clipShape(RoundedRectangle(cornerRadius: 8))
        .overlay {
            RoundedRectangle(cornerRadius: 8)
                .stroke(Color(nsColor: .separatorColor), lineWidth: 0.5)
                .allowsHitTesting(false)
        }
        .task(id: source + "\u{0}" + String(colorScheme == .dark)) {
            copied = false
            renderer.render(source: source, dark: colorScheme == .dark)
        }
        .onChange(of: zoom) { _, value in renderer.zoom(value) }
    }
}

private struct MermaidWebView: NSViewRepresentable {
    let renderer: MermaidRenderer

    func makeNSView(context: Context) -> WKWebView { renderer.makeWebView() }
    func updateNSView(_ view: WKWebView, context: Context) {}

    static func dismantleNSView(_ view: WKWebView, coordinator: ()) {
        view.stopLoading()
        view.configuration.userContentController.removeScriptMessageHandler(forName: "diagram")
        view.navigationDelegate = nil
    }
}
