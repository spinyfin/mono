import AppKit
#if canImport(DiffViewer)
import DiffViewer
#endif

/// Opt-in check of wheel routing in the real, presented, isolated diff window.
@MainActor
enum BossPRDiffScrollProbe {
    static func run(in window: NSWindow) throws {
        guard BossEnginePaths.isIsolatedInstance, window.isVisible else {
            throw failure("scroll probe requires a presented isolated window")
        }
        #if canImport(DiffViewer)
        guard let view = nativeView(window.contentView),
              let scroll = view.subviews.compactMap({ $0 as? NSScrollView }).first else {
            throw failure("native diff scroll view is missing")
        }
        let before = scroll.documentVisibleRect.origin
        guard let event = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2,
                                  wheel1: -240, wheel2: -120, wheel3: 0),
              let wheel = NSEvent(cgEvent: event) else {
            throw failure("could not construct a wheel event")
        }
        let center = NSPoint(x: scroll.visibleRect.midX, y: scroll.visibleRect.midY)
        let point = scroll.convert(center, to: window.contentView)
        guard let hit = window.contentView?.hitTest(point) else {
            throw failure("no view at the scroll viewport")
        }
        guard hit === view || hit.isDescendant(of: view) else {
            throw failure("wheel target is not the native diff view")
        }
        hit.scrollWheel(with: wheel)
        window.contentView?.layoutSubtreeIfNeeded()
        let after = scroll.documentVisibleRect.origin
        guard after.y > before.y, after.x > before.x else {
            throw failure("wheel did not move both axes: \(before) -> \(after)")
        }
        print("Presented diff wheel check passed: \(before) -> \(after); viewport \(scroll.documentVisibleRect.size)")
        #else
        throw failure("native diff viewer is unavailable in this build")
        #endif
    }

    #if canImport(DiffViewer)
    private static func nativeView(_ view: NSView?) -> DiffNSView? {
        guard let view else { return nil }
        if let native = view as? DiffNSView { return native }
        return view.subviews.lazy.compactMap { nativeView($0) }.first
    }
    #endif

    private static func failure(_ message: String) -> NSError {
        NSError(domain: "BossPRDiffScrollProbe", code: 1, userInfo: [NSLocalizedDescriptionKey: message])
    }
}
