import EngineFixtureReadiness
import Foundation
import SQLite3
import XCTest

final class NavigatorEngineFixture {
    let socket: String
    private let db: String
    private let logPath: String
    private let process = Process()
    private let log: FileHandle
    private let stdout: FileHandle

    init() throws {
        let env = ProcessInfo.processInfo.environment
        let root = try XCTUnwrap(env["TEST_TMPDIR"])
        let runfiles = try XCTUnwrap(env["TEST_SRCDIR"])
        socket = "\(root)/navigator.sock"
        db = "\(root)/navigator.db"
        logPath = "\(root)/navigator-engine.log"
        FileManager.default.createFile(atPath: logPath, contents: nil)
        log = try FileHandle(forWritingTo: URL(fileURLWithPath: logPath))
        let output = Pipe()
        process.executableURL = URL(fileURLWithPath: "\(runfiles)/_main/tools/boss/engine/core/engine_fixture_test")
        process.arguments = ["--socket-path", socket]
        var environment = env
        for key in ["BOSS_EVENTS_SOCKET", "BOSS_DB_PATH", "BOSS_PID_PATH", "BOSS_CONTROL_TOKEN_PATH"] {
            environment.removeValue(forKey: key)
        }
        process.environment = environment
        process.standardOutput = output
        process.standardError = log
        try process.run()
        stdout = output.fileHandleForReading
        try output.fileHandleForWriting.close()
        do {
            try EngineFixtureReadiness.waitForListening(socket: socket, output: stdout)
        } catch {
            // init throws, so the caller never gets a fixture whose defer can
            // stop the process. Tear down here before wrapping the error.
            stop()
            let logText = (try? String(contentsOfFile: logPath, encoding: .utf8)) ?? "engine log unavailable"
            throw NSError(domain: "NavigatorFixture", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "\(error.localizedDescription): \(logText)",
            ])
        }
    }

    func stop() {
        if process.isRunning { process.terminate() }
        process.waitUntilExit()
        try? stdout.close()
        try? log.close()
    }

    /// Applies one step of the scenario as a single transaction. The engine
    /// is live and its recovery passes read this database at any moment; with
    /// each statement committing on its own they could see a half-built step,
    /// such as an active task whose execution and run are not inserted yet,
    /// which is exactly the state those passes exist to repair.
    func sql(_ statements: String) throws {
        try connection { connection in
            // A failed step leaves its transaction open; closing discards it.
            guard sqlite3_exec(connection, "BEGIN IMMEDIATE;\n\(statements)\n;COMMIT;", nil, nil, nil) == SQLITE_OK else {
                throw NSError(domain: "NavigatorFixtureSQL", code: 1, userInfo: [
                    NSLocalizedDescriptionKey: String(cString: sqlite3_errmsg(connection)),
                ])
            }
        }
    }

    func scalar(_ sql: String) throws -> String? {
        try connection { connection in
            var statement: OpaquePointer?
            guard sqlite3_prepare_v2(connection, sql, -1, &statement, nil) == SQLITE_OK else {
                throw NSError(domain: "NavigatorFixtureSQL", code: 2)
            }
            defer { sqlite3_finalize(statement) }
            guard sqlite3_step(statement) == SQLITE_ROW, let text = sqlite3_column_text(statement, 0) else { return nil }
            return String(cString: text)
        }
    }

    func rowStates() -> String {
        ["tasks", "work_executions", "work_runs"].map { table in
            let states = try? scalar("SELECT group_concat(id||'='||status,' ') FROM (SELECT id,status FROM \(table) ORDER BY id)")
            return "\(table)[\(states ?? "none")]"
        }.joined(separator: " ")
    }

    /// The engine's warnings and whatever it logged about the fixture's rows.
    func printRelevantEngineLog() {
        guard let text = try? String(contentsOfFile: logPath, encoding: .utf8) else {
            return print("navigator engine log unavailable")
        }
        let relevant = text.split(separator: "\n").filter { line in
            ["WARN", "ERROR", "task_nav", "nav-"].contains { line.contains($0) }
        }
        print("navigator engine log: \(relevant.count) relevant lines, last \(min(relevant.count, 40)) shown")
        relevant.suffix(40).forEach { print("  \($0.prefix(400))") }
    }

    private func connection<T>(_ body: (OpaquePointer) throws -> T) throws -> T {
        var connection: OpaquePointer?
        guard sqlite3_open_v2(db, &connection, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let connection else {
            throw NSError(domain: "NavigatorFixtureSQL", code: 3)
        }
        defer { sqlite3_close(connection) }
        sqlite3_busy_timeout(connection, 5000)
        return try body(connection)
    }
}
