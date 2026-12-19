"""Reject write commands whose spelling would miss the execpolicy prompt prefix.

The caller supplies the shared command tokenizer and canonical prompt prefixes.
Canonical commands proceed to Codex's approval gate; this deny-only hook cannot
issue an approval itself.
"""


MAX_NESTED_DEPTH = 8


def skip_global_options(args, value_flags):
    index = 0
    while index < len(args) and args[index].startswith('-'):
        flag = args[index]
        index += 2 if flag in value_flags else 1
    return args[index:]


def matches_flag(arg, flag):
    if arg == flag or arg.startswith(flag + '='):
        return True
    if len(flag) == 2 and arg.startswith('-') and not arg.startswith('--'):
        short = flag[1]
        idx = arg.find(short, 1)
        return idx != -1 and all(c.isalnum() for c in arg[1:idx])
    return False


def option_args(args):
    out = []
    for arg in args:
        if arg == '--':
            break
        out.append(arg)
    return out


def external_write_prefix(tokens, prompt_prefixes):
    tool = os.path.basename(tokens[0])
    args = tokens[1:]
    if tool in ('gh', 'boss'):
        sub = skip_global_options(args, ('-R', '--repo', '--hostname', '--socket-path'))
        if not sub:
            return None
        if tool == 'gh' and sub[0] == 'api':
            flags = ('-X', '--method', '-f', '--raw-field', '-F', '--field', '--input')
            for arg in option_args(sub[1:]):
                for flag in flags:
                    if matches_flag(arg, flag):
                        return ['gh', 'api', flag]
        elif len(sub) > 1:
            action = skip_global_options(sub[1:], ('-R', '--repo', '--hostname', '--socket-path'))
            if action and [tool, sub[0], action[0]] in prompt_prefixes:
                return [tool, sub[0], action[0]]
    elif tool in ('git', 'jj'):
        sub = skip_global_options(
            args,
            (
                '-C',
                '-c',
                '-R',
                '--repository',
                '--git-dir',
                '--work-tree',
                '--config',
                '--config-file',
                '--at-operation',
                '--at-op',
            ),
        )
        prefix = [tool] + sub[:2 if tool == 'jj' else 1]
        if prefix in prompt_prefixes:
            return prefix
    elif tool in ('curl', 'wget'):
        flags_args = option_args(args)
        for prefix in prompt_prefixes:
            if prefix[0] != tool:
                continue
            flag = prefix[1]
            if any(matches_flag(arg, flag) for arg in flags_args):
                return prefix
    return None


def gh_command_is_read_allowed(args, gh_read_allow):
    if not args or all(arg in ('--version', '-h', '--help') for arg in args):
        return True
    sub = skip_global_options(args, ('-R', '--repo', '--hostname'))
    if not sub:
        return True
    if ['gh', sub[0]] in gh_read_allow:
        return True
    if len(sub) > 1:
        action = skip_global_options(sub[1:], ('-R', '--repo', '--hostname'))
        if action and ['gh', sub[0], action[0]] in gh_read_allow:
            return True
    return False


def external_write_without_prompt(command, prompt_prefixes, gh_read_allow=(), nested=False, depth=0):
    if depth > MAX_NESTED_DEPTH:
        return False
    try:
        scan = extract_substitutions(command)
    except ValueError:
        scan = {'out': command, 'subs': []}
    for group in command_groups(scan['out']):
        raw = list(group)
        tokens = strip_prefixes(without_redirections(raw))
        if tokens:
            prefix = external_write_prefix(tokens, prompt_prefixes)
            if prefix and (nested or raw[:len(prefix)] != prefix):
                return True
            if not prefix and os.path.basename(tokens[0]) == 'gh':
                if not gh_command_is_read_allowed(tokens[1:], gh_read_allow):
                    return True
            if os.path.basename(tokens[0]) == 'eval' and len(tokens) > 1:
                if external_write_without_prompt(
                    ' '.join(tokens[1:]), prompt_prefixes, gh_read_allow, nested=True, depth=depth + 1
                ):
                    return True
        bodies, _ = shell_nested_bodies(raw)
        for body in bodies:
            if external_write_without_prompt(body, prompt_prefixes, gh_read_allow, nested=True, depth=depth + 1):
                return True
    for sub in scan['subs']:
        if external_write_without_prompt(sub, prompt_prefixes, gh_read_allow, nested=True, depth=depth + 1):
            return True
    return False
