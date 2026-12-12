import AppKit

/// Read-only measurements of the real transcript. The trace contains geometry
/// and sequence numbers, never conversation text, tool arguments or credentials.
@MainActor
final class BossCoordinatorChatLiveTrace {
    struct Geometry: Codable, Equatable {
        let documentHeight: CGFloat
        let viewportHeight: CGFloat
        let offsetY: CGFloat
        let bottomGap: CGFloat
        let isAtBottom: Bool
    }

    private struct Sample: Encodable {
        let elapsed: Double
        let event: String
        let generation: String?
        let seq: UInt64
        let phase: String
        let streaming: Bool
        let geometry: Geometry?
    }

    private let model: CoordinatorChatModel
    private let window: NSWindow
    private let started = ContinuousClock.now
    private weak var scroll: NSScrollView?
    private var observers: [NSObjectProtocol] = []
    private var samples: [Sample] = []
    private var lastSeq: UInt64?
    private var lastGeometry: Geometry?

    init(model: CoordinatorChatModel, window: NSWindow) {
        self.model = model
        self.window = window
    }

    var geometry: Geometry? {
        guard let scroll, let document = scroll.documentView else { return nil }
        let viewport = scroll.contentView.bounds
        return Geometry(documentHeight: document.frame.height, viewportHeight: viewport.height,
                        offsetY: viewport.minY,
                        bottomGap: max(0, document.frame.height + scroll.contentInsets.bottom - viewport.maxY),
                        isAtBottom: CoordinatorChatScrollGeometry(offsetY: viewport.minY,
                            contentSize: document.frame.size, containerSize: viewport.size,
                            bottomInset: scroll.contentInsets.bottom).isAtBottom)
    }

    func observe() {
        // Find the production transcript marker, not the board/sidebar/composer
        // scroll views. Reattach if SwiftUI replaces the transcript container.
        if let marker = findMarker(window.contentView), let next = marker.enclosingScrollView, next !== scroll {
            observers.forEach(NotificationCenter.default.removeObserver)
            observers.removeAll()
            scroll = next
            for (name, view) in [(NSView.frameDidChangeNotification, next.documentView),
                                 (NSView.boundsDidChangeNotification, next.contentView)] {
                guard let view else { continue }
                observers.append(NotificationCenter.default.addObserver(forName: name, object: view, queue: .main) {
                    [weak self] _ in
                    MainActor.assumeIsolated { self?.record(name.rawValue) }
                })
            }
        }
        if model.lastSeq != lastSeq || geometry != lastGeometry { record("sample") }
    }

    func record(_ event: String) {
        lastSeq = model.lastSeq
        lastGeometry = geometry
        let duration = started.duration(to: .now).components
        samples.append(Sample(elapsed: Double(duration.seconds) + Double(duration.attoseconds) / 1e18,
                              event: event, generation: model.generation, seq: model.lastSeq,
                              phase: String(describing: model.connectionState.phase),
                              streaming: model.streamingDisplay != nil, geometry: geometry))
    }

    func write(to path: String) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        try encoder.encode(samples).write(to: URL(fileURLWithPath: path), options: .atomic)
    }

    private func findMarker(_ view: NSView?) -> CoordinatorChatScrollLayoutCapture.Marker? {
        guard let view else { return nil }
        if let marker = view as? CoordinatorChatScrollLayoutCapture.Marker { return marker }
        return view.subviews.lazy.compactMap { self.findMarker($0) }.first
    }
}
