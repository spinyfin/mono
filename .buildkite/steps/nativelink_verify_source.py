"""Serialize a host's fixed verification sources without locking releases."""

import fcntl
import os
from pathlib import Path
import shutil
import subprocess
import sys


def run(source, recipe, command):
    source.parent.mkdir(parents=True, exist_ok=True)
    # Kernel releases this lock after interruption; never unlink a lock file
    # while another process may hold or wait on its inode.
    with source.with_suffix('.lock').open('w') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        marker = source.with_suffix('.recipe')
        if not marker.exists() or marker.read_text() != recipe:
            # Only replace managed source trees. The stable paths keep Bazel's
            # output bases and action caches intact across patch revisions.
            # Nothing builds in the `-hub` tree now; it is listed so agents
            # that still hold one from an earlier recipe reclaim the space.
            for tree in (source, source.with_name(source.name + '-hub')):
                if tree.exists():
                    shutil.rmtree(tree)
            marker.write_text(recipe)
        # The build inherits the lock too, so killing this supervisor cannot
        # let the next job replace sources while the build is still running.
        return subprocess.call(command, pass_fds=(lock.fileno(),),
                               env={**os.environ, 'NATIVELINK_VERIFY_LOCKED': str(source)})


if __name__ == '__main__':
    sys.exit(run(Path(sys.argv[1]), sys.argv[2], sys.argv[3:]))
