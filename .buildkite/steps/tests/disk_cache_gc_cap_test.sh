#!/bin/bash
#
# Tests for .buildkite/steps/disk-cache-gc-cap.sh, the library ci-env.sh uses
# to size --experimental_disk_cache_gc_max_size to the filesystem that holds
# the CI disk cache, and to refuse an unmounted Darwin disk-cache volume.
#
# `df` is stubbed: the hermetic test sandbox's PATH does not carry it, and a
# stub is also what lets the test exercise specific filesystem sizes, a df
# failure, and df's output shape on both OSes. The pure arithmetic and the rc
# parsing run against the real library code.
#
# Fixture files are written with printf, not here-documents: bash 3.2 (the
# macOS /bin/bash) backs here-documents with files under /tmp regardless of
# TMPDIR, and the sandbox denies that.

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
# shellcheck source=../disk-cache-gc-cap.sh
source "${workspace}/.buildkite/steps/disk-cache-gc-cap.sh"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

# expect_output <expected> <description> <command...>
expect_output() {
  local expected="$1" what="$2"
  shift 2
  local actual
  if ! actual="$("$@" 2> /dev/null)"; then
    fail "${what}: expected success with output '${expected}', command failed"
    return
  fi
  if [[ "$actual" != "$expected" ]]; then
    fail "${what}: expected '${expected}', got '${actual}'"
  fi
}

# expect_error <stderr-substring> <description> <command...>
expect_error() {
  local needle="$1" what="$2"
  shift 2
  local stdout stderr_file
  stderr_file="$(mktemp "${TEST_TMPDIR:?}/stderr.XXXXXX")"
  if stdout="$("$@" 2> "$stderr_file")"; then
    fail "${what}: expected failure, succeeded with output '${stdout}'"
    return
  fi
  if [[ -n "$stdout" ]]; then
    fail "${what}: a failing call must print nothing on stdout, printed '${stdout}'"
  fi
  if ! grep -q "\[ci-env\] error: " "$stderr_file"; then
    fail "${what}: stderr lacks the '[ci-env] error:' prefix: $(cat "$stderr_file")"
  fi
  if ! grep -qF -- "$needle" "$stderr_file"; then
    fail "${what}: stderr lacks '${needle}': $(cat "$stderr_file")"
  fi
}

# write_lines <file> <line...>
write_lines() {
  local file="$1"
  shift
  printf '%s\n' "$@" > "$file"
}

# ---------------------------------------------------------------------------
# ci_disk_cache_gc_cap_from_total_kb: cap arithmetic.
# ---------------------------------------------------------------------------

# The host from the incident: a 500 GB VM whose df reported 489 GiB total.
expect_output "391G" "489 GiB disk" ci_disk_cache_gc_cap_from_total_kb 512753664
# An exact 500 GiB filesystem.
expect_output "400G" "500 GiB disk" ci_disk_cache_gc_cap_from_total_kb 524288000
# The 3.6 TiB secondary disks on the office Linux hosts.
expect_output "2880G" "3.6 TiB disk" ci_disk_cache_gc_cap_from_total_kb 3774873600
# 1.25 GiB is the smallest filesystem that yields a whole gigabyte; anything
# less rounds down to zero and must be refused.
expect_output "1G" "1.25 GiB disk" ci_disk_cache_gc_cap_from_total_kb 1310720
expect_error "too small" "just under 1.25 GiB" ci_disk_cache_gc_cap_from_total_kb 1310719
expect_error "too small" "1 GiB disk" ci_disk_cache_gc_cap_from_total_kb 1048576
expect_error "too small" "zero-size budget" ci_disk_cache_gc_cap_from_total_kb 0
expect_error "not a whole number" "non-numeric size" ci_disk_cache_gc_cap_from_total_kb 12abc
expect_error "not a whole number" "empty size" ci_disk_cache_gc_cap_from_total_kb ""
expect_error "not a whole number" "negative size" ci_disk_cache_gc_cap_from_total_kb -5
# Bazel size flags take whole units, so the cap is never fractional.
expect_output "7G" "rounds down, never up" ci_disk_cache_gc_cap_from_total_kb 10485759
if [[ "$CI_DISK_CACHE_GC_PERCENT" -le 0 || "$CI_DISK_CACHE_GC_PERCENT" -ge 100 ]]; then
  fail "CI_DISK_CACHE_GC_PERCENT must leave headroom on the disk, is ${CI_DISK_CACHE_GC_PERCENT}"
fi
expect_output "80" "linux percent" ci_disk_cache_gc_percent linux
expect_output "5" "darwin small-container percent" ci_disk_cache_gc_percent darwin 239257812
expect_output "10" "darwin large-container percent" ci_disk_cache_gc_percent darwin 482421875
expect_output "5" "darwin percent at small-max cutoff" \
  ci_disk_cache_gc_percent darwin "$CI_DISK_CACHE_DARWIN_SMALL_MAX_KB"
expect_output "10" "darwin percent just above cutoff" \
  ci_disk_cache_gc_percent darwin $((CI_DISK_CACHE_DARWIN_SMALL_MAX_KB + 1))
expect_error "needs the APFS container size" "darwin percent without size" \
  ci_disk_cache_gc_percent darwin
expect_error "no disk-cache GC percent" "unknown os percent" ci_disk_cache_gc_percent freebsd
if [[ "$CI_DISK_CACHE_GC_PERCENT_LINUX" -le 0 || "$CI_DISK_CACHE_GC_PERCENT_LINUX" -ge 100 ]]; then
  fail "CI_DISK_CACHE_GC_PERCENT_LINUX must leave headroom, is ${CI_DISK_CACHE_GC_PERCENT_LINUX}"
fi
if [[ "$CI_DISK_CACHE_GC_PERCENT_DARWIN_SMALL" -le 0 || "$CI_DISK_CACHE_GC_PERCENT_DARWIN_SMALL" -ge 100 ]]; then
  fail "CI_DISK_CACHE_GC_PERCENT_DARWIN_SMALL must leave headroom, is ${CI_DISK_CACHE_GC_PERCENT_DARWIN_SMALL}"
fi
if [[ "$CI_DISK_CACHE_GC_PERCENT_DARWIN_LARGE" -le 0 || "$CI_DISK_CACHE_GC_PERCENT_DARWIN_LARGE" -ge 100 ]]; then
  fail "CI_DISK_CACHE_GC_PERCENT_DARWIN_LARGE must leave headroom, is ${CI_DISK_CACHE_GC_PERCENT_DARWIN_LARGE}"
fi
if [[ "$CI_DISK_CACHE_GC_PERCENT_DARWIN_SMALL" -ge "$CI_DISK_CACHE_GC_PERCENT_LINUX" ]]; then
  fail "Darwin small percent must be below Linux: Darwin cache shares the APFS container with macOS"
fi
if [[ "$CI_DISK_CACHE_GC_PERCENT_DARWIN_LARGE" -ge "$CI_DISK_CACHE_GC_PERCENT_LINUX" ]]; then
  fail "Darwin large percent must be below Linux: Darwin cache shares the APFS container with macOS"
fi
if [[ "$CI_DISK_CACHE_GC_PERCENT_DARWIN_SMALL" -ge "$CI_DISK_CACHE_GC_PERCENT_DARWIN_LARGE" ]]; then
  fail "Darwin small-container percent must be below the large-container percent"
fi

# Darwin fleet containers (SI GB from diskutil), 2026-12-05.
# 245e9 bytes / 1024 = 239257812 KB → 11G at 5%; 494e9 → 46G at 10%.
# 5% is the reclamation target derived from rascal: non-cache 221 GB + 13 GB
# free-space reserve leaves 11 GB for the disk cache, below the 20 GB that
# filled the host. 10% of 245 GB is 22G, which would evict nothing.
old_pct="$CI_DISK_CACHE_GC_PERCENT"
CI_DISK_CACHE_GC_PERCENT=5
expect_output "11G" "245 GB container at 5%" ci_disk_cache_gc_cap_from_total_kb 239257812
CI_DISK_CACHE_GC_PERCENT=10
expect_output "46G" "494 GB container at 10%" ci_disk_cache_gc_cap_from_total_kb 482421875
expect_output "22G" "245 GB container at 10% (above measured cache)" \
  ci_disk_cache_gc_cap_from_total_kb 239257812
# 80% of those same containers would be 182G / 368G — the cap that never
# fired when rascal filled up.
CI_DISK_CACHE_GC_PERCENT=80
expect_output "182G" "245 GB at linux 80% (too large for Darwin)" ci_disk_cache_gc_cap_from_total_kb 239257812
CI_DISK_CACHE_GC_PERCENT="$old_pct"

# ---------------------------------------------------------------------------
# ci_disk_cache_path: locating the configured --disk_cache in .ci.bazelrc.
# ---------------------------------------------------------------------------

rc_dir="$(mktemp -d "${TEST_TMPDIR:?}/rc.XXXXXX")"
write_lines "${rc_dir}/good.bazelrc" \
  'build:ci --experimental_disk_cache_gc_max_size=3T' \
  'build:ci-linux --config=ci' \
  'build:ci-linux --repository_cache=/mnt/ssd/bazel/repo_cache' \
  'build:ci-linux --disk_cache=/mnt/ssd/bazel/disk_cache' \
  'build:ci-darwin --config=ci' \
  'build:ci-darwin --disk_cache=/Volumes/ssd/bazel/disk_cache'
expect_output "/mnt/ssd/bazel/disk_cache" "linux path" ci_disk_cache_path linux "${rc_dir}/good.bazelrc"
expect_output "/Volumes/ssd/bazel/disk_cache" "darwin path" ci_disk_cache_path darwin "${rc_dir}/good.bazelrc"
expect_error "found 0" "unknown os" ci_disk_cache_path freebsd "${rc_dir}/good.bazelrc"
expect_error "cannot read" "missing rc file" ci_disk_cache_path linux "${rc_dir}/absent.bazelrc"

write_lines "${rc_dir}/dup.bazelrc" \
  'build:ci-linux --disk_cache=/mnt/ssd/bazel/disk_cache' \
  'build:ci-linux --disk_cache=/mnt/other/disk_cache'
expect_error "found 2" "ambiguous rc" ci_disk_cache_path linux "${rc_dir}/dup.bazelrc"

write_lines "${rc_dir}/empty-path.bazelrc" 'build:ci-linux --disk_cache='
expect_error "found 1" "empty path" ci_disk_cache_path linux "${rc_dir}/empty-path.bazelrc"

# Bazel expands `~` and `%workspace%` in --disk_cache; this library does not, so
# anything but an absolute path must fail rather than be measured in the wrong
# place.
write_lines "${rc_dir}/tilde.bazelrc" 'build:ci-linux --disk_cache=~/.cache/bazelcache'
expect_error "must be an absolute path" "tilde path" ci_disk_cache_path linux "${rc_dir}/tilde.bazelrc"
write_lines "${rc_dir}/workspace.bazelrc" 'build:ci-linux --disk_cache=%workspace%/cache'
expect_error "must be an absolute path" "%workspace% path" ci_disk_cache_path linux "${rc_dir}/workspace.bazelrc"
write_lines "${rc_dir}/relative.bazelrc" 'build:ci-linux --disk_cache=cache/dir'
expect_error "must be an absolute path" "relative path" ci_disk_cache_path linux "${rc_dir}/relative.bazelrc"

# A final line without a trailing newline still counts.
printf 'build:ci-linux --disk_cache=/mnt/ssd/bazel/disk_cache' > "${rc_dir}/no-newline.bazelrc"
expect_output "/mnt/ssd/bazel/disk_cache" "no trailing newline" ci_disk_cache_path linux "${rc_dir}/no-newline.bazelrc"

# The real rc must keep the lines the library looks for, on both OSes.
real_rc="${workspace}/.ci.bazelrc"
expect_output "/mnt/ssd/bazel/disk_cache" "real .ci.bazelrc linux" ci_disk_cache_path linux "$real_rc"
expect_output "/Volumes/ssd/bazel/disk_cache" "real .ci.bazelrc darwin" ci_disk_cache_path darwin "$real_rc"

# ---------------------------------------------------------------------------
# ci_disk_cache_fs_total_kb: reading the filesystem size via df.
# ---------------------------------------------------------------------------

cache_dir="$(mktemp -d "${TEST_TMPDIR:?}/disk_cache.XXXXXX")"
stub_bin="$(mktemp -d "${TEST_TMPDIR:?}/bin.XXXXXX")"
original_path="$PATH"

# install_df <line...>: installs a `df` stub whose body is the given lines.
install_df() {
  write_lines "${stub_bin}/df" '#!/bin/bash' "$@"
  chmod +x "${stub_bin}/df"
}

# An unresolvable path never reaches df.
expect_error "does not exist" "missing cache dir" ci_disk_cache_fs_total_kb "${cache_dir}/absent"

# Linux df -P -k output for the incident host.
install_df \
  'echo "Filesystem     1024-blocks      Used Available Capacity Mounted on"' \
  'echo "/dev/sda1        512753664  42991616 469762048       9% /mnt/ssd"'
PATH="${stub_bin}:${original_path}"
expect_output "512753664" "linux df output" ci_disk_cache_fs_total_kb "$cache_dir"

# macOS df -P -k output.
install_df \
  'echo "Filesystem   1024-blocks       Used Available Capacity  Mounted on"' \
  'echo "/dev/disk4s1  3906250000 1722325780 2183924220    45%    /Volumes/ssd"'
expect_output "3906250000" "macos df output" ci_disk_cache_fs_total_kb "$cache_dir"

# A filesystem name containing a space must not shift the total.
install_df \
  'echo "Filesystem   1024-blocks       Used Available Capacity  Mounted on"' \
  'echo "map auto_home   1000000          0   1000000     0%    /System/Volumes/Data/home"'
expect_output "1000000" "spaced filesystem name" ci_disk_cache_fs_total_kb "$cache_dir"

# The stub must be asked about the cache directory itself, with POSIX flags.
install_df \
  "if [[ \"\$1\" == \"-P\" && \"\$2\" == \"-k\" && \"\$3\" == \"${cache_dir}\" ]]; then" \
  '  echo "Filesystem 1024-blocks Used Available Capacity Mounted on"' \
  '  echo "/dev/x 2097152 0 2097152 0% /x"' \
  'else' \
  '  echo "unexpected df arguments: $*" >&2' \
  '  exit 2' \
  'fi'
expect_output "2097152" "df invoked as df -P -k <dir>" ci_disk_cache_fs_total_kb "$cache_dir"

# df failing (e.g. the mount vanished between mkdir and df) is an error that
# carries df's own message.
install_df \
  "echo \"df: ${cache_dir}: No such file or directory\" >&2" \
  'exit 1'
expect_error "No such file or directory" "df failure" ci_disk_cache_fs_total_kb "$cache_dir"

# Output that has no numeric total is an error, not a zero cap.
install_df 'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"'
expect_error "could not parse" "header-only df output" ci_disk_cache_fs_total_kb "$cache_dir"
install_df \
  'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"' \
  'echo "/dev/x - - - - /x"'
expect_error "could not parse" "dashes for sizes" ci_disk_cache_fs_total_kb "$cache_dir"

# No df on PATH at all. The sandbox PATH already lacks df, but the case must
# not depend on that: build a PATH holding only the tools this test and the
# library need, with df deliberately absent.
no_df_bin="$(mktemp -d "${TEST_TMPDIR:?}/no-df-bin.XXXXXX")"
for tool in bash cat chmod grep ln mktemp rm sed; do
  ln -s "$(command -v "$tool")" "${no_df_bin}/${tool}"
done
PATH="$no_df_bin"
expect_error "df is not available" "df missing" ci_disk_cache_fs_total_kb "$cache_dir"
PATH="$original_path"

# ---------------------------------------------------------------------------
# ci_disk_cache_df_mounted_on / ci_disk_cache_is_mount_point
# ---------------------------------------------------------------------------

PATH="${stub_bin}:${original_path}"
install_df \
  'echo "Filesystem     1024-blocks      Used Available Capacity Mounted on"' \
  'echo "/dev/sda1        512753664  42991616 469762048       9% /mnt/ssd"'
expect_output "/mnt/ssd" "linux df mounted on" ci_disk_cache_df_mounted_on "$cache_dir"

install_df \
  'echo "Filesystem   1024-blocks       Used Available Capacity  Mounted on"' \
  'echo "/dev/disk4s1  3906250000 1722325780 2183924220    45%    /Volumes/ssd"'
expect_output "/Volumes/ssd" "macos df mounted on" ci_disk_cache_df_mounted_on "$cache_dir"

install_df \
  'echo "Filesystem   1024-blocks       Used Available Capacity  Mounted on"' \
  'echo "map auto_home   1000000          0   1000000     0%    /System/Volumes/Data/home"'
expect_output "/System/Volumes/Data/home" "spaced mount point" ci_disk_cache_df_mounted_on "$cache_dir"

install_df \
  'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"' \
  "echo \"/dev/x 2097152 0 2097152 0% ${cache_dir}\""
if ! ci_disk_cache_is_mount_point "$cache_dir"; then
  fail "dir whose df Mounted-on is itself must count as a mount point"
fi

install_df \
  'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"' \
  'echo "/dev/disk1 2097152 0 2097152 0% /"'
if ci_disk_cache_is_mount_point "$cache_dir"; then
  fail "dir whose df Mounted-on is the parent filesystem must not count as a mount point"
fi
PATH="$original_path"

# ---------------------------------------------------------------------------
# Darwin volume mount: fail loud when /Volumes/<name> is missing or is not a
# separate filesystem; never mkdir the mount point. Linux cache paths skip this.
# ---------------------------------------------------------------------------

expect_output "/Volumes/ssd" "real darwin cache volume" \
  ci_disk_cache_volume_mount_point /Volumes/ssd/bazel/disk_cache
expect_output "" "linux path is not a darwin volume" \
  ci_disk_cache_volume_mount_point /mnt/ssd/bazel/disk_cache

fake_volumes="$(mktemp -d "${TEST_TMPDIR:?}/volumes.XXXXXX")"
CI_DISK_CACHE_VOLUMES_ROOT="$fake_volumes"
darwin_cache="${fake_volumes}/ssd/bazel/disk_cache"
host="$(ci_disk_cache_hostname)"

expect_output "${fake_volumes}/ssd" "volume from cache path" \
  ci_disk_cache_volume_mount_point "$darwin_cache"
expect_output "${fake_volumes}/ssd" "volume when cache is the volume" \
  ci_disk_cache_volume_mount_point "${fake_volumes}/ssd"

# Missing volume: no leftover directory, mkdir must not create one.
expect_error "disk-cache volume ${fake_volumes}/ssd is not mounted on ${host}" \
  "unmounted missing volume" ci_disk_cache_require_volume_mounted "$darwin_cache"
expect_error "mount it before running CI" \
  "unmounted missing volume names the remedy" ci_disk_cache_require_volume_mounted "$darwin_cache"
expect_error "disk-cache volume ${fake_volumes}/ssd is not mounted on ${host}" \
  "ensure_dir unmounted missing volume" ci_disk_cache_ensure_dir "$darwin_cache"
if [[ -e "${fake_volumes}/ssd" ]]; then
  fail "ensure_dir created the volume mount point ${fake_volumes}/ssd"
fi

# Leftover directory on the parent filesystem (the volume is not mounted).
mkdir -p "${fake_volumes}/ssd"
PATH="${stub_bin}:${original_path}"
install_df \
  'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"' \
  "echo \"/dev/disk1 2097152 0 2097152 0% ${fake_volumes}\""
expect_error "disk-cache volume ${fake_volumes}/ssd is not mounted on ${host}" \
  "unmounted leftover directory" ci_disk_cache_require_volume_mounted "$darwin_cache"
expect_error "disk-cache volume ${fake_volumes}/ssd is not mounted on ${host}" \
  "ensure_dir unmounted leftover directory" ci_disk_cache_ensure_dir "$darwin_cache"
if [[ -e "${fake_volumes}/ssd/bazel" ]]; then
  fail "ensure_dir created cache dirs on an unmounted leftover volume"
fi

# Mounted volume: create subdirectories inside it, not the volume itself.
install_df \
  'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"' \
  "echo \"/dev/disk4s1 3906250000 0 3906250000 0% ${fake_volumes}/ssd\""
if ! ci_disk_cache_require_volume_mounted "$darwin_cache"; then
  fail "mounted volume: require should succeed"
fi
if ! ci_disk_cache_ensure_dir "$darwin_cache"; then
  fail "mounted volume: ensure_dir should succeed"
fi
if [[ ! -d "$darwin_cache" ]]; then
  fail "mounted volume: ensure_dir should mkdir cache subdirectories"
fi

# Linux cache path: no volume check, mkdir as before.
PATH="$original_path"
CI_DISK_CACHE_VOLUMES_ROOT="/Volumes"
env_sh="${workspace}/.buildkite/steps/ci-env.sh"
if grep -E '^[[:space:]]*mkdir -p "\$CI_DISK_CACHE_DIR"' "$env_sh"; then
  fail "ci-env.sh must not mkdir the disk-cache path itself (that would create /Volumes/<name>)"
fi
linux_cache="$(mktemp -d "${TEST_TMPDIR:?}/linux-cache.XXXXXX")/disk_cache"
if ! ci_disk_cache_ensure_dir "$linux_cache"; then
  fail "linux cache path: ensure_dir should mkdir without a volume check"
fi
if [[ ! -d "$linux_cache" ]]; then
  fail "linux cache path: ensure_dir should create the cache directory"
fi

# ---------------------------------------------------------------------------
# Darwin APFS container size via diskutil, and the budget selector.
# ---------------------------------------------------------------------------

install_diskutil() {
  write_lines "${stub_bin}/diskutil" '#!/bin/bash' "$@"
  chmod +x "${stub_bin}/diskutil"
}

PATH="${stub_bin}:${original_path}"
install_diskutil \
  'echo "   Device Identifier:         disk3s1s1"' \
  'echo "   Container Total Space:     245.1 GB (245000000000 Bytes) (exactly 478515625 512-Byte-Units)"' \
  'echo "   Container Free Space:      15.0 GB (15000000000 Bytes) (exactly 29296875 512-Byte-Units)"'
expect_output "239257812" "diskutil 245 GB container" ci_disk_cache_apfs_container_total_kb /

install_diskutil \
  'echo "   Container Total Space:     494.0 GB (494000000000 Bytes) (exactly 964843750 512-Byte-Units)"'
expect_output "482421875" "diskutil 494 GB container" ci_disk_cache_apfs_container_total_kb /

# The stub must be asked `diskutil info /` (or the override path).
install_diskutil \
  "if [[ \"\$1\" == \"info\" && \"\$2\" == \"/\" ]]; then" \
  '  echo "   Container Total Space:     2.0 TB (1995218165760 Bytes) (exactly 3896910480 512-Byte-Units)"' \
  'else' \
  '  echo "unexpected diskutil arguments: $*" >&2' \
  '  exit 2' \
  'fi'
expect_output "1948455240" "diskutil invoked as diskutil info /" ci_disk_cache_apfs_container_total_kb /

install_diskutil \
  'echo "diskutil: /: Not a valid volume" >&2' \
  'exit 1'
expect_error "Not a valid volume" "diskutil failure" ci_disk_cache_apfs_container_total_kb /

install_diskutil \
  'echo "   Volume Name:               Macintosh HD"' \
  'echo "   Disk Size:                 245.1 GB (245000000000 Bytes)"'
expect_error "could not parse Container Total Space" "diskutil without container field" \
  ci_disk_cache_apfs_container_total_kb /

no_diskutil_bin="$(mktemp -d "${TEST_TMPDIR:?}/no-diskutil-bin.XXXXXX")"
for tool in bash cat chmod grep ln mktemp rm sed df; do
  if command -v "$tool" > /dev/null 2>&1; then
    ln -s "$(command -v "$tool")" "${no_diskutil_bin}/${tool}"
  fi
done
PATH="$no_diskutil_bin"
expect_error "diskutil is not available" "diskutil missing" ci_disk_cache_apfs_container_total_kb /
PATH="${stub_bin}:${original_path}"

# Darwin budget uses the container, not df of the cache directory. df is
# stubbed to a different total so a Darwin path that still called df would
# not match the container size.
install_df \
  'echo "Filesystem   1024-blocks       Used Available Capacity  Mounted on"' \
  'echo "/dev/disk4s1  3906250000 1722325780 2183924220    45%    /Volumes/ssd"'
install_diskutil \
  'echo "   Container Total Space:     245.1 GB (245000000000 Bytes) (exactly 478515625 512-Byte-Units)"'
expect_output "239257812" "darwin budget is container" \
  ci_disk_cache_budget_total_kb darwin "$cache_dir"
expect_output "3906250000" "linux budget is still df" \
  ci_disk_cache_budget_total_kb linux "$cache_dir"
expect_error "cannot size disk-cache GC cap" "unknown os budget" \
  ci_disk_cache_budget_total_kb freebsd "$cache_dir"

old_pct="$CI_DISK_CACHE_GC_PERCENT"
total_kb="$(ci_disk_cache_budget_total_kb darwin "$cache_dir")"
CI_DISK_CACHE_GC_PERCENT="$(ci_disk_cache_gc_percent darwin "$total_kb")"
expect_output "11G" "darwin end to end 245 GB container" \
  ci_disk_cache_gc_cap_from_total_kb "$total_kb"
CI_DISK_CACHE_GC_PERCENT="$old_pct"
# Linux 80% of the stubbed df (3906250000 KB) is already covered by the
# 3.6 TiB / 500 GB cases above; the assertion here is that Darwin did not
# use that df total (3906250000 → 3725G at 10% or 2975G at 80%).

expect_output \
  "--- [ci-env] disk cache /Volumes/ssd/bazel/disk_cache: APFS container is 228 GB, GC cap 11G (5% of container)" \
  "darwin log line" \
  ci_disk_cache_gc_cap_log_line darwin /Volumes/ssd/bazel/disk_cache 239257812 11G 5
expect_output \
  "--- [ci-env] disk cache /mnt/ssd/bazel/disk_cache: filesystem is 489 GB, GC cap 391G (80%)" \
  "linux log line" \
  ci_disk_cache_gc_cap_log_line linux /mnt/ssd/bazel/disk_cache 512753664 391G 80

# Behavioural Darwin integration: diskutil stub + mounted volume + Darwin
# os_type, asserting percent, container size, cap, and log line.
CI_DISK_CACHE_VOLUMES_ROOT="$fake_volumes"
write_lines "${rc_dir}/darwin.bazelrc" \
  "build:ci-darwin --disk_cache=${fake_volumes}/ssd/bazel/disk_cache"
install_df \
  'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"' \
  "echo \"/dev/disk4s1 3906250000 0 3906250000 0% ${fake_volumes}/ssd\""
install_diskutil \
  'echo "   Container Total Space:     245.1 GB (245000000000 Bytes) (exactly 478515625 512-Byte-Units)"'
# configure must reject an absent volume before creating its mount point.
unmounted_cache="${fake_volumes}/absent/bazel/disk_cache"
write_lines "${rc_dir}/unmounted.bazelrc" \
  "build:ci-darwin --disk_cache=${unmounted_cache}"
expect_error "disk-cache volume ${fake_volumes}/absent is not mounted on ${host}" \
  "darwin configure unmounted volume" \
  ci_disk_cache_gc_configure darwin "${rc_dir}/unmounted.bazelrc"
if [[ -e "${fake_volumes}/absent" ]]; then
  fail "configure created an unmounted volume mount point"
fi

# Redirect, do not command-substitute: configure sets CI_DISK_CACHE_* in
# the current shell, and a subshell would drop them.
darwin_log_file="$(mktemp "${TEST_TMPDIR:?}/darwin-log.XXXXXX")"
if ! ci_disk_cache_gc_configure darwin "${rc_dir}/darwin.bazelrc" > "$darwin_log_file"; then
  fail "darwin configure 245 GB: expected success"
else
  darwin_log="$(cat "$darwin_log_file")"
  if [[ "$CI_DISK_CACHE_GC_PERCENT" != "5" ]]; then
    fail "darwin configure 245 GB percent: expected 5, got '${CI_DISK_CACHE_GC_PERCENT}'"
  fi
  if [[ "$CI_DISK_CACHE_BUDGET_TOTAL_KB" != "239257812" ]]; then
    fail "darwin configure 245 GB budget: expected 239257812, got '${CI_DISK_CACHE_BUDGET_TOTAL_KB}'"
  fi
  if [[ "$CI_DISK_CACHE_GC_MAX_SIZE" != "11G" ]]; then
    fail "darwin configure 245 GB cap: expected 11G, got '${CI_DISK_CACHE_GC_MAX_SIZE}'"
  fi
  expected_log="--- [ci-env] disk cache ${fake_volumes}/ssd/bazel/disk_cache: APFS container is 228 GB, GC cap 11G (5% of container)"
  if [[ "$darwin_log" != "$expected_log" ]]; then
    fail "darwin configure 245 GB log: expected '${expected_log}', got '${darwin_log}'"
  fi
fi

install_diskutil \
  'echo "   Container Total Space:     494.0 GB (494000000000 Bytes) (exactly 964843750 512-Byte-Units)"'
if ! ci_disk_cache_gc_configure darwin "${rc_dir}/darwin.bazelrc" > "$darwin_log_file"; then
  fail "darwin configure 494 GB: expected success"
else
  darwin_log="$(cat "$darwin_log_file")"
  if [[ "$CI_DISK_CACHE_GC_PERCENT" != "10" ]]; then
    fail "darwin configure 494 GB percent: expected 10, got '${CI_DISK_CACHE_GC_PERCENT}'"
  fi
  if [[ "$CI_DISK_CACHE_GC_MAX_SIZE" != "46G" ]]; then
    fail "darwin configure 494 GB cap: expected 46G, got '${CI_DISK_CACHE_GC_MAX_SIZE}'"
  fi
  expected_log="--- [ci-env] disk cache ${fake_volumes}/ssd/bazel/disk_cache: APFS container is 460 GB, GC cap 46G (10% of container)"
  if [[ "$darwin_log" != "$expected_log" ]]; then
    fail "darwin configure 494 GB log: expected '${expected_log}', got '${darwin_log}'"
  fi
fi
CI_DISK_CACHE_VOLUMES_ROOT="/Volumes"

PATH="$original_path"

# ---------------------------------------------------------------------------
# Linux configure(): the same function ci-env.sh calls, with stubbed df.
# ---------------------------------------------------------------------------

linux_cache="$(mktemp -d "${TEST_TMPDIR:?}/linux-configure.XXXXXX")/disk_cache"
write_lines "${rc_dir}/linux.bazelrc" \
  "build:ci-linux --disk_cache=${linux_cache}"
install_df \
  'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"' \
  'echo "/dev/sda1 512753664 42991616 469762048 9% /mnt/ssd"'
PATH="${stub_bin}:${original_path}"
linux_log_file="$(mktemp "${TEST_TMPDIR:?}/linux-log.XXXXXX")"
if ! ci_disk_cache_gc_configure linux "${rc_dir}/linux.bazelrc" > "$linux_log_file"; then
  fail "linux configure 489 GiB: expected success"
else
  linux_log="$(cat "$linux_log_file")"
  if [[ "$CI_DISK_CACHE_DIR" != "$linux_cache" ]]; then
    fail "linux configure dir: expected '${linux_cache}', got '${CI_DISK_CACHE_DIR}'"
  fi
  if [[ "$CI_DISK_CACHE_GC_PERCENT" != "80" ]]; then
    fail "linux configure percent: expected 80, got '${CI_DISK_CACHE_GC_PERCENT}'"
  fi
  if [[ "$CI_DISK_CACHE_BUDGET_TOTAL_KB" != "512753664" ]]; then
    fail "linux configure budget: expected 512753664, got '${CI_DISK_CACHE_BUDGET_TOTAL_KB}'"
  fi
  if [[ "$CI_DISK_CACHE_GC_MAX_SIZE" != "391G" ]]; then
    fail "linux configure cap: expected 391G, got '${CI_DISK_CACHE_GC_MAX_SIZE}'"
  fi
  expected_linux_log="--- [ci-env] disk cache ${linux_cache}: filesystem is 489 GB, GC cap 391G (80%)"
  if [[ "$linux_log" != "$expected_linux_log" ]]; then
    fail "linux configure log: expected '${expected_linux_log}', got '${linux_log}'"
  fi
  if [[ ! -d "$linux_cache" ]]; then
    fail "linux configure must create the cache directory"
  fi
fi
PATH="$original_path"

# ---------------------------------------------------------------------------
# ci_repobin_cache_configure: moves repobin cache to mounted /Volumes/build-storage
# on Darwin hosts that have it, never creates an unmounted volume, and preserves
# caller overrides and hosts without /Volumes/build-storage.
# ---------------------------------------------------------------------------

repobin_volumes="$(mktemp -d "${TEST_TMPDIR:?}/repobin-vols.XXXXXX")"
CI_DISK_CACHE_VOLUMES_ROOT="$repobin_volumes"
PATH="${stub_bin}:${original_path}"
unset REPOBIN_CACHE_DIR

# Absent /Volumes/build-storage: leaves REPOBIN_CACHE_DIR unset and creates nothing.
ci_repobin_cache_configure darwin
if [[ -n "${REPOBIN_CACHE_DIR:-}" || -e "${repobin_volumes}/build-storage" ]]; then
  fail "absent build-storage must leave REPOBIN_CACHE_DIR unset and create nothing"
fi

# Unmounted leftover directory: leaves REPOBIN_CACHE_DIR unset and creates no repobin-cache.
mkdir -p "${repobin_volumes}/build-storage"
install_df \
  'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"' \
  "echo \"/dev/disk1 2097152 0 2097152 0% ${repobin_volumes}\""
ci_repobin_cache_configure darwin
if [[ -n "${REPOBIN_CACHE_DIR:-}" || -e "${repobin_volumes}/build-storage/repobin-cache" ]]; then
  fail "unmounted build-storage directory must not receive repobin-cache"
fi

# Mounted /Volumes/build-storage on Linux: ignored (Darwin only).
install_df \
  'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"' \
  "echo \"/dev/disk7s1 1953309744 0 1953309744 0% ${repobin_volumes}/build-storage\""
ci_repobin_cache_configure linux
if [[ -n "${REPOBIN_CACHE_DIR:-}" ]]; then
  fail "linux must leave REPOBIN_CACHE_DIR unset"
fi

# Mounted, writable /Volumes/build-storage on Darwin: exports REPOBIN_CACHE_DIR.
expect_output \
  "--- [ci-env] repobin cache ${repobin_volumes}/build-storage/repobin-cache" \
  "darwin mounted build-storage repobin cache" \
  ci_repobin_cache_configure darwin
ci_repobin_cache_configure darwin > /dev/null
if [[ "${REPOBIN_CACHE_DIR:-}" != "${repobin_volumes}/build-storage/repobin-cache" ]]; then
  fail "expected REPOBIN_CACHE_DIR under build-storage, got '${REPOBIN_CACHE_DIR:-}'"
fi
if [[ ! -d "${repobin_volumes}/build-storage/repobin-cache" ]]; then
  fail "expected repobin-cache directory to be created on mounted build-storage"
fi

# Explicit caller REPOBIN_CACHE_DIR wins.
REPOBIN_CACHE_DIR="/custom/repobin"
ci_repobin_cache_configure darwin
if [[ "$REPOBIN_CACHE_DIR" != "/custom/repobin" ]]; then
  fail "caller REPOBIN_CACHE_DIR must be preserved"
fi
unset REPOBIN_CACHE_DIR
CI_DISK_CACHE_VOLUMES_ROOT="/Volumes"
PATH="$original_path"

if [[ "$failures" -ne 0 ]]; then
  echo "${failures} assertion(s) failed" >&2
  exit 1
fi
echo "ok"
