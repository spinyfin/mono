//! Shared Python fragments for driver `PreToolUse` guards.

/// Programs that cannot run in static-analysis-only worker sessions.
#[macro_export]
macro_rules! render_reviewer_blocked_programs {
    () => { "REVIEWER_BLOCKED={'make','just','cmake','ninja','meson','buck','xcodebuild','gradle','gradlew','mvn','mvnw','sbt','dotnet','pytest','tox','nox','rustfmt','gofmt','prettier','black','ruff','protoc','buf','codegen','npx','npm','pnpm','yarn','bun','deno','node','python','python3','ruby','perl','php','lua','java','kotlinc','swift','uv','poetry','pipenv','maturin','checkleft'}\n" };
}

pub const REVIEWER_BLOCKED_PROGRAMS_PY: &str = crate::render_reviewer_blocked_programs!();

/// Conversation scratch policy shared by the adapter and data guard.
#[macro_export]
macro_rules! render_conversation_scratch {
    () => {
        r#"
def conversation_scratch_base(root, conversation):
    if not isinstance(root, str) or not root or not isinstance(conversation, str):
        return None
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}", conversation):
        return None
    base = os.path.join(os.path.realpath(root), conversation)
    return base if os.path.realpath(base) == base else None


def conversation_scratch_contains(resolved, base):
    if base is None:
        return False
    # Keep ancestors and transcripts protected; never resolve allow roots.
    return any(resolved == allowed or resolved.startswith(allowed + os.sep)
               for allowed in (os.path.join(base, "scratch"),
                               os.path.join(base, ".system_generated", "steps"),
                               os.path.join(base, ".system_generated", "tasks")))


def glob_wildcard_uses_unmodeled_brackets(wildcard):
    # Python's glob/fnmatch does not implement POSIX classes, equivalence
    # classes, collating symbols or bash's `[^` negation, and it does not
    # treat a `]` first in the set as a literal member. A `[` that appears
    # inside an already-open bracket expression in the same path component is
    # unmodelled, as are `[!`, `[^` and a leading `]` (`[]a]`, `[]...]`).
    in_bracket = False
    for index, char in enumerate(wildcard):
        if char == os.sep:
            in_bracket = False
        elif char == '[':
            if in_bracket:
                return True
            nxt = wildcard[index + 1:index + 2]
            if nxt in ('!', '^', ']'):
                return True
            in_bracket = True
        elif char == ']' and in_bracket:
            in_bracket = False
    return False


GLOB_EXPANSION_LIMIT = 2000


def glob_expand_conservative(expanded):
    # Component-wise expansion of an absolute glob that is a superset of what
    # bash matches. Every wildcard component is expanded against each
    # directory the earlier components reached, so a link planted in one
    # component is followed into the next. A component Python cannot model
    # (see glob_wildcard_uses_unmodeled_brackets) matches every entry, and
    # fnmatch does not hide dotfiles the way bash does. Returns
    # `(matches, complete)`: a walk that grows past GLOB_EXPANSION_LIMIT stops
    # and reports `complete=False`, because a truncated list is no longer a
    # superset and every caller must treat that as unknown, never as a match
    # set it can approve.
    parts = expanded.split(os.sep)
    current = [os.sep] if expanded.startswith(os.sep) else [""]
    for part in parts[1:] if expanded.startswith(os.sep) else parts:
        if part == "":
            continue
        wild = any(char in part for char in "*?[")
        following = []
        for base in current:
            if not wild:
                following.append(os.path.join(base, part))
                continue
            try:
                names = os.listdir(base or ".")
            except OSError:
                continue
            if glob_wildcard_uses_unmodeled_brackets(part):
                matched = names
            else:
                matched = fnmatch.filter(names, part)
            following.extend(os.path.join(base, name) for name in matched)
        if len(following) > GLOB_EXPANSION_LIMIT:
            return following[:GLOB_EXPANSION_LIMIT], False
        current = following
    return current, True
"#
    };
}

pub fn with_conversation_scratch(template: &str) -> String {
    template.replace("# CONVERSATION_SCRATCH_FRAGMENT", crate::render_conversation_scratch!())
}

/// Read-only-program classifier shared by the adapter and the data-dir guard.
///
/// Must be rendered after [`render_command_tokenizer!`]: `group_is_scratch_safe`
/// peels launcher prefixes with `strip_prefixes`.
#[macro_export]
macro_rules! render_scratch_safe_programs {
    () => {
        r#"
SCRATCH_SAFE_PROGRAMS = {
    "cat", "head", "tail", "wc", "ls", "echo", "printf", "true", "false", ":",
    "pwd", "test", "[", "dirname", "basename", "cd", "pushd", "popd",
}
SCRATCH_PATTERN_FILE_FLAGS = {
    "grep": ("-f", "--file"),
    "rg": ("-f", "--file"),
    "sed": ("-f", "--file"),
    "awk": ("-f", "--file"),
    "gawk": ("-f", "--file"),
}


def program_uses_pattern_file(rest):
    program = os.path.basename(rest[0]) if rest else ""
    flags = SCRATCH_PATTERN_FILE_FLAGS.get(program, ())
    if not flags:
        return False
    for arg in rest[1:]:
        if arg == "--":
            break
        if arg in flags:
            return True
        if any(arg.startswith(flag + "=") for flag in flags if flag.startswith("--")):
            return True
        if arg.startswith("-") and not arg.startswith("--"):
            for flag in flags:
                if len(flag) == 2 and flag[1] in arg[1:]:
                    return True
    return False


RG_COMMAND_RUNNING_FLAGS = ("--pre", "--hostname-bin")
SED_PRINT_COMMANDS = set("pdnNPqQl=xhHgG")
SED_SAFE_S_FLAGS = set("gipImM0123456789")


def program_runs_helper_command(rest):
    program = os.path.basename(rest[0]) if rest else ""
    if program != "rg":
        return False
    for arg in rest[1:]:
        if arg == "--":
            break
        if any(arg == flag or arg.startswith(flag + "=") for flag in RG_COMMAND_RUNNING_FLAGS):
            return True
    return False


def _sed_delimited(script, index, delim):
    length = len(script)
    while index < length:
        char = script[index]
        if char == chr(92) and index + 1 < length:
            index += 2
            continue
        if char == delim:
            return index + 1
        if char == chr(10):
            return None
        index += 1
    return None


def _sed_address(script, index):
    length = len(script)
    while index < length and script[index] in " \t":
        index += 1
    if index >= length:
        return index, True
    char = script[index]
    if char.isdigit():
        while index < length and script[index].isdigit():
            index += 1
        return index, True
    if char == "$":
        return index + 1, True
    if char == "/":
        nxt = _sed_delimited(script, index + 1, "/")
        return (nxt, True) if nxt is not None else (index, False)
    if char == chr(92) and index + 1 < length:
        nxt = _sed_delimited(script, index + 2, script[index + 1])
        return (nxt, True) if nxt is not None else (index, False)
    return index, True


def _sed_script_is_print_only(script):
    # Fail closed: only addresses plus print/delete/hold/s///y/// with a
    # fully modelled flag run are trusted. e/w/W, other delimiters' exec
    # flags, and any unparsed remainder keep the group untrusted.
    index, length = 0, len(script)
    while index < length:
        char = script[index]
        if char in " \t\r\n;{}":
            index += 1
            continue
        if char == chr(35):
            while index < length and script[index] != chr(10):
                index += 1
            continue
        nxt, ok = _sed_address(script, index)
        if not ok:
            return False
        had_address = nxt != index
        index = nxt
        if had_address and index < length and script[index] == ",":
            index += 1
            nxt, ok = _sed_address(script, index)
            if not ok:
                return False
            index = nxt
        while index < length and script[index] in " \t":
            index += 1
        if index < length and script[index] == "!":
            index += 1
            while index < length and script[index] in " \t":
                index += 1
        if index >= length:
            return True
        cmd = script[index]
        index += 1
        if cmd in "sS":
            if index >= length:
                return False
            delim = script[index]
            index += 1
            index = _sed_delimited(script, index, delim)
            if index is None:
                return False
            index = _sed_delimited(script, index, delim)
            if index is None:
                return False
            while index < length and script[index] not in " \t\r\n;{}#":
                if script[index] not in SED_SAFE_S_FLAGS:
                    return False
                index += 1
        elif cmd in "yY":
            if index >= length:
                return False
            delim = script[index]
            index += 1
            index = _sed_delimited(script, index, delim)
            if index is None:
                return False
            index = _sed_delimited(script, index, delim)
            if index is None:
                return False
        elif cmd not in SED_PRINT_COMMANDS:
            return False
    return True


SED_INERT_LONG = {
    "--quiet", "--silent", "--regexp-extended", "--posix", "--debug", "--sandbox",
    "--null-data", "--separate", "--unbuffered", "--binary", "--follow-symlinks",
}
SED_INERT_SHORT = set("nEsrzub")


def sed_collect_scripts(args):
    # Walk all of argv: GNU sed permutes options, so an -e/--expression can
    # follow a positional. Once any expression is seen, every positional is an
    # input file. Anything unmodelled (an unknown or abbreviated long option,
    # -f, -i, an unknown short flag) returns None so the group stays untrusted.
    scripts, positionals = [], []
    index, length = 0, len(args)
    while index < length:
        arg = args[index]
        if arg == "--":
            positionals.extend(args[index + 1:])
            break
        if arg == "--expression":
            if index + 1 >= length:
                return None
            scripts.append(args[index + 1])
            index += 2
            continue
        if arg.startswith("--expression="):
            scripts.append(arg.split("=", 1)[1])
            index += 1
            continue
        if arg.startswith("--"):
            if arg not in SED_INERT_LONG:
                return None
            index += 1
            continue
        if arg.startswith("-") and arg != "-":
            pos, body, consumed = 0, arg[1:], 1
            while pos < len(body):
                char = body[pos]
                if char == "l":
                    # macOS sed -l is line-buffered and takes no value, GNU sed
                    # -l takes a width; a print-only read never needs it.
                    return None
                if char == "e":
                    attached = body[pos + 1:]
                    if attached:
                        value = attached
                    elif index + consumed < length:
                        value = args[index + consumed]
                        consumed += 1
                    else:
                        return None
                    scripts.append(value)
                    break
                if char not in SED_INERT_SHORT:
                    return None
                pos += 1
            index += consumed
            continue
        positionals.append(arg)
        index += 1
    if not scripts:
        if not positionals:
            return None
        scripts.append(positionals[0])
    return scripts


def sed_is_scratch_safe(args):
    has_n = False
    for arg in args:
        if arg == "--":
            break
        if arg in ("-i", "--in-place") or arg.startswith("--in-place="):
            return False
        if arg in ("-n", "--quiet", "--silent") or (
                arg.startswith("-") and not arg.startswith("--") and "n" in arg[1:]):
            has_n = True
    if not has_n:
        return False
    scripts = sed_collect_scripts(args)
    if scripts is None:
        return False
    return all(_sed_script_is_print_only(script) for script in scripts)


ENV_INERT_FLAGS = {"-i", "--ignore-environment", "-", "-0", "--null", "-v", "--debug", "--"}
COMMAND_STRING_WRAPPERS = ("flock", "script", "su")


def wrapper_prefix_is_inert(prefix):
    # Only env options that cannot change which program runs are trusted
    # (BSD `env -P dir` searches `dir` for the utility, so a planted ./cat would
    # run). flock/script/su take their command as an option value, which is a
    # shell string this classifier does not model.
    index = 0
    while index < len(prefix):
        base = wrapper_basename(prefix[index])
        index += 1
        if base in COMMAND_STRING_WRAPPERS:
            return False
        if base != "env":
            continue
        while index < len(prefix) and prefix[index].startswith("-"):
            option = prefix[index]
            index += 1
            if option in ENV_INERT_FLAGS:
                if option == "--":
                    break
                continue
            if option in ("-u", "--unset"):
                index += 1
                continue
            if option.startswith("--unset=") or (option.startswith("-u") and not option.startswith("--")):
                continue
            return False
    return True


def group_is_scratch_safe(group):
    stripped = expand_env_split_string(without_redirections(list(group)))
    offset = strip_prefix_offset(stripped)
    if not wrapper_prefix_is_inert(stripped[:offset]):
        return False
    # An assignment prefix (PATH=..., or env NAME=...) can redirect which
    # program a bare name resolves to, so no assignment is trusted.
    if any(ASSIGNMENT_RE.match(token) for token in stripped[:offset]):
        return False
    # strip_prefix_offset matches wrappers by basename, so /tmp/env or
    # ./nice would otherwise be treated as the real launcher.
    for token in stripped[:offset]:
        if ASSIGNMENT_RE.match(token):
            continue
        name = token[1:] if token.startswith("=") else token
        if "/" in name:
            return False
    rest = stripped[offset:]
    if not rest:
        # A wrapper that consumed option values and left nothing may have run
        # a command string; only a truly empty group is trivially safe.
        return offset == 0
    # Only a bare name resolves through PATH to the real read-only program;
    # a path-qualified name can be any planted script.
    if "/" in rest[0]:
        return False
    program = rest[0]
    if program in SCRATCH_SAFE_PROGRAMS:
        return True
    if program == "rg" and program_runs_helper_command(rest):
        return False
    if program in ("grep", "rg") and not program_uses_pattern_file(rest):
        return True
    if program == "sed" and sed_is_scratch_safe(rest[1:]):
        return True
    return False
"#
    };
}

pub const SCRATCH_SAFE_PROGRAMS_PY: &str = crate::render_scratch_safe_programs!();

/// Shared placement-command parser for both command guards.
///
/// Returns normalised sources, destination tokens and whether extraction
/// uses the tracked cwd. Each guard applies its own path policy to those
/// tokens. Must be rendered after [`render_command_tokenizer!`].
#[macro_export]
macro_rules! render_placement_commands {
    () => {
        r#"
LINK_PRESERVING_CP_FLAGS = set("aRrPdp")
LINK_PRESERVING_CP_LONG = ("--archive", "--recursive", "--no-dereference", "--preserve")


def parse_link_operands(rest):
    """Targets and destination paths for ln / mv / cp -t."""
    args = rest[1:]
    dest_dir = None
    operands = []
    index = 0
    while index < len(args):
        arg = args[index]
        if arg == "--":
            operands.extend(args[index + 1:])
            break
        long_name = arg.split("=", 1)[0]
        if arg.startswith("--") and len(long_name) >= 3 and "--target-directory".startswith(long_name):
            if "=" in arg:
                dest_dir = arg.split("=", 1)[1]
                index += 1
            elif index + 1 < len(args):
                dest_dir = args[index + 1]
                index += 2
            else:
                index += 1
            continue
        if arg.startswith("-") and arg != "-" and not arg.startswith("--"):
            # Walk the cluster: -t (and -S, the backup suffix) take a value
            # that is either the rest of the word or the next argument.
            body, pos, step = arg[1:], 0, 1
            while pos < len(body):
                if body[pos] in "tS":
                    attached = body[pos + 1:]
                    if attached:
                        value = attached
                    elif index + 1 < len(args):
                        value = args[index + 1]
                        step = 2
                    else:
                        value = None
                    if body[pos] == "t" and value is not None and "T" not in body[:pos]:
                        dest_dir = value
                    break
                pos += 1
            index += step
            continue
        if arg.startswith("--"):
            index += 1
            continue
        operands.append(arg)
        index += 1
    if dest_dir is not None:
        return operands, [os.path.join(dest_dir, os.path.basename(target) or target) for target in operands], dest_dir
    if not operands:
        return [], [], None
    if len(operands) == 1:
        return operands, [os.path.basename(operands[0]) or operands[0]], None
    dest = operands[-1]
    targets = operands[:-1]
    if len(targets) == 1:
        return targets, [dest], None
    return targets, [os.path.join(dest, os.path.basename(target) or target) for target in targets], dest


def cp_creates_links(rest):
    for arg in rest[1:]:
        if arg == "--":
            break
        if arg in ("-s", "--symbolic-link", "-l", "--link"):
            return True
        if arg.startswith("-") and not arg.startswith("--") and ("s" in arg[1:] or "l" in arg[1:]):
            return True
    return False


def cp_preserves_links(rest):
    for arg in rest[1:]:
        if arg == "--":
            break
        if arg.startswith("--"):
            if arg.split("=", 1)[0] in LINK_PRESERVING_CP_LONG:
                return True
        elif arg.startswith("-") and arg != "-" and any(c in LINK_PRESERVING_CP_FLAGS for c in arg[1:]):
            return True
    return False


def tar_extracts(rest):
    for arg in rest[1:]:
        if arg in ("--extract", "--get", "--list-extract"):
            return True
        if not arg.startswith("--") and (arg.startswith("-") or arg is rest[1]) and "x" in arg.lstrip("-").split("=")[0]:
            return True
    return False


def consume_flag_value(args, index, shorts, longs):
    arg = args[index]
    for name in longs:
        flag = "--" + name
        if arg == flag:
            if index + 1 < len(args):
                return args[index + 1], index + 2
            return "", index + 1
        prefix = flag + "="
        if arg.startswith(prefix):
            return arg[len(prefix):], index + 1
    if arg.startswith("--") or not arg.startswith("-") or arg == "-":
        return None, index
    body = arg[1:]
    pos = 0
    while pos < len(body):
        if body[pos] in shorts:
            attached = body[pos + 1:]
            if attached:
                return attached, index + 1
            if index + 1 < len(args):
                return args[index + 1], index + 2
            return "", index + 1
        pos += 1
    return None, index


def _positional_after_options(args):
    operands = []
    index = 0
    while index < len(args):
        arg = args[index]
        if arg == "--":
            operands.extend(args[index + 1:])
            break
        if arg.startswith("-") and arg != "-":
            index += 1
            continue
        operands.append(arg)
        index += 1
    return operands


def _dest_tokens_from_link_operands(targets, destinations, dest_dir):
    if dest_dir is not None:
        return [dest_dir]
    if len(targets) == 1:
        return destinations[:1]
    if destinations:
        return [os.path.dirname(destinations[0]) or "."]
    return []


LAUNCHER_VALUE_OPTIONS = {"-arch", "-e", "-d"}


def strip_launchers(rest):
    """Peel launchers WRAPPERS does not model (`arch -arm64`, `unbuffer`, `!`, `coproc`)."""
    rest = list(rest)
    while rest:
        base = os.path.basename(rest[0].lstrip("({"))
        if base == "unbuffer":
            index = 1
            while index < len(rest) and rest[index].startswith("-") and rest[index] != "--":
                index += 1
            rest = rest[index:]
        elif base in ("!", "coproc"):
            rest = rest[1:]
        elif base == "arch":
            index = 1
            while index < len(rest) and rest[index].startswith("-"):
                option = rest[index]
                index += 2 if option in LAUNCHER_VALUE_OPTIONS else 1
            rest = rest[index:]
        else:
            break
    return rest


PLACEMENT_PROGRAMS = {
    "mv", "cp", "rsync", "tar", "bsdtar", "gtar", "unzip", "ditto", "pax", "cpio",
    "7z", "7za", "ln",
}


def peel_launchers(group):
    """Peel wrappers and launchers to a fixpoint, in any interleaving."""
    rest = strip_prefixes(group)
    while True:
        peeled = strip_prefixes(strip_launchers(rest))
        if peeled == rest:
            return rest
        rest = peeled


def placement_views(group):
    """Every command line a group may really run as a placement or link program.

    The first view is the fully peeled group. Each token naming a placement or
    link program adds a view that starts there, so a launcher no model knows
    cannot hide `mv`, `cp`, `tar` or `ln` behind itself.
    """
    tokens = without_redirections(list(group))
    views = [peel_launchers(tokens)]
    for index, token in enumerate(tokens):
        if os.path.basename(token.lstrip("({")) in PLACEMENT_PROGRAMS:
            views.append(peel_launchers(tokens[index:]))
    return views


def tar_archive_operand(args):
    """The archive a tar extraction reads (never a destination)."""
    index = 0
    while index < len(args):
        value, nxt = consume_flag_value(args, index, "f", ("file",))
        if value is not None:
            return value
        index += 1
    if args and not args[0].startswith("-"):
        takers = [char for char in args[0] if char in "bCfLTX"]
        operands = [arg for arg in args[1:] if not arg.startswith("-")]
        if "f" in takers and takers.index("f") < len(operands):
            return operands[takers.index("f")]
    return None


def option_operands(args, value_shorts, value_longs):
    """Non-option operands, skipping the values of the named options."""
    operands, index = [], 0
    while index < len(args):
        arg = args[index]
        if arg == "--":
            operands.extend(args[index + 1:])
            break
        value, nxt = consume_flag_value(args, index, value_shorts, value_longs)
        if value is not None:
            index = nxt
        elif arg.startswith("-") and arg != "-":
            index += 1
        else:
            operands.append(arg)
            index += 1
    return operands


def belt_tokens(args, operands=True, skip=()):
    """Every operand, `--opt=value` value and attached short-option value.

    Extraction and rsync spellings are too varied to model completely, so a
    destination check also looks at everything that could name one. Pass
    operands=False once the destination is known to be an explicit option
    value or the last operand, and skip to drop source operands (an archive).
    """
    found = []
    skip = list(skip)
    for arg in args:
        if not arg or arg == "-" or "$" in arg:
            continue
        if arg.startswith("--"):
            if "=" in arg:
                found.append(arg.split("=", 1)[1])
        elif arg.startswith("-"):
            tail = arg[2:]
            if tail.startswith(("/", "~", ".")):
                found.append(tail)
        elif not operands:
            continue
        elif arg in skip:
            skip.remove(arg)
        else:
            found.append(arg)
    return found


def parse_placement(rest):
    """Normalised sources/destinations for a move, link-preserving copy or extraction.

    Each guard resolves the returned tokens with its own path policy.
    uses_cwd is True when an extractor writes into the tracked cwd because
    no explicit destination flag was given.
    """
    rest = peel_launchers(rest)
    if not rest:
        return None
    program = os.path.basename(rest[0])
    args = rest[1:]
    if program in ("mv", "cp"):
        if program == "cp" and not cp_preserves_links(rest):
            return None
        targets, destinations, dest_dir = parse_link_operands(rest)
        return {
            "kind": program,
            "sources": targets,
            "dest_tokens": _dest_tokens_from_link_operands(targets, destinations, dest_dir),
            "uses_cwd": False,
        }
    if program in ("tar", "bsdtar", "gtar"):
        if not tar_extracts(rest):
            return None
        dests, index = [], 0
        while index < len(args):
            value, nxt = consume_flag_value(args, index, "C", ("directory",))
            if value is not None:
                dests.append(value)
                index = nxt
                continue
            index += 1
        archive = tar_archive_operand(args)
        skip = [archive] if archive else []
        return {"kind": "extract", "sources": [], "dest_tokens": dests + belt_tokens(args, skip=skip), "uses_cwd": not dests}
    if program == "unzip":
        for arg in args:
            if arg in ("-l", "-t", "-v", "-z", "-Z"):
                return None
            if arg.startswith("-") and not arg.startswith("--") and not arg.startswith("-d"):
                if any(c in arg[1:] for c in "ltvzZ"):
                    return None
        dests, index = [], 0
        while index < len(args):
            value, nxt = consume_flag_value(args, index, "d", ("exdir",))
            if value is not None:
                dests.append(value)
                index = nxt
                continue
            index += 1
        # Operands are the archive and member patterns, never destinations.
        return {"kind": "extract", "sources": [], "dest_tokens": dests + belt_tokens(args, operands=False), "uses_cwd": not dests}
    if program in ("7z", "7za"):
        command = next((arg for arg in args if not arg.startswith("-")), "")
        if command not in ("x", "e"):
            return None
        dests, index = [], 0
        while index < len(args):
            value, nxt = consume_flag_value(args, index, "o", ("output",))
            if value is not None:
                dests.append(value)
                index = nxt
                continue
            index += 1
        return {"kind": "extract", "sources": [], "dest_tokens": dests + belt_tokens(args), "uses_cwd": not dests}
    if program == "ditto":
        operands = _positional_after_options(args)
        if len(operands) >= 2:
            return {"kind": "extract", "sources": operands[:-1], "dest_tokens": operands[-1:] + belt_tokens(args, operands=False), "uses_cwd": False}
        return {"kind": "extract", "sources": operands, "dest_tokens": [], "uses_cwd": True}
    if program == "rsync":
        operands = _positional_after_options(args)
        if not operands:
            return {"kind": "rsync", "sources": [], "dest_tokens": [], "uses_cwd": True}
        return {"kind": "rsync", "sources": operands[:1], "dest_tokens": operands[1:] + belt_tokens(args, operands=False), "uses_cwd": False}
    if program in ("cpio", "pax"):
        dests, index = [], 0
        while index < len(args):
            value, nxt = consume_flag_value(args, index, "D", ("directory",))
            if value is not None:
                dests.append(value)
                index = nxt
                continue
            index += 1
        shorts = "".join(arg[1:] for arg in args if arg.startswith("-") and not arg.startswith("--"))
        pass_through = "--pass-through" in args or (program == "cpio" and "p" in shorts)
        copies = program == "pax" and "r" in shorts and "w" in shorts
        extracts = pass_through or copies or any(
            arg in ("-i", "-r", "--extract") or (
                arg.startswith("-") and not arg.startswith("--") and ("i" in arg[1:] or "r" in arg[1:]))
            for arg in args)
        if program == "pax" and not extracts:
            return None
        operands = _positional_after_options(args)
        if (pass_through or copies) and operands:
            dests.append(operands[-1])
        return {"kind": "extract", "sources": [], "dest_tokens": dests + belt_tokens(args), "uses_cwd": not dests}
    return None
"#
    };
}

pub const PLACEMENT_COMMANDS_PY: &str = crate::render_placement_commands!();

/// Nested shell body extraction shared by the adapter and the data-dir guard.
///
/// `shell_nested_bodies` returns the command strings a group executes (`-c`
/// bodies, `find -exec` argv) and a reason when the group runs shell text it
/// cannot see (stdin, a script file, `env -S`, `eval`, ...). The adapter turns
/// a reason into a denial. The data-dir guard ignores it: `bash script.sh` is
/// ordinary worker activity there, and a script's content is not visible to
/// either guard. Must be rendered after [`render_command_tokenizer!`].
#[macro_export]
macro_rules! render_nested_shell_bodies {
    () => {
        r#"
SHELL_PROGRAMS = ("sh", "bash", "zsh", "dash", "ksh")
NOEXEC_SHELL_PROGRAMS = ("sh", "bash", "zsh")
NOEXEC_STDIN_PATH_RE = re.compile(r"^/(?:private/)?dev/(?:stdin|fd(?:/|$))|^/proc/[^/]+/fd(?:/|$)")
UNINSPECTABLE_CONTROL_WORDS = {
    "if", "then", "elif", "else", "fi", "while", "until", "do", "done", "for",
    "case", "esac", "{", "}", "!", "eval", "source", ".", "trap", "alias",
    "compgen", "coproc", "mapfile", "readarray",
}


def _command_option_body(tokens, index):
    token = tokens[index]
    if token in ("-c", "--command"):
        return (tokens[index + 1] if index + 1 < len(tokens) else None), 2
    if token.startswith("--command="):
        return token.split("=", 1)[1], 1
    if token.startswith("-") and not token.startswith("--") and "c" in token[1:]:
        attached = token[token.index("c") + 1:]
        if attached:
            return attached, 1
        return (tokens[index + 1] if index + 1 < len(tokens) else None), 2
    return None, 1


def _has_noexec_disqualifying_redirect(group):
    literal_list = getattr(group, "literal_chars", None) or []
    for index, token in enumerate(group):
        lit = literal_list[index] if index < len(literal_list) else []
        def is_unquoted(pos):
            return pos >= len(lit) or lit[pos] is False
        match = re.match(r"^(?:[0-9]+|&)?(>\||>>?|<>|<<-?|<<<|<&|<)(.*)$", token)
        if not match:
            continue
        op_start = match.start(1)
        if not is_unquoted(op_start):
            continue
        op, attached = match.group(1), match.group(2)
        if "<" in op:
            return True
        # Process substitution `>(...)` splits before `(` leaving a bare
        # trailing output-redirect token with no target in this group.
        if attached == "" and index == len(group) - 1:
            return True
    return False


def _check_noexec_shell(group, rest, base):
    # Return None if this call is not a -n/noexec syntax check (let existing
    # -c / script-execution handling run). Return (True, None) when it is a
    # strict no-execute syntax check over literal file paths, or (False, msg)
    # when -n is present with anything that could execute code or read stdin.
    saw_noexec = False
    saw_c = False
    bad_opt = None
    index = 1
    while index < len(rest):
        token = rest[index]
        if token == "--":
            index += 1
            break
        if token == "-" or (not token.startswith("-") and not token.startswith("+")):
            break
        width = noexec_option_width(base, rest, index)
        if width:
            saw_noexec = True
            index += width
            continue
        if not token.startswith("--") and token.startswith("-"):
            if "n" in token[1:]:
                saw_noexec = True
            if "c" in token[1:]:
                saw_c = True
                break
        elif token == "--command" or token.startswith("--command="):
            saw_c = True
            break
        if bad_opt is None:
            bad_opt = token
        index += 2 if token in ("--rcfile", "--init-file", "-o", "-O") else 1
    if not saw_noexec:
        return None
    if saw_c:
        return False, (
            "syntax check (-n) cannot be combined with -c/--command; "
            "pass literal script file paths after -n (use -- before a file starting with '-'), or drop -n"
        )
    if bad_opt is not None:
        return False, (
            "syntax check (-n) only accepts -n (or -o noexec / zsh --noexec) with literal script file paths; "
            "remove extra option %r (options like +n can execute the script)" % (bad_opt,)
        )
    if getattr(group, "pipe_sources", None):
        return False, (
            "syntax check (-n) cannot accept piped stdin; pass literal script file paths directly after -n"
        )
    if _has_noexec_disqualifying_redirect(group):
        return False, (
            "syntax check (-n) cannot use stdin redirection, heredocs, or process substitution; "
            "pass literal script file paths directly after -n"
        )
    operands = rest[index:]
    if not operands:
        return False, (
            "syntax check (-n) requires literal script file paths (stdin cannot be inspected); "
            "pass the file path(s) after -n"
        )
    rest_indices = strip_prefix_indices(group)
    literal_list = getattr(group, "literal_chars", None)
    for offset, operand in enumerate(operands):
        if not operand or operand == "-" or NOEXEC_STDIN_PATH_RE.match(operand):
            return False, (
                "syntax check (-n) requires literal script file paths (no stdin or fd streams); "
                "pass explicit file path(s) after -n"
            )
        arg_pos = index + offset
        orig_idx = rest_indices[arg_pos] if arg_pos < len(rest_indices) else None
        lit = literal_list[orig_idx] if literal_list is not None and orig_idx is not None and orig_idx < len(literal_list) else None
        if lit is not None and len(lit) == len(operand):
            for ch_idx, (ch, lflag) in enumerate(zip(operand, lit)):
                if lflag is not True and ch in ("$", chr(96)):
                    return False, (
                        "syntax check (-n) requires literal script file paths; "
                        "replace variables or substitutions with explicit paths"
                    )
                if lflag is False and (ch in ("*", "?", "[", "{") or (ch_idx == 0 and ch == "~")):
                    return False, (
                        "syntax check (-n) requires literal script file paths; "
                        "replace globs, brace expansions, or tilde with explicit paths"
                    )
        else:
            if any(ch in operand for ch in ("$", chr(96), "*", "?", "[", "{")) or operand.startswith("~"):
                return False, (
                    "syntax check (-n) requires literal script file paths; "
                    "replace variables, globs, brace expansions, or tilde with explicit paths"
                )
    return True, None


def wrapper_command_strings(group):
    # `flock -c CMD lk`, `flock lk -c CMD`, `script -c CMD f` and `su -c CMD`
    # run CMD through a shell; the string sits in a wrapper option value, not
    # in the program.
    tokens = without_redirections(list(group))
    end = min(strip_prefix_offset(tokens), len(tokens))
    bodies, current = [], ""
    for index in range(end):
        token = tokens[index]
        base = wrapper_basename(token)
        if base in WRAPPERS:
            current = base
            continue
        if current not in ("flock", "script", "su") or not token.startswith("-"):
            continue
        body, _ = _command_option_body(tokens, index)
        if body is not None:
            bodies.append(body)
    # flock's documented `flock FILE -c CMD` leaves -c after the positional
    # the prefix scan consumed, so keep reading the trailing options.
    index = end
    while current in ("flock", "script", "su") and index < len(tokens):
        if not tokens[index].startswith("-") or tokens[index] == "--":
            break
        body, width = _command_option_body(tokens, index)
        if body is not None:
            bodies.append(body)
        index += width
    return bodies


def shell_nested_bodies(group):
    bodies, reason = _shell_nested_bodies_base(group)
    return bodies + wrapper_command_strings(group), reason


def _shell_nested_bodies_base(group):
    normalized = without_redirections(group)
    for index, token in enumerate(normalized):
        if os.path.basename(token) == "env" and any(
                option.startswith("--split-string") or
                (option.startswith("-") and not option.startswith("--") and "S" in option)
                for option in normalized[index + 1:]):
            return [], "env split-string execution cannot be inspected; pass the command directly without env -S"
    rest = strip_prefixes(group)
    if rest and os.path.basename(rest[0]) in ("jobs", "shopt"):
        return [], "shell execution and option builtins cannot be inspected; run the commands directly"
    if rest and any(c in rest[0] for c in "<>"):
        return [], "unsupported redirection attached to an executable; separate the redirection with spaces"
    base = os.path.basename(rest[0]) if rest else ""
    if base in UNINSPECTABLE_CONTROL_WORDS:
        if base in ("for", "do", "done"):
            return [], (
                "unsupported shell control or dynamic execution: use a single-level "
                "for NAME in word1 word2; do ...; done with literal words, or run the commands separately"
            )
        return [], (
            "unsupported shell control or dynamic execution: run the commands directly "
            "or as a && / ; sequence instead of shell control flow or dynamic builtins"
        )
    if base in SHELL_PROGRAMS:
        # A refused syntax check still yields any -c body: `-n` is ignored by
        # interactive shells, and some guards inspect bodies but not reasons.
        noexec_reason = None
        if base in NOEXEC_SHELL_PROGRAMS and not feature_flag_disabled("shell_noexec_and_literal_for"):
            noexec = _check_noexec_shell(group, rest, base)
            if noexec is not None:
                allowed, noexec_reason = noexec
                if allowed:
                    return [], None
        index = 1
        while index < len(rest):
            token = rest[index]
            if token == "--" or not token.startswith("-") or token == "-":
                break
            # Shell option clusters retain the next-argument command body.
            # Only a suffix containing non-option characters is an attached body.
            if not token.startswith("--") and "c" in token[1:]:
                suffix = token[token.index("c") + 1:]
                if all(flag in "abefhiklmnoptuvxBCEHPTs" for flag in suffix):
                    body = rest[index + 1] if index + 1 < len(rest) else None
                else:
                    body, _ = _command_option_body(rest, index)
            else:
                body, _ = _command_option_body(rest, index)
            if body is not None:
                return [body], noexec_reason
            # These options consume a value rather than a script operand.
            index += 2 if token in ("--rcfile", "--init-file", "-o", "-O") else 1
        return [], noexec_reason or (
            "shell stdin or script execution cannot be inspected; "
            "use bash -n <file> / sh -n <file> / zsh -n <file> for a syntax check, or run the commands directly"
        )
    if base == "find":
        bodies = []
        for index, arg in enumerate(rest):
            if arg in ("-exec", "-execdir", "-ok", "-okdir"):
                end = next((i for i in range(index + 1, len(rest)) if rest[i] in (";", "+")), len(rest))
                bodies.append(shlex.join(rest[index + 1:end]))
        return bodies, None
    return [], None
"#
    };
}

pub const NESTED_SHELL_BODIES_PY: &str = crate::render_nested_shell_bodies!();

/// Shell tokenizer shared by driver guards that inspect `Bash` commands.
///
/// This matches the lexer used by the shared Claude guards, including
/// heredoc metadata, logical-line grouping, shell boundaries, and
/// launcher-prefix removal.
#[macro_export]
macro_rules! render_command_tokenizer {
    ($before:expr, $after:expr) => { concat!($before, r#"
DELIMS = {'&&', '||', ';', '|', '&'}
WRAPPERS = {'env', 'command', 'builtin', 'exec', 'nohup', 'stdbuf', 'setsid', 'caffeinate', 'sudo', 'time', 'xargs', 'nice', 'ionice', 'chronic', 'timeout', 'doas', 'flock', 'chrt', 'taskset', 'script', 'watch', 'su', 'busybox', 'noglob', 'nocorrect', '-'}
ASSIGNMENT_RE = re.compile(r'^[A-Za-z_][A-Za-z0-9_]*=')

SHLEX_WS = ' \t\r\n'

def skip_arithmetic(line, index):
    # Double-paren and dollar-bracket arithmetic hold shifts, not redirections. Returns the index after the construct, or None if unclosed.
    if line.startswith(chr(36) + '[', index):
        depth, end = 1, index + 2
        opener, closer = '[', ']'
    else:
        depth, end = 2, index + 2
        opener, closer = '(', ')'
    while end < len(line) and depth:
        if line[end] == opener:
            depth += 1
        elif line[end] == closer:
            depth -= 1
        end += 1
    return None if depth else end


ANSI = 'ansi'


def is_ansi_open(text, index, quote):
    return quote is None and text.startswith(chr(36) + chr(39), index)


def heredoc_word(rest):
    # Read the whole delimiter word, applying bash quote removal. Any quote or
    # backslash anywhere in it makes the body non-expanding. False means the
    # syntax cannot be parsed safely.
    word, quoted, index = [], False, 0
    while index < len(rest):
        char = rest[index]
        if char in SHLEX_WS or char in ';&|()<>':
            break
        if char == chr(92):
            if index + 1 >= len(rest):
                return False
            word.append(rest[index + 1])
            quoted, index = True, index + 2
            continue
        if char == '$' and rest[index + 1:index + 2] in (chr(39), chr(34)):
            return False
        if char in (chr(39), chr(34)):
            quoted = True
            index += 1
            while index < len(rest) and rest[index] != char:
                if char == chr(34) and rest[index] == chr(92) and rest[index + 1:index + 2] in ('$', chr(96), chr(34), chr(92)):
                    index += 1
                word.append(rest[index])
                index += 1
            if index >= len(rest):
                return False
            index += 1
            continue
        word.append(char)
        index += 1
    return (''.join(word), quoted, index) if word else False


def heredoc_ops(line):
    # Every unquoted, non-arithmetic << heredoc as (offset, word, quoted), or
    # False when the syntax cannot be parsed safely.
    found = []
    quote, escaped, index = None, False, 0
    while index < len(line):
        char = line[index]
        if escaped:
            escaped, index = False, index + 1
            continue
        if quote == ANSI:
            if char == chr(92):
                escaped, index = True, index + 1
                continue
            if char == chr(39):
                quote = None
            index += 1
            continue
        if quote != chr(39) and char == chr(92):
            escaped, index = True, index + 1
            continue
        if quote:
            if char == quote:
                quote = None
            index += 1
            continue
        if is_ansi_open(line, index, quote):
            quote = ANSI
            index += 2
            continue
        if char in (chr(39), chr(34)):
            quote = char
            index += 1
            continue
        if line.startswith(chr(36) + '[', index) or line.startswith('((', index):
            index = skip_arithmetic(line, index)
            if index is None:
                return False
            continue
        if char == '<' and index + 1 < len(line) and line[index + 1] == '<':
            rest = line[index + 2:]
            if rest.startswith('<'):
                index += 3
                continue
            if rest.startswith('-'):
                rest = rest[1:]
            rest = rest.lstrip(SHLEX_WS)
            parsed = heredoc_word(rest)
            if parsed is False:
                return False
            found.append((index, parsed[0], parsed[1]))
            index += 2
            continue
        index += 1
    return found



class CommandGroup(list):
    def __init__(self, tokens, body='', boundary=None, error=None, literal_chars=None, quote_segments=None):
        super().__init__(tokens)
        self.body = body
        self.body_span = None
        self.literal_chars = literal_chars or [[] for _ in tokens]
        # Parallel to literal_chars: integer ids of the quote/escape run each
        # character came from. None means provenance did not match shlex, so
        # unbraced expansions cannot be verified.
        self.quote_segments = quote_segments
        self.expanding_body = False
        self.boundary = boundary
        # True when the boundary token was quoted or escaped in the source.
        self.quoted_boundary = False
        self.error = error
        self.pipe_sources = []


def split_punct_word(word, mask, segs):
    if word and all(c in '();&|' for c in word):
        parts, masks, part_segs, offset = [], [], [], 0
        for part in re.findall(r'[()]|[;&|]+', word):
            parts.append(part)
            masks.append(mask[offset:offset + len(part)])
            part_segs.append(segs[offset:offset + len(part)])
            offset += len(part)
        return parts, masks, part_segs
    return [word], [mask], [segs]


def quote_provenance(text, tokens, spans=None):
    # Mirror shlex boundaries while retaining each literal character and the
    # quote/escape run it came from. Adjacent quoted strings concatenate into
    # one shlex word ("$A""B" -> $AB) but must not share a segment id.
    words, masks, segs, word, mask, segm = [], [], [], [], [], []
    quote, index, active, segment = None, 0, False, 0
    word_start = 0
    def new_segment():
        nonlocal segment
        segment += 1
    def finish():
        nonlocal word, mask, segm, active
        if active:
            parts, part_masks, part_segs = split_punct_word(''.join(word), mask, segm)
            if spans is not None:
                spans.extend([(word_start, index)] * len(parts))
            words.extend(parts)
            masks.extend(part_masks)
            segs.extend(part_segs)
        word, mask, segm, active = [], [], [], False
    while index < len(text):
        char = text[index]
        if not active and char not in SHLEX_WS:
            word_start = index
        if quote == ANSI:
            if char == chr(92) and index + 1 < len(text):
                word.append(text[index + 1])
                mask.append(True)
                segm.append(segment)
                active = True
                index += 2
                continue
            if char == chr(39):
                quote = None
                new_segment()
                index += 1
                continue
            word.append(char)
            mask.append(True)
            segm.append(segment)
            active = True
            index += 1
            continue
        if quote != chr(39) and char == chr(92) and index + 1 < len(text):
            following = text[index + 1]
            if quote != chr(34) or following in (chr(34), chr(92)):
                new_segment()
                word.append(following)
                mask.append(True)
                segm.append(segment)
                new_segment()
                active = True
                index += 2
                continue
        if char == quote:
            quote = None
            new_segment()
        elif is_ansi_open(text, index, quote):
            # The $ of $'...' is not an expansion. Keep it as its own run so
            # it cannot join the ANSI body into a trusted name.
            new_segment()
            word.append(char)
            mask.append(False)
            segm.append(segment)
            new_segment()
            quote = ANSI
            active = True
            index += 2
            continue
        elif quote is None and char in (chr(39), chr(34)):
            quote = char
            new_segment()
            active = True
        elif quote is None and char in SHLEX_WS:
            finish()
        elif quote is None and char in ';&|()':
            finish()
            end = index + 1
            while end < len(text) and text[end] in ';&|()':
                end += 1
            for part in re.findall(r'[()]|[;&|]+', text[index:end]):
                words.append(part)
                if spans is not None:
                    spans.append((index, index + len(part)))
                    index += len(part)
                masks.append([False] * len(part))
                segs.append([segment] * len(part))
            index = end
            continue
        else:
            word.append(char)
            if quote == chr(39) or char == chr(2):
                mask.append(True)
            elif quote == chr(34):
                mask.append('d')
            else:
                mask.append(False)
            segm.append(segment)
            active = True
        index += 1
    finish()
    restored = []
    for position, word in enumerate(words):
        for marker, value in [('__GUARD_FD_AMP__', '&'), ('__GUARD_REDIRECT_PIPE__', '|'), (chr(2), '$')]:
            while marker in word:
                start = word.index(marker)
                masks[position][start:start + len(marker)] = [masks[position][start]]
                segs[position][start:start + len(marker)] = [segs[position][start]]
                word = word[:start] + value + word[start + len(marker):]
        restored.append(word)
    if restored != tokens:
        return [[False] * len(token) for token in tokens], None
    return masks, segs


def open_quote(text):
    # The quote left open after lexing text, mirroring shlex posix quoting.
    quote, index = None, 0
    while index < len(text):
        char = text[index]
        if quote == ANSI:
            if char == chr(92):
                index += 2
                continue
            if char == chr(39):
                quote = None
            index += 1
            continue
        if quote != chr(39) and char == chr(92):
            index += 2
            continue
        if quote:
            if char == quote:
                quote = None
        elif is_ansi_open(text, index, quote):
            quote = ANSI
            index += 2
            continue
        elif char in (chr(39), chr(34)):
            quote = char
        index += 1
    return quote


def ansi_escapes_quote(text):
    # True when an unquoted $'...' string holds an escaped quote. Bash pairs
    # that quote inside the string while shlex closes the string there, so the
    # words shlex reports are not the words bash runs.
    quote, index = None, 0
    while index < len(text):
        char = text[index]
        if quote == ANSI:
            if char == chr(92):
                if text[index + 1:index + 2] == chr(39):
                    return True
                index += 2
                continue
            if char == chr(39):
                quote = None
            index += 1
            continue
        if quote != chr(39) and char == chr(92):
            index += 2
            continue
        if quote:
            if char == quote:
                quote = None
        elif is_ansi_open(text, index, quote):
            quote = ANSI
            index += 2
            continue
        elif char in (chr(39), chr(34)):
            quote = char
        index += 1
    return False


def odd_trailing_backslashes(text):
    return (len(text) - len(text.rstrip(chr(92)))) % 2 == 1


def strip_line_continuations(text):
    # Remove backslash-newline only where the shell does: not inside comments,
    # single quotes or non-expanding heredoc bodies.
    lines = text.split(chr(10))
    out, current, pending, carry = [], '', '', ''
    heredoc_end, expanding = None, False
    heredocs = []
    word = WordStart()
    for number, line in enumerate(lines):
        last = number == len(lines) - 1
        if heredoc_end is not None:
            joined = carry + line
            if expanding and not last and odd_trailing_backslashes(joined):
                carry = joined[:-1]
                continue
            carry = ''
            out.append(joined)
            if joined.lstrip(chr(9)) == heredoc_end:
                if heredocs:
                    heredoc_end, quoted = heredocs.pop(0)
                    expanding = not quoted
                else:
                    heredoc_end = None
            continue
        # Replay pending text from its original state, not its scanned state.
        next_word = WordStart(word)
        shaped = shell_text(pending + line + chr(10), next_word)
        body = shaped[:-1]
        if not last and odd_trailing_backslashes(body) and open_quote(body[:-1]) != chr(39):
            pending = body[:-1]
            current += line[:-1]
            continue
        out.append(current + line)
        current = ''
        if open_quote(shaped):
            pending = shaped
            continue
        pending = ''
        word = next_word
        ops = heredoc_ops(shaped)
        if ops:
            heredocs = [op[1:] for op in ops]
            heredoc_end, quoted = heredocs.pop(0)
            expanding = not quoted
    return chr(10).join(out + ([current] if current else []))


class WordStart:
    # Whether a hash at the current position starts a comment: only when the
    # previous character was an unquoted, unescaped blank or metacharacter.
    # A `)` closes a plain subshell or a case pattern unless it matches a
    # process substitution or similar, where the word carries on. Track this
    # across lines: quotes and backslashes in comments must never hide commands.
    def __init__(self, other=None):
        self.at_start = other.at_start if other else True
        self.parens = list(other.parens) if other else []
        self.previous = other.previous if other else ''

    def feed(self, char, literal=False):
        if literal:
            self.at_start = False
        elif char == '(':
            self.parens.append(not (self.previous and self.previous in '<>$@*+?!='))
            self.at_start = True
        elif char == ')':
            self.at_start = self.parens.pop() if self.parens else True
        else:
            self.at_start = char in ' \t\n;&|<>'
        self.previous = '' if literal else char


def noexec_option_width(program, arguments, index):
    # How many arguments the strict no-execute option at `index` consumes, or 0
    # when it is not one. Both the syntax-check guards use this set.
    token = arguments[index]
    if token == '-n' or (program == 'zsh' and token == '--noexec'):
        return 1
    if token == '-o' and arguments[index + 1:index + 2] == ['noexec']:
        return 2
    return 0


def shell_text(text, word=None):
    # Comments cannot open quotes. Protect fd redirections from punctuation
    # splitting, while preserving quoted data exactly.
    out, quote, escaped, comment, index = [], None, False, False, 0
    if word is None:
        word = WordStart()
    while index < len(text):
        char = text[index]
        if comment:
            if char == chr(10):
                comment = False
                out.append(char)
                word.feed(char)
            index += 1
            continue
        if escaped:
            # shlex preserves these escapes inside double quotes, while the
            # shell consumes them before executing an extracted -c body.
            if quote == chr(34) and char in (chr(36), chr(96)):
                out.pop()
                if char == chr(36):
                    char = chr(2)
            out.append(char)
            word.feed(char, True)
            escaped = False
            index += 1
            continue
        if char == chr(92) and quote != chr(39):
            escaped = True
        elif quote == ANSI:
            if char == chr(39):
                quote = None
        elif quote:
            if char == quote:
                quote = None
        elif is_ansi_open(text, index, quote):
            quote = ANSI
            out.append(char)
            out.append(text[index + 1])
            index += 2
            continue
        elif char in (chr(39), chr(34)):
            quote = char
        elif char == '#' and word.at_start:
            comment = True
            index += 1
            continue
        word.feed(char, quote is not None or char in (chr(92), chr(34), chr(39)))
        if quote is None and char == '&':
            before = text[index - 1:index]
            after = text[index + 1:index + 2]
            if before in ('>', '<') or after == '>':
                char = '__GUARD_FD_AMP__'
            elif before == '|':
                index += 1
                continue
        elif quote is None and char == '|' and text[index - 1:index] == '>':
            char = '__GUARD_REDIRECT_PIPE__'
        out.append(char)
        index += 1
    return ''.join(out)



def command_records(command, stripped=False):
    groups = []
    pending = ''
    word_state = WordStart()
    receiver = None
    heredoc_end = None
    heredocs = []
    if not stripped:
        command = strip_line_continuations(command)
    offset = 0
    for line in command.split(chr(10)):
        line_start = offset
        offset += len(line) + 1
        if heredoc_end is not None:
            if line.lstrip(chr(9)) == heredoc_end:
                if heredocs:
                    receiver, heredoc_end, quoted = heredocs.pop(0)
                    receiver.expanding_body = not quoted
                else:
                    heredoc_end = None
            else:
                receiver.body += line + chr(10)
                start = receiver.body_span[0] if receiver.body_span else line_start
                receiver.body_span = (start, min(offset, len(command)))
            continue
        next_word = WordStart(word_state)
        pending = shell_text(pending + line + chr(10), next_word)
        if ansi_escapes_quote(pending):
            groups.append(CommandGroup([], error='incomplete shell syntax'))
            pending = ''
            word_state = next_word
            continue
        try:
            lexer = shlex.shlex(pending, posix=True, punctuation_chars=';&|()')
            lexer.whitespace_split = True
            lexer.commenters = ''
            tokens = [token.replace('__GUARD_FD_AMP__', '&').replace('__GUARD_REDIRECT_PIPE__', '|').replace(chr(2), '$') for token in lexer]
        except ValueError:
            # A quote can span physical lines. If our tracker says every quote
            # is closed, shlex failed on a construct it does not model (ANSI-C
            # escaped quotes). Keep later lines visible instead of swallowing
            # them as continuation of an opener shlex invented.
            if open_quote(pending):
                continue
            groups.append(CommandGroup([], error='incomplete shell syntax'))
            pending = ''
            word_state = next_word
            continue
        logical_line = pending
        pending = ''
        word_state = next_word
        line_group_start = len(groups)
        current = []
        tokens = [part for token in tokens for part in (re.findall(r'[()]|[;&|]+', token) if token and all(c in '();&|' for c in token) else [token])]
        spans = []
        try:
            literal, segments = quote_provenance(logical_line, tokens, spans)
        except Exception:
            literal = [[False] * len(token) for token in tokens]
            segments = None
        if literal is None or len(literal) != len(tokens):
            literal = [[False] * len(token) for token in tokens]
            segments = None
        elif segments is not None and len(segments) != len(tokens):
            segments = None
        if segments is None:
            spans = []
        current_literal = []
        current_segments = [] if segments is not None else None
        token_owners = {}
        for index, token in enumerate(tokens):
            if token in DELIMS or token in ('(', ')') or (token in ('{', '}') and not current and not any(literal[index])):
                if current:
                    groups.append(CommandGroup(current, literal_chars=current_literal, quote_segments=current_segments))
                current = []
                current_literal = []
                current_segments = [] if segments is not None else None
                groups.append(CommandGroup([], boundary=token))
                groups[-1].quoted_boundary = any(literal[index])
            else:
                token_owners[index] = len(groups)
                current.append(token)
                current_literal.append(literal[index])
                if current_segments is not None:
                    current_segments.append(segments[index])
        if current:
            groups.append(CommandGroup(current, literal_chars=current_literal, quote_segments=current_segments))
        ops = heredoc_ops(logical_line)
        if ops is False:
            groups.append(CommandGroup([], error='incomplete shell syntax'))
        elif ops:
            owners = [g for g in groups[line_group_start:] if g] or [g for g in groups if g]
            if not owners:
                owners = [CommandGroup([])]
            for source_offset, word, quoted in ops:
                owner = None
                for i, (start, end) in enumerate(spans):
                    if start <= source_offset < end and i in token_owners:
                        owner = groups[token_owners[i]]
                        break
                if owner is None:
                    groups.append(CommandGroup([], error='cannot locate heredoc owner'))
                    owner = owners[-1]
                heredocs.append((owner, word, quoted))
            if heredocs:
                receiver, heredoc_end, quoted = heredocs.pop(0)
                receiver.expanding_body = not quoted
        if tokens and tokens[-1] not in ('&&', '||', '|'):
            groups.append(CommandGroup([], boundary=';'))
    if pending or heredoc_end:
        groups.append(CommandGroup([], error='incomplete shell syntax'))
    attach_pipe_sources(groups)
    return groups


def command_groups(command):
    records = command_records(command)
    if any(group.error for group in records):
        # Keep every physical command visible to denylists after a lex error.
        return [part.split() for line in shell_text(command).splitlines()
                for part in re.split(r'[;&|()]', line) if part.split()]
    return [group for group in records if group]

def without_redirection_indices(group):
    result = []
    index = 0
    while index < len(group):
        token = group[index]
        redirect = re.match(r'^(?:[0-9]+|&)?(?:>\||>>?|<>|<<-?|<)(.*)$', token)
        if redirect:
            attached = redirect.group(1)
            if attached in ('', '&'):
                index += 1
            elif attached.startswith('<'):
                if attached == '<':
                    index += 1
        else:
            result.append(index)
        index += 1
    return result

def without_redirections(group):
    return [group[i] for i in without_redirection_indices(group)]

WRAPPER_VALUE_OPTIONS = {
    'env': {'-u', '--unset', '-C', '--chdir', '-a', '--argv0'},
    'sudo': {'-u', '--user', '-g', '--group', '-h', '--host', '-p', '--prompt',
             '-C', '-T', '-R', '-D', '-r', '-t', '-U', '--chdir', '--chroot',
             '--role', '--type', '--other-user', '--close-from', '--command-timeout'},
    'exec': {'-a'},
    'nice': {'-n', '--adjustment'},
    'ionice': {'-c', '--class', '-n', '--classdata', '-p', '--pid', '-P', '-u', '--pgid', '--uid'},
    'stdbuf': {'-i', '-o', '-e', '--input', '--output', '--error'},
    'timeout': {'-k', '--kill-after', '-s', '--signal'},
    'xargs': {'-n', '-L', '-P', '-I', '-J', '-d', '-s', '-E', '--max-args', '--max-lines',
              '--max-procs', '--replace', '--delimiter'},
    'caffeinate': {'-t', '-w'},
    'doas': {'-u', '-C'},
    'flock': {'-w', '--timeout', '-E', '--conflict-exit-code', '-c', '--command'},
    'chrt': {'-T', '-P', '-D'},
    'taskset': {'-c', '--cpu-list'},
    'script': {'-t', '-F', '-c', '--command', '-I', '-O', '-B', '-T', '-E', '-m',
               '--log-in', '--log-out', '--log-io', '--log-timing', '--timing', '--output-limit'},
    'watch': {'-n', '--interval'},
    'su': {'-c', '--command', '-s', '--shell'},
}

WRAPPER_POSITIONAL = {'timeout': 1, 'flock': 1, 'chrt': 1, 'taskset': 1, 'script': 1}

def consume_wrapper(group, index, base):
    index += 1
    value_options = WRAPPER_VALUE_OPTIONS.get(base, set())
    positional = WRAPPER_POSITIONAL.get(base, 0)
    while index < len(group) and group[index].startswith('-'):
        option = group[index]
        index += 1
        if base == 'command' and option in ('-v', '-V'):
            return len(group)
        if option == '--':
            break
        if option in value_options and index < len(group):
            index += 1
        if base == 'taskset' and (option == '-c' or option.startswith('--cpu-list')):
            positional = 0
    return index + positional

def wrapper_basename(token):
    return os.path.basename(token[1:] if token.startswith('=') else token)

def strip_prefix_offset(group):
    index = 0
    while index < len(group):
        token = group[index]
        base = wrapper_basename(token)
        if ASSIGNMENT_RE.match(token):
            index += 1
        elif base in WRAPPERS:
            index = consume_wrapper(group, index, base)
        else:
            break
    return index

def expand_env_split_string(tokens):
    out, index = [], 0
    while index < len(tokens):
        token = tokens[index]
        out.append(token)
        index += 1
        if wrapper_basename(token) != 'env':
            continue
        while index < len(tokens) and tokens[index].startswith('-'):
            option = tokens[index]
            if option in ('-S', '--split-string') and index + 1 < len(tokens):
                out.extend(shlex.split(tokens[index + 1]))
                out.extend(tokens[index + 2:])
                return out
            if option.startswith('--split-string='):
                out.extend(shlex.split(option.split('=', 1)[1]))
                out.extend(tokens[index + 1:])
                return out
            if option.startswith('-S') and option != '-S':
                out.extend(shlex.split(option[2:]))
                out.extend(tokens[index + 1:])
                return out
            out.append(option)
            index += 1
            if option in WRAPPER_VALUE_OPTIONS.get('env', set()) and index < len(tokens):
                out.append(tokens[index])
                index += 1
            if option == '--':
                break
    return out

def strip_prefixes(group):
    stripped = expand_env_split_string(without_redirections(list(group)))
    return stripped[strip_prefix_offset(stripped):]

def wrapper_has_xargs(group):
    tokens = without_redirections(group)
    end = min(strip_prefix_offset(tokens), len(tokens))
    return any(wrapper_basename(tokens[i]) == 'xargs' for i in range(end))

def strip_prefix_indices(group):
    kept = without_redirection_indices(group)
    start = strip_prefix_offset([group[i] for i in kept])
    return kept[start:]

def write_redirection_targets(group):
    targets, index = [], 0
    while index < len(group):
        token = group[index]
        fd = 0
        while fd < len(token) and token[fd].isdigit():
            fd += 1
        rest = token[fd:]
        op = None
        for candidate in ('&>>', '&>', '>>', '>|', '>'):
            if rest.startswith(candidate):
                op = candidate
                break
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

def here_string_body(group):
    for index, token in enumerate(group):
        if token == '<<<' and index + 1 < len(group):
            return group[index + 1]
        if token.startswith('<<<') and len(token) > 3:
            return token[3:]
    return ''

class _PipeLevel:
    def __init__(self):
        self.all_cmds = []
        self.pipeline = []
        self.pending_pipe = False
        self.inherited = []

def attach_pipe_sources(records):
    stack = [_PipeLevel()]
    for group in records:
        group.pipe_sources = []
        level = stack[-1]
        boundary = group.boundary
        if boundary in ('(', '{'):
            inner = _PipeLevel()
            if level.pending_pipe:
                inner.inherited = list(level.pipeline)
                level.pending_pipe = False
            stack.append(inner)
            continue
        if boundary in (')', '}'):
            inner = stack.pop()
            if not stack:
                stack.append(_PipeLevel())
            outer = stack[-1]
            producers = inner.inherited + inner.all_cmds
            outer.all_cmds.extend(producers)
            if outer.pending_pipe:
                outer.pipeline.extend(producers)
            else:
                outer.pipeline = list(producers)
            continue
        if boundary in ('|', '|&'):
            level.pending_pipe = True
            continue
        if boundary:
            if boundary.strip():
                level.pipeline = []
                level.pending_pipe = False
            continue
        if not group:
            continue
        sources = list(level.inherited)
        if level.pending_pipe:
            sources.extend(level.pipeline)
            level.pipeline.append(group)
            level.pending_pipe = False
        else:
            level.pipeline = [group]
        group.pipe_sources = sources
        level.all_cmds.append(group)

def decode_ansi_c(text):
    simple = {'n': chr(10), 't': chr(9), 'r': chr(13), 'a': chr(7), 'b': chr(8), 'e': chr(27),
              'E': chr(27), 'f': chr(12), 'v': chr(11), chr(92): chr(92), chr(39): chr(39),
              chr(34): chr(34), '?': '?'}
    widths = {'x': 2, 'u': 4, 'U': 8}
    out, i = [], 0
    while i < len(text):
        c = text[i]
        if c != chr(92) or i + 1 >= len(text):
            out.append(c)
            i += 1
            continue
        d = text[i + 1]
        if d in simple:
            out.append(simple[d])
            i += 2
        elif d in widths:
            digits = re.match('[0-9a-fA-F]*', text[i + 2:i + 2 + widths[d]]).group()
            if digits:
                out.append(chr(int(digits, 16)))
            else:
                out.append(c + d)
            i += 2 + len(digits)
        elif d in '01234567':
            digits = re.match('[0-7]{1,3}', text[i + 1:]).group()
            out.append(chr(int(digits, 8) % 256))
            i += 1 + len(digits)
        else:
            out.append(c + d)
            i += 2
    return ''.join(out)

def is_arithmetic_inner(text):
    if not text.startswith('('):
        return False
    try:
        return extract_substitutions(text, start=1, stop=')', kind='probe')['end'] == len(text) - 1
    except ValueError:
        return False

def extract_substitutions(source, holders=None, scripts=None, ariths=None, start=0, stop=None, kind='command'):
    # Replace dollar-paren, backtick, and process-substitution scripts with
    # globally numbered placeholders so nested checks share one holder registry.
    if holders is None:
        holders = []
    if scripts is None:
        scripts = set()
    if ariths is None:
        ariths = []
    if kind == 'command' and start == 0 and stop is None:
        source = strip_line_continuations(source)
    quotes, subs_on, command = kind != 'literal', kind != 'probe', kind == 'command'
    n = len(source)
    out, subs, pending = [], [], []
    quote, depth, found = None, 0, False
    word_start, arith_until, i = True, 0, start
    blanks = ' ' + chr(9) + chr(10) + ';&|('
    while i < n:
        c = source[i]
        if c == chr(92) and quote != chr(39):
            if source[i + 1:i + 2] == chr(10):
                i += 2
                continue
            out.append(source[i:i + 2])
            i += 2
            word_start = False
            continue
        if command and quote is None and word_start and c == '#':
            end = source.find(chr(10), i)
            i = n if end < 0 else end
            continue
        if stop == chr(96) and c == chr(96):
            found = True
            break
        if stop == ')' and quote is None and c in '()':
            if c == '(':
                depth += 1
            elif depth == 0:
                found = True
                break
            else:
                depth -= 1
        if quotes and c in (chr(39), chr(34)) and quote in (None, c):
            quote = None if quote else c
            out.append(c)
            i += 1
            word_start = False
            continue
        if quotes and quote is None and c == chr(36) and source[i + 1:i + 2] == chr(34):
            i += 1
            word_start = False
            continue
        if quotes and quote is None and c == chr(36) and source[i + 1:i + 2] == chr(39):
            end = i + 2
            while end < n and source[end] != chr(39):
                end += 2 if source[end] == chr(92) else 1
            if end >= n:
                raise ValueError('unterminated ANSI-C quote')
            decoded = decode_ansi_c(source[i + 2:end]).replace(chr(39), chr(39) + chr(92) + chr(39) + chr(39))
            out.append(chr(39) + decoded + chr(39))
            i = end + 1
            word_start = False
            continue
        if subs_on and quote != chr(39) and (c == chr(96) or source.startswith(chr(36) + '(', i)
                or (quote is None and source.startswith('<(', i))):
            if c == chr(96):
                inner = extract_substitutions(source, holders, scripts, ariths, i + 1, chr(96))
                j = inner['end']
                text = source[i + 1:j]
                subs.append(text)
            else:
                s, arithmetic = i + 2, False
                if source.startswith('((', i + 1):
                    inner = extract_substitutions(source, holders, scripts, ariths, s, ')', 'probe')
                    j = inner['end']
                    text = source[s:j]
                    arithmetic = is_arithmetic_inner(text)
                if arithmetic:
                    nested = extract_substitutions(text, holders, scripts, ariths, 0, None, 'arith')
                    subs.extend(nested['subs'])
                    ariths.append(text)
                else:
                    inner = extract_substitutions(source, holders, scripts, ariths, s, ')')
                    j = inner['end']
                    text = source[s:j]
                    subs.append(text)
            if source.startswith('<(', i):
                scripts.add(len(holders))
            holders.append(text)
            out.append('__indirect_pid_' + str(len(holders) - 1) + '__')
            i = j + 1
            word_start = False
            continue
        if command and quote is None and word_start and i >= arith_until and source.startswith('((', i):
            try:
                inner = extract_substitutions(source, holders, scripts, ariths, i + 2, ')', 'probe')
                j = inner['end']
                if source[j + 1:j + 2] == ')':
                    ariths.append(source[i + 2:j])
                    arith_until = j + 2
            except ValueError:
                pass
        if command and quote is None and c == '<' and i >= arith_until and source.startswith('<<', i):
            if source.startswith('<<<', i):
                out.append('<<<')
                i += 3
                word_start = False
                continue
            j = i + 2
            strip = j < n and source[j] == '-'
            j += 1 if strip else 0
            while j < n and source[j] in ' ' + chr(9):
                j += 1
            parsed = heredoc_word(source[j:])
            if not parsed:
                raise ValueError('unrecognised heredoc delimiter')
            delimiter, quoted, consumed = parsed
            end = j + consumed
            pending.append((delimiter, strip, quoted))
            out.append(source[i:end])
            i = end
            word_start = False
            continue
        if command and quote is None and c == chr(10):
            out.append(chr(10))
            i += 1
            for delimiter, strip, quoted in pending:
                body = []
                while True:
                    if i >= n:
                        raise ValueError('unterminated heredoc')
                    end = source.find(chr(10), i)
                    end = n if end < 0 else end
                    line = source[i:end]
                    i = end + 1
                    if (line.lstrip(chr(9)) if strip else line) == delimiter:
                        out.append(line)
                        if end < n:
                            out.append(chr(10))
                        break
                    if quoted:
                        out.append(line)
                    else:
                        nested = extract_substitutions(line, holders, scripts, ariths, 0, None, 'literal')
                        out.append(nested['out'])
                        subs.extend(nested['subs'])
                    out.append(chr(10))
            pending = []
            word_start = True
            continue
        out.append(c)
        i += 1
        if quote is None:
            word_start = c in blanks
    if stop is not None and not found:
        raise ValueError('unterminated command substitution')
    if pending:
        raise ValueError('unterminated heredoc')
    return {'out': ''.join(out), 'subs': subs, 'holders': holders, 'ariths': ariths,
            'scripts': scripts, 'end': i}
"#, $after) };
}
pub const CODEX_COMMAND_TOKENIZER_PY: &str = crate::render_command_tokenizer!("", "");
pub const ADAPTER_SHELL_HELPERS_PY: &str = include_str!("adapter_shell_helpers.py");

/// Insert the shared tokenizer and adapter shell-inspection helpers into a Python source template.
pub fn with_command_tokenizer(template: &str) -> String {
    template
        .replace("# FEATURE_FLAG_READER_FRAGMENT", include_str!("guard_feature_flags.py"))
        .replace("# COMMAND_TOKENIZER_FRAGMENT", CODEX_COMMAND_TOKENIZER_PY)
        .replace("# REVIEWER_BLOCKED_FRAGMENT", REVIEWER_BLOCKED_PROGRAMS_PY)
        .replace("# SCRATCH_SAFE_PROGRAMS_FRAGMENT", SCRATCH_SAFE_PROGRAMS_PY)
        .replace("# PLACEMENT_COMMANDS_FRAGMENT", PLACEMENT_COMMANDS_PY)
        .replace("# NESTED_SHELL_BODIES_FRAGMENT", NESTED_SHELL_BODIES_PY)
        .replace("# ADAPTER_SHELL_HELPERS_FRAGMENT", ADAPTER_SHELL_HELPERS_PY)
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_queries_do_not_execute_the_queried_program() {
        let script = super::with_command_tokenizer(
            r#"
import os, re, shlex
# COMMAND_TOKENIZER_FRAGMENT
for command in ('command -v cube', 'command -V boss', 'command -v bossctl',
                'env command -v cube', 'command -p -v cube'):
    assert strip_prefixes(shlex.split(command)) == [], command
assert strip_prefixes(shlex.split('command cube')) == ['cube']
assert strip_prefixes(shlex.split('command -- bossctl')) == ['bossctl']
for command, expected in (
    ('builtin eval', ['eval']),
    ('builtin source ./f', ['source', './f']),
    ('builtin cd /tmp', ['cd', '/tmp']),
    ('builtin command export NAME=x', ['export', 'NAME=x']),
    ('command builtin command export NAME=x', ['export', 'NAME=x']),
    ('builtin -- cd /tmp', ['cd', '/tmp']),
):
    assert strip_prefixes(shlex.split(command)) == expected, command
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn ansi_c_escaped_quote_yields_an_error_group() {
        let script = super::with_command_tokenizer(
            r#"
import os, re, shlex
# COMMAND_TOKENIZER_FRAGMENT
command = "echo $'\\'' ; cat /etc/passwd ; echo \\'"
assert any(g.error for g in command_records(command)), [list(g) for g in command_records(command)]
assert not any(g.error for g in command_records("echo $'a\\nb' x"))
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn ansi_c_quoting_does_not_open_a_heredoc() {
        let script = super::with_command_tokenizer(
            r#"
import os, re, shlex
# COMMAND_TOKENIZER_FRAGMENT
line = "echo $'\\' <<X #'"
assert heredoc_ops(shell_text(line)) == [], heredoc_ops(shell_text(line))
assert open_quote(line) is None
command = line + chr(10) + "cat /etc/passwd" + chr(10) + "X"
records = [list(g) for g in command_records(command) if list(g)]
assert any(g[:1] == ['cat'] for g in records), records
assert not any(getattr(g, 'expanding_body', False) for g in command_records(command))
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn quote_provenance_records_segment_boundaries() {
        let script = super::with_command_tokenizer(
            r#"
import os, re, shlex
# COMMAND_TOKENIZER_FRAGMENT
def token_segs(command, index=1):
    groups = [g for g in command_records(command) if list(g)]
    assert groups, command
    return groups[0][index], groups[0].quote_segments[index]
records = command_records('((1 << 3)); bash <<3\npkill -f foo\n3')
assert not any(g.error for g in records)
assert next(g for g in records if g and g[0] == 'bash').body == 'pkill -f foo\n'
assert all(not g.body for g in records if g and g[0] != 'bash')
command = "cat <<A; cat <<'B'\na\nA\nb" + chr(92) + "\nB\npkill -f foo"
assert strip_line_continuations(command) == command
records = command_records(command)
assert not any(g.error for g in records)
assert any(g and g[0] == 'pkill' for g in records)
word, segs = token_segs('echo "$A""B"')
assert word == '$AB', word
assert segs[0] == segs[1] != segs[2], segs
word, segs = token_segs('echo "$AB"')
assert word == '$AB', word
assert len(set(segs)) == 1, segs
word, segs = token_segs(r'echo $A\B')
assert word == '$AB', word
assert segs[0] == segs[1] != segs[2], segs
word, segs = token_segs("cat $'FOO'/x")
assert word.startswith('$FOO'), word
assert segs[0] != segs[1], segs
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn strip_prefix_indices_match_strip_prefixes() {
        let script = super::with_command_tokenizer(
            r#"
import os, re, shlex
# COMMAND_TOKENIZER_FRAGMENT
for command in (
    'echo x > y',
    'xargs -I {} echo \"$HOME\" {}',
    'FOO=bar env -u SECRET sudo -u nobody cat f > out',
    'command -v cube',
    'timeout 1 echo x 2>/dev/null',
):
    group = next(g for g in command_records(command) if list(g))
    assert group.quote_segments is not None, command
    assert len(group.literal_chars) == len(group), command
    stripped = strip_prefixes(group)
    kept = strip_prefix_indices(group)
    assert [group[i] for i in kept] == stripped, (command, kept, stripped)
    assert without_redirections(group) == [group[i] for i in without_redirection_indices(group)]
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn strip_prefixes_peels_flock_and_sudo_value_options() {
        let script = super::with_command_tokenizer(
            r#"
import os, re, shlex
# COMMAND_TOKENIZER_FRAGMENT
assert strip_prefixes(['flock', '/tmp/l', 'bossctl', 'status']) == ['bossctl', 'status']
assert strip_prefixes(['sudo', '-D', '/tmp', 'bossctl', 'status']) == ['bossctl', 'status']
assert strip_prefixes(['noglob', 'pkill', '-f', 'foo']) == ['pkill', '-f', 'foo']
assert strip_prefixes(['-', 'pkill', 'foo']) == ['pkill', 'foo']
assert wrapper_has_xargs(['pgrep', 'foo', '|', 'xargs', 'kill']) is False
assert wrapper_has_xargs(['xargs', 'kill']) is True
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn grouped_producers_contribute_every_command_to_pipe_sources() {
        let script = super::with_command_tokenizer(
            r#"
import os, re, shlex
# COMMAND_TOKENIZER_FRAGMENT
def consumer(command):
    records = [g for g in command_records(command) if list(g)]
    assert records, command
    return records[-1]
sh = consumer("(echo 'pkill -f foo'; echo done) | sh")
assert [list(g) for g in sh.pipe_sources] == [['echo', 'pkill -f foo'], ['echo', 'done']], [list(g) for g in sh.pipe_sources]
brace = consumer("{ echo 'pkill -f foo'; echo done; } | sh")
assert [list(g) for g in brace.pipe_sources] == [['echo', 'pkill -f foo'], ['echo', 'done']], [list(g) for g in brace.pipe_sources]
plain = consumer("echo a | echo b | sh")
assert [list(g) for g in plain.pipe_sources] == [['echo', 'a'], ['echo', 'b']], [list(g) for g in plain.pipe_sources]
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn extract_substitutions_numbers_holders_across_nested_scans() {
        let script = super::with_command_tokenizer(
            r#"
import os, re, shlex
# COMMAND_TOKENIZER_FRAGMENT
holders = []
outer = extract_substitutions('K=$(command -v pkill); bash -c "$(cat run.sh)"', holders)
assert holders == ['command -v pkill', 'cat run.sh'], holders
assert 'bash' in outer['out'] and '__indirect_pid_0__' in outer['out']
inner = extract_substitutions('echo $(date); __indirect_pid_0__ -f foo', holders)
assert holders[2] == 'date', holders
assert '__indirect_pid_2__' in inner['out']
assert '__indirect_pid_0__' in inner['out']
brew = extract_substitutions('eval "$(brew shellenv)"')
assert brew['holders'][0] == 'brew shellenv', brew
assert brew['out'].startswith('eval ')
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn glob_wildcard_detects_posix_class_later_in_bracket() {
        let script = super::with_conversation_scratch(
            r#"
import os, re
# CONVERSATION_SCRATCH_FRAGMENT
assert glob_wildcard_uses_unmodeled_brackets("[a[:lower:]]p")
assert glob_wildcard_uses_unmodeled_brackets("[x[=u=]]p")
assert glob_wildcard_uses_unmodeled_brackets("[x[.u.]]p")
assert glob_wildcard_uses_unmodeled_brackets("[[:lower:]]p")
assert glob_wildcard_uses_unmodeled_brackets("[!x]p")
assert glob_wildcard_uses_unmodeled_brackets("[^x]p")
assert not glob_wildcard_uses_unmodeled_brackets("[abc]p")
assert not glob_wildcard_uses_unmodeled_brackets("*.rs")
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn command_records_group_by_logical_line() {
        let script = super::with_command_tokenizer(
            r#"
import os, re, shlex
# COMMAND_TOKENIZER_FRAGMENT
records = [list(g) for g in command_groups("mv /tmp/p S/up\ncd S/up\nrg .")]
assert records[0][:1] == ["mv"], records
assert records[1][:1] == ["cd"], records
assert records[2][:1] == ["rg"], records
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn scratch_safe_and_placement_parse_wrappers_sed_and_destinations() {
        let script = super::with_command_tokenizer(
            r#"
import os, re, shlex
# FEATURE_FLAG_READER_FRAGMENT
# COMMAND_TOKENIZER_FRAGMENT
# NESTED_SHELL_BODIES_FRAGMENT
# SCRATCH_SAFE_PROGRAMS_FRAGMENT
# PLACEMENT_COMMANDS_FRAGMENT
assert group_is_scratch_safe(['cat', '/etc/hosts'])
assert group_is_scratch_safe(['env', 'cat', '/etc/hosts'])
assert not group_is_scratch_safe(['/tmp/env', 'cat', '/etc/hosts'])
assert not group_is_scratch_safe(['./nice', 'cat', '/etc/hosts'])
assert not group_is_scratch_safe(['./cat', '/etc/hosts'])
assert group_is_scratch_safe(['sed', '-n', 'p', '/etc/hosts'])
assert group_is_scratch_safe(['sed', '-n', 's/a/b/g', '/etc/hosts'])
assert not group_is_scratch_safe(['sed', '-n', 's/a/b/gw', 'out', '/etc/hosts'])
assert not group_is_scratch_safe(['sed', '-n', 's/a/b/ge', '/etc/hosts'])
assert not group_is_scratch_safe(['sed', '-n', 's|a|b|e', '/etc/hosts'])
assert not group_is_scratch_safe(['sed', '-n', 's#a#b#w', 'out', '/etc/hosts'])
assert not group_is_scratch_safe(['sed', '-n', "-e1e /tmp/m.sh", '/etc/hosts'])
assert not group_is_scratch_safe(['sed', '-n', '-f', 's.sed', '/etc/hosts'])
assert group_is_scratch_safe(['env', '-i', 'cat', '/etc/hosts'])
assert group_is_scratch_safe(['env', '-u', 'X', 'cat', '/etc/hosts'])
assert not group_is_scratch_safe(['env', '-P.', 'cat', '/etc/hosts'])
assert not group_is_scratch_safe(['env', '-P', '.', 'cat', '/etc/hosts'])
assert not group_is_scratch_safe(['env', '-i', '-P.', 'cat', '/etc/hosts'])
assert not group_is_scratch_safe(['flock', '-c', 'sh m.sh', 'lk'])
assert not group_is_scratch_safe(['script', '-q', '-c', 'sh m.sh', 'out'])
assert not group_is_scratch_safe(['su', '-c', 'sh m.sh'])
assert shell_nested_bodies(['flock', '-c', 'sh m.sh', 'lk'])[0] == ['sh m.sh']
assert shell_nested_bodies(['script', '-q', '--command=sh m.sh', 'out'])[0] == ['sh m.sh']
assert shell_nested_bodies(['bash', '-c', 'gh run watch'])[0] == ['gh run watch']
assert shell_nested_bodies(['dash', '-c', 'gh run watch'])[0] == ['gh run watch']
assert shell_nested_bodies(['ksh', '-c', 'echo hi'])[0] == ['echo hi']
assert shell_nested_bodies(['bash', '-cgh pr checks --watch'])[0] == ['gh pr checks --watch']
assert shell_nested_bodies(['bash', '--command', 'gh run watch'])[0] == ['gh run watch']
for argv in (['bash', 'scripts/check.sh'], ['bash', '-x', 'src/run.sh'],
             ['bash', './sync', 'echo'], ['bash', '--', '-c', 'echo hi']):
    bodies, reason = shell_nested_bodies(argv)
    assert bodies == [], (argv, bodies)
    assert reason.startswith('shell stdin or script execution cannot be inspected'), (argv, reason)
    assert 'bash -n' in reason, (argv, reason)
for flag in ('-ce', '-cl', '-ec'):
    assert shell_nested_bodies(['bash', flag, 'gh run watch']) == (['gh run watch'], None)
assert shell_nested_bodies(['bash', '--rcfile', '/etc/bashrc', '-c', 'echo hi']) == (['echo hi'], None)

assert group_is_scratch_safe(['sed', '-n', '-e', 'p', '/etc/hosts'])
assert not group_is_scratch_safe(['sed', '-n', 'p', '-e', '1e m.sh', '/etc/hosts'])
assert not group_is_scratch_safe(['sed', '-n', '--e=1e sh m.sh', 'f'])
assert not group_is_scratch_safe(['sed', '-n', '--expr', '1e sh m.sh', 'f'])
assert not group_is_scratch_safe(['sed', '-n', '-l', '5', '1e sh m.sh', 'f'])
assert strip_launchers(['arch', '-arm64', 'ln', 'x']) == ['ln', 'x']
assert strip_launchers(['arch', '-arch', 'arm64', 'ln']) == ['ln']
assert strip_launchers(['!', 'ln']) == ['ln']
assert strip_launchers(['arch', '-c', 'mv', 'x']) == ['mv', 'x']
assert strip_launchers(['unbuffer', '-p', 'mv']) == ['mv']
assert peel_launchers(['!', 'command', 'mv', 'x']) == ['mv', 'x']
assert peel_launchers(['arch', '-arm64', 'nohup', 'mv']) == ['mv']
assert peel_launchers(['unbuffer', 'nice', 'mv']) == ['mv']
assert peel_launchers(['arch', '-arm64', 'env', 'mv']) == ['mv']
assert ['mv', 'x'] in placement_views(['zzz', 'mv', 'x'])
assert not group_is_scratch_safe(['sed', '-n', '-l', 'w /tmp/x', 'p'])
assert not group_is_scratch_safe(['sed', '-nl', 'w /tmp/x', 'p'])
assert shell_nested_bodies(['flock', 'lk', '-c', 'sh m.sh'])[0] == ['sh m.sh']
assert shell_nested_bodies(['flock', 'lk', '-n', '--command=sh m.sh'])[0] == ['sh m.sh']
for placed in (['arch', '-c', 'mv', '/tmp/p', '/s'], ['!', 'command', 'mv', '/tmp/p', '/s'],
               ['arch', '-arm64', '-c', '/bin/mv', '/tmp/p', '/s'], ['unbuffer', '-p', 'mv', '/tmp/p', '/s']):
    placed_info = parse_placement(placed)
    assert placed_info is not None and placed_info['dest_tokens'] == ['/s'], placed
info = parse_placement(['tar', '-xf', '/s/a.tar', '-C', '/tmp/out'])
assert info is not None and '/s/a.tar' not in info['dest_tokens'] and '/tmp/out' in info['dest_tokens'], info
info = parse_placement(['tar', 'xfC', '/s/a.tar', '/tmp/out'])
assert info is not None and '/s/a.tar' not in info['dest_tokens'] and '/tmp/out' in info['dest_tokens'], info
info = parse_placement(['unzip', '/s/a.zip', '-d', '/tmp/out'])
assert info is not None and info['dest_tokens'] == ['/tmp/out'], info
info = parse_placement(['rsync', '-a', '/s/notes/', '/tmp/bk/'])
assert info is not None and info['dest_tokens'] == ['/tmp/bk/'], info
info = parse_placement(['mv', '-t/scratch', '/tmp/p'])
assert info is not None and info['dest_tokens'] == ['/scratch'], info
info = parse_placement(['cp', '-a', '-t/scratch', '/tmp/tree'])
assert info is not None and info['dest_tokens'] == ['/scratch'], info
info = parse_placement(['cp', '--targ=/scratch', '-a', '/tmp/tree'])
assert info is not None and info['dest_tokens'] == ['/scratch'], info
info = parse_placement(['pax', '-rw', '/tmp/tree', '/scratch'])
assert info is not None and '/scratch' in info['dest_tokens'] and not info['uses_cwd'], info
info = parse_placement(['cpio', '-pdm', '/scratch'])
assert info is not None and '/scratch' in info['dest_tokens'] and not info['uses_cwd'], info
info = parse_placement(['tar', 'xfC', 'a.tar', '/scratch'])
assert info is not None and '/scratch' in info['dest_tokens'], info
info = parse_placement(['tar', '-xf', 'a.tar', '--dir=/scratch'])
assert info is not None and '/scratch' in info['dest_tokens'], info
info = parse_placement(['rsync', '-a', 'src/', '/scratch/', '--exclude', 'x'])
assert info is not None and '/scratch/' in info['dest_tokens'], info
info = parse_placement(['arch', '-arm64', 'mv', '-t', '/scratch', '/tmp/p'])
assert info is not None and info['dest_tokens'] == ['/scratch'], info
info = parse_placement(['mv', '-t', '/scratch', '/tmp/p'])
assert info is not None and info['dest_tokens'] == ['/scratch'], info
info = parse_placement(['mv', '--target-directory=/scratch', '/tmp/p'])
assert info is not None and info['dest_tokens'] == ['/scratch'], info
info = parse_placement(['tar', '-xf', 'a.tar', '--directory=/scratch'])
assert info is not None and '/scratch' in info['dest_tokens'] and not info['uses_cwd'], info
info = parse_placement(['tar', '-xf', 'a.tar'])
assert info is not None and info['uses_cwd'], info
info = parse_placement(['unzip', 'a.zip', '-d/scratch'])
assert info is not None and '/scratch' in info['dest_tokens'], info
info = parse_placement(['cp', '-a', '/tmp/tree', '/scratch/'])
assert info is not None and info['kind'] == 'cp' and info['dest_tokens'] == ['/scratch/'], info
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn shared_adapter_shell_helpers_cover_reconciled_policy_rules() {
        let script = super::with_command_tokenizer(
            r#"
import json, os, re, shlex, signal, subprocess, sys

EXPORTED_PATH_VARS = ("BOSS_BIN", "CUBE_BIN", "HOME")

class FailClosed(Exception):
    pass

def fail_closed(reason):
    raise FailClosed(reason)

# FEATURE_FLAG_READER_FRAGMENT
# COMMAND_TOKENIZER_FRAGMENT
# NESTED_SHELL_BODIES_FRAGMENT
# ADAPTER_SHELL_HELPERS_FRAGMENT

# Reconciled vcs_mutation: git push and mutating jj file subcommands are mutations;
# read-only jj file show/list/annotate remain allowed.
assert vcs_mutation(["git", "push", "origin", "main"])
assert vcs_mutation(["git", "-C", "/repo", "push"])
assert not vcs_mutation(["git", "status"])
assert vcs_mutation(["jj", "file", "track", "foo.rs"])
assert vcs_mutation(["jj", "file", "untrack", "foo.rs"])
assert vcs_mutation(["jj", "file", "chmod", "x", "foo.sh"])
assert vcs_mutation(["jj", "file"])
assert not vcs_mutation(["jj", "file", "show", "foo.rs"])
assert not vcs_mutation(["jj", "file", "list"])
assert not vcs_mutation(["jj", "file", "annotate", "foo.rs"])

# Reconciled has_redirect: fails closed on unclosed quotes / shlex ValueError.
assert has_redirect("echo hi > out.txt")
assert not has_redirect("echo hi > /dev/null 2>&1")
assert has_redirect("echo 'unterminated")

# Shared dynamic text and trusted-variable rebinding checks.
for dangerous in (
    "BASH_ENV=/tmp/p.sh echo ok",
    "PROMPT_COMMAND=id echo ok",
    "echo $(id)",
    "BOSS_BIN=/tmp/evil \"$BOSS_BIN\" propose done",
    "export BOSS_BIN=/tmp/evil; \"$BOSS_BIN\" propose done",
):
    try:
        groups = list(iter_groups(dangerous))
        reject_trusted_rebinding(dangerous, groups)
    except FailClosed:
        pass
    else:
        raise AssertionError(f"expected fail_closed for {dangerous!r}")

# Shared read_only_sed and is_recursive_rm.
assert not read_only_sed(["-n", "1,10p", "file.rs"], "reviewer")
assert read_only_sed(["-n", "1,10p", "file.rs"], "review_guide")
assert not read_only_sed(["-n", "1,10p", "-i", "file.rs"], "review_guide")
assert is_recursive_rm(["rm", "-rf", "/tmp/x"])
assert not is_recursive_rm(["rm", "/tmp/x"])

# Shared command_grant_covers_with.
def expand(token, lit, segs):
    return token.replace("$BOSS_BIN", "/opt/boss")
assert command_grant_covers_with('"$BOSS_BIN" propose done', ['"$BOSS_BIN" propose'], expand)
assert not command_grant_covers_with('"$BOSS_BIN" propose done && echo x', ['"$BOSS_BIN" propose'], expand)
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn noexec_shell_syntax_checks_and_literal_for_loops() {
        let script = super::with_command_tokenizer(
            r#"
import json, os, re, shlex, signal, subprocess, sys

EXPORTED_PATH_VARS = ("BOSS_BIN", "CUBE_BIN", "HOME")

class FailClosed(Exception):
    pass

def fail_closed(reason):
    raise FailClosed(reason)

# FEATURE_FLAG_READER_FRAGMENT
# COMMAND_TOKENIZER_FRAGMENT
# NESTED_SHELL_BODIES_FRAGMENT
# ADAPTER_SHELL_HELPERS_FRAGMENT

def check_allowed(command):
    bodies = list(inspected_commands(command))
    assert bodies, f"no inspected bodies for {command!r}"
    return bodies

def check_denied(command, expected_substring):
    try:
        list(inspected_commands(command))
    except FailClosed as err:
        msg = str(err)
        assert expected_substring in msg, f"for {command!r}: expected {expected_substring!r} in {msg!r}"
        return msg
    raise AssertionError(f"expected denial for {command!r}")

# Allowed syntax checks.
for ok in (
    "bash -n tools/remote-execution/nativelink/hub-health.sh && bash -n tools/remote-execution/tests/hub_health_test.sh && echo OK",
    "bash -n .buildkite/steps/tests/remote_execution_test.sh && bash -n tools/remote-execution/tests/config_test.sh",
    "sh -n tools/check.sh",
    "zsh -n tools/check.sh",
    "zsh --noexec tools/check.sh",
    "bash -o noexec tools/check.sh",
    "bash -n -- -c",
    "bash -n tools/check.sh 2>/dev/null",
    "bash -n tools/check.sh 2>&1",
    "env bash -n tools/check.sh",
    "bash -c 'echo hi' -n",
):
    check_allowed(ok)

# Hostile / disallowed syntax checks.
for bad, needle in (
    ("bash -n -c 'echo hi'", "-c"),
    ("bash -n -c", "-c"),
    ("bash -n -nc 'echo hi'", "-c"),
    ("bash -n --command 'echo hi'", "-c"),
    ("bash -n +n tools/check.sh", "extra option"),
    ("sh -n +n tools/check.sh", "extra option"),
    ("zsh -n +n tools/check.sh", "extra option"),
    ("bash -n -o xtrace +n tools/check.sh", "extra option"),
    ("bash -n -o xtrace tools/check.sh", "extra option"),
    ("bash -n --rcfile /tmp/rc tools/check.sh", "extra option"),
    ("bash -n -l tools/check.sh", "extra option"),
    ("bash -n -s tools/check.sh", "extra option"),
    ("bash -n", "requires literal script file paths"),
    ("bash -n -", "stdin"),
    ("bash -n /dev/stdin", "stdin"),
    ("bash -n /dev/fd/0", "stdin"),
    ("bash -n --", "requires literal script file paths"),
    ("bash -n <(echo id)", "stdin redirection"),
    ("bash -n tools/check.sh <(echo id)", "stdin redirection"),
    ("bash -n tools/check.sh >(echo id)", "stdin redirection"),
    ("bash -n < tools/check.sh", "stdin redirection"),
    ("bash -n <<< 'id'", "stdin redirection"),
    ("echo hi | bash -n tools/check.sh", "piped stdin"),
    ("bash -n \"$f\"", "literal script file paths"),
    ("bash -n *.sh", "literal script file paths"),
    ("bash -n {a,b}.sh", "literal script file paths"),
    ("bash -n ~/check.sh", "literal script file paths"),
    ("dash -n tools/check.sh", "bash -n"),
    ("ksh -n tools/check.sh", "bash -n"),
    ("set +n; bash tools/check.sh", "bash -n"),
):
    check_denied(bad, needle)

# Allowed literal for loops.
ex1 = "for t in BossTestsShard3 BossTestsShard4; do echo \"== $t\"; bazel query \"labels(srcs, //tools/boss/app-macos:$t)\" 2>/dev/null | rg 'CoordinatorThreads'; done"
b1 = check_allowed(ex1)
assert "BossTestsShard3" in b1[0] and "BossTestsShard4" in b1[0], b1
assert "2>/dev/null" in b1[0], b1

ex2 = "for v in none false exact all true; do echo \"=== $v\"; jj --ignore-working-copy diff --config \"diff.renames=\\\"$v\\\"\" --types; done"
b2 = check_allowed(ex2)
for val in ("none", "false", "exact", "all", "true"):
    assert val in b2[0], (val, b2)

# Single-quoted loop variable remains literal; unrelated double-quoted variable remains expandable.
b_sq = check_allowed("for v in a b; do echo '$v'; done")
echo_grp = next(g for g in command_groups(b_sq[0]) if g and g[0] == "echo")
assert "$v" in b_sq[0] and "a" not in echo_grp, b_sq
b_other = check_allowed("for v in a b; do cat \"$v/$OTHER\"; done")
cat_grp = next(g for g in command_groups(b_other[0]) if g and g[0] == "cat")
assert "$OTHER" in cat_grp[1], cat_grp
other_pos = cat_grp[1].index("$OTHER")
assert cat_grp.literal_chars[1][other_pos] == "d", cat_grp.literal_chars[1]

# Loop variable binding is emitted as a shell-quoted NAME=value prefix per iteration.
assert command_groups(b_sq[0])[0] == ["v=a"], b_sq
assert command_groups(b_sq[0])[2] == ["v=b"], b_sq

# Space in value allowed when loop variable is double-quoted; refused when unquoted.
check_allowed("for v in \"a b\" c; do echo \"$v\"; done")
check_denied("for v in \"a b\" c; do echo $v; done", "word-split")

# Quoted value containing shell separator stays a single literal argument.
b_sep = check_allowed("for v in 'a; sudo id' ok; do echo \"$v\"; done")
assert all(
    os.path.basename(g[0]) == "echo"
    for g in command_groups(b_sep[0])
    if not (len(g) == 1 and g[0].startswith("v="))
), b_sep
assert "v='a; sudo id'" in b_sep[0], b_sep

# Redirect inside loop body stays a real redirect for has_redirect.
b_redir = check_allowed("for v in a b; do echo \"$v\" > /outside/$v; done")
assert has_redirect(b_redir[0]), b_redir

# Attached redirects inside and outside a loop remain raw unquoted operators.
b_attached_in = check_allowed("for v in a b; do echo hi>/outside/$v; done")
assert "hi>/outside/a" in b_attached_in[0] and "hi'>'" not in b_attached_in[0], b_attached_in
b_attached_out = check_allowed("echo x>/dev/null; for v in a; do echo x>&2; done")
assert "x>/dev/null" in b_attached_out[0] and "x>&2" in b_attached_out[0], b_attached_out
assert not has_redirect(b_attached_out[0]), b_attached_out
b_quoted_gt = check_allowed("for v in a; do echo 'x>y'; done")
assert "x>y" in command_groups(b_quoted_gt[0])[1][1] and "'x>y'" in b_quoted_gt[0] and not has_redirect(b_quoted_gt[0]), b_quoted_gt

# Here-strings round-trip cleanly inside and outside loops.
b_herestr_in = check_allowed("for v in a b; do cat <<< \"$v\"; done")
assert "<<<" in b_herestr_in[0] and "<<'<'" not in b_herestr_in[0], b_herestr_in
b_herestr_out = check_allowed("cat <<< 'hi'; for v in a; do echo \"$v\"; done")
assert "<<<" in b_herestr_out[0] and "<<'<'" not in b_herestr_out[0], b_herestr_out

# Empty unquoted loop-variable expansion and custom IFS fail closed.
check_denied("for v in \"\"; do $v bash -c 'sudo id'; done", "empty value")
check_denied("for v in \"\"; do ${v} bash -c 'sudo id'; done", "empty value")
check_allowed("for v in \"\" a; do echo \"$v\"; done")
check_denied("IFS=,; for c in 'git,push'; do $c; done", "IFS is modified")
check_denied("for c in 'git,push'; do IFS=, $c; done", "IFS is modified")
check_denied("for IFS in ,; do echo ok; done", "cannot shadow IFS")

# Arithmetic (( )) and clustered wait -fp inside loop body are denied.
check_denied("for x in 1 2; do (( x++ )); done", "arithmetic evaluation")
check_denied("for x in 1 2; do (( x += 1 )); done", "arithmetic evaluation")
check_denied("for x in 1 2; do wait -fp x; done", "reassigns loop variable")
check_denied("for x in 1 2; do wait -fpx; done", "reassigns loop variable")
check_allowed("for x in 1 2; do (echo $x); done")

# Heredocs combined with a for loop refuse with actionable guidance.
check_denied("cat <<EOF\nhi\nEOF\nfor x in a b; do echo $x; done", "separate commands")

# Disabled feature flag skips both _check_noexec_shell and expand_for_loops.
os.environ["BOSS_FEATURE_FLAGS_PATH"] = "/tmp/nonexistent-test-flags-$$"
import tempfile
with tempfile.NamedTemporaryFile("w", delete=False) as tf:
    tf.write("shell_noexec_and_literal_for = false\n")
    flags_file = tf.name
try:
    os.environ["BOSS_FEATURE_FLAGS_PATH"] = flags_file
    check_denied("bash -n tools/check.sh", "shell stdin or script execution cannot be inspected")
    assert expand_for_loops("for x in a b; do echo $x; done") == ("for x in a b; do echo $x; done", False)
    check_denied("for x in a b; do echo $x; done", "unsupported shell control")
finally:
    os.environ.pop("BOSS_FEATURE_FLAGS_PATH", None)
    os.unlink(flags_file)

# Loop over literal script files for bash -n works; sneaking -c fails.
check_allowed("for f in tools/a.sh tools/b.sh; do bash -n \"$f\"; done")
check_denied("for f in tools/a.sh -c; do bash -n \"$f\"; done", "-c")

# Nested / dynamic / malformed / over-bound loops are denied with actionable messages.
many = " ".join(f"item{i}" for i in range(33))
for bad, needle in (
    ("for x in $(echo a b); do echo $x; done", "command substitution"),
    ("for x in $ITEMS; do echo $x; done", "literal words"),
    ("for x in \"$ITEMS\"; do echo $x; done", "literal words"),
    ("for x in *.sh; do echo $x; done", "literal words"),
    ("for x in {a,b}; do echo $x; done", "literal words"),
    ("for x in ~/a; do echo $x; done", "literal words"),
    ("for a in x y; do for b in 1 2; do echo $a$b; done; done", "nested for loops"),
    ("for a in x y; do bash -c \"for b in 1 2; do echo $b; done\"; done", "nested for loops"),
    (f"for x in {many}; do echo $x; done", "maximum of 32"),
    ("for x in; do echo $x; done", "empty"),
    ("for x; do echo $x; done", "explicit literal word list"),
    ("for ((i=0; i<3; i++)); do echo $i; done", "malformed for loop"),
    ("for x in a b; do echo $x", "unclosed for loop"),
    ("for x in a b; do x=other; echo $x; done", "reassigns loop variable"),
    ("for x in a b; do read x; done", "reassigns loop variable"),
    ("for x in a b; do printf -v x %s hi; done", "reassigns loop variable"),
    ("for BOSS_BIN in a b; do echo $BOSS_BIN; done", "cannot shadow"),
    ("for PROMPT_COMMAND in a b; do echo ok; done", "variables that bash later executes"),
    ("for x in a b; do echo $x; done > /outside/file", "redirections on for/done"),
    ("for x in a b; do echo $x; done | rg a", "piping directly"),
    ("for x in a b; do echo ${x:-fallback}; done", "unsupported parameter expansion"),
    ("for x in a b; do echo ${!x}; done", "unsupported parameter expansion"),
    ("for x in a b; do cat <<EOF\n$x\nEOF\ndone", "separate commands"),
    ("if true; then echo ok; fi", "&& / ; sequence"),
    ("eval 'echo hi'", "&& / ; sequence"),
):
    check_denied(bad, needle)

# Loop hiding a refused command in one value exposes that command after expansion.
b_sudo = check_allowed("for cmd in echo sudo; do $cmd id; done")
assert ["sudo", "id"] in [list(g) for g in command_groups(b_sudo[0])], b_sudo
b_rm = check_allowed("for p in safe /tmp/x; do rm -rf $p; done")
assert any(is_recursive_rm(strip_prefixes(g)) for g in command_groups(b_rm[0])), b_rm
b_git = check_allowed("for sub in status push; do git $sub; done")
assert any(vcs_mutation(strip_prefixes(g)) for g in command_groups(b_git[0])), b_git

# Loop variable followed by identifier characters across quote or backslash boundaries expands.
for cross_quote in (
    'for v in su; do "$v"do id; done',
    'for v in su; do $v"do" id; done',
    r'for v in su; do $v\do id; done',
):
    b_cross = check_allowed(cross_quote)
    assert ["sudo", "id"] in [list(g) for g in command_groups(b_cross[0])], (cross_quote, b_cross)

# Missing quote_segments fails closed when expanding a loop variable.
grp_no_segs = CommandGroup(["$vdo"], literal_chars=[["d", "d", False, False]], quote_segments=None)
try:
    _emit_expanded_group(grp_no_segs, "v", "su")
except FailClosed:
    pass
else:
    raise AssertionError("expected fail_closed when quote_segments is None")

# Adjacent (( )) before or after a for loop stays intact so reject_trusted_rebinding refuses it.
for arith_cmd in (
    'for x in a; do :; done; (( HOME = 0 )); echo hi > "$HOME/f"',
    '(( HOME = 0 )); echo hi > "$HOME/f"; for x in a; do :; done',
):
    bodies = check_allowed(arith_cmd)
    assert "((" in bodies[0] and "))" in bodies[0], (arith_cmd, bodies)
    try:
        for body in bodies:
            reject_trusted_rebinding(body, command_groups(body))
    except FailClosed as err:
        assert "arithmetic context" in str(err), (arith_cmd, str(err))
    else:
        raise AssertionError(f"expected reject_trusted_rebinding denial for {arith_cmd!r}")

# Escaped backtick inside double quotes round-trips without triggering command substitution denial.
b_bt = check_allowed(r'for v in a b; do echo "run \`make\` $v"; done')
assert r"\`make\`" in b_bt[0], b_bt

# A quote in a preceding comment must not hide quoted or unquoted backtick substitutions.
for bt_cmd in (
    "for v in a; do\n  : # don't\n  echo \"`sudo id`\"\ndone",
    "for v in a; do\n  : # don't\n  echo `sudo id`\ndone",
):
    check_denied(bt_cmd, "command substitution")

# An escaped space before # does not start a comment, so a following substitution is still caught.
assert has_substitution(r"echo foo\ #$(id)")
# A substitution in a real comment is refused too: detection never depends on
# the comment rule alone.
assert has_substitution(r"echo foo\\ #$(id)")

# A hash that is part of a word does not start a comment, so the substitution is
# refused and the inner command stays visible to the other guards.
for hidden in (
    r"echo \;#$(sudo id)",
    r"echo \)#$(sudo id)",
    r"echo \(#$(sudo id)",
    r"echo \|#$(sudo id)",
    r"echo \&#$(sudo id)",
    r"echo \<#$(sudo id)",
    r"echo \>#$(sudo id)",
    r"echo \)#`sudo id`",
    "cat <(:)#$(sudo id)",
    "echo x\r#$(sudo id)",
):
    check_denied(hidden, "command substitution")
    assert any("sudo" in word for g in command_groups(hidden) for word in g), (hidden, command_groups(hidden))

# A quote in a real comment after such a word still hides nothing.
check_denied("cat <(:)#x\n: # don't\necho $(id)", "command substitution")

# Real comments are still dropped by the tokenizer.
for commented in ("(true)#sudo", "true;#sudo", "true #sudo", "<(true) #sudo"):
    assert not any("sudo" in word for g in command_groups(commented) for word in g), commented

# Comments after multi-line subshells and case patterns cannot open quotes or
# continue the next command. Include pending quotes/continuations so replaying
# a physical line cannot leave a duplicate parenthesis on the stack.
for prefix, suffix in (
    ("(cd /tmp\nls)", ""),
    ("case x in x)", ";; esac"),
    ("cat <(echo 'a\nb'); case x in x)", ";; esac"),
    ("cat <(echo a\\\nb); case x in x)", ";; esac"),
):
    for comment in ("don't", "note " + chr(92)):
        command = prefix + '#' + comment + '\nsudo id' + suffix + "\n# can't"
        assert any(g[:2] == ["sudo", "id"] for g in command_groups(command)), command
        check_denied(command.replace('sudo id', 'echo $(id)'), "command substitution")

# A process substitution spanning lines still leaves an adjacent hash literal.
hidden = "cat <(echo 'a\nb')#$(sudo id)"
check_denied(hidden, "command substitution")
assert any("sudo" in word for g in command_groups(hidden) for word in g), hidden

# Quoted delimiters must not be read as loop structure.
for quoted in (
    "for c in echo sudo; do echo ';' done; $c id; echo ';' for z in q ';' do :; done",
    "for c in a; do echo '|'\ndone",
    r"for c in a; do echo \; done; done",
):
    check_denied(quoted, "next to for, do or done")
check_allowed("for v in a b; do echo ';' \"$v\"; done")
"#,
        );
        let output = std::process::Command::new("python3")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
