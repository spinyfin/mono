import AppKit
import SwiftUI
import ThrownErrorReporting
import XCTest

/// Each test throws one error from its body and then has something else throw
/// and catch another before the body returns. The body's error must be the
/// failure reported. XCTest alone reports the later error for a test method
/// that throws.
@MainActor
final class ThrownErrorReportingTests: XCTestCase {
    private struct BodyError: Error {}
    private struct CaughtElsewhere: Error {}

    func testReportsBodyErrorWhenAnotherErrorIsThrownAndCaughtAfterIt() async {
        expectBodyErrorAsTheFailure()
        await reportingThrownError {
            defer { _ = try? Self.throwCaughtElsewhere() }
            try await Self.throwBodyError()
        }
    }

    /// The order that hid the board responsiveness test's own failure: the
    /// body's error unwinds through the release of its window, and each idle
    /// gesture recognizer in the window throws `InvalidTransition` inside AppKit.
    func testReportsBodyErrorWhenItsWindowIsReleasedAfterIt() async {
        expectBodyErrorAsTheFailure()
        await reportingThrownError {
            let host = NSHostingView(rootView: Text("card").textSelection(.enabled).onTapGesture {})
            host.frame = NSRect(x: 0, y: 0, width: 200, height: 100)
            let window = NSWindow(contentRect: host.frame, styleMask: [.titled, .closable, .resizable],
                                  backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            window.contentView = host
            defer { window.close() }
            host.layoutSubtreeIfNeeded()
            try await Self.throwBodyError()
        }
    }

    private func expectBodyErrorAsTheFailure() {
        let options = XCTExpectedFailure.Options()
        options.issueMatcher = { $0.associatedError is BodyError }
        XCTExpectFailure("the body's own error is the failure reported", options: options)
    }

    private static func throwBodyError() async throws {
        try await Task.sleep(for: .milliseconds(20))
        throw BodyError()
    }

    private static func throwCaughtElsewhere() throws {
        throw CaughtElsewhere()
    }
}
