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
in PermissionRequest mode. An unexpected adapter exception forwards a minimal
`PermissionRelayFailure` event through `boss-event` (with a durable
`permission-relay-failure.json` sidecar fallback) so Boss fails the run
immediately, and still emits an explicit deny so the tool never runs. When
invoked with `--pre-tool-use-deny-only`, this adapter never emits allow: it
exits 2 on deny and exits 0 with empty stdout otherwise. Shell uses this mode
before its native allow rule, avoiding Kiro's human-only shell parse-error asks.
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
PROBE_MODE = "--probe" in sys.argv[1:]
RELAY_FAILURE_FILENAME = "permission-relay-failure.json"

# Exact qualified tools on Kiro CLI 3.8.1 / KAS 0.66.145 -> (capability, canonical Boss tool name),
# rendered from `profile::QUALIFIED_KIRO_TOOL_SPECS` so Rust and Python share one table.
# KIRO_KNOWN_TOOLS_FRAGMENT
# KIRO_SHELL_GUARD_CONSTANTS_FRAGMENT

EXPORTED_PATH_VARS = (
    "BOSS_BIN",
    "CUBE_BIN",
    "BOSS_BIN_DIR",
    "BOSS_STRUCTURED_OUTPUT",
    "HOME",
    "TMPDIR",
)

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


def _nonempty_str(*candidates):
    for value in candidates:
        if isinstance(value, str) and value.strip():
            return value
    return None


RELAY_DETAIL_MAX_LEN = 240
_RELAY_SECRET_PATTERNS = (
    (re.compile(r"(?i)\b(bearer)\s+[A-Za-z0-9._~+/=-]+"), r"\1 [REDACTED]"),
    (
        re.compile(
            r"\b(?:sk-[A-Za-z0-9_-]{12,}|gh[pousr]_[A-Za-z0-9_]{16,}|github_pat_[A-Za-z0-9_]{16,}|A[KS]IA[0-9A-Z]{16}|xox[abprs]-[A-Za-z0-9-]{10,})\b"
        ),
        "[REDACTED]",
    ),
    (
        re.compile(
            r"""(?i)\b([a-z0-9_-]*(?:password|passwd|pwd|secret|token|api[_-]?key|cookie))(["']?\s*[:=]\s*)(["']?)([^\s,;"'}\]]+)(["']?)"""
        ),
        r"\1\2\3[REDACTED]\5",
    ),
    (
        re.compile(
            r"""(?i)\b(authorization)(["']?\s*[:=]\s*)(["']?)([^"'\r\n,;{}]+)(["']?)"""
        ),
        r"\1\2\3[REDACTED]\5",
    ),
)


def sanitize_relay_detail(reason, max_len=RELAY_DETAIL_MAX_LEN):
    text = re.sub(r"\s+", " ", str(reason or "permission adapter reported failure")).strip()
    if not text:
        text = "permission adapter reported failure"
    for pattern, repl in _RELAY_SECRET_PATTERNS:
        text = pattern.sub(repl, text)
    if len(text) > max_len:
        text = text[: max_len - 3].rstrip() + "..."
    return text


def report_relay_failure(reason, payload=None, policy=None):
    """Record a sanitized permission-relay failure and emit an explicit deny.

    Forwards a minimal `PermissionRelayFailure` event through `boss-event`
    (with a durable control-dir sidecar fallback) so the engine fails the run
    immediately, then emits an explicit deny so the tool cannot execute.
    """
    msg = sanitize_relay_detail(reason)
    sys.stderr.write("boss-kiro-permission-adapter: RELAY FAILURE: %s\n" % (msg,))
    sys.stderr.flush()
    payload = payload if isinstance(payload, dict) else {}
    policy = policy if isinstance(policy, dict) else {}
    permission = payload.get("permission") if isinstance(payload.get("permission"), dict) else {}
    tool = _nonempty_str(payload.get("tool_name")) or "unknown tool"
    capability = _nonempty_str(permission.get("capability")) or "unknown capability"
    turn = (
        _nonempty_str(
            payload.get("turnId"),
            payload.get("turn_id"),
            payload.get("executionId"),
            payload.get("session_id"),
        )
        or "unknown turn"
    )
    call = _nonempty_str(payload.get("toolCallId"), payload.get("tool_call_id")) or "unknown call"
    run_id = _nonempty_str(policy.get("run_id"), os.environ.get("BOSS_RUN_ID"))
    session_id = _nonempty_str(payload.get("session_id"))
    failure = {
        "turn": turn,
        "call": call,
        "tool": tool,
        "capability": capability,
        "cause": "adapter_reported",
        "detail": msg,
    }
    if run_id:
        failure["run_id"] = run_id
    control_dir = policy.get("control_dir")
    if isinstance(control_dir, str) and os.path.isdir(control_dir):
        path = os.path.join(control_dir, RELAY_FAILURE_FILENAME)
        tmp = None
        try:
            fd, tmp = tempfile.mkstemp(prefix=".permission-relay-failure.", dir=control_dir)
            with os.fdopen(fd, "w", encoding="utf-8") as handle:
                json.dump(failure, handle)
                handle.flush()
                os.fsync(handle.fileno())
            os.chmod(tmp, 0o600)
            os.replace(tmp, path)
            tmp = None
        except Exception:
            if tmp:
                try:
                    os.unlink(tmp)
                except OSError:
                    pass
    event = {
        "hook_event_name": "PermissionRelayFailure",
        "permission_relay_failed": True,
        "tool_name": tool,
        "permission": {"capability": capability},
        "turnId": turn,
        "toolCallId": call,
        "detail": msg,
    }
    if session_id:
        event["session_id"] = session_id
    if run_id:
        event["run_id"] = run_id
    if policy.get("forwarder"):
        try:
            forward_event_best_effort(event, policy)
        except Exception:
            pass
    emit_deny("Permission relay failure: %s" % (msg,))


def forward_event_best_effort(event_payload, policy):
    forwarder = policy.get("forwarder")
    if not isinstance(forwarder, str) or not os.path.isfile(forwarder) or not os.access(forwarder, os.X_OK):
        return
    try:
        run_bounded(
            [forwarder],
            new_session=not (PROBE_MODE or PRE_TOOL_USE_DENY_ONLY),
            env=os.environ.copy(),
            input=json.dumps(event_payload),
            text=True,
            timeout=15,
        )
    except Exception:
        pass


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


# FEATURE_FLAG_READER_FRAGMENT
# REVIEWER_BLOCKED_FRAGMENT
# COMMAND_TOKENIZER_FRAGMENT
# NESTED_SHELL_BODIES_FRAGMENT
# PLACEMENT_COMMANDS_FRAGMENT
# SCRATCH_SAFE_PROGRAMS_FRAGMENT
# CONVERSATION_SCRATCH_FRAGMENT
# ADAPTER_SHELL_HELPERS_FRAGMENT


def reject_dynamic_shell_constructs(command):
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

    if not PROBE_MODE:
        control_dir = policy["control_dir"]
        bound_path = os.path.join(control_dir, "bound-session.json")
        handshake_path = os.path.join(control_dir, "kiro-handshake-attestation.json")
        if os.path.isfile(bound_path):
            bound = load_json_object(bound_path, "bound session record")
            expected_sid = bound.get("session_id")
            observed_sid = payload.get("session_id") or os.environ.get("KIRO_SESSION_ID") or ""
            if not expected_sid or observed_sid != expected_sid:
                fail_closed(
                    "PermissionRequest session_id %r does not match bound parent session %r"
                    % (observed_sid, expected_sid)
                )
        elif os.path.isfile(handshake_path):
            fail_closed("bound-session.json missing after handshake attestation")


def forward_event(event_payload, policy):
    forwarder = policy["forwarder"]
    if not os.path.isfile(forwarder) or not os.access(forwarder, os.X_OK):
        fail_closed("boss-event forwarder missing or not executable: %s" % (forwarder,))

    env = os.environ.copy()
    temp_dir = None
    sink = None
    if PROBE_MODE:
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
            new_session=not (PROBE_MODE or PRE_TOOL_USE_DENY_ONLY),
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
        cwd_read = not PRE_TOOL_USE_DENY_ONLY and native_tool == "execute_bash" and cap == "fs_read"
        if cap != expected_cap and not cwd_read:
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
        root_forms = set(resolve_candidate_forms(search_root, policy, payload_cwd))
        for operand in present_paths:
            if not root_forms.intersection(resolve_candidate_forms(operand, policy, payload_cwd)):
                fail_closed("%s path operand differs from search root" % (native_tool,))
            effective_paths.append(operand)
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
        if cap == "shell" and resource and resource != cmd:
            fail_closed("execute_bash permission.resource differs from tool_input.command")
        arg_cwd = args.get("cwd")
        if arg_cwd is not None:
            if not isinstance(arg_cwd, str) or not arg_cwd.strip():
                fail_closed("execute_bash cwd must be a non-empty string when provided")
            if "$" in arg_cwd or re.match(r"^~[^/]", arg_cwd):
                fail_closed("unexpanded variable or user-tilde in execute_bash cwd")
            resolved_cwds = resolve_candidate_forms(arg_cwd, policy, payload_cwd)
            effective_cwd = resolved_cwds[0]
            effective_paths.extend(resolved_cwds)
        if cap == "fs_read":
            # KAS asks to read the explicit cwd before executing the command.
            # Its resource is relative to the session cwd, not the new cwd.
            if arg_cwd is None:
                fail_closed("execute_bash fs_read requires an explicit cwd")
            if "$" in resource or re.match(r"^~[^/]", resource):
                fail_closed("unexpanded variable or user-tilde in execute_bash fs_read resource")
            resource_forms = resolve_candidate_forms(resource, policy, payload_cwd)
            if set(resource_forms) != set(resolved_cwds):
                fail_closed("execute_bash fs_read resource differs from tool_input.cwd")
            effective_paths.extend(resource_forms)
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
        reject_trusted_rebinding(body_cmd, groups)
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
                if prog in ("bossctl", "bossctl-offline"):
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

    if native_tool == "execute_bash":
        cmd = canonical["tool_input"]["command"]
        reason = inspect_shell_command(cmd, policy, worker_kind, cwd)
        if reason:
            return reason

    return None


def run_guards(policy, canonical, synthetic=False):
    def on_rewrite(_pol, _canon, rewrite, reason, _rewrites, _is_synthetic):
        # Kiro PermissionRequest v1 does not apply input rewrites; convert any
        # requested rewrite into an explicit deny with corrected guidance.
        if isinstance(rewrite, dict) and isinstance(rewrite.get("command"), str) and rewrite["command"].strip():
            emit_deny(
                "Boss policy requires rewriting this command before execution (input rewriting is unsupported on Kiro PermissionRequest v1); re-run as: %s"
                % (rewrite["command"].strip(),)
            )
        emit_deny(
            reason
            or "Boss policy requested an unsupported tool input rewrite; re-issue the call with canonical arguments."
        )

    run_guards_shared(
        policy,
        canonical,
        on_deny=emit_deny,
        on_rewrite=on_rewrite,
        new_session=not (PROBE_MODE or PRE_TOOL_USE_DENY_ONLY),
        synthetic=synthetic,
    )


def command_grant_covers(command, grants, policy):
    def expand(token, lit, _segs):
        # Only expand unquoted / double-quoted engine path variables, never single-quoted `$`.
        if not any(i < len(lit) and lit[i] is True and token[i] == "$" for i in range(len(token))):
            return expand_known_env_token(token, policy)
        return token

    return command_grant_covers_with(command, grants, expand)


def main():
    if PRE_TOOL_USE_DENY_ONLY and "--guard-child" not in sys.argv[1:]:
        # Kiro's outer timeout is disabled (`timeout: 0`), because a Kiro hook
        # timeout lets a natively allowed tool run. Bound the whole guard chain
        # here, kill its process group on expiry, and turn every failure into
        # Kiro's blocking exit code. Never accept unexpected stdout.
        try:
            result = run_bounded(
                [sys.executable, "-I", __file__, *sys.argv[1:], "--guard-child"],
                new_session=not PROBE_MODE,
                inherit_stdin=True,
                text=True,
                timeout=KIRO_SHELL_GUARD_DEADLINE_SECS,
            )
        except Exception as exc:
            fail_closed("Boss shell authorization failed (%s)" % type(exc).__name__)
        sys.stderr.write(result.stderr)
        if result.returncode == 2 and not result.stdout.strip():
            # The guard child already emitted a complete policy denial. Do
            # not append an infrastructure-failure-flavoured second line.
            sys.exit(2)
        if result.returncode != 0 or result.stdout.strip():
            fail_closed("Boss shell authorization did not complete successfully")
        sys.exit(0)
    raw_stdin = sys.stdin.read()
    policy = load_policy()
    try:
        payload = json.loads(raw_stdin) if raw_stdin.strip() else None
    except Exception:
        fail_closed("PermissionRequest stdin was not valid JSON")
    if not isinstance(payload, dict):
        fail_closed("PermissionRequest stdin was not a JSON object")

    try:
        authorize(payload, policy)
    except SystemExit:
        raise
    except Exception as exc:
        report_relay_failure("unexpected adapter error (%s)" % (type(exc).__name__,), payload, policy)


def authorize(payload, policy):
    verify_binding_and_session(policy, payload)
    native_tool, cap, effective_paths, canonical, forward_record = canonicalise_permission_request(payload, policy)

    # Always forward through boss-event before any allow decision can be emitted.
    forward_event(forward_record, policy)

    reason = structural_reason(native_tool, cap, effective_paths, canonical, policy)
    if reason:
        emit_deny(reason)

    run_guards(policy, canonical)

    if policy["approval"] == "deny_unless_prior_grant":
        if native_tool == "execute_bash":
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
        report_relay_failure("unexpected adapter error (%s)" % (type(exc).__name__,))
