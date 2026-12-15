import AppKit
import QuartzCore
import SwiftUI

/// Indefinite status animation belongs to the compositor. SwiftUI's repeating
/// symbol effect keeps its hosting graph rendering and laying out even when
/// neither the symbol nor any model value changes (including mounted tabs).
/// A layer opacity animation preserves the whole-symbol pulse without asking
/// the main thread to render every frame.
struct ProgressSymbol: NSViewRepresentable {
    let name: String
    let size: CGFloat
    var weight: NSFont.Weight = .semibold
    let color: Color
    var isPulsing = true
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func makeNSView(context: Context) -> ProgressSymbolView { ProgressSymbolView() }

    func updateNSView(_ view: ProgressSymbolView, context: Context) {
        view.configure(name: name, size: size, weight: weight, color: NSColor(color),
            pulsing: isPulsing && !reduceMotion)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: ProgressSymbolView, context: Context) -> CGSize? {
        nsView.intrinsicContentSize
    }
}

final class ProgressSymbolView: NSImageView {
    private var symbol: String?
    private var pointSize: CGFloat = 0
    private var weight: NSFont.Weight?

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        imageScaling = .scaleNone
        setAccessibilityElement(false)
    }

    required init?(coder: NSCoder) { nil }

    // The enclosing SwiftUI button owns clicks, tooltips, and accessibility.
    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    func configure(name: String, size: CGFloat, weight: NSFont.Weight, color: NSColor, pulsing: Bool) {
        if symbol != name || pointSize != size || self.weight != weight {
            symbol = name
            pointSize = size
            self.weight = weight
            image = NSImage(systemSymbolName: name, accessibilityDescription: nil)?
                .withSymbolConfiguration(.init(pointSize: size, weight: weight))
        }
        if contentTintColor != color { contentTintColor = color }
        guard let layer else { return }
        if pulsing {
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
