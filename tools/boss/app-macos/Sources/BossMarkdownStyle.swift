import AppKit
import BossTableLayout
import SwiftUI
import Textual

/// Opt-in prose measure clamp, read by `proseMeasureClamped()`. `nil` (the
/// default) is a no-op, so `bossMarkdown()` on its own — the transcript
/// viewer, comment sidebar, and release notes all use it bare — renders
/// prose at its natural width exactly as before this clamp existed. Only
/// `MarkdownDocumentColumn` sets this, scoped to the document body it wraps,
/// so widening the *document* column (`MarkdownDocumentMeasure.wide`) for a
/// table doesn't also widen prose on surfaces that never asked for a wide
/// column in the first place.
private struct MarkdownProseMeasureKey: EnvironmentKey {
    static let defaultValue: CGFloat? = nil
}

/// Opts a markdown surface into the document viewer's editorial treatment.
/// Callers that only need compact structured text leave this false, retaining
/// their existing system-font typography and compact block treatment.
private struct MarkdownEditorialStyleKey: EnvironmentKey {
    static let defaultValue = false
}

/// Side-pane guides retain document body styling with smaller headings.
private struct MarkdownCompactHeadingsKey: EnvironmentKey {
    static let defaultValue = false
}

/// Enables the lightweight top-right copy button overlay on compact code blocks
/// (used by coordinator chat messages).
private struct CodeBlockCopyEnabledKey: EnvironmentKey {
    static let defaultValue = false
}

/// Exact raw text for a segmented fenced code block, read directly from the
/// message model on copy so no syntax-highlight attributes or formatting leak.
private struct CodeBlockRawTextKey: EnvironmentKey {
    static let defaultValue: String? = nil
}

/// Nested fenced-block source slices for a markdown segment. Each rendered
/// compact code block binds itself by source line range, then by unique text.
private struct CodeBlockFencedSourcesKey: EnvironmentKey {
    static let defaultValue: [CoordinatorChatFencedSource] = []
}

/// Pasteboard used by compact code-block Copy. Tests inject a unique pasteboard.
/// Optional so the default can be `nil` (use `.general`) without storing a
/// non-Sendable `NSPasteboard` in a static EnvironmentKey value.
final class CoordinatorChatCopyPasteboardBox: @unchecked Sendable {
    let pasteboard: NSPasteboard
    init(_ pasteboard: NSPasteboard) {
        self.pasteboard = pasteboard
    }
}

private struct CodeBlockCopyPasteboardKey: EnvironmentKey {
    static let defaultValue: CoordinatorChatCopyPasteboardBox? = nil
}

/// False for mounted transcript rows that are well outside the scroll viewport
/// so off-screen tables and code blocks keep their exact measured layout height
/// without instantiating dozens of nested AppKit `NSScrollView` / `NSHostingView`
/// / `NSButton` hosts.
private struct BossMarkdownViewportActiveKey: EnvironmentKey {
    static let defaultValue = true
}

extension EnvironmentValues {
    var markdownCompactHeadings: Bool {
        get { self[MarkdownCompactHeadingsKey.self] }
        set { self[MarkdownCompactHeadingsKey.self] = newValue }
    }

    var markdownProseMeasure: CGFloat? {
        get { self[MarkdownProseMeasureKey.self] }
        set { self[MarkdownProseMeasureKey.self] = newValue }
    }

    var markdownEditorialStyle: Bool {
        get { self[MarkdownEditorialStyleKey.self] }
        set { self[MarkdownEditorialStyleKey.self] = newValue }
    }

    var codeBlockCopyEnabled: Bool {
        get { self[CodeBlockCopyEnabledKey.self] }
        set { self[CodeBlockCopyEnabledKey.self] = newValue }
    }

    var codeBlockRawText: String? {
        get { self[CodeBlockRawTextKey.self] }
        set { self[CodeBlockRawTextKey.self] = newValue }
    }

    var codeBlockFencedSources: [CoordinatorChatFencedSource] {
        get { self[CodeBlockFencedSourcesKey.self] }
        set { self[CodeBlockFencedSourcesKey.self] = newValue }
    }

    var codeBlockCopyPasteboardBox: CoordinatorChatCopyPasteboardBox? {
        get { self[CodeBlockCopyPasteboardKey.self] }
        set { self[CodeBlockCopyPasteboardKey.self] = newValue }
    }

    var bossMarkdownViewportActive: Bool {
        get { self[BossMarkdownViewportActiveKey.self] }
        set { self[BossMarkdownViewportActiveKey.self] = newValue }
    }
}

/// The shared document palette. Dynamic colors keep each appearance designed
/// independently instead of deriving one from the other at render time.
enum BossMarkdownPalette {
    static let ground = token(light: 0xFBFBFD, dark: 0x101218)
    static let surface = token(light: 0xF1F2F7, dark: 0x191C24)
    static let surface2 = token(light: 0xE7E9F1, dark: 0x21252F)
    static let hairline = token(light: 0xD6D9E4, dark: 0x2E3340)
    static let inlineCodeFill = token(light: 0xE7E9F1, dark: 0x252B38)
    static let inlineCodeBorder = token(light: 0xC3C8D8, dark: 0x475269)
    static let ink = token(light: 0x14161C, dark: 0xE8EAF0)
    static let muted = token(light: 0x5A6070, dark: 0x98A0B2)
    static let accent = token(light: 0x3D4E8F, dark: 0x93A2E4)
    static let alert = token(light: 0xA6462F, dark: 0xE29379)
    static let alertWash = token(light: 0xF6E9E5, dark: 0x2A1D19)
    static let ok = token(light: 0x476B4F, dark: 0x8CBF95)
    static let okWash = token(light: 0xE6EFE8, dark: 0x17231A)

    private static func token(light: UInt, dark: UInt) -> DynamicColor {
        DynamicColor(light: color(light), dark: color(dark))
    }

    private static func color(_ hex: UInt) -> Color {
        Color(
            red: Double((hex >> 16) & 0xFF) / 255,
            green: Double((hex >> 8) & 0xFF) / 255,
            blue: Double(hex & 0xFF) / 255
        )
    }
}

private enum BossMarkdownHighlighterTheme {
    static let editorial = StructuredText.HighlighterTheme(
        foregroundColor: BossMarkdownPalette.ink,
        backgroundColor: BossMarkdownPalette.surface,
        tokenProperties: [
            .keyword: AnyTextProperty(.foregroundColor(BossMarkdownPalette.accent), .fontWeight(.semibold)),
            .builtin: AnyTextProperty(.foregroundColor(BossMarkdownPalette.accent)),
            .literal: AnyTextProperty(.foregroundColor(BossMarkdownPalette.accent), .fontWeight(.semibold)),
            .boolean: AnyTextProperty(.foregroundColor(BossMarkdownPalette.accent), .fontWeight(.semibold)),
            .string: AnyTextProperty(.foregroundColor(BossMarkdownPalette.ok)),
            .char: AnyTextProperty(.foregroundColor(BossMarkdownPalette.ok)),
            .regex: AnyTextProperty(.foregroundColor(BossMarkdownPalette.ok)),
            .url: AnyTextProperty(.foregroundColor(BossMarkdownPalette.accent)),
            .number: AnyTextProperty(.foregroundColor(BossMarkdownPalette.alert)),
            .className: AnyTextProperty(.foregroundColor(BossMarkdownPalette.ink)),
            .function: AnyTextProperty(.foregroundColor(BossMarkdownPalette.accent)),
            .functionName: AnyTextProperty(.foregroundColor(BossMarkdownPalette.accent)),
            .variable: AnyTextProperty(.foregroundColor(BossMarkdownPalette.ink)),
            .constant: AnyTextProperty(.foregroundColor(BossMarkdownPalette.ink)),
            .property: AnyTextProperty(.foregroundColor(BossMarkdownPalette.ink)),
            .comment: AnyTextProperty(.foregroundColor(BossMarkdownPalette.muted)),
            .blockComment: AnyTextProperty(.foregroundColor(BossMarkdownPalette.muted)),
            .docComment: AnyTextProperty(.foregroundColor(BossMarkdownPalette.muted)),
            .mark: AnyTextProperty(
                .foregroundColor(BossMarkdownPalette.accent),
                .backgroundColor(BossMarkdownPalette.surface2),
                .fontWeight(.bold)
            ),
            .preprocessor: AnyTextProperty(.foregroundColor(BossMarkdownPalette.accent)),
            .directive: AnyTextProperty(.foregroundColor(BossMarkdownPalette.accent)),
            .attribute: AnyTextProperty(.foregroundColor(BossMarkdownPalette.muted)),
            .tag: AnyTextProperty(.foregroundColor(BossMarkdownPalette.accent)),
            .attributeName: AnyTextProperty(.foregroundColor(BossMarkdownPalette.muted)),
            .inserted: AnyTextProperty(
                .foregroundColor(BossMarkdownPalette.ok),
                .backgroundColor(BossMarkdownPalette.okWash)
            ),
            .deleted: AnyTextProperty(
                .foregroundColor(BossMarkdownPalette.alert),
                .backgroundColor(BossMarkdownPalette.alertWash)
            ),
        ]
    )
}

/// Applies `proseMeasureClamped()`'s frame math, but only once `measure` is
/// read from the environment — the modifier itself has no property wrapper
/// access, so the read has to happen in a view.
private struct ProseMeasureClamped<Content: View>: View {
    @Environment(\.markdownProseMeasure) private var measure
    let content: Content

    var body: some View {
        if let measure {
            content
                // Fill the incoming proposal (the document column, which may
                // be wider than `measure` when a table widened it) *first*.
                // Without this, the next `.frame(maxWidth:)` sizes to the
                // child's own *ideal* width — a short block (e.g. a list
                // item) would collapse to a narrow box, and centering that
                // would misalign it against its neighbors.
                .frame(maxWidth: .infinity, alignment: .leading)
                // Clamp the now-full-width column to the readable measure.
                .frame(maxWidth: measure)
                // Center that fixed-measure column within the document
                // column, on the same axis tables are centered on.
                .frame(maxWidth: .infinity, alignment: .center)
        } else {
            content
        }
    }
}

extension View {
    /// Clamps prose content to `markdownProseMeasure` (when set) and centers
    /// the resulting column within the document measure, while keeping every
    /// prose block's own left edge aligned with its neighbors — see
    /// `ProseMeasureClamped` for why the fill-then-clamp-then-center order
    /// matters.
    fileprivate func proseMeasureClamped() -> some View {
        ProseMeasureClamped(content: self)
    }
}

/// Editorial measurements stay relative to SwiftUI's system body font. That
/// keeps the document reader's proportions intact as Dynamic Type changes.
enum MarkdownEditorialMetrics {
    /// Slightly enlarge long-form prose while retaining the user's system
    /// type-size preference as the source of truth.
    static let bodyScale: CGFloat = 1.12

    /// H1–H6 descend from the editorial body size, not a fixed point scale.
    /// The first three levels follow the reference hierarchy directly; the
    /// remaining levels provide a smooth continuation for deeply structured
    /// documents.
    static let headingScales: [CGFloat] = [
        2.75,
        1.30,
        1.10,
        1.00,
        0.94,
        0.88,
    ].map { $0 * bodyScale }

    /// A fenced block is smaller than prose, but still follows the enlarged
    /// editorial body size instead of falling back to the compact scale.
    static let codeBlockScale: CGFloat = 0.82 * bodyScale

    /// Extra leading between a paragraph's wrapped lines, in ems of that
    /// paragraph's own (already `bodyScale`d) font. SwiftUI `lineSpacing` is
    /// additional to the font's natural line box: measured via NSFont at the
    /// enlarged editorial body size (19.04pt), the system sans's natural box
    /// is ~1.178em, so 0.47em of extra leading yields an effective line
    /// height of ~1.65em — the top of the 1.6–1.65 reference range.
    static let editorialBodyLeading: CGFloat = 0.47

    /// The compact surfaces' leading, unchanged from Textual's GitHub
    /// paragraph style.
    static let compactBodyLeading: CGFloat = 0.25

    /// How much further apart consecutive list items sit than the wrapped
    /// lines inside one item, in ems of the body font. Small on purpose: a
    /// markdown list is tight, so the gap must read as item separation
    /// without approaching the 1em paragraph gap.
    static let listItemSeparation: CGFloat = 0.25

    /// The one leading value prose and lists share. Lines inside a list item
    /// are laid out by the paragraph style, so they inherit this directly;
    /// `listItemGap` derives the between-item gap from it so the two stay in
    /// lockstep.
    static func bodyLeading(editorial: Bool) -> CGFloat {
        editorial ? editorialBodyLeading : compactBodyLeading
    }

    /// Spacing between consecutive list items, in ems of the body font:
    /// never less than the in-item leading, plus `listItemSeparation`.
    static func listItemGap(editorial: Bool) -> CGFloat {
        bodyLeading(editorial: editorial) + listItemSeparation
    }

    /// `listItemGap` for Textual's `listItemSpacing` environment value as set
    /// at the theme root. Textual resolves that value at the *list's* font,
    /// which at the root is the environment body font before any block has
    /// applied `bodyScale`; the editorial gap is pre-multiplied so it lands at
    /// the same points as the leading inside a `bodyScale`d paragraph.
    static func rootListItemSpacing(editorial: Bool) -> FontScaled<StructuredText.BlockSpacing> {
        .fontScaled(top: listItemGap(editorial: editorial) * (editorial ? bodyScale : 1))
    }

    /// `listItemGap` for a list nested inside an editorial list item, where
    /// the item row has already applied `bodyScale` to the environment font,
    /// so the value is expressed in the scaled font's own ems.
    static let nestedEditorialListItemSpacing: FontScaled<StructuredText.BlockSpacing> =
        .fontScaled(top: listItemGap(editorial: true))

    /// Compact surfaces deliberately retain their fixed, pre-editorial
    /// heading rhythm even when their caller applies a smaller font scale.
    static let compactHeadingSpacing = StructuredText.BlockSpacing(top: 16, bottom: 8)

    /// Editorial H2 headings use this font-scaled rhythm.
    static let editorialH2Spacing = (top: CGFloat(3), bottom: CGFloat(0.75))

    /// Share the same rhythm inside StructuredText and across lazy chunks.
    static func headingSpacing(for level: Int) -> (top: CGFloat, bottom: CGFloat) {
        switch level {
        case 1: return (1.5, 1)
        case 2: return editorialH2Spacing
        case 3: return (2, 0.6)
        default: return (1.5, 0.6)
        }
    }

    static func chunkTopSpacing(for content: AttributedString) -> CGFloat {
        guard case .header(let level)? = content.runs.first?.presentationIntent?.components.first?.kind else {
            return 1
        }
        return headingSpacing(for: level).top
    }

    /// Rhythm for `CollapsibleMarkdownSection`'s disclosure summary. Kept
    /// separate from `editorialH2Spacing` because the summary is a quiet
    /// control, not a heading — it must not inherit the generous spacing
    /// that goes with the (much larger) H2 type size.
    static let disclosureControlSpacing = (top: CGFloat(1.0), bottom: CGFloat(0.5))
}

// MARK: - Heading

/// Applies the requested tracking ratio from the user's Dynamic Type-scaled
/// system body size, then derives the rendered heading size from that body.
struct EditorialHeadingTracking: ViewModifier {
    let headingScale: CGFloat
    @ScaledMetric(relativeTo: .body) private var bodySize: CGFloat = 17

    func body(content: Content) -> some View {
        content.tracking(-0.025 * bodySize * headingScale)
    }
}

struct BossHeadingStyle: StructuredText.HeadingStyle {
    let editorial: Bool

    // Maps the compact Boss type scale (26 / 22 / 18 / 16 / 14 / 14 pt) onto
    // SwiftUI's body font (17 pt on macOS) via fontScale so the rendering
    // continues to respond to dynamic-type changes.
    //
    // Not `private`: `CollapsibleMarkdownSection` (MarkdownDocumentChrome.swift)
    // renders a heading label as a plain SwiftUI `Text`, not through Textual's
    // `configuration.label`, so it can't use `.textual.fontScale`. It instead
    // reads these compact arrays directly when it is outside an editorial
    // document.
    static let compactFontScales: [CGFloat] = [
        26.0 / 17.0,
        22.0 / 17.0,
        18.0 / 17.0,
        16.0 / 17.0,
        14.0 / 17.0,
        14.0 / 17.0,
    ]
    // Not `private`: `CollapsibleMarkdownSection` uses the editorial H2
    // weight when the surrounding document opts into editorial typography.
    static let editorialWeights: [Font.Weight] = [
        .heavy, .semibold, .semibold, .semibold, .semibold, .semibold,
    ]
    // Not `private`: shared with `CollapsibleMarkdownSection` for the same
    // reason as `compactFontScales` above.
    static let compactWeights: [Font.Weight] = [
        .bold, .semibold, .semibold, .semibold, .semibold, .semibold,
    ]
    /// The macOS system body point size `compactFontScales` is expressed relative
    /// to — shared with `CollapsibleMarkdownSection` for the same reason.
    static let bodyPointSize: CGFloat = 17.0
    /// Compact heading rhythm also read by `CollapsibleMarkdownSection` when
    /// it renders outside an editorial document.
    static let headingBlockSpacingTop = MarkdownEditorialMetrics.compactHeadingSpacing.top ?? 0
    static let headingBlockSpacingBottom = MarkdownEditorialMetrics.compactHeadingSpacing.bottom ?? 0

    @ViewBuilder
    func makeBody(configuration: Configuration) -> some View {
        let level = min(max(configuration.headingLevel, 1), 6)
        if editorial {
            if level == 2 {
                VStack(alignment: .leading, spacing: 6) {
                    headingLabel(configuration: configuration, level: level)
                    Rectangle()
                        .fill(BossMarkdownPalette.hairline)
                        .frame(height: 1)
                }
                .textual.blockSpacing(editorialHeadingSpacing(for: level))
                .proseMeasureClamped()
            } else {
                headingLabel(configuration: configuration, level: level)
                    .textual.blockSpacing(editorialHeadingSpacing(for: level))
                    .proseMeasureClamped()
            }
        } else {
            headingLabel(configuration: configuration, level: level)
                .textual.blockSpacing(MarkdownEditorialMetrics.compactHeadingSpacing)
        }
    }

    @MainActor
    @ViewBuilder
    private func headingLabel(configuration: Configuration, level: Int) -> some View {
        if editorial {
            editorialHeadingLabel(configuration: configuration, level: level)
        } else {
            configuration.label
                .textual.fontScale(Self.compactFontScales[level - 1])
                .textual.lineSpacing(.fontScaled(0.125))
                .fontWeight(Self.compactWeights[level - 1])
        }
    }

    @MainActor
    @ViewBuilder
    private func editorialHeadingLabel(configuration: Configuration, level: Int) -> some View {
        let styled =
            configuration.label
            .textual.fontScale(MarkdownEditorialMetrics.headingScales[level - 1])
            .textual.lineSpacing(.fontScaled(level == 1 ? 0.05 : 0.125))
            .font(.system(.body, design: .default))
            .fontWeight(Self.editorialWeights[level - 1])
            .foregroundStyle(BossMarkdownPalette.ink)
        // Tracking tightening only applies to H1/H2; H3-H6 are left plain
        // rather than routed through the modifier with a scale of 0.
        if level <= 2 {
            styled.modifier(EditorialHeadingTracking(headingScale: MarkdownEditorialMetrics.headingScales[level - 1]))
        } else {
            styled
        }
    }

    private func editorialHeadingSpacing(for level: Int) -> FontScaled<StructuredText.BlockSpacing> {
        let spacing = MarkdownEditorialMetrics.headingSpacing(for: level)
        return .fontScaled(top: spacing.top, bottom: spacing.bottom)
    }
}

extension StructuredText.HeadingStyle where Self == BossHeadingStyle {
    static func boss(editorial: Bool) -> Self { .init(editorial: editorial) }
}

// MARK: - Paragraph

struct BossParagraphStyle: StructuredText.ParagraphStyle {
    let editorial: Bool

    // Inlined from `StructuredText.GitHubParagraphStyle.makeBody` (Textual
    // 0.3.1) rather than delegated to: `ParagraphStyle` refines
    // `DynamicProperty`, and constructing that style and calling
    // `makeBody(configuration:)` on it directly would never install its
    // dynamic-property storage in the view hierarchy. Harmless today only
    // because the library style is stateless.
    @ViewBuilder
    func makeBody(configuration: Configuration) -> some View {
        if editorial {
            configuration.label
                // The leading shared with lists — see
                // `MarkdownEditorialMetrics.bodyLeading` for the derivation.
                // Innermost, so it resolves against this paragraph's own
                // scaled body font (set by the modifiers below) and a
                // paragraph inside a list row gets the same points as prose,
                // whatever font the surrounding row sets.
                .textual.lineSpacing(.fontScaled(MarkdownEditorialMetrics.bodyLeading(editorial: true)))
                .modifier(MarkdownTaskDoneStyle())
                // Keep fontScale next (applied first) so it reads the
                // sans font set by the `.font` call below it in the chain
                // and scales *that*, mirroring BossHeadingStyle.headingLabel.
                // Reversing this order lets the later `.font` win instead,
                // silently discarding the scale.
                .textual.fontScale(MarkdownEditorialMetrics.bodyScale)
                .font(.system(.body, design: .default))
                .foregroundStyle(BossMarkdownPalette.ink)
                .textual.blockSpacing(.fontScaled(top: 0, bottom: 1))
                .proseMeasureClamped()
        } else {
            configuration.label
                .textual.lineSpacing(.fontScaled(MarkdownEditorialMetrics.bodyLeading(editorial: false)))
                .modifier(MarkdownTaskDoneStyle())
                .textual.blockSpacing(.init(top: 0, bottom: 16))
        }
    }
}

extension StructuredText.ParagraphStyle where Self == BossParagraphStyle {
    static func boss(editorial: Bool) -> Self { .init(editorial: editorial) }
}

// MARK: - List item

/// Textual uses this alignment internally for its default list-item row. Keep
/// the same first-line centering while owning the row layout needed to keep a
/// marker from contributing vertical height.
private enum BossFirstTextCenterAlignment: AlignmentID {
    static func defaultValue(in context: ViewDimensions) -> CGFloat {
        let firstLineHeight = context.height - (context[.lastTextBaseline] - context[.firstTextBaseline])
        return firstLineHeight / 2
    }
}

private extension VerticalAlignment {
    static let bossFirstTextCenter = Self(BossFirstTextCenterAlignment.self)
}

struct BossListItemStyle: StructuredText.ListItemStyle {
    let editorial: Bool

    // Textual's default style puts the marker and the block directly in an
    // HStack. Although the marker is visually smaller than body text, its
    // image/text layout box can still make the first line taller than wrapped
    // continuation lines. Give it a zero-height layout frame instead: SwiftUI
    // does not clip the marker, so its glyph and its font-scaled horizontal
    // width remain unchanged, while the block is the sole source of line
    // height. This applies equally to unordered, ordered, and nested lists.
    //
    // The lines *inside* an item are laid out by `BossParagraphStyle`, so
    // they already carry the body leading. The gap *between* items is
    // Textual's `listItemSpacing`, which the list resolves at its own font
    // and which `BossMarkdownTheme` sets at the root; a list nested inside
    // this row sees the `bodyScale`d font instead, so the row re-states the
    // gap in that font's ems and nested bullets land at the same points as
    // top-level ones.
    @ViewBuilder
    func makeBody(configuration: Configuration) -> some View {
        if editorial {
            listRow(configuration: configuration)
                .textual.listItemSpacing(MarkdownEditorialMetrics.nestedEditorialListItemSpacing)
                // fontScale innermost, `.font` outside it — see the matching
                // comment in BossParagraphStyle.makeBody.
                .textual.fontScale(MarkdownEditorialMetrics.bodyScale)
                .font(.system(.body, design: .default))
                .foregroundStyle(BossMarkdownPalette.ink)
                .proseMeasureClamped()
        } else {
            listRow(configuration: configuration)
        }
    }

    @MainActor
    private func listRow(configuration: Configuration) -> some View {
        let task = MarkdownTaskItems.task(
            in: configuration.content, itemIdentity: configuration.intent?.identity)
        return HStack(alignment: .bossFirstTextCenter, spacing: 0) {
            // A checklist item's box replaces its bullet. A number carries
            // order, so it stays in front of the box.
            if task == nil || configuration.isOrdered {
                configuration.marker
                    .frame(height: 0)
                    // Matches Textual's default `markerSpacing: .fontScaled(0.5)`
                    // without depending on its internal `WithFontScaledValue`.
                    .textual.padding(.trailing, .fontScaled(0.5))
            }
            if let task {
                MarkdownTaskCheckbox(task: task)
                    .textual.selectionExcluded()
                    .frame(height: 0)
                    .textual.padding(.trailing, .fontScaled(0.5))
                configuration.block(droppingFirst: task.dropCount)
                    .environment(\.markdownTaskDone, task.checked)
            } else {
                configuration.block
            }
        }
    }
}

extension StructuredText.ListItemStyle where Self == BossListItemStyle {
    static func boss(editorial: Bool) -> Self { .init(editorial: editorial) }
}

// MARK: - Thematic break

struct BossThematicBreakStyle: StructuredText.ThematicBreakStyle {
    let editorial: Bool

    // Same GitHub-style border color `StructuredText.GitHubThematicBreakStyle`
    // (Textual 0.3.1) uses, reproduced here rather than referenced —
    // `DynamicColor.gitHubBorder` is `internal` to the Textual module.
    private static let compactBorder = DynamicColor(
        light: Color(red: 228 / 255, green: 228 / 255, blue: 232 / 255),
        dark: Color(red: 66 / 255, green: 68 / 255, blue: 78 / 255)
    )

    // Inlined from `StructuredText.GitHubThematicBreakStyle.makeBody`
    // rather than delegated to — see `BossParagraphStyle` for why
    // constructing the library style and calling `makeBody(configuration:)`
    // on it directly bypasses `DynamicProperty` installation.
    @ViewBuilder
    func makeBody(configuration _: Configuration) -> some View {
        if editorial {
            Rectangle()
                .fill(BossMarkdownPalette.hairline)
                .frame(height: 1)
                .textual.blockSpacing(.init(top: 24, bottom: 24))
                .proseMeasureClamped()
        } else {
            Divider()
                .textual.frame(height: .fontScaled(0.25))
                .overlay(Self.compactBorder)
                .textual.blockSpacing(.init(top: 24, bottom: 24))
        }
    }
}

extension StructuredText.ThematicBreakStyle where Self == BossThematicBreakStyle {
    static func boss(editorial: Bool) -> Self { .init(editorial: editorial) }
}

// MARK: - Code block

struct BossCodeBlockStyle: StructuredText.CodeBlockStyle {
    let editorial: Bool

    @ViewBuilder
    func makeBody(configuration: Configuration) -> some View {
        if configuration.languageHint?.lowercased() == "mermaid" {
            // Overflow publishes the exclusion rectangle used by Textual's selection overlay.
            // Disable its local selection overlay: WebKit owns selection and pointer input here.
            Overflow { state in
                MermaidDiagramView(source: String(configuration.codeBlock.content.characters))
                    .frame(width: state.containerWidth)
            }
                .textual.textSelection(.disabled)
                .textual.blockSpacing(.init(top: 0, bottom: 16))
                .proseMeasureClamped()
        } else if editorial {
            Overflow {
                configuration.label
                    .textual.lineSpacing(.fontScaled(0.35))
                    .textual.fontScale(MarkdownEditorialMetrics.codeBlockScale)
                    .fixedSize(horizontal: false, vertical: true)
                    .monospaced()
                    .padding(12)
            }
            .background(BossMarkdownPalette.surface)
            .clipShape(RoundedRectangle(cornerRadius: 2))
            .overlay(alignment: .leading) {
                Rectangle()
                    .fill(BossMarkdownPalette.muted)
                    .frame(width: 2)
            }
            .overlay(
                RoundedRectangle(cornerRadius: 2)
                    .stroke(BossMarkdownPalette.hairline, lineWidth: 1)
            )
            .textual.blockSpacing(.init(top: 0, bottom: 16))
            .proseMeasureClamped()
        } else {
            BossCompactCodeBlockView(configuration: configuration)
        }
    }
}

/// Off-screen code-block container that proposes unbounded horizontal width to
/// `configuration.label` (matching `Overflow`'s `ScrollView(.horizontal)`),
/// reserves identical vertical padding (`18` bottom on horizontal overflow,
/// `12` otherwise), and avoids instantiating an AppKit `NSScrollView`,
/// `NSHostingView`, or `.onGeometryChange` observer while off screen.
private struct CompactOffscreenCodeLayout: Layout {
    let gutter: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard let subview = subviews.first else { return .zero }
        let labelSize = subview.sizeThatFits(.unspecified)
        let availableWidth = proposal.width
        let hasOverflow = availableWidth.map { labelSize.width + 24 > $0 + 1 } ?? false
        let bottomPadding: CGFloat = hasOverflow ? 18 : 12
        return CGSize(
            width: availableWidth ?? (labelSize.width + 24 + gutter),
            height: 12 + labelSize.height + bottomPadding
        )
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        guard let subview = subviews.first else { return }
        subview.place(
            at: CGPoint(x: bounds.minX + 12, y: bounds.minY + 12),
            anchor: .topLeading,
            proposal: .unspecified
        )
    }
}

private struct BossCompactCodeBlockView: View {
    let configuration: StructuredText.CodeBlockStyle.Configuration
    @Environment(\.codeBlockCopyEnabled) private var copyEnabled
    @Environment(\.codeBlockRawText) private var rawText
    @Environment(\.codeBlockFencedSources) private var fencedSources
    @Environment(\.codeBlockCopyPasteboardBox) private var copyPasteboardBox
    @Environment(\.bossMarkdownViewportActive) private var viewportActive

    @State private var copied = false
    @State private var contentWidth: CGFloat = 0
    @State private var resetTask: Task<Void, Never>?

    /// Extra trailing inset reserved for the overlay Copy button. Counted in
    /// `contentWidth` but excluded from overflow so a line that fits the
    /// viewport is not reported as overflowing because of the gutter.
    private static let copyButtonGutter: CGFloat = 56

    /// Resolved from the current environment on every evaluation (not cached
    /// in view state), so a streaming tail that grows in place copies its
    /// latest source.
    private var resolvedRawText: String? {
        if let rawText { return rawText }
        guard !fencedSources.isEmpty else { return nil }
        let parsed = CoordinatorChatCodeBlockProxyText.parsed(from: configuration.codeBlock)
        return CoordinatorChatMarkdownSegments.resolvedRawCode(
            parsedCode: parsed.text,
            sourceStartLine: parsed.startLine,
            sources: fencedSources
        )
    }

    /// Hide Copy when this block has no message-model slice: a button that
    /// falls back to formatted pasteboard text is worse than no button.
    private var showsCopyButton: Bool {
        copyEnabled && resolvedRawText != nil
    }

    var body: some View {
        let gutter = showsCopyButton ? Self.copyButtonGutter : 0
        Group {
            if viewportActive {
                ZStack(alignment: .topTrailing) {
                    AvailableWidthReader { availableWidth in
                        let hasHorizontalOverflow = availableWidth.map { contentWidth - gutter > $0 + 1 } ?? false
                        Overflow { state in
                            let viewportWidth = state.containerWidth ?? availableWidth
                            configuration.label
                                .textual.lineSpacing(.fontScaled(0.225))
                                .textual.fontScale(0.85)
                                .fixedSize(horizontal: false, vertical: true)
                                .monospaced()
                                .padding(.top, 12)
                                .padding(.bottom, hasHorizontalOverflow ? 18 : 12)
                                .padding(.leading, 12)
                                .padding(.trailing, 12 + gutter)
                                .onGeometryChange(for: CGFloat.self, of: \.size.width) { width in
                                    contentWidth = width
                                }
                                .frame(minWidth: viewportWidth, alignment: .leading)
                        }
                        .scrollIndicators(.visible, axes: .horizontal)
                        .overlay(alignment: .trailing) {
                            if hasHorizontalOverflow {
                                horizontalOverflowIndicator
                            }
                        }
                    }
                    if showsCopyButton {
                        CoordinatorChatCopyCodeButton(copied: copied, action: performCopy)
                            .fixedSize()
                            .padding(6)
                    }
                }
            } else {
                CompactOffscreenCodeLayout(gutter: gutter) {
                    configuration.label
                        .textual.lineSpacing(.fontScaled(0.225))
                        .textual.fontScale(0.85)
                        .fixedSize(horizontal: false, vertical: true)
                        .monospaced()
                }
            }
        }
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(Color(nsColor: .quaternaryLabelColor).opacity(0.18))
        )
        .clipShape(RoundedRectangle(cornerRadius: 8))
        .overlay(
            RoundedRectangle(cornerRadius: 8)
                .stroke(Color(nsColor: .separatorColor), lineWidth: 0.5)
        )
        .onDisappear {
            resetTask?.cancel()
            resetTask = nil
            copied = false
        }
        .textual.blockSpacing(.init(top: 0, bottom: 16))
    }

    private func performCopy() {
        guard let text = resolvedRawText else { return }
        guard CoordinatorChatCodeBlockCopy.copy(text, to: copyPasteboardBox?.pasteboard ?? .general) else {
            return
        }
        copied = true
        resetTask?.cancel()
        resetTask = Task {
            try? await Task.sleep(for: .seconds(1.5))
            guard !Task.isCancelled else { return }
            copied = false
        }
    }

    private var horizontalOverflowIndicator: some View {
        ZStack(alignment: .bottomTrailing) {
            LinearGradient(
                colors: [
                    Color.clear,
                    Color(nsColor: .textBackgroundColor).opacity(0.75),
                ],
                startPoint: .leading,
                endPoint: .trailing
            )
            .frame(width: 28)

            Image(systemName: "chevron.right")
                .font(.system(size: 9, weight: .semibold))
                .foregroundStyle(.secondary)
                .padding(.trailing, 5)
                .padding(.bottom, 5)
        }
        .allowsHitTesting(false)
    }

}

/// AppKit Copy control so the button is a real `NSButton` (focusable, labelled,
/// findable in the view tree). Hover styling lives on this control via
/// `showsBorderOnlyWhileMouseInside` rather than a block-wide tracking region.
private struct CoordinatorChatCopyCodeButton: NSViewRepresentable {
    var copied: Bool
    var action: () -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(action: action)
    }

    func makeNSView(context: Context) -> NSButton {
        let button = NSButton(
            title: "Copy",
            target: context.coordinator,
            action: #selector(Coordinator.clicked(_:))
        )
        button.bezelStyle = .rounded
        button.controlSize = .small
        button.isBordered = true
        button.showsBorderOnlyWhileMouseInside = true
        button.imagePosition = .imageLeading
        button.image = NSImage(systemSymbolName: "doc.on.doc", accessibilityDescription: nil)
        button.font = NSFont.systemFont(ofSize: NSFont.smallSystemFontSize, weight: .medium)
        button.setButtonType(.momentaryLight)
        button.focusRingType = .default
        button.setAccessibilityLabel("Copy code block")
        button.setAccessibilityIdentifier("coordinator-chat-copy-code")
        button.toolTip = "Copy code block"
        button.setContentHuggingPriority(.required, for: .horizontal)
        button.setContentHuggingPriority(.required, for: .vertical)
        return button
    }

    func updateNSView(_ button: NSButton, context: Context) {
        context.coordinator.action = action
        button.title = copied ? "Copied" : "Copy"
        button.image = NSImage(
            systemSymbolName: copied ? "checkmark" : "doc.on.doc",
            accessibilityDescription: nil
        )
        button.toolTip = copied ? "Copied" : "Copy code block"
        button.setAccessibilityLabel(copied ? "Copied code block" : "Copy code block")
        button.contentTintColor = copied ? .controlAccentColor : .secondaryLabelColor
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: NSButton, context: Context) -> CGSize? {
        nsView.intrinsicContentSize
    }

    final class Coordinator: NSObject {
        var action: () -> Void
        init(action: @escaping () -> Void) {
            self.action = action
        }

        @objc func clicked(_ sender: Any?) {
            action()
        }
    }
}

extension StructuredText.CodeBlockStyle where Self == BossCodeBlockStyle {
    static func boss(editorial: Bool) -> Self { .init(editorial: editorial) }
}

/// Reads the parsed code string and source line from `CodeBlockProxy.content`
/// (exposed by the Textual patch). Source positions, when present, bind the
/// block to its originating fence.
enum CoordinatorChatCodeBlockProxyText {
    struct Parsed: Equatable {
        let text: String
        let startLine: Int?
    }

    static func parsed(from proxy: StructuredText.CodeBlockProxy) -> Parsed {
        let substring = proxy.content
        let startLine = substring.runs.compactMap(\.markdownSourcePosition).first?.startLine
        return Parsed(text: String(substring.characters), startLine: startLine)
    }
}

// MARK: - Block quote

struct BossBlockQuoteStyle: StructuredText.BlockQuoteStyle {
    let editorial: Bool

    @ViewBuilder
    func makeBody(configuration: Configuration) -> some View {
        if editorial {
            HStack(spacing: 0) {
                RoundedRectangle(cornerRadius: 1.5)
                    .fill(BossMarkdownPalette.alert)
                    .frame(width: 3)
                configuration.label
                    .foregroundStyle(BossMarkdownPalette.ink)
                    .textual.padding(.horizontal, .fontScaled(1))
                    .padding(.vertical, 8)
            }
            .background(BossMarkdownPalette.alertWash)
            .clipShape(RoundedRectangle(cornerRadius: 2))
            .proseMeasureClamped()
        } else {
            HStack(spacing: 0) {
                RoundedRectangle(cornerRadius: 1.5)
                    .fill(Color.accentColor.opacity(0.6))
                    .frame(width: 3)
                configuration.label
                    .foregroundStyle(.secondary)
                    .textual.padding(.horizontal, .fontScaled(1))
            }
        }
    }
}

extension StructuredText.BlockQuoteStyle where Self == BossBlockQuoteStyle {
    static func boss(editorial: Bool) -> Self { .init(editorial: editorial) }
}

// MARK: - Table

/// Off-screen table container that proposes the exact column width directly to
/// the table (matching `ProposeWidthLayout(width: viewportWidth)`) without
/// mounting an AppKit `NSScrollView` / `NSHostingView` while off screen.
private struct CompactOffscreenTableLayout: Layout {
    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard let subview = subviews.first else { return .zero }
        let tableSize = subview.sizeThatFits(ProposedViewSize(width: proposal.width, height: nil))
        return CGSize(
            width: max(proposal.width ?? tableSize.width, 0),
            height: tableSize.height
        )
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        guard let subview = subviews.first else { return }
        let tableSize = subview.sizeThatFits(ProposedViewSize(width: bounds.width, height: nil))
        let xOffset = tableSize.width < bounds.width ? bounds.minX + (bounds.width - tableSize.width) / 2 : bounds.minX
        subview.place(
            at: CGPoint(x: xOffset, y: bounds.minY),
            anchor: .topLeading,
            proposal: ProposedViewSize(width: bounds.width, height: nil)
        )
    }
}

private struct BossTableContainer<TableContent: View>: View {
    @Environment(\.bossMarkdownViewportActive) private var viewportActive
    let editorial: Bool
    @ViewBuilder let tableContent: () -> TableContent

    var body: some View {
        if editorial || viewportActive {
            AvailableWidthReader { availableWidth in
                Overflow { state in
                    // `Overflow`'s own container width is authoritative when the
                    // scroll view has reported geometry; `availableWidth` covers
                    // the first layout pass and offscreen hosts, where
                    // `.onScrollGeometryChange` never fires.
                    let viewportWidth = state.containerWidth ?? availableWidth
                    ProposeWidthLayout(width: viewportWidth) {
                        tableContent()
                    }
                    .frame(minWidth: viewportWidth, alignment: .center)
                }
            }
        } else {
            CompactOffscreenTableLayout {
                tableContent()
            }
            .clipped()
        }
    }
}

struct BossTableStyle: StructuredText.TableStyle {
    private static let borderWidth: CGFloat = 0.5
    private static let compactCornerRadius: CGFloat = 6
    // Same semantic color as the inline-code background (just fainter), so a
    // code span inside a striped row blends rather than stacking into a
    // third shade.
    private static let compactStripeColor = Color(nsColor: .quaternaryLabelColor).opacity(0.35)

    let editorial: Bool

    func makeBody(configuration: Configuration) -> some View {
        // `Overflow` is Textual's sanctioned horizontal-scroll container: a
        // bare `ScrollView(.horizontal)` here would interfere with the
        // AppKit text-selection gestures the document view relies on.
        //
        // A `ScrollView(.horizontal)` proposes `nil` along its scroll axis
        // (measured in `MarkdownTableOverflowTests`, not assumed). Neither
        // stock `frame` bound gives a table the behaviour it needs under that
        // proposal, which is why this style drives the width through
        // `ProposeWidthLayout` instead:
        //
        // - `maxWidth` wraps cells but clamps its own reported width, so a
        //   table that cannot compress paints past a scroll extent sized to
        //   the clamp — a hard cut with nothing to scroll to.
        // - `minWidth` never strands content, but under the `nil` proposal it
        //   also never *bounds* the `Grid`, so every cell reports its full
        //   single-line width. Ordinary prose in a wide table then runs off
        //   the viewport instead of wrapping, and reading one sentence means
        //   scrolling sideways.
        //
        // `ProposeWidthLayout` proposes the viewport width and adopts the
        // `Grid`'s real answer: cells that can wrap do wrap (so a prose table
        // fits, with no clipped text), and content that genuinely cannot
        // compress reports wider than the viewport and gets a real scroll
        // extent.
        //
        // The border/background chrome is applied to the `Grid` at its
        // resolved width, then the finished, chromed table is centered — so
        // a table narrower than the column sits on the same centered axis as
        // the surrounding prose.
        BossTableContainer(editorial: editorial) {
            configuration.label
                .fixedSize(horizontal: false, vertical: true)
                .textual.tableBackground { layout in
                    Canvas { context, _ in
                        guard !editorial else { return }
                        for bounds in layout.stripedBodyRowBounds() {
                            context.fill(Path(bounds.integral), with: .style(Self.compactStripeColor))
                        }
                    }
                }
                .textual.tableOverlay { layout in
                    Canvas { context, _ in
                        if editorial {
                            drawEditorialRules(in: layout, context: &context)
                        } else {
                            for divider in layout.dividers() {
                                context.fill(
                                    Path(divider),
                                    with: .style(Color(nsColor: .separatorColor).opacity(0.4))
                                )
                            }
                        }
                    }
                }
                .padding(editorial ? 1 : Self.borderWidth)
                .overlay(
                    RoundedRectangle(cornerRadius: editorial ? 2 : Self.compactCornerRadius)
                        .stroke(
                            editorial ? BossMarkdownPalette.hairline : DynamicColor(Color(nsColor: .separatorColor)),
                            lineWidth: editorial ? 1 : Self.borderWidth
                        )
                )
        }
        .textual.tableCellSpacing(
            horizontal: Self.borderWidth,
            vertical: Self.borderWidth
        )
        .textual.blockSpacing(.init(top: 0, bottom: 16))
    }

    private func drawEditorialRules(
        in layout: StructuredText.TableLayout,
        context: inout GraphicsContext
    ) {
        guard let header = layout.rowIndices.first else { return }
        for row in layout.rowIndices {
            let bounds = layout.rowBounds(row)
            let rule = CGRect(
                x: layout.bounds.minX,
                y: bounds.maxY - 0.5,
                width: layout.bounds.width,
                height: 1
            )
            if row == header {
                context.fill(Path(rule), with: .style(BossMarkdownPalette.ink))
            } else if row != layout.rowIndices.last {
                context.fill(Path(rule), with: .style(BossMarkdownPalette.hairline))
            }
        }
    }
}

extension StructuredText.TableStyle where Self == BossTableStyle {
    static func boss(editorial: Bool) -> Self { .init(editorial: editorial) }
}

struct BossTableCellStyle: StructuredText.TableCellStyle {
    let editorial: Bool

    @ViewBuilder
    func makeBody(configuration: Configuration) -> some View {
        if editorial, configuration.row == 0 {
            // Font-level small caps, not `.textCase(.uppercase)`: Textual
            // builds each cell as interpolated `Text(AttributedString(...))`
            // runs, and SwiftUI's textCase environment does not apply to
            // those. The caption font modifier does apply.
            configuration.label
                .font(.system(.caption, design: .default).smallCaps())
                .fontWeight(.semibold)
                .foregroundStyle(BossMarkdownPalette.muted)
                .tracking(0.8)
                .textual.lineSpacing(.fontScaled(0.2))
                .padding(.vertical, 8)
                .padding(.horizontal, 12)
        } else if editorial {
            configuration.label
                .font(.system(.body, design: .default))
                .foregroundStyle(BossMarkdownPalette.ink)
                .monospacedDigit()
                .textual.lineSpacing(.fontScaled(0.4))
                .padding(.vertical, 8)
                .padding(.horizontal, 12)
        } else {
            // Inlined from Textual 0.3.1's `GitHubTableCellStyle` so the
            // compact surfaces remain untouched without constructing a style
            // with DynamicProperty storage outside Textual's view tree.
            configuration.label
                .fontWeight(configuration.row == 0 ? .semibold : .regular)
                .padding(.vertical, 6)
                .padding(.horizontal, 13)
                .textual.lineSpacing(.fontScaled(0.25))
        }
    }
}

extension StructuredText.TableCellStyle where Self == BossTableCellStyle {
    static func boss(editorial: Bool) -> Self { .init(editorial: editorial) }
}

/// Measures the parent's proposal before entering the horizontal scroll view.
/// Both flexible bounds are explicit so an intrinsically wide table cannot
/// enlarge the measured viewport and feed that width back into table layout.
private struct AvailableWidthReader<Content: View>: View {
    @State private var availableWidth: CGFloat?
    @ViewBuilder let content: (CGFloat?) -> Content

    var body: some View {
        content(availableWidth)
            .frame(minWidth: 0, maxWidth: .infinity)
            .onGeometryChange(for: CGFloat.self, of: \.size.width) { width in
                guard width > 0, availableWidth != width else { return }
                availableWidth = width
            }
    }
}

extension StructuredText.TableLayout {
    /// Body rows to stripe in the compact treatment — every other row after
    /// the header (row 0), which keeps its own distinct (bold) treatment and
    /// is never striped. Editorial tables use rules rather than fills.
    fileprivate func stripedBodyRowBounds() -> [CGRect] {
        rowIndices
            .dropFirst()
            .filter { $0.isMultiple(of: 2) }
            .map { rowBounds($0) }
    }
}

// MARK: - Inline

/// Marks code runs that need the editorial inline-code box. Textual's inline
/// style API exposes attributed-text properties, while its public text-layout
/// preference supplies the final run geometry needed to draw a rounded border.
private struct EditorialInlineCodeBoxAttribute: AttributedStringKey, TextAttribute {
    typealias Value = Bool
    static let name = "dev.spinyfin.boss.editorial-inline-code-box"
}

private struct EditorialInlineCodeBoxProperty: TextProperty {
    func apply(in attributes: inout AttributeContainer, environment _: TextEnvironmentValues) {
        attributes[EditorialInlineCodeBoxAttribute.self] = true
    }
}

/// Paints an editorial code box behind each marked inline-code run. The
/// decoration is deliberately a background: it never participates in hit
/// testing or text selection, and a fenced block remains the only code form
/// with a leading rail.
private struct EditorialInlineCodeBoxDecoration: ViewModifier {
    func body(content: Content) -> some View {
        content.backgroundPreferenceValue(Text.LayoutKey.self) { layouts in
            GeometryReader { geometry in
                Canvas { context, _ in
                    for anchoredLayout in layouts {
                        let origin = geometry[anchoredLayout.origin]
                        context.drawLayer { layer in
                            layer.translateBy(x: origin.x, y: origin.y)
                            for line in anchoredLayout.layout {
                                for run in line {
                                    guard run[EditorialInlineCodeBoxAttribute.self] != nil else { continue }
                                    let bounds = run.typographicBounds.rect
                                    let padding = bounds.height * 0.1
                                    let box = bounds.insetBy(dx: -padding, dy: -padding)
                                    let path = Path(roundedRect: box, cornerRadius: 2)
                                    layer.fill(path, with: .style(BossMarkdownPalette.inlineCodeFill))
                                    layer.stroke(
                                        path,
                                        with: .style(BossMarkdownPalette.inlineCodeBorder),
                                        lineWidth: 1
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

extension InlineStyle {
    private static let cachedEditorial = InlineStyle()
        .code(
            .font(.system(.callout, design: .monospaced)),
            .foregroundColor(BossMarkdownPalette.ink),
            .backgroundColor(BossMarkdownPalette.inlineCodeFill),
            EditorialInlineCodeBoxProperty()
        )
        .strong(.fontWeight(.semibold))
        .link(
            .foregroundColor(BossMarkdownPalette.accent),
            .underlineStyle(.single)
        )

    private static let cachedCompact = InlineStyle()
        .code(
            .font(.system(.callout, design: .monospaced)),
            .backgroundColor(Color(nsColor: .quaternaryLabelColor).opacity(0.18))
        )
        .strong(.fontWeight(.semibold))
        .link(.foregroundColor(.accentColor))

    static func boss(editorial: Bool) -> InlineStyle {
        editorial ? cachedEditorial : cachedCompact
    }
}

// MARK: - Bundle style

struct BossStructuredTextStyle: StructuredText.Style {
    @MainActor private static let cachedCompact = BossStructuredTextStyle(editorial: false, compactHeadings: false)
    @MainActor private static let cachedEditorial = BossStructuredTextStyle(editorial: true, compactHeadings: false)
    @MainActor private static let cachedEditorialCompactHeadings = BossStructuredTextStyle(editorial: true, compactHeadings: true)

    @MainActor
    static func cached(editorial: Bool, compactHeadings: Bool) -> Self {
        if editorial {
            return compactHeadings ? cachedEditorialCompactHeadings : cachedEditorial
        }
        return cachedCompact
    }

    let inlineStyle: InlineStyle
    let headingStyle: BossHeadingStyle
    let paragraphStyle: BossParagraphStyle
    let blockQuoteStyle: BossBlockQuoteStyle
    let codeBlockStyle: BossCodeBlockStyle
    let listItemStyle: BossListItemStyle
    let unorderedListMarker: StructuredText.HierarchicalSymbolListMarker
    let orderedListMarker: StructuredText.DecimalListMarker
    let tableStyle: BossTableStyle
    let tableCellStyle: BossTableCellStyle
    let thematicBreakStyle: BossThematicBreakStyle

    init(editorial: Bool, compactHeadings: Bool = false) {
        inlineStyle = .boss(editorial: editorial)
        headingStyle = .boss(editorial: editorial && !compactHeadings)
        paragraphStyle = .boss(editorial: editorial)
        blockQuoteStyle = .boss(editorial: editorial)
        codeBlockStyle = .boss(editorial: editorial)
        listItemStyle = .boss(editorial: editorial)
        unorderedListMarker = .hierarchical(.disc, .circle, .square)
        orderedListMarker = .decimal
        tableStyle = .boss(editorial: editorial)
        tableCellStyle = .boss(editorial: editorial)
        thematicBreakStyle = .boss(editorial: editorial)
    }
}

// MARK: - Entry point

private struct AppliedBossMarkdownTheme: Equatable {
    let editorial: Bool
    let compactHeadings: Bool
}

private struct AppliedBossMarkdownThemeKey: EnvironmentKey {
    static let defaultValue: AppliedBossMarkdownTheme? = nil
}

private extension EnvironmentValues {
    var appliedBossMarkdownTheme: AppliedBossMarkdownTheme? {
        get { self[AppliedBossMarkdownThemeKey.self] }
        set { self[AppliedBossMarkdownThemeKey.self] = newValue }
    }
}

private struct BossMarkdownTheme<Content: View>: View {
    @Environment(\.markdownEditorialStyle) private var isEditorial
    @Environment(\.markdownCompactHeadings) private var compactHeadings
    @Environment(\.appliedBossMarkdownTheme) private var appliedTheme
    let content: Content

    var body: some View {
        let target = AppliedBossMarkdownTheme(editorial: isEditorial, compactHeadings: compactHeadings)
        if appliedTheme == target {
            content
        } else {
            let styled = content
                .textual.structuredTextStyle(BossStructuredTextStyle.cached(editorial: isEditorial, compactHeadings: compactHeadings))
                .textual.highlighterTheme(isEditorial ? BossMarkdownHighlighterTheme.editorial : .default)
                // The gap between items is derived from the same leading the
                // paragraph style uses, so it is never tighter than the lines
                // inside one bullet.
                .textual.listItemSpacing(MarkdownEditorialMetrics.rootListItemSpacing(editorial: isEditorial))
                .environment(\.appliedBossMarkdownTheme, target)
            if isEditorial {
                styled.modifier(EditorialInlineCodeBoxDecoration())
            } else {
                styled
            }
        }
    }
}

extension View {
    /// Applies the Boss markdown theme to any `StructuredText` (or
    /// `InlineText`) descendants. Single-line seam — every call site
    /// uses this so the visual language stays coherent.
    func bossMarkdown() -> some View {
        BossMarkdownTheme(content: self)
    }
}

#Preview {
    StructuredText(
        markdown: """
            # Boss markdown

            A paragraph with **bold**, *italic*, and `inline code`.

            > A blockquote with the accent-color rail.

            ```swift
            struct Greeter {
                let name: String
            }
            ```

            | Column A | Column B |
            | -------- | -------- |
            | one      | two      |
            """
    )
    .padding()
    .bossMarkdown()
}
