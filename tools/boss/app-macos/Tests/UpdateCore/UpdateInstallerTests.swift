import XCTest
@testable import UpdateCore

/// Covers `UpdateInstaller` (design doc §4): ready-update discovery, the swap rename
/// mechanics with `.bak` rollback, the first-launch-OK flag, the failed-version
/// blocklist, post-launch reconciliation, `/Applications`-writability gating, and the
/// relaunch-helper invocation. Everything runs against a real per-test temporary
/// `Updates/` directory and a stand-in install location, so the filesystem moves and
/// JSON state persistence are exercised for real.
final class UpdateInstallerTests: XCTestCase {

    private var tempRoot: URL!

    override func setUpWithError() throws {
        tempRoot = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"]
                ?? NSTemporaryDirectory(),
            isDirectory: true
        )
            .appendingPathComponent("UpdateInstallerTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempRoot, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: updatesDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: installParent, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempRoot {
            // Restore writability in case a test left a dir read-only.
            try? FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: installParent.path)
            try? FileManager.default.removeItem(at: tempRoot)
        }
    }

    // MARK: Discovery

    func testNewestReadyUpdateSelectsHighestReadyAboveCurrent() {
        plantReadyVersion("1.0.28")
        plantReadyVersion("1.0.30")
        plantReadyVersion("1.0.29")
        let installer = makeInstaller()

        let ready = installer.newestReadyUpdate(currentVersion: v("1.0.27"))
        XCTAssertEqual(ready?.version, v("1.0.30"))
        XCTAssertEqual(ready?.tag, "boss-v1.0.30")
        // `newestReadyUpdate` derives the bundle URL from `contentsOfDirectory(at:)`,
        // which on macOS returns entries rooted at the resolved `/private/var` form,
        // while `updatesDir` carries the `/var` symlink form. Canonicalize both with
        // `resolvingSymlinksInPath()` so the comparison reflects path identity, not the
        // incidental `/var` vs `/private/var` spelling.
        XCTAssertEqual(
            ready?.bundleURL.resolvingSymlinksInPath(),
            updatesDir.appendingPathComponent("1.0.30/Boss.app").resolvingSymlinksInPath())
    }

    func testNewestReadyUpdateIgnoresVersionsAtOrBelowCurrent() {
        plantReadyVersion("1.0.20")
        plantReadyVersion("1.0.27")
        let installer = makeInstaller()
        XCTAssertNil(installer.newestReadyUpdate(currentVersion: v("1.0.27")))
    }

    func testNewestReadyUpdateSkipsNonReadyManifests() {
        plantVersion("1.0.28", state: .verifying)
        let installer = makeInstaller()
        XCTAssertNil(installer.newestReadyUpdate(currentVersion: v("1.0.27")))
    }

    func testNewestReadyUpdateSkipsMissingBundle() {
        // Manifest is ready but the Boss.app directory is absent.
        let dir = updatesDir.appendingPathComponent("1.0.28")
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        writeManifest(version: "1.0.28", state: .ready, to: dir)
        let installer = makeInstaller()
        XCTAssertNil(installer.newestReadyUpdate(currentVersion: v("1.0.27")))
    }

    func testNewestReadyUpdateSkipsBlocklistedVersion() {
        plantReadyVersion("1.0.28")
        let installer = makeInstaller()
        installer.blockVersion(v("1.0.28"))
        XCTAssertNil(installer.newestReadyUpdate(currentVersion: v("1.0.27")))
    }

    func testNewestReadyUpdateIgnoresStagingAndBackupAndUnknownDirs() {
        plantReadyVersion("1.0.28")
        try? FileManager.default.createDirectory(
            at: updatesDir.appendingPathComponent("staging"), withIntermediateDirectories: true)
        try? FileManager.default.createDirectory(
            at: updatesDir.appendingPathComponent("backup"), withIntermediateDirectories: true)
        try? FileManager.default.createDirectory(
            at: updatesDir.appendingPathComponent("not-a-version"), withIntermediateDirectories: true)
        let installer = makeInstaller()
        XCTAssertEqual(installer.newestReadyUpdate(currentVersion: v("1.0.27"))?.version, v("1.0.28"))
    }

    // MARK: Feasibility

    func testInstallLocationWritableTrueForWritableParent() {
        XCTAssertTrue(makeInstaller().isInstallLocationWritable())
    }

    func testInstallLocationWritableFalseForReadOnlyParent() throws {
        try FileManager.default.setAttributes([.posixPermissions: 0o500], ofItemAtPath: installParent.path)
        XCTAssertFalse(makeInstaller().isInstallLocationWritable())
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: installParent.path)
    }

    func testPlanSwapReturnsSwapWhenFeasible() {
        let ready = plantReadyAndDescribe("1.0.28")
        let decision = makeInstaller().planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true)
        guard case .swap(let plan) = decision else { return XCTFail("expected .swap, got \(decision)") }
        XCTAssertEqual(plan.version, v("1.0.28"))
        XCTAssertEqual(plan.installBundleURL, installBundle)
        XCTAssertEqual(plan.stagedBundleURL, ready.bundleURL)
        XCTAssertTrue(plan.relaunch)
    }

    func testPlanSwapUpToDateWhenNotNewer() {
        let ready = plantReadyAndDescribe("1.0.27")
        let decision = makeInstaller().planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true)
        XCTAssertEqual(decision, .upToDate)
    }

    func testPlanSwapBlockedWhenBlocklisted() {
        let ready = plantReadyAndDescribe("1.0.28")
        let installer = makeInstaller()
        installer.blockVersion(v("1.0.28"))
        XCTAssertEqual(
            installer.planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true),
            .blocked(v("1.0.28")))
    }

    func testPlanSwapNotWritableWhenParentReadOnly() throws {
        let ready = plantReadyAndDescribe("1.0.28")
        try FileManager.default.setAttributes([.posixPermissions: 0o500], ofItemAtPath: installParent.path)
        let decision = makeInstaller().planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: installParent.path)
        guard case .notWritable(let installURL, let stagedURL) = decision else {
            return XCTFail("expected .notWritable, got \(decision)")
        }
        XCTAssertEqual(installURL, installBundle)
        XCTAssertEqual(stagedURL, ready.bundleURL)
    }

    // MARK: Swap mechanics

    func testApplySwapMovesStagedIntoPlaceAndBacksUpCurrent() throws {
        plantInstalledBundle(marker: "old")
        let ready = plantReadyAndDescribe("1.0.28", marker: "new-1.0.28")
        let installer = makeInstaller()
        let plan = try unwrapSwap(installer.planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true))

        try installer.applySwap(plan)

        XCTAssertEqual(marker(at: installBundle), "new-1.0.28", "install location holds the new bundle")
        XCTAssertEqual(marker(at: installer.backupURL), "old", ".bak holds the previous bundle")
        XCTAssertFalse(exists(ready.bundleURL), "staged bundle was moved, not copied")
        XCTAssertEqual(installer.pendingSwap()?.version, v("1.0.28"), "pending swap recorded")
    }

    func testApplySwapWithNoExistingInstallJustPlacesStaged() throws {
        // No install bundle present (fresh / unusual). Swap still places the staged one.
        let ready = plantReadyAndDescribe("1.0.28", marker: "new")
        let installer = makeInstaller()
        let plan = try unwrapSwap(installer.planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: false))

        try installer.applySwap(plan)
        XCTAssertEqual(marker(at: installBundle), "new")
        XCTAssertFalse(exists(installer.backupURL), "no backup when there was nothing to back up")
    }

    func testApplySwapRollsBackWhenStagedMoveFails() throws {
        plantInstalledBundle(marker: "old")
        let installer = makeInstaller()
        // A plan whose staged bundle does not exist forces the second move to fail.
        let plan = SwapPlan(
            version: v("1.0.28"),
            stagedBundleURL: updatesDir.appendingPathComponent("1.0.28/Boss.app"),
            installBundleURL: installBundle,
            backupURL: installer.backupURL,
            relaunch: true)

        XCTAssertThrowsError(try installer.applySwap(plan)) { error in
            guard case InstallerError.swapFailed = error else {
                return XCTFail("expected .swapFailed, got \(error)")
            }
        }
        XCTAssertEqual(marker(at: installBundle), "old", "previous bundle restored after a failed swap")
        XCTAssertFalse(exists(installer.backupURL), "backup consumed by the rollback")
        XCTAssertNil(installer.pendingSwap(), "pending cleared after a failed swap")
    }

    func testRollbackRestoresBackupOverInstall() throws {
        plantInstalledBundle(marker: "old")
        let ready = plantReadyAndDescribe("1.0.28", marker: "new")
        let installer = makeInstaller()
        let plan = try unwrapSwap(installer.planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true))
        try installer.applySwap(plan)
        XCTAssertEqual(marker(at: installBundle), "new")

        try installer.rollback(plan)
        XCTAssertEqual(marker(at: installBundle), "old", "rollback restores the previous bundle")
        XCTAssertFalse(exists(installer.backupURL))
    }

    func testRollbackThrowsWhenNoBackup() {
        let installer = makeInstaller()
        let plan = SwapPlan(
            version: v("1.0.28"), stagedBundleURL: installBundle, installBundleURL: installBundle,
            backupURL: installer.backupURL, relaunch: true)
        XCTAssertThrowsError(try installer.rollback(plan)) { error in
            XCTAssertEqual(error as? InstallerError, .noBackup)
        }
    }

    // MARK: First-launch-OK flag

    func testMarkLaunchSucceededWritesFlagAndPrunesOthers() {
        let installer = makeInstaller()
        installer.markLaunchSucceeded(version: v("1.0.27"))
        XCTAssertTrue(installer.launchSucceeded(version: v("1.0.27")))

        installer.markLaunchSucceeded(version: v("1.0.28"))
        XCTAssertTrue(installer.launchSucceeded(version: v("1.0.28")))
        XCTAssertFalse(installer.launchSucceeded(version: v("1.0.27")), "stale flag pruned")
    }

    // MARK: Blocklist

    func testBlocklistPersistsAcrossInstances() {
        makeInstaller().blockVersion(v("1.0.28"))
        // A fresh installer over the same directory must see the persisted entry.
        let reopened = makeInstaller()
        XCTAssertTrue(reopened.isBlocked(v("1.0.28")))
        XCTAssertEqual(reopened.blockedVersions(), [v("1.0.28")])
    }

    func testBlockVersionIsIdempotent() {
        let installer = makeInstaller()
        installer.blockVersion(v("1.0.28"))
        installer.blockVersion(v("1.0.28"))
        XCTAssertEqual(installer.blockedVersions(), [v("1.0.28")])
    }

    // MARK: Reconciliation

    func testReconcileInstalledClearsPendingAndDropsBackup() throws {
        plantInstalledBundle(marker: "old")
        let ready = plantReadyAndDescribe("1.0.28", marker: "new")
        let installer = makeInstaller()
        let plan = try unwrapSwap(installer.planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true))
        try installer.applySwap(plan)
        XCTAssertTrue(exists(installer.backupURL))

        // We are now running the new version → reconciliation treats it as success.
        let outcome = installer.reconcileAfterLaunch(currentVersion: v("1.0.28"))
        XCTAssertEqual(outcome, .installed(v("1.0.28")))
        XCTAssertNil(installer.pendingSwap(), "pending cleared on success")
        XCTAssertFalse(exists(installer.backupURL), "backup dropped on success")
        XCTAssertTrue(installer.launchSucceeded(version: v("1.0.28")), "first-launch-OK flag written")
    }

    func testReconcileRolledBackBlocklistsAndCleansUp() throws {
        plantInstalledBundle(marker: "old")
        let ready = plantReadyAndDescribe("1.0.28", marker: "new")
        let installer = makeInstaller()
        let plan = try unwrapSwap(installer.planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true))
        try installer.applySwap(plan)

        // Simulate the helper's watchdog rollback: it restored the bundle and left a
        // marker naming the failed version. We're back on the old version.
        try "1.0.28\n".write(to: installer.rolledBackMarkerURL, atomically: true, encoding: .utf8)

        let outcome = installer.reconcileAfterLaunch(currentVersion: v("1.0.27"))
        guard case .rolledBack(let record) = outcome else { return XCTFail("expected .rolledBack, got \(outcome)") }
        XCTAssertEqual(record.version, "1.0.28")
        XCTAssertEqual(record.reason, .unknown, "legacy bare-version marker carries no reason")
        XCTAssertEqual(record.restoredVersion, "1.0.27", "falls back to the pending record's from-version")
        XCTAssertEqual(record.attemptID, plan.attemptID, "falls back to the pending record's attempt id")
        XCTAssertEqual(installer.lastRollback(), record, "rollback persisted in install-state.json")
        XCTAssertTrue(installer.isBlocked(v("1.0.28")), "failed version blocklisted")
        XCTAssertNil(installer.pendingSwap(), "pending cleared")
        XCTAssertFalse(exists(updatesDir.appendingPathComponent("1.0.28")), "failed staged dir reaped")
        XCTAssertFalse(exists(installer.rolledBackMarkerURL), "marker consumed")
    }

    func testReconcileStructuredMarkerRecordsReasonAndDetail() throws {
        plantInstalledBundle(marker: "old")
        let installer = makeInstaller()
        let marker = """
        version=1.0.28
        reason=process-exited
        detail=pid 4242 exited 1s after starting without writing /x/launch-ok-1.0.28.flag
        attempt=upd-1760200000000-cafe
        from=1.0.27
        restored=1.0.27
        at=2026-10-11T19:08:31Z

        """
        try marker.write(to: installer.rolledBackMarkerURL, atomically: true, encoding: .utf8)

        guard case .rolledBack(let record) = installer.reconcileAfterLaunch(currentVersion: v("1.0.27")) else {
            return XCTFail("expected .rolledBack")
        }
        XCTAssertEqual(record.reason, .processExited)
        XCTAssertEqual(record.detail, "pid 4242 exited 1s after starting without writing /x/launch-ok-1.0.28.flag")
        XCTAssertEqual(record.attemptID, "upd-1760200000000-cafe")
        XCTAssertEqual(record.restoredVersion, "1.0.27")
        XCTAssertEqual(record.noticeText,
                       "Update to 1.0.28 failed: the new version exited before finishing its launch; rolled back to 1.0.27")
        XCTAssertEqual(installer.rollbackRecord(for: v("1.0.28")), record)
        XCTAssertFalse(record.acknowledged)

        installer.acknowledgeRollbacks()
        XCTAssertEqual(installer.lastRollback()?.acknowledged, true)
        XCTAssertTrue(installer.isBlocked(v("1.0.28")), "acknowledging the notice does not unblock")
    }

    func testRolledBackMarkerParsesUnknownReasonAndLegacyFormat() {
        let structured = RolledBackMarker.parse("version=1.0.5\nreason=not-a-real-reason\ndetail=x\n")
        XCTAssertEqual(structured?.version, v("1.0.5"))
        XCTAssertEqual(structured?.reason, .unknown, "unrecognised reasons degrade to .unknown, never drop the marker")
        XCTAssertEqual(structured?.detail, "x")
        XCTAssertNil(structured?.attemptID)

        let legacy = RolledBackMarker.parse("1.0.5\n")
        XCTAssertEqual(legacy?.version, v("1.0.5"))
        XCTAssertEqual(legacy?.reason, .unknown)
        XCTAssertNil(RolledBackMarker.parse("garbage"))
        XCTAssertNil(RolledBackMarker.parse(""))
    }

    func testLegacyInstallStateWithoutRollbacksStillLoads() throws {
        // install-state.json written before `rollbacks` existed: blocklist only.
        let state = "{\"blocklist\": [\"1.0.177\", \"1.0.736\"]}"
        try state.write(to: updatesDir.appendingPathComponent("install-state.json"), atomically: true, encoding: .utf8)
        let installer = makeInstaller()
        XCTAssertTrue(installer.isBlocked(v("1.0.736")))
        XCTAssertNil(installer.lastRollback())
        XCTAssertNil(installer.pendingSwap())
        // Mutating state preserves the legacy entries.
        installer.unblockVersion(v("1.0.736"))
        XCTAssertEqual(installer.blockedVersions(), [v("1.0.177")])
    }

    func testReconcileNoChangeWhenNothingPending() {
        let installer = makeInstaller()
        XCTAssertEqual(installer.reconcileAfterLaunch(currentVersion: v("1.0.27")), .noChange)
    }

    // MARK: Installed bundle version + already-applied idempotency

    func testInstalledBundleVersionReadsInfoPlist() {
        plantInstalledBundle(marker: "cur", version: "1.0.27")
        XCTAssertEqual(makeInstaller().installedBundleVersion(), v("1.0.27"))
    }

    func testInstalledBundleVersionNilWhenNoPlist() {
        plantInstalledBundle(marker: "cur")  // which.txt only, no Info.plist
        XCTAssertNil(makeInstaller().installedBundleVersion())
    }

    /// After a user-initiated swap, the staged `Boss.app` is consumed (moved), so a
    /// repeat `newestReadyUpdate` finds nothing — but the live bundle matches the still
    /// pending swap, so `appliedPendingAwaitingRelaunch` reports it as done-awaiting-
    /// relaunch. This is what makes a second "Install & Relaunch" press idempotent.
    func testAppliedPendingAwaitingRelaunchAfterSwap() throws {
        plantInstalledBundle(marker: "old", version: "1.0.27")
        let ready = plantReadyAndDescribe("1.0.28")
        let installer = makeInstaller()
        let plan = try unwrapSwap(installer.planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true))
        try installer.applySwap(plan)

        XCTAssertNil(installer.newestReadyUpdate(currentVersion: v("1.0.27")), "staged bundle consumed by the swap")
        XCTAssertEqual(installer.installedBundleVersion(), v("1.0.28"), "live bundle now reflects the swap")
        let awaiting = installer.appliedPendingAwaitingRelaunch(currentVersion: v("1.0.27"))
        XCTAssertEqual(awaiting?.version, v("1.0.28"), "pending swap recognised as already applied")
    }

    func testAppliedPendingNilWhenNothingPending() {
        plantInstalledBundle(marker: "cur", version: "1.0.28")
        XCTAssertNil(makeInstaller().appliedPendingAwaitingRelaunch(currentVersion: v("1.0.27")))
    }

    /// Once we're running the new version (reconciled), the pending record is no longer
    /// newer than current, so it must not be reported as awaiting relaunch.
    func testAppliedPendingNilWhenPendingNotNewerThanCurrent() throws {
        plantInstalledBundle(marker: "old", version: "1.0.27")
        let ready = plantReadyAndDescribe("1.0.28")
        let installer = makeInstaller()
        let plan = try unwrapSwap(installer.planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true))
        try installer.applySwap(plan)
        XCTAssertNil(installer.appliedPendingAwaitingRelaunch(currentVersion: v("1.0.28")))
    }

    /// A pending record whose version doesn't match the live bundle (e.g. an external
    /// rollback replaced the bundle) is not treated as an applied swap.
    func testAppliedPendingNilWhenLiveBundleDoesNotMatchPending() throws {
        plantInstalledBundle(marker: "old", version: "1.0.27")
        let ready = plantReadyAndDescribe("1.0.28")
        let installer = makeInstaller()
        let plan = try unwrapSwap(installer.planSwap(for: ready, currentVersion: v("1.0.27"), relaunch: true))
        try installer.applySwap(plan)
        // Simulate the live bundle no longer reflecting the pending swap.
        writeInfoPlist(to: installBundle, version: "1.0.27")
        XCTAssertNil(installer.appliedPendingAwaitingRelaunch(currentVersion: v("1.0.27")))
    }

    // MARK: Helper invocation

    func testHelperInvocationBuildsExpectedArguments() {
        let installer = makeInstaller()
        let plan = SwapPlan(
            version: v("1.0.28"),
            stagedBundleURL: updatesDir.appendingPathComponent("1.0.28/Boss.app"),
            installBundleURL: installBundle,
            backupURL: installer.backupURL,
            relaunch: true)
        let script = URL(fileURLWithPath: "/Apps/Boss.app/Contents/Resources/relaunch-helper.sh")

        let invocation = installer.helperInvocation(
            scriptURL: script, plan: plan, bossPID: 4242, watchdogSeconds: 30)

        XCTAssertEqual(invocation.executableURL, URL(fileURLWithPath: "/bin/sh"))
        XCTAssertEqual(invocation.arguments, [
            script.path,
            "--pid", "4242",
            "--install", installBundle.path,
            "--backup", installer.backupURL.path,
            "--flag", installer.firstLaunchFlagURL(for: v("1.0.28")).path,
            "--rolled-back-marker", installer.rolledBackMarkerURL.path,
            "--version", "1.0.28",
            "--watchdog", "30",
            "--attempt", "",
            "--from", "",
            "--log", updatesDir.appendingPathComponent("log/update-log.jsonl").path,
        ])
    }

    func testHelperInvocationCarriesAttemptAndVersions() {
        let installer = makeInstaller()
        let plan = SwapPlan(
            version: v("1.0.28"),
            stagedBundleURL: updatesDir.appendingPathComponent("1.0.28/Boss.app"),
            installBundleURL: installBundle,
            backupURL: installer.backupURL,
            relaunch: true,
            fromVersion: v("1.0.27"),
            attemptID: "upd-1760200000000-f00d")
        let invocation = installer.helperInvocation(
            scriptURL: URL(fileURLWithPath: "/x/relaunch-helper.sh"), plan: plan, bossPID: 1, watchdogSeconds: 30)
        XCTAssertEqual(Array(invocation.arguments.suffix(6)), [
            "--attempt", "upd-1760200000000-f00d",
            "--from", "1.0.27",
            "--log", updatesDir.appendingPathComponent("log/update-log.jsonl").path,
        ])
    }
}

// MARK: - Test fixtures

extension UpdateInstallerTests {

    private var updatesDir: URL { tempRoot.appendingPathComponent("Updates", isDirectory: true) }
    private var installParent: URL { tempRoot.appendingPathComponent("Applications", isDirectory: true) }
    private var installBundle: URL { installParent.appendingPathComponent("Boss.app", isDirectory: true) }

    func testOperatorSwapCandidateInstallsOnlyTheCheckedVersion() {
        plantReadyVersion("1.0.100")
        let installer = makeInstaller()
        guard case .refused = installer.operatorSwapCandidate(target: v("1.0.99"), currentVersion: v("1.0.0")) else {
            return XCTFail("a different staged version must be refused")
        }
        guard case .staged(let ready) = installer.operatorSwapCandidate(
            target: v("1.0.100"), currentVersion: v("1.0.0"))
        else { return XCTFail("the checked version is staged") }
        XCTAssertEqual(ready.version, v("1.0.100"))
    }

    private func v(_ s: String) -> VersionTuple { VersionTuple.parse(s)! }

    private func makeInstaller() -> UpdateInstaller {
        UpdateInstaller(updatesDirectory: updatesDir, installBundleURL: installBundle)
    }

    private func exists(_ url: URL) -> Bool { FileManager.default.fileExists(atPath: url.path) }

    private struct UnexpectedDecision: Error { let decision: SwapDecision }

    private func unwrapSwap(
        _ decision: SwapDecision, file: StaticString = #filePath, line: UInt = #line
    ) throws -> SwapPlan {
        guard case .swap(let plan) = decision else {
            XCTFail("expected .swap but got \(decision)", file: file, line: line)
            throw UnexpectedDecision(decision: decision)
        }
        return plan
    }

    /// Create a `.app` directory containing `Contents/which.txt = marker` so moves
    /// can be verified by identity. When `version` is supplied, also writes a
    /// `Contents/Info.plist` carrying that `CFBundleShortVersionString` so
    /// `installedBundleVersion()` can read it after a swap.
    private func makeBundle(at url: URL, marker: String, version: String? = nil) {
        let contents = url.appendingPathComponent("Contents")
        try? FileManager.default.createDirectory(at: contents, withIntermediateDirectories: true)
        try? marker.data(using: .utf8)!.write(to: contents.appendingPathComponent("which.txt"))
        if let version { writeInfoPlist(to: url, version: version) }
    }

    /// Write `Contents/Info.plist` with `CFBundleShortVersionString = version`.
    private func writeInfoPlist(to bundle: URL, version: String) {
        let contents = bundle.appendingPathComponent("Contents")
        try? FileManager.default.createDirectory(at: contents, withIntermediateDirectories: true)
        let plist: [String: Any] = ["CFBundleShortVersionString": version]
        let data = try! PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
        try? data.write(to: contents.appendingPathComponent("Info.plist"))
    }

    private func marker(at bundle: URL) -> String? {
        guard let data = try? Data(contentsOf: bundle.appendingPathComponent("Contents/which.txt")) else {
            return nil
        }
        return String(data: data, encoding: .utf8)
    }

    private func plantInstalledBundle(marker: String, version: String? = nil) {
        makeBundle(at: installBundle, marker: marker, version: version)
    }

    private func writeManifest(version: String, state: UpdateManifest.State, to dir: URL) {
        let manifest = UpdateManifest(
            version: version, tag: "boss-v\(version)", sourceURL: "https://example/\(version).zip",
            etag: nil, sha256: nil, verifiedAt: "2026-01-01T00:00:00Z", state: state, failureReason: nil)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let data = try! JSONEncoder().encode(manifest)
        try? data.write(to: dir.appendingPathComponent("manifest.json"))
    }

    /// Plant a `.ready` staged version: `Updates/<v>/Boss.app` + manifest. The staged
    /// bundle carries an `Info.plist` with its version so that, once swapped into the
    /// install location, `installedBundleVersion()` reflects it.
    private func plantReadyVersion(_ version: String, marker: String? = nil) {
        let dir = updatesDir.appendingPathComponent(version)
        makeBundle(at: dir.appendingPathComponent("Boss.app"), marker: marker ?? "staged-\(version)", version: version)
        writeManifest(version: version, state: .ready, to: dir)
    }

    /// Plant a staged version with an arbitrary manifest state.
    private func plantVersion(_ version: String, state: UpdateManifest.State) {
        let dir = updatesDir.appendingPathComponent(version)
        makeBundle(at: dir.appendingPathComponent("Boss.app"), marker: "staged-\(version)")
        writeManifest(version: version, state: state, to: dir)
    }

    /// Plant a ready version and return the `ReadyUpdate` describing it.
    private func plantReadyAndDescribe(_ version: String, marker: String? = nil) -> ReadyUpdate {
        plantReadyVersion(version, marker: marker)
        return ReadyUpdate(
            version: v(version), tag: "boss-v\(version)",
            bundleURL: updatesDir.appendingPathComponent("\(version)/Boss.app"))
    }
}
