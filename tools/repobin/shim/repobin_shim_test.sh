#!/usr/bin/env bash
# repobin_shim_test.sh — hermetic proof of the two properties the workspace
# shims exist for:
#
#   1. In a freshly provisioned workspace, `bin/checkleft` resolves through
#      repobin built from THAT checkout (the same path CI's bin/checkleft
#      takes), with the caller's cwd intact.
#   2. When repobin cannot be obtained (no bazel, a failing build, an
#      undeclared tool, a cwd outside the checkout) the shim fails loudly and
#      NEVER falls back to a `checkleft` (or `repobin`) found on PATH.
#
# bazel is replaced by a recording fake that "builds" a recording fake
# repobin, and PATH carries decoy `checkleft` / `repobin` executables that
# leave a marker file if they are ever run. The decoys are the ancient
# `cargo install checkleft` this mechanism was written to keep out.
set -euo pipefail

shim_src="$1"
installer_src="$2"
policy_src="${3:-}"
[[ -f "$shim_src" && -f "$installer_src" ]] || {
  echo "usage: $0 <repobin-shim.sh> <install-workspace-shims.sh> [workspace-shim-policy]" >&2
  exit 1
}

tmp="${TEST_TMPDIR:-$(mktemp -d)}/repobin-shim-test"
rm -rf "$tmp"
mkdir -p "$tmp/tmp"
# The shim's mktemp must land somewhere the bazel sandbox allows. (No
# here-documents anywhere in this test or its fakes: the sandbox's
# /bin/bash 3.2 materialises them under a fixed temp dir it cannot write.)
export TMPDIR="$tmp/tmp"

fail() {
  echo "FAIL: $*" >&2
  exit 1
}
pass() { echo "ok: $*"; }

# ── a fresh "workspace" ──────────────────────────────────────────────────
make_workspace() {
  local ws="$1"
  mkdir -p "$ws/tools/repobin/shim"
  cp "$shim_src" "$ws/tools/repobin/shim/repobin-shim.sh"
  cp "$installer_src" "$ws/tools/repobin/shim/install-workspace-shims.sh"
  chmod +x "$ws/tools/repobin/shim/"*.sh
  printf '%s\n' \
    'version = 1' '' \
    '[tools.boss]' 'target = "//tools/boss/cli:boss"' '' \
    '[tools.bossctl]' 'target = "//tools/boss/cli:bossctl"' '' \
    '[tools.cube]' 'target = "//tools/cube:cube"' '' \
    '[tools.checkleft]' 'target = "//tools/checkleft:checkleft"' '' \
    '[pins.hood]' 'repo = "https://example.invalid/hood.git"' 'version = "v1.2.3"' \
    > "$ws/REPOBIN.toml"
}

ws="$tmp/ws"
make_workspace "$ws"
ws_real="$(cd "$ws" && pwd -P)"

# ── decoys on PATH: must never run ───────────────────────────────────────
decoy_dir="$tmp/decoy"
decoy_marker="$tmp/decoy-invoked"
mkdir -p "$decoy_dir"
for decoy in checkleft repobin; do
  printf '%s\n' \
    '#!/bin/sh' \
    "echo \"decoy $decoy invoked with: \$*\" >> '$decoy_marker'" \
    'echo "checkleft passed cleanly (from the WRONG binary)"' \
    'exit 0' \
    > "$decoy_dir/$decoy"
  chmod +x "$decoy_dir/$decoy"
done

# ── fake bazel ───────────────────────────────────────────────────────────
# Records every invocation. `build` installs a fake repobin (staged below)
# that records ITS argv and cwd; `cquery --output=files` reports where;
# `info output_path` mirrors bazel's absolute output dir.
fake_dir="$tmp/fakebin"
bazel_log="$tmp/bazel-args"
repobin_log="$tmp/repobin-args"
fake_repobin="$tmp/fake-repobin"
mkdir -p "$fake_dir"
printf '%s\n' \
  '#!/bin/sh' \
  'printf "cwd=%s\n" "$(pwd -P)" > "$FAKE_REPOBIN_LOG"' \
  'printf "argv=%s\n" "$*" >> "$FAKE_REPOBIN_LOG"' \
  'echo "fake repobin ran: $*"' \
  > "$fake_repobin"
printf '%s\n' \
  '#!/bin/sh' \
  "printf '%s\\n' \"\$*\" >> '$bazel_log'" \
  'if [ -n "${FAKE_BAZEL_FAIL:-}" ]; then' \
  '  echo "ERROR: fake bazel build failure (simulated)" >&2' \
  '  exit 1' \
  'fi' \
  'sub=' \
  'for a in "$@"; do' \
  '  case "$a" in build | cquery | info) sub=$a; break ;; esac' \
  'done' \
  'out=bazel-out/fake-fastbuild/bin/tools/repobin' \
  'case "$sub" in' \
  '  build)' \
  '    mkdir -p "$out"' \
  "    cp '$fake_repobin' \"\$out/repobin\"" \
  '    chmod +x "$out/repobin"' \
  '    ;;' \
  '  cquery) echo "$out/repobin" ;;' \
  '  info) echo "$(pwd -P)/bazel-out" ;;' \
  '  *)' \
  '    echo "fake bazel: unexpected invocation: $*" >&2' \
  '    exit 2' \
  '    ;;' \
  'esac' \
  > "$fake_dir/bazel"
chmod +x "$fake_dir/bazel"

export PATH="$fake_dir:$decoy_dir:/usr/bin:/bin"
export FAKE_REPOBIN_LOG="$repobin_log"
export REPOBIN_SHIM_QUIET=
# The installer's skip/require lists come from workspace-shim-policy when
# that file sits next to the installer, with env vars as an override. The
# rest of this suite sets the env vars to this checkout's policy values so
# workspaces that do not copy the policy file still skip engine-owned
# names. A dedicated section below covers the unset default (no policy
# file, env unset) and another copies the policy file and unsets the env.
export REPOBIN_SHIM_SKIP='boss boss-event bossctl cube'
export REPOBIN_SHIM_REQUIRE='checkleft'

run_in() {
  # run_in <dir> <cmd...>: run with cwd=<dir>, capturing rc/stdout/stderr.
  local dir="$1"
  shift
  set +e
  (cd "$dir" && "$@") > "$tmp/stdout" 2> "$tmp/stderr"
  rc=$?
  set -e
}

# 1. Installer populates a fresh bin/ with one shim per REPOBIN.toml tool.
run_in "$ws" bash tools/repobin/shim/install-workspace-shims.sh
[[ $rc -eq 0 ]] || fail "installer exited $rc: $(cat "$tmp/stderr")"
shim_in_ws="$ws/tools/repobin/shim/repobin-shim.sh"
for name in repobin checkleft hood; do
  [[ -L "$ws/bin/$name" ]] || fail "bin/$name is not a symlink after install"
  [[ "$ws/bin/$name" -ef "$shim_in_ws" ]] || fail "bin/$name does not resolve to the workspace's repobin-shim.sh"
  [[ -x "$ws/bin/$name" ]] || fail "bin/$name is not executable"
done
for name in boss bossctl cube; do
  [[ ! -e "$ws/bin/$name" ]] || fail "bin/$name must remain engine-owned, not a repobin shim"
done
grep -q 'bin/ ready (3 installed, 0 already present)' "$tmp/stdout" || fail "unexpected installer report: $(cat "$tmp/stdout")"
pass "fresh workspace: installer creates only non-engine-owned shims"

run_in "$ws" bash tools/repobin/shim/install-workspace-shims.sh
[[ $rc -eq 0 ]] || fail "second install exited $rc"
grep -q 'bin/ ready (0 installed, 3 already present)' "$tmp/stdout" || fail "installer is not idempotent: $(cat "$tmp/stdout")"
pass "installer is idempotent"

# 1b. REPOBIN_BAZEL_BUILD_FLAGS (step flags) reaches the shim's bazel build.
rm -f "$bazel_log"
run_in "$ws" env REPOBIN_BAZEL_BUILD_FLAGS="--compilation_mode=fastbuild --config=ci-strip" bin/checkleft --version
[[ $rc -eq 0 ]] || fail "bin/checkleft with step build flags exited $rc: $(cat "$tmp/stderr")"
grep -q -- '--compilation_mode=fastbuild --config=ci-strip' "$bazel_log" || fail "shim dropped REPOBIN_BAZEL_BUILD_FLAGS: $(cat "$bazel_log")"
run_in "$ws" env REPOBIN_BAZEL_BUILD_FLAGS=" " bin/checkleft --version
[[ $rc -eq 0 ]] || fail "whitespace-only REPOBIN_BAZEL_BUILD_FLAGS exited $rc: $(cat "$tmp/stderr")"
pass "REPOBIN_BAZEL_BUILD_FLAGS is forwarded to the shim build (whitespace-only is safe)"

# 2. bin/checkleft dispatches through repobin built from this checkout.
rm -f "$repobin_log" "$decoy_marker" "$bazel_log"
run_in "$ws" bin/checkleft run --verbose
[[ $rc -eq 0 ]] || fail "bin/checkleft run exited $rc: $(cat "$tmp/stderr")"
grep -q '^argv=exec checkleft -- run --verbose$' "$repobin_log" || fail "repobin argv: $(cat "$repobin_log")"
grep -q "^cwd=$ws_real\$" "$repobin_log" || fail "cwd not preserved: $(cat "$repobin_log")"
grep -q -- '-- //tools/repobin:repobin' "$bazel_log" || fail "shim did not build repobin: $(cat "$bazel_log")"
grep -q 'fake repobin ran: exec checkleft -- run --verbose' "$tmp/stdout" || fail "stdout: $(cat "$tmp/stdout")"
[[ ! -e "$decoy_marker" ]] || fail "a PATH decoy was invoked: $(cat "$decoy_marker")"
grep -q "^repobin-shim: checkleft -> //tools/checkleft:checkleft built from $ws_real via " "$tmp/stderr" \
  || fail "no provenance line on stderr: $(cat "$tmp/stderr")"
pass "bin/checkleft run -> repobin exec checkleft, built from the checkout, cwd intact, provenance printed"

# 3. From a subdirectory the caller's cwd is still what repobin sees.
mkdir -p "$ws/sub/dir"
run_in "$ws/sub/dir" ../../bin/checkleft list
[[ $rc -eq 0 ]] || fail "subdir run exited $rc: $(cat "$tmp/stderr")"
grep -q "^cwd=$ws_real/sub/dir\$" "$repobin_log" || fail "subdir cwd not preserved: $(cat "$repobin_log")"
pass "cwd preserved from a subdirectory"

# 4. bin/repobin is the repobin CLI itself (the engine push guard's probe shape).
run_in "$ws" bin/repobin exec checkleft --version
[[ $rc -eq 0 ]] || fail "bin/repobin exited $rc: $(cat "$tmp/stderr")"
grep -q '^argv=exec checkleft --version$' "$repobin_log" || fail "bin/repobin argv: $(cat "$repobin_log")"
grep -q '^repobin-shim: repobin -> bazel-out/' "$tmp/stderr" || fail "no repobin provenance: $(cat "$tmp/stderr")"
pass "bin/repobin exec checkleft --version reaches the built repobin"

# 5. A pinned tool dispatches too, and says so.
run_in "$ws" bin/hood --help
[[ $rc -eq 0 ]] || fail "bin/hood exited $rc: $(cat "$tmp/stderr")"
grep -q '^argv=exec hood -- --help$' "$repobin_log" || fail "hood argv: $(cat "$repobin_log")"
grep -q 'hood -> (pinned upstream tag per REPOBIN.toml)' "$tmp/stderr" || fail "hood provenance: $(cat "$tmp/stderr")"
pass "pinned tool dispatches with a pinned provenance line"

# 6. No bazel on PATH: loud failure, decoys untouched.
#    /usr/bin and /bin cannot stand in for "a PATH without bazel": a host may
#    install bazel or bazelisk there (the Linux CI agents do), and the shim
#    would then launch the real one. Mirror both directories as symlinks with
#    those two names removed instead.
nobazel_dir="$tmp/nobazel"
mkdir -p "$nobazel_dir"
ln -s /usr/bin/* "$nobazel_dir/" 2> /dev/null || true
ln -s /bin/* "$nobazel_dir/" 2> /dev/null || true
rm -f "$nobazel_dir/bazel" "$nobazel_dir/bazelisk"
rm -f "$decoy_marker" "$repobin_log"
run_in "$ws" env PATH="$decoy_dir:$nobazel_dir" bin/checkleft run
[[ $rc -ne 0 ]] || fail "expected a failure without bazel on PATH"
grep -q 'neither `bazel` nor `bazelisk` is on PATH' "$tmp/stderr" || fail "stderr: $(cat "$tmp/stderr")"
grep -q 'will not fall back to a PATH copy of `checkleft`' "$tmp/stderr" || fail "stderr: $(cat "$tmp/stderr")"
[[ ! -e "$decoy_marker" ]] || fail "decoy invoked when bazel was missing: $(cat "$decoy_marker")"
[[ ! -e "$repobin_log" ]] || fail "a repobin ran without bazel: $(cat "$repobin_log")"
pass "no bazel -> exit $rc naming bazel, no PATH fallback"

# 7. bazel build fails: loud failure carrying bazel's output, decoys untouched.
rm -f "$decoy_marker" "$repobin_log"
run_in "$ws" env FAKE_BAZEL_FAIL=1 bin/checkleft run
[[ $rc -ne 0 ]] || fail "expected a failure when bazel build fails"
grep -q 'fake bazel build failure (simulated)' "$tmp/stderr" || fail "bazel output not surfaced: $(cat "$tmp/stderr")"
grep -q 'bazel build //tools/repobin:repobin failed' "$tmp/stderr" || fail "stderr: $(cat "$tmp/stderr")"
grep -q 'refusing to fall back to a PATH copy of `checkleft`' "$tmp/stderr" || fail "stderr: $(cat "$tmp/stderr")"
[[ ! -e "$decoy_marker" ]] || fail "decoy invoked after a failed build: $(cat "$decoy_marker")"
[[ ! -e "$repobin_log" ]] || fail "a repobin ran after a failed build: $(cat "$repobin_log")"
pass "failed bazel build -> exit $rc with bazel's output, no PATH fallback"

# 8. A tool REPOBIN.toml does not declare is refused outright.
ln -s ../tools/repobin/shim/repobin-shim.sh "$ws/bin/mystery"
rm -f "$repobin_log"
run_in "$ws" bin/mystery --anything
[[ $rc -ne 0 ]] || fail "expected refusal for an undeclared tool"
grep -q '`mystery` is not declared in' "$tmp/stderr" || fail "stderr: $(cat "$tmp/stderr")"
[[ ! -e "$repobin_log" ]] || fail "undeclared tool still dispatched: $(cat "$repobin_log")"
pass "undeclared tool -> refused"

# 9. Running from outside the checkout is refused (repobin would otherwise
#    resolve from that cwd, i.e. some other repo or default mode).
rm -f "$repobin_log"
run_in "$tmp" "$ws/bin/checkleft" run
[[ $rc -ne 0 ]] || fail "expected refusal from outside the checkout"
grep -q 'not inside the checkout at' "$tmp/stderr" || fail "stderr: $(cat "$tmp/stderr")"
[[ ! -e "$repobin_log" ]] || fail "dispatched from outside the checkout: $(cat "$repobin_log")"
pass "cwd outside the checkout -> refused"

# 10. Invoking the shim directly (not via a bin/ symlink) is refused.
run_in "$ws" tools/repobin/shim/repobin-shim.sh run
[[ $rc -ne 0 ]] || fail "expected refusal for a direct invocation"
grep -q 'through a bin/<tool> symlink' "$tmp/stderr" || fail "stderr: $(cat "$tmp/stderr")"
pass "direct invocation -> refused"

# 11. Installer never clobbers a real `repobin install`.
real="$tmp/real"
make_workspace "$real"
mkdir -p "$real/bin"
printf '#!/bin/sh\necho real repobin\n' > "$real/bin/repobin"
chmod +x "$real/bin/repobin"
ln -s repobin "$real/bin/checkleft"
run_in "$real" bash tools/repobin/shim/install-workspace-shims.sh
[[ $rc -eq 0 ]] || fail "installer exited $rc on a real install: $(cat "$tmp/stderr")"
grep -q 'leaving bin/ untouched' "$tmp/stdout" || fail "stdout: $(cat "$tmp/stdout")"
[[ -L "$real/bin/checkleft" && "$real/bin/checkleft" -ef "$real/bin/repobin" ]] || fail "real checkleft symlink was replaced"
[[ -f "$real/bin/repobin" && ! -L "$real/bin/repobin" ]] || fail "real repobin binary was replaced"
[[ ! -e "$real/bin/boss" ]] || fail "installer added entries next to a real install"
pass "real repobin install is left untouched"

# 12. Installer leaves a stray regular file alone (warns) but still
#     installs the rest, and refuses to report healthy without checkleft.
rm -f "$ws/bin/hood"
echo "not a symlink" > "$ws/bin/hood"
run_in "$ws" bash tools/repobin/shim/install-workspace-shims.sh
[[ $rc -eq 0 ]] || fail "installer exited $rc with a stray file: $(cat "$tmp/stderr")"
grep -q 'bin/hood exists and is not a symlink; leaving it alone' "$tmp/stderr" || fail "stderr: $(cat "$tmp/stderr")"
[[ "$(cat "$ws/bin/hood")" == "not a symlink" ]] || fail "stray bin/hood was clobbered"
rm -f "$ws/bin/checkleft"
echo "not executable" > "$ws/bin/checkleft"
run_in "$ws" bash tools/repobin/shim/install-workspace-shims.sh
[[ $rc -ne 0 ]] || fail "installer reported healthy with an unusable bin/checkleft"
grep -q 'bin/checkleft is not executable after install' "$tmp/stderr" || fail "stderr: $(cat "$tmp/stderr")"
pass "stray regular files are never clobbered; an unusable bin/checkleft fails the install"

# 13. default: nothing skipped, nothing required. A repobin-using checkout
#     that sets neither REPOBIN_SHIM_SKIP nor REPOBIN_SHIM_REQUIRE gets a
#     shim for every declared tool -- including names mono happens to skip
#     -- and a clean exit even though nothing was declared "required".
default_ws="$tmp/default-ws"
make_workspace "$default_ws"
run_in "$default_ws" env -u REPOBIN_SHIM_SKIP -u REPOBIN_SHIM_REQUIRE bash tools/repobin/shim/install-workspace-shims.sh
[[ $rc -eq 0 ]] || fail "default installer exited $rc: $(cat "$tmp/stderr")"
for name in repobin checkleft hood boss bossctl cube; do
  [[ -L "$default_ws/bin/$name" ]] || fail "default install: bin/$name is not a symlink (nothing should be skipped by default)"
done
pass "default (unset SKIP/REQUIRE): every declared tool is shimmed, nothing is required"

# Removing bin/checkleft must NOT fail the install when nothing is required.
rm -f "$default_ws/bin/checkleft"
run_in "$default_ws" env -u REPOBIN_SHIM_SKIP -u REPOBIN_SHIM_REQUIRE bash tools/repobin/shim/install-workspace-shims.sh
[[ $rc -eq 0 ]] || fail "default installer with no bin/checkleft exited $rc: $(cat "$tmp/stderr")"
pass "default (unset REQUIRE): a repo with no checkleft gate installs cleanly"

# 14. Policy file next to the installer supplies skip/require without env vars.
#     This is the command AGENTS.md, .cube/setup.yaml and the push-guard
#     repair all invoke.
[[ -n "$policy_src" && -f "$policy_src" ]] || fail "workspace-shim-policy was not passed to the test"
policy_ws="$tmp/policy-ws"
make_workspace "$policy_ws"
cp "$policy_src" "$policy_ws/tools/repobin/shim/workspace-shim-policy"
run_in "$policy_ws" env -u REPOBIN_SHIM_SKIP -u REPOBIN_SHIM_REQUIRE bash tools/repobin/shim/install-workspace-shims.sh
[[ $rc -eq 0 ]] || fail "policy installer exited $rc: $(cat "$tmp/stderr")"
for name in repobin checkleft hood; do
  [[ -L "$policy_ws/bin/$name" ]] || fail "policy install: bin/$name is not a symlink"
done
for name in boss bossctl cube; do
  [[ ! -e "$policy_ws/bin/$name" ]] || fail "policy install: bin/$name must remain engine-owned"
done
pass "policy file without env vars: same skip/require as the lease"

# 15. A leftover shim for a skipped name (from an unscoped install) is
#     removed on the next run, including names not in the current TOML
#     (boss-event). A regular file at a skipped name is left alone.
#     default_ws still has boss/bossctl/cube shims from case 13.
ln -s ../tools/repobin/shim/repobin-shim.sh "$default_ws/bin/boss-event"
echo "engine-owned launcher" > "$default_ws/bin/not-a-skip"
cp "$policy_src" "$default_ws/tools/repobin/shim/workspace-shim-policy"
run_in "$default_ws" env -u REPOBIN_SHIM_SKIP -u REPOBIN_SHIM_REQUIRE bash tools/repobin/shim/install-workspace-shims.sh
[[ $rc -eq 0 ]] || fail "convergence install exited $rc: $(cat "$tmp/stderr")"
for name in boss boss-event bossctl cube; do
  [[ ! -e "$default_ws/bin/$name" ]] || fail "convergence: leftover shim bin/$name was not removed"
done
[[ -L "$default_ws/bin/checkleft" ]] || fail "convergence: bin/checkleft was removed"
[[ "$(cat "$default_ws/bin/not-a-skip")" == "engine-owned launcher" ]] || fail "convergence: unrelated file was touched"
# A regular file at a skipped name must not be deleted.
echo "not a shim" > "$default_ws/bin/boss"
run_in "$default_ws" env -u REPOBIN_SHIM_SKIP -u REPOBIN_SHIM_REQUIRE bash tools/repobin/shim/install-workspace-shims.sh
[[ $rc -eq 0 ]] || fail "regular-file skip install exited $rc: $(cat "$tmp/stderr")"
[[ "$(cat "$default_ws/bin/boss")" == "not a shim" ]] || fail "convergence: regular file at skipped name was clobbered"
pass "skipped leftover shims are removed; regular files at skipped names stay"

# 16. Content-addressed shim cache: warm hit skips Bazel completely, shares one
#     cached build across workspaces, and rebuilds when repobin sources change.
shared_cache="$tmp/shared-repobin-cache"
cached_ws_a="$tmp/cached-ws-a"
cached_ws_b="$tmp/cached-ws-b"
for cws in "$cached_ws_a" "$cached_ws_b"; do
  make_workspace "$cws"
  mkdir -p "$cws/tools/repobin/src"
  printf '%s\n' 'module(name = "mono")' > "$cws/MODULE.bazel"
  printf '%s\n' 'version = 4' > "$cws/Cargo.lock"
  printf '%s\n' '9.3.3' > "$cws/.bazelversion"
  printf '%s\n' 'rust_binary(name = "repobin", srcs = ["src/main.rs"])' > "$cws/tools/repobin/BUILD.bazel"
  printf '%s\n' 'fn main() { /* v1 */ }' > "$cws/tools/repobin/src/main.rs"
  run_in "$cws" bash tools/repobin/shim/install-workspace-shims.sh
  [[ $rc -eq 0 ]] || fail "cached ws installer exited $rc: $(cat "$tmp/stderr")"
done

rm -f "$bazel_log" "$repobin_log" "$decoy_marker"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$shared_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "cold cached_ws_a run exited $rc: $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "cold cached_ws_a did not invoke bazel"
grep -q -- "--output_base=$shared_cache/bazel-output-base/mono" "$bazel_log" \
  || fail "cold shim miss did not use per-repo dedicated output base: $(cat "$bazel_log")"
grep -q -- '--experimental_convenience_symlinks=ignore' "$bazel_log" \
  || fail "cold shim miss did not ignore convenience symlinks: $(cat "$bazel_log")"

# Warm hit in cached_ws_a WITH bazel removed from PATH must succeed without bazel.
rm -f "$bazel_log" "$repobin_log"
run_in "$cached_ws_a" env PATH="$decoy_dir:$nobazel_dir" REPOBIN_CACHE_DIR="$shared_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "warm cached_ws_a hit without bazel failed ($rc): $(cat "$tmp/stderr")"
[[ ! -e "$bazel_log" ]] || fail "warm cached_ws_a hit unexpectedly invoked bazel: $(cat "$bazel_log")"
[[ ! -e "$decoy_marker" ]] || fail "decoy invoked on warm hit"
pass "warm shim hit runs cached repobin without spawning bazel"

# Sibling workspace cached_ws_b with identical repobin sources shares the build without bazel.
rm -f "$bazel_log" "$repobin_log"
run_in "$cached_ws_b" env PATH="$decoy_dir:$nobazel_dir" REPOBIN_CACHE_DIR="$shared_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "sibling cached_ws_b warm hit failed ($rc): $(cat "$tmp/stderr")"
[[ ! -e "$bazel_log" ]] || fail "sibling cached_ws_b unexpectedly invoked bazel: $(cat "$bazel_log")"
pass "sibling workspace shares cached repobin without spawning bazel"

# Source edit in cached_ws_b invalidates the shim cache and triggers a rebuild.
printf '%s\n' 'fn main() { /* v2 */ }' > "$cached_ws_b/tools/repobin/src/main.rs"
rm -f "$bazel_log" "$repobin_log"
run_in "$cached_ws_b" env REPOBIN_CACHE_DIR="$shared_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "rebuild after source edit failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "source edit did not trigger a bazel rebuild"
pass "repobin source edit invalidates shim cache and rebuilds"

# 16b. Step build flags participate in the bootstrap cache identity. Start from
# the warm, cache-eligible workspace above, then change only the step flags.
for step_flags in "--compilation_mode=fastbuild --config=ci-strip" "--compilation_mode=opt --config=ci-strip" "--compilation_mode=opt --config=ci-strip --define=feature=on"; do
  rm -f "$bazel_log" "$repobin_log"
  run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$shared_cache" REPOBIN_BAZEL_BUILD_FLAGS="$step_flags" bin/checkleft run
  [[ $rc -eq 0 ]] || fail "step-flags cache miss failed ($rc): $(cat "$tmp/stderr")"
  [[ -f "$bazel_log" ]] || fail "changed step build flags reused a stale bootstrap"
  grep -q -- "$step_flags" "$bazel_log" \
    || fail "bootstrap did not receive step build flags: $(cat "$bazel_log")"

  rm -f "$bazel_log" "$repobin_log"
  run_in "$cached_ws_a" env PATH="$decoy_dir:$nobazel_dir" REPOBIN_CACHE_DIR="$shared_cache" REPOBIN_BAZEL_BUILD_FLAGS="$step_flags" bin/checkleft run
  [[ $rc -eq 0 ]] || fail "identical step-flags warm hit failed ($rc): $(cat "$tmp/stderr")"
  [[ ! -e "$bazel_log" ]] || fail "identical step build flags unexpectedly invoked bazel"
done
pass "step build flag changes rebuild bootstrap; identical values hit cache"

# 17. Concurrent workspaces on a cold shim cache share a single bazel build.
slow_dir="$tmp/slow-fakebin"
slow_build_count="$tmp/slow-build-count"
mkdir -p "$slow_dir"
printf '%s\n' \
  '#!/bin/sh' \
  'sub=' \
  'for a in "$@"; do' \
  '  case "$a" in build | cquery | info) sub=$a; break ;; esac' \
  'done' \
  'out=bazel-out/fake-opt/bin/tools/repobin' \
  'case "$sub" in' \
  '  build)' \
  "    echo build >> '$slow_build_count'" \
  '    sleep 0.2' \
  '    mkdir -p "$out"' \
  "    cp '$fake_repobin' \"\$out/repobin\"" \
  '    chmod +x "$out/repobin"' \
  '    ;;' \
  '  cquery) echo "$out/repobin" ;;' \
  '  info) echo "$(pwd -P)/bazel-out" ;;' \
  '  *) exit 2 ;;' \
  'esac' \
  > "$slow_dir/bazel"
chmod +x "$slow_dir/bazel"

concurrent_cache="$tmp/concurrent-shim-cache"
printf '%s\n' 'fn main() { /* concurrent-v1 */ }' > "$cached_ws_a/tools/repobin/src/main.rs"
printf '%s\n' 'fn main() { /* concurrent-v1 */ }' > "$cached_ws_b/tools/repobin/src/main.rs"
rm -f "$slow_build_count"
(cd "$cached_ws_a" && env PATH="$slow_dir:$decoy_dir:/usr/bin:/bin" REPOBIN_CACHE_DIR="$concurrent_cache" FAKE_REPOBIN_LOG="$tmp/conc-a.log" bin/checkleft run) > "$tmp/conc-a.out" 2> "$tmp/conc-a.err" &
pid_a=$!
(cd "$cached_ws_b" && env PATH="$slow_dir:$decoy_dir:/usr/bin:/bin" REPOBIN_CACHE_DIR="$concurrent_cache" FAKE_REPOBIN_LOG="$tmp/conc-b.log" bin/checkleft run) > "$tmp/conc-b.out" 2> "$tmp/conc-b.err" &
pid_b=$!
wait "$pid_a" || fail "concurrent ws_a failed: $(cat "$tmp/conc-a.err")"
wait "$pid_b" || fail "concurrent ws_b failed: $(cat "$tmp/conc-b.err")"
builds_ran="$(wc -l < "$slow_build_count" | tr -d '[:space:]')"
[[ "$builds_ran" == "1" ]] || fail "expected 1 shared shim build across concurrent workspaces, got $builds_ran"
# One of the two concurrent callers should have printed the lock-contention notice.
if ! grep -q 'waiting for build lock (//tools/repobin:repobin)' "$tmp/conc-a.err" "$tmp/conc-b.err"; then
  fail "expected contended shim caller to print lock-waiting notice; a=$(cat "$tmp/conc-a.err") b=$(cat "$tmp/conc-b.err")"
fi
pass "concurrent workspaces share a single shim bazel build and report lock contention"

# 17b. Concurrent workspaces with different shim content keys and private Bazel
#      output bases (CI's per-agent daemons) build in parallel and do not wait
#      on a host-wide per-repo lock.
printf '%s\n' 'fn main() { /* concurrent-diff-a */ }' > "$cached_ws_a/tools/repobin/src/main.rs"
printf '%s\n' 'fn main() { /* concurrent-diff-b */ }' > "$cached_ws_b/tools/repobin/src/main.rs"
rm -f "$slow_build_count"
diff_cache="$tmp/concurrent-diff-shim-cache"
(cd "$cached_ws_a" && env PATH="$slow_dir:$decoy_dir:/usr/bin:/bin" REPOBIN_NO_DEDICATED_OUTPUT_BASE=1 REPOBIN_CACHE_DIR="$diff_cache" FAKE_REPOBIN_LOG="$tmp/diff-a.log" bin/checkleft run) > "$tmp/diff-a.out" 2> "$tmp/diff-a.err" &
pid_diff_a=$!
(cd "$cached_ws_b" && env PATH="$slow_dir:$decoy_dir:/usr/bin:/bin" REPOBIN_NO_DEDICATED_OUTPUT_BASE=1 REPOBIN_CACHE_DIR="$diff_cache" FAKE_REPOBIN_LOG="$tmp/diff-b.log" bin/checkleft run) > "$tmp/diff-b.out" 2> "$tmp/diff-b.err" &
pid_diff_b=$!
wait "$pid_diff_a" || fail "concurrent-diff ws_a failed: $(cat "$tmp/diff-a.err")"
wait "$pid_diff_b" || fail "concurrent-diff ws_b failed: $(cat "$tmp/diff-b.err")"
diff_builds="$(wc -l < "$slow_build_count" | tr -d '[:space:]')"
[[ "$diff_builds" == "2" ]] || fail "expected 2 parallel shim builds for different content keys, got $diff_builds"
if grep -q 'waiting for build lock' "$tmp/diff-a.err" "$tmp/diff-b.err"; then
  fail "different shim content keys must not wait on a shared lock; a=$(cat "$tmp/diff-a.err") b=$(cat "$tmp/diff-b.err")"
fi
pass "concurrent workspaces with different shim keys and private output bases build in parallel"

# 17c. Different shim keys that share one dedicated output base must NOT overlap:
#      the build -> cquery -> copy sequence is exclusive per output base, and each
#      workspace must publish a binary from its own build.
printf '%s\n' 'fn main() { /* shared-ob-a */ }' > "$cached_ws_a/tools/repobin/src/main.rs"
printf '%s\n' 'fn main() { /* shared-ob-b */ }' > "$cached_ws_b/tools/repobin/src/main.rs"
rm -f "$slow_build_count"
ob_cache="$tmp/shared-ob-shim-cache"
ob_base="$tmp/shared-ob-base"
(cd "$cached_ws_a" && env PATH="$slow_dir:$decoy_dir:/usr/bin:/bin" REPOBIN_OUTPUT_BASE="$ob_base" REPOBIN_CACHE_DIR="$ob_cache" FAKE_REPOBIN_LOG="$tmp/ob-a.log" bin/checkleft run) > "$tmp/ob-a.out" 2> "$tmp/ob-a.err" &
pid_ob_a=$!
(cd "$cached_ws_b" && env PATH="$slow_dir:$decoy_dir:/usr/bin:/bin" REPOBIN_OUTPUT_BASE="$ob_base" REPOBIN_CACHE_DIR="$ob_cache" FAKE_REPOBIN_LOG="$tmp/ob-b.log" bin/checkleft run) > "$tmp/ob-b.out" 2> "$tmp/ob-b.err" &
pid_ob_b=$!
wait "$pid_ob_a" || fail "shared-ob ws_a failed: $(cat "$tmp/ob-a.err")"
wait "$pid_ob_b" || fail "shared-ob ws_b failed: $(cat "$tmp/ob-b.err")"
[[ "$(wc -l < "$slow_build_count" | tr -d '[:space:]')" == "2" ]] || fail "expected 2 shim builds for different keys sharing an output base"
if ! grep -q 'waiting for build lock (shared Bazel output base)' "$tmp/ob-a.err" "$tmp/ob-b.err"; then
  fail "builds sharing an output base must serialise and report the wait; a=$(cat "$tmp/ob-a.err") b=$(cat "$tmp/ob-b.err")"
fi
pass "shim builds sharing one output base serialise and report the wait"

# 18. Editing a sibling Cargo workspace member's Cargo.toml invalidates shim cache
#     even when Cargo.lock and MODULE.bazel.lock are unchanged.
sib_cache="$tmp/sib-shim-cache"
mkdir -p "$cached_ws_a/tools/sibling"
printf '%s\n' '[workspace]' 'members = ["tools/repobin", "tools/sibling"]' > "$cached_ws_a/Cargo.toml"
printf '%s\n' '[package]' 'name = "sibling"' 'version = "0.1.0"' '[dependencies]' 'serde_json = "1"' > "$cached_ws_a/tools/sibling/Cargo.toml"
rm -f "$bazel_log"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$sib_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "sibling initial shim run failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "sibling initial shim run did not invoke bazel"
printf '%s\n' '[package]' 'name = "sibling"' 'version = "0.1.0"' '[dependencies]' 'serde_json = { version = "1", features = ["preserve_order"] }' > "$cached_ws_a/tools/sibling/Cargo.toml"
rm -f "$bazel_log"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$sib_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "sibling edited shim run failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "editing sibling Cargo.toml did not invalidate shim cache"
pass "sibling Cargo workspace member edit invalidates shim cache"

# 19. Explicit --bazelrc in CI_BAZEL_STARTUP_FLAGS and REPOBIN_NO_DEDICATED_OUTPUT_BASE
#     are both part of the shim cache key.
rc_cache="$tmp/rc-shim-cache"
explicit_rc="$tmp/explicit.bazelrc"
printf '%s\n' 'build --define=mode=v1' > "$explicit_rc"
rm -f "$bazel_log"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$rc_cache" CI_BAZEL_STARTUP_FLAGS="--bazelrc=$explicit_rc" bin/checkleft run
[[ $rc -eq 0 ]] || fail "explicit bazelrc initial run failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "explicit bazelrc initial run did not invoke bazel"
# Warm hit with unchanged explicit rc must skip bazel.
rm -f "$bazel_log"
run_in "$cached_ws_a" env PATH="$decoy_dir:$nobazel_dir" REPOBIN_CACHE_DIR="$rc_cache" CI_BAZEL_STARTUP_FLAGS="--bazelrc=$explicit_rc" bin/checkleft run
[[ $rc -eq 0 ]] || fail "explicit bazelrc warm hit failed ($rc): $(cat "$tmp/stderr")"
[[ ! -e "$bazel_log" ]] || fail "explicit bazelrc warm hit unexpectedly invoked bazel"
# Editing the explicit rc file in place must invalidate and rebuild.
printf '%s\n' 'build --define=mode=v2' > "$explicit_rc"
rm -f "$bazel_log"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$rc_cache" CI_BAZEL_STARTUP_FLAGS="--bazelrc=$explicit_rc" bin/checkleft run
[[ $rc -eq 0 ]] || fail "explicit bazelrc rebuild failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "editing explicit --bazelrc file in place did not invalidate shim cache"
grep -q -- '--remote_download_outputs=toplevel' "$bazel_log" || fail "explicit startup flags build lacked toplevel: $(cat "$bazel_log")"
# Toggling REPOBIN_NO_DEDICATED_OUTPUT_BASE (which switches opt vs fastbuild) must not hit opt slot.
rm -f "$bazel_log"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$rc_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "dedicated-ob run failed ($rc): $(cat "$tmp/stderr")"
rm -f "$bazel_log"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$rc_cache" REPOBIN_NO_DEDICATED_OUTPUT_BASE=1 bin/checkleft run
[[ $rc -eq 0 ]] || fail "no-dedicated-ob run failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "REPOBIN_NO_DEDICATED_OUTPUT_BASE=1 falsely hit the opt cache slot"
grep -q -- '--remote_download_outputs=toplevel' "$bazel_log" || fail "no-dedicated-output-base build lacked toplevel: $(cat "$bazel_log")"
pass "explicit --bazelrc edits and dedicated-output-base toggle invalidate shim cache"

# 20. Mid-build source mutation skips publishing to shim-repobin/.
mut_dir="$tmp/mut-fakebin"
mkdir -p "$mut_dir"
printf '%s\n' \
  '#!/bin/sh' \
  'sub=' \
  'for a in "$@"; do' \
  '  case "$a" in build | cquery | info) sub=$a; break ;; esac' \
  'done' \
  'out=bazel-out/fake-opt/bin/tools/repobin' \
  'case "$sub" in' \
  '  build)' \
  '    mkdir -p "$out"' \
  "    cp '$fake_repobin' \"\$out/repobin\"" \
  '    chmod +x "$out/repobin"' \
  '    printf "%s\n" "fn main() { /* mutated-mid-build */ }" > tools/repobin/src/main.rs' \
  '    ;;' \
  '  cquery) echo "$out/repobin" ;;' \
  '  info) echo "$(pwd -P)/bazel-out" ;;' \
  '  *) exit 2 ;;' \
  'esac' \
  > "$mut_dir/bazel"
chmod +x "$mut_dir/bazel"
mut_cache="$tmp/mut-shim-cache"
printf '%s\n' 'fn main() { /* pre-mutation */ }' > "$cached_ws_a/tools/repobin/src/main.rs"
run_in "$cached_ws_a" env PATH="$mut_dir:$decoy_dir:/usr/bin:/bin" REPOBIN_CACHE_DIR="$mut_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "mutating build run failed ($rc): $(cat "$tmp/stderr")"
if [[ -d "$mut_cache/shim-repobin" ]] && [[ -n "$(find "$mut_cache/shim-repobin" -mindepth 1 -maxdepth 1)" ]]; then
  fail "mid-build mutation must not publish into shim-repobin/"
fi
pass "mid-build source mutation skips publishing to shim cache"

# 21. Backgrounded child spawned by fake bazel must NOT inherit flock fd 9.
bg_dir="$tmp/bg-fakebin"
bg_pid_file="$tmp/bg-child.pid"
mkdir -p "$bg_dir"
printf '%s\n' \
  '#!/bin/sh' \
  'sub=' \
  'for a in "$@"; do' \
  '  case "$a" in build | cquery | info) sub=$a; break ;; esac' \
  'done' \
  'out=bazel-out/fake-opt/bin/tools/repobin' \
  'case "$sub" in' \
  '  build)' \
  "    sleep 30 >/dev/null 2>&1 &" \
  "    echo \$! > '$bg_pid_file'" \
  '    mkdir -p "$out"' \
  "    cp '$fake_repobin' \"\$out/repobin\"" \
  '    chmod +x "$out/repobin"' \
  '    ;;' \
  '  cquery) echo "$out/repobin" ;;' \
  '  info) echo "$(pwd -P)/bazel-out" ;;' \
  '  *) exit 2 ;;' \
  'esac' \
  > "$bg_dir/bazel"
chmod +x "$bg_dir/bazel"
bg_cache="$tmp/bg-shim-cache"
run_in "$cached_ws_a" env PATH="$bg_dir:$decoy_dir:/usr/bin:/bin" REPOBIN_CACHE_DIR="$bg_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "bg-child shim run failed ($rc): $(cat "$tmp/stderr")"
bg_pid="$(cat "$bg_pid_file")"
bg_lock="$(find "$bg_cache/locks" -name 'build-shim-*.lock' | head -n 1)"
[[ -n "$bg_lock" ]] || fail "expected a per-shim-key build lock under $bg_cache/locks"
if ! perl -MFcntl=:flock -e 'open(my $fh, ">>", $ARGV[0]) or exit 2; flock($fh, LOCK_EX | LOCK_NB) or exit 1;' "$bg_lock"; then
  kill "$bg_pid" 2>/dev/null || true
  fail "backgrounded bazel child inherited fd 9 and kept build.lock held"
fi
bg_ob_lock="$(find "$bg_cache/locks" -name 'output-base-*.lock' | head -n 1)"
if [[ -n "$bg_ob_lock" ]] && ! perl -MFcntl=:flock -e 'open(my $fh, ">>", $ARGV[0]) or exit 2; flock($fh, LOCK_EX | LOCK_NB) or exit 1;' "$bg_ob_lock"; then
  kill "$bg_pid" 2>/dev/null || true
  fail "backgrounded bazel child inherited fd 8 and kept the output-base lock held"
fi
kill "$bg_pid" 2>/dev/null || true
pass "bazel child processes do not inherit flock fds 9 or 8"

# 22. shim-repobin/ prunes by last-used time (LRU) and respects the grace window.
# Force every entry onto the same last-used second so this does not depend on
# wall-clock spacing between the five builds. The active key must occupy one
# of the max slots rather than surviving as an extra directory.
prune_cache="$tmp/prune-shim-cache"
for rev in 1 2 3 4 5; do
  printf '%s\n' "fn main() { /* prune-rev-$rev */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
  run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$prune_cache" REPOBIN_SHIM_MAX_CACHE_ENTRIES=3 REPOBIN_SHIM_PRUNE_GRACE_SECS=0 bin/checkleft run
  [[ $rc -eq 0 ]] || fail "prune rev $rev failed ($rc): $(cat "$tmp/stderr")"
  perl -e '
    my $dir = $ARGV[0];
    opendir(my $dh, $dir) or exit 0;
    my $t = time();
    for my $e (readdir($dh)) {
      next if $e =~ /^\./;
      next unless -d "$dir/$e";
      utime($t, $t, "$dir/$e/.last-used", "$dir/$e");
    }
  ' "$prune_cache/shim-repobin"
done
kept_count="$(find "$prune_cache/shim-repobin" -mindepth 1 -maxdepth 1 -type d | wc -l | tr -d '[:space:]')"
[[ "$kept_count" -eq 3 ]] || fail "expected shim-repobin to be pruned to 3 entries, got $kept_count"
pass "shim-repobin cache prunes evicted entries when outside grace window"

# 23. Grace window protects recently used entries from concurrent eviction, and
#     warm hits update .last-used so hot entries survive LRU eviction.
grace_cache="$tmp/grace-shim-cache"
for rev in 1 2 3 4; do
  printf '%s\n' "fn main() { /* grace-rev-$rev */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
  run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$grace_cache" REPOBIN_SHIM_MAX_CACHE_ENTRIES=2 REPOBIN_SHIM_PRUNE_GRACE_SECS=60 bin/checkleft run
  [[ $rc -eq 0 ]] || fail "grace rev $rev failed ($rc): $(cat "$tmp/stderr")"
done
grace_kept="$(find "$grace_cache/shim-repobin" -mindepth 1 -maxdepth 1 -type d | wc -l | tr -d '[:space:]')"
[[ "$grace_kept" -eq 4 ]] || fail "grace window must protect recently used entries from eviction, got $grace_kept"

lru_cache="$tmp/lru-shim-cache"
printf '%s\n' "fn main() { /* lru-rev-1 */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$lru_cache" REPOBIN_SHIM_MAX_CACHE_ENTRIES=3 REPOBIN_SHIM_PRUNE_GRACE_SECS=0 bin/checkleft run
[[ $rc -eq 0 ]] || fail "lru rev 1 failed ($rc): $(cat "$tmp/stderr")"
rev1_dir="$(find "$lru_cache/shim-repobin" -mindepth 1 -maxdepth 1 -type d)"
[[ -d "$rev1_dir" ]] || fail "expected rev1_dir in $lru_cache/shim-repobin"

printf '%s\n' "fn main() { /* lru-rev-2 */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$lru_cache" REPOBIN_SHIM_MAX_CACHE_ENTRIES=3 REPOBIN_SHIM_PRUNE_GRACE_SECS=0 bin/checkleft run
[[ $rc -eq 0 ]] || fail "lru rev 2 failed ($rc): $(cat "$tmp/stderr")"
rev2_dir=""
for d in "$lru_cache/shim-repobin"/*; do
  [[ -d "$d" && "$d" != "$rev1_dir" ]] && rev2_dir="$d"
done
[[ -d "$rev2_dir" ]] || fail "expected rev2_dir in $lru_cache/shim-repobin"

printf '%s\n' "fn main() { /* lru-rev-3 */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$lru_cache" REPOBIN_SHIM_MAX_CACHE_ENTRIES=3 REPOBIN_SHIM_PRUNE_GRACE_SECS=0 bin/checkleft run
[[ $rc -eq 0 ]] || fail "lru rev 3 failed ($rc): $(cat "$tmp/stderr")"
rev3_dir=""
for d in "$lru_cache/shim-repobin"/*; do
  [[ -d "$d" && "$d" != "$rev1_dir" && "$d" != "$rev2_dir" ]] && rev3_dir="$d"
done
[[ -d "$rev3_dir" ]] || fail "expected rev3_dir in $lru_cache/shim-repobin"

# Explicitly age rev 1 oldest, rev 2 second-oldest, rev 3 newest (both dir mtime
# and .last-used), then warm-hit rev 1 so only rev 1's .last-used is refreshed
# while its directory mtime remains the oldest.
perl -e '
  my ($d1, $d2, $d3) = @ARGV;
  my $now = time();
  utime($now - 300, $now - 300, "$d1/.last-used", $d1);
  utime($now - 200, $now - 200, "$d2/.last-used", $d2);
  utime($now - 100, $now - 100, "$d3/.last-used", $d3);
' "$rev1_dir" "$rev2_dir" "$rev3_dir"
printf '%s\n' "fn main() { /* lru-rev-1 */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
rm -f "$bazel_log"
run_in "$cached_ws_a" env PATH="$decoy_dir:$nobazel_dir" REPOBIN_CACHE_DIR="$lru_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "lru rev-1 warm hit failed ($rc): $(cat "$tmp/stderr")"
[[ ! -e "$bazel_log" ]] || fail "lru rev-1 warm hit unexpectedly invoked bazel"
# Add rev 4 with max=3: rev 1 (recently hit via .last-used) must survive even
# though its directory mtime is oldest, and rev 2 (now oldest by .last-used)
# must be the entry evicted.
printf '%s\n' "fn main() { /* lru-rev-4 */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$lru_cache" REPOBIN_SHIM_MAX_CACHE_ENTRIES=3 REPOBIN_SHIM_PRUNE_GRACE_SECS=0 bin/checkleft run
[[ $rc -eq 0 ]] || fail "lru rev-4 failed ($rc): $(cat "$tmp/stderr")"
[[ -d "$rev1_dir" ]] || fail "rev 1 must survive LRU eviction after warm hit"
[[ ! -e "$rev2_dir" ]] || fail "rev 2 (oldest remaining by .last-used) must be evicted"
[[ -d "$rev3_dir" ]] || fail "rev 3 must survive LRU eviction"
# Confirm rev-1 is still a warm hit without bazel.
printf '%s\n' "fn main() { /* lru-rev-1 */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
rm -f "$bazel_log"
run_in "$cached_ws_a" env PATH="$decoy_dir:$nobazel_dir" REPOBIN_CACHE_DIR="$lru_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "lru rev-1 should have survived eviction ($rc): $(cat "$tmp/stderr")"
[[ ! -e "$bazel_log" ]] || fail "hot lru rev-1 was evicted instead of cold rev-2"
pass "shim cache respects grace window and evicts oldest .last-used entry (rev 2) rather than hot rev 1"

# 24. Inherited --action_env variables in .bazelrc and transitively loaded
#     extension .bzl files invalidate the shim cache key.
env_cache="$tmp/env-shim-cache"
mkdir -p "$cached_ws_a/tools/ext"
printf '%s\n' 'build --action_env=CUSTOM_TOOL_FLAG' > "$cached_ws_a/.bazelrc"
printf '%s\n' 'module(name = "mono")' 'ext = use_extension("//tools/ext:ext.bzl", "my_ext")' > "$cached_ws_a/MODULE.bazel"
printf '%s\n' 'load(":ver.bzl", "VER")' > "$cached_ws_a/tools/ext/ext.bzl"
printf '%s\n' 'VER = "1"' > "$cached_ws_a/tools/ext/ver.bzl"
rm -f "$bazel_log"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$env_cache" CUSTOM_TOOL_FLAG=alpha bin/checkleft run
[[ $rc -eq 0 ]] || fail "action_env initial run failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "action_env initial run did not invoke bazel"
# Changing CUSTOM_TOOL_FLAG must invalidate shim key.
rm -f "$bazel_log"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$env_cache" CUSTOM_TOOL_FLAG=beta bin/checkleft run
[[ $rc -eq 0 ]] || fail "action_env changed run failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "changing --action_env variable value did not invalidate shim cache"
# Editing transitively loaded :ver.bzl must invalidate shim key.
printf '%s\n' 'VER = "2"' > "$cached_ws_a/tools/ext/ver.bzl"
rm -f "$bazel_log"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$env_cache" CUSTOM_TOOL_FLAG=beta bin/checkleft run
[[ $rc -eq 0 ]] || fail "transitive bzl edit run failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "editing transitively loaded .bzl file did not invalidate shim cache"
pass "inherited --action_env values and transitive extension .bzl loads invalidate shim cache"

# 25. Without Perl on PATH, the shim skips caching rather than serving a stale
#     entry when a transitively loaded extension .bzl file changes.
noperl_dir="$tmp/noperl"
mkdir -p "$noperl_dir"
ln -s /usr/bin/* "$noperl_dir/" 2> /dev/null || true
ln -s /bin/* "$noperl_dir/" 2> /dev/null || true
rm -f "$noperl_dir/perl" "$noperl_dir/bazel" "$noperl_dir/bazelisk"
noperl_cache="$tmp/noperl-shim-cache"
printf '%s\n' 'VER = "10"' > "$cached_ws_a/tools/ext/ver.bzl"
rm -f "$bazel_log"
run_in "$cached_ws_a" env PATH="$fake_dir:$decoy_dir:$noperl_dir" REPOBIN_CACHE_DIR="$noperl_cache" CUSTOM_TOOL_FLAG=beta bin/checkleft run
[[ $rc -eq 0 ]] || fail "no-perl initial run failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "no-perl initial run did not invoke bazel"
if [[ -d "$noperl_cache/shim-repobin" ]] && [[ -n "$(find "$noperl_cache/shim-repobin" -mindepth 1 -maxdepth 1)" ]]; then
  fail "no-perl run must not publish incomplete-key entries into shim-repobin/"
fi
printf '%s\n' 'VER = "11"' > "$cached_ws_a/tools/ext/ver.bzl"
rm -f "$bazel_log"
run_in "$cached_ws_a" env PATH="$fake_dir:$decoy_dir:$noperl_dir" REPOBIN_CACHE_DIR="$noperl_cache" CUSTOM_TOOL_FLAG=beta bin/checkleft run
[[ $rc -eq 0 ]] || fail "no-perl post-edit run failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$bazel_log" ]] || fail "no-perl run after editing transitive .bzl must not use a stale shim entry"
pass "without Perl on PATH, shim skips cache so transitive .bzl edits never serve a stale entry"

# 26. Prune re-stats .last-used right before deletion so a concurrent warm hit
#     that refreshes a victim after timestamp collection spares that entry.
race_cache="$tmp/prune-race-cache"
printf '%s\n' "fn main() { /* race-rev-1 */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$race_cache" REPOBIN_SHIM_MAX_CACHE_ENTRIES=2 REPOBIN_SHIM_PRUNE_GRACE_SECS=0 bin/checkleft run
[[ $rc -eq 0 ]] || fail "race rev 1 failed ($rc): $(cat "$tmp/stderr")"
race_rev1_dir="$(find "$race_cache/shim-repobin" -mindepth 1 -maxdepth 1 -type d)"

printf '%s\n' "fn main() { /* race-rev-2 */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$race_cache" REPOBIN_SHIM_MAX_CACHE_ENTRIES=2 REPOBIN_SHIM_PRUNE_GRACE_SECS=0 bin/checkleft run
[[ $rc -eq 0 ]] || fail "race rev 2 failed ($rc): $(cat "$tmp/stderr")"
race_rev2_dir=""
for d in "$race_cache/shim-repobin"/*; do
  [[ -d "$d" && "$d" != "$race_rev1_dir" ]] && race_rev2_dir="$d"
done

# Age rev 1 oldest so it is selected as the victim when rev 3 is inserted.
perl -e '
  my ($d1, $d2) = @ARGV;
  my $now = time();
  utime($now - 300, $now - 300, "$d1/.last-used", $d1);
  utime($now - 100, $now - 100, "$d2/.last-used", $d2);
' "$race_rev1_dir" "$race_rev2_dir"

# Hook runs right between timestamp collection and victim removal, simulating
# a concurrent warm hit refreshing the chosen victim's .last-used.
prune_hook="$tmp/prune-refresh-hook.sh"
hook_log="$tmp/prune-hook.log"
printf '%s\n' \
  '#!/bin/sh' \
  'dir="$1"; shift' \
  'for v in "$@"; do' \
  "  echo \"\$v\" >> '$hook_log'" \
  '  touch "$dir/$v/.last-used"' \
  'done' \
  > "$prune_hook"
chmod +x "$prune_hook"
rm -f "$hook_log"

printf '%s\n' "fn main() { /* race-rev-3 */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$race_cache" REPOBIN_SHIM_MAX_CACHE_ENTRIES=2 REPOBIN_SHIM_PRUNE_GRACE_SECS=0 REPOBIN_SHIM_PRUNE_HOOK="$prune_hook" bin/checkleft run
[[ $rc -eq 0 ]] || fail "race rev 3 failed ($rc): $(cat "$tmp/stderr")"
[[ -f "$hook_log" ]] || fail "prune hook did not fire for victim"
grep -qx "$(basename -- "$race_rev1_dir")" "$hook_log" || fail "expected rev 1 to be chosen as victim, got: $(cat "$hook_log")"
[[ -d "$race_rev1_dir" ]] || fail "victim refreshed between stat and delete must be spared by prune re-stat"

# Confirm rev 1 still serves a warm hit without Bazel.
printf '%s\n' "fn main() { /* race-rev-1 */ }" > "$cached_ws_a/tools/repobin/src/main.rs"
rm -f "$bazel_log"
run_in "$cached_ws_a" env PATH="$decoy_dir:$nobazel_dir" REPOBIN_CACHE_DIR="$race_cache" bin/checkleft run
[[ $rc -eq 0 ]] || fail "spared rev 1 warm hit failed ($rc): $(cat "$tmp/stderr")"
[[ ! -e "$bazel_log" ]] || fail "spared rev 1 unexpectedly invoked bazel"
pass "prune re-stat spares a victim concurrently refreshed between timestamp collection and deletion"

# 27. Deleting the cached repobin binary inside shim-repobin/<key>/ announces the
#     missing binary on stderr and rebuilds with --remote_download_outputs=toplevel
#     placed AFTER caller minimal flags.
evict_cache="$tmp/evict-rebuild-cache"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$evict_cache" REPOBIN_BAZEL_FLAGS="--remote_download_minimal" bin/checkleft run
[[ $rc -eq 0 ]] || fail "evict initial build failed ($rc): $(cat "$tmp/stderr")"
evict_entry_dir="$(find "$evict_cache/shim-repobin" -mindepth 1 -maxdepth 1 -type d)"
rm -f "$evict_entry_dir/repobin" "$bazel_log"
run_in "$cached_ws_a" env REPOBIN_CACHE_DIR="$evict_cache" REPOBIN_BAZEL_FLAGS="--remote_download_minimal" bin/checkleft run
[[ $rc -eq 0 ]] || fail "missing shim binary rebuild failed ($rc): $(cat "$tmp/stderr")"
grep -q 'cached repobin at .* is missing or not executable; rebuilding' "$tmp/stderr" \
  || fail "expected missing-shim rebuild diagnostic on stderr: $(cat "$tmp/stderr")"
grep -q -- '--remote_download_minimal --remote_download_outputs=toplevel' "$bazel_log" \
  || fail "expected --remote_download_outputs=toplevel after caller minimal flag: $(cat "$bazel_log")"
[[ -f "$evict_entry_dir/repobin" && -x "$evict_entry_dir/repobin" ]] || fail "rebuilt shim binary was not re-staged"
pass "missing cached shim binary announces and rebuilds with toplevel download overriding minimal"

echo "all repobin shim checks passed"
