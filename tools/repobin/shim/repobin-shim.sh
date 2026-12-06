#!/usr/bin/env bash
# repobin-shim.sh — bootstrap shim that stands in for a `repobin install`ed
# tool symlink in a workspace's gitignored bin/.
#
# Why this exists
#
#   CI populates bin/ with the real thing: `.buildkite/steps/ci-env.sh` builds
#   //tools/repobin:repobin and runs `repobin install --bin-dir bin/`, so CI's
#   `bin/checkleft` is repobin dispatching //tools/checkleft:checkleft_opt, built
#   from the checkout under test, an opt-transitioned wrapper around
#   //tools/checkleft:checkleft. Cube workspaces never ran that step, so a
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
#        Bazel output base when outside CI, single-flight per bootstrap content
#        key) and populate the shared cache;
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
# (startup options), REPOBIN_BAZEL_FLAGS (options for every bazel command),
# REPOBIN_BAZEL_BUILD_FLAGS (build/cquery-only options),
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

# Derive a filesystem-safe repository identifier from MODULE.bazel or
# WORKSPACE* matching build_env::repo_identity so sibling workspaces of the
# same repo share one dedicated output base while unrelated repositories stay
# isolated.
compute_repo_id() {
  local raw=""
  if [[ -f "$root/MODULE.bazel" ]]; then
    raw="$(awk '
      { sub(/#.*/, ""); buf = buf " " $0 }
      END {
        if (match(buf, /module[[:space:]]*\([^)]*\)/)) {
          body = substr(buf, RSTART, RLENGTH)
          if (match(body, /name[[:space:]]*=[[:space:]]*["'\''][^"'\'']+["'\'']/)) {
            m = substr(body, RSTART, RLENGTH)
            sub(/^name[[:space:]]*=[[:space:]]*["'\'']/, "", m)
            sub(/["'\'']$/, "", m)
            gsub(/[^A-Za-z0-9._-]/, "", m)
            print substr(m, 1, 64)
          }
        }
      }
    ' "$root/MODULE.bazel")"
  fi
  if [[ -z "$raw" ]]; then
    local wsf=""
    for wsf in "$root/WORKSPACE.bazel" "$root/WORKSPACE"; do
      if [[ -f "$wsf" ]]; then
        raw="$(awk '
          { sub(/#.*/, ""); buf = buf " " $0 }
          END {
            if (match(buf, /workspace[[:space:]]*\([^)]*\)/)) {
              body = substr(buf, RSTART, RLENGTH)
              if (match(body, /name[[:space:]]*=[[:space:]]*["'\''][^"'\'']+["'\'']/)) {
                m = substr(body, RSTART, RLENGTH)
                sub(/^name[[:space:]]*=[[:space:]]*["'\'']/, "", m)
                sub(/["'\'']$/, "", m)
                gsub(/[^A-Za-z0-9._-]/, "", m)
                print substr(m, 1, 64)
              }
            }
          }
        ' "$wsf")"
        [[ -n "$raw" ]] && break
      fi
    done
  fi
  if [[ -n "$raw" ]]; then
    printf '%s' "$raw"
  else
    printf 'default'
  fi
}

resolve_bazelrc_path() {
  local raw="$1"
  case "$raw" in
    %workspace%/*) printf '%s/%s' "$root" "${raw#%workspace%/}" ;;
    %workspace%) printf '%s' "$root" ;;
    /*) printf '%s' "$raw" ;;
    *) printf '%s/%s' "$root" "$raw" ;;
  esac
}

emit_bazelrc_effective_lines() {
  local rc_file="$1"
  local required="${2:-0}"
  local depth="${3:-0}"
  [[ "$depth" -lt 16 ]] || return 0
  if [[ ! -f "$rc_file" ]]; then
    if [[ "$required" -eq 1 ]]; then
      printf '__missing_required_bazelrc__:%s\n' "$(basename -- "$rc_file")"
    fi
    return 0
  fi
  awk -v ws="$root" '
    {
      sub(/\r$/, "")
      if (substr($0, length($0), 1) == "\\") {
        acc = acc substr($0, 1, length($0) - 1)
        next
      }
      line = acc $0
      acc = ""
      # Strip unquoted # comments.
      in_s = 0; in_d = 0; esc = 0; out = ""
      for (i = 1; i <= length(line); i++) {
        c = substr(line, i, 1)
        if (esc) { out = out "\\" c; esc = 0; continue }
        if (c == "\\" && !in_s) { esc = 1; continue }
        if (c == "\047" && !in_d) { in_s = !in_s }
        else if (c == "\"" && !in_s) { in_d = !in_d }
        else if (c == "#" && !in_s && !in_d) { break }
        out = out c
      }
      if (esc) out = out "\\"
      line = out
      sub(/^[[:space:]]+/, "", line)
      sub(/[[:space:]]+$/, "", line)
      if (line == "" || line ~ /^startup([:[:space:]]|$)/) next
      if (line ~ /^(import|try-import)[[:space:]]+/) {
        req = (line ~ /^import[[:space:]]+/) ? 1 : 0
        imp = line
        sub(/^(import|try-import)[[:space:]]+/, "", imp)
        gsub(/\\ /, " ", imp)
        gsub(/^["'\'']|["'\'']$/, "", imp)
        sub(/^%workspace%/, ws, imp)
        if (imp !~ /^\//) imp = ws "/" imp
        print "__import__:" req ":" imp
        next
      }
      print line
    }
  ' "$rc_file" | while IFS= read -r item; do
    case "$item" in
      __import__:1:*)
        emit_bazelrc_effective_lines "${item#__import__:1:}" 1 "$((depth + 1))"
        ;;
      __import__:0:*)
        emit_bazelrc_effective_lines "${item#__import__:0:}" 0 "$((depth + 1))"
        ;;
      *)
        printf '%s\n' "$item"
        ;;
    esac
  done
}

# Word-split startup/build flags and resolve the dedicated output base BEFORE
# computing shim_key so effective compilation mode (--compilation_mode=opt vs
# fastbuild), explicit --bazelrc files, and the dedicated-output-base toggle
# are all covered by the bootstrap cache key.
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
if [[ -n "${REPOBIN_BAZEL_BUILD_FLAGS:-}" ]]; then
  set -f
  # shellcheck disable=SC2206
  step_build_flags=(${REPOBIN_BAZEL_BUILD_FLAGS})
  set +f
  build_flags+=(${step_build_flags[@]+"${step_build_flags[@]}"})
fi

repo_id="$(compute_repo_id)"
dedicated_output_base=""
if [[ -z "${REPOBIN_NO_DEDICATED_OUTPUT_BASE:-}" ]]; then
  if [[ -n "${REPOBIN_OUTPUT_BASE:-}" ]]; then
    dedicated_output_base="$REPOBIN_OUTPUT_BASE"
  elif [[ ${#startup_flags[@]} -eq 0 && -n "$cache_root" && ( -f "$root/MODULE.bazel" || -f "$root/WORKSPACE" || -f "$root/WORKSPACE.bazel" ) ]]; then
    dedicated_output_base="$cache_root/bazel-output-base/$repo_id"
  fi
fi

effective_startup_flags=()
extra_isolated_build_flags=()
if [[ -n "$dedicated_output_base" ]]; then
  # Local dedicated-output-base idle only. CI sets CI_BAZEL_STARTUP_FLAGS, so
  # this branch is skipped and CI's idle from bazel-startup-flags.sh applies.
  effective_startup_flags+=("--output_base=$dedicated_output_base" "--max_idle_secs=1800")
  extra_isolated_build_flags+=(
    "--experimental_convenience_symlinks=ignore"
    "--compilation_mode=opt"
  )
fi
if [[ ${#startup_flags[@]} -gt 0 ]]; then
  effective_startup_flags+=("${startup_flags[@]}")
fi

# Emit all Cargo workspace member Cargo.toml paths (repo-relative) from root
# Cargo.toml [workspace].members (with glob expansion) and MODULE.bazel.lock
# FILE:@@//.../Cargo.toml entries, mirroring build_env::collect_cargo_workspace_member_manifests.
emit_cargo_member_manifests() {
  {
    if [[ -f "$root/Cargo.toml" ]]; then
      awk '
        /^\[workspace\]/ { in_ws = 1; next }
        /^\[/ { in_ws = 0; in_mem = 0; next }
        in_ws && /^[[:space:]]*members[[:space:]]*=/ { in_mem = 1 }
        in_mem {
          line = $0
          sub(/#.*/, "", line)
          while (match(line, /"[^"]+"/)) {
            m = substr(line, RSTART + 1, RLENGTH - 2)
            sub(/^\.\//, "", m)
            sub(/\/+$/, "", m)
            if (m != "") print m
            line = substr(line, RSTART + RLENGTH)
          }
          if (index($0, "]") > 0) in_mem = 0
        }
      ' "$root/Cargo.toml" | while IFS= read -r member; do
        case "$member" in
          *\**|*\?*|*\[*)
            for expanded in "$root"/$member/Cargo.toml; do
              if [[ -f "$expanded" ]]; then
                printf '%s\n' "${expanded#"$root/"}"
              fi
            done
            ;;
          *)
            printf '%s/Cargo.toml\n' "$member"
            ;;
        esac
      done
    fi
    if [[ -f "$root/MODULE.bazel.lock" ]]; then
      awk '
        /FILE:@@\/\// {
          idx = index($0, "FILE:@@//")
          rest = substr($0, idx + 9)
          sub(/[[:space:]].*$/, "", rest)
          if (rest ~ /\/Cargo\.toml$/) print rest
        }
      ' "$root/MODULE.bazel.lock"
    fi
  } | LC_ALL=C sort -u
}

# Hash a newline-separated list of repo-relative paths in one hash_cmd batch
# for existing files, printing present/absent markers in deterministic order.
hash_rel_list() {
  local prefix="$1"
  local existing=()
  local missing=()
  local rel=""
  while IFS= read -r rel; do
    [[ -n "$rel" ]] || continue
    if [[ -f "$root/$rel" ]]; then
      existing+=("$root/$rel")
    else
      missing+=("$rel")
    fi
  done
  if [[ ${#existing[@]} -gt 0 ]]; then
    "${hash_cmd[@]}" "${existing[@]}" | awk -v pfx="$prefix" -v root_pfx="$root/" '
      {
        sha = $1
        path = substr($0, index($0, $2))
        if (index(path, root_pfx) == 1) path = substr(path, length(root_pfx) + 1)
        printf "%s:present:%s:%s\n", pfx, path, sha
      }
    '
  fi
  if [[ ${#missing[@]} -gt 0 ]]; then
    for rel in "${missing[@]}"; do
      printf '%s:absent:%s\n' "$prefix" "$rel"
    done
  fi
}

# Emit repo-relative paths referenced from MODULE.bazel plus any first-party
# `.bzl` files transitively loaded by those extension `.bzl` files (matching
# build_env::collect_module_bazel_referenced_files).
emit_module_bazel_refs() {
  [[ -f "$root/MODULE.bazel" ]] || return 0
  if command -v perl >/dev/null 2>&1; then
    perl -e '
      use strict;
      use warnings;
      my ($root) = @ARGV;
      my %out;
      my %visited_bzl;
      my @queue;

      sub record_pkg_builds {
        my ($norm) = @_;
        return unless $norm =~ m{^//(.*)$};
        my $rest = $1;
        my ($pkg) = split(/:/, $rest, 2);
        $pkg //= "";
        my $dir = $pkg eq "" ? $root : "$root/$pkg";
        for my $b ("BUILD.bazel", "BUILD") {
          my $p = $pkg eq "" ? $b : "$pkg/$b";
          $out{$p} = 1 if -f "$dir/$b";
        }
      }

      sub label_to_rel {
        my ($norm) = @_;
        return undef unless $norm =~ m{^//(.*)$};
        my $rest = $1;
        if ($rest =~ m{^(.*):(.*)$}) {
          return $1 eq "" ? $2 : "$1/$2";
        }
        return $rest;
      }

      sub add_label {
        my ($norm) = @_;
        $norm =~ s/^@@//;
        return unless $norm =~ m{^//};
        my $rel = label_to_rel($norm);
        if (defined $rel && -f "$root/$rel") {
          $out{$rel} = 1;
          if ($rel =~ /\.bzl$/ && !$visited_bzl{$rel}++) {
            push @queue, $rel;
          }
        }
        record_pkg_builds($norm);
      }

      if (open(my $fh, "<", "$root/MODULE.bazel")) {
        while (my $line = <$fh>) {
          $line =~ s/#.*//;
          while ($line =~ /"((?:@@)?\/\/[^"]+)"/g) {
            add_label($1);
          }
        }
        close($fh);
      }

      while (my $bzl = pop @queue) {
        open(my $bfh, "<", "$root/$bzl") or next;
        my $content = "";
        while (my $line = <$bfh>) {
          # Strip unquoted # comments.
          my ($in_s, $in_d, $esc, $clean) = (0, 0, 0, "");
          for my $i (0 .. length($line) - 1) {
            my $c = substr($line, $i, 1);
            if ($esc) { $clean .= $c; $esc = 0; next; }
            if ($c eq "\\" && ($in_s || $in_d)) { $clean .= $c; $esc = 1; next; }
            if ($c eq "\x27" && !$in_d) { $in_s = !$in_s; }
            elsif ($c eq "\"" && !$in_s) { $in_d = !$in_d; }
            elsif ($c eq "#" && !$in_s && !$in_d) { last; }
            $clean .= $c;
          }
          $content .= "$clean\n";
        }
        close($bfh);

        my $pkg = $bzl;
        $pkg = ($pkg =~ m{/}) ? ($pkg =~ s{/[^/]+$}{}r) : "";
        while ($content =~ /(?<![A-Za-z0-9_.])load\(\s*(?:"([^"]+)"|\x27([^\x27]+)\x27)/g) {
          my $lbl = defined $1 ? $1 : $2;
          $lbl =~ s/^@@//;
          if ($lbl =~ /^:(.*)$/) {
            my $resolved = $pkg eq "" ? "//:$1" : "//$pkg:$1";
            add_label($resolved);
          } elsif ($lbl =~ m{^//}) {
            add_label($lbl);
          }
        }
      }

      for my $k (sort keys %out) {
        print "$k\n";
      }
    ' "$root"
  fi
}

collect_effective_bazelrc_lines() {
  local no_sys=0 no_ws=0 no_home=0
  local i=0
  while [[ $i -lt ${#startup_flags[@]} ]]; do
    case "${startup_flags[$i]}" in
      --nosystem_rc) no_sys=1 ;;
      --noworkspace_rc) no_ws=1 ;;
      --nohome_rc) no_home=1 ;;
    esac
    i=$((i + 1))
  done
  [[ "$no_sys" -eq 0 ]] && emit_bazelrc_effective_lines "/etc/bazel.bazelrc" 0
  [[ "$no_ws" -eq 0 ]] && emit_bazelrc_effective_lines "$root/.bazelrc" 0
  if [[ "$no_home" -eq 0 && -n "${HOME:-}" ]]; then
    emit_bazelrc_effective_lines "$HOME/.bazelrc" 0
  fi
  i=0
  while [[ $i -lt ${#startup_flags[@]} ]]; do
    local f="${startup_flags[$i]}"
    local rc_arg=""
    case "$f" in
      --bazelrc=*) rc_arg="${f#--bazelrc=}" ;;
      --bazelrc)
        if [[ $((i + 1)) -lt ${#startup_flags[@]} ]]; then
          i=$((i + 1))
          rc_arg="${startup_flags[$i]}"
        fi
        ;;
    esac
    if [[ -n "$rc_arg" && "$rc_arg" != "/dev/null" ]]; then
      emit_bazelrc_effective_lines "$(resolve_bazelrc_path "$rc_arg")" 1
    fi
    i=$((i + 1))
  done
}

# Compute a content key for //tools/repobin:repobin.
#
# Covers the same build-environment axes as build_env::compute_env_key:
#   - host OS/arch and macOS /var/db/xcode_select_link + Xcode version.plist
#   - dedicated-output-base toggle, effective build flags (incl. opt/fastbuild),
#     and CI_BAZEL_STARTUP_FLAGS
#   - DEVELOPER_DIR, SDKROOT, and the values of any environment variables
#     inherited via --action_env / --host_action_env / --repo_env in build flags
#     or effective .bazelrc files
#   - effective .bazelrc lines (system/workspace/home respecting --no*_rc, plus
#     every explicit --bazelrc=... / --bazelrc <path> and their import chains)
#   - workspace root lockfiles/toolchain configs, all Cargo workspace member
#     Cargo.toml manifests, MODULE.bazel-referenced // files and their
#     transitively loaded first-party .bzl files, third_party/patches, and
#     //tools/repobin's own BUILD.bazel, Cargo.toml, and src/** files.
# Deliberate differences from build_env::compute_env_key:
#   - //tools/repobin:repobin has `stamp = 0`, so VCS HEAD is not hashed.
#   - repobin's own source closure is hashed directly from tools/repobin/src/**
#     without spawning `bazel query`.
compute_shim_key() {
  local rc_lines=""
  rc_lines="$(collect_effective_bazelrc_lines)"

  {
    printf 'shim-v4\nos=%s\n' "$(uname -sm 2>/dev/null || echo unknown)"
    if [[ "$(uname -s 2>/dev/null || true)" == "Darwin" && -L /var/db/xcode_select_link ]] && command -v perl >/dev/null 2>&1; then
      local xcode_link=""
      xcode_link="$(perl -e 'print readlink("/var/db/xcode_select_link") // ""')"
      printf 'xcode_link=%s\n' "$xcode_link"
      if [[ -n "$xcode_link" && -f "$xcode_link/../version.plist" ]]; then
        printf 'xcode_plist=%s\n' "$(hash_file "$xcode_link/../version.plist")"
      elif [[ -n "$xcode_link" && -f "$xcode_link/version.plist" ]]; then
        printf 'xcode_plist=%s\n' "$(hash_file "$xcode_link/version.plist")"
      fi
    fi
    if [[ -n "$dedicated_output_base" ]]; then
      printf 'dedicated_ob=1\n'
    else
      printf 'dedicated_ob=0\n'
    fi
    printf 'extra_isolated=%s\n' "${extra_isolated_build_flags[*]+"${extra_isolated_build_flags[*]}"}"
    printf 'ci_startup=%s\n' "${CI_BAZEL_STARTUP_FLAGS:-}"
    if [[ ${#build_flags[@]} -gt 0 ]]; then
      printf 'build_flag=%s\n' "${build_flags[@]}"
    fi
    printf 'dev_dir=%s\nsdkroot=%s\n' "${DEVELOPER_DIR:-}" "${SDKROOT:-}"
    printf '%s\n' "$rc_lines"

    # Hash values of environment variables inherited via --action_env=NAME,
    # --host_action_env=NAME, or --repo_env=NAME in build flags or bazelrc.
    {
      if [[ ${#build_flags[@]} -gt 0 ]]; then
        printf '%s\n' "${build_flags[@]}"
      fi
      printf '%s\n' "$rc_lines"
    } | awk '
      {
        for (i = 1; i <= NF; i++) {
          tok = $i
          if (tok ~ /^--(action_env|host_action_env|repo_env)=/) {
            sub(/^--(action_env|host_action_env|repo_env)=/, "", tok)
            gsub(/^["'\'']|["'\'']$/, "", tok)
            if (tok ~ /^[A-Za-z_][A-Za-z0-9_]*$/) print tok
          }
        }
      }
    ' | LC_ALL=C sort -u | while IFS= read -r inherited_var; do
      [[ -n "$inherited_var" ]] || continue
      if [[ -n "${!inherited_var+x}" ]]; then
        printf 'inherited_env:present:%s=%s\n' "$inherited_var" "${!inherited_var}"
      else
        printf 'inherited_env:absent:%s\n' "$inherited_var"
      fi
    done

    for rel in .bazelversion .bazelignore MODULE.bazel MODULE.bazel.lock WORKSPACE WORKSPACE.bazel WORKSPACE.bzlmod Cargo.toml Cargo.lock rust-toolchain.toml rust-toolchain tools/repobin/BUILD.bazel tools/repobin/Cargo.toml; do
      if [[ -f "$root/$rel" ]]; then
        printf 'present:%s:%s\n' "$rel" "$(hash_file "$root/$rel")"
      else
        printf 'absent:%s\n' "$rel"
      fi
    done

    emit_cargo_member_manifests | hash_rel_list "cargo_member"
    emit_module_bazel_refs | hash_rel_list "module_ref"

    find "$root/tools/repobin/src" -type f | LC_ALL=C sort | while IFS= read -r src_file; do
      printf '%s\n' "${src_file#"$root/"}"
    done | hash_rel_list "src"

    if [[ -d "$root/third_party/patches" ]]; then
      find "$root/third_party/patches" -type f | LC_ALL=C sort | while IFS= read -r patch_file; do
        printf '%s\n' "${patch_file#"$root/"}"
      done | hash_rel_list "patch"
    fi
  } | "${hash_cmd[@]}" | awk '{ print $1 }'
}

touch_shim_last_used() {
  local entry_dir="$1"
  touch "$entry_dir/.last-used" 2>/dev/null || true
}

# Prune old entries in shim-repobin/ to keep at most REPOBIN_SHIM_MAX_CACHE_ENTRIES
# (default 16) most recently used directories (by `.last-used` mtime, falling
# back to directory mtime), never removing the active key or any entry used
# within REPOBIN_SHIM_PRUNE_GRACE_SECS (default 60s). Each candidate victim is
# re-statted immediately before removal so a concurrent warm hit that refreshed
# `.last-used` after the initial snapshot spares the entry, and eviction
# atomically renames the directory to a hidden tombstone before `rm -rf`.
prune_shim_cache() {
  local keep_key="$1"
  local max_entries="${REPOBIN_SHIM_MAX_CACHE_ENTRIES:-16}"
  local grace_secs="${REPOBIN_SHIM_PRUNE_GRACE_SECS:-60}"
  local shim_dir="$cache_root/shim-repobin"
  [[ -d "$shim_dir" ]] || return 0
  if command -v perl >/dev/null 2>&1; then
    perl -e '
      my ($dir, $keep, $max, $grace) = @ARGV;
      my $now = time();
      opendir(my $dh, $dir) or exit 0;
      my @entries = grep { !/^\./ && -d "$dir/$_" } readdir($dh);
      closedir($dh);
      my %last_used;
      for my $e (@entries) {
        my @st = stat("$dir/$e/.last-used");
        @st = stat("$dir/$e") unless @st;
        $last_used{$e} = $st[9] // 0;
      }
      @entries = sort { $last_used{$b} <=> $last_used{$a} || $a cmp $b } @entries;
      # The active key always survives, but it occupies one of the `max`
      # slots. Counting it as an extra keep (`$e eq $keep || $kept < $max`)
      # leaves max+1 directories when several entries share a last-used
      # second and the active key sorts after the first `max` names.
      my $keep_present = grep { $_ eq $keep } @entries;
      my $other_budget = ($keep_present && $max > 0) ? $max - 1 : $max;
      my $others_kept = 0;
      my @victims;
      for my $e (@entries) {
        if ($e eq $keep) {
          next;
        }
        if ($others_kept < $other_budget) {
          $others_kept++;
          next;
        }
        if ($grace > 0 && ($now - $last_used{$e}) < $grace) {
          next;
        }
        push @victims, $e;
      }
      if (@victims && defined $ENV{REPOBIN_SHIM_PRUNE_HOOK} && length $ENV{REPOBIN_SHIM_PRUNE_HOOK}) {
        system($ENV{REPOBIN_SHIM_PRUNE_HOOK}, $dir, @victims);
      }
      for my $e (@victims) {
        my @st = stat("$dir/$e/.last-used");
        @st = stat("$dir/$e") unless @st;
        next unless @st;
        my $fresh = $st[9] // 0;
        my $now2 = time();
        if ($fresh > $last_used{$e} || ($grace > 0 && ($now2 - $fresh) < $grace)) {
          next;
        }
        my $tombstone = "$dir/.evict-$e-$$";
        if (rename("$dir/$e", $tombstone)) {
          print "$tombstone\n";
        }
      }
    ' "$shim_dir" "$keep_key" "$max_entries" "$grace_secs" | while IFS= read -r tombstone; do
      [[ -n "$tombstone" ]] && rm -rf "$tombstone"
    done
  fi
}

repobin_target='//tools/repobin:repobin'

# Attempt a lock-free warm-hit exec. If a concurrent pruner removed the target
# between `[[ -x ]]` and `exec`, announce it and fall back cleanly to the
# locked build path.
try_warm_exec() {
  local repobin_bin="$1"
  shift
  touch_shim_last_used "$(dirname -- "$repobin_bin")"
  shopt -s execfail
  set +e
  emit_provenance_and_exec "$repobin_bin" "$repobin_bin" "$@"
  local exec_rc=$?
  set -e
  shopt -u execfail
  if [[ -f "$repobin_bin" && -x "$repobin_bin" ]]; then
    exit "$exec_rc"
  fi
  printf 'repobin-shim: cached repobin at %s is missing or not executable; rebuilding %s...\n' \
    "$repobin_bin" "$repobin_target" >&2
}

# Compute a content key for //tools/repobin:repobin only when repobin's own
# package sources are present in the checkout AND Perl is available (Perl is
# required for complete transitive `.bzl` extension discovery, macOS Xcode
# symlink resolution, single-flight flock, and LRU pruning; without it we skip
# the shim cache and build via Bazel rather than risk serving a stale binary).
cache_eligible=0
shim_key=""
if [[ -n "$cache_root" && ${#hash_cmd[@]} -gt 0 && -f "$root/tools/repobin/BUILD.bazel" && -f "$root/tools/repobin/src/main.rs" ]] && command -v perl >/dev/null 2>&1; then
  cache_eligible=1
  shim_key="$(compute_shim_key)"
  cached_repobin="$cache_root/shim-repobin/$shim_key/repobin"
  if [[ -f "$cached_repobin" && -x "$cached_repobin" ]]; then
    try_warm_exec "$cached_repobin" "$@"
  elif [[ -d "$cache_root/shim-repobin/$shim_key" ]]; then
    printf 'repobin-shim: cached repobin at %s is missing or not executable; rebuilding %s...\n' \
      "$cached_repobin" "$repobin_target" >&2
  fi
fi

bazel_bin="$(command -v bazel || command -v bazelisk || true)"
[[ -n "$bazel_bin" ]] || die "cannot build repobin: neither \`bazel\` nor \`bazelisk\` is on PATH (PATH=$PATH)" \
  "install bazel(isk); this shim will not fall back to a PATH copy of \`$tool\`"

# `${arr[@]+"${arr[@]}"}` keeps `set -u` happy on bash 3.2 when the array
# is empty.
quiet_flags=(--color=no --curses=no --noshow_progress --ui_event_filters=-info)

# Take an exclusive flock on an already-opened fd, announcing contention.
# $1 = fd, $2 = lock path, $3 = label.
flock_fd() {
  perl -MFcntl=:flock -e '
      my ($fd, $label, $path) = @ARGV;
      open(my $fh, "<&=", $fd) or exit 1;
      if (!flock($fh, LOCK_EX | LOCK_NB)) {
        print STDERR "repobin-shim: waiting for build lock ($label) at $path\n";
        flock($fh, LOCK_EX) or exit 1;
      }
    ' "$1" "$3" "$2"
}

# fd 9: per-key build single-flight. fd 8: shared Bazel output base.
lock_held=0
ob_lock_held=0
release_lock() {
  if [[ "$lock_held" -eq 1 ]]; then
    exec 9>&- || true
    lock_held=0
  fi
  if [[ "$ob_lock_held" -eq 1 ]]; then
    exec 8>&- || true
    ob_lock_held=0
  fi
}

# (Re)take the fd-9 lock for `build-shim-<name>.lock`, dropping any previous one.
take_key_lock() {
  if [[ "$lock_held" -eq 1 ]]; then
    exec 9>&- || true
    lock_held=0
  fi
  mkdir -p "$cache_root/locks"
  local path="$cache_root/locks/build-shim-$1.lock"
  exec 9>>"$path"
  if flock_fd 9 "$path" "$repobin_target"; then
    lock_held=1
  fi
}

# Single-flight the bootstrap Bazel build per shim content key so concurrent
# workspaces with identical //tools/repobin:repobin inputs share one build,
# without serialising unrelated tool builds on the same host. When no content
# key exists (cache ineligible) fall back to one coarse lock rather than
# building unlocked. The key is recomputed after the lock is acquired because
# inputs may have changed while waiting; if it moved, release and lock the new
# key so the held lock always guards the key we build under.
shim_key_pre=""
cached_repobin=""
if [[ -n "$cache_root" ]] && command -v perl >/dev/null 2>&1; then
  lock_key="$shim_key"
  attempts=0
  while :; do
    take_key_lock "${lock_key:-ineligible}"
    [[ "$cache_eligible" -eq 1 ]] || break
    shim_key_pre="$(compute_shim_key)"
    [[ "$shim_key_pre" == "$lock_key" ]] && break
    if [[ "$attempts" -ge 4 ]]; then
      # Inputs keep moving: build, but never publish under an unlocked key.
      shim_key_pre=""
      break
    fi
    attempts=$((attempts + 1))
    lock_key="$shim_key_pre"
  done
elif [[ "$cache_eligible" -eq 1 ]]; then
  shim_key_pre="$(compute_shim_key)"
fi

# Re-check the cache in case a sibling workspace just finished building
# //tools/repobin:repobin.
if [[ -n "$shim_key_pre" ]]; then
  cached_repobin="$cache_root/shim-repobin/$shim_key_pre/repobin"
  if [[ -f "$cached_repobin" && -x "$cached_repobin" ]]; then
    touch_shim_last_used "$(dirname -- "$cached_repobin")"
    release_lock
    emit_provenance_and_exec "$cached_repobin" "$cached_repobin" "$@"
  fi
fi

# A dedicated output base is shared by every checkout of this repo (and by
# repobin's own tool builds), and its bazel-out tree is overwritten by whichever
# checkout built last. Hold an output-base lock across build + cquery + copy so
# no sibling can swap the binary out from under us. The file name matches the
# one repobin derives (sha256 of the output base path).
if [[ -n "$dedicated_output_base" && -n "$cache_root" && ${#hash_cmd[@]} -gt 0 ]] && command -v perl >/dev/null 2>&1; then
  ob_hash="$(printf '%s' "$dedicated_output_base" | "${hash_cmd[@]}" | awk '{ print $1 }')"
  mkdir -p "$cache_root/locks"
  ob_lock_path="$cache_root/locks/output-base-$ob_hash.lock"
  exec 8>>"$ob_lock_path"
  if flock_fd 8 "$ob_lock_path" "shared Bazel output base"; then
    ob_lock_held=1
  fi
  if [[ -n "$cached_repobin" && -f "$cached_repobin" && -x "$cached_repobin" ]]; then
    touch_shim_last_used "$(dirname -- "$cached_repobin")"
    release_lock
    emit_provenance_and_exec "$cached_repobin" "$cached_repobin" "$@"
  fi
fi

log="$(mktemp "${TMPDIR:-/tmp}/repobin-shim.XXXXXX")"
cleanup() {
  rm -f "$log"
  release_lock
}
trap cleanup EXIT

# Close fds 9 and 8 (`9>&- 8>&-`) on every bazel invocation so a daemonized Bazel server
# never inherits the flock descriptor and holds build.lock after the shim exits.
# `--remote_download_outputs=toplevel` goes after caller build flags so no
# `--config` or `--remote_download_minimal` flag can leave repobin remote-only.
if ! (
  cd -- "$root" &&
    "$bazel_bin" ${effective_startup_flags[@]+"${effective_startup_flags[@]}"} build \
      "${quiet_flags[@]}" --show_result=0 \
      ${extra_isolated_build_flags[@]+"${extra_isolated_build_flags[@]}"} \
      ${build_flags[@]+"${build_flags[@]}"} \
      --remote_download_outputs=toplevel -- "$repobin_target" 9>&- 8>&-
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
        --output=files -- "$repobin_target" 9>&- 8>&-
  ) 2>>"$log" | grep -m1 '^bazel-out/' || true
)"
[[ -n "$exe_rel" ]] || {
  cat "$log" >&2
  die "bazel cquery --output=files $repobin_target reported no bazel-out/ file (output above)"
}

repobin=""
if [[ -n "$dedicated_output_base" ]]; then
  if [[ -f "$dedicated_output_base/execroot/_main/$exe_rel" && -x "$dedicated_output_base/execroot/_main/$exe_rel" ]]; then
    repobin="$dedicated_output_base/execroot/_main/$exe_rel"
  else
    output_path="$(
      (cd -- "$root" && "$bazel_bin" ${effective_startup_flags[@]+"${effective_startup_flags[@]}"} info output_path 9>&- 8>&-) 2>>"$log" || true
    )"
    if [[ -n "$output_path" && -f "${output_path}/${exe_rel#bazel-out/}" && -x "${output_path}/${exe_rel#bazel-out/}" ]]; then
      repobin="${output_path}/${exe_rel#bazel-out/}"
    fi
  fi
fi
if [[ -z "$repobin" ]]; then
  repobin="$root/$exe_rel"
  if [[ ! -f "$repobin" || ! -x "$repobin" ]]; then
    output_path="$(
      (cd -- "$root" && "$bazel_bin" ${effective_startup_flags[@]+"${effective_startup_flags[@]}"} info output_path 9>&- 8>&-) 2>>"$log" || true
    )"
    repobin="${output_path}/${exe_rel#bazel-out/}"
  fi
fi
[[ -f "$repobin" && -x "$repobin" ]] || {
  cat "$log" >&2
  die "built repobin is unavailable or not executable at $root/$exe_rel (nor under \`bazel info output_path\`)"
}

if [[ -n "$cached_repobin" ]]; then
  shim_key_post="$(compute_shim_key)"
  if [[ "$shim_key_pre" == "$shim_key_post" ]]; then
    mkdir -p "$(dirname -- "$cached_repobin")"
    tmp_bin="${cached_repobin}.tmp.$$"
    cp "$repobin" "$tmp_bin"
    chmod 0755 "$tmp_bin"
    mv -f "$tmp_bin" "$cached_repobin"
    touch_shim_last_used "$(dirname -- "$cached_repobin")"
    prune_shim_cache "$shim_key_pre"
    repobin="$cached_repobin"
  fi
fi

# `exec` replaces this process, so the EXIT trap would never run.
cleanup
trap - EXIT
emit_provenance_and_exec "$repobin" "$exe_rel" "$@"
