#!/usr/bin/env bash
# Wrap the shared classification-rules markdown in a Swift enum so SwiftPM/Xcode
# can compile a checked-in copy. Four-space indent matches Swift multiline
# string stripping: CoordinatorClassificationRules.text equals the markdown.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "Usage: $0 <classification_rules.md> <out.swift>" >&2
  exit 2
fi

md="$1"
out="$2"
tmp="$out.tmp"
trap 'rm -f "$tmp"' EXIT

{
  printf '%s\n' 'enum CoordinatorClassificationRules {'
  printf '%s\n' '    static let text = """'
  sed 's/^/    /' "$md"
  printf '%s\n' '    """'
  printf '%s\n' '}'
} > "$tmp"
mv "$tmp" "$out"
trap - EXIT
