//! Inline Python PreToolUse guards for bare VCS pushes, PR creation, and direct
//! GitHub merge mutations.

use std::sync::atomic::{AtomicBool, Ordering};

static WORKER_MERGE_ENGINE_HANDOFF_ENABLED: AtomicBool = AtomicBool::new(true);

#[cfg(test)]
std::thread_local! {
    static TEST_WORKER_MERGE_ENGINE_HANDOFF_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Mirror the `worker_merge_engine_handoff` engine feature flag for remote
/// worker spawns where `BOSS_FEATURE_FLAGS_PATH` is not available on the host.
pub fn set_worker_merge_engine_handoff_enabled(enabled: bool) {
    WORKER_MERGE_ENGINE_HANDOFF_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Whether `worker_merge_engine_handoff` is currently enabled in the engine.
pub fn worker_merge_engine_handoff_enabled() -> bool {
    #[cfg(test)]
    if let Some(override_val) = TEST_WORKER_MERGE_ENGINE_HANDOFF_OVERRIDE.with(|cell| cell.get()) {
        return override_val;
    }
    WORKER_MERGE_ENGINE_HANDOFF_ENABLED.load(Ordering::Relaxed)
}

/// Env var that disables the merge-mutation refusal inside
/// [`PR_REDIRECT_GUARD_COMMAND`]. Prefixed at spawn time for remote workers
/// (which have no local `BOSS_FEATURE_FLAGS_PATH`) when
/// `worker_merge_engine_handoff` is turned off.
pub const PR_REDIRECT_ALLOW_MERGE_ENV: &str = "BOSS_ALLOW_WORKER_MERGE_MUTATIONS";

/// Env var that switches [`PR_REDIRECT_GUARD_COMMAND`] onto the revision
/// rejection. Set to `1` on revision sessions so a blocked `gh pr create`
/// never recommends `cube pr create` (the next step the revision PR guard
/// then refuses). Ordinary Standard workers leave it unset.
pub const PR_REDIRECT_REVISION_ENV: &str = "BOSS_REVISION_WORKER";

/// Inline Python decision hook that blocks all Standard workers from pushing
/// branches or opening PRs via bare VCS commands (`gh pr create`, `jj git push`,
/// `git push`), and from issuing GitHub merge mutations directly (`gh pr merge`,
/// `enqueuePullRequest`, `enablePullRequestAutoMerge`, `dequeuePullRequest`,
/// `disablePullRequestAutoMerge`, or REST PR merge writes). Uses the shared shell tokenizer
/// so phrases inside quoted arguments do NOT trigger the block.
///
/// Applies to ALL `WorkerKind::Standard` workers (local and remote). The
/// revision-specific guard ([`REVISION_PR_GUARD_COMMAND`]) stacks on top for
/// revision workers and adds additional blocks. When
/// [`PR_REDIRECT_REVISION_ENV`] is `1`, the push/create block names
/// `cube pr update` and
/// `"$BOSS_BIN" propose done --answer-type create-prerequisite-task` (blocking
/// work) and `"$BOSS_BIN" propose followup-task` (non-blocking work) instead of
/// `cube pr create`. Merge mutations always redirect to the engine's merge path
/// via `"$BOSS_BIN" propose done --outcome delivered`.
pub const PR_REDIRECT_GUARD_COMMAND: &str = python_command_guard!(
    crate::render_command_tokenizer!("", ""),
    "def _merge_handoff_disabled():\n",
    "    if os.environ.get('BOSS_ALLOW_WORKER_MERGE_MUTATIONS')=='1':\n",
    "        return True\n",
    "    p=os.environ.get('BOSS_FEATURE_FLAGS_PATH')\n",
    "    if not p:\n",
    "        return False\n",
    "    try:\n",
    "        with open(p,'rb') as f:\n",
    "            raw=f.read()\n",
    "    except OSError:\n",
    "        return False\n",
    "    try:\n",
    "        import tomllib\n",
    "        return tomllib.loads(raw.decode('utf-8')).get('worker_merge_engine_handoff') is False\n",
    "    except ImportError:\n",
    "        pass\n",
    "    except Exception:\n",
    "        return False\n",
    "    try:\n",
    "        text=raw.decode('utf-8')\n",
    "    except Exception:\n",
    "        return False\n",
    "    for line in text.splitlines():\n",
    "        s=line.split('#',1)[0].strip()\n",
    "        if '=' in s:\n",
    "            k,v=s.split('=',1)\n",
    "            if k.strip().strip(chr(34)+chr(39))=='worker_merge_engine_handoff':\n",
    "                return v.strip().lower()=='false'\n",
    "    return False\n",
    "KEYWORDS={'!','{','}','then','do','if','elif','while','until','else'}\n",
    "merge_guard_on=not _merge_handoff_disabled()\n",
    "matched=None\n",
    "merge_matched=None\n",
    "for g in command_groups(cmd):\n",
    "    rest=list(g)\n",
    "    while rest:\n",
    "        rest=strip_prefixes(rest)\n",
    "        if rest and rest[0] in KEYWORDS:\n",
    "            rest=rest[1:]\n",
    "            continue\n",
    "        break\n",
    "    prog=os.path.basename(rest[0]) if rest else ''\n",
    "    if prog=='gh':\n",
    "        j=1\n",
    "        while j<len(rest) and rest[j].startswith('-'):\n",
    "            if rest[j] in ('-R','--repo') and j+1<len(rest):\n",
    "                j+=2\n",
    "            else:\n",
    "                j+=1\n",
    "        sub=rest[j:]\n",
    "        if sub and sub[0]=='pr':\n",
    "            k=1\n",
    "            while k<len(sub) and sub[k].startswith('-'):\n",
    "                k+=2 if sub[k] in ('-R','--repo') else 1\n",
    "            sub=['pr']+sub[k:]\n",
    "        if len(sub)>=2 and sub[0]=='pr' and sub[1]=='create':\n",
    "            matched='gh pr create'\n",
    "            break\n",
    "        if merge_guard_on and len(sub)>=2 and sub[0]=='pr' and sub[1]=='merge':\n",
    "            merge_matched='gh pr merge'\n",
    "            break\n",
    "        if merge_guard_on and len(sub)>=1 and sub[0]=='api':\n",
    "            args_text=' '.join(rest[1:])\n",
    "            heredoc=getattr(g,'body','') or ''\n",
    "            api_text=args_text+' '+heredoc if heredoc else args_text\n",
    "            m=re.search(r'(?<![A-Za-z0-9_])(mergePullRequest|enqueuePullRequest|enablePullRequestAutoMerge|dequeuePullRequest|disablePullRequestAutoMerge)(?![A-Za-z0-9_])',api_text)\n",
    "            if m:\n",
    "                merge_matched='gh api '+m.group(1)\n",
    "                break\n",
    "            method=None\n",
    "            body=False\n",
    "            args=sub[1:]\n",
    "            for i,arg in enumerate(args):\n",
    "                if arg in ('-X','--method') and i+1<len(args):\n",
    "                    method=args[i+1]\n",
    "                elif arg.startswith('--method='):\n",
    "                    method=arg.split('=',1)[1]\n",
    "                elif arg.startswith('-X') and len(arg)>2:\n",
    "                    method=arg[2:].lstrip('=')\n",
    "                if arg in ('-f','-F','--field','--raw-field','--input') or arg.startswith(('-f','-F','--field=','--raw-field=','--input=')):\n",
    "                    body=True\n",
    "            method=(method or ('POST' if body else 'GET')).upper()\n",
    "            if re.search(r'/pulls/[^/ ]+/merge(?![A-Za-z0-9_/-])',args_text) and method not in ('GET','HEAD','OPTIONS'):\n",
    "                merge_matched='gh api pulls/merge'\n",
    "                break\n",
    "    if len(rest)>=3 and prog=='jj' and rest[1]=='git' and rest[2]=='push':\n",
    "        matched='jj git push'\n",
    "        break\n",
    "    if len(rest)>=2 and prog=='git' and rest[1]=='push':\n",
    "        matched='git push'\n",
    "        break\n",
    "if merge_matched:\n",
    "    q=chr(34)\n",
    "    cub=q+chr(36)+'CUBE_BIN'+q\n",
    "    bos=q+chr(36)+'BOSS_BIN'+q\n",
    "    msg='Workers must not run GitHub merge mutations directly (blocked: '+merge_matched+'). Every merge or merge-queue submission must go through the engine merge path so it is metered, guarded against rate limits, and recorded in merge-intent history. Push any changes with '+cub+' pr update --branch <branch> and hand the verified PR head to the engine with '+bos+' propose done --outcome delivered --summary <summary> (including --queue-ci-evidence-file <path> for merge-queue CI repairs).'\n",
    "    _block(msg)\n",
    "if matched:\n",
    "    q=chr(34)\n",
    "    cub=q+chr(36)+'CUBE_BIN'+q\n",
    "    if os.environ.get('BOSS_REVISION_WORKER')=='1':\n",
    "        bos=q+chr(36)+'BOSS_BIN'+q\n",
    "        prereq=bos+' propose done --outcome blocked --summary '+q+'<blocker>'+q+' --answer-type create-prerequisite-task --prerequisite-name '+q+'<short task name>'+q+' --prerequisite-brief '+q+'<self-contained description>'+q+' --explanation-file /tmp/explanation.txt'\n",
    "        follow=bos+' propose followup-task --name '+q+'<short title>'+q+' --description '+q+'<one paragraph of scope>'+q+' --rationale '+q+'<why a separate PR>'+q\n",
    "        msg='Workers must not push branches or open PRs with bare VCS commands (blocked: '+matched+'). A revision never opens a new PR. Push in-scope commits to the existing parent PR with '+cub+' pr update --branch <branch>. If another PR must land before this revision can finish and your instructions enable completion declarations, run '+prereq+' (the revision waits for it and is redispatched once it is done). Otherwise report the dependency using the blocker channel in your instructions; '+follow+' is only for non-blocking work that can happen later; finish the in-scope work meanwhile. Never use jj git push, git push, or gh pr create directly. Do not declare you could not complete.'\n",
    "    else:\n",
    "        msg='Workers must not push branches or open PRs with bare VCS commands (blocked: '+matched+'). Use cube instead: '+cub+' pr create --branch <branch> (new PR: pushes the branch and opens the PR in one step, jj-aware, no GIT_DIR) or '+cub+' pr update --branch <branch> (existing PR: pushes new commits to it). Never use jj git push, git push, or gh pr create directly.'\n",
    "    _block(msg)\n",
    "_approve()\n",
);

/// Hook command for [`PR_REDIRECT_GUARD_COMMAND`]. Revision sessions prefix
/// [`PR_REDIRECT_REVISION_ENV`] so the rejection never recommends
/// `cube pr create`. Local workers receive `BOSS_FEATURE_FLAGS_PATH` so the
/// `worker_merge_engine_handoff` kill switch takes effect at runtime; remote
/// workers (where `feature_flags_path` is `None`) evaluate the flag at spawn
/// time and receive [`PR_REDIRECT_ALLOW_MERGE_ENV`]`=1` when it is off.
pub fn pr_redirect_guard_command(is_revision: bool, feature_flags_path: Option<&std::path::Path>) -> String {
    let mut prefixes = Vec::new();
    if let Some(flags_path) = feature_flags_path {
        prefixes.push(format!(
            "{}={}",
            crate::github_repo_admin_guard::FEATURE_FLAGS_PATH_ENV,
            boss_ssh_transport::shell_quote(&flags_path.display().to_string()),
        ));
    } else if !worker_merge_engine_handoff_enabled() {
        prefixes.push(format!("{PR_REDIRECT_ALLOW_MERGE_ENV}=1"));
    }
    if is_revision {
        prefixes.push(format!("{PR_REDIRECT_REVISION_ENV}=1"));
    }
    if prefixes.is_empty() {
        PR_REDIRECT_GUARD_COMMAND.to_owned()
    } else {
        format!("{} {PR_REDIRECT_GUARD_COMMAND}", prefixes.join(" "))
    }
}

/// Inline Python decision hook that guards revision tasks from opening new PRs.
/// Uses Python's `shlex.split` to tokenise the Bash command so PR-creation phrases
/// inside quoted arguments do NOT trigger the block. Blocks `gh pr create`,
/// `cube pr create`, and the deprecated `cube pr ensure`; allows `cube pr update`.
/// A block names `cube pr update` for in-scope commits and
/// `"$BOSS_BIN" propose done --answer-type create-prerequisite-task` for a PR
/// that must land first, and `"$BOSS_BIN" propose followup-task` only for
/// non-blocking work.
pub const REVISION_PR_GUARD_COMMAND: &str = python_command_guard!(
    "DELIMS={'&&','||',';','|','&'}\n",
    "try:\n",
    "    toks=shlex.split(cmd,posix=True)\n",
    "except Exception:\n",
    "    toks=cmd.split()\n",
    "groups=[]\n",
    "cur=[]\n",
    "for t in toks:\n",
    "    if t in DELIMS:\n",
    "        if cur:\n",
    "            groups.append(cur[:])\n",
    "        cur=[]\n",
    "    else:\n",
    "        cur.append(t)\n",
    "if cur:\n",
    "    groups.append(cur)\n",
    "def branch_of(g):\n",
    "    for j,t in enumerate(g):\n",
    "        if t in ('--branch','--head') and j+1<len(g):\n",
    "            return g[j+1]\n",
    "        if t.startswith('--branch=') or t.startswith('--head='):\n",
    "            return t.split('=',1)[1]\n",
    "    return None\n",
    "matched=None\n",
    "br=None\n",
    "for g in groups:\n",
    "    i=0\n",
    "    while i<len(g) and re.match(r'^[A-Za-z_][A-Za-z0-9_]*=',g[i]):\n",
    "        i+=1\n",
    "    rest=g[i:]\n",
    "    prog=os.path.basename(rest[0]) if rest else ''\n",
    "    dol=chr(36)\n",
    "    is_cube=prog=='cube' or (rest and rest[0] in (dol+'CUBE_BIN', dol+'{CUBE_BIN}'))\n",
    "    if len(rest)>=3 and rest[0]=='gh' and rest[1]=='pr' and rest[2]=='create':\n",
    "        matched='gh pr create'\n",
    "        br=branch_of(rest)\n",
    "        break\n",
    "    if len(rest)>=3 and is_cube and rest[1]=='pr' and rest[2] in ('create','ensure'):\n",
    "        matched='cube pr '+rest[2]\n",
    "        br=branch_of(rest)\n",
    "        break\n",
    "if matched:\n",
    "    cub=chr(34)+chr(36)+'CUBE_BIN'+chr(34)\n",
    "    bos=chr(34)+chr(36)+'BOSS_BIN'+chr(34)\n",
    "    sug=cub+' pr update --branch '+br if br else cub+' pr update --branch <your-pr-bookmark>'\n",
    "    q=chr(34)\n",
    "    prereq=bos+' propose done --outcome blocked --summary '+q+'<blocker>'+q+' --answer-type create-prerequisite-task --prerequisite-name '+q+'<short task name>'+q+' --prerequisite-brief '+q+'<self-contained description>'+q+' --explanation-file /tmp/explanation.txt'\n",
    "    follow=bos+' propose followup-task --name '+q+'<short title>'+q+' --description '+q+'<one paragraph of scope>'+q+' --rationale '+q+'<why a separate PR>'+q\n",
    "    msg='Revision tasks push commits to the existing parent PR; they must not open a new PR (matched command: '+matched+'). Push in-scope commits to the existing PR with: '+sug+'. If another PR must land before this revision can finish and your instructions enable completion declarations, run '+prereq+' (the revision waits for it and is redispatched once it is done). Otherwise report the dependency using the blocker channel in your instructions; '+follow+' is only for non-blocking work that can happen later; finish the in-scope work on this parent PR. Do not declare you could not complete.'\n",
    "    _block(msg)\n",
    "_approve()\n",
);

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn with_handoff_enabled<T>(enabled: bool, f: impl FnOnce() -> T) -> T {
        struct Reset(Option<bool>);
        impl Drop for Reset {
            fn drop(&mut self) {
                TEST_WORKER_MERGE_ENGINE_HANDOFF_OVERRIDE.with(|cell| cell.set(self.0));
            }
        }
        let prev = TEST_WORKER_MERGE_ENGINE_HANDOFF_OVERRIDE.with(|cell| cell.replace(Some(enabled)));
        let _reset = Reset(prev);
        f()
    }

    fn run_guard(guard_cmd: &str, bash_command: &str) -> String {
        let payload = serde_json::json!({
            "tool_name": "Bash",
            "tool_input": { "command": bash_command },
        })
        .to_string();
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(guard_cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh for guard");
        child.stdin.as_mut().unwrap().write_all(payload.as_bytes()).unwrap();
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!(
                "invalid JSON for {bash_command:?}: {e}\nstdout={stdout}\nstderr={}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        parsed["decision"].as_str().unwrap_or("missing").to_owned()
    }

    #[test]
    fn remote_worker_without_feature_flags_path_honors_spawn_time_handoff_flag() {
        let guard_off = with_handoff_enabled(false, || pr_redirect_guard_command(false, None));
        assert!(
            guard_off.starts_with(&format!("{PR_REDIRECT_ALLOW_MERGE_ENV}=1 ")),
            "expected remote flag-off env prefix, got: {guard_off}"
        );
        for merge_cmd in [
            "gh pr merge 42 --auto --squash",
            r#"gh api graphql -f query='mutation { enqueuePullRequest(input: {pullRequestId: "PR_1"}) { mergeQueueEntry { id } } }'"#,
            "gh api -X PUT repos/o/r/pulls/42/merge",
        ] {
            assert_eq!(
                run_guard(&guard_off, merge_cmd),
                "approve",
                "remote worker with handoff flag off must approve: {merge_cmd}"
            );
        }
        assert_eq!(
            run_guard(&guard_off, "git push origin main"),
            "block",
            "bare push must stay blocked when handoff flag is off"
        );
        assert_eq!(
            run_guard(&guard_off, "gh pr create --title x --body y"),
            "block",
            "gh pr create must stay blocked when handoff flag is off"
        );

        let guard_on = with_handoff_enabled(true, || pr_redirect_guard_command(false, None));
        assert!(
            !guard_on.starts_with(&format!("{PR_REDIRECT_ALLOW_MERGE_ENV}=1 ")),
            "flag-on remote guard must not disable merge refusal"
        );
        assert_eq!(
            run_guard(&guard_on, "gh pr merge 42 --auto --squash"),
            "block",
            "remote worker with handoff flag on must block direct merge commands"
        );
    }
}
