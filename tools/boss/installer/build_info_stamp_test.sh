#!/usr/bin/env bash
# Guard: non-release builds compile a constant placeholder version, and
# stamped builds embed the tag-derived version from workspace-status.sh.
#
# build_info_rs is compiled only into the boss_build_info leaf crate. If
# the unstamped output read stable-status.txt, every new boss-v* tag
# would change that file's action key and rebuild the leaf plus every
# binary that links it. Unstamped output must therefore be a byte-exact
# constant (no stable-status.txt input). stamp=1 (always stamp) is the
# positive control that --stamp still embeds STABLE_BOSS_BASE_VERSION.
# engine_lib never compiles this file.
#
# Args:
#   $1 — unstamped build_info_rs (stamp = -1, this test runs --nostamp)
#   $2 — always-stamped build_info_rs (stamp = 1, fed stable_status_fixture)
#   $3 — unstamped version plist (stamp = -1, this test runs --nostamp)
#   $4 — always-stamped version plist (stamp = 1, fed stable_status_fixture)
#   $5 — //tools/boss/cli:boss
#   $6 — //tools/boss/bossctl
#   $7 — unstamped build_provenance_rs (stamp = -1, this test runs --nostamp)
#   $8 — unstamped //tools/boss/build-info:version_probe
#   $9 — always-stamped //tools/boss/build-info:version_probe_stamped
#   $10 — //tools/boss/engine/core:engine_fixture_test (same main.rs as engine)
#   $11 — always-placeholder build_provenance_rs, the file a CI verification
#         build (--//tools/boss/installer:placeholder_build_identity) compiles
set -euo pipefail

unstamped_rs="$1"
stamped_rs="$2"
unstamped_plist="$3"
stamped_plist="$4"
boss_bin="$5"
bossctl_bin="$6"
unstamped_provenance_rs="$7"
unstamped_probe="$8"
stamped_probe="$9"
engine_bin="${10}"
placeholder_provenance_rs="${11}"

expect_line() {
  local file="$1" line="$2"
  if ! grep -qxF "$line" "$file"; then
    echo "ERROR: $file is missing line: $line" >&2
    echo "contents:" >&2
    cat -v "$file" >&2
    echo >&2
    exit 1
  fi
}

expect_line "$unstamped_rs" 'pub const BOSS_VERSION: &str = "0.0.0-dev";'
expect_line "$unstamped_rs" 'pub const BOSS_GIT_SHA: &str = "unknown";'
expect_line "$unstamped_rs" 'pub const BOSS_BUILD_TIME: &str = "unknown";'
if grep -q '1\.0\.' "$unstamped_rs"; then
  echo "ERROR: unstamped build_info_rs contains a tag-derived 1.0.* version:" >&2
  cat -v "$unstamped_rs" >&2
  echo >&2
  echo "An unstamped build must not read STABLE_BOSS_BASE_VERSION; a new" >&2
  echo "boss-v* tag would otherwise bust the action cache of engine_lib and tests." >&2
  exit 1
fi

stamped_line=""
while IFS= read -r line; do
  case "$line" in
    'pub const BOSS_VERSION: &str = "'*)
      stamped_line="$line"
      break
      ;;
  esac
done <"$stamped_rs"
stamped_version="${stamped_line#*\"}"
stamped_version="${stamped_version%%\"*}"
if [[ "$stamped_version" != "1.0.42" ]]; then
  echo "ERROR: always-stamped build_info_rs BOSS_VERSION was '${stamped_version}', expected '1.0.42'" >&2
  echo "contents: $(<"$stamped_rs")" >&2
  exit 1
fi
if ! [[ "$stamped_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || [[ "$stamped_version" == "0.0.0" ]]; then
  echo "ERROR: stamped BOSS_VERSION '${stamped_version}' is not a valid non-zero semver" >&2
  exit 1
fi

if ! grep -q '<string>0.0.0</string>' "$unstamped_plist"; then
  echo "ERROR: unstamped plist is missing CFBundle version 0.0.0:" >&2
  cat "$unstamped_plist" >&2
  exit 1
fi
if ! grep -q '<string>0.0.0-dev-unstamped</string>' "$unstamped_plist"; then
  echo "ERROR: unstamped plist is missing BossFullVersion 0.0.0-dev-unstamped:" >&2
  cat "$unstamped_plist" >&2
  exit 1
fi

if grep -q '<string>0.0.0-dev-unstamped</string>' "$stamped_plist"; then
  echo "ERROR: always-stamped plist still has the unstamped BossFullVersion placeholder:" >&2
  cat "$stamped_plist" >&2
  exit 1
fi
if ! grep -q "<key>CFBundleShortVersionString</key><string>${stamped_version}</string>" "$stamped_plist"; then
  echo "ERROR: stamped plist CFBundleShortVersionString does not match stamped rs version '${stamped_version}':" >&2
  cat "$stamped_plist" >&2
  exit 1
fi
if ! grep -q "<key>CFBundleVersion</key><string>${stamped_version}</string>" "$stamped_plist"; then
  echo "ERROR: stamped plist CFBundleVersion does not match stamped rs version '${stamped_version}':" >&2
  cat "$stamped_plist" >&2
  exit 1
fi
if ! grep -q "<key>BossFullVersion</key><string>1.0.42-dev-abc1234</string>" "$stamped_plist"; then
  echo "ERROR: stamped plist BossFullVersion does not match fixture '1.0.42-dev-abc1234':" >&2
  cat "$stamped_plist" >&2
  exit 1
fi

expect_line "$unstamped_provenance_rs" 'pub const VERSION: &str = "0.0.0-dev";'
# The build time differs on every build; compiling it into an unstamped engine
# would relink the binary at an unchanged commit and defeat the remote cache.
expect_line "$unstamped_provenance_rs" 'pub const BUILD_TIME: &str = "unknown";'

# The CI placeholder identity: constant, obviously fake, never a commit sha, the
# dirty flag or a time. It must not look like a real sha, or a release guard
# could not tell it from one.
expect_line "$placeholder_provenance_rs" 'pub const VERSION: &str = "0.0.0-dev";'
expect_line "$placeholder_provenance_rs" 'pub const GIT_SHA: &str = "ci-placeholder-build-identity";'
expect_line "$placeholder_provenance_rs" 'pub const GIT_DIRTY: bool = false;'
expect_line "$placeholder_provenance_rs" 'pub const BUILD_TIME: &str = "unknown";'
if grep -qE '[0-9a-f]{40}' "$placeholder_provenance_rs"; then
  echo "ERROR: placeholder provenance contains a 40-hex commit sha:" >&2
  cat -v "$placeholder_provenance_rs" >&2
  exit 1
fi

boss_version="$("$boss_bin" --version)"
if [[ "$boss_version" != "boss 0.0.0-dev" ]]; then
  echo "ERROR: unstamped boss --version was '${boss_version}', expected 'boss 0.0.0-dev'" >&2
  exit 1
fi

bossctl_version="$("$bossctl_bin" --version)"
if [[ "$bossctl_version" != "bossctl 0.0.0-dev" ]]; then
  echo "ERROR: unstamped bossctl --version was '${bossctl_version}', expected 'bossctl 0.0.0-dev'" >&2
  exit 1
fi

engine_version="$("$engine_bin" --version)"
if [[ "$engine_version" != "boss-engine 0.0.0-dev" ]]; then
  echo "ERROR: unstamped boss-engine --version was '${engine_version}', expected 'boss-engine 0.0.0-dev'" >&2
  exit 1
fi

unstamped_probe_version="$("$unstamped_probe")"
if [[ "$unstamped_probe_version" != "probe 0.0.0-dev" ]]; then
  echo "ERROR: unstamped version_probe was '${unstamped_probe_version}', expected 'probe 0.0.0-dev'" >&2
  exit 1
fi

stamped_probe_version="$("$stamped_probe")"
if [[ "$stamped_probe_version" != "probe 1.0.42" ]]; then
  echo "ERROR: stamped version_probe was '${stamped_probe_version}', expected 'probe 1.0.42'" >&2
  exit 1
fi

echo "OK: unstamped builds report 0.0.0-dev; stamped leaf crate embeds ${stamped_version}."
