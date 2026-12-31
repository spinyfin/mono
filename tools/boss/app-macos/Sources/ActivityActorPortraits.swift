import AppKit
import SwiftUI

/// Small overlapping crew portraits for the actors behind an Activity entry.
/// Draws nothing, and takes no space, when none of them has a picture.
struct ActivityActorPortraits: View {
    let actors: [ActivityActor]
    /// Opens a picture's transcript. Pictures without a run do nothing.
    var openRun: ((ActivityActor.Run) -> Void)?

    static let size: CGFloat = 16
    static let maxShown = 3

    var body: some View {
        let (shown, hidden) = Self.layout(actors.filter { Self.picture($0.name) != nil })
        if !shown.isEmpty {
            HStack(spacing: -5) {
                ForEach(Array(shown.enumerated()), id: \.offset) { _, actor in
                    portrait(actor)
                        // The reconciler stands slightly apart from the reviewers.
                        .padding(.leading, actor.reconciler ? 8 : 0)
                }
                if !hidden.isEmpty {
                    let names = hidden.map(Self.describe).joined(separator: "\n")
                    Text("+\(hidden.count)")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .padding(.leading, 7)
                        .help(names)
                        .accessibilityLabel(names)
                }
            }
            .fixedSize()
        }
    }

    @ViewBuilder private func portrait(_ actor: ActivityActor) -> some View {
        if let picture = Self.picture(actor.name) {
            let image = Image(nsImage: picture).accessibilityLabel(Self.describe(actor))
            if let run = actor.run, let openRun {
                Button { openRun(run) } label: { image }
                    .buttonStyle(.plain)
                    .help(Self.describe(actor))
            } else {
                image.help(Self.describe(actor))
            }
        }
    }

    @MainActor private static var pictures: [String: NSImage] = [:]

    /// The character's portrait drawn once at the row's size, so that
    /// scrolling never rescales the full crop.
    @MainActor static func picture(_ name: String) -> NSImage? {
        if let cached = pictures[name] { return cached }
        guard let full = TrekIconAssets.portrait(forPersona: name) else { return nil }
        let scale = max(NSScreen.main?.backingScaleFactor ?? 2, 2)
        let pixels = Int(size * scale)
        guard let context = CGContext(
            data: nil, width: pixels, height: pixels, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ), let source = full.cgImage(forProposedRect: nil, context: nil, hints: nil) else { return nil }
        context.interpolationQuality = .high
        let fit = min(CGFloat(pixels) / CGFloat(source.width), CGFloat(pixels) / CGFloat(source.height))
        let width = CGFloat(source.width) * fit, height = CGFloat(source.height) * fit
        context.draw(source, in: CGRect(x: (CGFloat(pixels) - width) / 2, y: (CGFloat(pixels) - height) / 2,
                                        width: width, height: height))
        guard let small = context.makeImage() else { return nil }
        let picture = NSImage(cgImage: small, size: NSSize(width: size, height: size))
        pictures[name] = picture
        return picture
    }

    /// Which actors to draw and which to count in "+N". The reconciler is
    /// always drawn, last, so a large review still shows who combined it.
    static func layout(_ actors: [ActivityActor]) -> (shown: [ActivityActor], hidden: [ActivityActor]) {
        let reconcilers = actors.filter(\.reconciler).prefix(maxShown)
        let others = actors.filter { !$0.reconciler }
        let room = maxShown - reconcilers.count
        return (Array(others.prefix(room)) + reconcilers, Array(others.dropFirst(room)))
    }

    /// "Phlox, reviewed (Claude)".
    static func describe(_ actor: ActivityActor) -> String {
        let base = "\(actor.name), \(actor.role)"
        guard let agentType = actor.agentType else { return base }
        return "\(base) (\(CoordinatorSettingsPresentation.driverDisplayName(agentType)))"
    }
}
