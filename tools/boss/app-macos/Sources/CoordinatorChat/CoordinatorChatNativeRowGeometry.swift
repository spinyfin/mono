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
    private(set) var revision: UInt64 = 0

    func view(_ id: String) -> NSView? { rows[id]?.view }

    func bumpRevision() {
        revision &+= 1
    }

    func note(_ id: String, view: NSView, mounted: Bool) {
        if mounted {
            hasBeenUsed = true
            if rows[id]?.view !== view {
                rows[id] = Row(view)
                revision &+= 1
            }
        } else if rows[id]?.view === view {
            rows[id] = nil
            revision &+= 1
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
    var isSegment = false
    let probe: CoordinatorChatRenderProbe?
    let tailControl: CoordinatorChatTailFollowControl?

    final class Marker: NSView {
        var entryID = ""
        var isSegment = false
        weak var probe: CoordinatorChatRenderProbe?
        var tailControl: CoordinatorChatTailFollowControl?
        var acceptsRegistration = true

        func refreshRegistration() {
            let mounted = acceptsRegistration && superview != nil && window != nil
            if isSegment {
                tailControl?.noteNativeSegment(entryID, view: self, mounted: mounted)
            } else {
                probe?.nativeRows.note(entryID, view: self, mounted: mounted)
                tailControl?.noteNativeRow(entryID, view: self, mounted: mounted)
            }
        }

        override func hitTest(_ point: NSPoint) -> NSView? { nil }

        override func setFrameSize(_ newSize: NSSize) {
            let oldSize = frame.size
            super.setFrameSize(newSize)
            guard acceptsRegistration, superview != nil, window != nil, oldSize != newSize else { return }
            if isSegment {
                tailControl?.noteNativeSegmentSizeChanged(entryID)
            } else {
                probe?.nativeRows.bumpRevision()
                tailControl?.noteNativeRowSizeChanged(entryID)
            }
        }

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
            guard acceptsRegistration, !isSegment else { return }
            tailControl?.prepareForDrawing()
            probe?.willDraw?()
        }
    }

    func makeNSView(context: Context) -> Marker {
        let marker = Marker(frame: .zero)
        marker.entryID = id
        marker.isSegment = isSegment
        marker.probe = probe
        marker.tailControl = tailControl
        marker.refreshRegistration()
        return marker
    }

    func updateNSView(_ view: Marker, context: Context) {
        if view.entryID != id {
            view.acceptsRegistration = false
            view.refreshRegistration()
            view.entryID = id
            view.acceptsRegistration = true
        }
        if view.isSegment != isSegment {
            view.acceptsRegistration = false
            view.refreshRegistration()
            view.isSegment = isSegment
            view.acceptsRegistration = true
        }
        if view.probe !== probe {
            if !view.isSegment {
                view.probe?.nativeRows.note(id, view: view, mounted: false)
            }
            view.probe = probe
        }
        if view.tailControl != tailControl {
            if view.isSegment {
                view.tailControl?.noteNativeSegment(id, view: view, mounted: false)
            } else {
                view.tailControl?.noteNativeRow(id, view: view, mounted: false)
            }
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
