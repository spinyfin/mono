#!/usr/bin/env bash
# Fails if a checked-in Swift source file (kept in the tree so SwiftPM/Xcode,
# which never see Bazel genrules, can compile it) has drifted from its Bazel
# genrule output. Compares file contents via bash builtins rather than
# diff/cmp: neither is on PATH in the hermetic test sandbox (confirmed locally:
# "cmp: command not found"). A trailing sentinel byte around each $(cat ...)
# capture stops the shell from stripping trailing newlines, so the comparison
# stays byte-exact.
set -euo pipefail

if [[ $# -ne 4 ]]; then
  echo "Usage: $0 <checked_in_runfile> <generated_runfile> <genrule_label> <checked_in_repo_path>" >&2
  exit 2
fi

checked_in="$1"
generated="$2"
genrule_label="$3"
checked_in_path="$4"

checked_in_contents="$(cat "$checked_in"; echo x)"
generated_contents="$(cat "$generated"; echo x)"

if [[ "$checked_in_contents" != "$generated_contents" ]]; then
  pkg_path="${genrule_label#//}"
  pkg_path="${pkg_path%%:*}"
  output_name="${generated##*/}"
  bazel_bin_path="bazel-bin/${pkg_path}/${output_name}"

  echo "${checked_in_path} is out of date." >&2
  echo "Regenerate it with:" >&2
  echo "  bazel build --remote_download_outputs=toplevel ${genrule_label} && \\" >&2
  echo "  cp ${bazel_bin_path} ${checked_in_path} && \\" >&2
  echo "  chmod 644 ${checked_in_path}" >&2
  exit 1
fi
