#if os(iOS)
import AVFoundation
import SwiftUI
import UIKit

/// Camera preview that reports the first QR payload and then stops.
struct QRScannerView: UIViewControllerRepresentable {
    var onCode: (String) -> Void
    var onClose: () -> Void

    func makeUIViewController(context: Context) -> QRScannerViewController {
        let controller = QRScannerViewController()
        controller.onCode = onCode
        controller.onClose = onClose
        return controller
    }

    func updateUIViewController(_ uiViewController: QRScannerViewController, context: Context) {
        uiViewController.onCode = onCode
        uiViewController.onClose = onClose
    }
}

/// Owns `AVCaptureSession`. The type is not Sendable; all configuration and
/// start/stop run on `queue`. The preview layer is created on the main thread,
/// which is what UIKit requires.
private final class QRCaptureSession: @unchecked Sendable {
    let session = AVCaptureSession()
    let queue = DispatchQueue(label: "dev.spinyfin.bossios.qr")
    private var output: AVCaptureMetadataOutput?

    func stop() {
        queue.async { [self] in
            if session.isRunning { session.stopRunning() }
        }
    }

    func startRunning() {
        queue.async { [self] in
            if !session.isRunning { session.startRunning() }
        }
    }

    func configure(then: @escaping @Sendable (String?) -> Void) {
        queue.async { [self] in
            session.beginConfiguration()
            session.sessionPreset = .high
            guard let device = AVCaptureDevice.default(for: .video) else {
                session.commitConfiguration()
                then("This device has no camera.")
                return
            }
            do {
                let input = try AVCaptureDeviceInput(device: device)
                if session.canAddInput(input) { session.addInput(input) }
            } catch {
                session.commitConfiguration()
                then("The camera could not start.")
                return
            }
            let output = AVCaptureMetadataOutput()
            if session.canAddOutput(output) {
                session.addOutput(output)
                if output.availableMetadataObjectTypes.contains(.qr) {
                    output.metadataObjectTypes = [.qr]
                }
                self.output = output
            }
            session.commitConfiguration()
            then(nil)
        }
    }

    @MainActor
    func attachDelegate(_ delegate: AVCaptureMetadataOutputObjectsDelegate) {
        output?.setMetadataObjectsDelegate(delegate, queue: .main)
    }
}

final class QRScannerViewController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
    var onCode: ((String) -> Void)?
    var onClose: (() -> Void)?

    private let capture = QRCaptureSession()
    private var preview: AVCaptureVideoPreviewLayer?
    private var handled = false
    private var stopped = false
    private var configured = false
    private let closeButton = UIButton(type: .system)
    private let statusLabel = UILabel()

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .black
        configureChrome()
        requestCamera()
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        preview?.frame = view.bounds
    }

    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        stopped = false
        if configured { attachPreviewAndStart() }
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        stopped = true
        capture.stop()
    }

    private func configureChrome() {
        closeButton.setTitle("Cancel", for: .normal)
        closeButton.setTitleColor(.white, for: .normal)
        closeButton.titleLabel?.font = .preferredFont(forTextStyle: .headline)
        closeButton.addTarget(self, action: #selector(close), for: .touchUpInside)
        closeButton.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(closeButton)

        statusLabel.textColor = .white
        statusLabel.font = .preferredFont(forTextStyle: .subheadline)
        statusLabel.textAlignment = .center
        statusLabel.numberOfLines = 0
        statusLabel.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(statusLabel)

        NSLayoutConstraint.activate([
            closeButton.leadingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 16),
            closeButton.topAnchor.constraint(equalTo: view.safeAreaLayoutGuide.topAnchor, constant: 8),
            statusLabel.leadingAnchor.constraint(equalTo: view.layoutMarginsGuide.leadingAnchor),
            statusLabel.trailingAnchor.constraint(equalTo: view.layoutMarginsGuide.trailingAnchor),
            statusLabel.bottomAnchor.constraint(equalTo: view.safeAreaLayoutGuide.bottomAnchor, constant: -24),
        ])
    }

    private func requestCamera() {
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized:
            configureSession()
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .video) { [weak self] granted in
                Task { @MainActor in
                    if granted {
                        self?.configureSession()
                    } else {
                        self?.show("Camera access is off. Enable it in Settings to scan the pairing QR code.")
                    }
                }
            }
        default:
            show("Camera access is off. Enable it in Settings to scan the pairing QR code.")
        }
    }

    private func configureSession() {
        capture.configure { [weak self] error in
            Task { @MainActor in
                guard let self else { return }
                if let error {
                    self.show(error)
                    return
                }
                self.configured = true
                self.attachPreviewAndStart()
            }
        }
    }

    private func attachPreviewAndStart() {
        guard !stopped, !handled else { return }
        if preview == nil {
            capture.attachDelegate(self)
            let layer = AVCaptureVideoPreviewLayer(session: capture.session)
            layer.videoGravity = .resizeAspectFill
            layer.frame = view.bounds
            view.layer.insertSublayer(layer, at: 0)
            preview = layer
        }
        statusLabel.text = "Point the camera at the pairing QR code."
        capture.startRunning()
    }

    private func show(_ message: String) {
        statusLabel.text = message
    }

    @objc private func close() {
        onClose?()
    }

    nonisolated func metadataOutput(
        _ output: AVCaptureMetadataOutput,
        didOutput metadataObjects: [AVMetadataObject],
        from connection: AVCaptureConnection
    ) {
        let value = metadataObjects.compactMap { object in
            (object as? AVMetadataMachineReadableCodeObject)?.stringValue
        }.first { !$0.isEmpty }
        guard let value else { return }
        Task { @MainActor in
            self.handle(value)
        }
    }

    private func handle(_ value: String) {
        guard !handled, !stopped else { return }
        handled = true
        capture.stop()
        onCode?(value)
    }
}
#endif
