import SwiftUI

/// Settings → Engine → Worker Caps: the owner's per-driver worker-cap override.
/// Configuration only; live quota readings are in the CI & Host Health window.
struct DriverWorkerCapSection: View {
    @EnvironmentObject private var chatModel: ChatViewModel

    private static let presetCaps = [1, 2, 4, 6, 8, 12, 16]

    var body: some View {
        let statuses = Self.statuses(
            routing: chatModel.driverEffectiveRouting, quota: chatModel.driverQuota)
        Section {
            if statuses.isEmpty {
                Text("Worker caps appear once the engine reports driver status.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            ForEach(statuses) { status in
                LabeledContent(DriverSlug(rawValue: status.driver)?.displayName ?? status.driver) {
                    menu(for: status)
                }
            }
        } header: {
            Text("Worker Caps")
        } footer: {
            Text("Overrides how many workers each driver may run at once. Traffic shares are unchanged.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    /// The pacing status of every driver that has one, in the same order as
    /// the health window's quota rows.
    static func statuses(routing: DriverEffectiveRouting, quota: DriverQuotaSnapshot) -> [DriverPacingStatus] {
        DriverSlug.allCases
            .map(\.rawValue)
            .sorted()
            .compactMap { DriverQuotaSection.resolvedPacing(driver: $0, routing: routing, quota: quota) }
    }

    private func menu(for status: DriverPacingStatus) -> some View {
        Menu(status.overrideMode.menuButtonLabel) {
            Button("Automatic") { select(.auto, for: status) }
            Divider()
            ForEach(Self.presetCaps, id: \.self) { count in
                Button("Cap at \(count) workers") { select(.cap(maxWorkers: count), for: status) }
            }
            Divider()
            Button("Disable concurrency cap") { select(.disabled, for: status) }
        }
        .fixedSize()
    }

    private func select(_ mode: DriverPacingOverride, for status: DriverPacingStatus) {
        chatModel.setDriverPacingOverride(driver: status.driver, mode)
    }
}
