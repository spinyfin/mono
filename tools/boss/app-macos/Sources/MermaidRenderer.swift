import AppKit
import WebKit

/// Routes responder-chain wheel events through the same path as WebKit's DOM events.
final class MermaidScrollForwardingWebView: WKWebView {
    var allowsVerticalScroll = false

    override func scrollWheel(with event: NSEvent) {
        let unit = event.hasPreciseScrollingDeltas ? 1.0 : 16.0
        callAsyncJavaScript("window.scrollDiagram(dx, dy)",
                            arguments: ["dx": -event.scrollingDeltaX * unit,
                                        "dy": -event.scrollingDeltaY * unit],
                            in: nil, in: .page, completionHandler: nil)
    }

    func scrollDocument(by delta: Double) {
        // Textual's horizontal Overflow container is between us and the document.
        var ancestor = enclosingScrollView
        while let scroll = ancestor,
              (scroll.documentView?.bounds.height ?? 0) <= scroll.contentView.bounds.height + 1 {
            ancestor = scroll.superview?.enclosingScrollView
        }
        guard let scroll = ancestor else { return }
        let clip = scroll.contentView
        var bounds = clip.bounds
        bounds.origin.y += delta
        clip.scroll(to: clip.constrainBoundsRect(bounds).origin)
        scroll.reflectScrolledClipView(clip)
    }
}

/// The browser has no network resources, persistent storage, or document navigation.
@MainActor
final class MermaidRenderer: NSObject, ObservableObject, WKNavigationDelegate, WKScriptMessageHandler {
    @Published private(set) var ready = false
    @Published private(set) var height: CGFloat = 200
    @Published private(set) var error: String?
    private(set) weak var webView: MermaidScrollForwardingWebView?
    private let pageURLProvider: () -> URL?
    private var loaded = false
    private var source: String?
    private var dark = false
    private var revision = UUID().uuidString
    private var timeout: Task<Void, Never>?
    private var zoomLevel = 1.0

    init(pageURLProvider: @escaping () -> URL? = { MermaidRenderer.pageURL }) {
        self.pageURLProvider = pageURLProvider
        super.init()
    }

    static var pageURL: URL? {
        let containers = [Bundle.main, Bundle(for: MermaidRenderer.self)] + Bundle.allBundles
        for container in containers {
            if let url = container.url(forResource: "BossMermaid", withExtension: "bundle"),
               let bundle = Bundle(url: url),
               let page = bundle.url(forResource: "index", withExtension: "html") {
                return page
            }
        }
        return nil
    }

    func makeWebView() -> WKWebView {
        let configuration = WKWebViewConfiguration()
        configuration.websiteDataStore = .nonPersistent()
        configuration.userContentController.add(self, name: "diagram")
        let view = MermaidScrollForwardingWebView(frame: .zero, configuration: configuration)
        view.navigationDelegate = self
        view.setValue(false, forKey: "drawsBackground")
        webView = view
        loaded = false
        if let page = pageURLProvider() {
            view.loadFileURL(page, allowingReadAccessTo: page.deletingLastPathComponent())
        } else {
            Task { fail("The bundled diagram renderer is unavailable.") }
        }
        return view
    }

    func render(source: String, dark: Bool) {
        self.source = source
        self.dark = dark
        revision = UUID().uuidString
        ready = false
        error = nil
        webView?.allowsVerticalScroll = false
        timeout?.cancel()
        if !loaded {
            guard let page = pageURLProvider() else {
                fail("The bundled diagram renderer is unavailable.")
                return
            }
            if let webView, !webView.isLoading {
                webView.loadFileURL(page, allowingReadAccessTo: page.deletingLastPathComponent())
            }
        }
        timeout = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(20)) } catch { return }
            self?.fail("The diagram renderer did not respond. Source is shown below.")
        }
        if loaded { draw() }
    }

    func zoom(_ value: Double) {
        zoomLevel = value
        webView?.callAsyncJavaScript("window.zoomDiagram(value)", arguments: ["value": value],
                                     in: nil, in: .page, completionHandler: nil)
    }

    private func draw() {
        guard let source, let webView else { return }
        let request = revision
        webView.callAsyncJavaScript(
            "await window.renderDiagram(source, dark, request); window.zoomDiagram(zoom)",
            arguments: ["source": source, "dark": dark, "request": request, "zoom": zoomLevel],
            in: nil, in: .page
        ) { [weak self] result in
            guard let self, self.revision == request else { return }
            if case .failure = result {
                self.fail("The diagram renderer could not load. Source is shown below.")
            }
        }
    }

    private func fail(_ message: String) {
        timeout?.cancel()
        webView?.allowsVerticalScroll = false
        ready = false
        error = message
    }

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        guard message.frameInfo.isMainFrame,
              let body = message.body as? [String: Any],
              body["revision"] as? String == revision else { return }
        if let delta = body["scrollY"] as? Double, delta.isFinite {
            webView?.scrollDocument(by: delta)
            return
        }
        guard let messageError = body["error"] as? String else { return }
        if !messageError.isEmpty {
            fail(messageError)
        } else if let value = body["height"] as? Double, value.isFinite, value > 0 {
            timeout?.cancel()
            height = min(600, max(32, value))
            webView?.allowsVerticalScroll = body["overflowY"] as? Bool ?? false
            error = nil
            ready = true
        }
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        loaded = true
        draw()
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: any Error) {
        loaded = false
        fail("The diagram renderer could not load. Source is shown below.")
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!,
                 withError error: any Error) {
        loaded = false
        fail("The diagram renderer could not load. Source is shown below.")
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        loaded = false
        fail("The diagram renderer stopped. Source is shown below.")
    }

    func webView(_ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction,
                 decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void) {
        decisionHandler(navigationAction.request.url == pageURLProvider() ? .allow : .cancel)
    }
}
