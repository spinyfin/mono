import os
from pathlib import Path
import signal
import subprocess
import sys
import time

harness = str(Path(sys.argv[1]).resolve())
root = Path(os.environ['TEST_TMPDIR'])
for mode in ('background', 'quit', 'startup-swap', 'capture', 'quit-background',
             'bounded', 'breakpad-before', 'breakpad-after', 'preserve', 'delayed-init',
             'backend-absent'):
    directory = root / mode
    directory.mkdir()
    env = dict(os.environ, HOME=str(directory), XDG_STATE_HOME=str(directory),
               XDG_CACHE_HOME=str(directory))
    start = time.monotonic()
    result = subprocess.run([harness, mode, str(directory)], env=env,
                            capture_output=True, text=True, timeout=12)
    elapsed = time.monotonic() - start
    expected = {'background': 23, 'quit-background': 23,
                'bounded': -signal.SIGALRM, 'breakpad-before': 1}.get(mode, 0)
    assert result.returncode == expected, (mode, result.returncode, result.stdout, result.stderr)
    records = list(directory.glob('exit-*.txt'))
    if mode in ('background', 'quit-background', 'bounded', 'breakpad-before'):
        assert len(records) == 1, (mode, records)
        record = records[0].read_text()
        for field in ('time_unix=', 'pid=', 'thread=', 'version=exit-test-version', 'main_thread=0'):
            assert field in record, (mode, record)
        if mode == 'breakpad-before':
            assert 'WaitForMessage' in record, record
        else:
            assert 'background_exit_caller' in record, record
        if mode == 'bounded':
            assert 1 <= elapsed < 8, elapsed
    else:
        assert not records, (mode, records)
    print(f'{mode}: status={result.returncode}, records={len(records)}, elapsed={elapsed:.2f}s')
