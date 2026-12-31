import AppKit
import DiffModel
import DiffViewer
import SwiftUI

struct AnnotatedDiff: NSViewRepresentable {
    let document: DiffDocument
    let sample: ReviewSample
    let theme: DiffTheme
    let mode: DiffMode
    let highlighter: any SyntaxHighlighting

    func makeNSView(context: Context) -> AnnotationDiffHost { AnnotationDiffHost() }

    func updateNSView(_ host: AnnotationDiffHost, context: Context) {
        host.explanations = Dictionary(uniqueKeysWithValues: sample.fixture.annotations.map { ($0.id, $0) })
        host.diff.theme = theme
        host.diff.mode = mode
        host.diff.highlighter = highlighter
        host.diff.contents = sample.originals
        host.diff.document = document
        host.diff.annotations = sample.annotations[document.snapshotID] ?? []
    }

    static func dismantleNSView(_ host: AnnotationDiffHost, coordinator: ()) {
        host.dismiss()
        host.diff.cancelContents()
    }
}

/// The viewer owns marks and hit testing. This prototype owns the explanation
/// and its transient window-local surface, including selection and dismissal.
@MainActor
final class AnnotationDiffHost: NSView {
    let diff = DiffNSView()
    var explanations: [String: NameExplanation] = [:]
    private(set) var target: DiffAnnotationTarget?
    private(set) var pinned = false
    private(set) var card: NSHostingView<NameCard>?
    private var pending: Task<Void, Never>?
    private var monitor: Any?
    private var previousFrame: CGRect?
    override var isFlipped: Bool { true }

    init() {
        super.init(frame: .zero)
        addSubview(diff)
        diff.autoresizingMask = [.width, .height]
        diff.onAnnotationEvent = { [weak self] event in self?.receive(event) }
    }

    required init?(coder: NSCoder) { nil }

    override func layout() {
        super.layout()
        diff.frame = bounds
        let frameInWindow = convert(bounds, to: nil)
        if let previousFrame, previousFrame != frameInWindow { dismiss() }
        previousFrame = frameInWindow
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window == nil { dismiss() }
    }

    func receive(_ event: DiffAnnotationEvent) {
        switch event {
        case let .hoverEntered(target):
            guard !pinned else { return }
            dismiss()
            self.target = target
            pending = Task { [weak self] in
                do { try await Task.sleep(for: .milliseconds(350)) } catch { return }
                guard let self, self.target == target else { return }
                self.show(target, pinned: false)
            }
        case let .hoverExited(target):
            if !pinned, self.target == target { dismiss() }
        case let .activated(target, _):
            show(target, pinned: true)
        case .dismissed:
            dismiss()
        }
    }

    func show(_ target: DiffAnnotationTarget, pinned: Bool) {
        dismiss()
        guard let explanation = explanations[target.id], let root = window?.contentView else { return }
        self.target = target
        self.pinned = pinned
        let name = root.convert(target.rect, from: diff)
        let width = min(360, root.bounds.width - 24)
        let card = NSHostingView(rootView: NameCard(explanation: explanation, pinned: pinned,
            width: width, close: { [weak self] in self?.dismiss() }))
        let height = card.fittingSize.height
        // Measure with SwiftUI's intrinsic sizing enabled before taking over
        // placement. Disabling it first reports a zero-height fitting size.
        card.sizingOptions = []
        guard let frame = Self.cardFrame(name: name, bounds: root.bounds, size: NSSize(width: width, height: height),
                                         flipped: root.isFlipped) else { dismiss(); return }
        card.frame = frame
        if frame.height < height {
            card.rootView = NameCard(explanation: explanation, pinned: pinned, width: width,
                maxHeight: frame.height, close: { [weak self] in self?.dismiss() })
        }
        root.addSubview(card, positioned: .above, relativeTo: nil)
        self.card = card
        NotificationCenter.default.addObserver(self, selector: #selector(windowInactive(_:)),
            name: NSWindow.didResignKeyNotification, object: window)
        monitor = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown, .keyDown, .scrollWheel]) { [weak self] event in
            let consumed = MainActor.assumeIsolated { self?.handle(event) == nil }
            return consumed ? nil : event
        }
        if pinned {
            NSAccessibility.post(element: card, notification: .layoutChanged)
        }
    }

    /// Only positions beside available vertical space; never clamps onto the name.
    static func cardFrame(name: CGRect, bounds: CGRect, size: CGSize, flipped: Bool) -> CGRect? {
        guard size.height > 0, size.width > 0 else { return nil }
        let safe = bounds.insetBy(dx: 12, dy: 12)
        let lower = name.minY - safe.minY - 8
        let upper = safe.maxY - name.maxY - 8
        let after = flipped ? upper >= size.height || upper >= lower : !(lower >= size.height || lower >= upper)
        let available = after ? upper : lower
        guard available >= 80, size.width <= safe.width else { return nil }
        let height = min(size.height, available)
        let x = min(max(safe.minX, name.minX), safe.maxX - size.width)
        return CGRect(x: x, y: after ? name.maxY + 8 : name.minY - height - 8,
                      width: size.width, height: height)
    }

    func handle(_ event: NSEvent) -> NSEvent? {
        if event.type == .keyDown {
            if event.keyCode == 53 { dismiss(); return nil }
            return event
        }
        if event.type == .scrollWheel { dismiss(); return event }
        if let card, event.window === window,
           card.bounds.contains(card.convert(event.locationInWindow, from: nil)) { return event }
        dismiss()
        return event
    }

    func dismiss() {
        NotificationCenter.default.removeObserver(self, name: NSWindow.didResignKeyNotification, object: nil)
        pending?.cancel()
        pending = nil
        target = nil
        pinned = false
        card?.removeFromSuperview()
        card = nil
        if let monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
    }

    @objc private func windowInactive(_ notification: Notification) { dismiss() }
}

struct NameCard: View {
    let explanation: NameExplanation
    let pinned: Bool
    let width: CGFloat
    var maxHeight: CGFloat?
    let close: () -> Void

    var body: some View {
        Group {
            if let maxHeight { ScrollView { content }.frame(height: maxHeight) }
            else { content }
        }
        .frame(width: width, alignment: .leading)
        .background(ReviewStyle.paper, in: RoundedRectangle(cornerRadius: 10))
        .overlay(RoundedRectangle(cornerRadius: 10).stroke(.quaternary))
        .shadow(color: .black.opacity(0.16), radius: 7, y: 3)
        .allowsHitTesting(pinned)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Explanation for \(explanation.name)")
    }

    private var content: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .top) {
                Text(explanation.name).font(.system(size: 13, weight: .semibold, design: .monospaced))
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 4)
                Button(action: close) { Image(systemName: "xmark") }
                    .buttonStyle(.plain).accessibilityLabel("Close name explanation")
            }
            Text(explanation.value).font(.system(size: 13, weight: .semibold))
            Text(explanation.meaning).font(.system(size: 13)).fixedSize(horizontal: false, vertical: true)
            Text("\(explanation.definition.path):\(explanation.definition.line)")
                .font(.system(size: 10, design: .monospaced)).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Text(pinned ? "Pinned · Select text · Esc closes" : "Click the name to keep this open")
                .font(.system(size: 10)).foregroundStyle(.secondary)
        }
        .textSelection(.enabled)
        .padding(16).frame(width: width, alignment: .leading)
    }
}
