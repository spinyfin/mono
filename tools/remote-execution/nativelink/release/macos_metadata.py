"""Declare the standalone worker's privacy metadata as a Bazel link input."""

import argparse
import json
from pathlib import Path
import plistlib
import re
import shlex
import subprocess


def embed_build(build, plist):
    text = build.read_text()
    anchor = '    name = "nativelink",\n'
    if text.count(anchor) != 1:
        raise ValueError("Cannot identify the NativeLink binary target")
    # Keep the complete plist in the generated action's command: it is part
    # of the action key, without undeclared paths into the parent checkout.
    command = "printf '%s' " + shlex.quote(plist.read_text()) + ' > "$@"'
    rule = ('\ngenrule(\n    name = "nativelink_info_plist",\n'
            '    outs = ["nativelink-info.plist"],\n'
            f'    cmd = {json.dumps(command)},\n)\n')
    attributes = ('    additional_linker_inputs = [":nativelink_info_plist"],\n'
                  '    rustc_flags = ["-Clink-arg=-Wl,-sectcreate,__TEXT,__info_plist,'
                  '$(location :nativelink_info_plist)"],\n')
    build.write_text(text.replace(anchor, anchor + attributes) + rule)


def verify(binary):
    result = subprocess.run(["/usr/bin/xcrun", "otool", "-v", "-s", "__TEXT", "__info_plist", str(binary)],
                            check=True, text=True, capture_output=True)
    data = re.search(r"<\?xml\b.*?</plist>", result.stdout, re.DOTALL)
    if not data:
        raise RuntimeError("Signed worker has no embedded __TEXT,__info_plist; rebuild the release")
    value = plistlib.loads(data[0].encode())
    if (value.get("CFBundleIdentifier") != "com.brianduff.nativelink"
            or value.get("CFBundleName") != "nativelink"
            or not value.get("NSLocalNetworkUsageDescription")):
        raise RuntimeError("Embedded worker identity or Local Network usage description is missing")
    uuid = subprocess.run(["/usr/bin/xcrun", "dwarfdump", "--uuid", str(binary)], check=True,
                          text=True, capture_output=True).stdout
    if not re.search(r"UUID: (?!0{8}-0{4}-0{4}-0{4}-0{12})[0-9A-Fa-f-]{36} \(arm64\)", uuid):
        raise RuntimeError("Worker has no nonzero arm64 LC_UUID for Local Network identity")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("embed-build", "verify"))
    parser.add_argument("path", type=Path)
    parser.add_argument("--plist", type=Path)
    args = parser.parse_args()
    if args.command == "embed-build":
        if not args.plist:
            parser.error("--plist is required for embed-build")
        embed_build(args.path, args.plist)
    else:
        verify(args.path)
