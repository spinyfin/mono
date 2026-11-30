#!/usr/bin/env bash
# repobin-shim.sh — bootstrap shim that stands in for a `repobin install`ed
# tool symlink in a workspace's gitignored bin/.
#
# Why this exists
#
#   CI populates bin/ with the real thing: `.buildkite/steps/ci-env.sh` builds
#   //tools/repobin:repobin and runs `repobin install --bin-dir bin/`, so CI's
#   `bin/checkleft` is repobin dispatching //tools/checkleft:checkleft, built
#   from the checkout under test. Cube workspaces never ran that step, so a
#   worker that tried `./bin/checkleft run` found nothing and fell back to
#   whatever `checkleft` happened to be on PATH — on a developer host, an
#   ancient `cargo install checkleft`. A gate that passed there said nothing
#   about the gate CI enforces.
#
#   A lease has a hard time budget (the Boss engine bounds `cube workspace
#   lease` at ~90s), so cube's setup step cannot afford `bazel build` on a cold
#   workspace. Instead `.cube/setup.yaml` runs install-workspace-shims.sh,
#   which reads this checkout's workspace-shim-policy and symlinks every
#   eligible REPOBIN.toml tool name in bin/ to THIS script. The engine-owned
#   boss/boss-event/bossctl/cube names are skipped by that policy. The
#   shim defers the build to first use and caches the built `repobin` binary
#   under the shared repobin cache directory keyed by the content of repobin's
#   sources, lockfiles, toolchain config, and build flags:
#
#     1. on a cache hit, run the cached `repobin` binary directly without
#        spawning Bazel at all;
#     2. on a miss, build //tools/repobin:repobin once (in repobin's dedicated
#        Bazel output base when outside CI, serialized across workspaces via
#        flock) and populate the shared cache;
#     3. exec that repobin — `repobin exec <tool> -- "$@"` (or the repobin
#        CLI itself for bin/repobin) — which in turn runs a content-cached
#        tool binary or builds on miss with the caller's cwd intact.
#
# Guarantees
#
#   * It NEVER searches PATH for the tool, and never for repobin either. If
#     anything above fails the shim exits non-zero naming what it tried;
#     there is no fallback binary.
#   * It refuses tools REPOBIN.toml does not declare, and refuses to run
#     from a cwd outside the checkout, so it cannot dispatch some other
#     repo's (or repobin default-mode's) copy.
#   * Every invocation prints one provenance line on stderr (suppress with
#     REPOBIN_SHIM_QUIET=1) so a transcript shows which checkout and target
#     actually ran.
#
# Honors the same bazel env knobs repobin does: CI_BAZEL_STARTUP_FLAGS
# (startup options), REPOBIN_BAZEL_FLAGS (build/cquery options),
# REPOBIN_CACHE_DIR, REPOBIN_NO_DISPATCH_CACHE, REPOBIN_OUTPUT_BASE, and
# REPOBIN_NO_DEDICATED_OUTPUT_BASE.
#
# No here-documents or here-strings: macOS /bin/bash 3.2 materializes them in
# a fixed temp dir that Bazel's Seatbelt test sandbox denies writing to.
#
# Tested by //tools/repobin/shim:repobin_shim_test.
set -euo pipefail

die() {
  printf 'repobin-shim: %s\n' "$@" >&2
  exit 1
}

tool="$(basename -- "$0")"

case "$tool" in
  *.sh)
    die "invoke this script through a bin/<tool> symlink (see install-workspace-shims.sh), not directly"
    ;;
esac

# The checkout root is the nearest ancestor of the invoked symlink's
# directory that holds a REPOBIN.toml — for an installed `<root>/bin/<tool>`
# that is one level up. Then confirm the symlink really resolves to this
# file in that checkout (bash's builtin `-ef` compares inodes through
# symlinks), so a link planted elsewhere can never dispatch a different
# checkout's tools. Deliberately no `readlink`/`realpath`: the shim must run
# in environments with only a minimal audited toolset (see
# tools/test-sandbox/repositories.bzl).
root="$(cd -- "$(dirname -- "$0")" && pwd -P)"
while [[ ! -f "$root/REPOBIN.toml" ]]; do
  if [[ "$root" == / ]]; then
    die "no REPOBIN.toml found above $(cd -- "$(dirname -- "$0")" && pwd -P); install this shim as <checkout>/bin/<tool> (see install-workspace-shims.sh)"
  fi
  root="$(dirname -- "$root")"
done
config="$root/REPOBIN.toml"
self="$root/tools/repobin/shim/repobin-shim.sh"
[[ "$0" -ef "$self" ]] || die "$0 does not resolve to $self; refusing to dispatch from a checkout this shim does not belong to"

cwd="$(pwd -P)"
case "$cwd/" in
  "$root"/*) ;;
  *)
    die "refusing to run \`$tool\` from $cwd: not inside the checkout at $root" \
      "repobin resolves tools from the working directory, so run it from inside the workspace"
    ;;
esac

target=
if [[ "$tool" != repobin ]]; then
  if awk -v hdr="[tools.$tool]" '
      { line = $0; sub(/^[[:space:]]+/, "", line); sub(/[[:space:]]+$/, "", line) }
      line == hdr { found = 1; exit }
      END { exit !found }
    ' "$config"; then
    target="$(awk -v hdr="[tools.$tool]" '
      { line = $0; sub(/^[[:space:]]+/, "", line); sub(/[[:space:]]+$/, "", line) }
      line == hdr { in_section = 1; next }
      /^\[/ { in_section = 0 }
      in_section && /^target[[:space:]]*=/ {
        sub(/^target[[:space:]]*=[[:space:]]*"/, "")
        sub(/".*$/, "")
        print
        exit
      }' "$config")"
    [[ -n "$target" ]] || target="(target per REPOBIN.toml)"
  elif awk -v hdr="[pins.$tool]" '
      { line = $0; sub(/^[[:space:]]+/, "", line); sub(/[[:space:]]+$/, "", line) }
      line == hdr { found = 1; exit }
      END { exit !found }
    ' "$config"; then
    target="(pinned upstream tag per REPOBIN.toml)"
  else
    die "\`$tool\` is not declared in $config; refusing to run it" \
      "this shim never falls back to a PATH copy of \`$tool\`"
  fi
fi

emit_provenance_and_exec() {
  local repobin_bin="$1"
  local repobin_label="$2"
  shift 2
  if [[ -z "${REPOBIN_SHIM_QUIET:-}" ]]; then
    if [[ "$tool" == repobin ]]; then
      printf 'repobin-shim: repobin -> %s (built from %s)\n' "$repobin_label" "$root" >&2
    else
      printf 'repobin-shim: %s -> %s built from %s via `%s exec %s` (never a PATH copy)\n' \
        "$tool" "$target" "$root" "$repobin_label" "$tool" >&2
    fi
  fi
  if [[ "$tool" == repobin ]]; then
    exec "$repobin_bin" "$@"
  fi
  exec "$repobin_bin" exec "$tool" -- "$@"
}

# Resolve repobin's cache directory with the same precedence as cache.rs.
cache_root=""
if [[ -z "${REPOBIN_NO_DISPATCH_CACHE+x}" ]]; then
  if [[ -n "${REPOBIN_CACHE_DIR:-}" ]]; then
    cache_root="$REPOBIN_CACHE_DIR"
  elif [[ -n "${XDG_CACHE_HOME:-}" ]]; then
    cache_root="$XDG_CACHE_HOME/repobin"
  elif [[ -n "${HOME:-}" ]]; then
    cache_root="$HOME/.cache/repobin"
  fi
fi

hash_cmd=()
if command -v sha256sum >/dev/null 2>&1; then
  hash_cmd=(sha256sum)
elif command -v shasum >/dev/null 2>&1; then
  hash_cmd=(shasum -a 256)
fi

hash_file() {
  "${hash_cmd[@]}" "$1" | awk '{ print $1 }'
}

emit_bazelrc_effective_lines() {
  local rc_file="$1"
  local depth="${2:-0}"
  [[ "$depth" -lt 16 && -f "$rc_file" ]] || return 0
  awk -v ws="$root" '
    {
      sub(/\r$/, "")
      line = $0
      sub(/[[:space:]]*#.*$/, "", line)
      sub(/^[[:space:]]+/, "", line)
      sub(/[[:space:]]+$/, "", line)
      if (line == "" || line ~ /^startup([:[:space:]]|$)/) next
      if (line ~ /^(import|try-import)[[:space:]]+/) {
        imp = line
        sub(/^(import|try-import)[[:space:]]+/, "", imp)
        gsub(/^["'\'']|["'\'']$/, "", imp)
        sub(/^%workspace%/, ws, imp)
        if (imp !~ /^\//) imp = ws "/" imp
        print "__import__:" imp
        next
      }
      print line
    }
  ' "$rc_file" | while IFS= read -r item; do
    case "$item" in
      __import__:*)
        emit_bazelrc_effective_lines "${item#__import__:}" "$((depth + 1))"
        ;;
      *)
        printf '%s\n' "$item"
        ;;
    esac
  done
}

# Compute a content key for //tools/repobin:repobin only when repobin's own
# package sources are present in the checkout (synthetic test workspaces that
# omit tools/repobin/BUILD.bazel exercise the uncached Bazel path directly).
cached_repobin=""
if [[ -n "$cache_root" && ${#hash_cmd[@]} -gt 0 && -f "$root/tools/repobin/BUILD.bazel" && -f "$root/tools/repobin/src/main.rs" ]]; then
  shim_key="$(
    {
      printf 'shim-v1\nos=%s\n' "$(uname -sm 2>/dev/null || echo unknown)"
      printf 'ci_startup=%s\n' "${CI_BAZEL_STARTUP_FLAGS:-}"
      printf 'bazel_flags=%s\n' "${REPOBIN_BAZEL_FLAGS:-}"
      printf 'dev_dir=%s\nsdkroot=%s\n' "${DEVELOPER_DIR:-}" "${SDKROOT:-}"
      emit_bazelrc_effective_lines "/etc/bazel.bazelrc"
      emit_bazelrc_effective_lines "$root/.bazelrc"
      if [[ -n "${HOME:-}" ]]; then
        emit_bazelrc_effective_lines "$HOME/.bazelrc"
      fi
      for rel in .bazelversion .bazelignore MODULE.bazel MODULE.bazel.lock WORKSPACE WORKSPACE.bazel WORKSPACE.bzlmod Cargo.toml Cargo.lock rust-toolchain.toml rust-toolchain tools/repobin/BUILD.bazel tools/repobin/Cargo.toml; do
        if [[ -f "$root/$rel" ]]; then
          printf 'present:%s:%s\n' "$rel" "$(hash_file "$root/$rel")"
        else
          printf 'absent:%s\n' "$rel"
        fi
      done
      find "$root/tools/repobin/src" -type f | LC_ALL=C sort | while IFS= read -r src_file; do
        rel_src="${src_file#"$root/"}"
        printf 'src:%s:%s\n' "$rel_src" "$(hash_file "$src_file")"
      done
      if [[ -d "$root/third_party/patches" ]]; then
        find "$root/third_party/patches" -type f | LC_ALL=C sort | while IFS= read -r patch_file; do
          rel_patch="${patch_file#"$root/"}"
          printf 'patch:%s:%s\n' "$rel_patch" "$(hash_file "$patch_file")"
        done
      fi
    } | "${hash_cmd[@]}" | awk '{ print $1 }'
  )"
  cached_repobin="$cache_root/shim-repobin/$shim_key/repobin"
  if [[ -x "$cached_repobin" ]]; then
    emit_provenance_and_exec "$cached_repobin" "$cached_repobin" "$@"
  fi
fi

bazel_bin="$(command -v bazel || command -v bazelisk || true)"
[[ -n "$bazel_bin" ]] || die "cannot build repobin: neither \`bazel\` nor \`bazelisk\` is on PATH (PATH=$PATH)" \
  "install bazel(isk); this shim will not fall back to a PATH copy of \`$tool\`"

# Word-split the same way CI expands its unquoted $BAZEL_STARTUP_FLAGS,
# without bash here-strings (which materialize temp files under /tmp on 3.2).
startup_flags=()
if [[ -n "${CI_BAZEL_STARTUP_FLAGS:-}" ]]; then
  set -f
  # shellcheck disable=SC2206
  startup_flags=(${CI_BAZEL_STARTUP_FLAGS})
  set +f
fi
build_flags=()
if [[ -n "${REPOBIN_BAZEL_FLAGS:-}" ]]; then
  set -f
  # shellcheck disable=SC2206
  build_flags=(${REPOBIN_BAZEL_FLAGS})
  set +f
fi

dedicated_output_base=""
if [[ -z "${REPOBIN_NO_DEDICATED_OUTPUT_BASE:-}" ]]; then
  if [[ -n "${REPOBIN_OUTPUT_BASE:-}" ]]; then
    dedicated_output_base="$REPOBIN_OUTPUT_BASE"
  elif [[ ${#startup_flags[@]} -eq 0 && -n "$cache_root" && ( -f "$root/MODULE.bazel" || -f "$root/WORKSPACE" || -f "$root/WORKSPACE.bazel" ) ]]; then
    dedicated_output_base="$cache_root/bazel-output-base"
  fi
fi

effective_startup_flags=()
extra_isolated_build_flags=()
if [[ -n "$dedicated_output_base" ]]; then
  effective_startup_flags+=("--output_base=$dedicated_output_base" "--max_idle_secs=1800")
  extra_isolated_build_flags+=(
    "--experimental_convenience_symlinks=ignore"
    "--remote_download_outputs=toplevel"
    "--compilation_mode=opt"
  )
fi
if [[ ${#startup_flags[@]} -gt 0 ]]; then
  effective_startup_flags+=("${startup_flags[@]}")
fi

# `${arr[@]+"${arr[@]}"}` keeps `set -u` happy on bash 3.2 when the array
# is empty.
quiet_flags=(--color=no --curses=no --noshow_progress --ui_event_filters=-info)
repobin_target='//tools/repobin:repobin'

# Acquire the shared cross-process build lock when using the shared cache or
# dedicated output base so concurrent workspaces build once and never collide
# on repobin's Bazel server.
lock_held=0
if [[ -n "$cache_root" ]] && command -v perl >/dev/null 2>&1; then
  mkdir -p "$cache_root/locks"
  exec 9>>"$cache_root/locks/build.lock"
  if perl -MFcntl=:flock -e 'open(my $fh, "<&=", 9) or exit 1; flock($fh, LOCK_EX) or exit 1;'; then
    lock_held=1
  fi
fi

release_lock() {
  if [[ "$lock_held" -eq 1 ]]; then
    exec 9>&- || true
    lock_held=0
  fi
}

# Re-check cache after acquiring the single-flight lock in case a sibling
# workspace just finished building //tools/repobin:repobin.
if [[ -n "$cached_repobin" && -x "$cached_repobin" ]]; then
  release_lock
  emit_provenance_and_exec "$cached_repobin" "$cached_repobin" "$@"
fi

log="$(mktemp "${TMPDIR:-/tmp}/repobin-shim.XXXXXX")"
cleanup() {
  rm -f "$log"
  release_lock
}
trap cleanup EXIT

if ! (
  cd -- "$root" &&
    "$bazel_bin" ${effective_startup_flags[@]+"${effective_startup_flags[@]}"} build \
      "${quiet_flags[@]}" --show_result=0 \
      ${extra_isolated_build_flags[@]+"${extra_isolated_build_flags[@]}"} \
      ${build_flags[@]+"${build_flags[@]}"} -- "$repobin_target"
) >"$log" 2>&1; then
  cat "$log" >&2
  die "bazel build $repobin_target failed in $root (bazel output above)" \
    "refusing to fall back to a PATH copy of \`$tool\`"
fi

# Locate the binary the build just produced. `cquery --output=files` reports
# it relative to the workspace execution root (bazel-out/<config>/bin/...).
exe_rel="$(
  (
    cd -- "$root" &&
      "$bazel_bin" ${effective_startup_flags[@]+"${effective_startup_flags[@]}"} cquery \
        "${quiet_flags[@]}" \
        ${extra_isolated_build_flags[@]+"${extra_isolated_build_flags[@]}"} \
        ${build_flags[@]+"${build_flags[@]}"} \
        --output=files -- "$repobin_target"
  ) 2>>"$log" | grep -m1 '^bazel-out/' || true
)"
[[ -n "$exe_rel" ]] || {
  cat "$log" >&2
  die "bazel cquery --output=files $repobin_target reported no bazel-out/ file (output above)"
}

repobin=""
if [[ -n "$dedicated_output_base" ]]; then
  if [[ -x "$dedicated_output_base/execroot/_main/$exe_rel" ]]; then
    repobin="$dedicated_output_base/execroot/_main/$exe_rel"
  else
    output_path="$(
      (cd -- "$root" && "$bazel_bin" ${effective_startup_flags[@]+"${effective_startup_flags[@]}"} info output_path) 2>>"$log" || true
    )"
    if [[ -n "$output_path" && -x "${output_path}/${exe_rel#bazel-out/}" ]]; then
      repobin="${output_path}/${exe_rel#bazel-out/}"
    fi
  fi
fi
if [[ -z "$repobin" ]]; then
  repobin="$root/$exe_rel"
  if [[ ! -x "$repobin" ]]; then
    output_path="$(
      (cd -- "$root" && "$bazel_bin" ${effective_startup_flags[@]+"${effective_startup_flags[@]}"} info output_path) 2>>"$log" || true
    )"
    repobin="${output_path}/${exe_rel#bazel-out/}"
  fi
fi
[[ -x "$repobin" ]] || {
  cat "$log" >&2
  die "built repobin is not executable at $root/$exe_rel (nor under \`bazel info output_path\`)"
}

if [[ -n "$cached_repobin" ]]; then
  mkdir -p "$(dirname -- "$cached_repobin")"
  tmp_bin="${cached_repobin}.tmp.$$"
  cp "$repobin" "$tmp_bin"
  chmod 0755 "$tmp_bin"
  mv -f "$tmp_bin" "$cached_repobin"
  repobin="$cached_repobin"
fi

# `exec` replaces this process, so the EXIT trap would never run.
cleanup
trap - EXIT
emit_provenance_and_exec "$repobin" "$exe_rel" "$@"
