"""Reject write commands whose spelling would miss the execpolicy prompt prefix.

The caller supplies the shared command tokenizer and canonical prompt prefixes.
Canonical commands proceed to Codex's approval gate; this deny-only hook cannot
issue an approval itself.
"""


def skip_global_options(args, value_flags):
    index = 0
    while index < len(args) and args[index].startswith('-'):
        flag = args[index]
        index += 2 if flag in value_flags else 1
    return args[index:]


def external_write_prefix(tokens, prompt_prefixes):
    tool = os.path.basename(tokens[0])
    args = tokens[1:]
    if tool in ('gh', 'boss'):
        sub = skip_global_options(args, ('-R', '--repo', '--hostname', '--socket-path'))
        if not sub:
            return None
        if tool == 'gh' and sub[0] == 'api':
            flags = ('-X', '--method', '-f', '--raw-field', '-F', '--field', '--input')
            for arg in sub[1:]:
                for flag in flags:
                    if arg == flag or arg.startswith(flag + '=') or (len(flag) == 2 and arg.startswith(flag)):
                        return ['gh', 'api', flag]
        elif len(sub) > 1:
            action = skip_global_options(sub[1:], ('-R', '--repo', '--hostname', '--socket-path'))
            if action and [tool, sub[0], action[0]] in prompt_prefixes:
                return [tool, sub[0], action[0]]
    elif tool in ('git', 'jj'):
        sub = skip_global_options(args, ('-C', '-c', '-R', '--repository', '--git-dir', '--work-tree', '--config', '--config-file'))
        prefix = [tool] + sub[:2 if tool == 'jj' else 1]
        if prefix in prompt_prefixes:
            return prefix
    elif tool in ('curl', 'wget'):
        for prefix in prompt_prefixes:
            if prefix[0] != tool:
                continue
            flag = prefix[1]
            if any(arg == flag or arg.startswith(flag + '=') or (len(flag) == 2 and arg.startswith(flag)) for arg in args):
                return prefix
    return None


def external_write_without_prompt(command, prompt_prefixes):
    for group in command_groups(command):
        tokens = strip_prefixes(without_redirections(list(group)))
        if not tokens:
            continue
        prefix = external_write_prefix(tokens, prompt_prefixes)
        if prefix and tokens[:len(prefix)] != prefix:
            return True
    return False
