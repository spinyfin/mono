import AppKit
import DiffModel

/// Colours and type size for a diff view. Start from `system`, `light` or
/// `dark` and change what you need.
public struct DiffTheme: Sendable, Equatable {
    public var background: NSColor
    public var text: NSColor
    public var secondaryText: NSColor
    public var border: NSColor
    public var headerBackground: NSColor
    public var hunkBackground: NSColor
    public var additionBackground: NSColor
    public var additionGutter: NSColor
    public var additionWord: NSColor
    /// Added-line counts and the "added" status badge.
    public var additionText: NSColor
    public var deletionBackground: NSColor
    public var deletionGutter: NSColor
    public var deletionWord: NSColor
    public var deletionText: NSColor
    /// Moved lines on both sides. Quieter than added and removed. Colour is not
    /// the only distinction: every moved line also keeps its `+`/`−` sign and a
    /// gutter marker.
    public var moveBackground: NSColor
    public var moveGutter: NSColor
    public var moveText: NSColor
    /// Where one side of a side-by-side row has no line.
    public var fillerBackground: NSColor
    /// Behind selected source text.
    public var selectionBackground: NSColor
    public var pickedBackground: NSColor
    public var pickedGutter: NSColor
    /// Conversations on lines: the selected action, links and the accent tone.
    public var commentAccent: NSColor
    /// The caution tone of a conversation's state.
    public var commentCaution: NSColor
    /// Source text colours. A kind without one is drawn in `text`.
    public var syntax: [SyntaxColor: NSColor]
    /// Point size of the monospaced code font.
    public var fontSize: CGFloat = 12
    /// The appearance the view adopts, so its scrollers match. Nil follows the host.
    public var appearanceName: NSAppearance.Name?

    public static let light = make(appearance: .aqua) { light, _ in srgb(light) }
    public static let dark = make(appearance: .darkAqua) { _, dark in srgb(dark) }
    /// Follows the view's effective appearance.
    public static let system = make(appearance: nil) { light, dark in
        let light = srgb(light)
        let dark = srgb(dark)
        return NSColor(name: nil) { appearance in
            appearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua ? dark : light
        }
    }

    /// One table of light and dark values for all three themes.
    private static func make(appearance: NSAppearance.Name?,
                             _ color: (_ light: UInt32, _ dark: UInt32) -> NSColor) -> DiffTheme {
        DiffTheme(
            background: color(0xFFFFFF, 0x0D1117),
            text: color(0x1F2328, 0xE6EDF3),
            secondaryText: color(0x656D76, 0x8B949E),
            border: color(0xD0D7DE, 0x30363D),
            headerBackground: color(0xF6F8FA, 0x161B22),
            hunkBackground: color(0xEAF5FF, 0x121D2F),
            additionBackground: color(0xE6FFEC, 0x12261E),
            additionGutter: color(0xCCFFD8, 0x1C4328),
            additionWord: color(0xABF2BC, 0x1F572D),
            additionText: color(0x1A7F37, 0x3FB950),
            deletionBackground: color(0xFFEBE9, 0x2A1619),
            deletionGutter: color(0xFFD7D5, 0x542426),
            deletionWord: color(0xFFBBB8, 0x7D2E30),
            deletionText: color(0xCF222E, 0xF85149),
            moveBackground: color(0xF6F0FF, 0x221A33),
            moveGutter: color(0xE8DCFF, 0x3A2A55),
            moveText: color(0x6E40C9, 0xC4B5FD),
            fillerBackground: color(0xEFF2F5, 0x1B2028),
            selectionBackground: color(0xB3D7FF, 0x3A5F8A),
            pickedBackground: color(0xDDF4FF, 0x12304A),
            pickedGutter: color(0xB6E3FF, 0x1B466C),
            commentAccent: color(0x0969DA, 0x58A6FF),
            commentCaution: color(0x9A6700, 0xD29922),
            syntax: [
                .comment: color(0x59636E, 0x9198A1),
                .keyword: color(0xCF222E, 0xFF7B72),
                .string: color(0x0A3069, 0xA5D6FF),
                .number: color(0x0550AE, 0x79C0FF),
                .type: color(0x953800, 0xFFA657),
                .function: color(0x6639BA, 0xD2A8FF),
                .constant: color(0x0550AE, 0x79C0FF),
                .property: color(0x0550AE, 0x79C0FF),
                .operatorSymbol: color(0x0550AE, 0x79C0FF),
                .tag: color(0x116329, 0x7EE787),
                .heading: color(0x0550AE, 0x79C0FF),
                .emphasis: color(0x8250DF, 0xD2A8FF),
                .strong: color(0x953800, 0xFFA657),
                .link: color(0x0969DA, 0x58A6FF),
            ],
            appearanceName: appearance
        )
    }

    private static func srgb(_ hex: UInt32) -> NSColor {
        NSColor(srgbRed: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
                blue: CGFloat(hex & 0xFF) / 255, alpha: 1)
    }
}

/// Sizes derived from the theme's font.
package struct DiffMetrics {
    package let font: NSFont
    package let boldFont: NSFont
    /// Width of one character cell.
    package let advance: CGFloat
    package let ascent: CGFloat
    package let descent: CGFloat
    package let lineHeight: CGFloat

    package var hunkHeight: CGFloat { lineHeight + 8 }
    package var fileHeaderHeight: CGFloat { lineHeight + 16 }
    /// Blank space above every file header but the first.
    package var fileSpacing: CGFloat { 12 }
    package var noticeHeight: CGFloat { lineHeight + 20 }
    package var tabInterval: CGFloat { advance * CGFloat(LineText.tabColumns) }
    /// Space between the gutter and the code.
    package var codePadding: CGFloat { 6 }

    package init(fontSize: CGFloat) {
        font = .monospacedSystemFont(ofSize: fontSize, weight: .regular)
        boldFont = .monospacedSystemFont(ofSize: fontSize, weight: .semibold)
        advance = ("0" as NSString).size(withAttributes: [.font: font]).width
        ascent = font.ascender
        descent = -font.descender
        lineHeight = (ascent + descent + font.leading).rounded(.up) + 3
    }
}
