import AppKit
import QuartzCore
import SwiftUI

extension View {
    func compositorShadow(opacity: Double, radius: CGFloat, y: CGFloat, cornerRadius: CGFloat) -> some View {
        modifier(CompositorShadowModifier(opacity: opacity, radius: radius, y: y, cornerRadius: cornerRadius))
    }
}

private struct CompositorShadowModifier: ViewModifier {
    let opacity: Double
    let radius: CGFloat
    let y: CGFloat
    let cornerRadius: CGFloat
    @Environment(\.compositorPolicy) private var policy

    func body(content: Content) -> some View {
        content
            .shadow(
                color: .black.opacity(policy.explicitShadowPaths ? 0 : opacity),
                radius: policy.explicitShadowPaths ? 0 : radius,
                y: policy.explicitShadowPaths ? 0 : y
            )
            .background {
                if policy.explicitShadowPaths && opacity > 0 {
                    CompositorShadow(opacity: Float(opacity), radius: radius, y: y, cornerRadius: cornerRadius)
                        .allowsHitTesting(false)
                        .accessibilityHidden(true)
                }
            }
    }
}

/// The shadow owns no content. Its shape depends only on its bounds, so changes
/// in a card's descendants cannot invalidate the shadow's alpha mask.
struct CompositorShadow: NSViewRepresentable {
    let opacity: Float
    let radius: CGFloat
    let y: CGFloat
    let cornerRadius: CGFloat

    func makeNSView(context: Context) -> CompositorShadowView { CompositorShadowView() }

    func updateNSView(_ view: CompositorShadowView, context: Context) {
        view.configure(opacity: opacity, radius: radius, y: y, cornerRadius: cornerRadius)
    }
}

final class CompositorShadowView: NSView {
    private var cornerRadius: CGFloat = 0
    override var isFlipped: Bool { true }

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        layer?.name = "Boss explicit shadow"
        setAccessibilityElement(false)
    }

    required init?(coder: NSCoder) { nil }
    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    func configure(opacity: Float, radius: CGFloat, y: CGFloat, cornerRadius: CGFloat) {
        self.cornerRadius = cornerRadius
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        layer?.shadowColor = NSColor.black.cgColor
        layer?.shadowOpacity = opacity
        layer?.shadowRadius = radius
        layer?.shadowOffset = CGSize(width: 0, height: y)
        applyFill()
        updatePath()
        CATransaction.commit()
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        updatePath()
        CATransaction.commit()
    }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        updatePath()
        CATransaction.commit()
    }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        applyFill()
        CATransaction.commit()
    }

    private func applyFill() {
        effectiveAppearance.performAsCurrentDrawingAppearance {
            // Opaque fill covers the path's umbra so translucent content
            // (tinted cards, material toasts) does not show a black wash.
            // The penumbra still draws outside the bounds.
            layer?.backgroundColor = NSColor.windowBackgroundColor.cgColor
            layer?.cornerRadius = cornerRadius
            layer?.cornerCurve = .continuous
            layer?.masksToBounds = false
        }
    }

    private func updatePath() {
        layer?.shadowPath = CGPath(roundedRect: bounds, cornerWidth: cornerRadius,
                                   cornerHeight: cornerRadius, transform: nil)
    }
}
