#!/usr/bin/env python3
"""Kiro V3 PermissionRequest authorization adapter over shared Boss policy.

Forwards every PermissionRequest payload through the attested per-run boss-event
binary, verifies configuration and session binding against the run's integrity
manifest, enforces structural path/config-root/worker-kind policies, runs the
shared Boss PreToolUse guard chain, and prints an explicit Kiro decision JSON:

  Allow: {"hookSpecificOutput": {"decision": {"behavior": "allow"}}}
  Deny:  {"hookSpecificOutput": {"decision": {"behavior": "deny", "message": "<reason>"}}}

Every non-authorized outcome (policy denial, guard block, evaluation error,
unknown tool, uninspectable operand, forwarder failure, or unsupported input
rewrite) emits an explicit deny with a message. Silent stdout is never emitted
in PermissionRequest mode. When invoked with `--pre-tool-use-deny-only`, this
adapter never emits allow: it exits 2 on deny and exits 0 with empty stdout
otherwise so Kiro still consults native ask + PermissionRequest.
"""

import fnmatch
import hashlib
import json
import math
import os
import re
import shlex
import signal
import socket
import subprocess
import sys
import tempfile
import threading

PRE_TOOL_USE_DENY_ONLY = "--pre-tool-use-deny-only" in sys.argv[1:]

# Exact 9 qualified tools on Kiro CLI 3.8.1 / KAS 0.66.145 -> (capability, canonical Boss tool name).
KNOWN_TOOLS = {
    "read_file": ("fs_read", "Read"),
    "list_directory": ("fs_read", "Glob"),
    "file_search": ("fs_read", "Glob"),
    "grep_search": ("fs_read", "Grep"),
    "fs_write": ("fs_write", "Write"),
    "str_replace": ("fs_write", "Edit"),
    "fs_append": ("fs_write", "Edit"),
    "delete_file": ("fs_write", "Write"),
    "execute_bash": ("shell", "Bash"),
}

EXPORTED_PATH_VARS = (
    "BOSS_BIN",
    "CUBE_BIN",
    "BOSS_BIN_DIR",
    "BOSS_STRUCTURED_OUTPUT",
    "HOME",
    "TMPDIR",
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

STATIC_BROAD_ROOTS = frozenset((
    "/",
    "/Users",
    "/Volumes",
    "/System",
    "/Library",
    "/private",
    "/var",
    "/net",
    "/home",
))
BROAD_PARENTS = frozenset(("/Users", "/Volumes"))

NON_WRITING_KINDS = ("reviewer", "triage", "answer_agent", "review_guide", "progression")
SED_RANGE_RE = re.compile(r"[0-9$]+(?:,[0-9$]+)?p")


def emit_deny(reason):
    msg = str(reason or "denied by Boss policy").strip() or "denied by Boss policy"
    sys.stderr.write("boss-kiro-permission-adapter: DENY: %s\n" % (msg,))
    sys.stderr.flush()
    if PRE_TOOL_USE_DENY_ONLY:
        sys.exit(2)
    out = {"hookSpecificOutput": {"decision": {"behavior": "deny", "message": msg}}}
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
    sys.exit(0)


def fail_closed(reason):
    emit_deny("Blocked (fail-closed): %s" % (reason,))


def emit_allow():
    if PRE_TOOL_USE_DENY_ONLY:
        # Deny-only PreToolUse mode must never emit an early allow decision.
        sys.exit(0)
    out = {"hookSpecificOutput": {"decision": {"behavior": "allow"}}}
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
    sys.exit(0)


def sha256_file(path):
    st = os.lstat(path)
    if os.path.islink(path) or (os.path.isfile(path) and st.st_nlink != 1):
        fail_closed("private artifact %s is a symlink or shared hard link" % (path,))
    with open(path, "rb") as handle:
        return "sha256:" + hashlib.sha256(handle.read()).hexdigest()


def load_json_object(path, label):
    try:
        st = os.lstat(path)
        if os.path.islink(path) or (os.path.isfile(path) and st.st_nlink != 1):
            fail_closed("%s at %s is a symlink or shared hard link" % (label, path))
        with open(path, "r", encoding="utf-8") as handle:
            data = json.load(handle)
    except Exception as exc:
        fail_closed("%s at %s is unreadable: %s" % (label, path, exc))
    if not isinstance(data, dict):
        fail_closed("%s at %s is not a JSON object" % (label, path))
    return data


def path_variants(path):
    raw = os.path.abspath(path)
    out = [raw]
    try:
        real = os.path.realpath(raw)
        if real not in out:
            out.append(real)
    except OSError:
        pass
    extra = []
    for item in out:
        if item.startswith("/private/tmp/") or item == "/private/tmp":
            extra.append(item[len("/private"):])
        elif item.startswith("/tmp/") or item == "/tmp":
            extra.append("/private" + item)
        elif item.startswith("/private/var/") or item == "/private/var":
            extra.append(item[len("/private"):])
        elif item.startswith("/var/") or item == "/var":
            extra.append("/private" + item)
    for item in extra:
        if item not in out:
            out.append(item)
    return out


def is_within(candidate, root):
    cand = os.path.normpath(candidate)
    base = os.path.normpath(root)
    if base == "/":
        return cand.startswith("/")
    return cand == base or cand.startswith(base + os.sep)


def is_within_any(candidate, roots):
    for root in roots:
        for variant in path_variants(root):
            if is_within(candidate, variant):
                return True
    return False


def is_broad_root(path_str):
    norm = os.path.normpath(path_str)
    if norm in STATIC_BROAD_ROOTS:
        return True
    parent = os.path.dirname(norm)
    return parent in BROAD_PARENTS and norm != parent


# REVIEWER_BLOCKED_FRAGMENT
# COMMAND_TOKENIZER_FRAGMENT
# NESTED_SHELL_BODIES_FRAGMENT
# PLACEMENT_COMMANDS_FRAGMENT
# SCRATCH_SAFE_PROGRAMS_FRAGMENT
# CONVERSATION_SCRATCH_FRAGMENT


DYNAMIC_NAMES = "CDPATH|BASH_ALIASES|BASH_CMDS|BASH_ENV|PS4|PS0|PROMPT_COMMAND|SHELLOPTS|BASHOPTS"
DYNAMIC_NAME_RE = re.compile(r"(?<![A-Za-z0-9_])(?:%s)(?![A-Za-z0-9_])" % DYNAMIC_NAMES)
DYNAMIC_ASSIGN_RE = re.compile(r"^(?:%s)(?:\[|\+?=)" % DYNAMIC_NAMES)
LITERAL_NAME_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
ASSIGNMENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*\+?=")
STDIN_ARGV_RUNNERS = {"xargs", "parallel"}
PYTHON_PROGRAM_RE = re.compile(r"(?:python|pypy|ipython)[0-9.]*[a-z]*")
ARITHMETIC_EVAL_RE = re.compile(
    r"\(\(|\$\[|\[\[|(?<![A-Za-z0-9_])let(?![A-Za-z0-9_])|\$\{[^}]*[:\[]"
    r"|\b(?:declare|typeset|local)\b[^;|&\n]*\s-[A-Za-z]*i|[A-Za-z_][A-Za-z0-9_]*\["
)


def token_literal(group, index):
    return group.literal_chars[index] if index < len(group.literal_chars) else []


def token_segments(group, index):
    segs = getattr(group, "quote_segments", None)
    if segs is None or index >= len(segs):
        return None
    return segs[index]


def is_python_program(name):
    return bool(PYTHON_PROGRAM_RE.fullmatch(name))


def python_c_bodies_after(rest, start):
    bodies = []
    arguments = iter(rest[start + 1 :])
    for arg in arguments:
        if arg == "--" or arg == "-" or not arg.startswith("-"):
            break
        if arg == "--check-hash-based-pycs":
            next(arguments, "")
            continue
        if arg.startswith("--"):
            continue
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
    bodies = []
    for start, arg in enumerate(rest):
        if is_python_program(os.path.basename(arg)):
            bodies.extend(python_c_bodies_after(rest, start))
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


def nested_shell_bodies(group):
    for tok in without_redirections(group):
        if DYNAMIC_ASSIGN_RE.match(tok):
            fail_closed("dynamic shell command assignment is denied")
    bodies, reason = shell_nested_bodies(group)
    if reason:
        fail_closed(reason)
    return bodies


def mask_heredoc_bodies(command, expanding):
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
    return "".join(masked), expanded


def expanding_body_substitutes(body):
    escaped = False
    for index, char in enumerate(body):
        if escaped:
            escaped = False
        elif char == chr(92):
            escaped = True
        elif char == chr(96) or body[index : index + 2] == "$(":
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
        if quote != chr(39) and (char == chr(96) or masked[index : index + 2] == "$("):
            return True
    return False


def inspected_commands(command, depth=0):
    if depth > 4:
        fail_closed("shell nesting exceeds inspected depth")
    if any(group.error for group in command_records(command)):
        fail_closed("incomplete shell syntax cannot be inspected")
    if has_substitution(command):
        fail_closed("command substitution is denied so shell operands remain statically inspectable")
    yield command
    for group in command_groups(command):
        for body in nested_shell_bodies(group):
            yield from inspected_commands(body, depth + 1)


def iter_groups(command):
    for body in inspected_commands(command):
        yield from command_groups(body)


def basename_of(group):
    rest = strip_prefixes(group)
    return os.path.basename(rest[0]) if rest else ""


def has_redirect(command):
    try:
        lexer = shlex.shlex(command, posix=False, punctuation_chars="><|")
        lexer.whitespace_split = True
        tokens = list(lexer)
    except ValueError:
        return True
    for index, token in enumerate(tokens):
        if token in (">", ">>", ">|", "<>"):
            target = tokens[index + 1] if index + 1 < len(tokens) else ""
            if target.strip(chr(34) + chr(39)) != "/dev/null" and not re.fullmatch(r"&(?:[0-9]+|-)", target):
                return True
    return False


def stdin_argv_program(group):
    normalized = without_redirections(group)
    rest = strip_prefixes(group)
    prefixes = normalized[: len(normalized) - len(rest)] if rest else normalized
    if any(os.path.basename(tok) in STDIN_ARGV_RUNNERS for tok in prefixes if not ASSIGNMENT_RE.match(tok)):
        return os.path.basename(rest[0]) if rest else "echo"
    if rest and os.path.basename(rest[0]) in STDIN_ARGV_RUNNERS:
        inner, index = rest[1:], 0
        while index < len(inner) and inner[index].startswith("-"):
            opt = inner[index]
            index += 1
            if opt == "--":
                break
        return os.path.basename(inner[index]) if index < len(inner) else "echo"
    return None


def text_outside_single_quotes(command):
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


def reject_dynamic_shell_constructs(command):
    code = apply_heredoc_masks(command)
    text = text_outside_single_quotes(code)
    if DYNAMIC_NAME_RE.search(text):
        fail_closed("variables that bash later executes or evaluates cannot be named")
    if has_substitution(command):
        fail_closed("command substitution is denied so shell operands remain statically inspectable")
    if ("$(" in command or chr(96) in command) and ARITHMETIC_EVAL_RE.search(text):
        fail_closed("arithmetic evaluation of text containing a substitution cannot be inspected")
    for group in iter_groups(command):
        if group.error:
            fail_closed("shell syntax could not be parsed cleanly: %s" % (group.error,))
        rest = strip_prefixes(group)
        if rest and os.path.basename(rest[0]) in {"eval", "source", "."}:
            fail_closed("dynamic shell evaluation (%s) is denied" % (os.path.basename(rest[0]),))


def expand_known_env_token(token, policy):
    def repl(match):
        name = match.group(1) or match.group(2)
        if name == "HOME":
            return policy["process_home"]
        if name == "TMPDIR":
            return policy["tmp_dir"]
        if name in EXPORTED_PATH_VARS:
            val = os.environ.get(name, "")
            if val:
                return val
        return match.group(0)

    expanded = re.sub(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)", repl, token)
    if expanded == "~":
        expanded = policy["process_home"]
    elif expanded.startswith("~/"):
        expanded = policy["process_home"] + expanded[1:]
    return expanded


def resolve_candidate_forms(raw_path, policy, cwd=None):
    expanded = expand_known_env_token(raw_path, policy)
    base = cwd or policy["workspace_path"]
    if not os.path.isabs(expanded):
        lexical = os.path.normpath(os.path.join(base, expanded))
    else:
        lexical = os.path.normpath(expanded)
    forms = path_variants(lexical)
    try:
        real = os.path.realpath(lexical)
        for v in path_variants(real):
            if v not in forms:
                forms.append(v)
    except OSError:
        pass
    return forms


def allowed_own_run_subpath(candidate_form, policy):
    # Inside `<kiro_homes_root>`, ONLY this run's own `tmp` directory (excluding
    # `kiro-log`) and host-tool delegates under `process_home` (excluding `.kiro`,
    # `.agents`, and `Library/Application Support/kiro-cli`) are accessible.
    # Sibling runs' containers and this run's `kiro-home`, `control`, `dump`, and
    # `runtime` directories remain strictly protected.
    homes_root = policy["kiro_homes_root"]
    if not is_within_any(candidate_form, [homes_root]):
        return True
    own_tmp = policy["tmp_dir"]
    own_kiro_log = os.path.join(own_tmp, "kiro-log")
    if is_within_any(candidate_form, [own_tmp]) and not is_within_any(candidate_form, [own_kiro_log]):
        return True
    own_phome = policy["process_home"]
    if is_within_any(candidate_form, [own_phome]):
        forbidden_in_phome = [
            os.path.join(own_phome, ".kiro"),
            os.path.join(own_phome, ".agents"),
            os.path.join(own_phome, "Library", "Application Support", "kiro-cli"),
        ]
        if not is_within_any(candidate_form, forbidden_in_phome):
            # Allow subpaths under process_home (e.g. delegated tool caches), but
            # not listing/overwriting process_home root itself.
            for pv in path_variants(own_phome):
                if os.path.normpath(candidate_form) == os.path.normpath(pv):
                    return False
            return True
    return False


def path_hits_protected(raw_path, policy, cwd=None):
    forms = resolve_candidate_forms(raw_path, policy, cwd)
    for form in forms:
        if not allowed_own_run_subpath(form, policy):
            return True
        if is_within_any(form, policy["protected_paths"]):
            return True
    if any(ch in raw_path for ch in "*?["):
        expanded = forms[0]
        if glob_wildcard_uses_unmodeled_brackets(expanded):
            return True
        matches, complete = glob_expand_conservative(expanded)
        if not complete:
            fail_closed("wildcard %r matches too many paths to verify containment" % (raw_path,))
        for match in matches:
            for mform in path_variants(match):
                if not allowed_own_run_subpath(mform, policy) or is_within_any(mform, policy["protected_paths"]):
                    return True
    return False


def path_hits_write_protected(raw_path, policy, cwd=None):
    forms = resolve_candidate_forms(raw_path, policy, cwd)
    for form in forms:
        if is_within_any(form, policy["write_protected_paths"]):
            return True
    if any(ch in raw_path for ch in "*?["):
        expanded = forms[0]
        if glob_wildcard_uses_unmodeled_brackets(expanded):
            return True
        matches, complete = glob_expand_conservative(expanded)
        if not complete:
            fail_closed("wildcard %r matches too many paths to verify write fences" % (raw_path,))
        for match in matches:
            if is_within_any(match, policy["write_protected_paths"]):
                return True
    return False


def load_policy():
    policy_file = os.environ.get("BOSS_KIRO_POLICY", "").strip()
    if not policy_file or not os.path.isabs(policy_file):
        fail_closed("BOSS_KIRO_POLICY is unset or not an absolute path")
    policy = load_json_object(policy_file, "kiro authorization policy")
    run_id = policy.get("run_id")
    env_run = os.environ.get("BOSS_RUN_ID", "").strip()
    if not isinstance(run_id, str) or not run_id:
        fail_closed("kiro authorization policy is missing run_id")
    if not env_run:
        fail_closed("BOSS_RUN_ID is unset; refusing to authorize without run identity")
    if env_run != run_id:
        fail_closed("BOSS_RUN_ID %r does not match policy run_id %r" % (env_run, run_id))

    if policy.get("approval") not in ("auto_approve", "deny_unless_prior_grant"):
        fail_closed("kiro authorization policy has invalid approval posture")
    if policy.get("worker_kind") not in ("standard", "reviewer", "triage", "answer_agent", "review_guide", "progression"):
        fail_closed("kiro authorization policy has unknown worker_kind")

    for req_key in (
        "workspace_path",
        "kiro_home",
        "process_home",
        "control_dir",
        "tmp_dir",
        "kiro_homes_root",
        "forwarder",
        "integrity_manifest_path",
    ):
        val = policy.get(req_key)
        if not isinstance(val, str) or not os.path.isabs(val):
            fail_closed("kiro authorization policy requires absolute %s" % (req_key,))

    for list_key in ("protected_paths", "write_protected_paths"):
        items = policy.get(list_key)
        if not isinstance(items, list) or not items or any(not isinstance(p, str) or not os.path.isabs(p) for p in items):
            fail_closed("kiro authorization policy has invalid %s" % (list_key,))

    grants = policy.setdefault("command_grants", [])
    if not isinstance(grants, list) or any(not isinstance(g, str) or not g.strip() for g in grants):
        fail_closed("kiro authorization policy has malformed command_grants")
    if grants and policy["approval"] != "deny_unless_prior_grant":
        fail_closed("kiro authorization policy attaches command_grants to a non-allowlist posture")

    guards = policy.get("guards")
    if not isinstance(guards, list) or not guards:
        fail_closed("kiro authorization policy requires a non-empty guard chain")
    for guard in guards:
        if (
            not isinstance(guard, dict)
            or guard.get("matcher") not in ("*", ".*", "Bash")
            or not isinstance(guard.get("command"), str)
            or not guard["command"]
        ):
            fail_closed("kiro authorization policy has malformed guard entry")
        timeout = guard.get("timeout_sec", 30)
        if type(timeout) not in (int, float) or not math.isfinite(timeout) or timeout <= 0:
            fail_closed("kiro authorization policy has invalid guard timeout")

    return policy


def verify_binding_and_session(policy, payload):
    manifest = load_json_object(policy["integrity_manifest_path"], "kiro integrity manifest")
    if manifest.get("run_id") != policy["run_id"]:
        fail_closed("integrity manifest run_id mismatch")
    digests = manifest.get("digests")
    if not isinstance(digests, dict):
        fail_closed("integrity manifest missing digests map")

    for required_key in (
        "agent_profile",
        "cli_settings",
        "exec_wrapper",
        "hook_script",
        "integrity_check_script",
        "permission_adapter",
        "auth_policy",
        "forwarder",
    ):
        if required_key not in digests:
            fail_closed("integrity manifest missing required attested artifact %r" % (required_key,))

    for name, entry in digests.items():
        if not isinstance(entry, dict):
            fail_closed("malformed digest entry %r" % (name,))
        path = entry.get("path")
        expected = entry.get("sha256")
        if not isinstance(path, str) or not isinstance(expected, str) or not os.path.isfile(path):
            fail_closed("attested artifact %r missing at %r" % (name, path))
        observed = sha256_file(path)
        if observed != expected:
            fail_closed("configuration integrity drift in %r (%s)" % (name, path))

    self_real = os.path.realpath(os.path.abspath(__file__))
    attested_adapter = os.path.realpath(digests["permission_adapter"]["path"])
    if self_real != attested_adapter:
        fail_closed("running permission adapter does not match attested permission_adapter")

    for exec_key in ("permission_adapter", "forwarder"):
        exec_path = digests[exec_key]["path"]
        if not os.access(exec_path, os.X_OK):
            fail_closed("attested %s is not executable: %s" % (exec_key, exec_path))

    rules_file = manifest.get("rules_file")
    rules_sha = manifest.get("rules_sha256")
    if rules_sha is not None:
        if not isinstance(rules_file, str) or not os.path.isfile(rules_file):
            fail_closed("attested worker rules file disappeared")
        if sha256_file(rules_file) != rules_sha:
            fail_closed("digest drift in Boss worker rules file")
    elif isinstance(rules_file, str) and os.path.exists(rules_file):
        fail_closed("unattested steering rules file appeared in KIRO_HOME")

    if os.environ.get("BOSS_KIRO_PROBE") != "1":
        bound_path = os.path.join(policy["control_dir"], "bound-session.json")
        if os.path.isfile(bound_path):
            bound = load_json_object(bound_path, "bound session record")
            expected_sid = bound.get("session_id")
            observed_sid = payload.get("session_id") or os.environ.get("KIRO_SESSION_ID") or ""
            if not expected_sid or observed_sid != expected_sid:
                fail_closed(
                    "PermissionRequest session_id %r does not match bound parent session %r"
                    % (observed_sid, expected_sid)
                )


def run_bounded(argv, **kwargs):
    data = kwargs.pop("input")
    timeout = kwargs.pop("timeout")
    kwargs.pop("capture_output", None)
    new_session = os.environ.get("BOSS_KIRO_PROBE") != "1"
    child = subprocess.Popen(
        argv,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=new_session,
        **kwargs,
    )
    try:
        stdout, stderr = child.communicate(data, timeout=timeout)
    except subprocess.TimeoutExpired:
        os.killpg(child.pid if new_session else os.getpgrp(), signal.SIGKILL)
        child.communicate()
        raise
    return subprocess.CompletedProcess(argv, child.returncode, stdout, stderr)


def forward_event(event_payload, policy):
    forwarder = policy["forwarder"]
    if not os.path.isfile(forwarder) or not os.access(forwarder, os.X_OK):
        fail_closed("boss-event forwarder missing or not executable: %s" % (forwarder,))

    env = os.environ.copy()
    temp_dir = None
    sink = None
    if env.get("BOSS_KIRO_PROBE") == "1":
        temp_dir = tempfile.TemporaryDirectory(prefix="kiro-probe-")
        sock_file = os.path.join(temp_dir.name, "events.sock")
        sink = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sink.bind(sock_file)
        sink.listen(1)
        sink.settimeout(12)
        env.update(
            BOSS_EVENTS_SOCKET=sock_file,
            BOSS_EVENT_SPOOL=temp_dir.name,
            BOSS_WORKSPACE=policy["workspace_path"],
        )

        def drain():
            try:
                conn, _ = sink.accept()
                with conn:
                    while conn.recv(65536):
                        pass
            except OSError:
                pass

        threading.Thread(target=drain, daemon=True).start()

    try:
        encoded = json.dumps(event_payload)
        result = run_bounded(
            [forwarder],
            env=env,
            input=encoded,
            text=True,
            timeout=15,
        )
    except Exception as exc:
        fail_closed("boss-event forwarder failed to exec: %r" % (exc,))
    finally:
        if sink is not None:
            try:
                sink.close()
            except OSError:
                pass
        if temp_dir is not None:
            temp_dir.cleanup()

    if result.stderr:
        sys.stderr.write(result.stderr)
    if result.returncode != 0:
        fail_closed("boss-event forwarder exited %s; refusing to authorize without event delivery" % (result.returncode,))


def canonicalise_permission_request(payload, policy):
    expected_event = "PreToolUse" if PRE_TOOL_USE_DENY_ONLY else "PermissionRequest"
    event_name = payload.get("hook_event_name")
    if event_name != expected_event:
        fail_closed("unexpected hook_event_name %r (expected %r)" % (event_name, expected_event))

    session_id = payload.get("session_id")
    if not isinstance(session_id, str) or not session_id.strip():
        fail_closed("PermissionRequest is missing a non-empty session_id")

    payload_cwd = payload.get("cwd")
    if not isinstance(payload_cwd, str) or not os.path.isabs(payload_cwd):
        fail_closed("PermissionRequest requires an absolute cwd")

    native_tool = payload.get("tool_name")
    if not isinstance(native_tool, str) or not native_tool:
        fail_closed("PermissionRequest is missing tool_name")
    if native_tool not in KNOWN_TOOLS:
        if not PRE_TOOL_USE_DENY_ONLY:
            try:
                forward_event(
                    {
                        "session_id": session_id,
                        "hook_event_name": event_name,
                        "cwd": payload_cwd,
                        "tool_name": native_tool,
                        "canonical_tool_name": native_tool,
                        "tool_input": payload.get("tool_input") if isinstance(payload.get("tool_input"), dict) else {},
                        "permission": payload.get("permission"),
                    },
                    policy,
                )
            except SystemExit:
                pass
        emit_deny("Tool %r is not qualified in Boss's Kiro capability profile." % (native_tool,))

    expected_cap, canonical_tool = KNOWN_TOOLS[native_tool]
    args = payload.get("tool_input")
    if not isinstance(args, dict):
        fail_closed("PermissionRequest tool_input must be a JSON object")

    perm = payload.get("permission")
    if not pre_tool_use_omits_permission(perm):
        if not isinstance(perm, dict):
            fail_closed("PermissionRequest is missing permission metadata")
        cap = perm.get("capability")
        resource = perm.get("resource")
        if cap != expected_cap:
            fail_closed("tool %r reported capability %r, expected %r" % (native_tool, cap, expected_cap))
        if not isinstance(resource, str) or not resource.strip():
            fail_closed("PermissionRequest permission.resource must be a non-empty string")
    else:
        cap = expected_cap
        resource = ""

    # Reject conflicting alias fields so an uninspected alias can never diverge.
    path_alias_keys = ("path", "targetFile", "file_path", "target_file")
    present_paths = [args[k] for k in path_alias_keys if k in args and args[k] is not None]
    if any(not isinstance(v, str) or not v.strip() for v in present_paths):
        fail_closed("path operand in %s must be a non-empty string" % (native_tool,))
    if len(set(present_paths)) > 1:
        fail_closed("conflicting path aliases in %s tool_input" % (native_tool,))

    effective_paths = []
    tool_input = dict(args)
    effective_cwd = payload_cwd

    if native_tool in ("read_file", "list_directory", "fs_write", "str_replace", "fs_append"):
        p = args.get("path")
        if not isinstance(p, str) or not p.strip():
            fail_closed("%s requires a non-empty string path" % (native_tool,))
        effective_paths.append(p)
        if resource:
            effective_paths.append(resource)
        tool_input["file_path"] = p
        tool_input["path"] = p
        if native_tool in ("fs_write", "fs_append"):
            if not isinstance(args.get("text"), str):
                fail_closed("%s requires string text" % (native_tool,))
            tool_input["content"] = args["text"]
        elif native_tool == "str_replace":
            if not isinstance(args.get("oldStr"), str) or not isinstance(args.get("newStr"), str):
                fail_closed("str_replace requires string oldStr and newStr")
    elif native_tool == "delete_file":
        target = args.get("targetFile")
        if not isinstance(target, str) or not target.strip():
            fail_closed("delete_file requires a non-empty string targetFile")
        effective_paths.append(target)
        if resource:
            effective_paths.append(resource)
        tool_input["file_path"] = target
        tool_input["path"] = target
    elif native_tool in ("file_search", "grep_search"):
        query = args.get("query")
        if not isinstance(query, str) or not query.strip():
            fail_closed("%s requires a non-empty string query" % (native_tool,))
        search_root = resource or payload_cwd
        effective_paths.append(search_root)
        tool_input["path"] = search_root
        tool_input["file_path"] = search_root
        for pat_key in ("includePattern", "excludePattern"):
            pat_val = args.get(pat_key)
            if pat_val is not None and not isinstance(pat_val, str):
                fail_closed("%s %s must be a string when provided" % (native_tool, pat_key))
            if isinstance(pat_val, str) and (os.path.isabs(pat_val) or ".." in pat_val.split("/")):
                effective_paths.append(pat_val)
    elif native_tool == "execute_bash":
        cmd = args.get("command")
        if not isinstance(cmd, str) or not cmd.strip():
            fail_closed("execute_bash requires a non-empty string command")
        if resource and resource != cmd:
            fail_closed("execute_bash permission.resource differs from tool_input.command")
        arg_cwd = args.get("cwd")
        if arg_cwd is not None:
            if not isinstance(arg_cwd, str) or not arg_cwd.strip():
                fail_closed("execute_bash cwd must be a non-empty string when provided")
            resolved_cwds = resolve_candidate_forms(arg_cwd, policy, payload_cwd)
            effective_cwd = resolved_cwds[0]
            effective_paths.append(arg_cwd)
        tool_input["command"] = cmd
        tool_input["cwd"] = effective_cwd

    canonical = {
        "session_id": session_id,
        "hook_event_name": "PreToolUse",
        "cwd": effective_cwd,
        "tool_name": canonical_tool,
        "kiro_tool_name": native_tool,
        "kiro_capability": cap,
        "tool_input": tool_input,
    }
    forward_record = {
        "session_id": session_id,
        "hook_event_name": event_name,
        "cwd": effective_cwd,
        "tool_name": native_tool,
        "canonical_tool_name": canonical_tool,
        "tool_input": args,
        "effective_operands": {
            "capability": cap,
            "paths": effective_paths,
            "command": args.get("command") if native_tool == "execute_bash" else None,
            "cwd": effective_cwd,
        },
        "permission": perm,
    }
    return native_tool, cap, effective_paths, canonical, forward_record


def pre_tool_use_omits_permission(perm):
    return PRE_TOOL_USE_DENY_ONLY and perm is None


def vcs_mutation(rest):
    if not rest:
        return False
    program = os.path.basename(rest[0])
    value_flags = {
        "-C", "-c", "-R", "--repo", "--repository", "--hostname", "-H",
        "--git-dir", "--work-tree", "--config", "--config-file", "--at-operation",
    }
    index = 1
    while index < len(rest) and rest[index].startswith("-"):
        index += 2 if rest[index] in value_flags else 1
    args = rest[index:]
    if not args:
        return False
    if program == "git":
        return args[0] in {
            "reset", "apply", "checkout", "restore", "commit", "stash", "clean",
            "merge", "rebase", "cherry-pick", "revert", "add", "rm", "mv", "push",
        }
    if program == "jj":
        return args[0] in {
            "new", "describe", "squash", "restore", "abandon", "edit", "rebase",
            "commit", "split", "sparse", "undo", "revert", "bookmark", "file",
        }
    if program == "gh" and args[0] == "api":
        for i, arg in enumerate(args[1:], 1):
            if arg in ("-f", "-F", "--field", "--raw-field", "--input") or arg.startswith(
                ("-f", "-F", "--field=", "--raw-field=", "--input=")
            ):
                return True
            if arg in ("-X", "--method") and i + 1 < len(args) and args[i + 1].upper() not in ("GET", "HEAD", "OPTIONS"):
                return True
            if (
                arg not in ("-X", "--method")
                and arg.startswith(("-X", "--method="))
                and arg.split("=", 1)[-1].removeprefix("-X").upper() not in ("GET", "HEAD", "OPTIONS")
            ):
                return True
    return False


def is_recursive_rm(rest):
    if not rest or os.path.basename(rest[0]) != "rm":
        return False
    for token in rest[1:]:
        if token in ("--recursive", "-r", "-R"):
            return True
        if token.startswith("-") and not token.startswith("--") and "r" in token.lower():
            return True
    return False


def read_only_sed(args, worker_kind):
    if worker_kind in ("reviewer", "triage"):
        return False
    if not args or args[0] != "-n":
        return False
    return (
        len(args) >= 2
        and SED_RANGE_RE.fullmatch(args[1]) is not None
        and not any(a.startswith("-") for a in args[2:])
    )


NON_PATH_VALUE_FLAGS = {
    "git": {"-m", "--message", "-k", "--grep", "-S", "-G"},
    "jj": {"-m", "--message", "-r", "--revisions", "--into", "--from", "-d", "--destination", "-T", "--template"},
    "gh": {"-t", "--title", "-b", "--body", "-q", "--jq", "-f", "--raw-field"},
    "rg": {"-e", "--regexp", "-g", "--glob", "-t", "--type", "-T", "--type-not"},
    "grep": {"-e", "--regexp"},
}


def mask_single_quoted_chars(token, lit):
    # Characters with `lit[i] is True` are single-quoted or backslash-escaped
    # literal text that bash never variable-expands or tilde-expands.
    if not lit:
        return token
    return "".join(
        {"$": chr(1), "~": chr(3)}.get(ch, ch) if i < len(lit) and lit[i] is True else ch
        for i, ch in enumerate(token)
    )


def unmask_single_quoted_chars(text):
    return text.replace(chr(1), "$").replace(chr(3), "~")


def extract_group_candidate_paths(group, prog):
    # Conservative candidate path extraction across redirects, assignments, flags, and operands.
    candidates = []
    redirs = set(range(len(group))) - set(without_redirection_indices(group))
    skip_next = False
    pattern_consumed = False
    text_flags = NON_PATH_VALUE_FLAGS.get(prog, set())

    for idx, token in enumerate(group):
        lit = token_literal(group, idx)
        masked = mask_single_quoted_chars(token, lit)
        is_redir = idx in redirs
        if is_redir:
            cleaned = re.sub(r"^[0-9]*([<>]+|>&|<&|&>)", "", masked)
            if cleaned and not cleaned.startswith("&"):
                candidates.append((cleaned, True))
            continue
        if skip_next:
            skip_next = False
            continue
        if token in text_flags:
            skip_next = True
            if prog in ("rg", "grep") and token in ("-e", "--regexp"):
                pattern_consumed = True
            continue
        if token.startswith("--") and "=" in token:
            opt, val = token.split("=", 1)
            if opt in text_flags:
                continue
            if val:
                _, mval = masked.split("=", 1)
                candidates.append((mval, False))
            continue
        if token.startswith("-") and len(token) > 2 and "/" in token:
            candidates.append((masked[2:], False))
            continue
        if not token.startswith("-"):
            # Skip first positional pattern argument on rg/grep unless -e/-f was already given
            if prog in ("rg", "grep") and idx > 0 and not pattern_consumed:
                pattern_consumed = True
                continue
            candidates.append((masked, False))
    return candidates


def python_body_hits_roots(body, policy, cwd, check_write_roots):
    # Scan string literals and raw text in inline Python bodies for protected or Kiro config roots.
    for match in re.finditer(r"""(?:'([^']*)'|"([^"]*)")""", body):
        lit = match.group(1) if match.group(1) is not None else match.group(2)
        if not lit:
            continue
        if "/" in lit or lit in (".kiro", ".agents", ".amazonq") or lit.startswith("."):
            if path_hits_protected(lit, policy, cwd):
                return "command Python body accesses protected Kiro or Boss state"
            if check_write_roots and path_hits_write_protected(lit, policy, cwd):
                return "writes to Kiro configuration roots are denied by Boss policy"
    lowered = body.lower()
    for config_marker in ("/.kiro", ".kiro/", "'/.kiro'", "\".kiro\"", ".amazonq", "boss-worker.json", "managed-settings.json"):
        if check_write_roots and config_marker in lowered:
            return "writes to Kiro configuration roots are denied by Boss policy"
    for root in policy["protected_paths"]:
        for v in path_variants(root):
            if v in body:
                return "command Python body references protected Kiro or Boss state"
    return None


def inspect_shell_command(command, policy, worker_kind, cwd):
    reject_dynamic_shell_constructs(command)
    current = cwd

    for body_cmd in inspected_commands(command):
        groups = command_groups(body_cmd)
        for group in groups:
            if group.error:
                fail_closed("shell command could not be tokenized: %s" % (group.error,))
            rest = strip_prefixes(group)
            normalized = without_redirections(group)
            prefixes = normalized[: len(normalized) - len(rest)]
            if any(os.path.basename(tok) == "sudo" for tok in prefixes):
                return "sudo is structurally denied for Boss workers"
            if not rest:
                # Pure assignment or redirect-only group
                group_mutates = True
                prog = ""
            else:
                prog = os.path.basename(rest[0])
                if prog == "sudo":
                    return "sudo is structurally denied for Boss workers"
                if prog == "bossctl":
                    return "bossctl is coordinator-only and is structurally denied for workers"
                if is_recursive_rm(rest):
                    return "destructive recursive removal is structurally denied"
                inner = stdin_argv_program(group)
                if inner is not None and inner not in ("cat", "head", "tail", "wc", "ls", "rg", "grep"):
                    return "stdin-to-argv runners (%s) cannot be statically inspected for path safety" % (inner,)
                group_mutates = (
                    not group_is_scratch_safe(group)
                    or has_redirect(body_cmd)
                    or prog in WRITE_PROGRAMS
                    or prog in ("patch", "awk", "gawk", "tar", "unzip", "pax", "cpio")
                    or is_python_program(prog)
                    or prog in REVIEWER_BLOCKED
                )

            for view in placement_views(group):
                if view:
                    pinfo = parse_placement(view)
                    if pinfo:
                        for dst in pinfo["dest_tokens"]:
                            if path_hits_protected(dst, policy, current):
                                return "command places files into protected Kiro or Boss state"
                            if path_hits_write_protected(dst, policy, current):
                                return "writes to Kiro configuration roots are denied by Boss policy"
                    vprog = os.path.basename(view[0]) if view else ""
                    if vprog == "ln" or (vprog == "cp" and cp_creates_links(view)):
                        targets, dests, dest_dir = parse_link_operands(view)
                        for tok in list(targets) + list(dests) + ([dest_dir] if dest_dir else []):
                            if path_hits_protected(tok, policy, current):
                                return "link operation references protected Kiro or Boss state"
                            if path_hits_write_protected(tok, policy, current):
                                return "writes to Kiro configuration roots are denied by Boss policy"

            for py_body in python_group_source_bodies(group):
                py_reason = python_body_hits_roots(py_body, policy, current, check_write_roots=True)
                if py_reason:
                    return py_reason

            candidates = extract_group_candidate_paths(group, prog)
            for idx, (cand, is_redir) in enumerate(candidates):
                # Skip program word itself unless it is an explicit path
                if not is_redir and idx == 0 and rest and unmask_single_quoted_chars(cand) == rest[0] and "/" not in cand:
                    continue
                expanded = expand_known_env_token(cand, policy)
                if "$" in expanded or re.match(r"^~[^/]", expanded):
                    if is_redir or prog not in ("echo", "printf"):
                        return "unresolved shell variable in path operand %r is denied" % (unmask_single_quoted_chars(cand),)
                    continue
                expanded = unmask_single_quoted_chars(expanded)
                raw_unmasked = unmask_single_quoted_chars(cand)
                if "{" in expanded and "}" in expanded and "," in expanded and (is_redir or prog not in ("echo", "printf")):
                    return "brace expansion in path operand %r is denied" % (raw_unmasked,)
                if prog in ("echo", "printf") and not is_redir:
                    # Still refuse literal protected path references in non-trivial pipelines
                    if "/" in expanded and path_hits_protected(expanded, policy, current):
                        return "command references protected Kiro or Boss state"
                    continue
                if path_hits_protected(expanded, policy, current):
                    return "command accesses protected Kiro or Boss state: %s" % (raw_unmasked,)
                if (is_redir or group_mutates) and path_hits_write_protected(expanded, policy, current):
                    return "writes to Kiro configuration roots are denied by Boss policy: %s" % (raw_unmasked,)

            if rest and prog in ("cd", "pushd", "popd"):
                if len(rest) != 2 or rest[1] == "-" or any(c in rest[1] for c in "$`*?["):
                    return "dynamic directory change is denied"
                next_forms = resolve_candidate_forms(rest[1], policy, current)
                current = next_forms[0]
                if path_hits_protected(current, policy):
                    return "working directory enters protected Kiro or Boss state"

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
                return "%s workers must not execute uninspectable interpreter bodies" % (worker_kind,)
            if vcs_mutation(rest):
                return "%s workers must not mutate repository or GitHub state" % (worker_kind,)
            if prog == "find" and any(t == "-delete" or t.startswith(("-fprint", "-fls")) for t in rest[1:]):
                return "%s workers must not write find results" % (worker_kind,)
            if prog == "sort" and any(t == "--output" or t.startswith(("-o", "--output=")) for t in rest[1:]):
                return "%s workers must not write sort output" % (worker_kind,)
            if prog in ("patch", "awk", "gawk"):
                return "%s workers must not execute file-mutating text scripts" % (worker_kind,)
            if prog == "sed" and not read_only_sed(rest[1:], worker_kind):
                return "%s workers must not execute file-mutating text scripts" % (worker_kind,)
    return None


def is_artifact_write(raw_path, policy, cwd):
    allowed = list(policy.get("artifact_write_paths") or [])
    env_path = os.environ.get("BOSS_STRUCTURED_OUTPUT", "").strip()
    if env_path and os.path.isabs(env_path):
        allowed.append(env_path)
    if not allowed:
        return False
    forms = resolve_candidate_forms(raw_path, policy, cwd)
    for artifact in allowed:
        if not isinstance(artifact, str) or not os.path.isabs(artifact):
            continue
        art_real = os.path.realpath(artifact)
        if any(os.path.realpath(f) == art_real or os.path.normpath(f) == os.path.normpath(artifact) for f in forms):
            return True
    return False


def structural_reason(native_tool, cap, effective_paths, canonical, policy):
    worker_kind = policy["worker_kind"]
    cwd = canonical["cwd"]

    if path_hits_protected(cwd, policy):
        return "working directory accesses protected Kiro or Boss state"

    for p in effective_paths:
        if "$" in p or re.match(r"^~[^/]", p):
            return "unexpanded variable or user-tilde in path operand %r is denied" % (p,)
        if path_hits_protected(p, policy, cwd):
            return "access to protected Kiro or Boss state is denied: %s" % (p,)

    if native_tool in ("list_directory", "file_search", "grep_search"):
        for p in effective_paths:
            for form in resolve_candidate_forms(p, policy, cwd):
                if is_broad_root(form):
                    return "recursive or directory listing rooted at broad machine path %s is denied" % (form,)

    if cap == "fs_write":
        for p in effective_paths:
            if path_hits_write_protected(p, policy, cwd):
                return "writes to Kiro configuration roots are denied by Boss policy: %s" % (p,)
        if worker_kind != "standard":
            if (
                worker_kind == "reviewer"
                and native_tool == "fs_write"
                and effective_paths
                and all(is_artifact_write(p, policy, cwd) for p in effective_paths)
            ):
                return None
            return "%s workers must not modify files" % (worker_kind,)

    if cap == "fs_read" and policy["approval"] == "deny_unless_prior_grant":
        if not policy.get("allow_workspace_reads", False):
            return "%s workers have no native read grant" % (worker_kind,)
        ws = policy["workspace_path"]
        for p in effective_paths:
            forms = resolve_candidate_forms(p, policy, cwd)
            if not all(is_within_any(f, [ws]) for f in forms):
                return "%s workers may only read inside the workspace (%s)" % (worker_kind, ws)

    if cap == "shell":
        cmd = canonical["tool_input"]["command"]
        reason = inspect_shell_command(cmd, policy, worker_kind, cwd)
        if reason:
            return reason

    return None


def guard_applies(matcher, canonical_name):
    if matcher in ("*", ".*", ""):
        return True
    if matcher == "Bash":
        return canonical_name == "Bash"
    return matcher == canonical_name


def run_guards(policy, canonical, synthetic=False):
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
        for sub_cmd in commands:
            nested = dict(canonical)
            nested["tool_input"] = dict(canonical["tool_input"], command=sub_cmd)
            if sub_cmd in stripped and sub_cmd not in bodies:
                nested["redirects_stripped"] = True
            run_guards(policy, nested, synthetic=True)

    canonical_name = canonical.get("tool_name")
    for guard in policy["guards"]:
        if synthetic and guard.get("run_once"):
            continue
        matcher = guard.get("matcher") or "*"
        if not guard_applies(matcher, canonical_name):
            continue
        guard_cmd = guard["command"]
        guard_input = canonical
        if guard.get("run_once") and commands:
            guard_input = dict(canonical)
            guard_input["tool_input"] = dict(
                canonical["tool_input"],
                command=" ; ".join(commands + [canonical["tool_input"]["command"]]),
            )
        try:
            result = run_bounded(
                ["/bin/sh", "-c", guard_cmd],
                input=json.dumps(guard_input),
                text=True,
                timeout=guard.get("timeout_sec", 30),
            )
        except Exception as exc:
            fail_closed("guard execution failed: %r" % (exc,))
        if result.stderr:
            sys.stderr.write(result.stderr)
        if result.returncode != 0:
            fail_closed("guard exited non-zero (%s)" % (result.returncode,))
        raw_out = result.stdout.strip()
        try:
            decision_obj = json.loads(raw_out) if raw_out else None
        except Exception:
            fail_closed("guard produced non-JSON stdout: %r" % (raw_out[:300],))
        if not isinstance(decision_obj, dict):
            fail_closed("guard produced no JSON object decision")

        hook_specific = decision_obj.get("hookSpecificOutput", {})
        if not isinstance(hook_specific, dict):
            fail_closed("guard hookSpecificOutput is not an object")

        decision = decision_obj.get("decision", hook_specific.get("permissionDecision"))
        rewrite = hook_specific.get(
            "updatedInput",
            decision_obj.get("updatedInput", decision_obj.get("overwrite")),
        )
        reason = decision_obj.get("reason") or hook_specific.get("permissionDecisionReason")

        if decision in ("block", "deny"):
            emit_deny(reason or "guard denied the tool call")

        # Kiro PermissionRequest v1 does not apply input rewrites; convert any
        # requested rewrite into an explicit deny with corrected guidance.
        if rewrite is not None:
            if isinstance(rewrite, dict) and isinstance(rewrite.get("command"), str) and rewrite["command"].strip():
                emit_deny(
                    "Boss policy requires rewriting this command before execution (input rewriting is unsupported on Kiro PermissionRequest v1); re-run as: %s"
                    % (rewrite["command"].strip(),)
                )
            emit_deny(
                reason
                or "Boss policy requested an unsupported tool input rewrite; re-issue the call with canonical arguments."
            )

        if decision in ("approve", "allow"):
            continue

        fail_closed("guard emitted unrecognized decision %r" % (decision,))


def single_simple_command(command):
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


def resolved_words(group, count, policy):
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
            lit = token_literal(group, index)
            # Only expand unquoted / double-quoted engine path variables, never single-quoted `$`.
            if not any(i < len(lit) and lit[i] is True and token[i] == "$" for i in range(len(token))):
                token = expand_known_env_token(token, policy)
        words.append(token)
    return words


def command_grant_covers(command, grants, policy):
    group = single_simple_command(command)
    if group is None:
        return False
    for grant in grants:
        prefix = single_simple_command(grant)
        if prefix is None:
            continue
        wanted = resolved_words(prefix, len(without_redirection_indices(prefix)), policy)
        if not wanted or any("$" in word for word in wanted):
            continue
        if resolved_words(group, len(wanted), policy) == wanted:
            return True
    return False


def main():
    raw_stdin = sys.stdin.read()
    policy = load_policy()
    try:
        payload = json.loads(raw_stdin) if raw_stdin.strip() else None
    except Exception:
        fail_closed("PermissionRequest stdin was not valid JSON")
    if not isinstance(payload, dict):
        fail_closed("PermissionRequest stdin was not a JSON object")

    verify_binding_and_session(policy, payload)
    native_tool, cap, effective_paths, canonical, forward_record = canonicalise_permission_request(payload, policy)

    # Always forward through boss-event before any allow decision can be emitted.
    if not PRE_TOOL_USE_DENY_ONLY:
        forward_event(forward_record, policy)

    reason = structural_reason(native_tool, cap, effective_paths, canonical, policy)
    if reason:
        emit_deny(reason)

    run_guards(policy, canonical)

    if policy["approval"] == "deny_unless_prior_grant":
        if cap == "shell":
            cmd = canonical["tool_input"]["command"]
            if not command_grant_covers(cmd, policy["command_grants"], policy):
                emit_deny(
                    "%s workers run under a deny-by-default allowlist and command %r is not granted"
                    % (policy["worker_kind"], cmd)
                )
        elif cap != "fs_read":
            emit_deny("%s workers are not granted capability %s" % (policy["worker_kind"], cap))

    emit_allow()


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except Exception as exc:
        fail_closed("unexpected adapter error: %s" % (exc,))
