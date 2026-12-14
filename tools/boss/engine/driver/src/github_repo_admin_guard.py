#!/usr/bin/env python3
"""GitHub repository settings & administration write guard (PreToolUse hook).

Refuses shell commands that mutate GitHub repository settings or administration
(mutating `gh api` REST calls and GraphQL mutations, plus mutating `gh repo`,
`gh ruleset`, `gh secret`, and `gh variable` subcommands) while keeping
read-only inspection and normal PR/issue/check/release work allowed.

Controlled at runtime by the `github_repo_admin_guard` feature flag (default ON)
via `BOSS_FEATURE_FLAGS_PATH` pointing at the engine's `feature-flags.toml`.
"""
import json
import os
import posixpath
import re
import shlex
import sys
from urllib.parse import unquote, urlparse

# REVIEW_GUIDE_GUARD_FRAGMENT
# COMMAND_TOKENIZER_FRAGMENT
# NESTED_SHELL_BODIES_FRAGMENT

FLAG_NAME = "__GITHUB_REPO_ADMIN_GUARD_FLAG__"
FEATURE_FLAGS_PATH_ENV = "BOSS_FEATURE_FLAGS_PATH"
MAX_DEPTH = 4
MAX_PAYLOAD_FILE_BYTES = 256 * 1024

MALFORMED_REASON = (
    "Blocked (fail-closed): the GitHub repository administration guard could "
    "not read this tool call's payload, so it cannot verify whether the "
    "command mutates repository settings. Guards refuse what they cannot "
    "parse rather than approving by default. Re-issue the command as an "
    "ordinary shell command, and report this payload shape to the repo owner "
    "so the guard wiring can be updated."
)

REFUSAL_TEMPLATE = (
    "Blocked: modifying GitHub repository settings or administration "
    "({detail}) is not permitted from a worker session. Repository settings, "
    "branch protection, rulesets, secrets, variables, environments, webhooks, "
    "collaborators, deploy keys, and similar administration changes are owner "
    "policy decisions that require the repo owner. Do not work around this "
    "restriction; stop and raise this as a question for the repo owner "
    '(using `"$BOSS_BIN" propose done --outcome blocked` with a question '
    "explaining what setting change is needed and why). Read-only inspection "
    "(such as GET requests, `gh repo view`, or `gh ruleset list`) and normal "
    "pull request, issue, check, and release commands remain allowed."
)

SHELL_KEYWORDS = frozenset((
    "{", "}", "!", "if", "then", "else", "elif", "while", "until", "do",
    "done", "fi", "time",
))
DECL_BUILTINS = frozenset(("export", "declare", "typeset", "local", "readonly"))
ASSIGN_KV_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$", re.S)
VAR_REF_RE = re.compile(r"\$(?:\{([A-Za-z_][A-Za-z0-9_]*)\}|([A-Za-z_][A-Za-z0-9_]*))")
CMD_SUB_RE = re.compile(r"\$\(([^()]+)\)")
BACKTICK_SUB_RE = re.compile(r"`([^`]+)`")
ECHO_FLAG_RE = re.compile(r"^-[neE]+$")

# `gh` top-level global flags that consume the following token.
GH_GLOBAL_VALUE_FLAGS = frozenset(("-R", "--repo", "--hostname"))
GH_GLOBAL_SHORT_VALUE_CHARS = frozenset(("R",))

# `gh api` flags that take a value token (or attached value).
GH_API_VALUE_LONGS = frozenset((
    "--method",
    "--field",
    "--raw-field",
    "--input",
    "--header",
    "--jq",
    "--template",
    "--preview",
    "--cache",
    "--hostname",
    "--repo",
))
GH_API_SHORT_VALUE_CHARS = frozenset(("X", "f", "F", "H", "q", "t", "p", "R"))

MUTATING_HTTP_METHODS = frozenset(("POST", "PUT", "PATCH", "DELETE"))

# Repo-level REST endpoints (first path segment after `repos/{owner}/{repo}/`
# or `repositories/{id}/`) that mutate repository administration / settings.
ADMIN_SINGLE_SEGMENT_ENDPOINTS = frozenset((
    "rulesets",
    "environments",
    "hooks",
    "collaborators",
    "keys",
    "pages",
    "topics",
    "vulnerability-alerts",
    "automated-security-fixes",
    "transfer",
))

# Two-segment repo-level REST endpoints after `repos/{owner}/{repo}/`.
ADMIN_TWO_SEGMENT_ENDPOINTS = frozenset((
    ("actions", "permissions"),
    ("actions", "secrets"),
    ("actions", "variables"),
    ("dependabot", "secrets"),
))

# Org-level REST endpoints after `orgs/{org}/`.
ORG_ADMIN_SINGLE_SEGMENT_ENDPOINTS = frozenset(("rulesets",))
ORG_ADMIN_TWO_SEGMENT_ENDPOINTS = ADMIN_TWO_SEGMENT_ENDPOINTS

# GraphQL mutations that modify branch protection, rulesets, or repo settings.
BLOCKED_GRAPHQL_MUTATIONS = (
    "createBranchProtectionRule",
    "updateBranchProtectionRule",
    "deleteBranchProtectionRule",
    "createRepositoryRuleset",
    "updateRepositoryRuleset",
    "deleteRepositoryRuleset",
    "updateRepository",
    "deleteRepository",
    "archiveRepository",
    "unarchiveRepository",
    "transferRepository",
    "updateTopics",
    "createEnvironment",
    "deleteEnvironment",
    "createDeploymentBranchPolicy",
    "updateDeploymentBranchPolicy",
    "deleteDeploymentBranchPolicy",
    "updateRepositoryWebCommitSignoffRequired",
    "addDeployKey",
    "removeDeployKey",
)
BLOCKED_GRAPHQL_RE = re.compile(
    r"\b(" + "|".join(BLOCKED_GRAPHQL_MUTATIONS) + r")\b"
)
GRAPHQL_MUTATION_KEYWORD_RE = re.compile(r"\bmutation\b")

# Mutating `gh repo` subcommands.
BLOCKED_GH_REPO_ACTIONS = frozenset((
    "edit",
    "delete",
    "rename",
    "archive",
    "unarchive",
))
BLOCKED_GH_REPO_NESTED = {
    "deploy-key": frozenset(("add", "delete")),
    "autolink": frozenset(("create", "delete")),
}

# Read-only `gh ruleset` subcommands; anything else is treated as mutating.
ALLOWED_GH_RULESET_ACTIONS = frozenset(("view", "list", "check"))

# Mutating `gh secret` and `gh variable` subcommands.
BLOCKED_GH_SECRET_ACTIONS = frozenset(("set", "delete", "remove"))
BLOCKED_GH_VARIABLE_ACTIONS = frozenset(("set", "delete", "remove"))


def emit(decision, reason=None):
    out = {"decision": decision}
    if reason is not None:
        out["reason"] = reason
    sys.stdout.write(json.dumps(out))
    sys.exit(0)


def is_guard_disabled():
    """Return True only when BOSS_FEATURE_FLAGS_PATH explicitly sets the flag false."""
    path = os.environ.get(FEATURE_FLAGS_PATH_ENV)
    if not path:
        return False
    try:
        with open(path, "rb") as handle:
            raw = handle.read()
    except FileNotFoundError:
        return False
    except OSError:
        # Fail closed (default ON) when the flags file cannot be read.
        return False
    try:
        import tomllib
        data = tomllib.loads(raw.decode("utf-8"))
        return data.get(FLAG_NAME) is False
    except ImportError:
        pass
    except Exception:
        return False
    try:
        text = raw.decode("utf-8")
    except Exception:
        return False
    for line in text.splitlines():
        stripped = line.split("#", 1)[0].strip()
        if not stripped or "=" not in stripped:
            continue
        key, value = stripped.split("=", 1)
        key = key.strip().strip('"').strip("'")
        if key == FLAG_NAME:
            return value.strip().lower() == "false"
    return False


def expand_file_substitutions(token, shell_vars, cwd, written_files):
    """Expand `$(cat file)` / `$(< file)` / `` `cat file` `` substitutions via read_local_file."""
    if cwd is None or ("$(" not in token and "`" not in token):
        return token

    def resolve_inner(inner):
        try:
            records = command_records(inner)
        except Exception:
            return None
        groups = [g for g in records if g]
        if len(groups) != 1:
            return None
        grp = groups[0]
        paths = []
        rest = [expand_vars(t, shell_vars) for t in peel_keywords_and_prefixes(grp)]
        if not rest:
            # Bash/zsh `$(< file)` shorthand.
            paths.extend(expand_vars(t, shell_vars) for t in read_redirection_targets(grp))
        elif os.path.basename(rest[0]) == "cat":
            paths.extend(extract_cat_file_args(rest))
            paths.extend(expand_vars(t, shell_vars) for t in read_redirection_targets(grp))
        else:
            return None
        if not paths:
            return None
        parts = [read_local_file(p, cwd, written_files) for p in paths]
        joined = "\n".join(p for p in parts if p)
        return joined if joined else None

    def replace(match):
        resolved = resolve_inner(match.group(1))
        return resolved if resolved is not None else match.group(0)

    if "$(" in token:
        token = CMD_SUB_RE.sub(replace, token)
    if "`" in token:
        token = BACKTICK_SUB_RE.sub(replace, token)
    return token


def expand_vars(token, shell_vars, cwd=None, written_files=None):
    if shell_vars and "$" in token:
        def replace(match):
            name = match.group(1) or match.group(2)
            if name in shell_vars:
                return shell_vars[name]
            return match.group(0)

        token = VAR_REF_RE.sub(replace, token)
    if cwd is not None and ("$(" in token or "`" in token):
        token = expand_file_substitutions(token, shell_vars, cwd, written_files or {})
    return token


def normalize_api_path(endpoint):
    """Normalize a `gh api` endpoint to a clean relative path without leading `/`."""
    raw = endpoint.strip()
    if raw.startswith(("http://", "https://")):
        parsed = urlparse(raw)
        path = parsed.path
    else:
        path = raw.split("?", 1)[0].split("#", 1)[0]
    path = unquote(path)
    # Collapse `..`, `.`, and repeated slashes.
    norm = posixpath.normpath("/" + path).lstrip("/")
    if norm == ".":
        return ""
    # GitHub Enterprise API prefixes.
    if norm.startswith("api/v3/"):
        norm = norm[len("api/v3/"):]
    elif norm == "api/graphql":
        norm = "graphql"
    return norm


def is_admin_rest_endpoint(norm_path):
    """Return a short label if `norm_path` is a protected repo/org admin endpoint."""
    parts = [p for p in norm_path.split("/") if p]
    if not parts:
        return None
    lower = [p.lower() for p in parts]

    rest_lower = None
    if lower[0] == "repos" and len(lower) >= 3:
        rest_lower = lower[3:]
    elif lower[0] == "repositories" and len(lower) >= 2:
        rest_lower = lower[2:]
    elif lower[0] == "orgs" and len(lower) >= 2:
        org_rest = lower[2:]
        if not org_rest:
            return None
        if org_rest[0] in ORG_ADMIN_SINGLE_SEGMENT_ENDPOINTS:
            return norm_path
        if len(org_rest) >= 2 and (org_rest[0], org_rest[1]) in ORG_ADMIN_TWO_SEGMENT_ENDPOINTS:
            return norm_path
        return None
    else:
        return None

    # `repos/{owner}/{repo}` itself (PATCH repo settings, DELETE repo, etc.).
    if not rest_lower:
        return norm_path

    # `.../branches/<branch>/protection` and everything beneath it.
    # Require "protection" at index >= 2 so a branch literally named "protection"
    # (e.g. `branches/protection/rename`) is not misclassified, while still
    # matching branches containing `/` like `branches/release/1.0/protection`.
    if rest_lower[0] == "branches" and len(rest_lower) >= 3 and "protection" in rest_lower[2:]:
        return norm_path

    if rest_lower[0] in ADMIN_SINGLE_SEGMENT_ENDPOINTS:
        return norm_path

    if len(rest_lower) >= 2 and (rest_lower[0], rest_lower[1]) in ADMIN_TWO_SEGMENT_ENDPOINTS:
        return norm_path

    return None


def read_local_file(path_token, cwd, written_files):
    """Best-effort read of a payload file referenced by `--input` or `-F k=@file`."""
    if not path_token or path_token == "-":
        return ""
    candidate = path_token if os.path.isabs(path_token) else os.path.join(cwd, path_token)
    norm = os.path.normpath(candidate)
    if norm in written_files:
        return written_files[norm]
    if path_token in written_files:
        return written_files[path_token]
    try:
        with open(norm, "r", encoding="utf-8", errors="replace") as handle:
            return handle.read(MAX_PAYLOAD_FILE_BYTES)
    except OSError:
        return ""


def read_redirection_targets(group):
    """Extract input-redirection file paths (`< file`, `0<file`, `<> file`), skipping heredocs/here-strings."""
    targets = []
    index = 0
    while index < len(group):
        token = group[index]
        fd = 0
        while fd < len(token) and token[fd].isdigit():
            fd += 1
        rest = token[fd:]
        if rest.startswith(("<<", "<&")):
            index += 1
            continue
        op = None
        if rest.startswith("<>"):
            op = "<>"
        elif rest.startswith("<"):
            op = "<"
        if op is None:
            index += 1
            continue
        attached = rest[len(op):]
        if attached:
            targets.append(attached)
        elif index + 1 < len(group):
            targets.append(group[index + 1])
            index += 1
        index += 1
    return targets


def extract_cat_file_args(rest):
    """Return file path arguments when `rest` invokes `cat`."""
    if not rest or os.path.basename(rest[0]) != "cat":
        return []
    files = []
    after_dd = False
    for tok in rest[1:]:
        if not after_dd and tok == "--":
            after_dd = True
            continue
        if not after_dd and tok.startswith("-") and tok != "-":
            continue
        if tok != "-":
            files.append(tok)
    return files


def collect_stdin_texts(group, cwd, written_files, shell_vars=None):
    """Collect heredoc, here-string, input-redirection, and piped upstream texts for stdin."""
    chunks = []
    body = getattr(group, "body", "") or ""
    if body:
        chunks.append(body)
    here = here_string_body(group)
    if here:
        chunks.append(here)
    for target in read_redirection_targets(group):
        content = read_local_file(expand_vars(target, shell_vars), cwd, written_files)
        if content:
            chunks.append(content)
    for upstream in getattr(group, "pipe_sources", []):
        up_body = getattr(upstream, "body", "") or ""
        if up_body:
            chunks.append(up_body)
        up_here = here_string_body(upstream)
        if up_here:
            chunks.append(up_here)
        for target in read_redirection_targets(upstream):
            content = read_local_file(expand_vars(target, shell_vars), cwd, written_files)
            if content:
                chunks.append(content)
        up_rest = [
            expand_vars(tok, shell_vars, cwd, written_files)
            for tok in peel_keywords_and_prefixes(upstream)
        ]
        if not up_rest:
            continue
        prog = os.path.basename(up_rest[0])
        if prog == "cat":
            for path in extract_cat_file_args(up_rest):
                content = read_local_file(path, cwd, written_files)
                if content:
                    chunks.append(content)
        elif prog == "echo":
            echo_args = up_rest[1:]
            idx = 0
            while idx < len(echo_args) and ECHO_FLAG_RE.match(echo_args[idx]):
                idx += 1
            payload = " ".join(echo_args[idx:])
            if payload:
                chunks.append(payload)
        elif prog == "printf":
            for arg in up_rest[1:]:
                if arg:
                    chunks.append(arg)
            if len(up_rest) > 1:
                chunks.append(" ".join(up_rest[1:]))
        else:
            # Arbitrary upstream programs (e.g. `jq -n --arg body ...`) carry
            # flags, variable values, and filter expressions in their argv;
            # never treat arbitrary argv tokens as raw GraphQL documents. Only
            # inspect tokens that parse as a JSON object with a string `query`.
            for arg in up_rest[1:]:
                stripped = arg.strip()
                if not stripped.startswith("{"):
                    continue
                try:
                    parsed = json.loads(stripped)
                except ValueError:
                    continue
                if isinstance(parsed, dict) and isinstance(parsed.get("query"), str):
                    chunks.append(stripped)
    return chunks


def extract_graphql_documents(text):
    """Extract GraphQL document string(s) from raw GraphQL text or a JSON `--input` payload."""
    stripped = text.strip()
    if not stripped:
        return []
    if stripped.startswith("{"):
        try:
            parsed = json.loads(stripped)
        except ValueError:
            pass
        else:
            if isinstance(parsed, dict):
                query = parsed.get("query")
                return [query] if isinstance(query, str) else []
    return [text]


def strip_graphql_strings_and_comments(doc):
    """Remove GraphQL string literals (regular and block) and `#` comments."""
    out = []
    i = 0
    n = len(doc)
    while i < n:
        ch = doc[i]
        if ch == "#":
            while i < n and doc[i] != "\n":
                i += 1
            out.append(" ")
            continue
        if ch == '"':
            if doc[i:i + 3] == '"""':
                i += 3
                while i < n:
                    if doc[i:i + 4] == '\\"""':
                        i += 4
                        continue
                    if doc[i:i + 3] == '"""':
                        i += 3
                        break
                    i += 1
                out.append(" ")
                continue
            i += 1
            while i < n:
                c = doc[i]
                if c == "\\":
                    i += 2
                    continue
                if c == '"' or c == "\n":
                    i += 1
                    break
                i += 1
            out.append(" ")
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def find_blocked_graphql_mutation(texts):
    """Return the matched GraphQL mutation name if any payload mutates repo admin settings."""
    for text in texts:
        if not text:
            continue
        for doc in extract_graphql_documents(text):
            cleaned = strip_graphql_strings_and_comments(doc)
            if GRAPHQL_MUTATION_KEYWORD_RE.search(cleaned):
                match = BLOCKED_GRAPHQL_RE.search(cleaned)
                if match:
                    return match.group(1)
    return None


def parse_gh_api(args):
    """Parse `gh api` flags and positionals, handling arbitrary flag order."""
    explicit_method = None
    has_implicit_post_flag = False
    has_help = False
    field_values = []
    input_sources = []
    positionals = []

    i = 0
    n = len(args)
    after_double_dash = False
    while i < n:
        arg = args[i]
        if after_double_dash:
            positionals.append(arg)
            i += 1
            continue
        if arg == "--":
            after_double_dash = True
            i += 1
            continue
        if arg in ("-h", "--help"):
            has_help = True
            i += 1
            continue
        if arg.startswith("--"):
            if "=" in arg:
                flag, val = arg.split("=", 1)
                if flag == "--method":
                    explicit_method = val
                elif flag in ("--field", "--raw-field"):
                    has_implicit_post_flag = True
                    field_values.append((flag, val))
                elif flag == "--input":
                    has_implicit_post_flag = True
                    input_sources.append(val)
                i += 1
                continue
            if arg in GH_API_VALUE_LONGS:
                val = args[i + 1] if i + 1 < n else ""
                if arg == "--method":
                    explicit_method = val
                elif arg in ("--field", "--raw-field"):
                    has_implicit_post_flag = True
                    field_values.append((arg, val))
                elif arg == "--input":
                    has_implicit_post_flag = True
                    input_sources.append(val)
                i += 2
                continue
            # Boolean long flag (`--paginate`, `--silent`, `--include`, `--slurp`, `--verbose`, ...)
            i += 1
            continue
        if arg.startswith("-") and arg != "-":
            body = arg[1:]
            pos = 0
            consumed_next = False
            while pos < len(body):
                ch = body[pos]
                if ch == "h":
                    has_help = True
                    pos += 1
                    continue
                if ch in GH_API_SHORT_VALUE_CHARS:
                    attached = body[pos + 1:]
                    if attached:
                        val = attached[1:] if attached.startswith("=") else attached
                    elif i + 1 < n:
                        val = args[i + 1]
                        consumed_next = True
                    else:
                        val = ""
                    if ch == "X":
                        explicit_method = val
                    elif ch in ("f", "F"):
                        has_implicit_post_flag = True
                        field_values.append(("-" + ch, val))
                    break
                pos += 1
            i += 2 if consumed_next else 1
            continue
        positionals.append(arg)
        i += 1

    return {
        "explicit_method": explicit_method,
        "has_implicit_post_flag": has_implicit_post_flag,
        "has_help": has_help,
        "field_values": field_values,
        "input_sources": input_sources,
        "positionals": positionals,
    }


def check_gh_api(args, group, cwd, written_files, shell_vars=None):
    parsed = parse_gh_api(args)
    if parsed["has_help"]:
        return None
    if not parsed["positionals"]:
        return None

    endpoint = parsed["positionals"][0]
    norm = normalize_api_path(endpoint)

    if parsed["explicit_method"] is not None:
        method = parsed["explicit_method"].strip().upper()
    elif parsed["has_implicit_post_flag"]:
        method = "POST"
    else:
        method = "GET"

    # GraphQL endpoint (`graphql`, `/graphql`, `https://api.github.com/graphql`, `/api/graphql`).
    if norm.lower() == "graphql":
        if method not in MUTATING_HTTP_METHODS:
            return None
        candidate_texts = []
        for flag, raw_val in parsed["field_values"]:
            # Only the `query` field carries the GraphQL document; other
            # `-f`/`-F`/`--field`/`--raw-field` entries are GraphQL variables.
            if "=" not in raw_val:
                continue
            key, val = raw_val.split("=", 1)
            if key != "query":
                continue
            # `-F` / `--field` supports `@file` and `@-`.
            if flag in ("-F", "--field") and val.startswith("@"):
                source = val[1:]
                if source == "-":
                    candidate_texts.extend(collect_stdin_texts(group, cwd, written_files, shell_vars))
                else:
                    candidate_texts.append(read_local_file(source, cwd, written_files))
            else:
                candidate_texts.append(val)
        for src in parsed["input_sources"]:
            if src == "-":
                candidate_texts.extend(collect_stdin_texts(group, cwd, written_files, shell_vars))
            else:
                candidate_texts.append(read_local_file(src, cwd, written_files))
        mutation = find_blocked_graphql_mutation(candidate_texts)
        if mutation:
            return f"gh api graphql mutation `{mutation}`"
        return None

    # REST endpoints.
    if method not in MUTATING_HTTP_METHODS:
        return None
    matched_endpoint = is_admin_rest_endpoint(norm)
    if matched_endpoint is not None:
        return f"gh api {method} {matched_endpoint}"
    return None


def extract_gh_subcommands(
    args,
    value_flags=GH_GLOBAL_VALUE_FLAGS,
    short_value_chars=GH_GLOBAL_SHORT_VALUE_CHARS,
    short_help=True,
):
    """Extract positional tokens and whether help was requested, skipping value flags."""
    positionals = []
    has_help = False
    allow_short_help = short_help and "h" not in short_value_chars
    i = 0
    n = len(args)
    while i < n:
        arg = args[i]
        if arg == "--":
            positionals.extend(args[i + 1:])
            break
        if arg == "--help" or (allow_short_help and arg == "-h"):
            has_help = True
            i += 1
            continue
        if arg.startswith("--"):
            if "=" in arg:
                i += 1
            elif arg in value_flags:
                i += 2
            else:
                i += 1
            continue
        if arg.startswith("-") and arg != "-":
            body = arg[1:]
            consumed_next = False
            for idx, ch in enumerate(body):
                if ch in short_value_chars:
                    if idx + 1 == len(body):
                        consumed_next = True
                    break
                if allow_short_help and ch == "h":
                    has_help = True
            i += 2 if consumed_next else 1
            continue
        positionals.append(arg)
        i += 1
    return positionals, has_help


def check_gh_command(rest, group, cwd, written_files, shell_vars=None):
    """Return a short refusal detail if `rest` is a blocked `gh` command, else None."""
    if not rest or os.path.basename(rest[0]) != "gh":
        return None

    # Locate the first top-level `gh` subcommand, skipping global flags (`-R`, `--repo`, `--hostname`).
    args = rest[1:]
    sub_index = None
    i = 0
    while i < len(args):
        arg = args[i]
        if arg == "--":
            break
        if arg in ("-h", "--help", "--version"):
            return None
        if arg in GH_GLOBAL_VALUE_FLAGS:
            i += 2
            continue
        if arg.startswith("--"):
            i += 1
            continue
        if arg.startswith("-") and arg != "-":
            body = arg[1:]
            consumed_next = False
            for idx, ch in enumerate(body):
                if ch in GH_GLOBAL_SHORT_VALUE_CHARS:
                    if idx + 1 == len(body):
                        consumed_next = True
                    break
                if ch == "h":
                    return None
            i += 2 if consumed_next else 1
            continue
        sub_index = i
        break

    if sub_index is None:
        return None

    sub = args[sub_index]
    sub_args = args[sub_index + 1:]

    if sub == "api":
        return check_gh_api(sub_args, group, cwd, written_files, shell_vars)

    if sub == "repo":
        # Locate the `repo` subcommand first so help detection is subcommand-aware
        # (on `gh repo edit`, `-h` is `--homepage URL`, not `--help`).
        action_index = None
        j = 0
        while j < len(sub_args):
            arg = sub_args[j]
            if arg == "--":
                break
            if arg in ("-h", "--help"):
                return None
            if arg in GH_GLOBAL_VALUE_FLAGS:
                j += 2
                continue
            if arg.startswith("--"):
                j += 1
                continue
            if arg.startswith("-") and arg != "-":
                body = arg[1:]
                consumed_next = False
                for idx, ch in enumerate(body):
                    if ch in GH_GLOBAL_SHORT_VALUE_CHARS:
                        if idx + 1 == len(body):
                            consumed_next = True
                        break
                    if ch == "h":
                        return None
                j += 2 if consumed_next else 1
                continue
            action_index = j
            break
        if action_index is None:
            return None
        action = sub_args[action_index]
        action_args = sub_args[action_index + 1:]
        repo_value_flags = GH_GLOBAL_VALUE_FLAGS | frozenset((
            "--description", "--homepage", "--default-branch", "--visibility",
            "--title", "--key-prefix", "--url-template",
        ))
        if action == "edit":
            _, has_help = extract_gh_subcommands(
                action_args,
                value_flags=repo_value_flags,
                short_value_chars=GH_GLOBAL_SHORT_VALUE_CHARS | frozenset(("d", "h", "t")),
                short_help=False,
            )
            if has_help:
                return None
            return "gh repo edit"
        if action in BLOCKED_GH_REPO_ACTIONS:
            _, has_help = extract_gh_subcommands(
                action_args,
                value_flags=repo_value_flags,
                short_value_chars=GH_GLOBAL_SHORT_VALUE_CHARS | frozenset(("d", "t")),
            )
            if has_help:
                return None
            return f"gh repo {action}"
        if action in BLOCKED_GH_REPO_NESTED:
            nested_pos, has_help = extract_gh_subcommands(
                action_args,
                value_flags=repo_value_flags,
                short_value_chars=GH_GLOBAL_SHORT_VALUE_CHARS | frozenset(("d", "t")),
            )
            if has_help or not nested_pos:
                return None
            if nested_pos[0] in BLOCKED_GH_REPO_NESTED[action]:
                return f"gh repo {action} {nested_pos[0]}"
        return None

    if sub == "ruleset":
        pos, has_help = extract_gh_subcommands(sub_args)
        if has_help or not pos:
            return None
        action = pos[0]
        if action not in ALLOWED_GH_RULESET_ACTIONS:
            return f"gh ruleset {action}"
        return None

    if sub == "secret":
        pos, has_help = extract_gh_subcommands(
            sub_args,
            value_flags=GH_GLOBAL_VALUE_FLAGS | frozenset(("--app", "--body", "--env", "--org", "--repos", "--visibility", "--user")),
            short_value_chars=GH_GLOBAL_SHORT_VALUE_CHARS | frozenset(("a", "b", "e", "o", "r", "v")),
        )
        if has_help or not pos:
            return None
        if pos[0] in BLOCKED_GH_SECRET_ACTIONS:
            return f"gh secret {pos[0]}"
        return None

    if sub == "variable":
        pos, has_help = extract_gh_subcommands(
            sub_args,
            value_flags=GH_GLOBAL_VALUE_FLAGS | frozenset(("--body", "--env", "--org", "--repos", "--visibility")),
            short_value_chars=GH_GLOBAL_SHORT_VALUE_CHARS | frozenset(("b", "e", "o", "r", "v")),
        )
        if has_help or not pos:
            return None
        if pos[0] in BLOCKED_GH_VARIABLE_ACTIONS:
            return f"gh variable {pos[0]}"
        return None

    return None


def peel_keywords_and_prefixes(group):
    """Strip leading shell keywords and launcher wrappers/env assignments."""
    tokens = without_redirections(list(group))
    index = 0
    while index < len(tokens) and tokens[index] in SHELL_KEYWORDS:
        index += 1
    rest = strip_prefixes(tokens[index:])
    while rest and rest[0] in SHELL_KEYWORDS:
        rest = strip_prefixes(rest[1:])
    return rest


def record_written_content(group, rest, cwd, written_files):
    """Record inline content written to files in the same command for later `--input` checks."""
    targets = write_redirection_targets(group)
    if not targets:
        return
    content = getattr(group, "body", "") or ""
    if not content:
        here = here_string_body(group)
        if here:
            content = here
    if not content and rest:
        prog = os.path.basename(rest[0])
        if prog in ("echo", "printf"):
            content = " ".join(rest[1:])
    if not content:
        return
    for target in targets:
        candidate = target if os.path.isabs(target) else os.path.join(cwd, target)
        written_files[os.path.normpath(candidate)] = content
        written_files[target] = content


def inspect_command(command, cwd, shell_vars=None, written_files=None, depth=0):
    """Return refusal detail string if `command` runs a blocked GitHub admin write, else None."""
    if depth > MAX_DEPTH:
        return None
    shell_vars = dict(shell_vars or {})
    written_files = dict(written_files or {})

    # Extract command substitutions `$(...)` and backticks so embedded `gh` calls are inspected too.
    substitutions = []
    try:
        scan = extract_substitutions(command)
        substitutions = scan.get("subs", [])
    except Exception:
        pass

    records = command_records(command)
    if any(group.error for group in records):
        # Fallback on lex errors: keep physical segments visible to the denylist.
        groups = [
            CommandGroup(part)
            for part in command_groups(command)
            if part
        ]
    else:
        groups = [group for group in records if group]

    for group in groups:
        # Collect leading inline assignments before stripping prefixes.
        tokens = without_redirections(list(group))
        for tok in tokens:
            m = ASSIGN_KV_RE.match(tok)
            if m:
                shell_vars[m.group(1)] = expand_vars(m.group(2), shell_vars, cwd, written_files)
            else:
                break

        rest = peel_keywords_and_prefixes(group)
        expanded_rest = [expand_vars(tok, shell_vars, cwd, written_files) for tok in rest]

        if expanded_rest:
            prog = os.path.basename(expanded_rest[0])
            if prog in DECL_BUILTINS:
                for tok in expanded_rest[1:]:
                    if tok.startswith("-"):
                        continue
                    m = ASSIGN_KV_RE.match(tok)
                    if m:
                        shell_vars[m.group(1)] = expand_vars(m.group(2), shell_vars, cwd, written_files)
                continue

        record_written_content(group, expanded_rest, cwd, written_files)

        if expanded_rest:
            detail = check_gh_command(expanded_rest, group, cwd, written_files, shell_vars)
            if detail:
                return detail
            prog = os.path.basename(expanded_rest[0])
            if prog == "eval" and len(expanded_rest) > 1:
                detail = inspect_command(
                    " ".join(expanded_rest[1:]), cwd, shell_vars, written_files, depth + 1
                )
                if detail:
                    return detail

        if depth < MAX_DEPTH:
            bodies, _ = shell_nested_bodies(group)
            for body in bodies:
                detail = inspect_command(
                    expand_vars(body, shell_vars), cwd, shell_vars, written_files, depth + 1
                )
                if detail:
                    return detail

    for sub_cmd in substitutions:
        detail = inspect_command(sub_cmd, cwd, shell_vars, written_files, depth + 1)
        if detail:
            return detail

    return None


def main():
    if is_guard_disabled():
        emit("approve")

    try:
        payload = json.load(sys.stdin)
    except Exception as error:
        emit("block", f"{MALFORMED_REASON} Detail: hook stdin was not JSON ({error}).")
    if not isinstance(payload, dict):
        emit("block", f"{MALFORMED_REASON} Detail: hook payload was not a JSON object.")
    tool_name = payload.get("tool_name")
    if isinstance(tool_name, str) and tool_name and tool_name != "Bash":
        emit("approve")
    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        emit("block", f"{MALFORMED_REASON} Detail: tool_input was not an object.")
    command = tool_input.get("command")
    if not isinstance(command, str):
        emit("block", f"{MALFORMED_REASON} Detail: tool_input.command was not a string.")

    effort = effort_escalation_masked_command(command)
    if effort is not None:
        command = effort
    masked = review_guide_masked_command(command)
    if masked is not None:
        command = masked

    if not command.strip():
        emit("approve")

    cwd = payload.get("cwd")
    if not isinstance(cwd, str) or not cwd:
        cwd = os.getcwd()

    detail = inspect_command(command, cwd)
    if detail:
        emit("block", REFUSAL_TEMPLATE.format(detail=detail))
    emit("approve")


if __name__ == "__main__":
    main()
