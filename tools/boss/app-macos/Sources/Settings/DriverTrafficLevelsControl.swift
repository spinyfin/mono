import SwiftUI

/// Driver Traffic as Off / A little / Normal / A lot. Percentages come from
/// the engine; this view sends one driver's level and renders what comes back.
struct DriverTrafficLevelsControl: View {
    @EnvironmentObject private var chatModel: ChatViewModel

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if chatModel.displayedDriverTrafficLevels.custom {
                Text("Custom percentages. Closest levels are shown; choosing a level switches to levels.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if chatModel.displayedDriverTrafficLevels.preview {
                Text("Preview — click a level to apply.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            DriverTrafficSplitBar(split: chatModel.displayedDriverTrafficSplit)
            if chatModel.driverEffectiveRouting.allUnavailable {
                Text("Effective routing: none — every funded driver is exhausted; new work waits until a quota is available again.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityLabel("Effective routing unavailable")
            }
            Text("Work-kind capabilities and pins can restrict routing. Pins can use registered drivers at 0%. Kiro requires the local Mac.")
                .font(.caption).foregroundStyle(.secondary)
            levelsGrid
            if let lastOn = chatModel.displayedDriverTrafficLevels.lastOn.flatMap(DriverSlug.init(rawValue:)) {
                Text("\(lastOn.displayName) is the last driver that is on and cannot be set to Off.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let bedrock = chatModel.driverEffectiveRouting.bedrockConcurrency {
                BedrockConcurrencyNote(concurrency: bedrock)
            }
        }
        .padding(.vertical, 2)
    }

    private var levelsGrid: some View {
        Grid(alignment: .leading, horizontalSpacing: 4, verticalSpacing: 6) {
            GridRow {
                Color.clear.frame(minWidth: 168, maxHeight: 1)
                ForEach(DriverTrafficLevel.allCases, id: \.self) { level in
                    Text(level.displayLabel)
                        .font(.caption)
                        .multilineTextAlignment(.center)
                        .frame(width: 72)
                }
                Color.clear.frame(minWidth: 48, maxHeight: 1)
                Color.clear.frame(minWidth: 72, maxHeight: 1)
            }
            ForEach(DriverSlug.allCases, id: \.self) { driver in
                let level = displayedLevel(for: driver)
                let percent = chatModel.displayedDriverTrafficSplit.share(for: driver)
                GridRow {
                    HStack(spacing: 8) {
                        Circle()
                            .fill(driver.tint)
                            .frame(width: 8, height: 8)
                        Text(driver.displayName)
                    }
                    .frame(minWidth: 168, alignment: .leading)
                    ForEach(DriverTrafficLevel.allCases, id: \.self) { candidate in
                        DriverTrafficLevelRadio(
                            selected: level == candidate,
                            disabled: isOffDisabled(driver) && candidate == .off,
                            helpText: offHelp(for: driver)
                        ) {
                            chatModel.setDriverTrafficLevel(driver, to: candidate)
                        } onPreview: { hovering in
                            chatModel.previewDriverTrafficLevel(driver, hovering ? candidate : nil)
                        }
                        .frame(width: 72)
                    }
                    Text("\(percent)%")
                        .font(.body.monospacedDigit())
                        .frame(minWidth: 48, alignment: .leading)
                    if let effectiveLabel = effectiveShareLabel(for: driver) {
                        Text(effectiveLabel)
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .frame(minWidth: 96, alignment: .leading)
                    }
                    DriverTrafficShareTick(driver: driver, percent: percent)
                        .frame(width: 72, height: 8)
                }
                .accessibilityElement(children: .combine)
                .accessibilityLabel("\(driver.displayName), \(level.displayLabel), \(percent) percent")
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
}

private struct DriverTrafficLevelRadio: View {
    let selected: Bool
    let disabled: Bool
    let helpText: String?
    let onSelect: () -> Void
    let onPreview: (Bool) -> Void
    @FocusState private var focused: Bool

    var body: some View {
        Button(action: onSelect) {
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
            .frame(width: 72, height: 22)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(disabled)
        .opacity(disabled ? 0.4 : 1)
        .help(helpText ?? "")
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
