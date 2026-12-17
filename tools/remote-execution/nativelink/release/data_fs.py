"""Read and check the ext4 features of the filesystem holding the hub's stores.

NativeLink's filesystem store keeps every entry of a store in one flat
directory (for example cas-zstd-small-content-v1/d2). Without the ext4
`large_dir` feature a directory's hash-tree index stops at two levels, and once
it is full every new entry fails with ENOSPC although the disk has free space
and free inodes. On 2026-12-16 that happened to the small CAS directory on
headcrash at about 6.5 million entries and every CAS write that landed in it
failed until `large_dir` was enabled. A hub deploy therefore refuses a data
filesystem without it (hub.json `require_ext4_large_dir`).
"""

import subprocess


def _run(cmd):
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        raise RuntimeError(f"{' '.join(cmd)} failed (exit {proc.returncode}): {detail}")
    return proc.stdout


def parse_findmnt(text):
    """Return (source, fstype) from `findmnt --noheadings --output SOURCE,FSTYPE`."""
    fields = text.split()
    if len(fields) != 2:
        raise RuntimeError(f"Unexpected findmnt output: {text.strip()!r}")
    return fields[0], fields[1]


def parse_tune2fs_features(text):
    """Return the feature names from the `Filesystem features:` line of `tune2fs -l`."""
    for line in text.splitlines():
        if line.startswith("Filesystem features:"):
            return frozenset(line.split(":", 1)[1].split())
    raise RuntimeError("tune2fs -l output has no 'Filesystem features:' line")


def read(path, sudo=True):
    """Describe the filesystem holding path: its device, type and ext4 features.

    Only reads. `tune2fs -l` needs read access to the block device, hence sudo
    on the hub host.
    """
    source, fstype = parse_findmnt(_run(
        ["findmnt", "--noheadings", "--output", "SOURCE,FSTYPE", "--target", str(path)]
    ))
    features = None
    if fstype == "ext4":
        prefix = ["sudo", "-n"] if sudo else []
        features = parse_tune2fs_features(_run(prefix + ["tune2fs", "-l", source]))
    return {"path": str(path), "source": source, "fstype": fstype, "features": features}


def format_report(info):
    features = "large_dir" if "large_dir" in (info["features"] or ()) else "no large_dir"
    if info["fstype"] != "ext4":
        features = "not ext4"
    return (
        f"preflight hub data filesystem: {info['path']} on {info['source']} "
        f"({info['fstype']}, {features})"
    )


def check_large_dir(info):
    """Raise unless the data filesystem is ext4 with large_dir enabled."""
    if info["fstype"] != "ext4":
        raise RuntimeError(
            f"Hub data directory {info['path']} is on {info['source']} ({info['fstype']}), "
            "but hub.json require_ext4_large_dir expects ext4 with large_dir. Set "
            "require_ext4_large_dir to false in release/hub.json only after checking how "
            "this filesystem bounds the size of one directory."
        )
    if "large_dir" not in info["features"]:
        raise RuntimeError(
            f"Hub data filesystem {info['source']} (holding {info['path']}) does not have the "
            "ext4 large_dir feature. Without it a store directory's index fills at about "
            "two hash-tree levels and every CAS write into it fails with ENOSPC "
            "(kernel: 'index full, reach max htree level :2'). Enable it with "
            f"`sudo tune2fs -O large_dir {info['source']}` (safe on a mounted filesystem, "
            "kernel 4.13 or newer), then deploy again."
        )
