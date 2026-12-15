import AppKit
import SwiftUI
import UpdateCore
import XCTest
@testable import Boss

/// Offscreen renders of the Check for Updates sheet in each download state (in
/// progress with Cancel Download, retrying, stalled with Retry Download), written to
/// the test's undeclared outputs so the states can be inspected without launching
/// the app.
@MainActor
final class UpdateDownloadRenderTests: XCTestCase {
    private static let version = VersionTuple(major: 1, minor: 0, patch: 1384)
    private static let update = AvailableUpdate(
        tagName: "boss-v1.0.1384", version: version,
        assetURL: URL(string: "https://github.com/spinyfin/mono/releases/download/boss-v1.0.1384/Boss-1.0.1384.zip")!,
        assetSize: 129_947_087, releaseNotes: "",
        changelog: [ReleaseNote(version: version, publishedAt: nil,
                                notes: "- Updater: stall detection, automatic retry, and Cancel Download")])

    func testRendersEachDownloadState() throws {
        let states: [(String, UpdateDownloadState)] = [
            ("downloading-0", .downloading(version: Self.version, progress: .determinate(0))),
            ("downloading-37", .downloading(version: Self.version, progress: .determinate(0.37))),
            ("retrying", .downloading(
                version: Self.version, progress: .retrying(fraction: 0.12, attempt: 2, maxAttempts: 6))),
            ("stalled", .failed(
                version: Self.version,
                reason: "the download stalled: no data arrived for 30 seconds, 4 times in a row. "
                    + "12% is saved and retrying continues from there")),
        ]
        let destination = try outputDirectory()
        for (name, state) in states {
            let model = UpdateModel.preview(update: Self.update, downloadState: state)
            let rep = try render(UpdateResultSheet(requestQuit: {}).environmentObject(model))
            XCTAssertFalse(isUniformlyBlank(rep), "expected the update sheet for \(name)")
            let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
            try data.write(to: destination.appendingPathComponent("update-sheet-\(name).png"))
        }
    }

    func testCancelDownloadOnAPreviewReturnsToAvailable() {
        let model = UpdateModel.preview(
            update: Self.update, downloadState: .downloading(version: Self.version, progress: .determinate(0)))
        model.cancelDownload()
        XCTAssertEqual(model.downloadState, .idle)
        XCTAssertEqual(model.lastCheckResult, .available(Self.update))
    }

    func testRendersChecksumVerificationStates() throws {
        let asset = "Boss-1.0.1384.zip"
        let states: [(String, UpdateDownloadState)] = [
            ("before-checksum-enforcement", .readyToInstall(version: Self.version)),
            ("after-checksum-missing", .failed(version: Self.version,
                reason: "checksum sidecar missing for \(asset): the release does not publish \(asset).sha256")),
            ("after-checksum-malformed", .failed(version: Self.version,
                reason: "checksum sidecar could not be read for \(asset): checksum sidecar is not in sha256sum format")),
            ("after-checksum-filename", .failed(version: Self.version,
                reason: "checksum sidecar could not be read for \(asset): checksum sidecar names \"Boss-9.9.9.zip\", expected \"\(asset)\"")),
            ("after-checksum-mismatch", .failed(version: Self.version,
                reason: "checksum mismatch for \(asset): sidecar says \(String(repeating: "0", count: 64)), downloaded zip hashes to \(String(repeating: "a", count: 64))")),
            ("after-checksum-fetch-failure", .failed(version: Self.version,
                reason: "checksum sidecar could not be read for \(asset): checksum sidecar download failed with HTTP 404")),
        ]
        let destination = try outputDirectory()
        for (name, state) in states {
            let model = UpdateModel.preview(update: Self.update, downloadState: state)
            let rep = try render(UpdateResultSheet(requestQuit: {}).environmentObject(model))
            XCTAssertFalse(isUniformlyBlank(rep), "expected the update sheet for \(name)")
            let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
            try data.write(to: destination.appendingPathComponent("update-sheet-\(name).png"))
        }
    }

    private func render<V: View>(_ view: V) throws -> NSBitmapImageRep {
        let host = NSHostingView(rootView: view.background(Color(nsColor: .windowBackgroundColor)))
        host.appearance = NSAppearance(named: .aqua)
        host.frame = NSRect(x: 0, y: 0, width: 560, height: 300)
        host.frame.size = host.fittingSize
        host.layoutSubtreeIfNeeded()
        guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else {
            throw XCTSkip("bitmapImageRepForCachingDisplay returned nil")
        }
        host.cacheDisplay(in: host.bounds, to: rep)
        return rep
    }

    private func outputDirectory() throws -> URL {
        let root = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"].flatMap { $0.isEmpty ? nil : $0 }
            ?? ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory()
        let url = URL(fileURLWithPath: root, isDirectory: true)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        return url
    }

    private func isUniformlyBlank(_ rep: NSBitmapImageRep) -> Bool {
        guard let bytes = rep.bitmapData, rep.samplesPerPixel >= 3 else { return true }
        var first: [UInt8]?
        for y in stride(from: 0, to: rep.pixelsHigh, by: 8) {
            for x in stride(from: 0, to: rep.pixelsWide, by: 8) {
                let offset = y * rep.bytesPerRow + x * rep.samplesPerPixel
                let pixel = [bytes[offset], bytes[offset + 1], bytes[offset + 2]]
                if let seen = first, pixel != seen { return false }
                if first == nil { first = pixel }
            }
        }
        return true
    }
}
