import SwiftUI

/// Onboarding: paste a `boss-pair://v1` link or scan the QR from
/// `bossctl devices pair`.
struct PairingView: View {
    @Bindable var model: AppModel
    @Environment(\.simulatorCaptureFlags) private var captureFlags
    @State private var scanning = false

    var body: some View {
        NavigationStack {
            Form {
                if let notice = model.revocationNotice {
                    Section {
                        Text(notice)
                            .foregroundStyle(.orange)
                    }
                }

                Section {
                    Text(
                        "On the Mac that runs Boss, run this command in your own terminal, then scan the QR code or copy the pairing link to this iPhone."
                    )
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    Text("bossctl devices pair --name \"this phone\"")
                        .font(.subheadline.monospaced())
                        .textSelection(.enabled)
                }

                Section("This iPhone") {
                    TextField("Device name", text: $model.deviceName)
                        .autocorrectionDisabled()
#if os(iOS)
                        .textInputAutocapitalization(.words)
#endif
                }

                Section {
                    if model.loadFailed {
                        Button("Retry loading saved pairing") { model.start() }
                    }
                    Button {
                        Task { await model.pastePairingLink() }
                    } label: {
                        Label("Paste pairing link", systemImage: "doc.on.clipboard")
                    }
                    .disabled(model.pairingInProgress || model.loadFailed)

#if os(iOS)
                    Button {
                        scanning = true
                    } label: {
                        Label("Scan QR code", systemImage: "qrcode.viewfinder")
                    }
                    .disabled(model.pairingInProgress || model.loadFailed)
#endif
                }

                if model.pairingInProgress {
                    Section {
                        HStack(spacing: 10) {
                            ProgressView()
                            Text("Pairing with the engine…")
                                .foregroundStyle(.secondary)
                        }
                    }
                }

                if let error = model.pairingError {
                    Section {
                        Text(error)
                            .foregroundStyle(.red)
                            .font(.subheadline)
                    }
                }
            }
            .navigationTitle("Connect to Boss")
            .interactiveDismissDisabled()
#if os(iOS)
            .sheet(isPresented: $scanning) {
                QRScannerView { code in
                    scanning = false
                    Task { await model.redeem(linkText: code) }
                } onClose: {
                    scanning = false
                }
            }
            .onAppear {
                if captureFlags.presentQRScanner {
                    scanning = true
                }
            }
#endif
        }
    }
}
