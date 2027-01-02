import Foundation

/// What the terminal's shell last reported about itself.
enum ShellPromptState: Equatable, Sendable {
    /// Nothing reported yet, or a line was submitted and the shell has not said what it did with it.
    case unknown
    /// The line editor is waiting at the primary prompt.
    case atPrompt
    /// The line editor is waiting for the rest of an unfinished command.
    case continuation
    /// A command (external program or shell builtin) is running.
    case running
}

/// Folds the shell hook's events into a prompt state. The events carry no command text or output.
struct ShellStateTracker: Equatable, Sendable {
    private(set) var state: ShellPromptState = .unknown
    /// Counts prompts, so callers can tell a fresh prompt from the one they already typed at.
    private(set) var promptSerial = 0
    private(set) var lastExitCode: Int?

    /// Returns true when the event reports that a command finished.
    mutating func apply(_ event: Substring) -> Bool {
        if event.hasPrefix("finished:"), let code = Int(event.dropFirst("finished:".count)) {
            state = .unknown
            lastExitCode = code
            return true
        }
        switch event {
        case "prompt":
            state = .atPrompt
            promptSerial += 1
        case "continuation":
            state = .continuation
            promptSerial += 1
        case "submitted":
            state = .unknown
        case "running":
            state = .running
        default:
            break
        }
        return false
    }
}

/// A private zsh startup file, used only by the runbook terminal through `ZDOTDIR`.
///
/// It restores the owner's own `ZDOTDIR`, loads their startup files as usual, and appends one word
/// per shell event to `eventsURL`. It changes none of their files. Other shells report nothing, so
/// their state stays `unknown`: typing is refused and closing asks for confirmation.
final class RunbookShellHook {
    let directory: URL
    let eventsURL: URL
    private var consumed = 0

    init() throws {
        // `TMPDIR` is honoured so a sandboxed run keeps these files in its own private directory.
        let temporary = ProcessInfo.processInfo.environment["TMPDIR"].map { URL(fileURLWithPath: $0, isDirectory: true) }
            ?? FileManager.default.temporaryDirectory
        directory = temporary
            .appendingPathComponent("runbook-shell-\(UUID().uuidString)", isDirectory: true)
        eventsURL = directory.appendingPathComponent("events")
        try FileManager.default.createDirectory(
            at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        try Data().write(to: eventsURL)
        try Self.script.write(
            to: directory.appendingPathComponent(".zshenv"), atomically: false, encoding: .utf8)
    }

    deinit {
        try? FileManager.default.removeItem(at: directory)
    }

    var environment: [String: String] {
        var env = ["ZDOTDIR": directory.path, "RUNBOOK_SHELL_EVENTS": eventsURL.path]
        if let original = ProcessInfo.processInfo.environment["ZDOTDIR"] {
            env["RUNBOOK_ORIG_ZDOTDIR"] = original
        }
        return env
    }

    /// Complete event lines appended since the last call.
    func newEvents() -> [Substring] {
        guard let data = try? Data(contentsOf: eventsURL), data.count > consumed else { return [] }
        let fresh = data[data.startIndex.advanced(by: consumed)...]
        guard let lastNewline = fresh.lastIndex(of: UInt8(ascii: "\n")) else { return [] }
        consumed += fresh.distance(from: fresh.startIndex, to: lastNewline) + 1
        return String(decoding: fresh[...lastNewline], as: UTF8.self).split(separator: "\n")
    }

    private static let script = #"""
        if [[ -n ${RUNBOOK_ORIG_ZDOTDIR+x} ]]; then
          export ZDOTDIR=$RUNBOOK_ORIG_ZDOTDIR
        else
          unset ZDOTDIR
        fi
        typeset -g _runbook_events=$RUNBOOK_SHELL_EVENTS
        unset RUNBOOK_SHELL_EVENTS RUNBOOK_ORIG_ZDOTDIR
        [[ -f ${ZDOTDIR:-$HOME}/.zshenv ]] && source ${ZDOTDIR:-$HOME}/.zshenv

        if [[ -o interactive && -n $_runbook_events ]]; then
          _runbook_emit() { print -r -- $1 >>| $_runbook_events }
          # `vared` and `select` also run the line editor, inside a running command: report nothing.
          _runbook_line_init() {
            case $CONTEXT in
              start) _runbook_emit prompt ;;
              cont) _runbook_emit continuation ;;
            esac
          }
          _runbook_line_finish() {
            case $CONTEXT in
              start|cont) _runbook_emit submitted ;;
            esac
          }
          _runbook_preexec() { typeset -g _runbook_ran=1; _runbook_emit running }
          _runbook_precmd() {
            local command_status=$?
            if [[ -n $_runbook_ran ]]; then unset _runbook_ran; _runbook_emit "finished:$command_status"; fi
            # Installed at the first prompt, after every startup file has run.
            if [[ -z $_runbook_zle ]]; then
              typeset -g _runbook_zle=1
              autoload -Uz add-zle-hook-widget
              add-zle-hook-widget line-init _runbook_line_init
              add-zle-hook-widget line-finish _runbook_line_finish
            fi
          }
          autoload -Uz add-zsh-hook
          add-zsh-hook preexec _runbook_preexec
          add-zsh-hook precmd _runbook_precmd
        fi
        """#
}
