#!/bin/bash

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
bazelrc="${workspace}/.bazelrc"
defs="${workspace}/tools/test-sandbox/defs.bzl"
wrapper="${workspace}/tools/test-sandbox/hermetic_test_wrapper.sh"
remote_sandbox="${workspace}/tools/test-sandbox/linux_remote_action_sandbox.sh"

# Each `[[ ]]` assertion calls this explicitly: macOS's bash 3.2 does not apply
# errexit to a failing `[[ ]]`.
fail() {
  echo "FAIL: $*" >&2
  exit 1
}

grep -Fqx 'test:linux --strategy=TestRunner=linux-sandbox' "${bazelrc}"
grep -Fqx 'test:linux --sandbox_tmpfs_path=/tmp' "${bazelrc}"
grep -Fqx 'test --sandbox_default_allow_network=false' "${bazelrc}"
grep -Fq 'network_tags.append("requires-network")' "${defs}"
grep -Fq 'mktemp" -d /tmp/mono-test.XXXXXX' "${wrapper}"

# The remote opt-in names the remote strategy alone. A comma fallback, or a
# second strategy line on the same config, would let a test that cannot run
# remotely run under some local strategy instead and still report a result.
grep -Fqx 'test:remote-tests --strategy=TestRunner=remote' "${bazelrc}"
remote_strategy_lines="$(grep -c -E '^[a-z]+:remote-tests .*strategy' "${bazelrc}" || true)"
[[ "${remote_strategy_lines}" == "1" ]] ||
  fail "expected one remote-tests strategy line, found ${remote_strategy_lines}"
# Remote and local results must not share a cache key.
grep -Fqx 'test:remote-tests --test_env=MONO_TEST_REMOTE_EXECUTION=1' "${bazelrc}"

# A Linux test that executes remotely has no linux-sandbox around it. The
# boundary is the worker's per-action sandbox, and these are the parts of it
# the guards depend on: a read-only host, new namespaces, no network unless the
# action carries the opt-in variable, a tmpfs /tmp for a test action, and no
# view of /home or of the sockets under /run.
grep -Fq -- '--ro-bind / /' "${remote_sandbox}"
grep -Fq -- '--unshare-pid --unshare-ipc --unshare-uts' "${remote_sandbox}"
grep -Fqx 'net_args=(--unshare-net)' "${remote_sandbox}"
grep -Fqx 'if [[ "${MONO_TEST_ALLOW_NETWORK:-}" == "1" ]]; then' "${remote_sandbox}"
grep -Fqx '  tmp_args=(--tmpfs /tmp)' "${remote_sandbox}"
grep -Fq -- '--tmpfs /run' "${remote_sandbox}"
grep -Fq -- '--tmpfs /home' "${remote_sandbox}"
# An action gets the umask a local action has, not the worker's.
grep -Fqx 'umask 022' "${remote_sandbox}"
# The opt-in variable the sandbox reads is the one the macros set via
# _network_opt_in. Pin both the helper's env/tag pairing and that every
# network_enabled_* macro delegates to it.
grep -Fq 'network_env["MONO_TEST_ALLOW_NETWORK"] = "1"' "${defs}"
network_macro_defs="$(grep -c -E '^def network_enabled_[a-z0-9_]+\(' "${defs}" || true)"
network_opt_in_calls="$(grep -c -F 'network_env, network_tags = _network_opt_in(env, tags)' "${defs}" || true)"
[[ "${network_macro_defs}" -ge 2 ]] ||
  fail "expected at least two network_enabled_* macros, found ${network_macro_defs}"
[[ "${network_opt_in_calls}" == "${network_macro_defs}" ]] ||
  fail "${network_macro_defs} network_enabled_* macros but ${network_opt_in_calls} _network_opt_in calls"

for key in \
  BOSS_SHAKE_APP_ID \
  BOSS_SHAKE_INSTALLATION_ID \
  BOSS_SHAKE_PRIVATE_KEY_PEM; do
  grep -Fqx "test --test_env=${key}=" "${bazelrc}"
  grep -Fq "${key}" "${wrapper}"
done

# Capture bubblewrap's arguments without needing nested namespaces. A logical
# PWD must be resolved before bubblewrap changes its own working directory.
fixture="${TEST_TMPDIR:?}/remote-cwd"
mkdir -p "${fixture}/work"
# Bash 3.2 creates heredoc files outside the macOS test's writable directory.
printf '%s\n' \
  '#!/bin/bash' \
  'while [[ "$#" -gt 0 ]]; do' \
  '  if [[ "$1" == "--chdir" ]]; then' \
  '    printf "%s\n" "$2"' \
  '    exit 0' \
  '  fi' \
  '  shift' \
  'done' \
  'exit 1' > "${fixture}/bwrap"
chmod +x "${fixture}/bwrap"
sed "s|^BWRAP=/usr/bin/bwrap$|BWRAP=${fixture}/bwrap|" "${remote_sandbox}" > "${fixture}/sandbox.sh"
physical_cwd="$(pwd -P)"
ln -s "${physical_cwd}" "${fixture}/logical-cwd"
actual="$(PWD="${fixture}/logical-cwd" NL_ACTION_DIRECTORY="${fixture}" bash "${fixture}/sandbox.sh" /bin/true)"
[[ "${actual}" == "${physical_cwd}" ]] ||
  fail "logical PWD was not resolved: got '${actual}', want '${physical_cwd}'"
if [[ -d /proc/self/cwd ]]; then
  actual="$(PWD=/proc/self/cwd NL_ACTION_DIRECTORY="${fixture}" bash "${fixture}/sandbox.sh" /bin/true)"
  [[ "${actual}" == "${physical_cwd}" ]] ||
    fail "/proc/self/cwd was not resolved: got '${actual}', want '${physical_cwd}'"
fi
