import Foundation

/// Settings for `component_capture --attach`.
struct ComponentCaptureAttachOptions: Equatable, Sendable {
    var captionPrefix: String?
    /// Render and print everything, but never run `boss attach`.
    var dryRun: Bool
}

/// One rendered PNG and the caption it is attached under.
struct ComponentCaptureAttachment: Equatable, Sendable {
    var path: String
    var caption: String
}

struct ComponentCaptureAttachError: Error, CustomStringConvertible, Equatable {
    var description: String
}

/// Attach mode: derive a caption per render, hand each PNG to `boss attach`,
/// and build the PR-body block that lists the captions.
enum ComponentCaptureAttach {
    /// Captions for `jobs`, rejecting a plan whose images could not be told
    /// apart. Runs before rendering so a bad plan costs nothing.
    static func attachments(
        for jobs: [ComponentCaptureJob],
        prefix: String?
    ) throws -> [ComponentCaptureAttachment] {
        var paths = Set<String>()
        var captions = Set<String>()
        return try jobs.map { job in
            let caption = caption(for: job, prefix: prefix)
            // PR bodies list captions and never link or embed images.
            if caption.contains("://") || caption.contains("![") {
                throw ComponentCaptureAttachError(
                    description: "caption must not contain a URL or an image: \(caption)"
                )
            }
            if !paths.insert(URL(fileURLWithPath: job.output).standardizedFileURL.path).inserted {
                throw ComponentCaptureAttachError(
                    description: "two captures write \(job.output); give each its own 'output'"
                )
            }
            if !captions.insert(caption).inserted {
                throw ComponentCaptureAttachError(
                    description: "two captures have the caption '\(caption)'; "
                        + "give their plan entries distinct 'caption' fields"
                )
            }
            return ComponentCaptureAttachment(path: job.output, caption: caption)
        }
    }

    /// `<prefix>: <entry description> (<appearance>)`, on one line. The
    /// description is the entry's `caption`, else its component, state and
    /// any explicit size.
    static func caption(for job: ComponentCaptureJob, prefix: String?) -> String {
        var description = singleLine(job.caption ?? "")
        if description.isEmpty {
            description = "\(job.component), \(job.state ?? "default") state"
            if let size = job.size {
                description += String(format: ", %gx%g", size.width, size.height)
            }
        }
        let head = singleLine(prefix ?? "")
        let body = "\(description) (\(job.appearance.rawValue))"
        return head.isEmpty ? body : "\(head): \(body)"
    }

    private static func singleLine(_ text: String) -> String {
        text.split(whereSeparator: \.isWhitespace).joined(separator: " ")
    }

    static func markdownBlock(captions: [String]) -> String {
        let bullets = captions.map { "- \($0)" }.joined(separator: "\n")
        return """
        ## Screenshots

        Attached with `boss attach`:

        \(bullets)

        Produced by `bazel run //tools/boss/app-macos:component_capture -- --attach`, which renders the real SwiftUI views with fixture data in a headless, never-presented window.
        """
    }

    /// The line to list for `caption`, given `boss attach --json` output. The
    /// store keys on image bytes, so an identical render (an unchanged state in
    /// a before/after pair) keeps its first caption; say so rather than list a
    /// caption nobody will find.
    static func listedCaption(_ caption: String, bossOutput: Data) -> String {
        guard let object = try? JSONSerialization.jsonObject(with: bossOutput) as? [String: Any],
              object["already_stored"] as? Bool == true,
              let stored = (object["attachment"] as? [String: Any])?["caption"] as? String,
              stored != caption
        else { return caption }
        return "\(caption): identical image, attached as “\(stored)”"
    }

    /// Run `$BOSS_BIN attach` for one image and return the line to list for it.
    /// `environment` must be the one this process inherited: the harness
    /// overrides its own to isolate rendering, and `boss attach` needs the
    /// original values.
    static func attach(
        _ attachment: ComponentCaptureAttachment,
        environment: [String: String]
    ) throws -> String {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: try bossBinary(environment: environment))
        process.arguments = ["attach", attachment.path, "--caption", attachment.caption, "--json"]
        process.environment = environment
        // Captured, not forwarded: it carries localhost links that must not
        // end up in a PR body. Errors go straight to stderr.
        let stdout = Pipe()
        process.standardOutput = stdout
        try process.run()
        let output = stdout.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        guard process.terminationStatus == 0 else {
            throw ComponentCaptureAttachError(
                description: "boss attach exited \(process.terminationStatus) for \(attachment.path): "
                    + String(decoding: output, as: UTF8.self)
            )
        }
        return listedCaption(attachment.caption, bossOutput: output)
    }

    static func bossBinary(environment: [String: String]) throws -> String {
        guard let binary = environment["BOSS_BIN"], !binary.isEmpty else {
            throw ComponentCaptureAttachError(
                description: "--attach needs BOSS_BIN (set inside a Boss worker session); use --dry-run without it"
            )
        }
        return binary
    }
}
