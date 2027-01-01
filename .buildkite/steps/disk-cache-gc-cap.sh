#!/bin/bash
# disk-cache-gc-cap.sh -- size Bazel's disk-cache GC cap to the host's disk.
#
# Sourced by ci-env.sh (and by its test); defines functions only, no side
# effects. Every function prints its result on stdout and, on failure, a
# `[ci-env] error:` line on stderr and returns non-zero.
#
# Why: `.ci.bazelrc` sets `build:ci --experimental_disk_cache_gc_max_size=3T`
# for the whole fleet. On any host whose cache filesystem is smaller than that
# the size-based GC can never fire, so the cache grows until the disk is full.
# A full disk does not take the agent offline: it stays connected and keeps
# accepting jobs that then never run. ci-env.sh therefore computes a cap from
# the filesystem that actually holds the disk cache and passes it on the
# command line after `--config=ci-<os>`, where it overrides the rc value.
#
# The cap is a percentage of a per-OS budget, rounded down to whole gigabytes:
#
# - Linux: CI_DISK_CACHE_GC_PERCENT_LINUX (80%) of the filesystem that holds
#   the cache (`df -P -k`). That filesystem is a dedicated disk (`/mnt/ssd`):
#   the Bazel output bases (~10 GB each, one per agent) and the repository
#   cache share it. Reserving 20% leaves headroom while letting the 3.6 TB
#   office disks retain more build outputs.
# - Darwin: a container-size tier of the host's APFS *container*
#   (`diskutil info /`, "Container Total Space"), not of `df /Volumes/ssd`.
#   On hosts where `/Volumes/ssd` is a quota-limited APFS sibling volume in
#   the same container as macOS and the output bases
#   (`/private/var/tmp/bazel_darwin_ci_output_base`), `df` reports the 40 GB
#   quota, not the container. 80% of the quota would be 32 GB, far above the
#   11G cache budget; 80% of the container is ~196 GB on a 256 GB Mac and
#   never fires. This shared-container layout does not hold on every host:
#   zakalwe's `/Volumes/ssd` is on a separate external disk (case-insensitive
#   APFS). On every Darwin host, size the cap from the macOS APFS container so
#   cache, OS and output bases share one budget. See
#   tools/remote-execution/disk-budget.md.
#
#   The cap is a reclamation target: Bazel evicts the disk cache down to it
#   once the server is idle. It is not only a runaway-growth ceiling.
#
#   Arithmetic (rascal, 2026-12-05, 245 GB SI container; diskutil logs that
#   as 228 GB because the log line prints GiB):
#     disk cache 20 GB + repo cache ~17 GB + output base ~28 GB, 3.9 GB free.
#     Non-cache usage = 245 - 20 - 3.9 = 221 GB (macOS, the unbounded repo
#     cache, output bases, and everything else).
#     Remaining for (disk cache + free-space reserve) = 24 GB.
#     Historical incident reserve = 13 GB → disk-cache budget = 11 GB.
#     This is not the whole-container headroom target. The current plan in
#     tools/remote-execution/disk-budget.md requires max(40 GB, 15%) free,
#     plus work/temp reserves. Keep the 11G cache cap; reclaim or relocate
#     other consumers to meet that larger target. Repository cache is unbounded.
#     11 / 245 ≈ 4.5%, rounded up to CI_DISK_CACHE_GC_PERCENT_DARWIN_SMALL
#     (5%) so 245e9 bytes / 1024 = 239257812 KB → 11G. That is below the
#     20 GB cache that filled the host, so idle GC evicts ~9 GB and restores
#     ~13 GB free. 10% would be 22G, above the measured cache, so GC would
#     reclaim nothing and the cache could still grow ~2 GB.
#
#   Containers larger than CI_DISK_CACHE_DARWIN_SMALL_MAX_KB (~350 GB SI)
#   use CI_DISK_CACHE_GC_PERCENT_DARWIN_LARGE (10%): the 494 GB hosts get
#   46G. Those hosts had 155-182 GB free and are not clipped to the 256 GB
#   Macs' 11G budget.
#
# GC only runs once the server has been idle for
# --experimental_disk_cache_gc_idle_delay (1m in .ci.bazelrc). That delay
# must stay strictly below CI_BAZEL_MAX_IDLE_SECS (5 minutes): Bazel's idle
# shutdown does not wait for idle tasks, so a matching delay would start GC
# at the same moment the server exits. The cache can therefore overshoot the
# cap by whatever the builds in between wrote. A disk is "too small" only
# when the chosen percent of it rounds down to 0 GB; that is a configuration
# error, not a host to size the cache for.
#
# Darwin's cache lives under /Volumes/<name>/... (an external volume). If that
# volume is not mounted, mkdir -p of the cache path would try to create the
# mount point itself and fail with a confusing Permission denied. The library
# refuses that: it never creates the volume mount point under /Volumes, and it
# fails loudly when the volume is missing or is not a separate mounted filesystem.
# Creating subdirectories inside an already-mounted volume is unchanged.
# Linux paths such as /mnt/ssd are not Darwin volumes and skip this check.
#
# Bazel 9.3.3 (the version this workspace pins) has no size-based GC for
# `--repository_cache`. `--repo_contents_cache_gc_max_age` is age-only and
# applies to the repo *contents* cache, not the downloaded archive cache.
# This library does not delete repo-cache entries.

# Default for ci_disk_cache_gc_cap_from_total_kb so its tests are
# OS-independent. ci-env.sh overwrites this from ci_disk_cache_gc_percent
# before computing the cap.
CI_DISK_CACHE_GC_PERCENT_LINUX=80
# 5% of a 245 GB (SI) container is 11G: below the 20 GB cache measured on
# rascal, so idle GC actually evicts. See the Darwin comment above.
CI_DISK_CACHE_GC_PERCENT_DARWIN_SMALL=5
# 10% of a 494 GB (SI) container is 46G. Those hosts had 155-182 GB free.
CI_DISK_CACHE_GC_PERCENT_DARWIN_LARGE=10
# Containers at or below this many 1024-byte blocks use the small percent.
# 350e9 bytes / 1024 = 341796875 KB, between the 245 GB and 494 GB fleet
# containers measured 2026-12-05.
CI_DISK_CACHE_DARWIN_SMALL_MAX_KB=341796875
CI_DISK_CACHE_GC_PERCENT="$CI_DISK_CACHE_GC_PERCENT_LINUX"

# Path `diskutil info` is asked about for the Darwin container size. Tests
# override this together with a diskutil stub; CI uses `/` as specified,
# including hosts where `/Volumes/ssd` is in a separate container.
CI_DISK_CACHE_APFS_CONTAINER_PATH="${CI_DISK_CACHE_APFS_CONTAINER_PATH:-/}"

# Darwin volume parent. Tests override this to a temp directory so they can
# simulate a missing or leftover /Volumes/<name> without touching the host.
CI_DISK_CACHE_VOLUMES_ROOT="${CI_DISK_CACHE_VOLUMES_ROOT:-/Volumes}"

_ci_disk_cache_err() {
  echo "[ci-env] error: $*" >&2
}

_ci_disk_cache_trim_slash() {
  local p="$1"
  while [[ "$p" != / && "$p" == */ ]]; do
    p="${p%/}"
  done
  printf '%s\n' "$p"
}

# ci_disk_cache_hostname
#
# Short hostname for error messages. Falls back rather than failing closed
# on a host whose hostname tool is unusual: the volume path is the useful part.
ci_disk_cache_hostname() {
  local host
  host="$(hostname -s 2>/dev/null || true)"
  if [[ -z "$host" ]]; then
    host="$(hostname 2>/dev/null || true)"
  fi
  if [[ -z "$host" ]]; then
    host="$(uname -n 2>/dev/null || true)"
  fi
  if [[ -z "$host" ]]; then
    host="unknown-host"
  fi
  printf '%s\n' "$host"
}

# ci_disk_cache_volume_mount_point <cache_path>
#
# If <cache_path> lives under <volumes-root>/<name>/... (Darwin: /Volumes/ssd),
# prints that volume path. Otherwise prints nothing: the path is not a Darwin
# volume cache and the caller should treat mkdir as it always has.
ci_disk_cache_volume_mount_point() {
  local path="$1"
  local root rest volume
  root="$(_ci_disk_cache_trim_slash "$CI_DISK_CACHE_VOLUMES_ROOT")"
  if [[ -z "$root" || "$root" != /* ]]; then
    _ci_disk_cache_err "disk-cache volumes root must be an absolute path, got '${CI_DISK_CACHE_VOLUMES_ROOT}'"
    return 1
  fi
  case "$path" in
    "${root}"/*)
      rest="${path#"${root}"/}"
      volume="${rest%%/*}"
      if [[ -z "$volume" || "$volume" == "." || "$volume" == ".." ]]; then
        return 0
      fi
      printf '%s/%s\n' "$root" "$volume"
      ;;
  esac
}

# ci_disk_cache_df_mounted_on <dir>
#
# Prints the "Mounted on" field from POSIX `df -P -k <dir>`. <dir> must exist.
# Capacity is the field that looks like `45%`; everything after it is the
# mount point, which can contain spaces.
ci_disk_cache_df_mounted_on() {
  local dir="$1"
  local out status line mounted=""
  if [[ ! -e "$dir" ]]; then
    _ci_disk_cache_err "path ${dir} does not exist, so its mount cannot be determined"
    return 1
  fi
  if ! command -v df > /dev/null 2>&1; then
    _ci_disk_cache_err "df is not available; cannot determine the filesystem holding ${dir}"
    return 1
  fi
  out="$(df -P -k "$dir" 2>&1)"
  status=$?
  if [[ "$status" -ne 0 ]]; then
    _ci_disk_cache_err "df -P -k ${dir} failed (exit ${status}): ${out}"
    return 1
  fi
  line="$(printf '%s\n' "$out" | sed -n '2p')"
  if [[ "$line" =~ [[:space:]][0-9]+%[[:space:]]+(/.+)$ ]]; then
    mounted="${BASH_REMATCH[1]}"
    mounted="${mounted%"${mounted##*[![:space:]]}"}"
  fi
  if [[ -z "$mounted" ]]; then
    _ci_disk_cache_err "could not parse a mount point out of 'df -P -k ${dir}' output: ${out}"
    return 1
  fi
  printf '%s\n' "$mounted"
}

# ci_disk_cache_is_mount_point <dir>
#
# True when df reports <dir> as the filesystem's mount point, i.e. it is a
# separate mounted volume rather than a directory on the parent filesystem.
# Tests may override this to inject a mount check without stubbing df.
ci_disk_cache_is_mount_point() {
  local dir="$1"
  local mounted
  mounted="$(ci_disk_cache_df_mounted_on "$dir")" || return 1
  [[ "$(_ci_disk_cache_trim_slash "$mounted")" == "$(_ci_disk_cache_trim_slash "$dir")" ]]
}

# ci_disk_cache_require_volume_mounted <cache_path>
#
# For a Darwin volume cache path, fail unless the volume exists and is a
# separate mounted filesystem. Other paths succeed without checking. Never
# creates the volume directory.
ci_disk_cache_require_volume_mounted() {
  local path="$1"
  local volume host
  volume="$(ci_disk_cache_volume_mount_point "$path")" || return 1
  if [[ -z "$volume" ]]; then
    return 0
  fi
  host="$(ci_disk_cache_hostname)"
  if [[ ! -d "$volume" ]] || ! ci_disk_cache_is_mount_point "$volume"; then
    _ci_disk_cache_err "disk-cache volume ${volume} is not mounted on ${host}; mount it before running CI"
    return 1
  fi
}

# ci_disk_cache_ensure_dir <cache_path>
#
# Confirms a Darwin volume is mounted (when the path is under one), then
# mkdir -p the cache directory. The volume mount point itself is never
# created: if it is missing, this fails before mkdir.
ci_disk_cache_ensure_dir() {
  local dir="$1"
  ci_disk_cache_require_volume_mounted "$dir" || return 1
  if ! mkdir -p "$dir"; then
    _ci_disk_cache_err "could not create disk-cache directory ${dir}"
    return 1
  fi
}

# ci_disk_cache_path <os_type> <ci_bazelrc>
#
# Prints the --disk_cache path that <ci_bazelrc> configures for
# `build:ci-<os_type>`. Parsing the rc rather than duplicating the path keeps
# .ci.bazelrc the single place the cache location is defined. Exactly one
# matching line must exist.
ci_disk_cache_path() {
  local os_type="$1" rcfile="$2"
  local line path="" matches=0
  if [[ ! -r "$rcfile" ]]; then
    _ci_disk_cache_err "cannot read ${rcfile} to find the ci-${os_type} disk cache path"
    return 1
  fi
  while IFS= read -r line || [[ -n "$line" ]]; do
    case "$line" in
      "build:ci-${os_type} --disk_cache="*)
        path="${line#*--disk_cache=}"
        matches=$((matches + 1))
        ;;
    esac
  done < "$rcfile"
  if [[ "$matches" -ne 1 || -z "$path" ]]; then
    _ci_disk_cache_err "expected exactly one 'build:ci-${os_type} --disk_cache=<path>' line in ${rcfile}, found ${matches}"
    return 1
  fi
  # Bazel expands `~` and `%workspace%` in --disk_cache; this library does not,
  # so a non-absolute value would be created and measured somewhere other than
  # where bazel puts the cache, and the cap would be sized from the wrong disk.
  if [[ "$path" != /* ]]; then
    _ci_disk_cache_err "--disk_cache for ci-${os_type} in ${rcfile} must be an absolute path, got '${path}'"
    return 1
  fi
  printf '%s\n' "$path"
}

# ci_disk_cache_fs_total_kb <dir>
#
# Prints the total size, in 1024-byte blocks, of the filesystem holding <dir>.
# <dir> must already exist: the caller creates the cache directory first (as
# bazel itself would), so that df reports the filesystem the cache really
# lands on rather than some ancestor's. Uses POSIX `df -P -k`, whose output is
# the same shape on Linux and macOS: a header line, then one line per
# filesystem whose second field is the total in 1024-blocks. The filesystem
# name can contain spaces on macOS, so the total is taken as the first field
# that is purely digits rather than positionally.
ci_disk_cache_fs_total_kb() {
  local dir="$1"
  local out status line field total=""
  if [[ ! -d "$dir" ]]; then
    _ci_disk_cache_err "disk-cache directory ${dir} does not exist, so its filesystem cannot be determined"
    return 1
  fi
  if ! command -v df > /dev/null 2>&1; then
    _ci_disk_cache_err "df is not available; cannot determine the filesystem holding ${dir}"
    return 1
  fi
  out="$(df -P -k "$dir" 2>&1)"
  status=$?
  if [[ "$status" -ne 0 ]]; then
    _ci_disk_cache_err "df -P -k ${dir} failed (exit ${status}): ${out}"
    return 1
  fi
  line="$(printf '%s\n' "$out" | sed -n '2p')"
  for field in $line; do
    if [[ "$field" =~ ^[0-9]+$ ]]; then
      total="$field"
      break
    fi
  done
  if [[ -z "$total" || "$total" -le 0 ]]; then
    _ci_disk_cache_err "could not parse a total size out of 'df -P -k ${dir}' output: ${out}"
    return 1
  fi
  printf '%s\n' "$total"
}

# ci_disk_cache_gc_percent <os_type> [total_kb]
#
# Prints the percentage of the OS's budget that becomes the GC cap.
# Linux: CI_DISK_CACHE_GC_PERCENT_LINUX. Darwin: the small or large
# container tier; [total_kb] is required (the APFS container size).
ci_disk_cache_gc_percent() {
  local os_type="$1" total_kb="${2:-}"
  case "$os_type" in
    linux)
      printf '%s\n' "$CI_DISK_CACHE_GC_PERCENT_LINUX"
      ;;
    darwin)
      if [[ -z "$total_kb" || ! "$total_kb" =~ ^[0-9]+$ ]]; then
        _ci_disk_cache_err "darwin disk-cache GC percent needs the APFS container size in 1024-byte blocks"
        return 1
      fi
      if [[ "$total_kb" -le "$CI_DISK_CACHE_DARWIN_SMALL_MAX_KB" ]]; then
        printf '%s\n' "$CI_DISK_CACHE_GC_PERCENT_DARWIN_SMALL"
      else
        printf '%s\n' "$CI_DISK_CACHE_GC_PERCENT_DARWIN_LARGE"
      fi
      ;;
    *)
      _ci_disk_cache_err "no disk-cache GC percent for os '${os_type}'"
      return 1
      ;;
  esac
}

# ci_disk_cache_apfs_container_total_kb [path]
#
# Prints the APFS container size, in 1024-byte blocks, from
# `diskutil info <path>`'s "Container Total Space" field (the parenthesized
# byte count). <path> defaults to CI_DISK_CACHE_APFS_CONTAINER_PATH (`/`).
# Fails if diskutil is missing, the command fails, or the field is absent.
ci_disk_cache_apfs_container_total_kb() {
  local path="${1:-$CI_DISK_CACHE_APFS_CONTAINER_PATH}"
  local out status bytes=""
  if ! command -v diskutil > /dev/null 2>&1; then
    _ci_disk_cache_err "diskutil is not available; cannot determine the APFS container size of ${path}"
    return 1
  fi
  out="$(diskutil info "$path" 2>&1)"
  status=$?
  if [[ "$status" -ne 0 ]]; then
    _ci_disk_cache_err "diskutil info ${path} failed (exit ${status}): ${out}"
    return 1
  fi
  # sed, not a here-string: macOS bash 3.2 materialises <<< in /tmp, which the
  # CI sandbox denies. Take the first matching line; the byte count is the
  # parenthesized figure, not the later "exactly N 512-Byte-Units".
  bytes="$(printf '%s\n' "$out" | sed -n 's/.*Container Total Space:.*(\([0-9][0-9]*\) Bytes).*/\1/p' | sed -n '1p')"
  if [[ -z "$bytes" || ! "$bytes" =~ ^[0-9]+$ || "$bytes" -le 0 ]]; then
    _ci_disk_cache_err "could not parse Container Total Space out of 'diskutil info ${path}' output: ${out}"
    return 1
  fi
  printf '%s\n' "$((bytes / 1024))"
}

# ci_disk_cache_budget_total_kb <os_type> <dir>
#
# Prints the size, in 1024-byte blocks, that the GC cap is a percentage of.
# Linux: the filesystem holding <dir>. Darwin: the APFS container of `/`,
# because <dir> lives on a volume that shares that container.
ci_disk_cache_budget_total_kb() {
  local os_type="$1" dir="$2"
  case "$os_type" in
    linux)
      ci_disk_cache_fs_total_kb "$dir"
      ;;
    darwin)
      ci_disk_cache_apfs_container_total_kb
      ;;
    *)
      _ci_disk_cache_err "cannot size disk-cache GC cap for os '${os_type}'"
      return 1
      ;;
  esac
}

# ci_disk_cache_gc_cap_log_line <os_type> <dir> <total_kb> <cap> <percent>
#
# The `[ci-env]` line printed at the start of every CI step so the computed
# limit is visible in Buildkite.
ci_disk_cache_gc_cap_log_line() {
  local os_type="$1" dir="$2" total_kb="$3" cap="$4" percent="$5"
  local total_gb
  total_gb=$((total_kb / 1048576))
  case "$os_type" in
    darwin)
      printf '%s\n' "--- [ci-env] disk cache ${dir}: APFS container is ${total_gb} GB, GC cap ${cap} (${percent}% of container)"
      ;;
    *)
      printf '%s\n' "--- [ci-env] disk cache ${dir}: filesystem is ${total_gb} GB, GC cap ${cap} (${percent}%)"
      ;;
  esac
}

# ci_disk_cache_gc_cap_from_total_kb <total_kb>
#
# Prints the --experimental_disk_cache_gc_max_size value for a budget of
# <total_kb> 1024-byte blocks: CI_DISK_CACHE_GC_PERCENT of it, rounded down to
# whole gigabytes (the unit bazel's size flags take, e.g. `250G`).
ci_disk_cache_gc_cap_from_total_kb() {
  local total_kb="$1"
  local cap_gb
  if [[ ! "$total_kb" =~ ^[0-9]+$ ]]; then
    _ci_disk_cache_err "budget size '${total_kb}' is not a whole number of 1024-byte blocks"
    return 1
  fi
  cap_gb=$((total_kb * CI_DISK_CACHE_GC_PERCENT / 100 / 1048576))
  if [[ "$cap_gb" -lt 1 ]]; then
    _ci_disk_cache_err "budget of ${total_kb} KB is too small to host a CI disk cache (${CI_DISK_CACHE_GC_PERCENT}% of it is under 1 GB)"
    return 1
  fi
  printf '%sG\n' "$cap_gb"
}

# ci_disk_cache_gc_configure <os_type> <ci_bazelrc>
#
# The composition ci-env.sh uses: resolve the cache path, refuse an unmounted
# Darwin volume, compute the OS budget and GC percent, derive the cap, print
# the Buildkite log line, and set the CI_DISK_CACHE_* variables the caller
# interpolates into CI_BAZEL_FLAGS. Prints the log line on stdout.
ci_disk_cache_gc_configure() {
  local os_type="$1" rcfile="$2"
  CI_DISK_CACHE_DIR="$(ci_disk_cache_path "$os_type" "$rcfile")" || return 1
  ci_disk_cache_ensure_dir "$CI_DISK_CACHE_DIR" || return 1
  CI_DISK_CACHE_BUDGET_TOTAL_KB="$(ci_disk_cache_budget_total_kb "$os_type" "$CI_DISK_CACHE_DIR")" || return 1
  CI_DISK_CACHE_GC_PERCENT="$(ci_disk_cache_gc_percent "$os_type" "$CI_DISK_CACHE_BUDGET_TOTAL_KB")" || return 1
  CI_DISK_CACHE_GC_MAX_SIZE="$(ci_disk_cache_gc_cap_from_total_kb "$CI_DISK_CACHE_BUDGET_TOTAL_KB")" || return 1
  ci_disk_cache_gc_cap_log_line "$os_type" "$CI_DISK_CACHE_DIR" \
    "$CI_DISK_CACHE_BUDGET_TOTAL_KB" "$CI_DISK_CACHE_GC_MAX_SIZE" "$CI_DISK_CACHE_GC_PERCENT"
}

# ci_repobin_cache_configure <os_type>
#
# On Darwin CI hosts with a mounted, writable /Volumes/build-storage external
# disk (arbitrary, determinist, rascal), place repobin's binary/checkout cache
# (~9-11 GB per host) on that external disk rather than ~/.cache/repobin on the
# 245 GB internal APFS container. Never creates /Volumes/build-storage itself;
# leaves REPOBIN_CACHE_DIR untouched when already set or on hosts without
# /Volumes/build-storage.
ci_repobin_cache_configure() {
  local os_type="$1"
  local root build_storage target
  if [[ -n "${REPOBIN_CACHE_DIR:-}" || "$os_type" != "darwin" ]]; then
    return 0
  fi
  root="$(_ci_disk_cache_trim_slash "$CI_DISK_CACHE_VOLUMES_ROOT")"
  if [[ -z "$root" || "$root" != /* ]]; then
    return 0
  fi
  build_storage="${root}/build-storage"
  if [[ -d "$build_storage" && -w "$build_storage" ]] && ci_disk_cache_is_mount_point "$build_storage" 2>/dev/null; then
    target="${build_storage}/repobin-cache"
    if mkdir -p "$target" 2>/dev/null; then
      export REPOBIN_CACHE_DIR="$target"
      printf '%s\n' "--- [ci-env] repobin cache ${REPOBIN_CACHE_DIR}"
    fi
  fi
  return 0
}
