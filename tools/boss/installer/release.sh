#!/usr/bin/env bash
# release.sh — signs, notarizes, and staples the Boss installer .pkg.
#
# Usage (via bazel run — do not invoke directly):
#
#   Full release (signs + notarizes):
#     bazel run //tools/boss/installer:release --config=release
#
#   Skip notarization — CI validation path, produces a codesigned .pkg:
#     bazel run //tools/boss/installer:release --config=release -- --skip-notary
#
#   Dry-run — print all commands without executing anything beyond setup:
#     bazel run //tools/boss/installer:release --config=release -- --dry-run
#
# Signing identity env vars:
#   BOSS_DEVELOPER_ID_APPLICATION  required: the certificate's name, e.g.
#                                  "Developer ID Application: Jane Doe (TEAMID)",
#                                  or its SHA-1 hash. Never auto-detected, and
#                                  there is no ad-hoc or unsigned fallback.
#   BOSS_DEVELOPER_TEAM_ID         required: the 10-character id of the team
#                                  that certificate must belong to.
#   BOSS_DEVELOPER_ID_INSTALLER    e.g. "Developer ID Installer: Jane Doe (TEAMID)";
#                                  auto-detected from the keychain when unset.
#   BOSS_CODESIGN_KEYCHAIN         optional: a keychain file on this Mac that
#                                  holds the application identity.
#   BOSS_DEVELOPER_ID_P12_BASE64, BOSS_DEVELOPER_ID_P12_PASSWORD
#                                  optional: the application identity as a
#                                  .p12, imported for the run instead of
#                                  being installed. This is what the release
#                                  pipeline uses. See
#                                  tools/boss/docs/boss-app-signing.md.
#
# Notarization env vars (required unless --skip-notary), read by
# sign-boss-app.sh so the .pkg and the release zip use one credential setup:
#   AC_KEYCHAIN_PROFILE            keychain profile name stored via:
#                                  xcrun notarytool store-credentials <profile>
#   OR all three of:
#   APP_STORE_CONNECT_KEY_ID, APP_STORE_CONNECT_ISSUER_ID,
#   APP_STORE_CONNECT_PRIVATE_KEY  an App Store Connect API key (.p8 contents)
#
# TODO(@brian,2026-09-01): (task_18af2b6ce51452e0_1c) Replace env-var credential
# reads with Boss-managed Keychain storage once the notary-credentials chore lands.
# That chore will add a `boss release-credentials store` command that calls
# `xcrun notarytool store-credentials` and records the profile name in
# ~/Library/Application Support/Boss/release-config.toml; this script will
# then read the profile name from there instead of from AC_KEYCHAIN_PROFILE.
#
# Implementation follows design doc Q2 "Order matters":
#   1. codesign every Mach-O with Developer ID Application + hardened runtime
#   2. codesign Boss.app bundle
#   3. codesign --verify --deep --strict (fail-fast) + spctl --assess
#      Steps 1-3 are sign-boss-app.sh, the signer the Buildkite release step
#      also uses, so the .pkg and the release zip carry the same signature and
#      the same designated requirement.
#   4. pkgbuild → productbuild → productsign with Developer ID Installer
#   5-6. sign-boss-app.sh notarize-file: notarytool submit --wait, then
#      stapler staple (unless --skip-notary)

set -euo pipefail

# ── argument parsing ──────────────────────────────────────────────────────────

SKIP_NOTARY=false
DRY_RUN=false

for arg in "$@"; do
  case "$arg" in
    --skip-notary) SKIP_NOTARY=true ;;
    --dry-run)     DRY_RUN=true; SKIP_NOTARY=true ;;
    *) echo "ERROR: Unknown argument: $arg" >&2; exit 1 ;;
  esac
done

# ── helpers ───────────────────────────────────────────────────────────────────

die()  { echo "ERROR: $*" >&2; exit 1; }
log()  { echo "==> $*"; }
warn() { echo "WARN: $*" >&2; }

# Execute a command, or print it in dry-run mode.
run() {
  if $DRY_RUN; then
    printf '[dry-run]'
    printf ' %q' "$@"
    printf '\n'
  else
    "$@"
  fi
}

# ── resolve runfiles ──────────────────────────────────────────────────────────
# Bazel sets RUNFILES_DIR when invoking a sh_binary via `bazel run`.
# With Bzlmod the canonical repository name for the main workspace is "_main"
# (not the module name from MODULE.bazel).

if [[ -n "${RUNFILES_DIR:-}" ]]; then
  WS="${RUNFILES_DIR}/_main"
elif [[ -f "${RUNFILES_MANIFEST_FILE:-/dev/null}" ]]; then
  die "Manifest-based runfiles are not supported; run via 'bazel run'."
else
  # Fallback: runfiles tree adjacent to the script itself.
  WS="${BASH_SOURCE[0]}.runfiles/_main"
fi

PKG_INSTALLER="tools/boss/installer"

PAYLOAD_DIR="${WS}/${PKG_INSTALLER}/boss_pkg_payload"
PKG_UNSIGNED_DIR="${WS}/${PKG_INSTALLER}/boss_pkg_unsigned"
SCRIPTS_DIR="${WS}/${PKG_INSTALLER}/scripts"
# sign-boss-app.sh reads the entitlements from the directory it sits in.
SIGN_TOOL="${WS}/${PKG_INSTALLER}/sign-boss-app.sh"
APP_ENTITLEMENTS="${WS}/${PKG_INSTALLER}/entitlements/app.entitlements"
DISTRIBUTION_XML="${WS}/${PKG_INSTALLER}/distribution.xml"
ENGINE_BINARY_NAME_FILE="${WS}/${PKG_INSTALLER}/engine_binary_name.txt"

for path in "$PAYLOAD_DIR" "$PKG_UNSIGNED_DIR" "$SCRIPTS_DIR" \
            "$SIGN_TOOL" "$APP_ENTITLEMENTS" "$DISTRIBUTION_XML" \
            "$ENGINE_BINARY_NAME_FILE"; do
  [[ -e "$path" ]] || die "Missing runfile: $path"
done

# Sourced from //tools/boss/engine/core:engine_binary.bzl via the
# :engine_binary_name_txt genrule — the same name bundled_binaries and
# //tools/boss/app-macos:Boss build, so a rename can't silently desync
# codesigning from the build.
ENGINE_BINARY_NAME="$(cat "$ENGINE_BINARY_NAME_FILE")"

# ── resolve the git SHA from the unsigned .pkg filename ───────────────────────

UNSIGNED_PKG=$(find "$PKG_UNSIGNED_DIR" -maxdepth 1 -name "Boss-*.pkg" | head -1)
[[ -n "$UNSIGNED_PKG" ]] || die "No Boss-*.pkg found in $PKG_UNSIGNED_DIR"
PKG_BASENAME=$(basename "$UNSIGNED_PKG")
SHA="${PKG_BASENAME#Boss-}"
SHA="${SHA%.pkg}"
log "Git SHA: $SHA"

if [[ "$SHA" == *"-dirty" ]]; then
  warn "Building from a dirty working copy; notarization will be skipped."
  SKIP_NOTARY=true
fi

# ── resolve signing identities ────────────────────────────────────────────────

# The application identity is never auto-detected. Boss.app's macOS privacy
# grants survive an update only while every build is signed by the same team,
# so the signer insists on a Developer ID Application certificate of exactly
# BOSS_DEVELOPER_TEAM_ID and stops here, before anything is staged, when it
# cannot use one. This runs in dry-run mode too: it signs nothing that ships.
if $SKIP_NOTARY; then
  "$SIGN_TOOL" preflight
else
  "$SIGN_TOOL" preflight --notary
fi

INSTALLER_IDENTITY="${BOSS_DEVELOPER_ID_INSTALLER:-}"

if [[ -z "$INSTALLER_IDENTITY" ]]; then
  INSTALLER_IDENTITY=$(security find-identity -v 2>/dev/null \
    | grep -o '"Developer ID Installer: [^"]*"' | head -1 | tr -d '"' || true)
  [[ -n "$INSTALLER_IDENTITY" ]] || die \
    "Set BOSS_DEVELOPER_ID_INSTALLER or add a 'Developer ID Installer' cert to your keychain."
  warn "Auto-detected installer identity: $INSTALLER_IDENTITY"
fi

# ── determine output path ─────────────────────────────────────────────────────

OUTPUT_DIR="${BUILD_WORKSPACE_DIRECTORY:-.}"
OUTPUT_PKG="${OUTPUT_DIR}/Boss-${SHA}.pkg"

log "Application identity : ${BOSS_DEVELOPER_ID_APPLICATION} (team ${BOSS_DEVELOPER_TEAM_ID})"
log "Installer identity   : $INSTALLER_IDENTITY"
log "Output               : $OUTPUT_PKG"
$SKIP_NOTARY && log "Notarization         : SKIPPED (--skip-notary)"

# ── stage Boss.app into a writable scratch tree ───────────────────────────────

SCRATCH=$(mktemp -d -t boss-release)
trap 'rm -rf "$SCRATCH"' EXIT

PAYLOAD_STAGING="${SCRATCH}/payload"
mkdir -p "$PAYLOAD_STAGING"

log "Staging Boss.app from payload..."
cp -R "${PAYLOAD_DIR}/Boss.app" "$PAYLOAD_STAGING/"
chmod -R u+w "$PAYLOAD_STAGING/Boss.app"

APP="${PAYLOAD_STAGING}/Boss.app"

# ── steps 1–2: codesign every Mach-O (inside-out), then the bundle ───────────
# sign-boss-app.sh finds every Mach-O in the bundle itself, so a newly bundled
# tool cannot be left out of a hand-kept list. It signs each one and then the
# bundle with the hardened runtime and a secure timestamp, applies
# app.entitlements to the bundle, adapter.entitlements (JIT) to bundled
# *-agent-acp adapters, and codex-cli.entitlements (JIT + unsigned executable
# memory) to bundled codex-cli and codex-code-mode-host, and reads every
# signature back to check it is the stable Developer ID form. See design
# doc §Q2 "Order matters".

# A miss here is a hard failure, not a skip: silently omitting the engine
# binary would ship a bundle without its engine inside a signed, notarized
# .pkg, which only shows up on a fresh install.
BIN_DIR="${APP}/Contents/Resources/bin"
[[ -f "${BIN_DIR}/${ENGINE_BINARY_NAME}" ]] || \
  die "engine binary missing from payload: ${BIN_DIR}/${ENGINE_BINARY_NAME}"

log "Signing every Mach-O in Boss.app, then the bundle..."
run "$SIGN_TOOL" sign "$APP"

# ── step 3: verify signatures (fail-fast) ────────────────────────────────────

log "Verifying signatures..."
run codesign --verify --deep --strict --verbose=2 "$APP"

if ! $DRY_RUN; then
  # spctl may warn about missing notarization ticket — that is expected here.
  # We treat non-zero as a warning rather than a hard failure so that --skip-notary
  # builds are still usable even though they haven't been notarized yet.
  spctl --assess --verbose "$APP" 2>&1 || \
    warn "spctl --assess returned non-zero — normal before notarization."
fi

# ── step 4a: pkgbuild — component package ────────────────────────────────────

COMPONENT_PKG="${SCRATCH}/BossComponent.pkg"
log "Running pkgbuild..."
run pkgbuild \
  --root "$PAYLOAD_STAGING" \
  --identifier dev.spinyfin.boss.installer \
  --install-location ~/Applications \
  --scripts "$SCRIPTS_DIR" \
  --version "0+${SHA}" \
  "$COMPONENT_PKG"

# ── step 4b: productbuild — distribution package ─────────────────────────────
# Wraps the component .pkg with a distribution XML that enables the
# currentUserHomeDirectory domain, ensuring Installer.app offers "Install for
# me only" by default and never requests an admin password.

DISTRIBUTION_PKG="${SCRATCH}/BossDistribution.pkg"
log "Running productbuild..."
run productbuild \
  --distribution "$DISTRIBUTION_XML" \
  --package-path "$SCRATCH" \
  "$DISTRIBUTION_PKG"

# ── step 4c: productsign — sign distribution .pkg ────────────────────────────

SIGNED_PKG="${SCRATCH}/BossSigned.pkg"
log "Running productsign..."
run productsign \
  --sign "$INSTALLER_IDENTITY" \
  "$DISTRIBUTION_PKG" \
  "$SIGNED_PKG"

# ── steps 5–6: notarize + staple (skipped when --skip-notary) ────────────────

if $SKIP_NOTARY; then
  log "Skipping notarization (--skip-notary)."
  if ! $DRY_RUN; then
    cp "$SIGNED_PKG" "$OUTPUT_PKG"
  fi
else
  # Credentials come from sign-boss-app.sh, the same loader the release zip
  # uses: AC_KEYCHAIN_PROFILE, or the App Store Connect API key trio.
  log "Submitting to Apple notary service and stapling (this may take a few minutes)..."
  run "$SIGN_TOOL" notarize-file "$SIGNED_PKG"

  if ! $DRY_RUN; then
    cp "$SIGNED_PKG" "$OUTPUT_PKG"
  fi
fi

# ── report ────────────────────────────────────────────────────────────────────

if $DRY_RUN; then
  log "Dry-run complete — no files written."
else
  log "Final artifact: $OUTPUT_PKG"
  shasum -a 256 "$OUTPUT_PKG"
fi
