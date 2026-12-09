#!/bin/bash
#
# Script-level test for .buildkite/steps/macos-removable-volumes-check.sh
# and its ordering in .buildkite/steps/ci-env.sh.

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
ci_env="${workspace}/.buildkite/steps/ci-env.sh"
check_sh="${workspace}/.buildkite/steps/macos-removable-volumes-check.sh"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

fixture="$(mktemp -d "${TEST_TMPDIR:?}/macos-remvol-check.XXXXXX")"
mkdir -p "${fixture}/bin"

annotate_log="${fixture}/annotations.log"
printf '%s\n' \
  '#!/bin/bash' \
  "printf '%s\n' \"\$*\" >> \"${annotate_log}\"" \
  > "${fixture}/bin/buildkite-agent"
chmod +x "${fixture}/bin/buildkite-agent"
printf '%s\n' '#!/bin/bash' \
  'if [[ "$1" == "list" ]]; then echo "PID Status Label"; echo "123 0 com.buildkite.agent"; else' \
  "printf '%s\n' \"\$*\" >> \"${annotate_log}\"" 'fi' > "${fixture}/bin/launchctl"
chmod +x "${fixture}/bin/launchctl"

# Verify ci-env.sh runs ci_macos_check_removable_volumes BEFORE disk-cache setup or Bazel.
python3 -c '
import sys
source = open(sys.argv[1], encoding="utf-8").read()
src_pos = source.index("source \"$(dirname \"${BASH_SOURCE[0]}\")/macos-removable-volumes-check.sh\"")
call_pos = source.index("ci_macos_check_removable_volumes \"$OS_TYPE\"", src_pos)
disk_pos = source.index("ci_disk_cache_gc_configure", call_pos)
boot_pos = source.index("bazel build --remote_download_outputs=toplevel //tools/repobin:repobin", disk_pos)
fetch_pos = source.index("if ! ci_fetch_boss_tags")
assert src_pos < call_pos < fetch_pos < disk_pos < boot_pos
' "$ci_env"

external_plist="${fixture}/external.plist"
empty_plist="${fixture}/empty.plist"

python3 -c '
from pathlib import Path
import plistlib
import sys

Path(sys.argv[1]).write_bytes(plistlib.dumps({
    "AllDisksAndPartitions": [
        {
            "DeviceIdentifier": "disk7",
            "APFSVolumes": [
                {"DeviceIdentifier": "disk7s1", "MountPoint": "/Volumes/build-storage"},
            ],
        },
        {
            "DeviceIdentifier": "disk5",
            "APFSVolumes": [
                {
                    "DeviceIdentifier": "disk5s1",
                    "MountPoint": "/Library/Developer/CoreSimulator/Volumes/iOS_23F77",
                },
            ],
        },
    ],
}))
Path(sys.argv[2]).write_bytes(plistlib.dumps({"AllDisksAndPartitions": []}))
' "$external_plist" "$empty_plist"

run_check() {
  local os_type="$1" plist_file="$2" preflight_override="$3"
  local out_file="${fixture}/stdout" err_file="${fixture}/stderr"
  : > "$annotate_log"
  local rc=0
  (
    PATH="${fixture}/bin:${PATH}" \
      CI_MACOS_TCC_EXTERNAL_PLIST_FILE="$plist_file" \
      CI_MACOS_TCC_PREFLIGHT_OVERRIDE="$preflight_override" \
      BUILDKITE_LABEL="Mac CI step" \
      BUILDKITE_JOB_ID="job-tcc" \
      /bin/bash -c "set -euo pipefail; source '$check_sh'; ci_macos_check_removable_volumes '$os_type'"
  ) > "$out_file" 2> "$err_file" || rc=$?
  return "$rc"
}

# 1. Linux steps skip the Darwin TCC preflight completely.
rc=0
run_check linux "$external_plist" "1,2" || rc=$?
[[ "$rc" -eq 0 ]] || fail "linux must skip check, got ${rc}"
[[ ! -s "${fixture}/stdout" && ! -s "${fixture}/stderr" ]] || fail "linux emitted unexpected output"

# 2. Darwin host with no external /Volumes/* mounts (e.g. gravitas, killingtime) passes.
rc=0
run_check darwin "$empty_plist" "1,2" || rc=$?
[[ "$rc" -eq 0 ]] || fail "internal-only darwin host must exit 0, got ${rc}"
grep -qF "no external /Volumes/* mounts" "${fixture}/stdout" || fail "missing internal-only summary"
[[ ! -s "$annotate_log" ]] || fail "internal-only host posted unexpected annotation"

# 3. Darwin host with external volume and Full Disk Access (0,2) passes.
rc=0
run_check darwin "$external_plist" "0,2" || rc=$?
[[ "$rc" -eq 0 ]] || fail "FDA=0 must pass, got ${rc}"
grep -qF "FullDiskAccess=allowed" "${fixture}/stdout" || fail "FDA allowed missing"
[[ ! -s "$annotate_log" ]] || fail "FDA allowed posted unexpected annotation"

# 4. Darwin host with external volume and Removable Volumes grant (1,0) passes.
rc=0
run_check darwin "$external_plist" "1,0" || rc=$?
[[ "$rc" -eq 0 ]] || fail "RemovableVolumes=0 must pass, got ${rc}"
grep -qF "RemovableVolumes=allowed" "${fixture}/stdout" || fail "RemovableVolumes allowed missing"
[[ ! -s "$annotate_log" ]] || fail "RemovableVolumes allowed posted unexpected annotation"

# 5. Darwin host with external volume and neither grant (1,2) fails closed before touching /Volumes.
rc=0
run_check darwin "$external_plist" "1,2" || rc=$?
[[ "$rc" -eq 1 ]] || fail "ungranted external-volume host must exit 1, got ${rc}"
grep -qxF "^^^ +++" "${fixture}/stdout" || fail "missing group expander on failure"
grep -qF "/Volumes/build-storage" "${fixture}/stderr" || fail "missing external volume name in stderr"
grep -qF -- "--style error" "$annotate_log" || fail "missing Buildkite error annotation"

grep -qF "disable gui/" "$annotate_log" || fail "agent launchd respawn was not disabled"
grep -qxF "stop" "$annotate_log" || fail "ungranted agent was not disconnected"

if [[ "$failures" -ne 0 ]]; then
  echo "${failures} assertion(s) failed" >&2
  exit 1
fi
echo "ok"
