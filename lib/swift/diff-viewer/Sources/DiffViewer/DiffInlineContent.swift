import AppKit
import DiffModel
import SwiftUI

/// Host content to show between two lines. The viewer places and sizes it; it
/// never interprets what the content is.
@MainActor
public struct DiffInlineContent: Identifiable {
    /// Stable identity. Reusing it for new content keeps the hosted view, its
    /// focus and any text being edited.
    public let id: String
    /// The line the content follows. For a range this is its last line.
    public let address: DiffLineAddress
    /// The range the content belongs to, when it has one.
    public let range: DiffLineRange?

    let source: DiffInlineContentSource

    /// Content shown below `address`, or below the last line of `range`.
    public init<Content: View>(id: String, address: DiffLineAddress,
                               @ViewBuilder content: @escaping @MainActor () -> Content) {
        self.id = id
        self.address = address
        self.range = nil
        self.source = .swiftUI { AnyView(content()) }
    }

    public init<Content: View>(id: String, range: DiffLineRange,
                               @ViewBuilder content: @escaping @MainActor () -> Content) {
        self.id = id
        self.address = range.last
        self.range = range
        self.source = .swiftUI { AnyView(content()) }
    }

    /// AppKit equivalent, for hosts that already have a view. The viewer takes
    /// over its frame; the host must not add it elsewhere. Frame height changes
    /// are followed automatically. If the view changes its intrinsic or
    /// constraint-driven size without changing its frame, call
    /// `DiffNSView.invalidateInlineContent(_:)` after the change.
    public init(id: String, address: DiffLineAddress, appKitView: NSView) {
        self.id = id
        self.address = address
        self.range = nil
        self.source = .appKit(appKitView)
    }

    /// AppKit equivalent for a range. As with `init(id:address:appKitView:)`,
    /// call `DiffNSView.invalidateInlineContent(_:)` when the view's intrinsic
    /// or constraint-driven size changes without a frame change.
    public init(id: String, range: DiffLineRange, appKitView: NSView) {
        self.id = id
        self.address = range.last
        self.range = range
        self.source = .appKit(appKitView)
    }

    var item: DiffInlineItem {
        range.map { DiffInlineItem(id: id, range: $0) } ?? DiffInlineItem(id: id, address: address)
    }
}

@MainActor
enum DiffInlineContentSource {
    case swiftUI(@MainActor () -> AnyView)
    case appKit(NSView)
}

/// Keeps the hosted view's state. Content is measured at a fixed width so
/// that its height is the height it will actually use.
@MainActor
final class DiffInlineRootModel: ObservableObject {
    @Published var width: CGFloat?
}

struct DiffInlineRoot: View {
    @ObservedObject var model: DiffInlineRootModel
    let content: AnyView

    var body: some View {
        VStack(alignment: .leading, spacing: 0) { content }
            .frame(width: model.width, alignment: .topLeading)
    }
}

@MainActor
final class DiffInlineHostingView: NSHostingView<DiffInlineRoot> {
    var onInvalidate: (() -> Void)?
    var isMeasuring = false
    private var lastIntrinsicSize = NSSize.zero

    override func invalidateIntrinsicContentSize() {
        super.invalidateIntrinsicContentSize()
        if !isMeasuring { onInvalidate?() }
    }

    override func layout() {
        super.layout()
        // NSHostingView does not always call `invalidateIntrinsicContentSize`
        // when the content it hosts changes size under a manually laid-out
        // parent. Comparing after layout catches that case too.
        let size = intrinsicContentSize
        guard size != lastIntrinsicSize else { return }
        lastIntrinsicSize = size
        if !isMeasuring { onInvalidate?() }
    }
}

/// The focus a root-view replacement has to put back. `focusedView` is the
/// actual first responder, which may be an NSTextView whose delegate is not a
/// view (for example a SwiftUI TextEditor). `controlIndex` points at the
/// editable control that owns a field editor, when there is one.
private struct FocusSnapshot {
    let focusedView: NSView
    let controlIndex: Int?
    let controlCount: Int
    let controlClass: AnyClass?
    let prefersControlIndex: Bool
    let selectedRange: NSRange?
}

private extension NSLayoutConstraint.Attribute {
    /// Vertical attributes can make `fittingSize` an explicitly chosen height
    /// rather than a value derived from the frame or intrinsic content size.
    var isVertical: Bool {
        switch self {
        case .top, .bottom, .centerY, .height, .firstBaseline, .lastBaseline:
            true
        default:
            false
        }
    }
}

/// An `NSView` the canvas can move and resize. It owns the host's view, measures
/// it at the width the layout gives it, and reports the height it uses.
@MainActor
package final class DiffInlineContentHostView: NSView {
    let id: String
    private(set) var contentView: NSView
    private var hosting: DiffInlineHostingView?
    private var widthModel: DiffInlineRootModel?
    private var swiftUIMaker: (@MainActor () -> AnyView)?
    private var naturalWidth: CGFloat = 0
    private var naturalWidthDirty = true
    var needsNaturalWidthMeasurement: Bool { naturalWidthDirty }
    private var naturalWidthProbe: NSHostingController<AnyView>?
    private var isMeasuring = false
    private var isApplyingContentFrame = false
    private var lastObservedHeight: CGFloat = 0
    /// False after a measurement until the content or descriptor changes.
    private(set) var needsRemeasure = true
    /// The width used by the last measurement, if any.
    private(set) var lastMeasuredWidth: CGFloat?
    package private(set) var measureCount = 0
    /// Number of reusable natural-width probe controllers created.
    package private(set) var naturalWidthProbeCount = 0
    /// Invalidates a focus restore when another update has started.
    private var focusRestoreGeneration = 0

    /// The canvas needs a layout pass because this content's height changed.
    var onNeedsLayout: (() -> Void)?

    init(descriptor: DiffInlineContent) {
        self.id = descriptor.id
        let made = Self.makeContent(descriptor.source)
        self.contentView = made.view
        self.hosting = made.hosting
        self.widthModel = made.model
        if case let .swiftUI(make) = descriptor.source {
            self.swiftUIMaker = make
        }
        super.init(frame: .zero)
        clipsToBounds = true
        addSubview(contentView)
        observeContent()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    package override var isFlipped: Bool {
        // The canvas stacks content from the top down. A top-left origin keeps
        // a content view that is shorter than its row from sitting at the
        // bottom with the unused space above it.
        true
    }

    deinit {
        NotificationCenter.default.removeObserver(self)
    }

    private static func makeContent(_ source: DiffInlineContentSource)
        -> (view: NSView, hosting: DiffInlineHostingView?, model: DiffInlineRootModel?) {
        switch source {
        case let .swiftUI(make):
            let model = DiffInlineRootModel()
            let hosting = DiffInlineHostingView(rootView: DiffInlineRoot(model: model, content: make()))
            hosting.sizingOptions = [.intrinsicContentSize]
            return (hosting, hosting, model)
        case let .appKit(view):
            return (view, nil, nil)
        }
    }

    func update(descriptor: DiffInlineContent) {
        switch descriptor.source {
        case let .swiftUI(make):
            swiftUIMaker = make
            let focus = captureFocus()
            if let hosting, let widthModel {
                hosting.rootView = DiffInlineRoot(model: widthModel, content: make())
            } else {
                // This host was created for an AppKit descriptor. Give the
                // SwiftUI content the same id a hosting view instead of
                // leaving the old NSView on screen.
                installContent(Self.makeContent(descriptor.source))
                naturalWidthProbe = nil
            }
            restoreFocus(focus)
        case let .appKit(view):
            guard view !== contentView else { break }
            let focus = captureFocus()
            installContent((view, nil, nil))
            swiftUIMaker = nil
            naturalWidthProbe = nil
            restoreFocus(focus)
        }
        naturalWidthDirty = true
        needsRemeasure = true
        needsLayout = true
        onNeedsLayout?()
    }

    private func observeContent() {
        if let hosting {
            hosting.onInvalidate = { [weak self] in self?.contentInvalidated() }
        } else {
            contentView.postsFrameChangedNotifications = true
            NotificationCenter.default.addObserver(
                self, selector: #selector(contentFrameChanged), name: NSView.frameDidChangeNotification,
                object: contentView)
        }
    }

    private func installContent(_ made: (view: NSView, hosting: DiffInlineHostingView?,
                                         model: DiffInlineRootModel?)) {
        hosting?.onInvalidate = nil
        NotificationCenter.default.removeObserver(self, name: NSView.frameDidChangeNotification,
                                                  object: contentView)
        contentView.removeFromSuperview()
        contentView = made.view
        hosting = made.hosting
        widthModel = made.model
        lastObservedHeight = 0
        lastMeasuredWidth = nil
        addSubview(contentView)
        observeContent()
    }

    /// Marks this item for a fresh measurement on the next layout without
    /// requesting another pass. Used when the canvas is already laying out.
    func markNeedsRemeasure() {
        naturalWidthDirty = true
        needsRemeasure = true
    }

    /// Marks this item for a fresh measurement on the next layout. Use for
    /// AppKit content whose intrinsic or constraint-driven size changed
    /// without changing its frame.
    func invalidateMeasurement() {
        markNeedsRemeasure()
        needsLayout = true
        onNeedsLayout?()
    }

    /// Measures at `width`. The returned width is the content's
    /// width-independent minimum usable width, used to decide whether it
    /// should span both columns in side-by-side mode.
    func measure(width: CGFloat, includeNaturalWidth: Bool) -> (height: CGFloat, naturalWidth: CGFloat) {
        isMeasuring = true
        hosting?.isMeasuring = true
        measureCount += 1
        defer {
            hosting?.isMeasuring = false
            isMeasuring = false
        }
        if includeNaturalWidth, naturalWidthDirty {
            naturalWidth = measuredNaturalWidth()
            naturalWidthDirty = false
        }
        let width = max(0, width)
        if let widthModel, widthModel.width != width { widthModel.width = width }
        if contentView.frame.width != width { contentView.frame.size.width = width }
        layoutSubtreeIfNeeded()
        let height = max(0, currentHeight())
        lastObservedHeight = height
        lastMeasuredWidth = width
        needsRemeasure = false
        return (height, naturalWidth)
    }

    private func measuredNaturalWidth() -> CGFloat {
        if let swiftUIMaker {
            let probe: NSHostingController<AnyView>
            if let existing = naturalWidthProbe {
                existing.rootView = swiftUIMaker()
                probe = existing
            } else {
                probe = NSHostingController(rootView: swiftUIMaker())
                naturalWidthProbe = probe
                naturalWidthProbeCount += 1
            }
            let size = probe.sizeThatFits(in: CGSize(width: 0, height: CGFloat.greatestFiniteMagnitude))
            return size.width.isFinite ? max(0, size.width) : 0
        }
        contentView.layoutSubtreeIfNeeded()
        let fitting = contentView.fittingSize.width
        if fitting.isFinite, fitting > 0 { return fitting }
        let intrinsic = contentView.intrinsicContentSize.width
        if intrinsic.isFinite, intrinsic > 0 { return intrinsic }
        return 0
    }

    private func currentHeight() -> CGFloat {
        if let hosting {
            let height = hosting.intrinsicContentSize.height
            return height.isFinite ? height : 0
        }
        contentView.layoutSubtreeIfNeeded()
        let intrinsic = contentView.intrinsicContentSize.height
        let validIntrinsic = intrinsic.isFinite && intrinsic > 0 ? intrinsic : 0
        // A vertical constraint explicitly chooses the height, so a view that
        // is deliberately pinned below (or above) its intrinsic height keeps
        // that size. `fittingSize` is only trustworthy when Auto Layout
        // computes it; otherwise it is derived from the frame this viewer
        // writes, which would make an earlier measurement sticky.
        if hasConstraintDerivedHeight {
            let fitting = contentView.fittingSize.height
            if fitting.isFinite, fitting > 0 { return fitting }
        }
        if validIntrinsic > 0 { return validIntrinsic }
        // No Auto Layout or intrinsic sizing: the view's own frame is the
        // size the host follows.
        return max(0, contentView.frame.height)
    }

    private var hasConstraintDerivedHeight: Bool {
        contentView.constraints.contains {
            $0.firstAttribute.isVertical || $0.secondAttribute.isVertical
        }
    }

    private func focusableControls() -> [NSView] {
        var controls: [NSView] = []
        func visit(_ view: NSView) {
            // A text field's field editor is an implementation detail of that
            // field, not a separate control. Excluding it keeps the control
            // list stable when focus is lost and the field editor is torn down.
            let isFieldEditor = (view as? NSTextView)?.delegate is NSTextField
            if view !== self, !view.isHiddenOrHasHiddenAncestor,
               view.acceptsFirstResponder, view.canBecomeKeyView, !isFieldEditor {
                controls.append(view)
            }
            for subview in view.subviews { visit(subview) }
        }
        visit(self)
        return controls
    }

    private func captureFocus() -> FocusSnapshot? {
        guard let responder = window?.firstResponder as? NSView,
              responder === self || responder.isDescendant(of: self) else { return nil }
        let control: NSView
        let prefersControlIndex: Bool
        if let field = responder as? NSTextField {
            control = field
            prefersControlIndex = true
        } else if let editor = responder as? NSTextView,
                  let field = editor.delegate as? NSTextField {
            // A text field's first responder is its shared field editor.
            // Restore through the field so AppKit rebuilds that relationship.
            control = field
            prefersControlIndex = true
        } else {
            // This includes a SwiftUI TextEditor: its NSTextView is the
            // directly focused view and its delegate is not an NSView.
            control = responder
            prefersControlIndex = false
        }
        let controls = focusableControls()
        let index = controls.firstIndex(of: control)
        let range = (responder as? NSTextView)?.selectedRange
            ?? (control as? NSTextField)?.currentEditor()?.selectedRange
        return FocusSnapshot(focusedView: responder, controlIndex: index,
                             controlCount: controls.count, controlClass: type(of: control),
                             prefersControlIndex: prefersControlIndex, selectedRange: range)
    }

    private func restoreFocus(_ snapshot: FocusSnapshot?) {
        guard let snapshot else { return }
        focusRestoreGeneration += 1
        let generation = focusRestoreGeneration
        DispatchQueue.main.async { [weak self] in
            guard let self, self.focusRestoreGeneration == generation,
                  let window = self.window else { return }
            // A root replacement can leave focus in the host. If it did, the
            // current first responder is already right: re-making it first
            // responder would restart a field editor (ending IME composition
            // and its undo) for no reason. If the user moved outside the host,
            // leave that focus alone too.
            if window.firstResponder is NSView {
                return
            }
            let controls = self.focusableControls()
            // An index only identifies a replacement of the same control when
            // the control set's shape at that position is unchanged. Otherwise
            // the view now at that index is a neighbour or an unrelated control
            // and must not receive the old control's focus or selection.
            let indexed: NSView?
            if let index = snapshot.controlIndex, controls.indices.contains(index),
               controls.count == snapshot.controlCount,
               let controlClass = snapshot.controlClass,
               type(of: controls[index]) == controlClass {
                indexed = controls[index]
            } else {
                indexed = nil
            }
            let direct = snapshot.focusedView
            let directIsAvailable = direct.window === window
                && (direct === self || direct.isDescendant(of: self))
                && direct.acceptsFirstResponder
            let directTarget = directIsAvailable ? direct : nil
            let target = snapshot.prefersControlIndex
                ? (indexed ?? directTarget)
                : (directTarget ?? indexed)
            // The focused view may have disappeared with the old root. Never
            // guess at control 0: that could move focus to another field.
            guard let target, window.makeFirstResponder(target) else { return }
            if let range = snapshot.selectedRange {
                if let editor = (target as? NSTextField)?.currentEditor() as? NSTextView {
                    editor.selectedRange = range
                } else if let editor = target as? NSTextView {
                    editor.selectedRange = range
                }
            }
        }
    }

    private func contentInvalidated() {
        guard !isMeasuring else { return }
        needsRemeasure = true
        onNeedsLayout?()
    }

    @objc private func contentFrameChanged() {
        guard !isMeasuring, !isApplyingContentFrame,
              contentView.frame.height != lastObservedHeight else { return }
        needsRemeasure = true
        onNeedsLayout?()
    }

    package override func layout() {
        super.layout()
        // `measure` sizes the content itself. Laying out at that point would
        // overwrite the frame-sized content's height with the host's previous
        // height before it can be read.
        guard !isMeasuring else { return }
        var frame = contentView.frame
        frame.origin = .zero
        frame.size.width = bounds.width
        // AppKit content gets the measured height too, otherwise a wrapping
        // or clipped view keeps its old bounds and draws inside a short frame
        // even though the row has room for it. Frame-sized views are already
        // as tall as their measured frame.
        if hosting != nil || lastMeasuredWidth != nil {
            frame.size.height = bounds.height
        }
        guard frame != contentView.frame else { return }
        isApplyingContentFrame = true
        defer { isApplyingContentFrame = false }
        contentView.frame = frame
    }
}
