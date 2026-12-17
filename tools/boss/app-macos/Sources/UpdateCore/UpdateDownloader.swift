import CryptoKit
import Foundation
import os.log

private let downloaderLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "updater")

// MARK: - Manifest

/// On-disk record of a staged update's lifecycle, written to
/// `Updates/<version>/manifest.json` (or, mid-flight, `staging/<version>/`).
///
/// `state` is the source of truth on next launch: any directory whose manifest
/// is not `.ready` is garbage-collected by `UpdateDownloader.cleanup()`. The
/// atomic-rename rule (a complete, verified version is renamed into place only
/// once its manifest says `.ready`) guarantees a crash mid-download never leaves
/// a partial directory masquerading as a ready version.
///
/// Mirrors the field list in design doc §3:
/// `{ version, tag, etag, sha256, sourceURL, verifiedAt, state }`.
struct UpdateManifest: Codable, Equatable, Sendable {
    enum State: String, Codable, Sendable {
        /// The asset is being fetched into `staging/<version>/`.
        case downloading
        /// The asset landed; size/unzip/codesign/Team-ID checks are running.
        case verifying
        /// All checks passed, quarantine stripped, promoted to `Updates/<version>/`.
        case ready
        /// A check failed; the directory is slated for cleanup.
        case failed
    }

    /// `"1.0.28"` — the `major.minor.patch` form, matching the directory name.
    let version: String
    /// `"boss-v1.0.28"` — the GitHub release tag.
    let tag: String
    /// The asset URL the bundle was fetched from (updated to the winning source
    /// URL once the transfer completes).
    var sourceURL: String
    /// The release-list ETag in effect when this version was staged. Bookkeeping
    /// only in v1 (the live conditional-request cache lives in `UpdateChecker`).
    var etag: String?
    /// SHA-256 of the downloaded zip, lowercase hex. Verified against the R2
    /// manifest (or, for GitHub-only updates, the published `<asset>.sha256`
    /// sidecar) before extraction; recorded for diagnostics.
    var sha256: String?
    /// ISO-8601 timestamp set when `state` transitions to `.ready`.
    var verifiedAt: String?
    /// Current lifecycle state.
    var state: State
    /// Human-readable reason, populated only when `state == .failed`.
    var failureReason: String?
    /// The update-attempt id minted when this version was staged; carried into the
    /// swap plan and relaunch helper so the whole attempt shares one id in the
    /// update log. Absent in manifests written before attempt ids existed.
    var attemptID: String?
    /// Distribution sources (`"r2"`, `"github"`) that contributed bytes to this zip.
    var sourcesUsed: [String]? = nil
}

// MARK: - Result types

/// A fully verified, quarantine-stripped bundle staged under `Updates/<version>/`
/// and ready for `UpdateInstaller` (T7) to swap in.
struct StagedUpdate: Equatable, Sendable {
    let version: VersionTuple
    let tag: String
    /// `Updates/<version>/Boss.app`.
    let bundleURL: URL
    /// `Updates/<version>/manifest.json`.
    let manifestURL: URL
    /// The attempt id recorded in the manifest (see `UpdateManifest.attemptID`).
    var attemptID: String? = nil
}

enum DownloadOutcome: Equatable, Sendable {
    /// A fresh download completed verification and was promoted to `Updates/<version>/`.
    case ready(StagedUpdate)
    /// A previously staged, still-`ready` bundle for this version already existed; no
    /// network fetch was performed.
    case alreadyStaged(StagedUpdate)
    /// The download or one of the integrity checks failed. The staging work directory
    /// is left marked `.failed` for the next `cleanup()` to reap; no swap is possible.
    case failed(reason: String)
}

// MARK: - Download progress

/// A single progress sample reported during an asset download. Public because it
/// appears in ``UpdateDownloadState/downloading(version:progress:)``, which the
/// app layer switches on directly.
public enum DownloadProgress: Equatable, Sendable {
    /// Fractional progress in `0...1` against the asset size reported by the release API.
    case determinate(Double)
    /// The expected asset size is unknown (zero or negative), so the UI
    /// should fall back to an indeterminate spinner.
    case indeterminate
    /// The connection failed and the download is waiting to retry, resuming from
    /// the bytes already received. `fraction` (`0...1`) is what is already saved;
    /// `attempt` of `maxAttempts` counts consecutive failed retries.
    case retrying(fraction: Double, attempt: Int, maxAttempts: Int)

    /// Fraction downloaded, or `nil` when it can't be computed.
    public var fraction: Double? {
        switch self {
        case .determinate(let fraction), .retrying(let fraction, _, _): return fraction
        case .indeterminate: return nil
        }
    }

    /// One-line status for a download that is retrying (`"Retrying… 63% downloaded"`),
    /// `nil` for every other kind of progress.
    public var retryNote: String? {
        guard case .retrying(let fraction, _, _) = self else { return nil }
        return "Retrying… \(Int((fraction * 100).rounded(.down)))% downloaded"
    }
}

/// Coalesces raw byte counts into whole-percent `DownloadProgress` samples, so the
/// UI updates smoothly instead of on every received chunk (which can arrive many
/// times per second). Pure and
/// stateful-but-synchronous, so it's unit-testable without any networking.
struct DownloadProgressCoalescer: Sendable {
    private enum State: Equatable { case unset, indeterminate, percent(Int) }
    private var state: State = .unset

    /// Returns the `DownloadProgress` to report for this sample, or `nil` if it
    /// should be suppressed because nothing visible has changed since the last
    /// emission.
    mutating func sample(totalBytesWritten: Int64, totalBytesExpectedToWrite: Int64) -> DownloadProgress? {
        guard totalBytesExpectedToWrite > 0 else {
            guard state != .indeterminate else { return nil }
            state = .indeterminate
            return .indeterminate
        }
        let percent = Int((Double(totalBytesWritten) / Double(totalBytesExpectedToWrite) * 100).rounded())
        guard state != .percent(percent) else { return nil }
        state = .percent(percent)
        return .determinate(Double(percent) / 100)
    }
}

// MARK: - Injectable asset downloader

/// Downloads a remote asset to a local file. Injectable so tests run without a
/// network. The `.resumable` implementation streams over `URLSession` into a
/// partial file that survives dropped connections and app relaunches.
struct AssetDownloader: Sendable {
    /// Download `request`, reporting coalesced progress via `onProgress`. Returns the
    /// local file of the completed download, owned by the caller (`UpdateDownloader`
    /// moves it into the staging directory).
    let download: @Sendable (
        _ request: AssetDownloadRequest,
        _ onProgress: @Sendable @escaping (DownloadProgress) -> Void
    ) async throws -> AssetDownloadResult

    /// Streams the asset into `partialDirectory`, keyed to the exact release
    /// artifact. A network failure retries with backoff, resuming (HTTP `Range`) from
    /// the bytes already received; the partial stays on disk when retries run out or
    /// the app quits, so the next attempt continues instead of restarting.
    ///
    /// `stallTimeout` (30 s) is how long a request may go without a single byte
    /// before it is abandoned and retried. Measured against the live release asset
    /// (130 MB): healthy URLSession transfers saw the first byte 0.21–0.48 s after
    /// the request and never more than 0.31 s between chunks; a degraded connection
    /// trickling at 10–45 KB/s still never went more than 7 s without a byte.
    static func resumable(
        partialDirectory: URL,
        policy: DownloadRetryPolicy = .standard,
        stallTimeout: TimeInterval = 30,
        minimumBytesPerSecond: Double = 64 * 1024,
        dualSourceMinimumBytesPerSecond: Double = ResumableTransfer.defaultDualSourceMinimumBytesPerSecond,
        maxDualSourceSlowSwitches: Int = ResumableTransfer.defaultMaxDualSourceSlowSwitches,
        sampleSize: Int = SourceRace.defaultSampleSize,
        raceTimeout: TimeInterval = SourceRace.defaultRaceTimeout,
        log: UpdateLog? = nil,
        sleep: @escaping @Sendable (TimeInterval) async throws -> Void = { seconds in
            try await Task.sleep(for: .seconds(seconds))
        }
    ) -> AssetDownloader {
        let transfer = ResumableTransfer(
            store: PartialDownloadStore(directory: partialDirectory),
            policy: policy,
            stallTimeout: stallTimeout,
            sleep: sleep,
            minimumBytesPerSecond: minimumBytesPerSecond,
            dualSourceMinimumBytesPerSecond: dualSourceMinimumBytesPerSecond,
            maxDualSourceSlowSwitches: maxDualSourceSlowSwitches,
            sampleSize: sampleSize,
            raceTimeout: raceTimeout,
            log: log
        )
        return AssetDownloader { request, onProgress in
            try await transfer.run(request, onProgress: onProgress)
        }
    }
}

// MARK: - Injectable bundle operations

/// Error from one of the external verification/preparation tools.
struct BundleOperationError: Error, CustomStringConvertible, Equatable {
    let tool: String
    let status: Int32
    let message: String
    var description: String {
        let trimmed = message.trimmingCharacters(in: .whitespacesAndNewlines)
        return "\(tool) failed (status \(status))\(trimmed.isEmpty ? "" : ": \(trimmed)")"
    }
}

/// The external tool operations needed to verify and prepare a staged bundle.
/// Injectable so tests never shell out; the `.live` implementation runs `ditto`,
/// `codesign`, and `xattr` via `Process`.
struct BundleOperations: Sendable {
    /// Extract a zip archive into `destinationDir` using `ditto -x -k` — the same
    /// tool the release pipeline uses to build the zip. Throws on any error.
    let extract: @Sendable (_ zip: URL, _ destinationDir: URL) async throws -> Void
    /// `codesign --verify --deep --strict` the bundle. Throws if the signature is
    /// invalid or absent.
    let verifyCodeSignature: @Sendable (_ bundle: URL) async throws -> Void
    /// Read the signing Team Identifier (`codesign -d -vv`). Returns `nil` for an
    /// ad-hoc-signed or unsigned bundle (no team), which is the current reality for
    /// `bazel build`-produced releases.
    let readTeamID: @Sendable (_ bundle: URL) async throws -> String?
    /// `xattr -dr com.apple.quarantine` on the bundle. This is the final step
    /// before a bundle is marked `.ready`; it is what lets an un-notarized release
    /// launch (Gatekeeper only assesses notarization when the quarantine xattr is
    /// present) and prevents App Translocation.
    let stripQuarantine: @Sendable (_ bundle: URL) async throws -> Void

    static let live = BundleOperations(
        extract: { zip, destinationDir in
            try await ProcessTool.run(
                "/usr/bin/ditto",
                ["-x", "-k", zip.path, destinationDir.path]
            )
        },
        verifyCodeSignature: { bundle in
            try await ProcessTool.run(
                "/usr/bin/codesign",
                ["--verify", "--deep", "--strict", bundle.path]
            )
        },
        readTeamID: { bundle in
            // `codesign -d -vv` writes its report to stderr. An unsigned bundle
            // exits non-zero ("code object is not signed at all") → no team.
            let result = try? await ProcessTool.capture(
                "/usr/bin/codesign",
                ["-d", "-vv", bundle.path]
            )
            guard let result, result.status == 0 else { return nil }
            return ProcessTool.parseTeamIdentifier(from: result.stdout + result.stderr)
        },
        stripQuarantine: { bundle in
            try await ProcessTool.run(
                "/usr/bin/xattr",
                ["-dr", "com.apple.quarantine", bundle.path]
            )
        }
    )
}

/// Thin `Process` runner shared by the `.live` `BundleOperations`. Mirrors the
/// continuation-on-a-background-queue shape of `GitHubContentFetcher.runGH`.
enum ProcessTool {
    struct Output: Sendable {
        let status: Int32
        let stdout: String
        let stderr: String
    }

    /// Run a tool and return its captured output regardless of exit status.
    static func capture(_ path: String, _ arguments: [String]) async throws -> Output {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Output, Error>) in
            DispatchQueue.global(qos: .userInitiated).async {
                let proc = Process()
                proc.executableURL = URL(fileURLWithPath: path)
                proc.arguments = arguments
                let outPipe = Pipe()
                let errPipe = Pipe()
                proc.standardOutput = outPipe
                proc.standardError = errPipe
                do {
                    try proc.run()
                } catch {
                    continuation.resume(throwing: error)
                    return
                }
                let outData = outPipe.fileHandleForReading.readDataToEndOfFile()
                let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
                proc.waitUntilExit()
                continuation.resume(returning: Output(
                    status: proc.terminationStatus,
                    stdout: String(data: outData, encoding: .utf8) ?? "",
                    stderr: String(data: errData, encoding: .utf8) ?? ""
                ))
            }
        }
    }

    /// Run a tool and throw `BundleOperationError` on a non-zero exit.
    static func run(_ path: String, _ arguments: [String]) async throws {
        let output = try await capture(path, arguments)
        guard output.status == 0 else {
            throw BundleOperationError(
                tool: URL(fileURLWithPath: path).lastPathComponent,
                status: output.status,
                message: output.stderr.isEmpty ? output.stdout : output.stderr
            )
        }
    }

    /// Extract `TeamIdentifier=XXXX` from `codesign -d -vv` output. Returns `nil`
    /// for `not set` (ad-hoc) or when no such line is present.
    static func parseTeamIdentifier(from text: String) -> String? {
        for line in text.split(whereSeparator: \.isNewline) {
            guard line.hasPrefix("TeamIdentifier=") else { continue }
            let value = line.dropFirst("TeamIdentifier=".count)
                .trimmingCharacters(in: .whitespaces)
            return (value.isEmpty || value == "not set") ? nil : value
        }
        return nil
    }
}

// MARK: - UpdateDownloader actor

/// Downloads, verifies, stages, and prunes Boss release bundles per design doc §3.
///
/// Pipeline (each step must pass before the next; any failure marks the staging
/// directory `.failed` and returns `.failed` without ever promoting a bundle):
///
/// 1. Download the asset into `staging/<version>/` (background-capable session).
/// 2. **Size** — bytes received == the asset `size` from the API.
/// 3. **Published checksum** — the release's `<asset>.sha256` sidecar must name
///    the zip and match its SHA-256. Skipped only when the
///    `boss.update.checksumVerification` kill switch is off.
/// 4. **Unzip** — `ditto -x -k`.
/// 5. **Code signature** — `codesign --verify --deep --strict`, and the staged
///    bundle's Team ID must equal the *running* bundle's Team ID (so a swap can
///    never move us to a differently-signed bundle; equal `nil`s — today's
///    ad-hoc-signed reality — match).
/// 6. **Quarantine strip** — `xattr -dr com.apple.quarantine`, the final step
///    before `.ready`.
///
/// Only then is the manifest marked `.ready` and the whole directory atomically
/// `rename(2)`- d into `Updates/<version>/`. A successful stage triggers cleanup
/// (delete every other staged version ≤ the newest ready one; sweep non-`ready`
/// leftovers). `spctl --assess` is intentionally omitted in v1 — it would fail on
/// un-notarized releases and is unnecessary given the quarantine-strip guarantee.
actor UpdateDownloader {
    private let updatesDirectory: URL
    private let currentVersion: VersionTuple
    private let runningTeamID: String?
    private let assetDownloader: AssetDownloader
    private let bundleOps: BundleOperations
    /// Downloads the release's `<asset>.sha256` sidecar. Injectable for tests.
    private let checksumSidecarFetcher: ChecksumSidecarFetcher
    /// Runtime kill switch for checksum enforcement, evaluated per staging
    /// attempt so a `defaults write` takes effect without a rebuild.
    private let checksumVerificationEnabled: @Sendable () -> Bool
    /// Durable structured trail (`Updates/log/`); `nil` in tests that don't assert on it.
    private let log: UpdateLog?
    /// `Updates/partial/` — the resumable partial download kept between attempts.
    private let partialStore: PartialDownloadStore

    /// `Updates/staging/` — in-progress work; never holds a complete version.
    var stagingDirectory: URL {
        updatesDirectory.appendingPathComponent("staging")
    }

    init(
        updatesDirectory: URL,
        currentVersion: VersionTuple,
        runningTeamID: String?,
        assetDownloader: AssetDownloader,
        bundleOps: BundleOperations,
        checksumSidecarFetcher: ChecksumSidecarFetcher = .live,
        checksumVerificationEnabled: @escaping @Sendable () -> Bool = { true },
        log: UpdateLog? = nil
    ) {
        self.updatesDirectory = updatesDirectory
        self.currentVersion = currentVersion
        self.runningTeamID = runningTeamID
        self.assetDownloader = assetDownloader
        self.bundleOps = bundleOps
        self.checksumSidecarFetcher = checksumSidecarFetcher
        self.checksumVerificationEnabled = checksumVerificationEnabled
        self.log = log
        self.partialStore = PartialDownloadStore(directory: Self.partialDirectory(in: updatesDirectory))
    }

    /// `Updates/partial/` for an `Updates/` root.
    static func partialDirectory(in updatesDirectory: URL) -> URL {
        updatesDirectory.appendingPathComponent("partial", isDirectory: true)
    }

    /// The canonical staging root: `~/Library/Application Support/Boss/Updates`.
    static func defaultUpdatesDirectory() -> URL {
        let home = ProcessInfo.processInfo.environment["HOME"] ?? NSHomeDirectory()
        return URL(fileURLWithPath: home)
            .appendingPathComponent("Library/Application Support/Boss/Updates", isDirectory: true)
    }

    /// Live downloader rooted at the default Updates directory.
    static func live(
        currentVersion: VersionTuple,
        runningTeamID: String?,
        checksumVerificationEnabled: @escaping @Sendable () -> Bool = { true }
    ) -> UpdateDownloader {
        let updates = defaultUpdatesDirectory()
        return UpdateDownloader(
            updatesDirectory: updates,
            currentVersion: currentVersion,
            runningTeamID: runningTeamID,
            assetDownloader: .resumable(
                partialDirectory: partialDirectory(in: updates), log: UpdateLog.live(updatesDirectory: updates)),
            bundleOps: .live,
            checksumVerificationEnabled: checksumVerificationEnabled,
            log: UpdateLog.live(updatesDirectory: updates)
        )
    }

    // MARK: Download + verify + stage

    /// Maximum single-source restarts after a verification failure on a dual-source
    /// download (one restart per source, never combining sources on a restart).
    private static let maxDualSourceVerificationRestarts = 2

    /// Download and stage `update`. Returns `.alreadyStaged` without fetching if a
    /// verified bundle for this version is already present, `.ready` on success, or
    /// `.failed` (with a reason) if any step fails.
    ///
    /// The transfer continues a partial download left by an earlier attempt. If the
    /// assembled file then fails verification, it is deleted and fetched again from
    /// zero. A single-source update does so once, and only if the file was resumed.
    /// A dual-source update restarts from one source at a time, at most
    /// `maxDualSourceVerificationRestarts` times; a restart whose transfer fails or
    /// is cancelled ends the call and keeps its partial. A file that never passes
    /// verification is reported as failed, never installed.
    func download(
        _ update: AvailableUpdate,
        etag: String? = nil,
        onProgress: @Sendable @escaping (DownloadProgress) -> Void = { _ in }
    ) async -> DownloadOutcome {
        var trace = DownloadTrace()
        let outcome = await runPipeline(update, etag: etag, onProgress: onProgress, trace: &trace)
        guard case .failed(let reason) = outcome, !Task.isCancelled else { return outcome }

        if update.sources.count > 1, trace.verificationFailed {
            // Dual-source verification failure: delete the bad file (already done by
            // `failVerification`) and restart from zero from a single source. If that
            // file fails verification too, the other source gets the next restart.
            let restartSources = Self.singleSourceRestartOrder(
                sources: update.sources,
                sourcesUsed: trace.sourcesUsed
            )
            var lastOutcome = outcome
            var lastReason = reason
            for (index, source) in restartSources.prefix(Self.maxDualSourceVerificationRestarts).enumerated() {
                guard !Task.isCancelled else { break }
                // Ensure each restart starts cleanly from byte 0.
                partialStore.discard(version: update.version.description)
                downloaderLog.warning(
                    "update download: verification failed (\(lastReason, privacy: .public)) — restarting from zero using single source \(source.source.rawValue, privacy: .public) (restart \(index + 1, privacy: .public)/\(restartSources.count, privacy: .public))"
                )
                log?.record(
                    stage: "download",
                    event: "resumed-file-rejected",
                    level: "warning",
                    attempt: trace.attemptID,
                    from: currentVersion,
                    to: update.version,
                    detail: [
                        "reason": lastReason,
                        "restartSource": source.source.rawValue,
                        "restartIndex": String(index + 1),
                    ]
                )
                var singleSourceUpdate = AvailableUpdate(
                    tagName: update.tagName,
                    version: update.version,
                    assetURL: source.assetURL,
                    assetSize: update.assetSize,
                    checksumSidecarURL: source.checksumSidecarURL ?? update.checksumSidecarURL,
                    releaseNotes: update.releaseNotes,
                    changelog: update.changelog,
                    sources: [source],
                    verificationSHA256: update.verificationSHA256,
                    sourceMismatch: update.sourceMismatch
                )
                singleSourceUpdate.attemptID = trace.attemptID
                var restartTrace = DownloadTrace()
                let retryOutcome = await runPipeline(
                    singleSourceUpdate, etag: etag, onProgress: onProgress, trace: &restartTrace)
                switch retryOutcome {
                case .ready, .alreadyStaged:
                    return retryOutcome
                case .failed(let retryReason):
                    // A transfer failure or cancellation keeps its partial, which
                    // the reason may promise will resume.
                    guard restartTrace.verificationFailed else { return retryOutcome }
                    lastOutcome = retryOutcome
                    lastReason = retryReason
                }
            }
            partialStore.discard(version: update.version.description)
            return lastOutcome
        }

        guard trace.resumedFileFailedVerification else { return outcome }

        downloaderLog.warning(
            "update download: resumed file failed verification (\(reason, privacy: .public)) — restarting from zero")
        log?.record(stage: "download", event: "resumed-file-rejected", level: "warning", attempt: trace.attemptID,
                    from: currentVersion, to: update.version, detail: ["reason": reason])
        var restart = update
        restart.attemptID = trace.attemptID
        var restartTrace = DownloadTrace()
        return await runPipeline(restart, etag: etag, onProgress: onProgress, trace: &restartTrace)
    }

    /// Order the single-source restarts after a dual-source verification failure.
    /// If the failed attempt only used one of the two sources, try the other source
    /// first so recovery succeeds in one restart when only one mirror is corrupt.
    private static func singleSourceRestartOrder(
        sources: [ReleaseSourceAsset],
        sourcesUsed: [UpdateSource]
    ) -> [ReleaseSourceAsset] {
        var unique: [ReleaseSourceAsset] = []
        var seen: Set<UpdateSource> = []
        for candidate in sources {
            if seen.insert(candidate.source).inserted {
                unique.append(candidate)
            }
        }
        guard unique.count >= 2 else { return unique }
        let pair = Array(unique.prefix(2))
        if sourcesUsed.count == 1, let onlyUsed = sourcesUsed.first, pair[0].source == onlyUsed {
            return [pair[1], pair[0]]
        }
        return pair
    }

    /// What one pipeline run learned that the retry decision in `download` needs.
    private struct DownloadTrace {
        var attemptID: String?
        /// The downloaded file included bytes from an earlier transfer.
        var resumed = false
        /// The downloaded file was rejected by size / checksum / unzip / signature checks.
        var verificationFailed = false
        /// A resumed file was rejected by the size / checksum / unzip / signature checks.
        var resumedFileFailedVerification = false
        /// Sources that contributed bytes to the downloaded file.
        var sourcesUsed: [UpdateSource] = []
    }

    private func runPipeline(
        _ update: AvailableUpdate,
        etag: String?,
        onProgress: @Sendable @escaping (DownloadProgress) -> Void,
        trace: inout DownloadTrace
    ) async -> DownloadOutcome {
        let version = update.version
        let versionStr = version.description
        let finalDir = updatesDirectory.appendingPathComponent(versionStr, isDirectory: true)

        downloaderLog.info(
            "update download: starting version=\(versionStr, privacy: .public) url=\(update.assetURL.absoluteString, privacy: .public) size=\(update.assetSize, privacy: .public) bytes"
        )

        // Short-circuit if a verified bundle for this version is already staged.
        if let existing = readyStagedUpdate(at: finalDir, expected: version) {
            downloaderLog.info("update download: version \(versionStr, privacy: .public) already staged — skipping download")
            var detail = ["bundle": existing.bundleURL.path]
            if let requested = update.attemptID, requested != existing.attemptID {
                detail["requestedAttempt"] = requested
            }
            log?.record(stage: "stage", event: "already-staged", attempt: existing.attemptID ?? update.attemptID,
                        from: currentVersion, to: version, detail: detail)
            return .alreadyStaged(existing)
        }

        // One attempt id for the whole lifecycle of this version: download → verify →
        // stage now, swap → relaunch → handshake later (read back from the manifest).
        let attemptID = update.attemptID ?? UpdateAttemptID.make()
        trace.attemptID = attemptID
        let startedAt = Date()
        let sourceList = update.sources.map(\.source.rawValue).joined(separator: ",")
        log?.record(stage: "download", event: "start", attempt: attemptID, from: currentVersion, to: version,
                    detail: ["url": update.assetURL.absoluteString, "expectedBytes": String(update.assetSize),
                             "tag": update.tagName, "sources": sourceList])

        let workDir = stagingDirectory.appendingPathComponent(versionStr, isDirectory: true)
        do {
            try ensureDirectory(updatesDirectory)
            try resetDirectory(workDir)
        } catch {
            log?.record(stage: "stage", event: "prepare-failed", level: "error", attempt: attemptID,
                        from: currentVersion, to: version, detail: ["error": error.localizedDescription])
            return .failed(reason: "could not prepare staging directory: \(error.localizedDescription)")
        }

        var manifest = UpdateManifest(
            version: versionStr,
            tag: update.tagName,
            sourceURL: update.assetURL.absoluteString,
            etag: etag,
            sha256: nil,
            verifiedAt: nil,
            state: .downloading,
            failureReason: nil,
            attemptID: attemptID
        )
        writeManifest(manifest, to: workDir)

        // 1. Download.
        let downloadRequest = AssetDownloadRequest(
            url: update.assetURL,
            version: versionStr,
            expectedSize: update.assetSize,
            sources: update.sources,
            expectedSHA256: update.verificationSHA256,
            attemptID: attemptID,
            fromVersion: currentVersion
        )
        let downloaded: AssetDownloadResult
        do {
            downloaded = try await assetDownloader.download(downloadRequest, onProgress)
        } catch {
            // A failed transfer keeps its partial for the next attempt; only the
            // staging bookkeeping is marked failed.
            return fail(workDir, &manifest, "download failed: \(error.localizedDescription)")
        }
        let downloadedURL = downloaded.fileURL
        trace.resumed = downloaded.wasResumed
        trace.sourcesUsed = downloaded.sourcesUsed
        let finalSourceURL = downloaded.finalSourceURL ?? update.assetURL
        manifest.sourceURL = finalSourceURL.absoluteString
        let effectiveSourcesUsed = downloaded.sourcesUsed.isEmpty
            ? update.sources.map(\.source)
            : downloaded.sourcesUsed
        manifest.sourcesUsed = effectiveSourcesUsed.map(\.rawValue)
        log?.record(stage: "download", event: "complete", attempt: attemptID, from: currentVersion, to: version,
                    detail: ["url": finalSourceURL.absoluteString,
                             "bytes": String(fileSize(of: downloadedURL) ?? -1),
                             "resumed": String(downloaded.wasResumed),
                             "sourcesUsed": effectiveSourcesUsed.map(\.rawValue).joined(separator: ","),
                             "durationMs": Self.elapsedMs(since: startedAt)])

        let zipURL = workDir.appendingPathComponent("Boss-\(versionStr).zip")
        do {
            try? FileManager.default.removeItem(at: zipURL)
            try FileManager.default.moveItem(at: downloadedURL, to: zipURL)
        } catch {
            return fail(workDir, &manifest, "could not move download into staging: \(error.localizedDescription)")
        }

        // 2. Size.
        guard let actualSize = fileSize(of: zipURL) else {
            return fail(workDir, &manifest, "could not stat downloaded asset")
        }
        guard actualSize == update.assetSize else {
            return failVerification(
                workDir, &manifest, &trace,
                "size mismatch: expected \(update.assetSize) bytes, got \(actualSize)")
        }
        downloaderLog.info("update download: size verified \(actualSize, privacy: .public) bytes")
        log?.record(stage: "verify", event: "size-ok", attempt: attemptID, from: currentVersion, to: version,
                    detail: ["bytes": String(actualSize)])

        // Record the digest (bookkeeping; also the value checked against the
        // published sidecar below).
        let shaStarted = Date()
        let computedSHA256 = sha256Hex(of: zipURL)
        manifest.sha256 = computedSHA256
        manifest.state = .verifying
        writeManifest(manifest, to: workDir)
        log?.record(stage: "verify", event: "sha256", attempt: attemptID, from: currentVersion, to: version,
                    detail: ["sha256": manifest.sha256 ?? "unavailable", "durationMs": Self.elapsedMs(since: shaStarted)])

        // 3. Published checksum verification.
        // R2-only and matched dual-source updates always enforce the R2 manifest
        // SHA-256 directly without making any request to GitHub, and are never
        // disabled by `boss.update.checksumVerification`. GitHub-only updates
        // keep the existing GitHub sidecar check gated by that kill switch.
        let assetName = update.assetURL.lastPathComponent
        if let expectedManifestSHA256 = update.verificationSHA256 {
            guard let actual = computedSHA256 else {
                return failChecksum(
                    workDir, &manifest, "could not compute SHA-256 of downloaded asset \(assetName)")
            }
            guard actual == expectedManifestSHA256 else {
                return failVerification(
                    workDir, &manifest, &trace,
                    "checksum mismatch for \(assetName): manifest says \(expectedManifestSHA256), downloaded zip hashes to \(actual)")
            }
            downloaderLog.info(
                "update download: manifest checksum verified \(actual, privacy: .public)"
            )
            log?.record(stage: "verify", event: "checksum-ok", attempt: attemptID, from: currentVersion,
                        to: version, detail: ["sha256": actual, "checksumSource": "manifest"])
        } else if checksumVerificationEnabled() {
            guard let sidecarURL = update.checksumSidecarURL else {
                return failChecksum(
                    workDir, &manifest,
                    "checksum sidecar missing for \(assetName): the release does not publish \(assetName).sha256")
            }
            let expected: String
            do {
                let data = try await checksumSidecarFetcher.fetch(sidecarURL)
                expected = try ChecksumSidecar.parse(data, expectedAssetName: assetName)
            } catch {
                return failChecksum(
                    workDir, &manifest,
                    "checksum sidecar could not be read for \(assetName): \(error)")
            }
            guard let actual = computedSHA256 else {
                return failChecksum(
                    workDir, &manifest, "could not compute SHA-256 of downloaded asset \(assetName)")
            }
            guard actual == expected else {
                return failVerification(
                    workDir, &manifest, &trace,
                    "checksum mismatch for \(assetName): sidecar says \(expected), downloaded zip hashes to \(actual)")
            }
            downloaderLog.info(
                "update download: checksum verified \(actual, privacy: .public) from \(sidecarURL.absoluteString, privacy: .public)"
            )
            log?.record(stage: "verify", event: "checksum-ok", attempt: attemptID, from: currentVersion,
                        to: version, detail: ["sha256": actual, "sidecar": sidecarURL.absoluteString,
                                              "checksumSource": "github-sidecar"])
        } else {
            // Kill switch off (GitHub-only): preserve the old log-only behaviour.
            downloaderLog.info(
                "update download: checksum verification disabled by \(ChecksumVerificationSetting.key, privacy: .public) — sha256=\(computedSHA256 ?? "unavailable", privacy: .public)"
            )
            log?.record(stage: "verify", event: "checksum-skipped", attempt: attemptID, from: currentVersion,
                        to: version, detail: ["reason": "kill-switch", "sha256": computedSHA256 ?? "unavailable"])
        }

        // 4. Unzip.
        let extractDir = workDir.appendingPathComponent("extract", isDirectory: true)
        do {
            try resetDirectory(extractDir)
            try await bundleOps.extract(zipURL, extractDir)
        } catch {
            return failVerification(workDir, &manifest, &trace, "extraction failed: \(error.localizedDescription)")
        }
        downloaderLog.info("update download: archive extracted")
        log?.record(stage: "extract", event: "complete", attempt: attemptID, from: currentVersion, to: version,
                    detail: ["zip": zipURL.path, "extractDir": extractDir.path])

        guard let extractedBundle = locateBundle(in: extractDir) else {
            return failVerification(workDir, &manifest, &trace, "no Boss.app found in archive")
        }

        // 5. Code signature + Team-ID match.
        do {
            try await bundleOps.verifyCodeSignature(extractedBundle)
        } catch {
            return failVerification(
                workDir, &manifest, &trace, "code signature verification failed: \(error.localizedDescription)")
        }
        downloaderLog.info("update download: code signature verified")
        log?.record(stage: "verify", event: "codesign-ok", attempt: attemptID, from: currentVersion, to: version,
                    detail: ["bundle": extractedBundle.path])

        let stagedTeamID: String?
        do {
            stagedTeamID = try await bundleOps.readTeamID(extractedBundle)
        } catch {
            return fail(workDir, &manifest, "could not read staged bundle Team ID: \(error.localizedDescription)")
        }
        guard stagedTeamID == runningTeamID else {
            return failVerification(
                workDir, &manifest, &trace,
                "Team ID mismatch: staged \(stagedTeamID ?? "none"), running \(runningTeamID ?? "none")"
            )
        }
        downloaderLog.info(
            "update download: Team ID match — staged=\(stagedTeamID ?? "none", privacy: .public) running=\(self.runningTeamID ?? "none", privacy: .public)"
        )
        log?.record(stage: "verify", event: "team-id-ok", attempt: attemptID, from: currentVersion, to: version,
                    detail: ["staged": stagedTeamID ?? "none", "running": runningTeamID ?? "none"])

        // Move the verified bundle to its canonical slot, drop the scratch extract dir.
        let bundleURL = workDir.appendingPathComponent("Boss.app", isDirectory: true)
        do {
            try? FileManager.default.removeItem(at: bundleURL)
            try FileManager.default.moveItem(at: extractedBundle, to: bundleURL)
            try? FileManager.default.removeItem(at: extractDir)
        } catch {
            return fail(workDir, &manifest, "could not place verified bundle: \(error.localizedDescription)")
        }

        // 6. Quarantine strip — the last step before `.ready`.
        do {
            try await bundleOps.stripQuarantine(bundleURL)
        } catch {
            return fail(workDir, &manifest, "quarantine strip failed: \(error.localizedDescription)")
        }
        downloaderLog.info("update download: quarantine stripped")
        log?.record(stage: "stage", event: "quarantine-stripped", attempt: attemptID, from: currentVersion, to: version,
                    detail: ["bundle": bundleURL.path])

        // Mark ready, then atomically promote. A download the user cancelled while
        // verification was running is never promoted.
        guard !Task.isCancelled else {
            return fail(workDir, &manifest, "cancelled")
        }
        manifest.state = .ready
        manifest.verifiedAt = ISO8601DateFormatter().string(from: Date())
        manifest.failureReason = nil
        do {
            try writeManifestThrowing(manifest, to: workDir)
        } catch {
            return fail(workDir, &manifest, "could not write ready manifest: \(error.localizedDescription)")
        }

        do {
            // rename(2) is atomic within the shared Updates/ filesystem; clear any
            // stale same-version directory (e.g. a prior failed attempt) first.
            try? FileManager.default.removeItem(at: finalDir)
            try FileManager.default.moveItem(at: workDir, to: finalDir)
        } catch {
            log?.record(stage: "stage", event: "promote-failed", level: "error", attempt: attemptID,
                        from: currentVersion, to: version, detail: ["finalDir": finalDir.path, "error": error.localizedDescription])
            return .failed(reason: "atomic promotion to \(finalDir.path) failed: \(error.localizedDescription)")
        }

        partialStore.discard(version: versionStr)
        downloaderLog.info("update download: version \(versionStr, privacy: .public) staged and ready at \(finalDir.path, privacy: .public)")
        log?.record(stage: "stage", event: "ready", attempt: attemptID, from: currentVersion, to: version,
                    detail: ["dir": finalDir.path, "sha256": manifest.sha256 ?? "unavailable",
                             "totalDurationMs": Self.elapsedMs(since: startedAt)])
        cleanup()

        return .ready(StagedUpdate(
            version: version,
            tag: update.tagName,
            bundleURL: finalDir.appendingPathComponent("Boss.app", isDirectory: true),
            manifestURL: finalDir.appendingPathComponent("manifest.json"),
            attemptID: attemptID
        ))
    }

    // MARK: Cancel

    /// Delete everything an abandoned download of `version` left behind: the
    /// resumable partial (`partial/<version>.part` and its metadata) and the
    /// `staging/<version>/` work directory. The next attempt then starts from a
    /// clean, unranged request. Call only after the cancelled download has fully
    /// returned, so nothing is still writing to these files. A verified
    /// `Updates/<version>/` bundle is left alone.
    func discardIncompleteDownload(version: VersionTuple) {
        let versionStr = version.description
        partialStore.discard(version: versionStr)
        try? FileManager.default.removeItem(
            at: stagingDirectory.appendingPathComponent(versionStr, isDirectory: true))
        downloaderLog.info("update download: discarded incomplete download of \(versionStr, privacy: .public)")
        log?.record(stage: "download", event: "discarded", attempt: nil, from: currentVersion, to: version,
                    detail: ["reason": "cancelled"])
    }

    // MARK: Cleanup

    /// Prune the Updates directory:
    /// - delete the entire staging working area (in-progress temp);
    /// - delete any `Updates/<version>/` whose manifest is not `.ready` (interrupted
    ///   or failed leftovers);
    /// - delete any `ready` version `<= currentVersion` (superseded by the running app);
    /// - among remaining `ready` versions, keep only the newest and delete the rest.
    ///
    /// Returns the versions deleted (for tests / logging). Safe to call at launch.
    @discardableResult
    func cleanup() -> [VersionTuple] {
        var deleted: [VersionTuple] = []

        // Staging holds only in-progress temp; the actor serialises access, so when
        // cleanup runs nothing is mid-verify and the whole area can be cleared.
        removeChildren(of: stagingDirectory)

        // A partial download is worth keeping only for a version still newer than the
        // running app (anything else can never be installed).
        partialStore.prune { name in
            guard let version = VersionTuple.parse(name) else { return false }
            return version > currentVersion
        }

        let fm = FileManager.default
        guard let entries = try? fm.contentsOfDirectory(
            at: updatesDirectory,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        ) else {
            return deleted
        }

        var readyDirs: [(version: VersionTuple, url: URL)] = []
        for entry in entries {
            let name = entry.lastPathComponent
            if name == "staging" { continue }
            guard isDirectory(entry) else { continue }
            // Leave directories we don't recognise as version dirs untouched.
            guard let version = VersionTuple.parse(name) else { continue }

            let manifest = readManifest(at: entry)
            if manifest?.state != .ready {
                if (try? fm.removeItem(at: entry)) != nil { deleted.append(version) }
                continue
            }
            if version <= currentVersion {
                if (try? fm.removeItem(at: entry)) != nil { deleted.append(version) }
                continue
            }
            readyDirs.append((version, entry))
        }

        if let newest = readyDirs.map(\.version).max() {
            for dir in readyDirs where dir.version < newest {
                if (try? fm.removeItem(at: dir.url)) != nil { deleted.append(dir.version) }
            }
        }

        return deleted
    }

    // MARK: - Private helpers

    /// Return a `StagedUpdate` if `dir` holds a still-`.ready` manifest for the
    /// expected version and the bundle is present; otherwise `nil`.
    private func readyStagedUpdate(at dir: URL, expected: VersionTuple) -> StagedUpdate? {
        guard let manifest = readManifest(at: dir),
              manifest.state == .ready,
              VersionTuple.parse(manifest.version) == expected else { return nil }
        let bundleURL = dir.appendingPathComponent("Boss.app", isDirectory: true)
        guard FileManager.default.fileExists(atPath: bundleURL.path) else { return nil }
        return StagedUpdate(
            version: expected,
            tag: manifest.tag,
            bundleURL: bundleURL,
            manifestURL: dir.appendingPathComponent("manifest.json"),
            attemptID: manifest.attemptID
        )
    }

    /// Mark the staging directory `.failed`, persist the reason for the next
    /// `cleanup()` to reap, and return a `.failed` outcome.
    private func fail(_ workDir: URL, _ manifest: inout UpdateManifest, _ reason: String) -> DownloadOutcome {
        downloaderLog.error("update download failed: \(reason, privacy: .public)")
        log?.record(stage: Self.stage(forManifestState: manifest.state), event: "failed", level: "error",
                    attempt: manifest.attemptID, from: currentVersion, to: VersionTuple.parse(manifest.version),
                    detail: ["reason": reason, "workDir": workDir.path])
        manifest.state = .failed
        manifest.failureReason = reason
        writeManifest(manifest, to: workDir)
        return .failed(reason: reason)
    }

    /// `fail` for a download that did not pass verification. The partial download is
    /// deleted so nothing derived from these bytes is ever reused, and a resumed
    /// file is flagged so `download` fetches it again from zero.
    private func failVerification(
        _ workDir: URL, _ manifest: inout UpdateManifest, _ trace: inout DownloadTrace, _ reason: String
    ) -> DownloadOutcome {
        partialStore.discard(version: manifest.version)
        try? FileManager.default.removeItem(at: workDir.appendingPathComponent("Boss-\(manifest.version).zip"))
        trace.verificationFailed = true
        trace.resumedFileFailedVerification = trace.resumed
        return fail(workDir, &manifest, reason)
    }

    /// `fail` for a sidecar that was missing or unusable. The zip's bytes may be
    /// fine, so this does not trigger the resumed-file restart; the partial is
    /// still discarded because the update cannot be verified.
    private func failChecksum(
        _ workDir: URL, _ manifest: inout UpdateManifest, _ reason: String
    ) -> DownloadOutcome {
        partialStore.discard(version: manifest.version)
        try? FileManager.default.removeItem(at: workDir.appendingPathComponent("Boss-\(manifest.version).zip"))
        return fail(workDir, &manifest, reason)
    }

    /// Which lifecycle stage a failure in `state` belongs to, for the update log.
    private static func stage(forManifestState state: UpdateManifest.State) -> String {
        switch state {
        case .downloading: return "download"
        case .verifying: return "verify"
        case .ready, .failed: return "stage"
        }
    }

    private static func elapsedMs(since start: Date) -> String {
        String(Int(Date().timeIntervalSince(start) * 1000))
    }

    private func manifestURL(in dir: URL) -> URL {
        dir.appendingPathComponent("manifest.json")
    }

    private func writeManifest(_ manifest: UpdateManifest, to dir: URL) {
        try? writeManifestThrowing(manifest, to: dir)
    }

    private func writeManifestThrowing(_ manifest: UpdateManifest, to dir: URL) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(manifest)
        try ensureDirectory(dir)
        try data.write(to: manifestURL(in: dir), options: .atomic)
    }

    private func readManifest(at dir: URL) -> UpdateManifest? {
        guard let data = try? Data(contentsOf: manifestURL(in: dir)) else { return nil }
        return try? JSONDecoder().decode(UpdateManifest.self, from: data)
    }

    /// Find the `Boss.app` bundle a `ditto` extraction produced. `ditto -x -k`
    /// preserves the archived top-level entry, which is `Boss.app`, but we tolerate
    /// it being one level down (some archives wrap the bundle in a folder).
    private func locateBundle(in dir: URL) -> URL? {
        let direct = dir.appendingPathComponent("Boss.app", isDirectory: true)
        if isDirectory(direct) { return direct }
        guard let entries = try? FileManager.default.contentsOfDirectory(
            at: dir,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        ) else { return nil }
        // Prefer an exact Boss.app, then any *.app.
        if let bundle = entries.first(where: { $0.lastPathComponent == "Boss.app" && isDirectory($0) }) {
            return bundle
        }
        return entries.first(where: { $0.pathExtension == "app" && isDirectory($0) })
    }

    private func ensureDirectory(_ url: URL) throws {
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    }

    /// Remove `url` if present, then recreate it empty.
    private func resetDirectory(_ url: URL) throws {
        try? FileManager.default.removeItem(at: url)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    }

    private func removeChildren(of dir: URL) {
        guard let entries = try? FileManager.default.contentsOfDirectory(
            at: dir,
            includingPropertiesForKeys: nil,
            options: []
        ) else { return }
        for entry in entries {
            try? FileManager.default.removeItem(at: entry)
        }
    }

    private func isDirectory(_ url: URL) -> Bool {
        var isDir: ObjCBool = false
        return FileManager.default.fileExists(atPath: url.path, isDirectory: &isDir) && isDir.boolValue
    }

    private func fileSize(of url: URL) -> Int? {
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: url.path),
              let size = attrs[.size] as? Int else { return nil }
        return size
    }

    private func sha256Hex(of url: URL) -> String? {
        guard let handle = FileHandle(forReadingAtPath: url.path) else { return nil }
        defer { try? handle.close() }
        var hasher = SHA256()
        while let chunk = try? handle.read(upToCount: 1 << 20), !chunk.isEmpty {
            hasher.update(data: chunk)
        }
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }
}
