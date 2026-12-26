#!/usr/bin/env bash
# Guard: bundled production binaries must keep stamp = 0, and `--stamp` must
# stay scoped to `build:release`.
#
# Compile-input isolation of the stamped leaf crates (`boss_build_provenance` /
# `boss_build_info`) is enforced by the bazel-forbidden-deps checkleft rules
# `stamped-leaves-not-in-libraries-or-tests` and
# `engine-binary-links-stamped-leaves`. This test covers the remaining
# stamp-attribute and bazelrc half.
#
# Inputs (see BUILD.bazel):
#   $1 — bundled production binaries with stamp = -1;    must be empty.
#   $2 — default-stamp rust_binary found by the same expression as $1 over a
#        known unstamped binary; must be non-empty (positive control, so an
#        empty $1 cannot be a rotted filter).
#   $3, $4 — the root .bazelrc and the .ci.bazelrc it imports. `--stamp` must
#        not be set for ordinary builds: with it, every rust_binary's Rustc
#        action takes stable-status.txt (which carries the commit sha) as an
#        input and recompiles on every commit. Under any verb (`build`,
#        `common`, `test`) and any config (`build:ci`, ...) it is allowed only
#        in `build:release`. `--config=release` is what the boss-release
#        step and installer:release pass so the build-info leaf crate embeds
#        the tagged version; check builds stay unstamped and keep the
#        0.0.0-dev placeholder.
#
# Pure bash on purpose: the hermetic test wrapper strips PATH, and reading a
# file with `$(<file)` needs no external tool.
set -euo pipefail

default_stamp_binaries_file="$1"
default_stamp_control_file="$2"
bazelrc_files=("$3" "$4")

default_stamp_binaries="$(<"$default_stamp_binaries_file")"
default_stamp_control="$(<"$default_stamp_control_file")"

if [[ -z "${default_stamp_control//[[:space:]]/}" ]]; then
  echo "ERROR: default-stamp positive control is empty — attr(\"stamp\", \"^-1\$\", ...) no longer matches a rust_binary that leaves stamp unset." >&2
  echo "Fix the expression in BUILD.bazel (bundled_binaries_default_stamp and default_stamp_positive_control)" >&2
  echo "rather than trusting an empty bundled-binaries result." >&2
  exit 1
fi

if [[ -n "${default_stamp_binaries//[[:space:]]/}" ]]; then
  echo "ERROR: bundled production binary target(s) still use default stamp = -1:" >&2
  echo "$default_stamp_binaries" >&2
  echo "" >&2
  echo "Set stamp = 0 on these targets so --config=release does not feed stable-status.txt into their build actions." >&2
  exit 1
fi

for bazelrc_file in "${bazelrc_files[@]}"; do
  while IFS= read -r line; do
    # Strip trailing comments, then match `--stamp` (or `--stamp=true|1`)
    # under build/common/test, optionally scoped to a `:config`.
    line="${line%%#*}"
    if [[ "$line" =~ ^[[:space:]]*(build|common|test)(:([A-Za-z0-9_-]+))?[[:space:]]+(.*[[:space:]])?--stamp(=true|=1|[[:space:]]|$) ]]; then
      if [[ "${BASH_REMATCH[3]}" == "release" ]]; then
        continue
      fi
      echo "ERROR: ${bazelrc_file##*/} enables --stamp outside build:release: $line" >&2
      echo "With --stamp, every rust_binary Rustc action reads stable-status.txt and recompiles on every commit." >&2
      echo "Scope it to 'build:release --stamp' instead." >&2
      exit 1
    fi
  done <"$bazelrc_file"
done

echo "OK: bundled production binaries keep stamp = 0; --stamp stays scoped to build:release."
