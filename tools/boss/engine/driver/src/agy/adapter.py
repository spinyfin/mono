#!/usr/bin/env python3
"""Antigravity PreToolUse authorization adapter.

One entry point for every tool call: silently forward the raw payload to
boss-event, run the engine-owned guard chain, then print exactly one
verdict (auto_approve, deny, or deny_unless_prior_grant). Silent stdout
is not an authorization. Never emit allow, ask, or force_ask.

The engine probes this installed command with harmless sentinels and checks
content binding. Native SessionStart is not a pre-prompt readiness signal.
"""
import codecs
import fnmatch
import glob
import hashlib
import json
import math
import os
import re
import shlex
import signal
import subprocess
import sys
import socket
import tempfile
import threading

TOOL_NAME_MAP = {
    "run_command": "Bash",
    "write_file": "Write",
    "edit_file": "Edit",
    "read_file": "Read",
    "grep": "Grep",
    "glob": "Glob",
    "list_dir": "Glob",
}

KNOWN_TOOLS = {
    "run_command",
    "write_file",
    "edit_file",
    "read_file",
    "invoke_subagent",
    "define_subagent",
    "send_message",
    "grep",
    "glob",
    "list_dir",
}

EXPORTED_PATH_VARS = (
    "BOSS_BIN",
    "CUBE_BIN",
    "BOSS_BIN_DIR",
    "BOSS_STRUCTURED_OUTPUT",
    "HOME",
)

WRITE_PROGRAMS = {
    "touch",
    "rm",
    "mv",
    "cp",
    "tee",
    "chmod",
    "chown",
    "mkdir",
    "rmdir",
    "ln",
    "dd",
    "install",
    "truncate",
    "rsync",
}


def fail_closed(reason):
    sys.stderr.write("boss-agy-hook-adapter: DENY (fail-closed): %s\n" % (reason,))
    sys.stdout.write(json.dumps({"decision": "deny", "reason": reason}))
    sys.exit(0)


def sha256_file(path):
    with open(path, "rb") as handle:
        return "sha256:" + hashlib.sha256(handle.read()).hexdigest()


def load_json_file(path, what):
    try:
        with open(path, "r") as handle:
            data = json.load(handle)
    except Exception as exc:
        fail_closed("%s at %s is unreadable: %s" % (what, path, exc))
    if not isinstance(data, dict):
        fail_closed("%s at %s is not a JSON object" % (what, path))
    return data


def policy_path():
    path = os.environ.get("BOSS_AGY_POLICY")
    if not path:
        fail_closed("BOSS_AGY_POLICY is unset; refusing to authorize without engine-owned policy")
    return path


def load_policy():
    path = policy_path()
    policy = load_json_file(path, "authorization policy")
    run_id = policy.get("run_id")
    env_run = os.environ.get("BOSS_RUN_ID")
    if not isinstance(run_id, str) or not run_id:
        fail_closed("authorization policy is missing run_id")
    if env_run and env_run != run_id:
        fail_closed("BOSS_RUN_ID %r does not match policy run_id %r" % (env_run, run_id))
    if not env_run:
        fail_closed("BOSS_RUN_ID is unset; refusing to authorize without run identity")
    approval = policy.get("approval")
    if approval not in ("auto_approve", "deny_unless_prior_grant"):
        fail_closed("authorization policy has unknown approval %r" % (approval,))
    kinds = {"standard", "reviewer", "triage", "answer_agent", "review_guide", "progression"}
    if policy.get("worker_kind") not in kinds:
        fail_closed("authorization policy has unknown worker kind")
    grants = policy.setdefault("command_grants", [])
    if not isinstance(grants, list) or any(not isinstance(grant, str) or not grant.strip() for grant in grants):
        fail_closed("authorization policy has malformed command grants")
    if grants and approval != "deny_unless_prior_grant":
        fail_closed("authorization policy grants commands to a kind that is not allowlisted")
    for key in ("process_home", "workspace_path", "forwarder", "attestation_path"):
        if not isinstance(policy.get(key), str) or not os.path.isabs(policy[key]):
            fail_closed("authorization policy requires an absolute " + key)
    paths = policy.get("protected_paths")
    if not isinstance(paths, list) or not paths or any(not isinstance(p, str) or not os.path.isabs(p) for p in paths):
        fail_closed("authorization policy has malformed protected paths")
    scratch_root = policy.get("conversation_scratch_root")
    if scratch_root is not None and (not isinstance(scratch_root, str) or not os.path.isabs(scratch_root)):
        fail_closed("authorization policy has a malformed conversation scratch root")
    artifacts = policy.get("artifact_write_paths")
    if artifacts is None:
        artifacts = []
    if not isinstance(artifacts, list) or any(not isinstance(p, str) or not os.path.isabs(p) for p in artifacts):
        fail_closed("authorization policy has malformed artifact write paths")
    guards = policy.get("guards")
    if not isinstance(guards, list) or not guards:
        fail_closed("authorization policy requires a nonempty guard chain")
    for guard in guards:
        if not isinstance(guard, dict) or guard.get("matcher") not in ("*", ".*", "Bash") or not isinstance(guard.get("command"), str) or not guard["command"]:
            fail_closed("authorization policy has malformed guard configuration")
        timeout = guard.get("timeout_sec", 30)
        if type(timeout) not in (int, float) or not math.isfinite(timeout) or timeout <= 0:
            fail_closed("authorization policy has invalid guard timeout")
    return policy


def verify_binding(policy, require_self=True):
    attestation_path = policy.get("attestation_path")
    if not isinstance(attestation_path, str) or not attestation_path:
        fail_closed("authorization policy is missing attestation_path")
    attestation = load_json_file(attestation_path, "authorization attestation")
    required = policy.get("required_artifacts")
    if not isinstance(required, dict) or not all(key in required for key in ("adapter", "hooks", "policy", "settings", "forwarder")):
        fail_closed("authorization binding missing required artifact set")
    config = os.path.dirname(os.path.abspath(__file__))
    expected = {"adapter": os.path.abspath(__file__), "policy": os.path.join(config, "boss-agy-auth-policy.json"),
                "hooks": os.path.join(config, "hooks.json"),
                "settings": os.path.join(policy["process_home"], "../control/session-settings.json"),
                "forwarder": policy["forwarder"]}
    for name, path in expected.items():
        if os.path.abspath(required.get(name, "")) != os.path.abspath(path):
            fail_closed("authorization binding has unexpected run path for " + name)
    entries = attestation.get("entries")
    if not isinstance(entries, list) or not entries:
        fail_closed("authorization attestation has no entries")
    if len(entries) != len(required):
        fail_closed("authorization binding has incomplete artifact set")
    for name, path in required.items():
        if sum(entry.get("name") == name and entry.get("path") == path for entry in entries if isinstance(entry, dict)) != 1:
            fail_closed("authorization binding missing or misplaced " + name)
    for name in ("adapter", "forwarder"):
        if not os.access(required[name], os.X_OK):
            fail_closed("authorization binding: %s is not executable" % name)
    problems = []
    for entry in entries:
        if not isinstance(entry, dict):
            problems.append("malformed attestation entry")
            continue
        name = entry.get("name")
        path = entry.get("path")
        expected = entry.get("sha256")
        if not isinstance(path, str) or not isinstance(expected, str):
            problems.append("%s is missing path or sha256" % (name,))
            continue
        if not os.path.isfile(path):
            problems.append("%s missing: %s" % (name, path))
            continue
        actual = sha256_file(path)
        if actual != expected:
            problems.append("%s changed: %s" % (name, path))
        if require_self and name == "adapter":
            self_path = os.path.abspath(__file__)
            if os.path.abspath(path) != self_path and os.path.realpath(path) != os.path.realpath(self_path):
                problems.append("running adapter is not the attested adapter")
    if problems:
        fail_closed("authorization binding failed: " + "; ".join(problems))
    return attestation


def tool_name_of(payload):
    tool_call = payload.get("toolCall")
    if isinstance(tool_call, dict):
        name = tool_call.get("name")
        if isinstance(name, str) and name:
            return name
    for key in ("tool_name", "toolName"):
        name = payload.get(key)
        if isinstance(name, str) and name:
            return name
    return ""


def tool_args_of(payload):
    tool_call = payload.get("toolCall")
    if isinstance(tool_call, dict):
        args = tool_call.get("args")
        if not isinstance(args, dict):
            fail_closed("toolCall.args must be an object")
        return args
    for key in ("tool_input", "toolInput"):
        args = payload.get(key)
        if isinstance(args, dict):
            return args
    fail_closed("tool arguments are missing or not an object")


def first_str(args, keys):
    for key in keys:
        value = args.get(key)
        if isinstance(value, str) and value:
            return value
    return None


def canonicalise(payload):
    native_name = tool_name_of(payload)
    args = tool_args_of(payload)
    aliases = (
        ("CommandLine", "command", "commandLine"),
        ("Cwd", "cwd", "workingDirectory"),
        ("Path", "path", "TargetFile", "targetFile", "target_file", "file_path", "AbsolutePath", "absolutePath"),
        ("Contents", "contents", "Content", "content"),
    )
    for keys in aliases:
        values = [args[key] for key in keys if key in args]
        if any(not isinstance(value, str) for value in values):
            fail_closed("native argument %s must be a string" % keys[0])
        if len(set(values)) > 1:
            fail_closed("conflicting native aliases for %s" % keys[0])
    if native_name == "run_command" and not first_str(args, aliases[0]):
        fail_closed("run_command requires a nonempty string command")
    if native_name in ("write_file", "read_file", "edit_file", "grep", "glob", "list_dir"):
        if not first_str(args, aliases[2]):
            fail_closed("%s requires a nonempty string path" % native_name)
    if native_name == "write_file" and not any(key in args for key in aliases[3]):
        fail_closed("write_file requires string content")
    canonical_name = TOOL_NAME_MAP.get(native_name, native_name)
    if native_name == "call_mcp_tool" or native_name.startswith("mcp_"):
        canonical_name = "mcp__agy_" + native_name
    tool_input = dict(args)
    command = first_str(args, ("CommandLine", "command", "commandLine"))
    if command is not None:
        tool_input["command"] = command
    cwd = first_str(args, ("Cwd", "cwd", "workingDirectory"))
    if cwd is not None:
        tool_input["cwd"] = cwd
    path = first_str(
        args,
        ("Path", "path", "TargetFile", "targetFile", "target_file", "file_path", "AbsolutePath", "absolutePath"),
    )
    if path is not None:
        tool_input["file_path"] = path
        if native_name in ("grep", "glob", "list_dir"):
            tool_input["path"] = path
    content = first_str(args, ("Contents", "contents", "Content", "content"))
    if content is not None:
        tool_input["content"] = content
    out = {
        "hook_event_name": "PreToolUse",
        "tool_name": canonical_name,
        "tool_input": tool_input,
        "agy_tool_name": native_name,
    }
    conversation = payload.get("conversationId") or payload.get("session_id") or payload.get("sessionId")
    if isinstance(conversation, str):
        out["session_id"] = conversation
    tool_call = payload.get("toolCall")
    if isinstance(tool_call, dict) and isinstance(tool_call.get("id"), str):
        out["tool_use_id"] = tool_call["id"]
    cwd_payload = payload.get("cwd")
    if cwd is not None:
        out["cwd"] = cwd
    elif isinstance(cwd_payload, str):
        out["cwd"] = cwd_payload
    return native_name, args, out


def emit(decision, reason=None, overwrite=None):
    body = {"decision": decision}
    if reason is not None:
        body["reason"] = reason
    if overwrite:
        body["overwrite"] = overwrite
    sys.stdout.write(json.dumps(body))
    sys.exit(0)


def authorized(policy, canonical, overwrite=None):
    emit(approval_for_call(policy, canonical), overwrite=overwrite)


# REVIEWER_BLOCKED_FRAGMENT
# COMMAND_TOKENIZER_FRAGMENT
# NESTED_SHELL_BODIES_FRAGMENT
# PLACEMENT_COMMANDS_FRAGMENT


# Variables whose value bash later executes or evaluates (command hash tables,
# startup files, xtrace prompts, callbacks, option strings). They are denied by
# name wherever they could be written, not by enumerating spellings.
DYNAMIC_NAMES = "CDPATH|BASH_ALIASES|BASH_CMDS|BASH_ENV|PS4|PS0|PROMPT_COMMAND|SHELLOPTS|BASHOPTS"
DYNAMIC_NAME_RE = re.compile(r"(?<![A-Za-z0-9_])(?:%s)(?![A-Za-z0-9_])" % DYNAMIC_NAMES)
DYNAMIC_ASSIGN_RE = re.compile(r"^(?:%s)(?:\[|\+?=)" % DYNAMIC_NAMES)
LITERAL_NAME_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
NAME_BINDERS = {"export", "declare", "typeset", "local", "readonly", "unset", "read", "getopts", "mapfile", "readarray"}
# Contexts that evaluate their text arithmetically, including a `$(...)`
# subscript: `(( ))`, `$[ ]`, `[[ ]]`, `let`, `${v:expr}` / `${a[expr]}`,
# `name[expr]` subscripts and integer-attribute declarations.
ARITHMETIC_EVAL_RE = re.compile(
    r"\(\(|\$\[|\[\[|(?<![A-Za-z0-9_])let(?![A-Za-z0-9_])|\$\{[^}]*[:\[]"
    r"|\b(?:declare|typeset|local)\b[^;|&\n]*\s-[A-Za-z]*i|[A-Za-z_][A-Za-z0-9_]*\["
)


def text_outside_single_quotes(command):
    # Single-quoted content is data; blank it. ANSI-C content is kept both raw
    # and escape-decoded because bash decodes it before use.
    out, quote, escaped, skip, ansi = [], None, False, False, []
    for index, char in enumerate(command):
        if skip:
            skip = False
            continue
        if quote == ANSI:
            if escaped:
                escaped = False
                ansi.append(char)
            elif char == chr(92):
                escaped = True
                ansi.append(char)
            elif char == chr(39):
                quote = None
                raw = "".join(ansi)
                ansi = []
                try:
                    decoded = raw.encode("latin-1", "backslashreplace").decode("unicode_escape")
                except (UnicodeError, ValueError):
                    fail_closed("ANSI-C quoted text cannot be decoded for inspection")
                out.append(raw + " " + decoded)
            else:
                ansi.append(char)
            continue
        if quote == chr(39):
            if char == chr(39):
                quote = None
                out.append(char)
            else:
                out.append(" ")
            continue
        if escaped:
            escaped = False
            out.append(char)
            continue
        if char == chr(92):
            escaped = True
            out.append(char)
            continue
        if quote is None and is_ansi_open(command, index, quote):
            quote, skip = ANSI, True
            continue
        if char in (chr(34), chr(39)):
            if quote == char:
                quote = None
            elif quote is None:
                quote = char
        out.append(char)
    if quote == ANSI:
        fail_closed("unterminated ANSI-C quote cannot be inspected")
    return "".join(out)


def apply_heredoc_masks(command):
    # Compute heredoc records once on the stripped original command. Quoted
    # bodies are blanked (newlines kept so later lines stay on their own
    # records); quotes inside expanding bodies are spaced out. Re-parsing a
    # body whose newlines were already replaced with spaces would glue the
    # terminator onto the previous line (`  A`) and hide later expanding
    # heredocs from quote neutralization.
    command = strip_line_continuations(command)
    masked = list(command)
    for group in command_records(command, True):
        if not group.body_span:
            continue
        start, end = group.body_span
        if group.expanding_body:
            for index in range(start, end):
                if masked[index] in ("'", '"'):
                    masked[index] = " "
        else:
            for index in range(start, end):
                if masked[index] != "\n":
                    masked[index] = " "
    return "".join(masked)


def reject_dynamic_text(command):
    # Inspect shell code only. The body of a non-expanding (quoted-delimiter)
    # heredoc is data, so it is masked first. Quotes inside an expanding
    # heredoc are literal, so they are spaced out before
    # `text_outside_single_quotes` blanks single-quoted data. Neither can be
    # evaluated by the shell. Both masks come from one parse of the original
    # command so an earlier quoted heredoc cannot switch neutralization off.
    code = apply_heredoc_masks(command)
    text = text_outside_single_quotes(code)
    if DYNAMIC_NAME_RE.search(text):
        fail_closed("variables that bash later executes or evaluates cannot be named")
    # A substitution inside single-quoted or heredoc data is inert until an
    # arithmetic context, integer attribute or subscript in the shell code
    # evaluates it. Data without a substitution, or shell code without such an
    # evaluating context, needs no further inspection.
    if ("$(" in command or chr(96) in command) and ARITHMETIC_EVAL_RE.search(text):
        fail_closed("arithmetic evaluation of text containing a substitution cannot be inspected")
    if "$(" in command or chr(96) in command:
        # A literal substitution is data until bash evaluates it. Evaluation
        # is reachable through indirect/prompt expansion, `test -v`, and
        # evaluator builtins whose name may be quoted, so deny every
        # non-plain `${...}` and every evaluator after quote removal.
        if re.search(r"\$\{(?![A-Za-z_][A-Za-z0-9_]*\})", text):
            fail_closed("non-plain parameter expansion beside a literal substitution cannot be inspected")
        for group in command_groups(command):
            rest = strip_prefixes(group)
            if not rest:
                continue
            program = os.path.basename(rest[0])
            flags = [a for a in rest[1:] if a.startswith("-") and not a.startswith("--")]
            if program in ("let", "test", "[", "[[", "((", "eval"):
                fail_closed("evaluator beside a literal substitution cannot be inspected")
            if program in ("declare", "typeset", "local") and any("i" in a for a in flags):
                fail_closed("integer attribute beside a literal substitution cannot be inspected")


def reject_dynamic_assignment_word(token):
    if token.startswith("-") or "=" not in token:
        return
    name = token.split("=", 1)[0]
    if not LITERAL_NAME_RE.fullmatch(name) and re.search(r"[$`*?\[{~]", name):
        fail_closed("assignment word with a non-literal name cannot be inspected")


def reject_dynamic_bindings(group):
    tokens = without_redirections(group)
    for token in tokens:
        if DYNAMIC_ASSIGN_RE.match(token):
            fail_closed("dynamic shell command assignment is denied")
    after_env = False
    for token in tokens:
        if after_env:
            reject_dynamic_assignment_word(token)
        if os.path.basename(token) == "env":
            after_env = True
    rest = strip_prefixes(group)
    if not rest:
        return
    reject_dynamic_assignment_word(rest[0])
    program = os.path.basename(rest[0])
    args = rest[1:]
    if program == "hash" and any(a.startswith("-") and not a.startswith("--") and "p" in a for a in args):
        fail_closed("hash -p binds a command name to a path and cannot be inspected")
    if program in ("declare", "typeset", "local") and any(
            a.startswith("-") and not a.startswith("--") and "n" in a for a in args):
        fail_closed("namerefs cannot be inspected")
    if program == "set" and any(
            "xtrace" in a or (a.startswith("-") and not a.startswith("--") and "x" in a) for a in args):
        fail_closed("xtrace evaluates PS4 and is denied")
    targets = None
    if program in NAME_BINDERS:
        targets = [a for a in args if not a.startswith("-")]
    elif program == "printf":
        targets = []
        if args and re.search(r"[$`*?\[{~]", args[0]):
            fail_closed("printf option or format must be statically known")
        for index, a in enumerate(args):
            if a == "-v" and index + 1 < len(args):
                targets.append(args[index + 1])
            elif a.startswith("-v") and len(a) > 2:
                targets.append(a[2:])
    if targets is None:
        return
    for target in targets:
        name = target.split("=", 1)[0]
        if DYNAMIC_NAME_RE.search(target):
            fail_closed("binding a variable that bash later executes is denied")
        if not LITERAL_NAME_RE.fullmatch(name):
            fail_closed("binding a variable through a non-literal name is denied")


def nested_shell_bodies(group):
    reject_dynamic_bindings(group)
    bodies, reason = shell_nested_bodies(group)
    if reason:
        fail_closed(reason)
    return bodies


PYTHON_PROGRAM_RE = re.compile(r"(?:python|pypy|ipython)[0-9.]*[a-z]*")
PYTHON_PATH_ESCAPE_RE = re.compile(r"\\(?:x|u|U|N|[0-7])")
PYTHON_DOTDOT_TOKEN_RE = re.compile(r"(?:^|[/\\'\"\s])\.\.(?:[/\\'\"\s]|$)")
# Link creation is matched by name, not by call syntax: `m = os.symlink; m(...)`
# and `from os import symlink as s` name the primitive without calling it.
PYTHON_LINK_RE = re.compile(
    r"(?<![A-Za-z0-9_])(?:symlink|symlink_to|hardlink_to|link_to)(?![A-Za-z0-9_])"
    r"|(?<![A-Za-z0-9_])os\s*\.\s*link(?![A-Za-z0-9_])"
    r"|(?<![A-Za-z0-9_])import\b[^\n;]*(?<![A-Za-z0-9_])link(?![A-Za-z0-9_])"
)
# A body that names scratch must not also be able to move, copy, extract or
# spawn something: the scratch walk below sees links as they are before the
# body runs, and a rename/move/copy (or an archive extraction, a child process,
# or an indirection that reaches one) can bring a prepared link in afterwards
# and read through it. Every reference is denied by name -- not only a literal
# `name(` call -- so an alias, `__dict__`/`vars` lookup or trailing-comma call
# cannot hide the primitive. A body that needs none of these is unaffected.
PYTHON_RELOCATE_RE = re.compile(
    r"(?<![A-Za-z0-9_])(?:rename|renames|move|copy|copy2|copyfile|copyfileobj"
    r"|copytree|copymode|copystat|link|system|popen\w*|spawn\w*|posix_spawn\w*"
    r"|exec\w*|fork\w*|startfile|extract\w*|unpack_archive|tarfile|zipfile|shutil"
    r"|subprocess|ctypes|importlib|pty|runpy|pexpect|multiprocessing|asyncio"
    r"|eval|getattr|setattr|vars|globals|locals|__dict__|__builtins__"
    r"|__import__|__getattribute__|__loader__|builtins)(?![A-Za-z0-9_])"
    r"|(?<![A-Za-z0-9_])import\s+\*"
    # `os.replace` is matched by name; a bare `.replace` is judged by
    # python_attribute_replace_moves below (str.replace takes two arguments).
    r"|(?<![A-Za-z0-9_])(?:os|posix|nt)\s*\.\s*replace(?![A-Za-z0-9_])"
    # A from-import list may be parenthesised across lines.
    r"|(?<![A-Za-z0-9_])from\s+(?:os|posix|nt|pathlib|shutil)\s+import\s*"
    r"(?:\([^)]*?\b(?:replace|rename|renames|move)\b|[^\n;(]*\b(?:replace|rename|renames|move)\b)"
    r"|(?<![A-Za-z0-9_])from\s+pathlib\s+import\s*(?:\([^)]*?|[^\n;(]*)\bPath\s+as\b"
    # Any `os as x` / `posix as x` / `pathlib as x` in an import statement,
    # including later items of a comma list.
    r"|(?<![A-Za-z0-9_])import\s+[^\n;]*?(?<![A-Za-z0-9_.])(?:os|posix|nt|pathlib)\s+as\b"
)
PYTHON_HOME_BUILDER_RE = re.compile(
    r"HOME|expanduser|\.home\s*\(|getenv|environ|getpwuid|getpass|~"
)
PYTHON_JOIN_RE = re.compile(r"(?:os\s*\.\s*path\s*\.\s*join|pathlib\s*\.\s*Path|(?<![A-Za-z0-9_])Path)\s*\(")
PYTHON_PATH_DIV_RE = re.compile(r"/\s*['\"]\.\.|\.\.['\"]\s*/")


def is_python_program(name):
    return bool(PYTHON_PROGRAM_RE.fullmatch(name))


def python_c_bodies_after(rest, start):
    bodies = []
    arguments = iter(rest[start + 1:])
    for arg in arguments:
        if arg == "--" or arg == "-" or not arg.startswith("-"):
            break
        if arg == "--check-hash-based-pycs":
            next(arguments, "")
            continue
        if arg.startswith("--"):
            continue
        # c/m end option processing; W/X consume an attached or next value.
        for offset, flag in enumerate(arg[1:], 2):
            if flag in "cmWX":
                value = arg[offset:] or next(arguments, "")
                if flag == "c":
                    bodies.append(value)
                break
        else:
            continue
        if flag in "cm":
            break
    return bodies


def group_runs_python(group):
    rest = strip_prefixes(group)
    return any(is_python_program(os.path.basename(arg)) for arg in rest)


def python_inline_bodies(group):
    rest = strip_prefixes(group)
    # Launchers such as uv/poetry/pipx can precede the interpreter, and
    # `--python python3.12` is itself a python-looking word. Parse options
    # after every such word and union the `-c` bodies.
    bodies = []
    for start, arg in enumerate(rest):
        if is_python_program(os.path.basename(arg)):
            bodies.extend(python_c_bodies_after(rest, start))
    # Heredocs and here-strings are Python source only when this group is a
    # Python consumer. The same text fed to cat/tee is data.
    if not group_runs_python(group):
        return bodies
    body = getattr(group, "body", "") or ""
    if body:
        bodies.append(body)
    here = here_string_body(group)
    if here:
        bodies.append(here)
    return bodies


def python_group_source_bodies(group):
    if not group_runs_python(group):
        return []
    bodies = list(python_inline_bodies(group))
    for source in getattr(group, "pipe_sources", None) or []:
        if source:
            bodies.append(shlex.join(list(source)))
        source_body = getattr(source, "body", "") or ""
        if source_body:
            bodies.append(source_body)
        here = here_string_body(source)
        if here:
            bodies.append(here)
    return bodies


def python_string_contents(body):
    contents = []
    index, length = 0, len(body)
    while index < length:
        char = body[index]
        if char == "#":
            newline = body.find("\n", index)
            index = length if newline < 0 else newline + 1
            continue
        if char in "\"'":
            triple = body.startswith(char * 3, index)
            delim = char * 3 if triple else char
            index += len(delim)
            chunk = []
            while index < length:
                if body.startswith(delim, index):
                    index += len(delim)
                    break
                if body[index] == chr(92) and index + 1 < length:
                    chunk.append(body[index:index + 2])
                    index += 2
                    continue
                chunk.append(body[index])
                index += 1
            contents.append("".join(chunk))
            continue
        index += 1
    return contents


def python_body_creates_link(body):
    return bool(PYTHON_LINK_RE.search(body))


PYTHON_ATTRIBUTE_REPLACE_RE = re.compile(r"\.\s*replace(?![A-Za-z0-9_])")


def python_call_argument_count(body, start):
    """Top-level argument count of the call whose `(` is at start; None if unbalanced."""
    depth, count, index, quote = 0, 0, start, None
    seen_value = False
    while index < len(body):
        char = body[index]
        if quote:
            if char == "\\":
                index += 2
                continue
            if body.startswith(quote, index):
                index += len(quote)
                quote = None
                continue
            index += 1
            continue
        if char in "'\"":
            quote = body[index:index + 3] if body[index:index + 3] in ("\'\'\'", '\"\"\"') else char
            seen_value = True
            index += len(quote)
            continue
        if char in "([{":
            depth += 1
            if depth > 1:
                seen_value = True
        elif char in ")]}":
            depth -= 1
            if depth == 0:
                return count + (1 if seen_value else 0)
        elif char == "," and depth == 1:
            count += 1
            seen_value = False
        elif not char.isspace() and depth >= 1:
            seen_value = True
        index += 1
    return None


def python_attribute_replace_moves(body):
    """`x.replace(target)` (Path.replace) or a bare `x.replace` reference.

    str.replace always takes at least two arguments, so a one-argument call is
    a rename on any receiver (`p = Path(...); p.replace(...)` included) and a
    reference that is not called here may be called later under another name.
    """
    for match in PYTHON_ATTRIBUTE_REPLACE_RE.finditer(body):
        tail = body[match.end():]
        stripped = tail.lstrip()
        if not stripped.startswith("("):
            return True
        count = python_call_argument_count(body, match.end() + (len(tail) - len(stripped)))
        if count is None or count < 2:
            return True
    return False


def python_body_relocates_or_spawns(body):
    match = PYTHON_RELOCATE_RE.search(body)
    if match:
        return match.group(0)
    if python_attribute_replace_moves(body):
        return "replace"
    return None


def allowed_scratch_spellings(policy):
    spellings = []
    bases = []
    base = conversation_scratch_dir(policy)
    if base:
        bases.append(base)
    root = policy.get("conversation_scratch_root")
    conv = policy.get("conversation_id")
    if isinstance(root, str) and isinstance(conv, str) and conv:
        bases.append(os.path.join(root, conv))
        bases.append(os.path.join(os.path.realpath(root), conv))
    suffixes = (
        "scratch",
        os.path.join(".system_generated", "steps"),
        os.path.join(".system_generated", "tasks"),
    )
    process_home = policy.get("process_home") or ""
    for home in bases:
        for suffix in suffixes:
            path = os.path.join(home, suffix)
            spellings.extend(protected_spellings(path))
            if process_home and path.startswith(process_home + os.sep):
                rel = path[len(process_home):]
                spellings.append("~" + rel)
                spellings.append("$HOME" + rel)
                spellings.append("${HOME}" + rel)
    unique = []
    for spelling in sorted(set(spellings), key=len, reverse=True):
        if spelling and spelling not in unique:
            unique.append(spelling)
    return unique


PYTHON_UNESCAPE_RE = re.compile(
    r"\\(?:x[0-9A-Fa-f]{2}|u[0-9A-Fa-f]{4}|U[0-9A-Fa-f]{8}|[0-7]{1,3}|N\{[^}]+\})"
)


def python_unescape_string(content):
    def repl(match):
        try:
            return codecs.decode(match.group(0), "unicode_escape")
        except Exception:
            return match.group(0)

    return PYTHON_UNESCAPE_RE.sub(repl, content)


def python_literal_escapes_scratch(content, spellings):
    for spelling in spellings:
        if not spelling or spelling not in content:
            continue
        start = 0
        while True:
            pos = content.find(spelling, start)
            if pos < 0:
                break
            suffix = content[pos + len(spelling):]
            parts = suffix.replace(chr(92), "/").split("/")
            if ".." in parts:
                return True
            if suffix and not suffix.startswith("/") and not suffix.startswith(" "):
                return True
            start = pos + 1
    return False


def python_cwd_needs_traversal_scan(cwd, policy):
    if not isinstance(cwd, str) or not cwd:
        return False
    try:
        resolved = os.path.realpath(cwd)
    except Exception:
        return True
    if within_conversation_scratch(resolved, policy):
        return True
    workspace = policy.get("workspace_path")
    if isinstance(workspace, str) and workspace:
        try:
            root = os.path.realpath(workspace)
        except Exception:
            return True
        if resolved == root or resolved.startswith(root + os.sep):
            return False
        return True
    return True


def python_body_has_traversal(body, spellings):
    if PYTHON_PATH_ESCAPE_RE.search(body) or PYTHON_DOTDOT_TOKEN_RE.search(body):
        return True
    if PYTHON_JOIN_RE.search(body) and ".." in body:
        return True
    if PYTHON_PATH_DIV_RE.search(body):
        return True
    contents = python_string_contents(body)
    if any(python_literal_escapes_scratch(content, spellings) for content in contents):
        return True
    for content in contents:
        decoded = python_unescape_string(content)
        if decoded != content and (
                python_literal_escapes_scratch(decoded, spellings) or PYTHON_DOTDOT_TOKEN_RE.search(decoded)):
            return True
    return False


def python_expand_home_prefix(path, policy):
    home = policy.get("process_home") or ""
    if path.startswith("${HOME}"):
        return home + path[len("${HOME}"):]
    if path.startswith("$HOME"):
        return home + path[len("$HOME"):]
    if path == "~" or path.startswith("~/"):
        return home + path[1:]
    return path


def python_literal_leaves_scratch(content, policy, cwd):
    # Lexical scratch allowance is not enough: a link already in scratch
    # realpaths to protected state. Resolve the same way shell operands do.
    decoded = python_unescape_string(content)
    texts = [content]
    if decoded != content:
        texts.append(decoded)
    spellings = allowed_scratch_spellings(policy)
    scratch_cwd = False
    if isinstance(cwd, str) and cwd:
        try:
            scratch_cwd = within_conversation_scratch(os.path.realpath(cwd), policy)
        except Exception:
            return True
    for text in texts:
        inspect = False
        expanded = python_expand_home_prefix(text, policy)
        if scratch_cwd and text and not os.path.isabs(expanded):
            inspect = True
        for spelling in spellings:
            if not spelling:
                continue
            prefix = spelling.rstrip("/\\")
            if text == spelling or text == prefix or text.startswith(prefix + "/") or text.startswith(prefix + os.sep):
                inspect = True
                break
        if not inspect:
            continue
        if not os.path.isabs(expanded):
            expanded = os.path.join(cwd or policy.get("workspace_path") or "", expanded)
        try:
            resolved = os.path.realpath(expanded)
        except Exception:
            return True
        if not within_conversation_scratch(resolved, policy):
            return True
    return False


def scratch_link_is_dangerous(real, policy):
    # A link that stays in scratch or reaches the workspace is no bypass; only
    # one that resolves into (or above) protected state, or to a directory
    # that can be traversed or later holds protected state, is. A link to a
    # regular file elsewhere (a venv's interpreter) cannot be walked through.
    if within_conversation_scratch(real, policy):
        return False
    roots = []
    for root in policy.get("protected_paths", []):
        roots.extend(protected_spellings(root))
    process_home = policy.get("process_home") or ""
    if process_home:
        roots.extend(protected_spellings(os.path.join(process_home, ".gemini")))
    for spelling in roots:
        root_abs = spelling.rstrip(os.sep)
        if root_abs and (real == root_abs or real.startswith(root_abs + os.sep)
                         or root_abs.startswith(real.rstrip(os.sep) + os.sep)):
            return True
    if os.path.isfile(real):
        return False
    workspace = policy.get("workspace_path")
    if isinstance(workspace, str) and workspace:
        root = os.path.realpath(workspace)
        if real == root or real.startswith(root + os.sep):
            return False
    return True


def scratch_tree_has_escape(policy):
    # A string-by-string realpath cannot see a path the body builds at run time
    # (adjacent literals, os.path.join, `+`, pathlib, a chdir then a relative
    # name), nor what a link-following reader (`rg -L`, `grep -R`) will walk.
    # What either can reach inside scratch is bounded by what scratch holds, so
    # walk it: any entry that is a link resolving outside the allowance, or a
    # tree too large to walk, means the allowance cannot be granted.
    return scratch_walk_escape(
        conversation_scratch_dir(policy), lambda real: scratch_link_is_dangerous(real, policy))


def python_body_touches_protected(body, policy, cwd=None, trust_scratch=True):
    # Literal scan only: the body is Python, so `$()` is not shell. Mask this
    # run's allowed scratch/steps/tasks spellings first so a body that opens
    # `{scratch}/lib.rs` stays allowed. Scratch-adjacent `..`, escapes that
    # can spell `.` or `/`, and link creation are denied because a glued
    # `[^\s"']*` suffix misses whitespace, `\x2e`, adjacent literals and
    # `os.path.join`. Decode string literals before the needle scan so
    # `\x2e` / `\056` / `\u002e` cannot hide `.gemini`. When the tracked cwd
    # is inside scratch (or anywhere other than the workspace), apply the
    # traversal rules to the whole body, including relative `..`.
    if python_body_creates_link(body):
        return True
    if not trust_scratch:
        # A sibling command that is not read-only can rearrange scratch before
        # this body runs, so no scratch spelling is allowed and a cwd inside
        # scratch is itself the read.
        if isinstance(cwd, str) and cwd:
            try:
                if within_conversation_scratch(os.path.realpath(cwd), policy):
                    return True
            except Exception:
                return True
        spellings = []
    else:
        spellings = allowed_scratch_spellings(policy)
    if python_cwd_needs_traversal_scan(cwd, policy) or any(spelling and spelling in body for spelling in spellings):
        if python_body_has_traversal(body, spellings):
            return True
    text = body
    for spelling in spellings:
        text = text.replace(spelling, "ALLOWED_SCRATCH")
    needles = []
    for root in policy.get("protected_paths", []):
        needles.extend(protected_spellings(root))
    process_home = policy.get("process_home") or ""
    if process_home:
        gemini = os.path.join(process_home, ".gemini")
        needles.extend(protected_spellings(gemini))
        needles.extend(["~/.gemini", "$HOME/.gemini", "${HOME}/.gemini"])
    def mask_scratch(blob):
        for spelling in spellings:
            blob = blob.replace(spelling, "ALLOWED_SCRATCH")
        return blob

    contents = python_string_contents(body)
    if any(python_literal_leaves_scratch(content, policy, cwd) for content in contents):
        return True
    decoded = [python_unescape_string(content) for content in contents]
    names_scratch = python_cwd_needs_traversal_scan(cwd, policy) or any(
        spelling and (spelling in blob)
        for spelling in spellings
        for blob in [body, "".join(contents), "".join(decoded)])
    relocating = python_body_relocates_or_spawns(body) if names_scratch else None
    if relocating:
        fail_closed("Python that names or runs from scratch may not use %r (a move, copy, extract, "
                    "spawn or indirection primitive); rewrite the body without it." % relocating)
    # The walk runs for every body: a path built from $HOME, expanduser or
    # Path.home() at run time names no scratch spelling, and the allowance is
    # only as good as what scratch holds. It is bounded and fails closed.
    escape = scratch_tree_has_escape(policy)
    if escape:
        kind, detail = escape
        if kind == "limit":
            fail_closed("Python is denied because %s holds more than %d entries, too many to check for "
                        "links; remove files from it, then retry." % (detail, SCRATCH_WALK_LIMIT))
        fail_closed("Python is denied while this conversation's scratch holds a link to a directory "
                    "or protected state outside scratch (%s); remove that link, then retry." % detail)
    haystacks = [text]
    haystacks.extend(mask_scratch(blob) for blob in decoded)
    if decoded:
        haystacks.append(mask_scratch("".join(decoded)))
    # The home-prefixed needles miss a path assembled from the home directory
    # at run time, so the agent-home directory name itself is a needle once the
    # allowed spellings are masked out.
    # `.gemini` matches as a whole path component, and only in a body that also
    # builds a path from the home directory at run time (a literal home-prefixed
    # spelling is already a needle above).
    gemini_component = None
    if PYTHON_HOME_BUILDER_RE.search(body):
        gemini_component = re.compile(r"(?<![A-Za-z0-9_.\-])\.gemini(?![A-Za-z0-9_.\-])")
    conv = policy.get("conversation_id")
    brain_pat = re.compile(r"antigravity-cli/brain[/\\]([A-Za-z0-9][A-Za-z0-9_-]{0,127})")
    root_pats = []
    root = policy.get("conversation_scratch_root")
    if isinstance(root, str) and root:
        for spelling in protected_spellings(root):
            prefix = spelling.rstrip("/\\")
            if prefix:
                root_pats.append(re.compile(re.escape(prefix) + r"[/\\]([A-Za-z0-9][A-Za-z0-9_-]{0,127})"))
    for haystack in haystacks:
        for needle in needles:
            if needle and needle in haystack:
                return True
        if gemini_component is not None and gemini_component.search(haystack):
            return True
        for match in brain_pat.finditer(haystack):
            if not isinstance(conv, str) or match.group(1) != conv:
                return True
        for pat in root_pats:
            for match in pat.finditer(haystack):
                if not isinstance(conv, str) or match.group(1) != conv:
                    return True
    return False


def mask_heredoc_bodies(command, expanding):
    # Blank heredoc bodies. With `expanding` False only the bodies of heredocs
    # whose delimiter is quoted are blanked (bash performs no expansion in
    # them, so they are data); with True, the bodies bash does expand are
    # blanked as well. Returns the text and the expanding bodies it blanked.
    command = strip_line_continuations(command)
    masked = list(command)
    expanded = []
    for group in command_records(command, True):
        if not group.body_span or (group.expanding_body and not expanding):
            continue
        start, end = group.body_span
        if group.expanding_body:
            expanded.append(command[start:end])
        for index in range(start, end):
            if masked[index] != "\n":
                masked[index] = " "
    return ''.join(masked), expanded


def expanding_body_substitutes(body):
    # Quote characters mean nothing inside an unquoted heredoc: only a
    # backslash escape protects a `$(` or backtick from bash.
    escaped = False
    for index, char in enumerate(body):
        if escaped:
            escaped = False
        elif char == chr(92):
            escaped = True
        elif char == chr(96) or body[index:index + 2] == "$(":
            return True
    return False


def has_substitution(command):
    masked, expanded = mask_heredoc_bodies(command, True)
    if any(expanding_body_substitutes(body) for body in expanded):
        return True
    quote, escaped, skip = None, False, False
    for index, char in enumerate(masked):
        if skip:
            skip = False
            continue
        if escaped:
            escaped = False
            continue
        if char == chr(92) and quote != chr(39):
            escaped = True
            continue
        if is_ansi_open(masked, index, quote):
            quote, skip = ANSI, True
            continue
        if quote == ANSI:
            if char == chr(39):
                quote = None
            continue
        if char in (chr(34), chr(39)):
            if quote == char:
                quote = None
            elif quote is None:
                quote = char
        if quote != chr(39) and (char == chr(96) or masked[index:index + 2] == "$("):
            return True
    return False


def inspected_commands(command, depth=0):
    if depth > 4:
        fail_closed("shell nesting exceeds the inspected depth")
    if any(group.error for group in command_records(command)):
        fail_closed("incomplete shell syntax cannot be inspected")
    if has_substitution(command):
        fail_closed("command substitution is structurally denied")
    reject_dynamic_text(command)
    yield command
    for group in command_groups(command):
        for body in nested_shell_bodies(group):
            yield from inspected_commands(body, depth + 1)


def iter_groups(command):
    for body in inspected_commands(command):
        yield from command_groups(body)


def basename_of(group):
    rest = strip_prefixes(group)
    if not rest:
        return ""
    return os.path.basename(rest[0])


def has_redirect(command):
    lexer = shlex.shlex(command, posix=False, punctuation_chars="><|")
    lexer.whitespace_split = True
    tokens = list(lexer)
    for index, token in enumerate(tokens):
        if token in (">", ">>", ">|", "<>"):
            target = tokens[index + 1] if index + 1 < len(tokens) else ""
            if target.strip(chr(34) + chr(39)) != "/dev/null" and not re.fullmatch(r"&(?:[0-9]+|-)", target):
                return True
    return False


# Resolve the exact environment inherited from the worker at spawn.
# Commands cannot rebind these variables and use the trusted resolution.
# Every name expand_exported substitutes is rebound-protected: assignments,
# binding builtins, printf -v, env/exec unbinding, coproc/wait -p, subscripted
# assignments, non-plain ${...}, and arithmetic / `[[ ]]` in a command that
# also expands one.
TRUSTED_PATH_VARS = EXPORTED_PATH_VARS
TRUSTED_NAMES = "|".join(TRUSTED_PATH_VARS)
TRUSTED_VAR_RE = re.compile(r"\$(?:(%s)\b|\{(%s)\})" % (TRUSTED_NAMES, TRUSTED_NAMES))
TRUSTED_VAR_ASSIGN_RE = re.compile(r"^(?:%s)(?:\+?=|\[)" % TRUSTED_NAMES)
TRUSTED_NAME_IN_TOKEN_RE = re.compile(r"(?<![A-Za-z0-9_])(?:%s)(?![A-Za-z0-9_])" % TRUSTED_NAMES)
# Builtins that bind or unbind variables by name. Their name arguments can be
# spelled indirectly (brace expansion, namerefs, "$name"), so with a trusted
# variable in play they are denied whatever their arguments look like.
BINDING_BUILTINS = {"export", "declare", "typeset", "local", "readonly", "unset", "read", "getopts", "mapfile", "readarray", "let"}


ANY_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?\+?=")
SUBSCRIPT_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*\[")
PLAIN_BRACE_EXPANSION_RE = re.compile(r"\$\{[A-Za-z_][A-Za-z0-9_]*\}")


# Contexts bash evaluates arithmetically after expansion: `(( ))`, `$[ ]`,
# and `[[ ]]`. Non-plain `${...}` (subscripts, substring offsets, `${!` / `${#`)
# is a separate fail-closed rule: enumerating those forms misses assignments.
ARITHMETIC_CONTEXT_RES = (
    re.compile(r"\(\((.*?)(?:\)\)|\Z)", re.S),
    re.compile(r"\$\[(.*?)(?:\]|\Z)", re.S),
    re.compile(r"\[\[(.*?)(?:\]\]|\Z)", re.S),
)


def arithmetic_context_rebinds(command):
    masked = TRUSTED_VAR_RE.sub("", command)
    for pattern in ARITHMETIC_CONTEXT_RES:
        for match in pattern.finditer(masked):
            body = match.group(1)
            if "$" in body or TRUSTED_NAME_IN_TOKEN_RE.search(body):
                return True
    return False


def non_plain_parameter_expansion(command):
    return "${" in PLAIN_BRACE_EXPANSION_RE.sub("", command)


def prefix_clears_environment(group):
    normalized = without_redirections(group)
    rest = strip_prefixes(group)
    prefix = normalized[:len(normalized) - len(rest)] if rest else list(normalized)
    # Unknown wrapper options may alter the environment or working directory.
    # Only option-free env/exec prefixes are safe for inherited substitution.
    for index, token in enumerate(prefix):
        if os.path.basename(token) in ("env", "exec"):
            if index + 1 < len(prefix) and prefix[index + 1].startswith("-") and prefix[index + 1] != "--":
                return True
    return False


def wait_binds_pid_variable(group):
    rest = strip_prefixes(group)
    if not rest or os.path.basename(rest[0]) != "wait":
        return False
    for token in rest[1:]:
        if token in ("-p", "--pid") or token.startswith("--pid="):
            return True
        if token.startswith("-") and not token.startswith("--") and "p" in token[1:]:
            return True
    return False


def reject_trusted_rebinding(command, groups):
    # Bash joins backslash-newline before parsing, so test the joined text.
    command = strip_line_continuations(command)
    uses_trusted = TRUSTED_VAR_RE.search(command) is not None
    # In a command that expands a trusted name, an arithmetic context that
    # names a trusted variable or contains any other expansion (which could
    # compose the name) may assign it; expand_exported would then substitute
    # the stale inherited value. Names outside such contexts, including
    # quoted message text and search patterns, are plain data.
    if uses_trusted and arithmetic_context_rebinds(command):
        fail_closed("an arithmetic context in a command using an engine-provided path variable could reassign it")
    if uses_trusted and non_plain_parameter_expansion(command):
        fail_closed("a parameter expansion in a command using an engine-provided path variable could reassign it")
    for group in groups:
        if uses_trusted and prefix_clears_environment(group):
            fail_closed("clearing environment in a command using an engine-provided path variable is denied")
        if uses_trusted and wait_binds_pid_variable(group):
            fail_closed("wait -p in a command using an engine-provided path variable is denied")
        normalized = without_redirections(group)
        rest = list(strip_prefixes(group))
        # Prefix and standalone assignment positions bind a variable; the same
        # words as ordinary arguments (`rg BOSS_BIN`) are plain data.
        assigned = list(normalized[:len(normalized) - len(rest)] if rest else normalized)
        # `NAME+=v` and `NAME[i]=v` are assignments too, though strip_prefixes
        # only recognizes `NAME=`.
        while rest and (ANY_ASSIGN_RE.match(rest[0]) or SUBSCRIPT_ASSIGN_RE.match(rest[0])):
            assigned.append(rest.pop(0))
        for token in assigned:
            if TRUSTED_VAR_ASSIGN_RE.match(token):
                fail_closed("reassigning an engine-provided path variable is denied")
            if uses_trusted and SUBSCRIPT_ASSIGN_RE.match(token):
                fail_closed("subscripted assignment in a command using an engine-provided path variable is denied")
        if not rest:
            continue
        program = os.path.basename(rest[0])
        binds = program in BINDING_BUILTINS or (program == "printf" and "-v" in rest[1:])
        if binds and (uses_trusted or any(TRUSTED_NAME_IN_TOKEN_RE.search(token) for token in rest[1:])):
            fail_closed("rebinding variables is denied when an engine-provided path variable is in use")


def exported_paths():
    return {name: value for name in EXPORTED_PATH_VARS
            if (value := os.environ.get(name)) and os.path.isabs(value)
            and not any(c in value for c in "\n\0")}


def expand_exported(path, literal=None, segments=None, shell_token=False):
    values = exported_paths()
    if not shell_token:
        def replacer(match):
            name = match.group(1) or match.group(2)
            if name in values:
                return values[name]
            return match.group(0)

        return re.sub(r"\$(?:([A-Za-z_][A-Za-z0-9_]*)|\{([A-Za-z_][A-Za-z0-9_]*)\})", replacer, path)
    if segments is None and "$" in path:
        fail_closed("unbraced path variable expansion cannot be verified")
    out = []
    index = 0
    length = len(path)
    while index < length:
        if path[index] != "$" or (literal and index < len(literal) and literal[index] is True):
            out.append(path[index])
            index += 1
            continue
        if index + 1 < length and path[index + 1] == "{":
            close = path.find("}", index + 2)
            if close != -1:
                name = path[index + 2:close]
                if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name) and name in values:
                    if (segments is None or close >= len(segments)
                            or any(segment != segments[index] for segment in segments[index:close + 1])
                            or any(quoted is True for quoted in (literal or [])[index:close + 1])):
                        fail_closed("braced path variable expansion crosses a quote or escape boundary")
                    out.append(values[name])
                    index = close + 1
                    continue
            out.append("$")
            index += 1
            continue
        if segments is None or index >= len(segments):
            fail_closed("unbraced path variable expansion cannot be verified")
        seg = segments[index]
        cursor = index + 1
        if cursor < length and cursor < len(segments) and segments[cursor] == seg and (path[cursor].isalpha() or path[cursor] == "_"):
            cursor += 1
            while cursor < length and cursor < len(segments) and segments[cursor] == seg and (path[cursor].isalnum() or path[cursor] == "_"):
                cursor += 1
        name = path[index + 1:cursor]
        if name in values:
            out.append(values[name])
            index = cursor
            continue
        out.append("$")
        index += 1
    return "".join(out)


def resolve_path(path, policy, cwd=None, pre_expanded=False):
    if pre_expanded:
        expanded = path
    else:
        expanded = expand_exported(path)
        if re.match(r"^~[^/]", expanded):
            fail_closed("unresolved shell path expansion")
        if "$" in expanded:
            fail_closed("unresolved shell path expansion")
        if expanded == "~" or expanded.startswith("~/"):
            expanded = policy["process_home"] + expanded[1:]
    if not os.path.isabs(expanded):
        expanded = os.path.join(cwd or policy["workspace_path"], expanded)
    return os.path.realpath(expanded)


def lexical_path(path, policy, cwd=None):
    """The path as written: parents resolved, the final component left alone.

    resolve_path follows a link in the last component, so os.path.islink on its
    result is always False; link-source checks need this spelling instead.
    """
    expanded = expand_exported(path)
    if expanded == "~" or expanded.startswith("~/"):
        expanded = policy["process_home"] + expanded[1:]
    if not os.path.isabs(expanded):
        expanded = os.path.join(cwd or policy["workspace_path"], expanded)
    expanded = os.path.normpath(expanded)
    return os.path.join(os.path.realpath(os.path.dirname(expanded)), os.path.basename(expanded))


def protected_spellings(root):
    spellings = [os.path.normpath(root), os.path.realpath(root), root]
    unique = []
    for spelling in spellings:
        if spelling not in unique:
            unique.append(spelling)
    return unique


# CONVERSATION_SCRATCH_FRAGMENT


def conversation_scratch_dir(policy):
    return conversation_scratch_base(policy.get("conversation_scratch_root"), policy.get("conversation_id"))


def within_conversation_scratch(resolved, policy):
    return conversation_scratch_contains(resolved, conversation_scratch_dir(policy))


def path_is_protected(path, policy, cwd=None, pre_expanded=False, trust_missing_scratch=True):
    expanded = resolve_path(path, policy, cwd, pre_expanded=pre_expanded)
    if within_conversation_scratch(expanded, policy):
        if trust_missing_scratch:
            return False
    for root in policy.get("protected_paths", []):
        for spelling in protected_spellings(root):
            root_abs = spelling.rstrip(os.sep)
            if expanded == root_abs or expanded.startswith(root_abs + os.sep):
                return True
    return False


def glob_prefix_spellings(static):
    prefixes = [static, os.path.normpath(static), os.path.realpath(static)]
    existing = static
    while not os.path.exists(existing) and os.path.dirname(existing) != existing:
        existing = os.path.dirname(existing)
    prefixes.append(os.path.realpath(existing))
    normalized = os.path.normpath(static)
    if normalized != static:
        existing = normalized
        while not os.path.exists(existing) and os.path.dirname(existing) != existing:
            existing = os.path.dirname(existing)
        prefixes.append(os.path.realpath(existing))
        prefixes.append(os.path.realpath(normalized))
    return prefixes


def glob_touches_protected(expanded, policy, trust_missing_scratch=True):
    # Keep the un-normalized static prefix so a symlink-then-`..` glob is
    # compared after physical resolution, matching bash, not after lexically
    # collapsing `link/../` away from the protected root.
    static = re.split(r"[\*\?\[]", expanded, 1)[0].rstrip(os.sep) or os.sep
    prefixes = glob_prefix_spellings(static)
    # A glob whose fixed prefix is inside this run's conversation scratch
    # directory is that directory's own business, provided its wildcard part
    # cannot climb out (`..` after a wildcard can step through a link) or reach
    # the engine-read transcript (a wildcard directly under the conversation
    # directory or its `.system_generated` directory could match `logs`).
    base = conversation_scratch_dir(policy)
    wildcard = expanded[len(static):]
    if (
        trust_missing_scratch
        and base is not None
        and ".." not in wildcard.split(os.sep)
        and not glob_wildcard_uses_unmodeled_brackets(wildcard)
    ):
        inner = [os.path.realpath(prefix) for prefix in prefixes]
        hubs = (base, os.path.join(base, ".system_generated"))
        if all(within_conversation_scratch(p, policy) and p not in hubs for p in inner):
            # A wildcard can match a link that leads out of the directory, so
            # every actual match must resolve inside it too. The conservative
            # component-wise expansion follows every wildcard component, so a
            # link planted in an earlier one is followed into the next; a
            # bracket expression with no matches is not proof.
            matches = list(glob.glob(expanded))
            conservative, complete = glob_expand_conservative(expanded)
            matches.extend(conservative)
            if (not complete) or ("[" in wildcard and not matches):
                matches = None
            if matches is not None and all(
                    within_conversation_scratch(os.path.realpath(match), policy) for match in matches):
                return False
    for root in policy.get("protected_paths", []):
        for spelling in protected_spellings(root):
            root_abs = spelling.rstrip(os.sep)
            if any(root_abs.startswith(prefix) or prefix.startswith(root_abs + os.sep) or prefix == root_abs for prefix in prefixes):
                return True
    return False


PATH_TEXT_PROGRAMS = {'echo', 'printf'}
# Programs with no filesystem effect of their own: no path means no cwd read.
NO_FILESYSTEM_PROGRAMS = {'echo', 'printf', 'true', 'false', ':', 'pwd'}
NON_PATH_PROGRAMS = {'printenv', 'test', '['}
GREP_FAMILY = {'grep', 'rg', 'sed', 'awk', 'gawk'}
TEXT_FLAGS = {
    'grep': ('-e', '--regexp'),
    'rg': ('-e', '--regexp'),
    'sed': ('-e', '--expression'),
    'awk': ('-e', '--source'),
    'gawk': ('-e', '--source'),
}
GREP_VALUE_FLAGS = frozenset({'-g', '--glob', '--iglob', '-t', '--type', '-A', '-B', '-C', '-m', '--max-depth'})
STDIN_ARGV_RUNNERS = {'xargs', 'parallel'}
STDIN_ARGV_SAFE = {'echo', 'printf', 'true', 'false', ':', 'printenv'}


def operand_path_texts(token, role, program):
    # Candidate path texts for one classified operand, with the start offset
    # in `token` so quote-segment provenance stays aligned. Positional operands
    # are kept verbatim (a name such as `-falias` or `name=alias` is the file
    # the program opens); only syntactic wrappers are removed for other roles.
    def item(text, start=0):
        return (text, start)

    if role == 'literal':
        return [item(token)]
    if role == 'operand':
        candidates = [item(token)]
        if ASSIGNMENT_RE.match(token):
            # dd-style `if=path` operands also name a path in their value.
            start = token.find('=') + 1
            candidates.append(item(token[start:], start))
        return candidates
    if role == 'assignment' or role == 'option':
        if '=' in token:
            start = token.find('=') + 1
            return [item(token[start:], start)]
        return [item(token)]
    if role == 'redirect_attached':
        stripped = re.sub(r'^(?:[0-9]+|&)?[<>|]+', '', token)
        return [item(stripped, len(token) - len(stripped))]
    if role == 'dynamic_short':
        flags = FILE_FLAGS.get(program, ()) + TEXT_FLAGS.get(program, ())
        candidates = [item(token)]
        for i, char in enumerate(token[1:], 1):
            if '-' + char in flags and token[i + 1:]:
                candidates.append(item(token[i + 1:], i + 1))
                break
        return candidates
    if role == 'attached':
        flags = FILE_FLAGS.get(program, ())
        for i, char in enumerate(token[1:], 1):
            if '-' + char in flags:
                suffix = token[i + 1:]
                return [item(suffix or token, (i + 1) if suffix else 0)]
    return [item(token)]


def stdin_argv_program(group):
    normalized = without_redirections(group)
    rest = strip_prefixes(group)
    prefixes = normalized[:len(normalized) - len(rest)] if rest else normalized
    if any(os.path.basename(token) in STDIN_ARGV_RUNNERS for token in prefixes if not ASSIGNMENT_RE.match(token)):
        return os.path.basename(rest[0]) if rest else 'echo'
    if rest and os.path.basename(rest[0]) in STDIN_ARGV_RUNNERS:
        inner, index = rest[1:], 0
        while index < len(inner) and inner[index].startswith('-'):
            option = inner[index]
            index += 1
            if option == '--':
                break
        return os.path.basename(inner[index]) if index < len(inner) else 'echo'
    return None


MULTI_WORD_EXPANSION_RE = re.compile(r"^\$(?:@|\{(?:@[^}]*|[^}]*\[@\][^}]*|![^}]*@)\})")


def has_brace_expansion(token, literal, start):
    depth, comma = 0, False
    for j in range(start, len(token)):
        if j < len(literal) and literal[j]:
            continue
        char = token[j]
        if char == '{':
            depth += 1
        elif char == '}':
            depth -= 1
            if depth == 0:
                return comma or '..' in token[start:j]
        elif char == ',' and depth == 1:
            comma = True
    return False


def has_unquoted_glob_or_expansion(token, literal):
    for i, char in enumerate(token):
        quoted = literal[i] if i < len(literal) else False
        if quoted == 'd':
            # "$@" and "${a[@]}" still expand to one word per element.
            if char == '$' and MULTI_WORD_EXPANSION_RE.match(token[i:]):
                return True
            continue
        if quoted:
            continue
        if char == '$' or char in '*?[':
            return True
        if char == '{' and has_brace_expansion(token, literal, i):
            return True
    return False


def token_literal(group, index):
    return group.literal_chars[index] if index < len(group.literal_chars) else []


def token_segments(group, index):
    segs = getattr(group, "quote_segments", None)
    if segs is None or index >= len(segs):
        return None
    return segs[index]


def path_operand_positions(group):
    # Default operands to paths; exclude known text and script positions.
    # Returns {token index: syntactic role}.
    rest_ids = set(strip_prefix_indices(group))
    rest = strip_prefixes(group)
    program = os.path.basename(rest[0]) if rest else ''
    text_flags = TEXT_FLAGS.get(program, ())
    file_flags = FILE_FLAGS.get(program, ())
    operand, skip_next, skip_as_path, pattern_seen, end_of_options = 0, False, False, False, False
    positions = {}
    value_flags = GREP_VALUE_FLAGS if program in ('grep', 'rg') else frozenset()

    def keep_redirect(index):
        return str(positions.get(index, '')).startswith('redirect')

    def mark_text_slot(index, token, role='operand'):
        if has_unquoted_glob_or_expansion(token, token_literal(group, index)):
            positions[index] = role

    for index, token in enumerate(group):
        redirect = re.match(r'^(?:[0-9]+|&)?(?:>\||>>?|<>|<<-?|<)(.*)$', token)
        if redirect:
            if token.startswith('<<'):
                skip_next, skip_as_path = not redirect.group(1), False
            elif redirect.group(1):
                positions[index] = 'redirect_attached'
            elif index + 1 < len(group):
                positions[index + 1] = 'redirect_target'
            continue
        if skip_next:
            if not keep_redirect(index):
                if skip_as_path or has_unquoted_glob_or_expansion(token, token_literal(group, index)):
                    positions[index] = 'operand'
            skip_next, skip_as_path = False, False
            continue
        if keep_redirect(index):
            continue
        if index not in rest_ids:
            if not token.startswith('-'):
                positions.setdefault(index, 'assignment' if ASSIGNMENT_RE.match(token) else 'operand')
            continue
        if operand == 0:
            positions[index] = 'operand'
            operand += 1
            continue
        if not end_of_options and token == '--':
            end_of_options = True
            operand += 1
            continue
        if end_of_options:
            positions[index] = 'literal'
            operand += 1
            continue
        if token.startswith('-'):
            if token.startswith('--'):
                name, eq, _value = token.partition('=')
                if name in text_flags:
                    pattern_seen = True
                    if eq:
                        mark_text_slot(index, token, 'option')
                    else:
                        skip_next, skip_as_path = True, False
                elif name in file_flags:
                    pattern_seen = True
                    if eq:
                        positions[index] = 'option'
                    else:
                        skip_next, skip_as_path = True, True
                elif has_unquoted_glob_or_expansion(token, token_literal(group, index)):
                    positions[index] = 'operand'
                elif eq:
                    positions[index] = 'option'
                elif name in value_flags:
                    skip_next, skip_as_path = True, False
            else:
                if has_unquoted_glob_or_expansion(token, token_literal(group, index)):
                    # Keep the whole word, and also check any value a
                    # recognized file or text flag carries attached.
                    positions[index] = 'dynamic_short'
                else:
                    consumed = False
                    for i, char in enumerate(token[1:], 1):
                        flag = '-' + char
                        if flag in text_flags or flag in file_flags:
                            attached = token[i + 1:]
                            pattern_seen = True
                            if attached:
                                if flag in file_flags:
                                    positions[index] = 'attached'
                            elif flag in file_flags:
                                skip_next, skip_as_path = True, True
                            else:
                                skip_next, skip_as_path = True, False
                            consumed = True
                            break
                        if flag in value_flags and i + 1 == len(token):
                            skip_next, skip_as_path = True, False
                            consumed = True
                            break
                    if not consumed and '=' in token:
                        positions[index] = 'option'
        elif program in NON_PATH_PROGRAMS:
            pass
        elif program in GREP_FAMILY and not pattern_seen:
            pattern_seen = True
            mark_text_slot(index, token)
        else:
            positions[index] = 'operand'
        operand += 1
    return positions


# SCRATCH_SAFE_PROGRAMS_FRAGMENT
FILE_FLAGS = SCRATCH_PATTERN_FILE_FLAGS


def nested_command_groups(group):
    nested = []
    for body in nested_shell_bodies(group):
        inner = command_groups(body)
        nested.extend(inner)
        for child in inner:
            nested.extend(nested_command_groups(child))
    return nested


def other_groups_are_scratch_safe(groups, index, include_own_nested=True):
    # `include_own_nested` False judges only the siblings (and their nested
    # bodies): what a group's own nested `-c` body inherits as its enclosing
    # trust must not be lowered by that body itself.
    others = []
    for i, group in enumerate(groups):
        if i != index:
            others.append(group)
        if i != index or include_own_nested:
            others.extend(nested_command_groups(group))
    return all(group_is_scratch_safe(group) for group in others)


def relocation_places_link(rest, policy, current):
    """A move, link-preserving copy, extraction or git write into the
    conversation scratch can plant a link the later readers only check at
    their own time. The verdict is shared with the data-dir guard."""
    info = parse_placement(rest)
    if not info:
        return False
    cwd = current or policy["workspace_path"]
    return placement_plants_link(
        info,
        lambda token: within_conversation_scratch(resolve_path(token, policy, cwd), policy),
        lambda token: lexical_path(token, policy, cwd))


def reader_walks_scratch_escape(group, policy, current):
    """A link-following recursive reader that reaches scratch follows whatever
    links scratch already holds; deny when one leaves the allowance."""
    cwd = current or policy["workspace_path"]

    def in_allowance(token):
        if "$" in token:
            return False
        try:
            return within_conversation_scratch(resolve_path(token, policy, cwd), policy)
        except Exception:
            return False

    try:
        cwd_inside = within_conversation_scratch(os.path.realpath(cwd), policy)
    except Exception:
        cwd_inside = True
    return link_following_reads_scratch(group, in_allowance, cwd_inside)


def link_creation_touches_protected(group, policy, current):
    for view in placement_views(group):
        if view and link_view_touches_protected(view, policy, current):
            return True
    return False


def link_view_touches_protected(rest, policy, current):
    program = os.path.basename(rest[0]) if rest else ""
    if relocation_places_link(rest, policy, current):
        return True
    if program == "ln":
        pass
    elif program == "cp" and cp_creates_links(rest):
        pass
    else:
        return False
    targets, destinations, dest_dir = parse_link_operands(rest)
    cwd = current or policy["workspace_path"]
    for dest in destinations:
        dest_resolved = resolve_path(dest, policy, cwd)
        if within_conversation_scratch(dest_resolved, policy):
            return True
        if path_is_protected(dest, policy, cwd):
            return True
    parents = []
    if dest_dir is not None:
        parents.append(resolve_path(dest_dir, policy, cwd))
    elif len(destinations) == 1:
        dest_resolved = resolve_path(destinations[0], policy, cwd)
        parents.append(os.path.dirname(dest_resolved) or cwd)
    elif destinations:
        dest_resolved = resolve_path(destinations[0], policy, cwd)
        parents.append(os.path.dirname(dest_resolved) or cwd)
    for target in targets:
        for parent in [cwd] + parents:
            if path_is_protected(target, policy, parent):
                return True
    return False


def operand_touches_protected(candidate, policy, current, program, is_redirect, literal=None, segments=None, trust_missing_scratch=True):
    expanded = expand_exported(candidate, literal, segments, shell_token=True)
    if '$' in expanded or re.match(r"^~[^/]", expanded):
        # echo/printf argv text is data; a redirect target is always opened.
        if is_redirect or program not in PATH_TEXT_PROGRAMS:
            fail_closed("unresolved shell path expansion")
        return False
    if expanded == '~' or expanded.startswith('~/'):
        expanded = policy['process_home'] + expanded[1:]
    expanded = expanded.replace(chr(1), '$').replace(chr(3), '~')
    if not os.path.isabs(expanded):
        expanded = os.path.join(current or policy['workspace_path'], expanded)
    if any(c in expanded for c in '*?[') and glob_touches_protected(expanded, policy, trust_missing_scratch):
        return True
    return path_is_protected(expanded, policy, current, pre_expanded=True, trust_missing_scratch=trust_missing_scratch)


def command_touches_protected(command, policy, cwd, enclosing_trust=True):
    current = cwd
    groups = command_groups(command)
    reject_trusted_rebinding(command, groups)
    for group_index, group in enumerate(groups):
        rest = strip_prefixes(group)
        inner = stdin_argv_program(group)
        if inner is not None and inner not in STDIN_ARGV_SAFE:
            fail_closed("stdin-to-argv runners cannot be inspected for protected paths")
        program = os.path.basename(rest[0]) if rest else ''
        if link_creation_touches_protected(group, policy, current):
            return True
        if reader_walks_scratch_escape(group, policy, current):
            escape = scratch_tree_has_escape(policy)
            if escape:
                kind, detail = escape
                if kind == "limit":
                    fail_closed("A link-following reader is denied because %s holds more than %d entries, "
                                "too many to check for links; remove files from it, then retry."
                                % (detail, SCRATCH_WALK_LIMIT))
                fail_closed("A link-following reader (rg -L, grep -R, find -L, ...) is denied while this "
                            "conversation's scratch holds a link to a directory or protected state "
                            "outside scratch (%s); remove that link, then retry." % detail)
        # Python `-c` / heredoc / piped-stdin bodies are Python source, not
        # shell. Protected-root spellings in those bodies are scanned by
        # python_body_touches_protected.
        python_trust = enclosing_trust and other_groups_are_scratch_safe(groups, group_index)
        for body in python_group_source_bodies(group):
            if python_body_touches_protected(body, policy, current, python_trust):
                return True
        # Scratch operands are trusted only when every other group, including
        # nested shell bodies, is a read-only program. Existence at check
        # time is not trust: an earlier group can replace the path. Nested
        # `-c` bodies inherit this group's distrust so a one-group inner
        # command cannot reset the allowance.
        trust_missing_scratch = enclosing_trust and other_groups_are_scratch_safe(groups, group_index)
        sibling_trust = enclosing_trust and other_groups_are_scratch_safe(
            groups, group_index, include_own_nested=False)
        nested_bodies = nested_shell_bodies(group)
        rest_ids = strip_prefix_indices(group)
        program_index = rest_ids[0] if rest_ids else None
        for index, role in sorted(path_operand_positions(group).items()):
            token = group[index]
            literal = token_literal(group, index)
            segments = token_segments(group, index)
            # Preserve quoted/escaped expansion characters during resolution.
            # True is single-quoted or escaped (literal $); double-quoted
            # characters are recorded as a distinct truthy marker so pattern
            # slots can tell unquoted expansions from "$X".
            protected_text = ''.join({'$': chr(1), '~': chr(3)}.get(c, c) if i < len(literal) and literal[i] is True else c
                                     for i, c in enumerate(token))
            is_redirect = role.startswith('redirect')
            if (is_redirect or program not in PATH_TEXT_PROGRAMS) and any(
                    char == '{' and not (i < len(literal) and literal[i]) and has_brace_expansion(token, literal, i)
                    for i, char in enumerate(token)):
                fail_closed("unresolved shell brace expansion")
            for candidate, offset in operand_path_texts(protected_text, role, program):
                cand_literal = literal[offset:offset + len(candidate)] if literal else []
                cand_segments = segments[offset:offset + len(candidate)] if segments is not None else None
                # The program word is a PATH lookup, not a scratch file, even
                # after `cd` into scratch. Missing-scratch distrust applies to
                # real operands (`cat up/state.db`), not to `python3` itself.
                token_trust = trust_missing_scratch or index == program_index
                if program in ("cd", "pushd", "popd"):
                    token_trust = True
                if program in NO_FILESYSTEM_PROGRAMS and not is_redirect:
                    # Their arguments are text, never opened.
                    token_trust = True
                if candidate and not candidate.startswith('&') and operand_touches_protected(
                        candidate, policy, current, program, is_redirect, cand_literal, cand_segments,
                        token_trust):
                    return True
        if rest and rest[0] in ("cd", "pushd", "popd"):
            if len(rest) != 2 or rest[1] == "-" or re.match(r"^~[^/]", rest[1]) or any(c in rest[1] for c in "`*?["):
                return True
            if os.environ.get("CDPATH") and not rest[1].startswith(("/", "./", "../")) and rest[1] not in (".", ".."):
                # An inherited CDPATH makes bash search other directories for
                # a relative operand, so the tracked cwd could be wrong.
                return True
            rest_ids = strip_prefix_indices(group)
            arg_index = rest_ids[1] if len(rest_ids) > 1 else None
            arg_literal = token_literal(group, arg_index) if arg_index is not None else []
            arg_segments = token_segments(group, arg_index) if arg_index is not None else None
            expanded = expand_exported(rest[1], arg_literal, arg_segments, shell_token=True)
            if "$" in rest[1] and expanded == rest[1]:
                return True
            if "$" in expanded:
                return True
            current = resolve_path(expanded, policy, current, pre_expanded=True)
            # realpath already follows a planted link out of scratch. Trust
            # the conversation directory itself so `cd <scratch> && python3`
            # keeps a tracked cwd for the Python scan.
            if path_is_protected(current, policy, pre_expanded=True, trust_missing_scratch=True):
                return True
        elif not (sibling_trust if nested_bodies else trust_missing_scratch) and (
                program not in NO_FILESYSTEM_PROGRAMS):
            # A distrusted group that names no path still reads its cwd. After
            # `cd` into scratch, `rg .` walks a same-command planted link.
            # `cd <scratch> && python3` stays allowed: that python group's
            # own trust is still True because `cd` is read-only. Programs that
            # never touch the filesystem (`echo done`) have no cwd to read, and
            # a shell wrapper's cwd is judged where its nested body runs, with
            # only its siblings counted against it.
            tracked = current or policy.get("workspace_path")
            if isinstance(tracked, str) and tracked:
                try:
                    resolved_cwd = os.path.realpath(tracked)
                except Exception:
                    return True
                if within_conversation_scratch(resolved_cwd, policy):
                    return True
        for body in nested_bodies:
            if command_touches_protected(body, policy, current, enclosing_trust=sibling_trust):
                return True
    return False


def vcs_mutation(rest):
    if not rest:
        return False
    program = os.path.basename(rest[0])
    value_flags = {"-C", "-c", "-R", "--repo", "--repository", "--hostname", "-H", "--git-dir", "--work-tree", "--config", "--config-file", "--at-operation"}
    index = 1
    while index < len(rest) and rest[index].startswith("-"):
        index += 2 if rest[index] in value_flags else 1
    args = rest[index:]
    if not args:
        return False
    if program == "git":
        return args[0] in {"reset", "apply", "checkout", "restore", "commit", "stash", "clean", "merge", "rebase", "cherry-pick", "revert", "add", "rm", "mv"}
    if program == "jj":
        return args[0] in {"new", "describe", "squash", "restore", "abandon", "edit", "rebase", "commit", "split", "sparse", "undo", "revert", "bookmark"}
    if program == "gh" and args[0] == "api":
        for i, arg in enumerate(args[1:], 1):
            if arg in ("-f", "-F", "--field", "--raw-field", "--input") or arg.startswith(("-f", "-F", "--field=", "--raw-field=", "--input=")):
                return True
            if arg in ("-X", "--method") and i + 1 < len(args) and args[i + 1].upper() not in ("GET", "HEAD", "OPTIONS"):
                return True
            if arg not in ("-X", "--method") and arg.startswith(("-X", "--method=")) and arg.split("=", 1)[-1].removeprefix("-X").upper() not in ("GET", "HEAD", "OPTIONS"):
                return True
    return False


def is_recursive_rm(rest):
    if not rest or os.path.basename(rest[0]) != "rm":
        return False
    for token in rest[1:]:
        if token == "--recursive" or token == "-r" or token == "-R":
            return True
        if token.startswith("-") and not token.startswith("--") and "r" in token.lower():
            return True
    return False


NON_WRITING_KINDS = ("reviewer", "triage", "answer_agent", "review_guide", "progression")
SED_RANGE_RE = re.compile(r"[0-9$]+(?:,[0-9$]+)?p")


def read_only_sed(args, worker_kind):
    # Reviewer and triage never run sed. The other non-writing kinds may be
    # granted `sed -n`, which is only a reader for a plain line-range print.
    if worker_kind in ("reviewer", "triage"):
        return False
    if not args or args[0] != "-n":
        return False
    # GNU sed permutes options, so a trailing `-i` or `-e 'w out'` would still
    # write; every remaining argument must be a plain file operand.
    return len(args) >= 2 and SED_RANGE_RE.fullmatch(args[1]) is not None and not any(a.startswith("-") for a in args[2:])


def structural_command_reason(command, policy, worker_kind, cwd):
    for group in iter_groups(command):
        rest = strip_prefixes(group)
        normalized = without_redirections(group)
        prefixes = normalized[:len(normalized) - len(rest)]
        if any(os.path.basename(token) == "sudo" for token in prefixes):
            return "sudo is structurally denied for Antigravity workers"
        if not rest:
            continue
        base = os.path.basename(rest[0])
        if base == "sudo":
            return "sudo is structurally denied for Antigravity workers"
        if base == "bossctl":
            return "bossctl is coordinator-only and is structurally denied for workers"
        if is_recursive_rm(rest):
            return "destructive recursive removal is structurally denied"
    if command_touches_protected(command, policy, cwd):
        return "command accesses protected Antigravity or Boss state"
    if worker_kind in NON_WRITING_KINDS:
        if any(has_redirect(body) for body in inspected_commands(command)):
            return "%s workers must not perform shell-mediated writes" % (worker_kind,)
        for group in iter_groups(command):
            base = basename_of(group)
            if base in WRITE_PROGRAMS:
                return "%s workers must not run write command %s" % (worker_kind, base)
            rest = strip_prefixes(group)
            if not rest:
                continue
            prog = os.path.basename(rest[0])
            if prog in REVIEWER_BLOCKED or prog == "osascript" or is_python_program(prog):
                return "%s workers must not execute uninspectable interpreter bodies" % worker_kind
            if vcs_mutation(rest):
                return "%s workers must not mutate repository or GitHub state" % worker_kind
            if prog == "find" and any(t == "-delete" or t.startswith(("-fprint", "-fls")) for t in rest[1:]):
                return "%s workers must not write find results" % worker_kind
            if prog == "sort" and any(t == "--output" or t.startswith(("-o", "--output=")) for t in rest[1:]):
                return "%s workers must not write sort output" % worker_kind
            if prog in ("patch", "awk", "gawk"):
                return "%s workers must not execute file-mutating text scripts" % worker_kind
            if prog == "sed" and not read_only_sed(rest[1:], worker_kind):
                return "%s workers must not execute file-mutating text scripts" % worker_kind
    return None


def manage_task_reason(native_name, args):
    if native_name != "manage_task":
        return None
    action = first_str(args, ("Action", "action", "TaskAction", "taskAction", "method", "Method"))
    blob = json.dumps(args)
    if action == "send_input" or "send_input" in blob:
        return "manage_task send_input is denied so stdin cannot become an uninspected command channel"
    return "manage_task is denied for Antigravity workers"


def structural_reason(native_name, args, canonical, policy):
    worker_kind = policy.get("worker_kind")
    if native_name == "browser_subagent":
        return "browser_subagent is structurally disabled until its tool path is qualified"
    manage = manage_task_reason(native_name, args)
    if manage:
        return manage
    if args.get("BypassSandbox") is True or canonical["tool_input"].get("BypassSandbox") is True:
        return "BypassSandbox is denied for Antigravity workers"
    if native_name not in KNOWN_TOOLS and not canonical["tool_name"].startswith("mcp__"):
        if native_name:
            return "unknown Antigravity tool %r is denied" % (native_name,)
        return "tool call is missing a name"
    protected = policy.get("protected_paths") or []
    if not isinstance(protected, list):
        protected = []
    protected = [p for p in protected if isinstance(p, str)]
    cwd = canonical.get("cwd")
    if isinstance(cwd, str) and path_is_protected(cwd, policy):
        return "working directory accesses protected Antigravity or Boss state"
    file_path = canonical["tool_input"].get("file_path")
    if isinstance(file_path, str) and path_is_protected(file_path, policy, canonical.get("cwd")):
        return "refusing access to protected Antigravity or Boss state: %s" % (file_path,)
    if worker_kind in ("reviewer", "triage") and native_name in ("write_file", "edit_file"):
        if (
            worker_kind == "reviewer"
            and native_name == "write_file"
            and isinstance(file_path, str)
            and is_artifact_write(file_path, policy, canonical.get("cwd"))
        ):
            return None
        return "%s workers must not modify files" % (worker_kind,)

    command = canonical["tool_input"].get("command")
    if isinstance(command, str):
        reason = structural_command_reason(command, policy, worker_kind, canonical.get("cwd"))
        if reason:
            return reason
    return None


def is_artifact_write(path, policy, cwd=None):
    allowed = list(policy.get("artifact_write_paths") or [])
    env_path = os.environ.get("BOSS_STRUCTURED_OUTPUT")
    if isinstance(env_path, str) and env_path and os.path.isabs(env_path):
        allowed.append(env_path)
    if not allowed:
        return False
    resolved = resolve_path(path, policy, cwd)
    for artifact in allowed:
        if not isinstance(artifact, str) or not artifact:
            continue
        if resolved == os.path.realpath(artifact):
            return True
    return False


def guard_applies(matcher, canonical_name):
    if matcher in ("*", ".*", ""):
        return True
    if matcher == "Bash":
        return canonical_name == "Bash"
    return matcher == canonical_name


def run_bounded(argv, **kwargs):
    data = kwargs.pop("input")
    timeout = kwargs.pop("timeout")
    kwargs.pop("capture_output", None)
    # The Rust probe owns a bounded process group. Keep probe descendants in
    # that group so its outer deadline also kills a hung forwarder or guard.
    new_session = os.environ.get("BOSS_AGY_PROBE") != "1"
    child = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, start_new_session=new_session, **kwargs)
    try:
        stdout, stderr = child.communicate(data, timeout=timeout)
    except subprocess.TimeoutExpired:
        os.killpg(child.pid if new_session else os.getpgrp(), signal.SIGKILL)
        child.communicate()
        raise
    return subprocess.CompletedProcess(argv, child.returncode, stdout, stderr)


def run_guards(policy, canonical, rewrites=0, synthetic=False):
    commands = []
    bodies = set()
    stripped = set()
    if not synthetic and canonical.get("tool_name") == "Bash":
        original = canonical["tool_input"]["command"]
        for body in inspected_commands(original):
            if body != original:
                commands.append(body)
                bodies.add(body)
            for group in command_groups(body):
                normalized = without_redirections(group)
                if normalized and normalized != list(group):
                    form = shlex.join(normalized)
                    commands.append(form)
                    stripped.add(form)
        for command in commands:
            nested = dict(canonical)
            nested["tool_input"] = dict(canonical["tool_input"], command=command)
            # Tell guards that read redirections themselves that this form had
            # them removed on purpose (a form that is also a real nested body
            # keeps them).
            if command in stripped and command not in bodies:
                nested["redirects_stripped"] = True
            run_guards(policy, nested, rewrites, synthetic=True)
    guards = policy.get("guards")
    if not isinstance(guards, list) or not guards:
        fail_closed("authorization policy guards must be a nonempty array")
    canonical_name = canonical.get("tool_name")
    for guard in guards:
        if not isinstance(guard, dict):
            fail_closed("malformed guard entry in authorization policy")
        # Run the push gate once with all inspected forms. This preserves
        # nested/redirect-normalized push detection without repeating the gate.
        if synthetic and guard.get("run_once"):
            continue
        matcher = guard.get("matcher") or "*"
        if not guard_applies(matcher, canonical_name):
            continue
        command = guard.get("command")
        if not isinstance(command, str) or not command:
            fail_closed("guard entry is missing a command")
        guard_input = canonical
        if guard.get("run_once") and commands:
            # Join with a standalone ";" token: the guard splits command groups
            # only on standalone delimiter tokens and treats newlines as plain
            # whitespace, so a newline join would glue the forms onto the
            # first group of the original and hide a push from it.
            guard_input = dict(canonical)
            guard_input["tool_input"] = dict(canonical["tool_input"],
                command=" ; ".join(commands + [canonical["tool_input"]["command"]]))
        try:
            result = run_bounded(
                ["/bin/sh", "-c", command],
                input=json.dumps(guard_input),
                capture_output=True,
                text=True,
                timeout=guard.get("timeout_sec", 30),
            )
        except Exception as exc:
            fail_closed("failed to exec guard command: %r" % (exc,))
        if result.stderr:
            sys.stderr.write(result.stderr)
        if result.returncode != 0:
            fail_closed("guard exited nonzero or by signal: %s" % result.returncode)
        raw = result.stdout.strip()
        try:
            decision_obj = json.loads(raw) if raw else None
        except Exception:
            fail_closed("guard produced non-JSON stdout (exit=%s): %r" % (result.returncode, raw[:500]))
        if not isinstance(decision_obj, dict):
            fail_closed("guard produced no decision object (exit=%s)" % (result.returncode,))
        hook = decision_obj.get("hookSpecificOutput", {})
        if not isinstance(hook, dict):
            fail_closed("guard hookSpecificOutput is not an object")
        decision = decision_obj.get("decision", hook.get("permissionDecision"))
        rewrite = hook.get("updatedInput", decision_obj.get("updatedInput", decision_obj.get("overwrite")))
        if rewrite is not None:
            if decision in (None, "approve", "allow"):
                decision = "approve"
            else:
                rewrite = None
        reason = decision_obj.get("reason")
        if decision in ("block", "deny"):
            emit("deny", reason=reason or "guard denied the tool call")
        if decision in ("approve", "allow"):
            if rewrite is not None:
                if synthetic:
                    fail_closed("nested guard rewrites cannot be applied to the native command")
                before = dict(canonical["_native_args"])
                apply_rewrite(policy, canonical, rewrite)
                if before != canonical["_native_args"]:
                    if rewrites >= 4:
                        fail_closed("guard rewrite chain did not converge")
                    # Earlier guards must also approve the changed input.
                    run_guards(policy, canonical, rewrites + 1)
                    return
            continue
        fail_closed("guard emitted unrecognised decision %r (exit=%s)" % (decision, result.returncode))



def apply_rewrite(policy, canonical, rewrite):
    if not isinstance(rewrite, dict):
        fail_closed("guard updatedInput must be an object")
    aliases = {
        "command": ("CommandLine", "command", "commandLine"),
        "cwd": ("Cwd", "cwd", "workingDirectory"),
        "file_path": ("Path", "path", "TargetFile", "targetFile", "target_file", "file_path", "AbsolutePath", "absolutePath"),
        "content": ("Contents", "contents", "Content", "content"),
    }
    args = dict(canonical["_native_args"])
    args.update({k: v for k, v in rewrite.items() if k not in aliases})
    for key, names in aliases.items():
        if key in rewrite:
            for name in names:
                if name in args:
                    args[name] = rewrite[key]
            if not any(name in args for name in names):
                args[names[0]] = rewrite[key]
    native = canonical["agy_tool_name"]
    _, _, rewritten = canonicalise({"cwd": canonical.get("cwd"), "toolCall": {"name": native, "args": args}})
    reason = structural_reason(native, args, rewritten, policy)
    if reason:
        emit("deny", reason=reason)
    canonical.update(rewritten)
    canonical["_native_args"] = args



def forward_progress(raw_stdin, policy):
    forwarder = policy.get("forwarder")
    if not isinstance(forwarder, str) or not forwarder:
        fail_closed("authorization policy is missing the progress forwarder")
    if not os.path.isfile(forwarder) or not os.access(forwarder, os.X_OK):
        fail_closed("progress forwarder is missing or not executable: %s" % (forwarder,))
    env = os.environ.copy()
    if env.get("BOSS_AGY_PROBE") == "1":
        # Exercise the real forwarder against a private sink, including its
        # executable bit and transport, without publishing synthetic activity.
        temporary = tempfile.TemporaryDirectory(prefix="agy-probe-")
        sink = socket.socket(socket.AF_UNIX)
        sink.bind(temporary.name + "/events.sock")
        sink.listen(1)
        sink.settimeout(16)
        env.update(BOSS_EVENTS_SOCKET=temporary.name + "/events.sock",
                   BOSS_EVENT_SPOOL=temporary.name, BOSS_WORKSPACE=temporary.name)
        def drain():
            try:
                connection, _ = sink.accept()
                with connection:
                    while connection.recv(65536):
                        pass
            except OSError:
                pass
        threading.Thread(target=drain, daemon=True).start()
    try:
        result = run_bounded(
            [forwarder, "PreToolUse"],
            env=env,
            input=raw_stdin,
            capture_output=True,
            text=True,
            timeout=15,
        )
    except Exception as exc:
        fail_closed("progress forwarder failed to exec: %r" % (exc,))
    if result.stderr:
        sys.stderr.write(result.stderr)
    if result.returncode != 0:
        fail_closed(
            "progress forwarder exited %s; refusing to authorize after a delivery failure"
            % (result.returncode,)
        )


def single_simple_command(command):
    # The one command group of `command`, or None when it is anything more
    # than a single simple command: a list, pipeline, background job, subshell
    # or brace group, a leading assignment, a launcher prefix, or anything
    # holding a command substitution.
    if has_substitution(command):
        return None
    records = command_records(command)
    if any(record.error or record.boundary not in (None, ";") for record in records):
        return None
    groups = [record for record in records if record]
    if len(groups) != 1:
        return None
    group = groups[0]
    words = [group[index] for index in without_redirection_indices(group)]
    if not words or strip_prefix_offset(expand_env_split_string(words)) != 0:
        return None
    return group


def resolved_words(group, count):
    # The first `count` words of a simple command as bash passes them, with
    # the engine-provided path variables resolved. None when there are fewer
    # words, or a word's quoting cannot be followed. A single-quoted or escaped
    # `$` is text and stays; so does an expansion of any other variable.
    indices = without_redirection_indices(group)
    if len(indices) < count:
        return None
    words = []
    for index in indices[:count]:
        token = group[index]
        if "$" in token:
            segments = token_segments(group, index)
            if segments is None:
                return None
            token = expand_exported(token, token_literal(group, index), segments, shell_token=True)
        words.append(token)
    return words


def command_grant_covers(command, grants):
    # A grant is a command prefix: it covers one simple command whose leading
    # words are the prefix. Words are compared as resolved, so a grant for
    # `"$BOSS_BIN" propose` names the program BOSS_BIN holds, however the
    # expansion is quoted, and never a literal `$BOSS_BIN`. A grant with an
    # expansion this process cannot resolve covers nothing.
    group = single_simple_command(command)
    if group is None:
        return False
    for grant in grants:
        prefix = single_simple_command(grant)
        if prefix is None:
            continue
        wanted = resolved_words(prefix, len(without_redirection_indices(prefix)))
        if not wanted or any("$" in word for word in wanted):
            continue
        if resolved_words(group, len(wanted)) == wanted:
            return True
    return False


def approval_for_call(policy, canonical):
    # Reached only after the structural checks and every guard have passed.
    # An allowlist kind's commands are decided here rather than by the CLI's
    # allow rules: the CLI grants a rule whose program is a shell variable
    # only on its exact text, so `"$BOSS_BIN" propose done ...` never ran.
    # Everything a grant does not cover keeps the kind's deny-by-default
    # answer, which leaves native file calls to the session's read grants.
    approval = policy["approval"]
    if approval != "deny_unless_prior_grant" or canonical.get("tool_name") != "Bash":
        return approval
    command = canonical["tool_input"].get("command")
    if isinstance(command, str) and command_grant_covers(command, policy["command_grants"]):
        return "auto_approve"
    return approval


def authorize_payload(payload, policy, raw_stdin):
    if not isinstance(payload, dict):
        fail_closed("stdin payload was not a JSON object")
    verify_binding(policy)
    native_name, args, canonical = canonicalise(payload)
    canonical["_native_args"] = dict(args)
    # The conversation id comes from agy's own hook payload, never from the
    # tool arguments the model controls. It scopes the scratch allowance.
    policy["conversation_id"] = canonical.get("session_id")
    reason = structural_reason(native_name, args, canonical, policy)
    if reason:
        emit("deny", reason=reason)
    run_guards(policy, canonical)
    overwrite = {key: value for key, value in canonical["_native_args"].items() if key not in args or args[key] != value}
    authorized(policy, canonical, overwrite=overwrite)


def main():
    raw_stdin = sys.stdin.read()
    forward_progress(raw_stdin, {"forwarder": os.environ.get("BOSS_AGY_FORWARDER")})
    try:
        payload = json.loads(raw_stdin) if raw_stdin else None
    except Exception:
        fail_closed("stdin payload was not valid JSON: %r" % (raw_stdin[:500],))
    policy = load_policy()
    authorize_payload(payload, policy, raw_stdin)


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        fail_closed("authorization adapter failed: %s" % exc)
