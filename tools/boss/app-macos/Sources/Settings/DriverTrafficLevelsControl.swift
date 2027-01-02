import SwiftUI

/// Driver Traffic as Off / A little / Normal / A lot. Percentages come from
/// the engine; this view sends one driver's level and renders what comes back.
struct DriverTrafficLevelsControl: View {
    var body: some View {
        WindowScopedOrLegacyModel {
            DriverTrafficLevelsControlBody()
        }
    }
}

private struct DriverTrafficLevelsControlBody: View {
    @EnvironmentObject private var source: SettingsModelSource
    private var chatModel: ChatViewModel { source.model }

    /// Reserved slot so hover preview text cannot shift the grid under the pointer.
    static let captionSlotHeight: CGFloat = 32

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            captionSlot
            DriverTrafficSplitBar(split: chatModel.displayedDriverTrafficSplit)
                .help("Pins can use registered drivers at 0%. Work-kind capabilities can restrict routing; Kiro requires the local Mac.")
            if chatModel.driverEffectiveRouting.allUnavailable {
                Text("Effective routing: none — every funded driver is exhausted; new work waits until a quota is available again.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityLabel("Effective routing unavailable")
            }
            levelsGrid
            if showsClaudeTogetherWithAgy3pWarning {
                Text("Claude and Antigravity (Claude) both have a share. When Claude is held for quota, its share redistributes across remaining funded drivers, including Antigravity (Claude).")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityLabel("Claude and Antigravity (Claude) both have a share")
                    .accessibilityIdentifier("driver-traffic-claude-agy3p-warning")
            }
            if let lastOn = chatModel.displayedDriverTrafficLevels.lastOn.flatMap(DriverSlug.init(rawValue:)) {
                Text("\(lastOn.displayName) is the last driver that is on and cannot be set to Off.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            OpenRouterShareNote()
            BedrockConcurrencyControls()
        }
        .padding(.vertical, 2)
        .onDisappear {
            chatModel.clearDriverTrafficLevelPreview()
        }
    }

    private var captionSlot: some View {
        Text(captionText.isEmpty ? " " : captionText)
            .font(.caption)
            .foregroundStyle(.secondary)
            .lineLimit(2)
            .frame(maxWidth: .infinity, minHeight: Self.captionSlotHeight, alignment: .topLeading)
            .opacity(captionText.isEmpty ? 0 : 1)
            .accessibilityHidden(captionText.isEmpty)
    }

    private var captionText: String {
        if chatModel.displayedDriverTrafficLevels.preview {
            return "Preview — click a level to apply."
        }
        if chatModel.displayedDriverTrafficLevels.custom {
            return "Custom percentages. Closest levels are shown; choosing a level switches to levels."
        }
        return ""
    }

    private var showsClaudeTogetherWithAgy3pWarning: Bool {
        chatModel.displayedDriverTrafficSplit.share(for: .claude) > 0
            && chatModel.displayedDriverTrafficSplit.share(for: .agy3p) > 0
    }

    private var levelsGrid: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: DriverTrafficRowMetrics.columnSpacing) {
                Color.clear
                    .frame(
                        minWidth: DriverTrafficRowMetrics.nameMinWidth,
                        maxWidth: DriverTrafficRowMetrics.nameMaxWidth
                    )
                    .frame(height: 1)
                    .layoutPriority(1)
                ForEach(DriverTrafficLevel.allCases, id: \.self) { level in
                    Text(level.displayLabel)
                        .font(.caption)
                        .multilineTextAlignment(.center)
                        .frame(width: DriverTrafficRowMetrics.radioColumnWidth)
                }
                Color.clear.frame(width: DriverTrafficRowMetrics.percentColumnWidth, height: 1)
                Color.clear.frame(width: DriverTrafficRowMetrics.effectiveWidth, height: 1)
                Spacer(minLength: 0)
                Color.clear.frame(width: DriverTrafficRowMetrics.shareBarWidth, height: 1)
            }
            ForEach(DriverSlug.allCases, id: \.self) { driver in
                let level = displayedLevel(for: driver)
                let percent = chatModel.displayedDriverTrafficSplit.share(for: driver)
                let effectiveLabel = effectiveShareLabel(for: driver)
                HStack(spacing: DriverTrafficRowMetrics.columnSpacing) {
                    HStack(spacing: 8) {
                        Circle()
                            .fill(driver.tint)
                            .frame(width: 8, height: 8)
                        Text(driver.displayName)
                            .lineLimit(2)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .frame(
                        minWidth: DriverTrafficRowMetrics.nameMinWidth,
                        maxWidth: DriverTrafficRowMetrics.nameMaxWidth,
                        alignment: .leading
                    )
                    .layoutPriority(1)
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(rowAccessibilityLabel(driver: driver, level: level, percent: percent))
                    ForEach(DriverTrafficLevel.allCases, id: \.self) { candidate in
                        DriverTrafficLevelRadio(
                            driver: driver,
                            level: candidate,
                            selected: level == candidate,
                            disabled: isOffDisabled(driver) && candidate == .off,
                            helpText: candidate == .off ? offHelp(for: driver) : nil
                        ) {
                            chatModel.setDriverTrafficLevel(driver, to: candidate)
                        } onPreview: { hovering in
                            if hovering {
                                chatModel.previewDriverTrafficLevel(driver, candidate)
                            } else {
                                chatModel.clearDriverTrafficLevelPreview(driver: driver, level: candidate)
                            }
                        }
                        .frame(width: DriverTrafficRowMetrics.radioColumnWidth)
                    }
                    Text("\(percent)%")
                        .font(.body.monospacedDigit())
                        .frame(width: DriverTrafficRowMetrics.percentColumnWidth, alignment: .leading)
                        .accessibilityHidden(true)
                    Text(effectiveLabel ?? " ")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .minimumScaleFactor(0.85)
                        .frame(width: DriverTrafficRowMetrics.effectiveWidth, alignment: .leading)
                        .opacity(effectiveLabel == nil ? 0 : 1)
                        .accessibilityHidden(true)
                    Spacer(minLength: 0)
                    DriverTrafficShareTick(driver: driver, percent: percent)
                        .frame(width: DriverTrafficRowMetrics.shareBarWidth, height: 8)
                }
                .help(driver == .openrouter
                    ? "The OpenRouter share applies to small coding tasks and small revisions of implementation tasks only (excluding CI fixes and conflict repairs)."
                    : "")
            }
        }
    }

    private func displayedLevel(for driver: DriverSlug) -> DriverTrafficLevel {
        chatModel.displayedDriverTrafficLevels.levels?.level(for: driver) ?? .off
    }

    private func isOffDisabled(_ driver: DriverSlug) -> Bool {
        chatModel.displayedDriverTrafficLevels.lastOn == driver.rawValue
    }

    private func offHelp(for driver: DriverSlug) -> String? {
        guard isOffDisabled(driver) else { return nil }
        return "\(driver.displayName) is the last driver that is on and cannot be set to Off."
    }

    private func effectiveShareLabel(for driver: DriverSlug) -> String? {
        if chatModel.driverEffectiveRouting.allUnavailable {
            return "effective none"
        }
        guard let effective = chatModel.driverEffectiveRouting.effective else {
            return nil
        }
        return "effective \(effective.share(for: driver))%"
    }

    private func rowAccessibilityLabel(driver: DriverSlug, level: DriverTrafficLevel, percent: Int) -> String {
        let base = "\(driver.displayName), \(level.displayLabel), \(percent) percent"
        guard let effectiveLabel = effectiveShareLabel(for: driver) else {
            return base
        }
        return "\(base), \(effectiveLabel)"
    }
}

/// Fixed column widths that keep every Driver Traffic row inside the grouped
/// card at the settings window's default (760) and minimum (560) widths.
/// Extra space goes to a trailing spacer so the share bar stays on the right.
enum DriverTrafficRowMetrics {
    static let columnSpacing: CGFloat = 4
    static let nameMinWidth: CGFloat = 100
    static let nameMaxWidth: CGFloat = 168
    static let radioColumnWidth: CGFloat = 46
    static let percentColumnWidth: CGFloat = 40
    static let effectiveWidth: CGFloat = 76
    static let shareBarWidth: CGFloat = 44
}

private struct DriverTrafficLevelRadio: View {
    let driver: DriverSlug
    let level: DriverTrafficLevel
    let selected: Bool
    let disabled: Bool
    let helpText: String?
    let onSelect: () -> Void
    let onPreview: (Bool) -> Void
    @FocusState private var focused: Bool

    var body: some View {
        let button = Button(action: onSelect) {
            ZStack {
                Circle()
                    .strokeBorder(selected ? Color.accentColor : Color.secondary.opacity(0.6), lineWidth: 1.5)
                    .frame(width: 16, height: 16)
                if selected {
                    Circle()
                        .fill(Color.accentColor)
                        .frame(width: 8, height: 8)
                }
            }
            .frame(width: DriverTrafficRowMetrics.radioColumnWidth, height: 22)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(disabled)
        .opacity(disabled ? 0.4 : 1)
        .accessibilityLabel("\(driver.displayName), \(level.displayLabel)")
        .accessibilityAddTraits(selected ? .isSelected : [])
        .focusable(!disabled)
        .focused($focused)
        .onHover { hovering in
            guard !disabled else { return }
            onPreview(hovering || focused)
        }
        .onChange(of: focused) { _, isFocused in
            guard !disabled else { return }
            onPreview(isFocused)
        }
        if let helpText {
            button.help(helpText)
        } else {
            button
        }
    }
}

private struct DriverTrafficShareTick: View {
    let driver: DriverSlug
    let percent: Int

    var body: some View {
        GeometryReader { geo in
            ZStack(alignment: .leading) {
                RoundedRectangle(cornerRadius: 2)
                    .fill(Color.secondary.opacity(0.15))
                RoundedRectangle(cornerRadius: 2)
                    .fill(driver.tint)
                    .frame(width: geo.size.width * CGFloat(percent) / 100)
            }
        }
        .accessibilityHidden(true)
    }
}
