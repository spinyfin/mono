#!/usr/bin/env bash
# Idempotently install and configure prometheus-node-exporter on Ubuntu.
#   --mode hub     Bind to 127.0.0.1:9100 (for headcrash where Prometheus runs)
#   --mode worker  Bind to the host's Tailscale IPv4 on port 9100 and report
#                  filesystems mounted under /mnt
set -euo pipefail

mode=""
while (($# > 0)); do
  case "$1" in
    --mode)
      mode="${2:-}"
      shift 2
      ;;
    *)
      echo "usage: setup-ubuntu.sh --mode <hub|worker>" >&2
      exit 1
      ;;
  esac
done

case "${mode}" in
  hub)
    listen_ip="127.0.0.1"
    ;;
  worker)
    listen_ip="$(tailscale ip -4 | head -n1)"
    if [[ -z "${listen_ip}" ]]; then
      echo "Tailscale IPv4 address not found; bring up Tailscale first" >&2
      exit 1
    fi
    ;;
  *)
    echo "usage: setup-ubuntu.sh --mode <hub|worker>" >&2
    exit 1
    ;;
esac

if ! dpkg -s prometheus-node-exporter >/dev/null 2>&1; then
  sudo apt-get update
  sudo apt-get install -y prometheus-node-exporter
fi

args="--web.listen-address=${listen_ip}:9100"
if [[ "${mode}" == "worker" ]]; then
  # Ubuntu's package also excludes /mnt, which hides worker data disks such as
  # /mnt/ephemeral. This is its exclusion list without "mnt".
  args+=' --collector.filesystem.mount-points-exclude=^/(dev|proc|run|sys|media|var/lib/docker/.+|var/lib/containers/storage/.+)($|/)'
fi
desired="ARGS=\"${args}\""
# Tests point this at a scratch directory; sudo strips it from real runs.
root="${NODE_EXPORTER_SETUP_ROOT:-}"
defaults_file="${root}/etc/default/prometheus-node-exporter"
changed=0
if [[ ! -f "${defaults_file}" ]] || [[ "$(cat "${defaults_file}")" != "${desired}" ]]; then
  printf '%s\n' "${desired}" | sudo tee "${defaults_file}" >/dev/null
  changed=1
fi

if [[ "${mode}" == "worker" ]]; then
  dropin_dir="${root}/etc/systemd/system/prometheus-node-exporter.service.d"
  dropin_file="${dropin_dir}/tailscale.conf"
  desired_dropin="[Unit]
After=tailscaled.service
Wants=tailscaled.service
StartLimitIntervalSec=0

[Service]
Restart=always
RestartSec=10"
  if [[ ! -f "${dropin_file}" ]] || [[ "$(cat "${dropin_file}")" != "${desired_dropin}" ]]; then
    sudo mkdir -p "${dropin_dir}"
    printf '%s\n' "${desired_dropin}" | sudo tee "${dropin_file}" >/dev/null
    sudo systemctl daemon-reload
    changed=1
  fi
fi

if ! systemctl is-active --quiet prometheus-node-exporter.service; then
  if ss -ltn 'sport = :9100' | awk 'NR > 1 { found = 1 } END { exit !found }'; then
    echo "Port 9100 is already in use by something other than prometheus-node-exporter.service." >&2
    echo "If a leftover user unit holds it, run:" >&2
    echo "  systemctl --user disable --now node-exporter.service" >&2
    echo "then re-run this script." >&2
    exit 1
  fi
fi

sudo systemctl enable --now prometheus-node-exporter.service
if ((changed == 1)); then
  sudo systemctl restart prometheus-node-exporter.service
fi
sudo systemctl is-active --quiet prometheus-node-exporter.service
echo "Configured prometheus-node-exporter bound to ${listen_ip}:9100"
