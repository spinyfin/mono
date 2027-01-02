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
    /// True when the content follows the file rather than a numbered line.
    let followsFile: Bool

    let source: DiffInlineContentSource
    /// Set when the content reads everything it shows from the object this
    /// names. A hosted view built for the same object is then left alone,
    /// so supplying the content again costs nothing and moves no focus.
    var rootToken: ObjectIdentifier?

    /// Content shown below `address`, or below the last line of `range`.
    public init<Content: View>(id: String, address: DiffLineAddress,
                               @ViewBuilder content: @escaping @MainActor () -> Content) {
        self.id = id
        self.address = address
        self.range = nil
        self.followsFile = false
        self.source = .swiftUI { AnyView(content()) }
    }

    public init<Content: View>(id: String, range: DiffLineRange,
                               @ViewBuilder content: @escaping @MainActor () -> Content) {
        self.id = id
        self.address = range.last
        self.range = range
        self.followsFile = false
        self.source = .swiftUI { AnyView(content()) }
    }

    /// Content shown below the last drawable row of `file`, or below its
    /// notice when it has no source lines.
    public init<Content: View>(id: String, afterFile file: DiffFileID,
                               @ViewBuilder content: @escaping @MainActor () -> Content) {
        self.id = id
        self.address = DiffLineAddress(file: file, side: .new, lineNumber: 0)
        self.range = nil
        self.followsFile = true
        self.source = .swiftUI { AnyView(content()) }
    }

    /// AppKit equivalent, for hosts that already have a view. The viewer takes
    /// over its frame; the host must not add it elsewhere.
    public init(id: String, address: DiffLineAddress, appKitView: NSView) {
        self.id = id
        self.address = address
        self.range = nil
        self.followsFile = false
        self.source = .appKit(appKitView)
    }

    public init(id: String, range: DiffLineRange, appKitView: NSView) {
        self.id = id
        self.address = range.last
        self.range = range
        self.followsFile = false
        self.source = .appKit(appKitView)
    }

    public init(id: String, afterFile file: DiffFileID, appKitView: NSView) {
        self.id = id
        self.address = DiffLineAddress(file: file, side: .new, lineNumber: 0)
        self.range = nil
        self.followsFile = true
        self.source = .appKit(appKitView)
    }

    var item: DiffInlineItem {
        if followsFile { return DiffInlineItem(id: id, afterFile: address.file) }
        return range.map { DiffInlineItem(id: id, range: $0) } ?? DiffInlineItem(id: id, address: address)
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

/// The focus a root-view replacement has to put back.
private struct FocusSnapshot {
    let controlIndex: Int?
    let selectedRange: NSRange?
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
    private var rootToken: ObjectIdentifier?
    private var naturalWidth: CGFloat = 0
    private var naturalWidthDirty = true
    private var isMeasuring = false
    private var lastObservedHeight: CGFloat = 0
    /// False after a measurement until the content or descriptor changes.
    private(set) var needsRemeasure = true
    /// The width used by the last measurement, if any.
    private(set) var lastMeasuredWidth: CGFloat?
    package private(set) var measureCount = 0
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
        self.rootToken = descriptor.rootToken
        super.init(frame: .zero)
        clipsToBounds = true
        addSubview(contentView)
        if let hosting {
            hosting.onInvalidate = { [weak self] in self?.contentInvalidated() }
        } else {
            contentView.postsFrameChangedNotifications = true
            NotificationCenter.default.addObserver(
                self, selector: #selector(contentFrameChanged), name: NSView.frameDidChangeNotification,
                object: contentView)
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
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
            guard let hosting, let widthModel else { return }
            if let token = descriptor.rootToken, token == rootToken { return }
            rootToken = descriptor.rootToken
            swiftUIMaker = make
            let focus = captureFocus()
            hosting.rootView = DiffInlineRoot(model: widthModel, content: make())
            restoreFocus(focus)
        case let .appKit(view):
            guard view !== contentView else { break }
            rootToken = nil
            contentView.removeFromSuperview()
            NotificationCenter.default.removeObserver(self, name: NSView.frameDidChangeNotification,
                                                      object: contentView)
            contentView = view
            hosting = nil
            widthModel = nil
            swiftUIMaker = nil
            addSubview(contentView)
            contentView.postsFrameChangedNotifications = true
            NotificationCenter.default.addObserver(
                self, selector: #selector(contentFrameChanged), name: NSView.frameDidChangeNotification,
                object: contentView)
        }
        naturalWidthDirty = true
        needsRemeasure = true
        needsLayout = true
        onNeedsLayout?()
    }

    /// Measures at `width`. The returned width is the content's
    /// width-independent minimum usable width, used to decide whether it
    /// should span both columns in side-by-side mode.
    func measure(width: CGFloat) -> (height: CGFloat, naturalWidth: CGFloat) {
        isMeasuring = true
        hosting?.isMeasuring = true
        measureCount += 1
        defer {
            hosting?.isMeasuring = false
            isMeasuring = false
        }
        if naturalWidthDirty {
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
            let probe = NSHostingController(rootView: swiftUIMaker())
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
        let fitting = contentView.fittingSize.height
        if fitting.isFinite, fitting > 0 { return fitting }
        return contentView.frame.height
    }

    private func focusableControls() -> [NSView] {
        var controls: [NSView] = []
        func visit(_ view: NSView) {
            if view !== self, !view.isHiddenOrHasHiddenAncestor,
               view.acceptsFirstResponder, view.canBecomeKeyView {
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
        let control = (responder as? NSTextField)
            ?? ((responder as? NSTextView)?.delegate as? NSView)
            ?? responder
        let controls = focusableControls()
        let index = controls.firstIndex(of: control)
        let range = (responder as? NSTextView)?.selectedRange
            ?? (control as? NSTextField)?.currentEditor()?.selectedRange
        return FocusSnapshot(controlIndex: index, selectedRange: range)
    }

    private func restoreFocus(_ snapshot: FocusSnapshot?) {
        guard let snapshot else { return }
        focusRestoreGeneration += 1
        let generation = focusRestoreGeneration
        DispatchQueue.main.async { [weak self] in
            guard let self, self.focusRestoreGeneration == generation,
                  let window = self.window else { return }
            // The user may have moved on while the new root was built.
            if let current = window.firstResponder as? NSView,
               current !== window, current !== self, !current.isDescendant(of: self) {
                return
            }
            let controls = self.focusableControls()
            guard !controls.isEmpty else { return }
            let index = snapshot.controlIndex.flatMap { $0 < controls.count ? $0 : nil } ?? 0
            let target = controls[index]
            guard window.makeFirstResponder(target) else { return }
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
        guard !isMeasuring, contentView.frame.height != lastObservedHeight else { return }
        needsRemeasure = true
        onNeedsLayout?()
    }

    package override func layout() {
        super.layout()
        var frame = contentView.frame
        frame.origin = .zero
        frame.size.width = bounds.width
        if hosting != nil { frame.size.height = bounds.height }
        contentView.frame = frame
    }
}
