import AppKit
import QuartzCore

/// Diagnostic-only traversal of the actual window tree, including mounted,
/// invisible descendants. Owners are AppKit views; SwiftUI may combine several
/// logical views into one hosting layer, so those cannot be named separately.
@MainActor
struct CompositorLayerInventory {
    struct Entry {
        let layer: CALayer
        let path: String
        let owner: String
        let opacity: Float
        let clipped: Bool
        let shadowAncestor: String?
    }

    let entries: [Entry]

    /// Include hidden layers and animation groups. A very large finite repeat
    /// count is also an indefinite animation in AppKit's progress indicators.
    static func isEndless(_ animation: CAAnimation) -> Bool {
        animation.repeatCount > 10_000 || animation.repeatDuration > 86_400
            || (animation as? CAAnimationGroup)?.animations?.contains(where: isEndless) == true
    }

    var endlessAnimations: [String] {
        entries.flatMap { entry in
            (entry.layer.animationKeys() ?? []).compactMap { key in
                guard let animation = entry.layer.animation(forKey: key), Self.isEndless(animation) else { return nil }
                return "\(entry.path) \(entry.owner) frame=\(entry.layer.frame) opacity=\(entry.opacity) "
                    + "animation=\(key) repeats=\(animation.repeatCount) shadow=\(entry.shadowAncestor ?? "none")"
            }
        }
    }

    /// A shadow that still draws from composited alpha: non-zero opacity, no
    /// path, and either a visible colour or a leftover radius from a
    /// transparent SwiftUI `.shadow`.
    static func hasUnpathedShadow(_ layer: CALayer) -> Bool {
        guard layer.shadowOpacity > 0, layer.shadowPath == nil else { return false }
        return (layer.shadowColor?.alpha ?? 0) > 0 || layer.shadowRadius > 0
    }

    var unpathedShadows: [String] {
        entries.compactMap { entry in
            let layer = entry.layer
            guard Self.hasUnpathedShadow(layer) else { return nil }
            return "\(entry.path) \(entry.owner) frame=\(layer.frame) opacity=\(entry.opacity)"
        }
    }

    var namedExplicitShadows: [Entry] {
        entries.filter { $0.layer.name == "Boss explicit shadow" }
    }

    init(window: NSWindow) {
        var owners: [ObjectIdentifier: String] = [:]
        var viewLayers: [CALayer] = []
        func collect(_ view: NSView, path: String) {
            let name = "\(path)/\(String(describing: type(of: view)))"
            if let layer = view.layer {
                owners[ObjectIdentifier(layer)] = name
                viewLayers.append(layer)
            }
            for (index, child) in view.subviews.enumerated() {
                collect(child, path: "\(name)[\(index)]")
            }
        }
        guard let view = window.contentView?.superview ?? window.contentView else {
            entries = []
            return
        }
        collect(view, path: "window")
        var result: [Entry] = []
        func walk(_ layer: CALayer, path: String, owner: String, opacity: Float, shadow: String?, clip: CGRect) {
            let effective = layer.isHidden ? 0 : opacity * layer.opacity
            let owner = owners[ObjectIdentifier(layer)] ?? owner
            let bounds = layer.convert(layer.bounds, to: nil)
            let visible = bounds.intersection(clip)
            result.append(Entry(layer: layer, path: path, owner: owner, opacity: effective,
                clipped: visible.isNull || visible.isEmpty, shadowAncestor: shadow))
            let childClip = layer.masksToBounds ? visible : clip
            let ancestor = Self.hasUnpathedShadow(layer) ? path : shadow
            for (index, child) in (layer.sublayers ?? []).enumerated() {
                walk(child, path: "\(path)/\(index)", owner: owner, opacity: effective, shadow: ancestor, clip: childClip)
            }
            if let mask = layer.mask {
                walk(mask, path: "\(path)/mask", owner: owner, opacity: effective, shadow: ancestor, clip: childClip)
            }
        }
        // A non-layer-backed frame can contain independently backed views.
        // Walk each distinct root, not only the frame view's optional layer.
        var roots: Set<ObjectIdentifier> = []
        for layer in viewLayers {
            var root = layer
            while let parent = root.superlayer { root = parent }
            guard roots.insert(ObjectIdentifier(root)).inserted else { continue }
            walk(root, path: "root\(roots.count)", owner: "window", opacity: 1, shadow: nil,
                 clip: root.convert(root.bounds, to: nil))
        }
        entries = result
    }

    func write(to path: String) throws {
        let records: [[String: Any]] = entries.map { entry in
            let layer = entry.layer
            let animations: [[String: Any]] = (layer.animationKeys() ?? []).compactMap { key in
                guard let animation = layer.animation(forKey: key) else { return nil }
                return ["key": key, "type": String(describing: type(of: animation)),
                        "keyPath": (animation as? CAPropertyAnimation)?.keyPath ?? "",
                        "repeatCount": String(animation.repeatCount), "duration": animation.duration,
                        "speed": animation.speed, "repeatDuration": animation.repeatDuration]
            }
            return ["path": entry.path, "class": String(describing: type(of: layer)),
                    "name": layer.name ?? "", "owner": entry.owner, "frame": NSStringFromRect(layer.frame),
                    "effectiveOpacity": entry.opacity, "hidden": layer.isHidden,
                    "fullyClipped": entry.clipped,
                    "presentationOpacity": layer.presentation()?.opacity ?? layer.opacity,
                    "windowFrame": NSStringFromRect(layer.convert(layer.bounds, to: nil)),
                    "speed": layer.speed, "timeOffset": layer.timeOffset,
                    "shadowOpacity": layer.shadowOpacity, "shadowRadius": layer.shadowRadius,
                    "shadowColorAlpha": layer.shadowColor?.alpha ?? 0,
                    "hasShadowPath": layer.shadowPath != nil,
                    "nearestUnpathedShadowAncestor": entry.shadowAncestor ?? "",
                    "animations": animations]
        }
        try JSONSerialization.data(withJSONObject: records, options: [.prettyPrinted, .sortedKeys])
            .write(to: URL(fileURLWithPath: path), options: .atomic)
    }
}
