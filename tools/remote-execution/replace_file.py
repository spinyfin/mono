"""Replace a file via rename, including when the old binary is still running."""

import os
from pathlib import Path
import shutil
import tempfile


def replace_file(source, destination, mode):
    """Replace via rename, including when the old binary is still running."""
    destination = Path(destination)
    fd, temporary = tempfile.mkstemp(prefix=".install-", dir=destination.parent)
    try:
        with os.fdopen(fd, "wb") as output, Path(source).open("rb") as contents:
            shutil.copyfileobj(contents, output)
            os.fchmod(output.fileno(), mode)
        os.replace(temporary, destination)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)
