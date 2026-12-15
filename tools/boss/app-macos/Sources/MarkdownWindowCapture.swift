import AppKit
import WebKit

/// WebKit paints in another process, so cacheDisplay alone omits diagrams.
/// Composite its real snapshots into the native window capture, without
/// ordering the window on screen or requesting screen-recording permission.
@MainActor
enum MarkdownWindowCapture {
    static func capture(_ window: NSWindow, to path: String) async throws {
        BossCaptureWindowConfiguration.prepareAndSettle(window)
        let (frame, nativeBitmap) = try BossWindowCapture.windowBitmap(window)
        let webViews = descendants(frame).compactMap { $0 as? WKWebView }
            .filter { $0.frame.height > 1 && !$0.isHiddenOrHasHiddenAncestor }
        guard !webViews.isEmpty else {
            try BossWindowCapture.writeCapture(nativeBitmap, window: window, to: path)
            return
        }
        var snapshots: [(NSRect, NSImage)] = []
        for web in webViews {
            let config = WKSnapshotConfiguration()
            config.rect = web.bounds
            let image = try await web.takeSnapshot(configuration: config)
            var rect = frame.convert(web.bounds, from: web)
            if frame.isFlipped { rect.origin.y = frame.bounds.height - rect.maxY }
            snapshots.append((rect, image))
        }
        let original = NSImage(size: frame.bounds.size)
        original.addRepresentation(nativeBitmap)
        guard let rep = frame.bitmapImageRepForCachingDisplay(in: frame.bounds),
              let context = NSGraphicsContext(bitmapImageRep: rep) else {
            throw BossWindowCapture.CaptureError.bitmapFailed
        }
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = context
        original.draw(in: frame.bounds)
        for (rect, image) in snapshots {
            image.draw(in: rect, from: .zero, operation: .sourceOver, fraction: 1)
        }
        NSGraphicsContext.restoreGraphicsState()
        try BossWindowCapture.writeCapture(rep, window: window, to: path)
    }

    private static func descendants(_ view: NSView) -> [NSView] {
        [view] + view.subviews.flatMap(descendants)
    }
}
