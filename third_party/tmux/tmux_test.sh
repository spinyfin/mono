#!/bin/bash
set -euo pipefail

tmux_bin="$1"
if [[ ! -x "${tmux_bin}" ]]; then
  printf 'FAIL: expected executable tmux at %s\n' "${tmux_bin}" >&2
  exit 1
fi

# Verify no ambient tmux exists on the hermetic test PATH.
if command -v tmux >/dev/null 2>&1; then
  printf 'FAIL: unexpected ambient tmux on PATH: %s\n' "$(command -v tmux)" >&2
  exit 1
fi

version_out="$("${tmux_bin}" -V)"
if [[ "${version_out}" != "tmux 3.8" ]]; then
  printf 'FAIL: expected tmux 3.8, got %s\n' "${version_out}" >&2
  exit 1
fi

# Every Mach-O dylib load command must resolve to macOS system libraries (/usr/lib/ or /System/),
# never Homebrew or non-system dylibs. Parse Mach-O directly with -c (no bash heredoc /var/tmp file).
python3 -c '
import struct, sys

path = sys.argv[1]
data = open(path, "rb").read()
magic, = struct.unpack_from("<I", data, 0)
if magic != 0xFEEDFACF:
    sys.exit(f"FAIL: expected 64-bit Mach-O binary at {path}, got magic {magic:#x}")
_, _, _, ncmds, _, _, _ = struct.unpack_from("<7I", data, 4)
offset = 32
dylib_cmds = {0xC, 0x18, 0x1F, 0x20, 0x8000001F, 0x80000023}
deps = []
for _ in range(ncmds):
    cmd, cmdsize = struct.unpack_from("<2I", data, offset)
    if cmd in dylib_cmds:
        str_off, = struct.unpack_from("<I", data, offset + 8)
        end = data.index(b"\x00", offset + str_off, offset + cmdsize)
        deps.append(data[offset + str_off : end].decode("utf-8"))
    offset += cmdsize

if "/usr/lib/libSystem.B.dylib" not in deps:
    sys.exit(f"FAIL: missing /usr/lib/libSystem.B.dylib in {deps}")
bad = [d for d in deps if not (d.startswith("/usr/lib/") or d.startswith("/System/"))]
if bad:
    sys.exit(f"FAIL: {path} links non-system libraries: {bad}")
' "${tmux_bin}"

# Exercise real private-socket tmux session creation, terminfo lookup, pane execution, and teardown.
sock="${TEST_TMPDIR}/tmux.sock"
marker="${TEST_TMPDIR}/pane-ran"
cleanup() {
  "${tmux_bin}" -S "${sock}" kill-server >/dev/null 2>&1 || true
}
trap cleanup EXIT

SHELL=/bin/sh "${tmux_bin}" -S "${sock}" -f /dev/null new-session -d -s verify "/bin/sh -c 'printf ready > \"${marker}\"'"
for _ in {1..100}; do
  if [[ -s "${marker}" ]]; then
    break
  fi
  sleep 0.05
done

if [[ ! -s "${marker}" || "$(cat "${marker}")" != "ready" ]]; then
  printf 'FAIL: detached tmux session did not execute command\n' >&2
  exit 1
fi
