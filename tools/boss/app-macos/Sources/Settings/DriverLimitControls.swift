import SwiftUI

/// Stepper label shared by driver maximum-worker controls.
struct DriverMaxWorkersStepperLabel: View {
    let tint: Color
    let title: String
    let value: Int

    var body: some View {
        HStack(spacing: 8) {
            Circle()
                .fill(tint)
                .frame(width: 8, height: 8)
            Text(title)
                .frame(minWidth: 168, alignment: .leading)
            Text("\(value)")
                .font(.body.monospacedDigit())
        }
    }
}

/// Whole-dollar limit editor shared by driver budget controls.
/// Owns the draft string, parsing, syncing while not editing, and the Save row.
struct WholeDollarLimitField: View {
    let label: String
    let placeholder: String
    let accessibilityLabel: String
    let limitUsd: Int?
    let onSave: @MainActor (Int) -> Void
    var onSync: (@MainActor () -> Void)?
    var onInvalid: (@MainActor () -> Void)?

    @State private var limitDraft = ""
    @State private var isEditing = false

    static func parseWholeDollars(_ draft: String) -> Int? {
        let trimmed = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.allSatisfy(\.isASCII), trimmed.allSatisfy(\.isNumber),
              let value = Int(trimmed), value >= 0, value <= Int(UInt32.max) else {
            return nil
        }
        return value
    }

    private var parsedDraft: Int? {
        Self.parseWholeDollars(limitDraft)
    }

    var body: some View {
        HStack(spacing: 8) {
            Text(label)
            TextField(placeholder, text: $limitDraft, onEditingChanged: { editing in
                isEditing = editing
            })
            .labelsHidden()
            .accessibilityLabel(accessibilityLabel)
            .textFieldStyle(.roundedBorder)
            .frame(width: 96)
            .monospacedDigit()
            Button("Save") {
                save()
            }
            .disabled(parsedDraft == nil)
        }
        .onAppear { syncDraft(from: limitUsd) }
        .onChange(of: limitUsd) { _, newValue in
            if !isEditing {
                syncDraft(from: newValue)
            }
        }
    }

    private func syncDraft(from limitUsd: Int?) {
        limitDraft = limitUsd.map(String.init) ?? ""
        onSync?()
    }

    private func save() {
        guard let value = parsedDraft else {
            onInvalid?()
            return
        }
        isEditing = false
        onSync?()
        onSave(value)
    }
}

/// The Driver Traffic limit control shared by Bedrock and OpenRouter: a
/// driver label, the whole-dollar field with Save, and a footer for
/// control-local problems. Spend belongs to Driver Quota, not here.
struct DriverDollarLimitControl<Footer: View>: View {
    let tint: Color
    let title: String
    let fieldLabel: String
    let placeholder: String
    let accessibilityLabel: String
    let limitUsd: Int?
    let help: String
    let onSave: @MainActor (Int) -> Void
    var onSync: (@MainActor () -> Void)?
    var onInvalid: (@MainActor () -> Void)?
    @ViewBuilder var footer: () -> Footer

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Circle()
                    .fill(tint)
                    .frame(width: 8, height: 8)
                Text(title)
                    .font(.body.weight(.medium))
            }
            WholeDollarLimitField(
                label: fieldLabel,
                placeholder: placeholder,
                accessibilityLabel: accessibilityLabel,
                limitUsd: limitUsd,
                onSave: onSave,
                onSync: onSync,
                onInvalid: onInvalid
            )
            .help(help)
            footer()
        }
    }
}
