import XCTest

extension XCTestCase {
    /// Runs a throwing test body and fails the test with the error it throws.
    ///
    /// Call this from a test method that does not itself throw. XCTest reports
    /// a test method that throws with the last Swift error thrown before the
    /// method returned, which need not be the error that left it: XCTest
    /// watches every throw and keeps the newest. Apple's frameworks throw and
    /// catch errors of their own in ordinary operation. Releasing a window is
    /// one case: every gesture recognizer in it that is still idle throws
    /// `InvalidTransition`, and AppKit catches it. A test that hosts a window
    /// and then throws is therefore reported with that error, and its own is
    /// lost. Recording the body's error here leaves XCTest nothing to choose.
    @MainActor
    public func reportingThrownError(
        file: StaticString = #filePath,
        line: UInt = #line,
        _ body: () async throws -> Void
    ) async {
        do {
            try await body()
        } catch {
            let location = XCTSourceCodeLocation(filePath: "\(file)", lineNumber: Int(line))
            record(XCTIssue(
                type: .thrownError,
                compactDescription: "threw error \"\(error)\"",
                sourceCodeContext: XCTSourceCodeContext(location: location),
                associatedError: error
            ))
        }
    }
}
