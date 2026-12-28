import AppKit
import QuartzCore
import SwiftUI

/// Working status is steady by default: neither the app nor WindowServer
/// needs to draw idle frames. The runtime switch restores the old layer pulse.
struct ProgressSymbol: NSViewRepresentable {
    let name: String
    let size: CGFloat
    var weight: NSFont.Weight = .semibold
    let color: Color
    var isPulsing = true
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.compositorPolicy) private var policy
    @Environment(\.compositorSurfaceVisible) private var surfaceVisible
    @Environment(\.compositorReduceMotion) private var inheritedReduceMotion

    func makeNSView(context: Context) -> ProgressSymbolView { ProgressSymbolView() }

    func updateNSView(_ view: ProgressSymbolView, context: Context) {
        view.configure(name: name, size: size, weight: weight, color: NSColor(color),
            pulsing: isPulsing && policy.animates(visible: surfaceVisible, reduceMotion: reduceMotion || inheritedReduceMotion),
            suspendWhenHidden: policy.suspendHiddenAnimations)
    }

    static func dismantleNSView(_ view: ProgressSymbolView, coordinator: ()) {
        view.layer?.removeAnimation(forKey: "progress")
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: ProgressSymbolView, context: Context) -> CGSize? {
        nsView.intrinsicContentSize
    }
}

final class ProgressSymbolView: NSImageView {
    private var symbol: String?
    private var pointSize: CGFloat = 0
    private var weight: NSFont.Weight?
    private var requestedPulse = false
    private var suspendWhenHidden = true

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        imageScaling = .scaleNone
        setAccessibilityElement(false)
    }

    required init?(coder: NSCoder) { nil }

    // The enclosing SwiftUI button owns clicks, tooltips, and accessibility.
    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    func configure(name: String, size: CGFloat, weight: NSFont.Weight, color: NSColor,
                   pulsing: Bool, suspendWhenHidden: Bool = true) {
        if symbol != name || pointSize != size || self.weight != weight {
            symbol = name
            pointSize = size
            self.weight = weight
            image = NSImage(systemSymbolName: name, accessibilityDescription: nil)?
                .withSymbolConfiguration(.init(pointSize: size, weight: weight))
        }
        if contentTintColor != color { contentTintColor = color }
        requestedPulse = pulsing
        self.suspendWhenHidden = suspendWhenHidden
        updateAnimation()
    }

    // Lazy stacks can hide retained AppKit views without updating the SwiftUI
    // environment. Observe that lifecycle as well as explicit pane visibility.
    override func viewDidHide() {
        super.viewDidHide()
        updateAnimation()
    }

    override func viewDidUnhide() {
        super.viewDidUnhide()
        updateAnimation()
    }

    private func updateAnimation() {
        guard let layer else { return }
        if requestedPulse && (!suspendWhenHidden || !isHiddenOrHasHiddenAncestor) {
            guard layer.animation(forKey: "progress") == nil else { return }
            let pulse = CABasicAnimation(keyPath: "opacity")
            pulse.fromValue = 1
            pulse.toValue = 0.35
            pulse.duration = 1
            pulse.autoreverses = true
            pulse.repeatCount = .infinity
            pulse.timingFunction = CAMediaTimingFunction(name: .easeInEaseOut)
            layer.add(pulse, forKey: "progress")
        } else {
            layer.removeAnimation(forKey: "progress")
        }
    }
}
