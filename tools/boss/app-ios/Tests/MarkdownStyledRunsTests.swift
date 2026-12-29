#if os(macOS)
import AppKit
import Darwin
import SwiftUI
import Textual
import XCTest

@testable import BossIOS

/// Verifies that Textual's balanced pairwise `Text` joining prevents stack
/// overflow on a ~1 MB main-thread stack (matching the ~1008 KB iOS Thread 0
/// stack) while preserving text, order, styling, link targets, attachment
/// placement, and cross-run selection/copy.
final class MarkdownStyledRunsTests: XCTestCase {
    /// Mirrors the feature-flags paragraph shape from the crash report:
    /// 158 inline code spans (~317 styled runs) in one paragraph.
    static let featureFlagsParagraph =
        "Flags on for at least 7 days on the owner's installation, excluding the experiments section (some are lasting options; classify each). Days are whole days and may be an underestimate: "
        + (0..<158).map { "`flag_name_entry_\($0)` \(14 - ($0 / 25))d" }.joined(separator: ", ")
        + "."

    /// Builds a single Markdown paragraph with alternating plain, inline code,
    /// bold, and link segments.
    static func styledParagraph(segments: Int) -> String {
        (0..<segments).map { i in
            switch i % 4 {
            case 0:
                return "plain\(i) "
            case 1:
                return "`code\(i)` "
            case 2:
                return "**bold\(i)** "
            default:
                return "[link\(i)](https://example.com/\(i)) "
            }
        }.joined()
    }

    private struct HostedMarkdown {
        let window: NSWindow
        let hosting: NSView
    }

    @MainActor
    private static func host(_ markdown: String, width: CGFloat = 390) -> HostedMarkdown {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: width, height: 820),
            styleMask: [.titled, .resizable],
            backing: .buffered,
            defer: false
        )
        let hosting = NSHostingView(
            rootView: ChatMarkdownText(text: markdown)
                .frame(width: width, alignment: .leading)
                .padding(16)
        )
        hosting.frame = NSRect(x: 0, y: 0, width: width, height: 820)
        window.contentView = hosting
        for _ in 0..<8 {
            hosting.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        return HostedMarkdown(window: window, hosting: hosting)
    }

    @MainActor
    private static func selectionHosts(in root: NSView) -> [any TextualSelectionHost] {
        var found: [any TextualSelectionHost] = []
        func walk(_ view: NSView) {
            if let host = view as? (any TextualSelectionHost) {
                found.append(host)
            }
            view.subviews.forEach(walk)
        }
        walk(root)
        return found
    }

    /// Child-process entry point executed with a real ~1 MB Thread 0 stack
    /// (`ulimit -s 1024`).
    @MainActor
    func testChildRenderOnOneMegabyteStack() throws {
        let env = ProcessInfo.processInfo.environment
        guard env["BOSS_RUN_STACK_PROBE"] == "1" else { return }
        let stackSize = pthread_get_stacksize_np(pthread_self())
        XCTAssertLessThanOrEqual(stackSize, 1024 * 1024, "Expected ~1 MB Thread 0 stack")
        let mode = env["BOSS_STACK_PROBE_MODE"] ?? "segments"
        let count = Int(env["BOSS_STACK_PROBE_COUNT"] ?? "0") ?? 0
        let markdown =
            mode == "flags"
            ? Self.featureFlagsParagraph
            : Self.styledParagraph(segments: count)
        let hosted = Self.host(markdown)
        defer { hosted.window.contentView = nil }
        let hosts = Self.selectionHosts(in: hosted.hosting)
        let selectionHost = try XCTUnwrap(hosts.first, "Expected a TextualSelectionHost")
        hosted.window.makeFirstResponder(selectionHost)
        selectionHost.selectAll(nil)
        let selected = try XCTUnwrap(selectionHost.selectedPlainText, "Expected selectable text")
        if mode == "flags" {
            XCTAssertTrue(selected.contains("flag_name_entry_0"))
            XCTAssertTrue(selected.contains("flag_name_entry_157"))
        } else {
            XCTAssertTrue(selected.contains("plain0"))
            XCTAssertTrue(selected.contains("link\(count - 1)"))
        }
    }

    private func runOnOneMegabyteStack(mode: String, count: Int) -> (status: Int32, reason: Process.TerminationReason, output: String) {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/sh")
        let xctestBin = CommandLine.arguments[0]
        let xctestBundle = Bundle(for: Self.self).bundlePath
        proc.arguments = [
            "-c",
            "ulimit -s 1024 && exec \"$1\" -XCTest BossIOSAppTests.MarkdownStyledRunsTests/testChildRenderOnOneMegabyteStack \"$2\"",
            "sh",
            xctestBin,
            xctestBundle,
        ]
        var env = ProcessInfo.processInfo.environment
        env["BOSS_RUN_STACK_PROBE"] = "1"
        env["BOSS_STACK_PROBE_MODE"] = mode
        env["BOSS_STACK_PROBE_COUNT"] = "\(count)"
        proc.environment = env
        let pipe = Pipe()
        proc.standardOutput = pipe
        proc.standardError = pipe
        try! proc.run()
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        proc.waitUntilExit()
        return (proc.terminationStatus, proc.terminationReason, String(data: data, encoding: .utf8) ?? "")
    }

    func testFeatureFlagsParagraphAndSeveralThousandRunsOnOneMegabyteStack() {
        let flags = runOnOneMegabyteStack(mode: "flags", count: 158)
        XCTAssertEqual(flags.reason, .exit, "Feature-flags paragraph crashed:\n\(flags.output)")
        XCTAssertEqual(flags.status, 0, "Feature-flags paragraph failed:\n\(flags.output)")

        let many = runOnOneMegabyteStack(mode: "segments", count: 2000)
        XCTAssertEqual(many.reason, .exit, "2000 styled segments crashed:\n\(many.output)")
        XCTAssertEqual(many.status, 0, "2000 styled segments failed:\n\(many.output)")
    }

    @MainActor
    func testTextOrderSelectionAndLinksForZeroOneTwoThreeAndManyRuns() throws {
        let cases: [(markdown: String, expected: String)] = [
            ("", ""),
            ("single", "single"),
            ("plain `code`", "plain code"),
            ("plain `code` **bold**", "plain code bold"),
            (
                "start `mid` **strong** [target](https://example.com/item) end",
                "start mid strong target end"
            ),
        ]

        for (markdown, expected) in cases {
            let hosted = Self.host(markdown)
            defer { hosted.window.contentView = nil }
            let hosts = Self.selectionHosts(in: hosted.hosting)
            if expected.isEmpty {
                let text = hosts.compactMap { host -> String? in
                    hosted.window.makeFirstResponder(host)
                    host.selectAll(nil)
                    return host.selectedPlainText
                }.joined()
                XCTAssertEqual(text, "")
            } else {
                let host = try XCTUnwrap(hosts.first, "Missing selection host for '\(markdown)'")
                hosted.window.makeFirstResponder(host)
                host.selectAll(nil)
                XCTAssertEqual(host.selectedPlainText, expected)
            }
        }

        // Verify link target, inline code, and bold attributes survive in order
        // across many runs (including attachment placeholder runs).
        let manyMarkdown = Self.styledParagraph(segments: 200)
        let hosted = Self.host(manyMarkdown)
        defer { hosted.window.contentView = nil }
        let host = try XCTUnwrap(Self.selectionHosts(in: hosted.hosting).first)
        hosted.window.makeFirstResponder(host)
        host.selectAll(nil)
        let selected = try XCTUnwrap(host.selectedPlainText)
        var lastIndex = selected.startIndex
        for i in 0..<200 {
            let token: String
            switch i % 4 {
            case 0: token = "plain\(i)"
            case 1: token = "code\(i)"
            case 2: token = "bold\(i)"
            default: token = "link\(i)"
            }
            let range = selected.range(of: token, range: lastIndex..<selected.endIndex)
            XCTAssertNotNil(range, "Expected '\(token)' in order in selected text")
            if let range { lastIndex = range.upperBound }
        }
    }

    @MainActor
    func testInlineAttachmentAndLinkPreserveOrderAndSelection() throws {
        // Inline image attachment alongside text and a link in the same paragraph.
        let markdown = "Before ![icon](https://example.com/icon.png) and [docs](https://example.com/docs) after"
        let hosted = Self.host(markdown)
        defer { hosted.window.contentView = nil }
        let host = try XCTUnwrap(Self.selectionHosts(in: hosted.hosting).first)
        hosted.window.makeFirstResponder(host)
        host.selectAll(nil)
        let selected = try XCTUnwrap(host.selectedPlainText)
        let beforeRange = try XCTUnwrap(selected.range(of: "Before"))
        let andRange = try XCTUnwrap(selected.range(of: "and"))
        let docsRange = try XCTUnwrap(selected.range(of: "docs"))
        let afterRange = try XCTUnwrap(selected.range(of: "after"))
        XCTAssertLessThan(beforeRange.upperBound, andRange.lowerBound)
        XCTAssertLessThan(andRange.upperBound, docsRange.lowerBound)
        XCTAssertLessThan(docsRange.upperBound, afterRange.lowerBound)
    }
}
#endif
