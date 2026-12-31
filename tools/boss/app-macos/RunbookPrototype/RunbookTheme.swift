import AppKit
import SwiftUI

enum RunbookTheme {
    // Matches BossMarkdownPalette and WorkNavigatorRow/WorkNavigatorDetail typography.
    static let ground = dynamicColor(light: 0xFBFBFD, dark: 0x101218)
    static let surface = dynamicColor(light: 0xF2F3F8, dark: 0x181B23)
    static let surfaceElevated = dynamicColor(light: 0xFFFFFF, dark: 0x1E222D)
    static let surfaceSubtle = dynamicColor(light: 0xE8EAF2, dark: 0x242936)
    static let border = dynamicColor(light: 0xD5D9E5, dark: 0x2F3545)
    static let ink = dynamicColor(light: 0x14161C, dark: 0xECEEF4)
    static let muted = dynamicColor(light: 0x565C6E, dark: 0x9AA2B5)

    // Verified truth: distinct Boss green.
    static let checkedInk = dynamicColor(light: 0x1F6A36, dark: 0x7ED896)
    static let checkedWash = dynamicColor(light: 0xE5F4EA, dark: 0x14291B)
    static let checkedBorder = dynamicColor(light: 0xA9D9B8, dark: 0x285436)

    // Unverified human claim ("Someone says it is done"): neutral slate-violet outline, never green.
    static let claimedInk = dynamicColor(light: 0x4A4E69, dark: 0xC3C7E0)
    static let claimedWash = dynamicColor(light: 0xEEEEF6, dark: 0x232533)
    static let claimedBorder = dynamicColor(light: 0xB5B9D1, dark: 0x484D6B)

    // Waiting for the owner's turn: warm amber.
    static let ownerInk = dynamicColor(light: 0x8F4B00, dark: 0xF4B76A)
    static let ownerWash = dynamicColor(light: 0xFDF2E2, dark: 0x2B2012)
    static let ownerBorder = dynamicColor(light: 0xE7BF88, dark: 0x5C421E)

    // Outside-service approval: crisp cobalt blue.
    static let approvalInk = dynamicColor(light: 0x184EA8, dark: 0x8AB4FF)
    static let approvalWash = dynamicColor(light: 0xE9F0FE, dark: 0x152238)
    static let approvalBorder = dynamicColor(light: 0x9EBDF5, dark: 0x2E4E82)

    // Agent running / ready: calm teal-indigo.
    static let agentInk = dynamicColor(light: 0x0E5E6F, dark: 0x72CEDF)
    static let agentWash = dynamicColor(light: 0xE6F4F7, dark: 0x13262C)
    static let agentBorder = dynamicColor(light: 0x9BD1DC, dark: 0x264F5B)

    // Failed check or regressed ("was true, no longer is"): terracotta red/orange.
    static let dangerInk = dynamicColor(light: 0xA12A1B, dark: 0xF69385)
    static let dangerWash = dynamicColor(light: 0xFCECE9, dark: 0x2E1816)
    static let dangerBorder = dynamicColor(light: 0xE8ACA4, dark: 0x632E29)

    static let regressedInk = dynamicColor(light: 0x9C3700, dark: 0xFFA570)
    static let regressedWash = dynamicColor(light: 0xFEF0E6, dark: 0x301D12)
    static let regressedBorder = dynamicColor(light: 0xEC6F2D, dark: 0x85441E)

    static let codeFill = dynamicColor(light: 0xECEDF4, dark: 0x13161E)

    // Standard Boss macOS text scale (13pt system body, 15pt title3, 11pt caption).
    static let titleFont = Font.title3.weight(.semibold)
    static let sectionFont = Font.headline
    static let stepTitleFont = Font.body.weight(.medium)
    static let proseFont = Font.body
    static let metaFont = Font.caption
    static let badgeFont = Font.caption.weight(.semibold)
    static let monoFont = Font.system(.caption, design: .monospaced)

    private static func dynamicColor(light: UInt32, dark: UInt32) -> Color {
        Color(nsColor: NSColor(name: nil) { appearance in
            let isDark = appearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua
            let hex = isDark ? dark : light
            return NSColor(
                srgbRed: CGFloat((hex >> 16) & 0xFF) / 255.0,
                green: CGFloat((hex >> 8) & 0xFF) / 255.0,
                blue: CGFloat(hex & 0xFF) / 255.0,
                alpha: 1.0
            )
        })
    }

    static func badgeStyle(for category: EffectiveStepCategory) -> (icon: String, ink: Color, wash: Color, border: Color) {
        switch category {
        case .checkedAndTrue:
            ("checkmark.seal.fill", checkedInk, checkedWash, checkedBorder)
        case .markedDoneNotChecked:
            ("person.crop.circle.badge.checkmark", claimedInk, claimedWash, claimedBorder)
        case .needsApproval:
            ("hand.raised.fill", approvalInk, approvalWash, approvalBorder)
        case .wasTrueNowFailing:
            ("arrow.uturn.backward.circle.fill", regressedInk, regressedWash, regressedBorder)
        case .failedOrStuck:
            ("exclamationmark.triangle.fill", dangerInk, dangerWash, dangerBorder)
        case .waitingForOwner:
            ("person.fill", ownerInk, ownerWash, ownerBorder)
        case .readyForAgent:
            ("sparkles", agentInk, agentWash, agentBorder)
        case .agentWorking:
            ("bolt.horizontal.circle.fill", agentInk, agentWash, agentBorder)
        case .checking:
            ("arrow.triangle.2.circlepath", muted, surfaceSubtle, border)
        case .cannotStartYet:
            ("lock.fill", muted, surfaceSubtle, border)
        }
    }
}
