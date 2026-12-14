# -- Third boundary: no workspace edits while a Bazel command holds the workspace lock --

import fcntl
import getpass
import hashlib
import struct

BAZEL_CONCURRENT_EDIT_FLAG = "bazel_concurrent_edit_guard"
BAZEL_WORKSPACE_MARKERS = ("MODULE.bazel", "WORKSPACE.bazel", "WORKSPACE", "REPO.bazel")
BAZEL_IGNORED_DOTDIRS = frozenset((".jj", ".git", ".claude", ".agy", ".grok", ".kiro"))

BAZEL_LOCK_RECOVERY = (
    "Blocked: a Bazel command is still running in workspace %(workspace)s "
    "(%(holder)s), so %(action)s on %(target)s is refused. Modifying, formatting, "
    "or rewriting workspace files while Bazel is hashing and uploading inputs "
    "streams newer bytes under a stale digest and fails remote builds with "
    "REMOTE_ERROR. Wait for the running Bazel command to finish, or cancel/kill "
    "it first, before editing files in this workspace."
)

JJ_GLOBAL_VALUE_FLAGS = frozenset((
    "-R", "--repository", "--at-op", "--at-operation", "--color", "--config", "--config-file",
))
JJ_WORKING_COPY_MUTATING_SUBCOMMANDS = frozenset((
    "restore", "rebase", "squash", "split", "edit", "new", "abandon", "undo",
    "absorb", "revert", "backout", "simplify-parents", "parallelize",
))
GIT_GLOBAL_VALUE_FLAGS = frozenset(("-C", "-c", "--git-dir", "--work-tree", "--namespace"))
GIT_WORKING_COPY_MUTATING_SUBCOMMANDS = frozenset((
    "checkout", "switch", "reset", "restore", "clean", "stash", "merge",
    "rebase", "cherry-pick", "revert", "am", "apply",
))
CUBE_WORKSPACE_MUTATING_SUBCOMMANDS = frozenset(("rebase", "local-rebase", "goto", "reset"))
FORMATTER_PROGRAMS = frozenset(("rustfmt", "gofmt", "swiftformat", "buildifier", "oxfmt", "prettier"))
FORMATTER_CHECK_ONLY_FLAGS = frozenset(("--check", "-l", "--diff", "-n", "--dry-run", "--mode=check", "-mode=check"))
DIRECT_FILE_MUTATING_PROGRAMS = frozenset(("rm", "unlink", "rmdir", "touch", "truncate", "tee"))


def _bazel_edit_guard_enabled(data_dir):
    flags_path = os.environ.get("BOSS_FEATURE_FLAGS_PATH", "").strip()
    if not flags_path:
        flags_path = os.path.join(data_dir, "feature-flags.toml")
    try:
        if not os.path.isfile(flags_path) or os.path.getsize(flags_path) > 65536:
            return True
        with open(flags_path, "r", encoding="utf-8", errors="replace") as handle:
            for raw_line in handle:
                line = raw_line.split("#", 1)[0].strip()
                match = re.match(r"^([A-Za-z0-9_]+)\s*=\s*(true|false)$", line)
                if match and match.group(1) == BAZEL_CONCURRENT_EDIT_FLAG:
                    return match.group(2) == "true"
    except OSError:
        return True
    return True


def _sed_is_in_place(args):
    for token in args:
        if token == "--":
            break
        if token == "-i" or token == "--in-place" or token.startswith("--in-place="):
            return True
        if token.startswith("-i") and not token.startswith("--"):
            return True
        if token.startswith("-") and not token.startswith("--") and "i" in token[1:]:
            return True
    return False


def _sed_target_operands(args):
    targets = []
    skip_next = False
    has_explicit_script = False
    after_double_dash = False
    positionals = []
    i = 0
    while i < len(args):
        token = args[i]
        i += 1
        if skip_next:
            skip_next = False
            continue
        if after_double_dash:
            positionals.append(token)
            continue
        if token == "--":
            after_double_dash = True
            continue
        if token in ("-e", "-f", "--expression", "--file"):
            has_explicit_script = True
            skip_next = True
            continue
        if token.startswith(("-e", "-f")) and len(token) > 2 and not token.startswith("--"):
            has_explicit_script = True
            continue
        if token.startswith(("--expression=", "--file=")):
            has_explicit_script = True
            continue
        if token == "-i" and i < len(args) and not args[i].startswith("-") and len(args) - i >= 2:
            # BSD/macOS `sed -i '' expr file`: an empty backup extension is separate.
            if args[i] == "" or args[i].startswith("."):
                i += 1
            continue
        if token.startswith("-"):
            continue
        positionals.append(token)
    targets.extend(positionals if has_explicit_script else positionals[1:])
    return targets


def _perl_is_in_place(args):
    for token in args:
        if token in ("--", "-e", "-E"):
            break
        if token.startswith("-") and not token.startswith("--") and "i" in token[1:]:
            return True
    return False


def _perl_target_operands(args):
    targets = []
    skip_next = False
    after_double_dash = False
    for token in args:
        if skip_next:
            skip_next = False
            continue
        if after_double_dash:
            targets.append(token)
            continue
        if token == "--":
            after_double_dash = True
            continue
        if token in ("-e", "-E", "-I", "-M", "-m"):
            skip_next = True
            continue
        if token.startswith("-"):
            continue
        targets.append(token)
    return targets


def _jj_mutating_target(args, cur_cwd):
    repo_dir = cur_cwd
    i = 0
    sub = None
    while i < len(args):
        token = args[i]
        if token == "--ignore-working-copy":
            return None
        if token in ("-R", "--repository") and i + 1 < len(args):
            repo_dir = expanded_path(args[i + 1], cur_cwd)
            i += 2
            continue
        if token.startswith("--repository="):
            repo_dir = expanded_path(token.split("=", 1)[1], cur_cwd)
            i += 1
            continue
        if token in JJ_GLOBAL_VALUE_FLAGS and i + 1 < len(args):
            i += 2
            continue
        if token.startswith("-"):
            i += 1
            continue
        sub = token
        break
    if sub in JJ_WORKING_COPY_MUTATING_SUBCOMMANDS:
        return (repo_dir, "`jj %s`" % sub)
    return None


def _git_mutating_target(args, cur_cwd):
    work_dir = cur_cwd
    i = 0
    sub = None
    sub_idx = 0
    while i < len(args):
        token = args[i]
        if token == "-C" and i + 1 < len(args):
            work_dir = expanded_path(args[i + 1], work_dir)
            i += 2
            continue
        if token == "--work-tree" and i + 1 < len(args):
            work_dir = expanded_path(args[i + 1], work_dir)
            i += 2
            continue
        if token.startswith("--work-tree="):
            work_dir = expanded_path(token.split("=", 1)[1], work_dir)
            i += 1
            continue
        if token in GIT_GLOBAL_VALUE_FLAGS and i + 1 < len(args):
            i += 2
            continue
        if token.startswith("-"):
            i += 1
            continue
        sub = token
        sub_idx = i
        break
    if sub not in GIT_WORKING_COPY_MUTATING_SUBCOMMANDS:
        return None
    sub_args = args[sub_idx + 1:]
    if sub == "stash" and sub_args and sub_args[0] in ("list", "show"):
        return None
    if sub == "apply" and any(a in ("--check", "--stat", "--numstat", "--summary") for a in sub_args):
        return None
    if any(a in ("-h", "--help", "-n", "--dry-run") for a in sub_args):
        return None
    return (work_dir, "`git %s`" % sub)


def _cube_mutating_target(args, cur_cwd):
    positionals = [a for a in args if not a.startswith("-")]
    if len(positionals) >= 2 and positionals[0] == "workspace" and positionals[1] in CUBE_WORKSPACE_MUTATING_SUBCOMMANDS:
        if any(a in ("-h", "--help") for a in args):
            return None
        return (cur_cwd, "`cube workspace %s`" % positionals[1])
    return None


def _bazel_mutated_targets(tool, tool_input, bash_groups, cwd):
    found = []
    if tool in ("Edit", "Write", "MultiEdit", "NotebookEdit"):
        for key in ("file_path", "notebook_path", "path"):
            val = tool_input.get(key)
            if isinstance(val, str) and val:
                found.append((expanded_path(val, cwd), "`%s`" % tool))
        return found
    if tool == "apply_patch":
        patch = tool_input.get("command")
        if patch is None:
            patch = tool_input.get("input")
        if isinstance(patch, str):
            for target in patch_target_paths(patch):
                found.append((expanded_path(target, cwd), "`apply_patch`"))
        return found
    if tool != "Bash" or not bash_groups:
        return found

    cur_cwd = cwd
    for group in bash_groups:
        for redir in write_redirection_targets(group):
            if not redir or redir == "/dev/null" or redir.startswith("&"):
                continue
            found.append((expanded_path(redir, cur_cwd), "shell redirection"))

        views = placement_views(group)
        for view in views:
            if not view:
                continue
            prog = os.path.basename(view[0])
            args = view[1:]
            info = parse_placement(view)
            if info:
                dest_tokens = list(info["dest_tokens"])
                if info["uses_cwd"]:
                    dest_tokens.append(".")
                for tok in dest_tokens:
                    found.append((expanded_path(tok, cur_cwd), "`%s`" % prog))
                continue
            if prog in DIRECT_FILE_MUTATING_PROGRAMS:
                skip_next = False
                for tok in args:
                    if skip_next:
                        skip_next = False
                        continue
                    if prog == "truncate" and tok in ("-s", "-r", "-o", "--size", "--reference"):
                        skip_next = True
                        continue
                    if tok.startswith("-"):
                        continue
                    if tok != "/dev/null":
                        found.append((expanded_path(tok, cur_cwd), "`%s`" % prog))
            elif prog in ("sed", "gsed") and _sed_is_in_place(args):
                for tok in _sed_target_operands(args):
                    found.append((expanded_path(tok, cur_cwd), "`sed -i`"))
            elif prog == "perl" and _perl_is_in_place(args):
                for tok in _perl_target_operands(args):
                    found.append((expanded_path(tok, cur_cwd), "`perl -i`"))
            elif prog == "patch" and not any(a in ("--dry-run", "-h", "--help") for a in args):
                patch_dir = cur_cwd
                for idx, tok in enumerate(args[:-1]):
                    if tok in ("-d", "--directory"):
                        patch_dir = expanded_path(args[idx + 1], cur_cwd)
                found.append((patch_dir, "`patch`"))
            elif prog in FORMATTER_PROGRAMS and not any(a in FORMATTER_CHECK_ONLY_FLAGS for a in args):
                operands = [a for a in args if not a.startswith("-")]
                if operands:
                    for tok in operands:
                        found.append((expanded_path(tok, cur_cwd), "`%s`" % prog))
                else:
                    found.append((cur_cwd, "`%s`" % prog))
            elif prog == "checkleft" or view[0].endswith("/checkleft"):
                positionals = [a for a in args if not a.startswith("-")]
                if positionals and positionals[0] == "fix" and not any(a in ("--dry-run", "--check", "-h", "--help") for a in args):
                    for tok in (positionals[1:] or [cur_cwd]):
                        found.append((expanded_path(tok, cur_cwd), "`checkleft fix`"))
            elif prog == "jj":
                hit = _jj_mutating_target(args, cur_cwd)
                if hit:
                    found.append(hit)
            elif prog == "git":
                hit = _git_mutating_target(args, cur_cwd)
                if hit:
                    found.append(hit)
            elif prog == "cube" or view[0] in ('"$CUBE_BIN"', "$CUBE_BIN", "${CUBE_BIN}"):
                hit = _cube_mutating_target(args, cur_cwd)
                if hit:
                    found.append(hit)

        rest = views[0] if views else []
        if rest and os.path.basename(rest[0]) in ("cd", "pushd") and len(rest) >= 2 and rest[1] != "-":
            try:
                cur_cwd = expanded_path(rest[1], cur_cwd)
            except Exception:
                pass
    return found


def _enclosing_bazel_workspace(target_path, cwd, data_dir, scratch_base):
    try:
        abs_target = expanded_path(target_path, cwd)
        real_target = os.path.realpath(abs_target)
    except Exception:
        return None
    if is_inside(real_target, data_dir) or conversation_scratch_contains(real_target, scratch_base):
        return None
    if "/sandbox/" in real_target and "/execroot/" in real_target:
        return None

    for spelling in (abs_target, real_target):
        probe = spelling if os.path.isdir(spelling) else os.path.dirname(spelling)
        while probe and probe != os.path.dirname(probe):
            if any(os.path.lexists(os.path.join(probe, marker)) for marker in BAZEL_WORKSPACE_MARKERS):
                rel = os.path.relpath(spelling, probe)
                first = rel.split(os.sep, 1)[0]
                if first in BAZEL_IGNORED_DOTDIRS:
                    return None
                return probe
            probe = os.path.dirname(probe)
    return None


def _bazel_user_roots():
    roots = []
    seen = set()

    def add(path):
        if not path:
            return
        expanded = os.path.normpath(os.path.expanduser(path))
        if expanded not in seen:
            seen.add(expanded)
            roots.append(expanded)

    add(os.environ.get("BOSS_BAZEL_OUTPUT_USER_ROOT", "").strip())
    rc_path = os.path.expanduser("~/.bazelrc")
    try:
        if os.path.isfile(rc_path) and os.path.getsize(rc_path) <= 262144:
            with open(rc_path, "r", encoding="utf-8", errors="replace") as handle:
                for raw_line in handle:
                    line = raw_line.split("#", 1)[0].strip()
                    match = re.match(r"^startup\s+--output_user_root=(.+)$", line)
                    if match:
                        val = match.group(1).strip().strip("'\"")
                        add(val)
    except OSError:
        pass

    user = os.environ.get("USER", "").strip()
    if not user:
        try:
            user = getpass.getuser()
        except Exception:
            user = ""
    if user:
        suffix = "_bazel_" + user
        add(os.path.join(os.path.expanduser("~/Library/Caches/bazel"), suffix))
        xdg = os.environ.get("XDG_CACHE_HOME", "").strip()
        if xdg:
            add(os.path.join(xdg, "bazel", suffix))
        add(os.path.join(os.path.expanduser("~/.cache/bazel"), suffix))
        add(os.path.join("/var/tmp", suffix))
    return roots


def _candidate_bazel_lock_paths(ws_root):
    candidates = []
    seen = set()

    def add_lock(path):
        if not os.path.isfile(path):
            return
        real = os.path.realpath(path)
        if real not in seen:
            seen.add(real)
            candidates.append(real)

    bazel_out = os.path.join(ws_root, "bazel-out")
    try:
        if os.path.islink(bazel_out):
            link_target = os.readlink(bazel_out)
            if not os.path.isabs(link_target):
                link_target = os.path.normpath(os.path.join(ws_root, link_target))
            execroot_child = os.path.dirname(link_target.rstrip(os.sep))
            execroot = os.path.dirname(execroot_child)
            if os.path.basename(execroot) == "execroot":
                add_lock(os.path.join(os.path.dirname(execroot), "lock"))
    except OSError:
        pass

    spellings = []
    for sp in (os.path.abspath(ws_root), os.path.realpath(ws_root)):
        if sp not in spellings:
            spellings.append(sp)
    for root in _bazel_user_roots():
        for sp in spellings:
            digest = hashlib.md5(sp.encode("utf-8", "surrogateescape")).hexdigest()
            add_lock(os.path.join(root, digest, "lock"))
    return candidates


def _probe_fcntl_write_lock(lock_path):
    """Non-blocking read-only kernel check (F_GETLK): returns holder text if locked, else None."""
    try:
        fd = os.open(lock_path, os.O_RDONLY)
    except OSError:
        return None
    try:
        if sys.platform == "darwin" or sys.platform.startswith(("freebsd", "openbsd", "netbsd")):
            query = struct.pack("@qqihh", 0, 4096, 0, fcntl.F_WRLCK, os.SEEK_SET)
            res = fcntl.fcntl(fd, fcntl.F_GETLK, query)
            _, _, l_pid, l_type, _ = struct.unpack("@qqihh", res)
        elif sys.platform.startswith("linux"):
            query = struct.pack("@hhqqi", fcntl.F_WRLCK, os.SEEK_SET, 0, 4096, 0)
            res = fcntl.fcntl(fd, fcntl.F_GETLK, query)
            l_type, _, _, _, l_pid = struct.unpack("@hhqqi", res)
        else:
            return None
        if l_type == fcntl.F_UNLCK:
            return None
        recorded_pid = None
        try:
            raw = os.read(fd, 512).decode("utf-8", "replace")
            for line in raw.splitlines():
                if line.startswith("pid="):
                    recorded_pid = line.split("=", 1)[1].strip()
                    break
        except OSError:
            pass
        if recorded_pid:
            return "Bazel client pid %s" % recorded_pid
        if l_pid and l_pid > 0:
            return "Bazel client pid %d" % l_pid
        return "active Bazel client lock"
    except OSError:
        return None
    finally:
        try:
            os.close(fd)
        except OSError:
            pass


def _check_bazel_concurrent_edits(tool, tool_input, bash_groups, cwd, data_dir, scratch_base):
    if not _bazel_edit_guard_enabled(data_dir):
        return
    targets = _bazel_mutated_targets(tool, tool_input, bash_groups, cwd)
    if not targets:
        return
    checked_workspaces = {}
    for target_path, action in targets:
        ws_root = _enclosing_bazel_workspace(target_path, cwd, data_dir, scratch_base)
        if not ws_root:
            continue
        if ws_root not in checked_workspaces:
            holder = None
            for lock_path in _candidate_bazel_lock_paths(ws_root):
                holder = _probe_fcntl_write_lock(lock_path)
                if holder:
                    break
            checked_workspaces[ws_root] = holder
        holder = checked_workspaces[ws_root]
        if holder:
            emit(
                "block",
                BAZEL_LOCK_RECOVERY
                % {
                    "workspace": ws_root,
                    "holder": holder,
                    "action": action,
                    "target": target_path,
                },
            )
