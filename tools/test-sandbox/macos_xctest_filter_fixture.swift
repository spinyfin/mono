import XCTest

/// Fixture bundle for `macos_xctest_filter_guard_test.sh`.
///
/// The class and method names are chosen so a class filter, a method filter,
/// and a comma-separated pair select known subsets. `FailTests.testFails`
/// fails only when `MONO_XCTEST_FIXTURE_FAIL=1`, so an unfiltered run of this
/// bundle can still succeed.
final class AlphaTests: XCTestCase {
    func testOne() {}

    func testTwo() {}
}

final class BetaTests: XCTestCase {
    func testOnly() {}
}

final class FailTests: XCTestCase {
    func testFails() {
        if ProcessInfo.processInfo.environment["MONO_XCTEST_FIXTURE_CRASH"] == "1" {
            fatalError("intentional fixture crash")
        }
        if ProcessInfo.processInfo.environment["MONO_XCTEST_FIXTURE_FAIL"] == "1" {
            XCTFail("intentional fixture failure")
        }
    }
}
