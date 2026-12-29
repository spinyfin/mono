#if os(macOS)
import AppKit
import Darwin
import SwiftUI
import Textual
import XCTest

@testable import BossIOS

/// Verifies that Textual's balanced pairwise `Text` joining prevents stack
/// overflow on a ~1 MB main-thread stack (matching the ~1008 KB iOS Thread 0
/// stack) and that select-all, copy, styling, link click targets, and
/// attachment placement stay intact for 0, 1, 2, 3, and many runs.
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

    @MainActor
    private static func host(
        _ markdown: String,
        width: CGFloat = 390,
        opened: OpenURLRecorder = OpenURLRecorder(),
        file: StaticString = #filePath,
        line: UInt = #line
    ) -> HostedMarkdownWindow.Document {
        HostedMarkdownWindow.host(
            ChatMarkdownText(text: markdown)
                .frame(width: width, alignment: .leading)
                .padding(16)
                .textual.imageAttachmentLoader(StubInlineAttachmentLoader())
                .environment(\.openURL, opened.action),
            width: width,
            file: file,
            line: line
        )
    }

    @MainActor
    private static func selectionHosts(in root: NSView) -> [any TextualSelectionHost] {
        HostedMarkdownWindow.descendants(of: root, as: (any TextualSelectionHost).self)
    }

    /// Child-process entry point executed with a real ~1 MB Thread 0 stack
    /// (`ulimit -s 1024`).
    @MainActor
    func testChildRenderOnOneMegabyteStack() throws {
        let env = ProcessInfo.processInfo.environment
        try XCTSkipUnless(
            env["BOSS_RUN_STACK_PROBE"] == "1",
            "Spawned by the 1 MB stack parent with BOSS_RUN_STACK_PROBE=1")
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
        fputs("BOSS_STACK_PROBE_COMPLETE mode=\(mode) count=\(count)\n", stderr)
        fflush(stderr)
    }

    private func runOnOneMegabyteStack(mode: String, count: Int) -> (
        status: Int32, reason: Process.TerminationReason, output: String
    ) {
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
        XCTAssertTrue(
            flags.output.contains("BOSS_STACK_PROBE_COMPLETE mode=flags count=158"),
            "Feature-flags child did not report completion:\n\(flags.output)")

        let many = runOnOneMegabyteStack(mode: "segments", count: 2000)
        XCTAssertEqual(many.reason, .exit, "2000 styled segments crashed:\n\(many.output)")
        XCTAssertEqual(many.status, 0, "2000 styled segments failed:\n\(many.output)")
        XCTAssertTrue(
            many.output.contains("BOSS_STACK_PROBE_COMPLETE mode=segments count=2000"),
            "2000-segment child did not report completion:\n\(many.output)")
    }

    @MainActor
    func testTextOrderStylingLinksAndCopyForZeroOneTwoThreeAndManyRuns() throws {
        struct Case {
            var markdown: String
            var expectedPlain: String
            var htmlFragments: [String]
            var linkURLs: [URL]
            var styles: [ExpectedStyle]
        }

        let cases: [Case] = [
            Case(markdown: "", expectedPlain: "", htmlFragments: [], linkURLs: [], styles: []),
            Case(
                markdown: "single",
                expectedPlain: "single",
                htmlFragments: ["single"],
                linkURLs: [],
                styles: [ExpectedStyle(token: "single")]
            ),
            Case(
                markdown: "plain `code`",
                expectedPlain: "plain code",
                htmlFragments: [],
                linkURLs: [],
                styles: [
                    ExpectedStyle(token: "plain"),
                    ExpectedStyle(token: "code", code: true),
                ]
            ),
            // Exactly three Text runs: plain, inline code, trailing plain.
            Case(
                markdown: "plain `code` tail",
                expectedPlain: "plain code tail",
                htmlFragments: [],
                linkURLs: [],
                styles: [
                    ExpectedStyle(token: "plain"),
                    ExpectedStyle(token: "code", code: true),
                    ExpectedStyle(token: "tail"),
                ]
            ),
            Case(
                markdown: "plain `code` **bold**",
                expectedPlain: "plain code bold",
                htmlFragments: [],
                linkURLs: [],
                styles: [
                    ExpectedStyle(token: "plain"),
                    ExpectedStyle(token: "code", code: true),
                    ExpectedStyle(token: "bold", bold: true),
                ]
            ),
            Case(
                markdown: "start `mid` **strong** [target](https://example.com/item) end",
                expectedPlain: "start mid strong target end",
                htmlFragments: [#"<a href="https://example.com/item">"#],
                linkURLs: [URL(string: "https://example.com/item")!],
                styles: [
                    ExpectedStyle(token: "start"),
                    ExpectedStyle(token: "mid", code: true),
                    ExpectedStyle(token: "strong", bold: true),
                    ExpectedStyle(
                        token: "target", link: URL(string: "https://example.com/item")!),
                    ExpectedStyle(token: "end"),
                ]
            ),
        ]

        for testCase in cases {
            let opened = OpenURLRecorder()
            let hosted = Self.host(testCase.markdown, opened: opened)
            defer { hosted.window.contentView = nil }
            let hosts = Self.selectionHosts(in: hosted.hosting)
            if testCase.expectedPlain.isEmpty {
                let text = hosts.compactMap { host -> String? in
                    hosted.window.makeFirstResponder(host)
                    host.selectAll(nil)
                    return host.selectedPlainText
                }.joined()
                XCTAssertEqual(text, "", "empty markdown should select no text")
                continue
            }

            let host = try XCTUnwrap(
                hosts.first, "Missing selection host for '\(testCase.markdown)'")
            hosted.window.makeFirstResponder(host)
            host.selectAll(nil)
            XCTAssertEqual(
                host.selectedPlainText, testCase.expectedPlain,
                "plain text for '\(testCase.markdown)'")
            let attributed = try XCTUnwrap(
                host.selectedAttributedText, "attributed text for '\(testCase.markdown)'")
            try assertRunStyles(attributed, testCase.styles, label: testCase.markdown)
            let html = try XCTUnwrap(host.selectedHTML, "HTML for '\(testCase.markdown)'")
            for fragment in testCase.htmlFragments {
                XCTAssertTrue(
                    html.contains(fragment),
                    "HTML for '\(testCase.markdown)' missing \(fragment): \(html)")
            }
            XCTAssertEqual(
                host.selectedLinkURLs, testCase.linkURLs,
                "selection link URLs for '\(testCase.markdown)'")
            try assertCopiedSelection(
                host, expectedPlain: testCase.expectedPlain, htmlFragments: testCase.htmlFragments)
            if let url = testCase.linkURLs.first {
                try clickLink(
                    url, in: host, window: hosted.window, opened: opened,
                    label: testCase.markdown)
            }
        }

        let manyMarkdown = Self.styledParagraph(segments: 200)
        let opened = OpenURLRecorder()
        let hosted = Self.host(manyMarkdown, opened: opened)
        defer { hosted.window.contentView = nil }
        let host = try XCTUnwrap(Self.selectionHosts(in: hosted.hosting).first)
        hosted.window.makeFirstResponder(host)
        host.selectAll(nil)
        let selected = try XCTUnwrap(host.selectedPlainText)
        let attributed = try XCTUnwrap(host.selectedAttributedText)
        let html = try XCTUnwrap(host.selectedHTML)
        var lastIndex = selected.startIndex
        var expectedLinks: [URL] = []
        var expectedStyles: [ExpectedStyle] = []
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
            switch i % 4 {
            case 1:
                expectedStyles.append(ExpectedStyle(token: token, code: true))
            case 2:
                expectedStyles.append(ExpectedStyle(token: token, bold: true))
            case 3:
                let href = "https://example.com/\(i)"
                XCTAssertTrue(
                    html.contains(#"<a href="\#(href)">"#),
                    "many-run HTML missing href \(href)")
                let url = URL(string: href)!
                expectedLinks.append(url)
                expectedStyles.append(ExpectedStyle(token: token, link: url))
            default:
                expectedStyles.append(ExpectedStyle(token: token))
            }
        }
        try assertRunStyles(attributed, expectedStyles, label: "200 styled segments")
        XCTAssertEqual(host.selectedLinkURLs, expectedLinks)
        try assertCopiedSelection(
            host, expectedPlain: selected,
            htmlFragments: [
                #"<a href="https://example.com/3">"#,
                #"<a href="https://example.com/199">"#,
            ])
        try clickLink(
            URL(string: "https://example.com/3")!, in: host, window: hosted.window,
            opened: opened, label: "many-run link3")
    }

    @MainActor
    func testInlineAttachmentAndLinkPreserveOrderAndSelection() throws {
        let markdown =
            "Before ![icon](https://example.com/icon.png) and [docs](https://example.com/docs) after"
        let opened = OpenURLRecorder()
        let hosted = Self.host(markdown, opened: opened)
        defer { hosted.window.contentView = nil }
        let host = try XCTUnwrap(Self.selectionHosts(in: hosted.hosting).first)
        try waitForAttachmentToken("STUB_ICON", in: host, window: hosted.window, hosting: hosted.hosting)
        hosted.window.makeFirstResponder(host)
        host.selectAll(nil)
        let selected = try XCTUnwrap(host.selectedPlainText)
        let beforeRange = try XCTUnwrap(selected.range(of: "Before"))
        let iconRange = try XCTUnwrap(selected.range(of: "STUB_ICON"))
        let andRange = try XCTUnwrap(selected.range(of: "and"))
        let docsRange = try XCTUnwrap(selected.range(of: "docs"))
        let afterRange = try XCTUnwrap(selected.range(of: "after"))
        XCTAssertLessThan(beforeRange.upperBound, iconRange.lowerBound)
        XCTAssertLessThan(iconRange.upperBound, andRange.lowerBound)
        XCTAssertLessThan(andRange.upperBound, docsRange.lowerBound)
        XCTAssertLessThan(docsRange.upperBound, afterRange.lowerBound)
        XCTAssertEqual(host.selectedLinkURLs, [URL(string: "https://example.com/docs")!])
        let html = try XCTUnwrap(host.selectedHTML)
        XCTAssertTrue(html.contains("STUB_ICON"), "copied HTML should keep the attachment placeholder")
        XCTAssertTrue(html.contains(#"<a href="https://example.com/docs">"#), html)
        try clickLink(
            URL(string: "https://example.com/docs")!, in: host, window: hosted.window,
            opened: opened, label: "attachment paragraph")
    }

    @MainActor
    private func waitForAttachmentToken(
        _ token: String,
        in host: any TextualSelectionHost,
        window: NSWindow,
        hosting: NSView,
        file: StaticString = #filePath,
        line: UInt = #line
    ) throws {
        let deadline = Date().addingTimeInterval(2)
        while Date() < deadline {
            window.makeFirstResponder(host)
            host.selectAll(nil)
            if host.selectedPlainText?.contains(token) == true {
                return
            }
            HostedMarkdownWindow.settle(hosting, iterations: 1, interval: 0.05)
        }
        XCTFail(
            "attachment token '\(token)' did not resolve; selected=\(host.selectedPlainText ?? "nil")",
            file: file, line: line)
    }

    @MainActor
    private func assertRunStyles(
        _ attributed: NSAttributedString,
        _ expected: [ExpectedStyle],
        label: String,
        file: StaticString = #filePath,
        line: UInt = #line
    ) throws {
        let ns = attributed.string as NSString
        for style in expected {
            let range = ns.range(of: style.token)
            XCTAssertNotEqual(
                range.location, NSNotFound, "\(label): missing token \(style.token)",
                file: file, line: line)
            guard range.location != NSNotFound else { continue }
            let attrs = attributed.attributes(at: range.location, effectiveRange: nil)
            let intent = attrs[.inlinePresentationIntent] as? InlinePresentationIntent
            let font = attrs[.font] as? NSFont
            let traits = font?.fontDescriptor.symbolicTraits ?? []
            let fontName = font?.fontName ?? ""
            let familyName = font?.familyName ?? ""
            let isCode =
                intent?.contains(.code) == true
                || font?.isFixedPitch == true
                || fontName.localizedCaseInsensitiveContains("Mono")
                || familyName.localizedCaseInsensitiveContains("Mono")
            let isBold =
                intent?.contains(.stronglyEmphasized) == true
                || traits.contains(.bold)
            let link = attrs[.link] as? URL
            if style.code {
                XCTAssertTrue(
                    isCode,
                    "\(label): '\(style.token)' should be inline code; attrs=\(attrs)",
                    file: file, line: line)
            }
            if style.bold {
                XCTAssertTrue(
                    isBold,
                    "\(label): '\(style.token)' should be bold; attrs=\(attrs)",
                    file: file, line: line)
            }
            if let expectedLink = style.link {
                XCTAssertEqual(
                    link, expectedLink,
                    "\(label): '\(style.token)' link",
                    file: file, line: line)
            }
        }
    }

    @MainActor
    private func assertCopiedSelection(
        _ host: any TextualSelectionHost,
        expectedPlain: String,
        htmlFragments: [String],
        file: StaticString = #filePath,
        line: UInt = #line
    ) throws {
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        host.copySelection(to: pasteboard)
        XCTAssertEqual(
            pasteboard.string(forType: .string), expectedPlain, "copied plain text",
            file: file, line: line)
        let copiedHTML = try XCTUnwrap(
            pasteboard.string(forType: .html), "copied HTML", file: file, line: line)
        XCTAssertEqual(copiedHTML, host.selectedHTML, "copy HTML should match selectedHTML")
        for fragment in htmlFragments {
            XCTAssertTrue(
                copiedHTML.contains(fragment),
                "copied HTML missing \(fragment): \(copiedHTML)",
                file: file, line: line)
        }
    }

    @MainActor
    private func clickLink(
        _ url: URL,
        in host: any TextualSelectionHost,
        window: NSWindow,
        opened: OpenURLRecorder,
        label: String,
        file: StaticString = #filePath,
        line: UInt = #line
    ) throws {
        let point = try XCTUnwrap(
            firstPoint(in: host, matching: url),
            "no LinkAttribute hit-test for \(url) in \(label)",
            file: file, line: line)
        opened.urls.removeAll()
        let locationInWindow = host.convert(point, to: nil)
        let event = try XCTUnwrap(
            NSEvent.mouseEvent(
                with: .leftMouseDown,
                location: locationInWindow,
                modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: 1,
                clickCount: 1,
                pressure: 1
            ),
            "could not synthesize mouseDown for \(url)",
            file: file, line: line)
        host.mouseDown(with: event)
        XCTAssertEqual(opened.urls, [url], "openURL click target for \(label)", file: file, line: line)
    }

    @MainActor
    private func firstPoint(in host: any TextualSelectionHost, matching url: URL) -> NSPoint? {
        let step: CGFloat = 3
        var y = host.bounds.minY + 1
        while y < host.bounds.maxY {
            var x = host.bounds.minX + 1
            while x < host.bounds.maxX {
                let point = NSPoint(x: x, y: y)
                if host.linkURL(at: point) == url {
                    return point
                }
                x += step
            }
            y += step
        }
        return nil
    }
}

private struct ExpectedStyle {
    var token: String
    var code: Bool = false
    var bold: Bool = false
    var link: URL? = nil
}

/// Records `OpenURLAction` destinations from injected SwiftUI environment.
@MainActor
final class OpenURLRecorder {
    var urls: [URL] = []

    var action: OpenURLAction {
        OpenURLAction { [self] url in
            urls.append(url)
            return .handled
        }
    }
}

private struct StubInlineAttachment: Attachment {
    var description: String { "STUB_ICON" }

    var body: some View {
        Color.red.frame(width: 12, height: 12)
    }

    func sizeThatFits(
        _: ProposedViewSize, in _: TextEnvironmentValues
    ) -> CGSize {
        CGSize(width: 12, height: 12)
    }
}

private struct StubInlineAttachmentLoader: AttachmentLoader {
    func attachment(
        for _: URL,
        text _: String,
        environment _: ColorEnvironmentValues
    ) async throws -> StubInlineAttachment {
        StubInlineAttachment()
    }
}
#endif
