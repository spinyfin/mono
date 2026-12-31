import AppKit
import SwiftUI

/// Weak registrations let restoration read the placement that AppKit will draw,
/// without waiting for SwiftUI's geometry actions from the same layout pass.
@MainActor
final class CoordinatorChatNativeRowGeometry {
    private final class Row {
        weak var view: NSView?
        init(_ view: NSView) { self.view = view }
    }

    private var rows: [String: Row] = [:]
    private(set) var hasBeenUsed = false

    /// Number of currently live mounted transcript rows (weak references
    /// still alive). Zero-allocation count for responsiveness diagnostics.
    var mountedCount: Int {
        rows.values.reduce(0) { $0 + ($1.view != nil ? 1 : 0) }
    }

    func view(_ id: String) -> NSView? { rows[id]?.view }

    func note(_ id: String, view: NSView, mounted: Bool) {
        if mounted {
            hasBeenUsed = true
            if rows[id]?.view !== view { rows[id] = Row(view) }
        } else if rows[id]?.view === view {
            rows[id] = nil
        }
    }

    func frame(_ id: String, in document: NSView) -> CGRect? {
        guard let view = rows[id]?.view, view.window != nil,
              view.isDescendant(of: document), view.bounds.height > 0 else { return nil }
        return view.convert(view.bounds, to: document)
    }

    func frames(in document: NSView) -> [String: CGRect] {
        rows.keys.reduce(into: [:]) { result, id in
            result[id] = frame(id, in: document)
        }
    }
}

/// A transparent row background shared by restoration and hosting tests.
struct CoordinatorChatNativeRowProbe: NSViewRepresentable {
    let id: String
    let probe: CoordinatorChatRenderProbe?
    let tailControl: CoordinatorChatTailFollowControl?

    final class Marker: NSView {
        var entryID = ""
        weak var probe: CoordinatorChatRenderProbe?
        var tailControl: CoordinatorChatTailFollowControl?
        var acceptsRegistration = true

        func refreshRegistration() {
            let mounted = acceptsRegistration && superview != nil && window != nil
            probe?.nativeRows.note(entryID, view: self, mounted: mounted)
            tailControl?.noteNativeRow(entryID, view: self, mounted: mounted)
        }

        override func hitTest(_ point: NSPoint) -> NSView? { nil }

        override func viewDidMoveToSuperview() {
            super.viewDidMoveToSuperview()
            refreshRegistration()
        }

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            refreshRegistration()
        }

        override func viewWillDraw() {
            super.viewWillDraw()
            guard acceptsRegistration else { return }
            tailControl?.prepareForDrawing()
            probe?.willDraw?()
        }
    }

    func makeNSView(context: Context) -> Marker {
        let marker = Marker(frame: .zero)
        marker.entryID = id
        marker.probe = probe
        marker.tailControl = tailControl
        marker.refreshRegistration()
        return marker
    }

    func updateNSView(_ view: Marker, context: Context) {
        if view.probe !== probe {
            view.probe?.nativeRows.note(id, view: view, mounted: false)
            view.probe = probe
        }
        if view.tailControl != tailControl {
            view.tailControl?.noteNativeRow(id, view: view, mounted: false)
            view.tailControl = tailControl
        }
        view.refreshRegistration()
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: Marker, context: Context) -> CGSize? {
        CGSize(width: proposal.width ?? 0, height: proposal.height ?? 0)
    }

    static func dismantleNSView(_ view: Marker, coordinator: ()) {
        view.acceptsRegistration = false
        view.refreshRegistration()
    }
}
