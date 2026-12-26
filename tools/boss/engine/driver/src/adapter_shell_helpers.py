# Shared shell-inspection, guard-chain, and command-grant helpers embedded into
# driver authorization adapters (`agy/adapter.py`, `kiro/adapter.py`) via
# `guard_python::with_command_tokenizer`.
#
# Expected host-adapter bindings defined before this fragment:
# - `EXPORTED_PATH_VARS`: tuple of engine-provided path variable names
# - `fail_closed(reason)`: fail-closed denial handler (never returns)
# - `command_records`, `command_groups`, `strip_prefixes`, `strip_prefix_offset`,
#   `without_redirections`, `without_redirection_indices`, `expand_env_split_string`,
#   `strip_line_continuations`, `is_ansi_open`, `ANSI`, `ASSIGNMENT_RE`,
#   `STDIN_ARGV_RUNNERS`, `here_string_body`, `shell_nested_bodies` (provided by
#   `with_command_tokenizer`)


def token_literal(group, index):
    return group.literal_chars[index] if index < len(group.literal_chars) else []


def token_segments(group, index):
    segs = getattr(group, "quote_segments", None)
    if segs is None or index >= len(segs):
        return None
    return segs[index]


# Variables whose value bash later executes or evaluates (command hash tables,
# startup files, xtrace prompts, callbacks, option strings). They are denied by
# name wherever they could be written, not by enumerating spellings.
DYNAMIC_NAMES = "CDPATH|BASH_ALIASES|BASH_CMDS|BASH_ENV|PS4|PS0|PROMPT_COMMAND|SHELLOPTS|BASHOPTS"
DYNAMIC_NAME_RE = re.compile(r"(?<![A-Za-z0-9_])(?:%s)(?![A-Za-z0-9_])" % DYNAMIC_NAMES)
DYNAMIC_ASSIGN_RE = re.compile(r"^(?:%s)(?:\[|\+?=)" % DYNAMIC_NAMES)
LITERAL_NAME_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
NAME_BINDERS = {
    "export",
    "declare",
    "typeset",
    "local",
    "readonly",
    "unset",
    "read",
    "getopts",
    "mapfile",
    "readarray",
}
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
        a.startswith("-") and not a.startswith("--") and "n" in a for a in args
    ):
        fail_closed("namerefs cannot be inspected")
    if program == "set" and any(
        "xtrace" in a or (a.startswith("-") and not a.startswith("--") and "x" in a) for a in args
    ):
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
    return "".join(masked), expanded


def expanding_body_substitutes(body):
    # Quote characters mean nothing inside an unquoted heredoc: only a
    # backslash escape protects a `$(` or backtick from bash.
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
    quote, escaped, skip, comment = None, False, False, False
    for index, char in enumerate(masked):
        if comment:
            if char == chr(10):
                comment = False
            continue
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
        elif (
            quote is None
            and char == "#"
            and (index == 0 or masked[index - 1].isspace() or masked[index - 1] in ";|&()<>")
        ):
            slashes = 0
            j = index - 2
            while j >= 0 and masked[j] == chr(92):
                slashes += 1
                j -= 1
            escaped_space = index > 0 and masked[index - 1].isspace() and slashes % 2 == 1
            if not escaped_space:
                comment = True
                continue
        if quote != chr(39) and (char == chr(96) or masked[index : index + 2] == "$("):
            return True
    return False


SHELL_NOEXEC_AND_LITERAL_FOR_FLAG = "shell_noexec_and_literal_for"
MAX_FOR_ITEMS = 32
MAX_TOTAL_FOR_EXPANSIONS = 32
MAX_FOR_DEPTH = 1
_SAFE_BARE_CHAR_RE = re.compile(r"^[A-Za-z0-9_./:@=,+%-]$")
_SAFE_UNQUOTED_CHAR_RE = re.compile(r"^[A-Za-z0-9_./:@=,+%${}*?\[\]~-]$")
_REDIR_TOKEN_RE = re.compile(r"^((?:[0-9]+|&)?(?:>\||>>?|<>|<<<|<<-?|<))(.*)$")
_UNQUOTED_REDIR_OP_RE = re.compile(r">(?:\||>|&(?:[0-9]+|-)?)?|<(?:<<|<-|<|>|&(?:[0-9]+|-)?)?")


def _is_unquoted_keyword(group, word, index=0):
    if index >= len(group) or group[index] != word:
        return False
    lit = token_literal(group, index)
    return len(lit) == len(word) and all(flag is False for flag in lit)


def _check_for_var_name(name, lit):
    if len(lit) != len(name) or any(flag is not False for flag in lit):
        fail_closed(
            "for loop variable name must be a plain unquoted identifier; "
            "use for NAME in word1 word2; do ...; done or run the commands separately"
        )
    if not LITERAL_NAME_RE.fullmatch(name):
        fail_closed(
            "for loop variable name %r must be a plain identifier; "
            "use for NAME in word1 word2; do ...; done or run the commands separately" % (name,)
        )
    if DYNAMIC_NAME_RE.fullmatch(name) or name in EXPORTED_PATH_VARS or name == "IFS":
        fail_closed(
            "for loop variable %r cannot shadow IFS or a dynamic or engine-provided path variable; "
            "pick a different name or run the commands separately" % (name,)
        )


def _check_for_word_literal(word, lit):
    if len(lit) != len(word):
        fail_closed(
            "for loop word list syntax could not be verified cleanly; "
            "list literal words explicitly or run the commands separately"
        )
    for ch_idx, (ch, flag) in enumerate(zip(word, lit)):
        if flag is not True and ch in ("$", chr(96)):
            fail_closed(
                "for loop word list allows only literal words (no variables or substitutions); "
                "list the values explicitly or run the commands separately"
            )
        if flag is False and (ch in ("*", "?", "[", "{") or (ch_idx == 0 and ch == "~")):
            fail_closed(
                "for loop word list allows only literal words (no globs, brace expansions, or tilde); "
                "list the values explicitly or run the commands separately"
            )


def _emit_token_parts(parts):
    if not parts:
        return "''"
    chunks = []
    for text, kind in parts:
        if chunks and chunks[-1][1] == kind:
            chunks[-1][0].append(text)
        else:
            chunks.append([[text], kind])
    out = []
    for chars, kind in chunks:
        segment = "".join(chars)
        if not segment:
            continue
        if kind == "raw":
            out.append(segment)
        elif kind is True:
            if all(_SAFE_BARE_CHAR_RE.match(ch) for ch in segment):
                out.append(segment)
            else:
                out.append("'" + segment.replace("'", "'\\''") + "'")
        elif kind == "d":
            out.append(
                '"'
                + segment.replace("\\", "\\\\").replace('"', '\\"').replace(chr(96), "\\" + chr(96))
                + '"'
            )
        else:
            buf = []
            seg_index = 0
            while seg_index < len(segment):
                ch = segment[seg_index]
                if _SAFE_UNQUOTED_CHAR_RE.match(ch):
                    buf.append(ch)
                    seg_index += 1
                    continue
                redir_match = _UNQUOTED_REDIR_OP_RE.match(segment, seg_index)
                if redir_match:
                    if buf:
                        out.append("".join(buf))
                        buf = []
                    out.append(redir_match.group(0))
                    seg_index = redir_match.end()
                    continue
                if buf:
                    out.append("".join(buf))
                    buf = []
                out.append("'" + ch.replace("'", "'\\''") + "'")
                seg_index += 1
            if buf:
                out.append("".join(buf))
    return "".join(out) if out else "''"


def _expand_for_token_parts(token, lit, var_name, value, ifs_modified=False, segs=None):
    if var_name is None:
        return [(ch, flag) for ch, flag in zip(token, lit)]
    if segs is None or len(segs) != len(token):
        fail_closed(
            "for loop token quote segments could not be verified cleanly; "
            "run the commands separately"
        )
    parts = []
    index = 0
    while index < len(token):
        ch = token[index]
        flag = lit[index]
        if ch == "$" and flag is not True:
            if index + 1 < len(token) and token[index + 1] == "{":
                close = token.find("}", index + 2)
                if close != -1:
                    inner = token[index + 2 : close]
                    if inner == var_name:
                        if flag is False:
                            if value == "":
                                fail_closed(
                                    "unquoted $%s in for loop expands to an empty value and would be dropped by bash; "
                                    'quote it as "$%s" or remove the empty word'
                                    % (var_name, var_name)
                                )
                            if ifs_modified:
                                fail_closed(
                                    "unquoted $%s in for loop cannot be inspected when IFS is modified; "
                                    'quote it as "$%s" or avoid changing IFS'
                                    % (var_name, var_name)
                                )
                            if any(c.isspace() or c in "*?[" for c in value):
                                fail_closed(
                                    "unquoted $%s in for loop would word-split or glob-expand value %r; "
                                    'quote it as "$%s" or avoid whitespace/glob characters'
                                    % (var_name, value, var_name)
                                )
                        parts.append((value, True))
                        index = close + 1
                        continue
                    if re.search(r"(?<![A-Za-z0-9_])" + re.escape(var_name) + r"(?![A-Za-z0-9_])", inner):
                        fail_closed(
                            "unsupported parameter expansion of loop variable %s; "
                            "use plain $%s or ${%s}, or run the commands separately"
                            % (var_name, var_name, var_name)
                        )
            else:
                seg = segs[index]
                name_end = index + 1
                while name_end < len(token) and segs[name_end] == seg:
                    name_end += 1
                match = re.match(r"[A-Za-z_][A-Za-z0-9_]*", token[index + 1 : name_end])
                if match and match.group(0) == var_name:
                    if flag is False:
                        if value == "":
                            fail_closed(
                                "unquoted $%s in for loop expands to an empty value and would be dropped by bash; "
                                'quote it as "$%s" or remove the empty word'
                                % (var_name, var_name)
                            )
                        if ifs_modified:
                            fail_closed(
                                "unquoted $%s in for loop cannot be inspected when IFS is modified; "
                                'quote it as "$%s" or avoid changing IFS'
                                % (var_name, var_name)
                            )
                        if any(c.isspace() or c in "*?[" for c in value):
                            fail_closed(
                                "unquoted $%s in for loop would word-split or glob-expand value %r; "
                                'quote it as "$%s" or avoid whitespace/glob characters'
                                % (var_name, value, var_name)
                            )
                    parts.append((value, True))
                    index += 1 + len(var_name)
                    continue
        parts.append((ch, flag))
        index += 1
    return parts


def _emit_expanded_group(group, var_name=None, value=None, ifs_modified=False):
    tokens = list(group)
    rendered = []
    index = 0
    while index < len(tokens):
        token = tokens[index]
        lit = token_literal(group, index)
        segs = token_segments(group, index)
        if len(lit) != len(token):
            fail_closed(
                "for loop token syntax could not be verified cleanly; "
                "run the commands separately"
            )
        if var_name is not None and (segs is None or len(segs) != len(token)):
            fail_closed(
                "for loop token quote segments could not be verified cleanly; "
                "run the commands separately"
            )
        match = _REDIR_TOKEN_RE.match(token)
        if match:
            op, attached = match.group(1), match.group(2)
            op_pos = max(op.rfind(">"), op.rfind("<"))
            if op_pos != -1 and lit[op_pos] is False:
                if attached == "":
                    rendered.append(op)
                    if index + 1 < len(tokens):
                        next_tok = tokens[index + 1]
                        next_lit = token_literal(group, index + 1)
                        next_segs = token_segments(group, index + 1)
                        if len(next_lit) != len(next_tok):
                            fail_closed(
                                "for loop redirection syntax could not be verified cleanly; "
                                "run the commands separately"
                            )
                        if var_name is not None and (next_segs is None or len(next_segs) != len(next_tok)):
                            fail_closed(
                                "for loop redirection quote segments could not be verified cleanly; "
                                "run the commands separately"
                            )
                        rendered.append(
                            _emit_token_parts(
                                _expand_for_token_parts(
                                    next_tok, next_lit, var_name, value, ifs_modified, next_segs
                                )
                            )
                        )
                        index += 2
                        continue
                    index += 1
                    continue
                if attached == "&" and index + 1 < len(tokens):
                    next_tok = tokens[index + 1]
                    next_lit = token_literal(group, index + 1)
                    next_segs = token_segments(group, index + 1)
                    if len(next_lit) != len(next_tok):
                        fail_closed(
                            "for loop redirection syntax could not be verified cleanly; "
                            "run the commands separately"
                        )
                    if var_name is not None and (next_segs is None or len(next_segs) != len(next_tok)):
                        fail_closed(
                            "for loop redirection quote segments could not be verified cleanly; "
                            "run the commands separately"
                        )
                    rendered.append(
                        op
                        + "&"
                        + _emit_token_parts(
                            _expand_for_token_parts(
                                next_tok, next_lit, var_name, value, ifs_modified, next_segs
                            )
                        )
                    )
                    index += 2
                    continue
                if re.fullmatch(r"&(?:[0-9]+|-)", attached):
                    rendered.append(token)
                    index += 1
                    continue
                op_len = len(op)
                parts = [(op, "raw")] + _expand_for_token_parts(
                    attached,
                    lit[op_len:],
                    var_name,
                    value,
                    ifs_modified,
                    segs[op_len:] if segs is not None else None,
                )
                rendered.append(_emit_token_parts(parts))
                index += 1
                continue
        rendered.append(
            _emit_token_parts(_expand_for_token_parts(token, lit, var_name, value, ifs_modified, segs))
        )
        index += 1
    return " ".join(rendered)


def _body_reassigns_var(body_groups, var_name):
    var_word_re = re.compile(r"(?<![A-Za-z0-9_])" + re.escape(var_name) + r"(?![A-Za-z0-9_])")
    for group in body_groups:
        tokens = without_redirections(list(group))
        for tok in tokens:
            if ANY_ASSIGN_RE.match(tok) or SUBSCRIPT_ASSIGN_RE.match(tok):
                lhs = tok.split("=", 1)[0].split("[", 1)[0].rstrip("+")
                if lhs == var_name:
                    return True
            else:
                break
        rest = strip_prefixes(group)
        if not rest:
            continue
        program = os.path.basename(rest[0])
        args = rest[1:]
        if program in NAME_BINDERS:
            for arg in args:
                if arg.startswith("-"):
                    continue
                lhs = arg.split("=", 1)[0].split("[", 1)[0].rstrip("+")
                if lhs == var_name:
                    return True
        elif program == "printf":
            for idx, arg in enumerate(args):
                if arg == "-v" and idx + 1 < len(args) and args[idx + 1] == var_name:
                    return True
                if arg.startswith("-v") and arg[2:] == var_name:
                    return True
        elif program == "wait":
            for idx, arg in enumerate(args):
                if arg == "--":
                    break
                if arg in ("-p", "--pid") and idx + 1 < len(args) and args[idx + 1] == var_name:
                    return True
                if arg == "--pid=" + var_name:
                    return True
                if arg.startswith("-") and not arg.startswith("--") and "p" in arg[1:]:
                    p_pos = arg.index("p", 1)
                    attached = arg[p_pos + 1 :]
                    if attached == var_name or (not attached and idx + 1 < len(args) and args[idx + 1] == var_name):
                        return True
        elif program in ("let", "((") and any(var_word_re.search(arg) for arg in args):
            return True
    return False


def _slice_group(group, start):
    sliced = CommandGroup(
        list(group[start:]),
        body=getattr(group, "body", ""),
        boundary=getattr(group, "boundary", None),
        error=getattr(group, "error", None),
        literal_chars=list(group.literal_chars[start:]) if start <= len(group.literal_chars) else [],
        quote_segments=list(group.quote_segments[start:]) if group.quote_segments is not None else None,
    )
    sliced.pipe_sources = list(getattr(group, "pipe_sources", None) or [])
    return sliced


def _parse_for_block(records, start, for_depth):
    if for_depth >= MAX_FOR_DEPTH:
        fail_closed(
            "nested for loops cannot be inspected (max depth %d); "
            "flatten to a single-level for NAME in word1 word2; do ...; done or run the commands separately"
            % (MAX_FOR_DEPTH,)
        )
    header = records[start]
    if getattr(header, "quote_segments", None) is None:
        fail_closed(
            "for loop syntax could not be verified cleanly; "
            "run the commands separately"
        )
    if getattr(header, "body", ""):
        fail_closed(
            "heredocs on a for loop header cannot be inspected; "
            "run the heredoc and the for loop as separate commands"
        )
    if len(header) < 2:
        fail_closed(
            "malformed for loop cannot be inspected; "
            "use for NAME in word1 word2; do ...; done or run the commands separately"
        )
    var_name = header[1]
    _check_for_var_name(var_name, token_literal(header, 1))
    if len(header) < 3 or not _is_unquoted_keyword(header, "in", 2):
        fail_closed(
            "for loop must use an explicit literal word list (for NAME in word1 word2; do ...; done); "
            "run the commands separately instead"
        )
    words = []
    for idx in range(3, len(header)):
        tok = header[idx]
        lit = token_literal(header, idx)
        if _REDIR_TOKEN_RE.match(tok):
            op_pos = max(tok.rfind(">"), tok.rfind("<"))
            if op_pos != -1 and op_pos < len(lit) and lit[op_pos] is False:
                fail_closed(
                    "redirections on for/done cannot be inspected; "
                    "move redirections onto the command inside the loop body"
                )
        _check_for_word_literal(tok, lit)
        words.append(tok)
    if not words:
        fail_closed(
            "for loop word list is empty; "
            "list literal words (for NAME in word1 word2; do ...; done) or omit the loop"
        )
    if len(words) > MAX_FOR_ITEMS:
        fail_closed(
            "for loop word list exceeds the maximum of %d items; "
            "split it into smaller lists or run the commands separately" % (MAX_FOR_ITEMS,)
        )
    # Require `;` or newline boundary after header, followed by `do`.
    cursor = start + 1
    if cursor >= len(records) or records[cursor].boundary != ";":
        fail_closed(
            "malformed for loop cannot be inspected; "
            "use for NAME in word1 word2; do ...; done or run the commands separately"
        )
    cursor += 1
    if cursor >= len(records) or not records[cursor] or not _is_unquoted_keyword(records[cursor], "do", 0):
        fail_closed(
            "for loop is missing 'do'; "
            "use for NAME in word1 word2; do ...; done or run the commands separately"
        )
    body_records = []
    first_do = records[cursor]
    if len(first_do) > 1:
        if _is_unquoted_keyword(first_do, "for", 1):
            fail_closed(
                "nested for loops cannot be inspected (max depth %d); "
                "flatten to a single-level for NAME in word1 word2; do ...; done or run the commands separately"
                % (MAX_FOR_DEPTH,)
            )
        if getattr(first_do, "body", ""):
            fail_closed(
                "heredocs inside a for loop cannot be inspected; "
                "run the heredoc and the for loop as separate commands"
            )
        if getattr(first_do, "quote_segments", None) is None:
            fail_closed(
                "for loop body syntax could not be verified cleanly; "
                "run the commands separately"
            )
        body_records.append(_slice_group(first_do, 1))
    cursor += 1
    done_index = None
    while cursor < len(records):
        rec = records[cursor]
        if rec and _is_unquoted_keyword(rec, "for", 0):
            fail_closed(
                "nested for loops cannot be inspected (max depth %d); "
                "flatten to a single-level for NAME in word1 word2; do ...; done or run the commands separately"
                % (MAX_FOR_DEPTH,)
            )
        if rec and _is_unquoted_keyword(rec, "done", 0):
            if len(rec) > 1:
                fail_closed(
                    "redirections on for/done cannot be inspected; "
                    "move redirections onto the command inside the loop body"
                )
            done_index = cursor
            break
        if rec and getattr(rec, "body", ""):
            fail_closed(
                "heredocs inside a for loop cannot be inspected; "
                "run the heredoc and the for loop as separate commands"
            )
        if rec and getattr(rec, "quote_segments", None) is None:
            fail_closed(
                "for loop body syntax could not be verified cleanly; "
                "run the commands separately"
            )
        body_records.append(rec)
        cursor += 1
    if done_index is None:
        fail_closed(
            "unclosed for loop cannot be inspected; "
            "add matching done or run the commands separately"
        )
    body_groups = [rec for rec in body_records if rec]
    if not body_groups:
        fail_closed(
            "for loop body is empty; "
            "use for NAME in word1 word2; do ...; done or omit the loop"
        )
    for rec_idx in range(len(body_records) - 1):
        if (
            not body_records[rec_idx]
            and body_records[rec_idx].boundary == "("
            and not body_records[rec_idx + 1]
            and body_records[rec_idx + 1].boundary == "("
        ):
            fail_closed(
                "arithmetic evaluation (( )) inside a for loop body cannot be inspected; "
                "run the commands separately instead"
            )
    if _body_reassigns_var(body_groups, var_name):
        fail_closed(
            "for loop body reassigns loop variable %s and cannot be inspected; "
            "keep the loop variable read-only or run the commands separately" % (var_name,)
        )
    # Trim leading/trailing `;` separators from body_records.
    while body_records and not body_records[0] and body_records[0].boundary == ";":
        body_records.pop(0)
    while body_records and not body_records[-1] and body_records[-1].boundary == ";":
        body_records.pop()
    return var_name, words, body_records, done_index + 1


def expand_for_loops(command, for_depth=0):
    if feature_flag_disabled(SHELL_NOEXEC_AND_LITERAL_FOR_FLAG):
        return command, False
    records = command_records(command)
    if any(rec.error for rec in records):
        return command, False
    if not any(rec and _is_unquoted_keyword(rec, "for", 0) for rec in records):
        return command, False
    if any(getattr(rec, "body", "") or getattr(rec, "body_span", None) for rec in records):
        fail_closed(
            "heredocs cannot be combined with a for loop; "
            "run the heredoc and the for loop as separate commands"
        )
    ifs_modified = _body_reassigns_var([rec for rec in records if rec], "IFS")
    # Check pipes immediately before/after a for loop and expand each loop
    # block into a flat `;`-separated sequence so every guard inspects every
    # iteration with the same rules as if written out.
    pieces = []
    total_expansions = 0
    index = 0
    last_boundary = None
    while index < len(records):
        rec = records[index]
        if rec and _is_unquoted_keyword(rec, "for", 0):
            if last_boundary == "|":
                fail_closed(
                    "piping directly into or out of a for loop cannot be inspected; "
                    "move the pipe inside the loop body or run the commands separately"
                )
            var_name, words, body_records, next_index = _parse_for_block(records, index, for_depth)
            if not ifs_modified and _body_reassigns_var([r for r in body_records if r], "IFS"):
                ifs_modified = True
            total_expansions += len(words)
            if total_expansions > MAX_TOTAL_FOR_EXPANSIONS:
                fail_closed(
                    "for loops exceed the maximum of %d total expansions; "
                    "split them into smaller commands" % (MAX_TOTAL_FOR_EXPANSIONS,)
                )
            if next_index < len(records) and records[next_index].boundary == "|":
                fail_closed(
                    "piping directly into or out of a for loop cannot be inspected; "
                    "move the pipe inside the loop body or run the commands separately"
                )
            expanded_iterations = []
            for value in words:
                iter_pieces = ["%s=%s ;" % (var_name, shlex.quote(value))]
                for body_rec in body_records:
                    if body_rec:
                        iter_pieces.append(_emit_expanded_group(body_rec, var_name, value, ifs_modified))
                    elif body_rec.boundary:
                        iter_pieces.append(body_rec.boundary)
                expanded_iterations.append(" ".join(iter_pieces))
            pieces.append(" ; ".join(expanded_iterations))
            index = next_index
            last_boundary = None
        elif rec:
            pieces.append(_emit_expanded_group(rec, ifs_modified=ifs_modified))
            index += 1
            last_boundary = None
        else:
            if rec.boundary:
                if pieces and pieces[-1] == rec.boundary and rec.boundary in ("(", ")"):
                    pieces[-1] += rec.boundary
                else:
                    pieces.append(rec.boundary)
                last_boundary = rec.boundary
            index += 1
    return " ".join(pieces), True


def inspected_commands(command, depth=0, for_depth=0):
    if depth > 4:
        fail_closed("shell nesting exceeds the inspected depth")
    if any(group.error for group in command_records(command)):
        fail_closed("incomplete shell syntax cannot be inspected")
    if has_substitution(command):
        fail_closed("command substitution is structurally denied")
    reject_dynamic_text(command)
    flattened, expanded_for = expand_for_loops(command, for_depth=for_depth)
    if expanded_for:
        yield from inspected_commands(flattened, depth, for_depth=for_depth + 1)
        return
    yield command
    for group in command_groups(command):
        for body in nested_shell_bodies(group):
            yield from inspected_commands(body, depth + 1, for_depth=for_depth)


def iter_groups(command):
    for body in inspected_commands(command):
        yield from command_groups(body)


def basename_of(group):
    rest = strip_prefixes(group)
    if not rest:
        return ""
    return os.path.basename(rest[0])


def has_redirect(command):
    try:
        lexer = shlex.shlex(command, posix=False, punctuation_chars="><|")
        lexer.whitespace_split = True
        tokens = list(lexer)
    except ValueError:
        # Fail closed when shlex cannot tokenize the command (e.g. unclosed quotes).
        return True
    for index, token in enumerate(tokens):
        if token in (">", ">>", ">|", "<>"):
            target = tokens[index + 1] if index + 1 < len(tokens) else ""
            if target.strip(chr(34) + chr(39)) != "/dev/null" and not re.fullmatch(r"&(?:[0-9]+|-)", target):
                return True
    return False


STDIN_ARGV_RUNNERS = {"xargs", "parallel"}


def stdin_argv_program(group):
    normalized = without_redirections(group)
    rest = strip_prefixes(group)
    prefixes = normalized[: len(normalized) - len(rest)] if rest else normalized
    if any(os.path.basename(token) in STDIN_ARGV_RUNNERS for token in prefixes if not ASSIGNMENT_RE.match(token)):
        return os.path.basename(rest[0]) if rest else "echo"
    if rest and os.path.basename(rest[0]) in STDIN_ARGV_RUNNERS:
        inner, index = rest[1:], 0
        while index < len(inner) and inner[index].startswith("-"):
            option = inner[index]
            index += 1
            if option == "--":
                break
        return os.path.basename(inner[index]) if index < len(inner) else "echo"
    return None


# Resolve the exact environment inherited from the worker at spawn.
# Commands cannot rebind these variables and use the trusted resolution.
# Every name substituted from the inherited environment is rebound-protected:
# assignments, binding builtins, printf -v, env/exec unbinding, coproc/wait -p,
# subscripted assignments, non-plain ${...}, and arithmetic / `[[ ]]` in a
# command that also expands one.
TRUSTED_PATH_VARS = EXPORTED_PATH_VARS
TRUSTED_NAMES = "|".join(TRUSTED_PATH_VARS)
TRUSTED_VAR_RE = re.compile(r"\$(?:(%s)\b|\{(%s)\})" % (TRUSTED_NAMES, TRUSTED_NAMES))
TRUSTED_VAR_ASSIGN_RE = re.compile(r"^(?:%s)(?:\+?=|\[)" % TRUSTED_NAMES)
TRUSTED_NAME_IN_TOKEN_RE = re.compile(r"(?<![A-Za-z0-9_])(?:%s)(?![A-Za-z0-9_])" % TRUSTED_NAMES)
# Builtins that bind or unbind variables by name. Their name arguments can be
# spelled indirectly (brace expansion, namerefs, "$name"), so with a trusted
# variable in play they are denied whatever their arguments look like.
BINDING_BUILTINS = {
    "export",
    "declare",
    "typeset",
    "local",
    "readonly",
    "unset",
    "read",
    "getopts",
    "mapfile",
    "readarray",
    "let",
}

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
    prefix = normalized[: len(normalized) - len(rest)] if rest else list(normalized)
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
    # compose the name) may assign it; inherited-env expansion would then
    # substitute the stale inherited value. Names outside such contexts,
    # including quoted message text and search patterns, are plain data.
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
        assigned = list(normalized[: len(normalized) - len(rest)] if rest else normalized)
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


def vcs_mutation(rest):
    if not rest:
        return False
    program = os.path.basename(rest[0])
    value_flags = {
        "-C",
        "-c",
        "-R",
        "--repo",
        "--repository",
        "--hostname",
        "-H",
        "--git-dir",
        "--work-tree",
        "--config",
        "--config-file",
        "--at-operation",
    }
    index = 1
    while index < len(rest) and rest[index].startswith("-"):
        index += 2 if rest[index] in value_flags else 1
    args = rest[index:]
    if not args:
        return False
    if program == "git":
        return args[0] in {
            "reset",
            "apply",
            "checkout",
            "restore",
            "commit",
            "stash",
            "clean",
            "merge",
            "rebase",
            "cherry-pick",
            "revert",
            "add",
            "rm",
            "mv",
            "push",
        }
    if program == "jj":
        if args[0] == "file":
            # `jj file show`/`list`/`annotate` are read-only; track/untrack/chmod
            # and any unrecognized subcommand mutate repository state.
            return len(args) < 2 or args[1] not in {"show", "list", "annotate"}
        return args[0] in {
            "new",
            "describe",
            "squash",
            "restore",
            "abandon",
            "edit",
            "rebase",
            "commit",
            "split",
            "sparse",
            "undo",
            "revert",
            "bookmark",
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
        if token == "--recursive" or token == "-r" or token == "-R":
            return True
        if token.startswith("-") and not token.startswith("--") and "r" in token.lower():
            return True
    return False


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
    return (
        len(args) >= 2
        and SED_RANGE_RE.fullmatch(args[1]) is not None
        and not any(a.startswith("-") for a in args[2:])
    )


def guard_applies(matcher, canonical_name):
    if matcher in ("*", ".*", ""):
        return True
    if matcher == "Bash":
        return canonical_name == "Bash"
    return matcher == canonical_name


def run_bounded(argv, new_session=True, **kwargs):
    data = kwargs.pop("input", None)
    timeout = kwargs.pop("timeout")
    inherit_stdin = kwargs.pop("inherit_stdin", False)
    kwargs.pop("capture_output", None)
    # When running under a Rust startup probe (`new_session=False`), keep
    # descendants in the probe's process group so its outer deadline kills a
    # hung forwarder or guard cleanly.
    child = subprocess.Popen(
        argv,
        stdin=None if inherit_stdin else subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=new_session,
        **kwargs,
    )
    try:
        if inherit_stdin:
            stdout, stderr = child.communicate(timeout=timeout)
        else:
            stdout, stderr = child.communicate(data, timeout=timeout)
    except subprocess.TimeoutExpired:
        os.killpg(child.pid if new_session else os.getpgrp(), signal.SIGKILL)
        try:
            child.communicate(timeout=2)
        except subprocess.TimeoutExpired:
            # A descendant may have escaped the killed process group while
            # retaining these pipes. Do not wait for that descendant's EOF.
            child.stdout.close()
            child.stderr.close()
        raise
    return subprocess.CompletedProcess(argv, child.returncode, stdout, stderr)


def run_guards_shared(policy, canonical, on_deny, on_rewrite, new_session=True, rewrites=0, synthetic=False):
    import time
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
            run_guards_shared(
                policy,
                nested,
                on_deny,
                on_rewrite,
                new_session=new_session,
                rewrites=rewrites,
                synthetic=True,
            )
    guards = policy.get("guards")
    if not isinstance(guards, list) or not guards:
        fail_closed("authorization policy guards must be a nonempty array")
    canonical_name = canonical.get("tool_name")
    for guard_index, guard in enumerate(guards):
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
            guard_input["tool_input"] = dict(
                canonical["tool_input"],
                command=" ; ".join(commands + [canonical["tool_input"]["command"]]),
            )
        started = time.monotonic()
        guard_name = guard.get("name", "guard-%s" % guard_index)

        def denied(outcome, reason, callback=fail_closed):
            if policy.get("diagnostics"):
                # The plugin redacts credentials before forwarding this line.
                sys.stderr.write("Boss PreToolUse denial " + json.dumps({
                    "guard": guard_name, "outcome": outcome,
                    "duration_ms": round((time.monotonic() - started) * 1000),
                    "call_id": canonical.get("tool_use_id"), "reason": str(reason),
                }) + "\n")
            callback("%s: %s" % (guard_name, reason) if policy.get("diagnostics") else reason)

        try:
            result = run_bounded(
                ["/bin/sh", "-c", command],
                new_session=new_session,
                input=json.dumps(guard_input),
                capture_output=True,
                text=True,
                timeout=guard.get("timeout_sec", 30),
            )
        except subprocess.TimeoutExpired:
            denied("timeout", "guard timed out after %s seconds" % guard.get("timeout_sec", 30))
        except Exception as exc:
            denied("crash", "guard failed to execute: %s" % type(exc).__name__)
        if result.stderr:
            sys.stderr.write(result.stderr)
            if not result.stderr.endswith("\n"):
                sys.stderr.write("\n")
        if result.returncode != 0:
            reason = result.stderr.strip()
            try:
                failure = json.loads(result.stdout)
                hook = failure.get("hookSpecificOutput", {})
                reason = failure.get("reason") or hook.get("permissionDecisionReason") or failure.get("stopReason") or reason
            except (ValueError, AttributeError):
                pass
            denied("crash" if result.returncode < 0 else "exit_code",
                   "guard exited nonzero or by signal: %s%s" %
                   (result.returncode, ": " + str(reason) if reason else " (no reason supplied)"))
        raw = result.stdout.strip()
        try:
            decision_obj = json.loads(raw) if raw else None
        except Exception:
            denied("invalid_response", "guard produced non-JSON stdout (exit=%s): %r" % (result.returncode, raw[:500]))
        if not isinstance(decision_obj, dict):
            denied("invalid_response", "guard produced no decision object (exit=%s)" % (result.returncode,))
        hook = decision_obj.get("hookSpecificOutput", {})
        if not isinstance(hook, dict):
            denied("invalid_response", "guard hookSpecificOutput is not an object")
        decision = decision_obj.get("decision", hook.get("permissionDecision"))
        rewrite = hook.get("updatedInput", decision_obj.get("updatedInput", decision_obj.get("overwrite")))
        reason = decision_obj.get("reason") or hook.get("permissionDecisionReason")
        if decision in ("block", "deny"):
            denied("structured_denial", reason or "guard denied the tool call without a reason", on_deny)
        if rewrite is not None:
            if decision in (None, "approve", "allow"):
                decision = "approve"
            else:
                rewrite = None
        if decision in ("approve", "allow"):
            if rewrite is not None:
                if on_rewrite(policy, canonical, rewrite, reason, rewrites, synthetic):
                    return
            continue
        denied("invalid_response", "guard emitted unrecognised decision %r (exit=%s)" % (decision, result.returncode))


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


def resolved_words_with(group, count, expand_token):
    # The first `count` words of a simple command as bash passes them, with
    # the engine-provided path variables resolved via `expand_token`. None when
    # there are fewer words, or a word's quoting cannot be followed. A
    # single-quoted or escaped `$` is text and stays; so does an expansion of
    # any other variable.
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
            token = expand_token(token, token_literal(group, index), segments)
        words.append(token)
    return words


def command_grant_covers_with(command, grants, expand_token):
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
        wanted = resolved_words_with(prefix, len(without_redirection_indices(prefix)), expand_token)
        if not wanted or any("$" in word for word in wanted):
            continue
        if resolved_words_with(group, len(wanted), expand_token) == wanted:
            return True
    return False
