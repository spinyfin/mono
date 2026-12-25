import EngineFixtureReadiness
import Foundation
import XCTest
@testable import Boss

/// End-to-end duration coverage: a real isolated engine answers
/// `get_token_usage_rows` and `get_experiment_outcomes`, the app decodes those
/// replies through its production parsers, and the same cohort is read back
/// through `boss cost --json`. Missing and partial active measurements must
/// stay distinct from measured ones on both surfaces.
@MainActor
final class TokenUsageDurationIntegrationTests: XCTestCase {
    private var fixture: NavigatorEngineFixture?

    func testEngineRowsAndExperimentRepliesMatchCLIAndOmittedObjects() async throws {
        let fixture = try NavigatorEngineFixture()
        defer { fixture.stop() }
        self.fixture = fixture

        let now = Int64(Date().timeIntervalSince1970)
        let since = now - 86_400
        let until = now + 3_600
        try fixture.sql(seedSQL(now: now))

        let defaults = UserDefaults(suiteName: "TokenUsageDuration.Integration.\(UUID().uuidString)")!
        let model = ChatViewModel(socketPath: fixture.socket, defaults: defaults)
        model.engine.start()
        defer { model.engine.stop() }
        try await wait("app connected") { model.isConnected }

        model.requestTokenUsage(TokenUsageQuery(
            sinceEpochS: since,
            untilEpochS: until,
            filters: [],
            groupBy: [],
            rollUpRevisions: true,
            estimateUsd: false,
            experiment: "alpha"
        ))
        try await wait("token usage duration") {
            model.tokenUsage.report?.duration != nil
        }
        let appRows = try XCTUnwrap(model.tokenUsage.report)
        let appDuration = try XCTUnwrap(appRows.duration)

        model.requestExperimentOutcomes(ExperimentOutcomesQuery(
            experiment: "alpha",
            sinceEpochS: since,
            untilEpochS: until
        ))
        try await wait("experiment execution durations") {
            model.experimentOutcomes.report?.outcomes.executionDurations != nil
        }
        let appOutcomes = try XCTUnwrap(model.experimentOutcomes.report)
        let appExperiment = try XCTUnwrap(appOutcomes.outcomes.executionDurations)

        let cliRowsJSON = try runCLI([
            "--json", "cost", "rows",
            "--experiment", "alpha",
            "--since", iso8601(since),
            "--until", iso8601(until),
        ], socket: fixture.socket)
        let cliRowsReport = try reportObject(cliRowsJSON)
        let cliRows = try XCTUnwrap(TokenUsageRowsReport.parse(cliRowsReport))
        let cliDuration = try XCTUnwrap(cliRows.duration)

        let cliExperimentJSON = try runCLI([
            "--json", "cost", "experiment", "alpha",
            "--since", iso8601(since),
            "--until", iso8601(until),
        ], socket: fixture.socket)
        let cliExperimentReport = try reportObject(cliExperimentJSON)
        let cliExperimentContainer = try XCTUnwrap(
            ExperimentOutcomesReport.parse(cliExperimentReport)
        )
        let cliExperiment = try XCTUnwrap(cliExperimentContainer.outcomes.executionDurations)

        // The seeded cohort: three wall-measured executions, one complete
        // active measurement, one partial, one missing.
        XCTAssertEqual(appDuration.wall.coverage.measured, 3)
        XCTAssertEqual(appDuration.wall.coverage.eligible, 3)
        XCTAssertEqual(appDuration.completeActive.coverage.measured, 1)
        XCTAssertEqual(appDuration.completeActive.coverage.partial, 1)
        XCTAssertEqual(appDuration.completeActive.coverage.missing, 1)
        XCTAssertEqual(cliDuration.wall.coverage, appDuration.wall.coverage)
        XCTAssertEqual(cliDuration.completeActive.coverage, appDuration.completeActive.coverage)
        XCTAssertEqual(cliDuration.completeActive.medianMs, appDuration.completeActive.medianMs)
        XCTAssertEqual(cliDuration.completeActive.partialSumMs, appDuration.completeActive.partialSumMs)
        XCTAssertEqual(cliDuration.groups.count, appDuration.groups.count)
        for (appGroup, cliGroup) in zip(appDuration.groups, cliDuration.groups) {
            XCTAssertEqual(appGroup.driver, cliGroup.driver)
            XCTAssertEqual(appGroup.wall.coverage, cliGroup.wall.coverage)
            XCTAssertEqual(appGroup.wall.medianMs, cliGroup.wall.medianMs)
            XCTAssertEqual(appGroup.completeActive.coverage, cliGroup.completeActive.coverage)
            XCTAssertEqual(appGroup.activeTiming, cliGroup.activeTiming)
        }

        XCTAssertEqual(appExperiment.groups.count, cliExperiment.groups.count)
        for (appGroup, cliGroup) in zip(appExperiment.groups, cliExperiment.groups) {
            XCTAssertEqual(appGroup.duration.driver, cliGroup.duration.driver)
            XCTAssertEqual(appGroup.duration.experimentArm, cliGroup.duration.experimentArm)
            XCTAssertEqual(appGroup.duration.wall.coverage, cliGroup.duration.wall.coverage)
            XCTAssertEqual(appGroup.duration.completeActive.coverage, cliGroup.duration.completeActive.coverage)
            XCTAssertEqual(appGroup.guardrails, cliGroup.guardrails)
            XCTAssertEqual(appGroup.measuredFamilies, cliGroup.measuredFamilies)
        }
        let appGuardrails = try XCTUnwrap(appExperiment.groups.first?.guardrails)
        XCTAssertEqual(appGuardrails.instrumentedExecutions, 3)
        XCTAssertEqual(appGuardrails.covered.staleReaps, 1)
        XCTAssertEqual(appGuardrails.covered.waitsExpired, 1)
        XCTAssertEqual(appGuardrails.covered.waitsDeclared, 1)
        XCTAssertEqual(appGuardrails.covered.executionsReaped, 1)
        XCTAssertEqual(appGuardrails.covered.executionsWaitExpired, 1)

        // Omitted-object compatibility: real engine replies without the new
        // objects still decode; the app keeps duration unknown, not zero.
        var oldRows = cliRowsReport
        XCTAssertNotNil(oldRows.removeValue(forKey: "duration"))
        XCTAssertNil(try XCTUnwrap(TokenUsageRowsReport.parse(oldRows)).duration)

        var oldExperiment = cliExperimentReport
        var oldOutcomes = try XCTUnwrap(oldExperiment["outcomes"] as? [String: Any])
        XCTAssertNotNil(oldOutcomes.removeValue(forKey: "execution_durations"))
        oldExperiment["outcomes"] = oldOutcomes
        XCTAssertNil(
            try XCTUnwrap(ExperimentOutcomesReport.parse(oldExperiment)).outcomes.executionDurations
        )
    }

    private func seedSQL(now: Int64) -> String {
        """
        INSERT INTO products(id,name,slug,status,created_at,updated_at,auto_pr_maintenance_enabled)
        VALUES ('prod_duration','Duration','duration','active','100','100',0);
        INSERT INTO tasks(id,product_id,kind,name,description,status,autostart,created_at,updated_at,completed_at,pr_url)
        VALUES ('task_duration_root','prod_duration','chore','Duration root','','done',0,'100','100','\(now)','https://github.com/example/boss/pull/1');
        INSERT INTO pr_family_outcomes(work_item_id,opened_at,first_driver,baseline_head,first_head,first_ci,merged_at)
        VALUES ('task_duration_root',\(now - 9_000),'claude','base','head','success',\(now - 2_500));

        INSERT INTO work_executions(id,work_item_id,kind,status,repo_remote_url,created_at,started_at,finished_at,driver,model,effort_level,host_id,pr_url,experiment_arms)
        VALUES
          ('exec_complete','task_duration_root','chore_implementation','completed','','\(now - 7_200)','\(now - 7_200)','\(now - 6_000)','claude','opus','high','local','https://github.com/example/boss/pull/1','{"alpha":"treatment"}'),
          ('exec_partial','task_duration_root','chore_implementation','completed','','\(now - 5_400)','\(now - 5_400)','\(now - 4_200)','claude','opus','high','local','https://github.com/example/boss/pull/1','{"alpha":"treatment"}'),
          ('exec_missing','task_duration_root','chore_implementation','completed','','\(now - 3_600)','\(now - 3_600)','\(now - 3_000)','claude','opus','high','local','https://github.com/example/boss/pull/1','{"alpha":"treatment"}');

        INSERT INTO work_runs(id,execution_id,agent_id,status,created_at,started_at,finished_at,host_id,model,agent_active_ms)
        VALUES
          ('run_complete','exec_complete','worker','completed','\(now - 7_200)','\(now - 7_200)','\(now - 6_000)','local','claude-opus-5-5',120000),
          ('run_partial','exec_partial','worker','completed','\(now - 5_400)','\(now - 5_400)','\(now - 4_200)','local','claude-opus-5-5',60000),
          ('run_missing','exec_missing','worker','completed','\(now - 3_600)','\(now - 3_600)','\(now - 3_000)','local','claude-opus-5-5',NULL);

        INSERT INTO run_turn_timing_captures(run_id,subagents_incomplete,recorded_at)
        VALUES ('run_complete',0,'\(now)');
        INSERT INTO run_turn_timings(run_id,transcript_scope,turn_id,provider,is_nested,status,duration_ms,duration_source,recorded_at)
        VALUES ('run_complete','','turn1','claude',0,'closed_measured',120000,'native','\(now)');

        INSERT OR REPLACE INTO metadata(key,value) VALUES ('execution_guardrails_since','\(now - 10_000)');
        INSERT INTO execution_declared_waits(id,execution_id,generation,reason,declared_at,expires_at,granted_secs,state)
        VALUES ('wait_duration','exec_partial',1,'CI wait',\(now - 5_200),\(now - 5_100),100,'expired');
        INSERT INTO execution_guardrail_events(id,event_key,execution_id,event_kind,occurred_at,observed_at)
        VALUES
          ('event_reap','event_reap','exec_partial','stale_reap',\(now - 5_000),\(now - 5_000)),
          ('event_wait','event_wait','exec_partial','wait_expired',\(now - 5_000),\(now - 5_000));
        """
    }

    private func iso8601(_ epoch: Int64) -> String {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime]
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        return formatter.string(from: Date(timeIntervalSince1970: TimeInterval(epoch)))
    }

    private func reportObject(_ data: Data) throws -> [String: Any] {
        let value = try JSONSerialization.jsonObject(with: data)
        let object = try XCTUnwrap(value as? [String: Any])
        return try XCTUnwrap(object["report"] as? [String: Any])
    }

    private func runCLI(_ arguments: [String], socket: String) throws -> Data {
        let environment = ProcessInfo.processInfo.environment
        let runfiles = try XCTUnwrap(environment["TEST_SRCDIR"])
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "\(runfiles)/_main/tools/boss/cli/boss")
        process.arguments = arguments
        var childEnvironment = environment
        childEnvironment["BOSS_SOCKET_PATH"] = socket
        for key in [
            "BOSS_EVENTS_SOCKET",
            "BOSS_DB_PATH",
            "BOSS_PID_PATH",
            "BOSS_CONTROL_TOKEN_PATH",
            "BOSS_ENGINE_CONTROL_TOKEN_PATH",
        ] {
            childEnvironment.removeValue(forKey: key)
        }
        process.environment = childEnvironment
        let stdout = Pipe()
        let stderr = Pipe()
        process.standardOutput = stdout
        process.standardError = stderr
        try process.run()
        let output = stdout.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        let errorText = String(
            data: stderr.fileHandleForReading.readDataToEndOfFile(),
            encoding: .utf8
        ) ?? ""
        guard process.terminationStatus == 0 else {
            throw NSError(domain: "TokenUsageDurationCLI", code: Int(process.terminationStatus), userInfo: [
                NSLocalizedDescriptionKey: "\(arguments.joined(separator: " ")) failed: \(errorText)",
            ])
        }
        return output
    }

    private func wait(
        _ label: @autoclosure () -> String,
        line: UInt = #line,
        until predicate: () -> Bool
    ) async throws {
        let deadline = Date().addingTimeInterval(60)
        while !predicate(), Date() < deadline {
            try await Task.sleep(for: .milliseconds(20))
        }
        guard predicate() else {
            throw NSError(domain: "TokenUsageDurationIntegration", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "\(label()) (line \(line)); \(fixture?.rowStates() ?? "no fixture")",
            ])
        }
    }
}