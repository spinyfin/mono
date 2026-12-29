#!/usr/bin/env bash
set -euo pipefail

[[ "${BUILDKITE:-}" == true && "${BUILDKITE_BRANCH:-}" == main && "${BUILDKITE_PULL_REQUEST:-false}" == false ]] || {
  echo 'NativeLink publishing requires a main-branch Buildkite build, not a PR or local invocation' >&2
  exit 1
}
[[ "$(hostname -s)" == headcrash ]] || {
  echo 'NativeLink publishing must run on headcrash' >&2
  exit 1
}
here="$(dirname "${BASH_SOURCE[0]}")"
# A slow older build must not undo a newer publication. Unrelated main
# changes are fine; changed dashboard or Prometheus sources require the newer build.
git fetch origin main
git diff --exit-code HEAD FETCH_HEAD -- tools/remote-execution/grafana tools/remote-execution/prometheus
# pipefail propagates validation, sudo, write and service failures to Buildkite.
# --bundle is the original four dashboards so an old host helper still publishes.
python3 "${here}/validate.py" --bundle |
  sudo -n /usr/local/libexec/nativelink-grafana/install.py
# Fifth dashboard. An old helper rejects this bundle without writing; any other
# failure (disk, permissions, service) must fail the job.
all_status=0
all_out="$(python3 "${here}/validate.py" --bundle-all |
  sudo -n /usr/local/libexec/nativelink-grafana/install.py 2>&1)" || all_status=$?
if [[ "${all_status}" -ne 0 ]]; then
  if [[ "${all_out}" == *"publication must contain exactly the provisioned dashboards"* ]]; then
    echo "Grafana helper rejected the full dashboard bundle; the four NativeLink dashboards remain published. Reinstall the helper per tools/remote-execution/grafana/README.md to publish Repositories." >&2
  else
    printf '%s\n' "${all_out}" >&2
    exit "${all_status}"
  fi
fi
# Tests override this so a host that already has the helper (headcrash) cannot
# change the skip/publish branch. Production leaves the variable unset.
prometheus_install="${NATIVELINK_PROMETHEUS_INSTALL:-/usr/local/libexec/nativelink-prometheus/install.py}"
if [[ -x "${prometheus_install}" ]]; then
  python3 "${here}/../prometheus/validate.py" --print |
    sudo -n "${prometheus_install}"
else
  echo "Prometheus helper ${prometheus_install} is not installed; skipping Prometheus publication. Dashboard publication continues. Install the helper per tools/remote-execution/prometheus/README.md before Prometheus config can be published." >&2
fi
