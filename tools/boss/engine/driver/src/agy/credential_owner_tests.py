"""Hermetic credential ownership tests, invoked by the Bazel driver test."""

import base64
from concurrent.futures import ThreadPoolExecutor
import datetime
import importlib.util
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

HELPER = Path(sys.argv.pop(1))
spec = importlib.util.spec_from_file_location("credential_owner", HELPER)
owner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(owner)
RAW = b'{"Token":{"access_token":"synthetic-access","refresh_token":"synthetic-refresh"}}'

# Runs the actual owner protocol with only the OS keychain read substituted.
SEED_SETUP = """
import runpy, sys
from pathlib import Path
namespace = runpy.run_path(sys.argv[1])
seed = namespace['seed']
seed.__globals__['read_keychain'] = lambda source: namespace['validate_token'](namespace['decode_keyring'](source.read_bytes()))
"""
SEED = SEED_SETUP + """
seed(*(Path(arg) for arg in sys.argv[2:]))
"""

CLI = r'''#!/usr/bin/env python3
import json, os, pathlib, sys, time
home = pathlib.Path(os.environ['HOME'])
token = home / '.gemini/antigravity-cli/antigravity-oauth-token'
shared = home / 'Library/Keychains/login.keychain-db'
if os.environ.get('AGY_CLI_FORCE_FILE_TOKEN_STORAGE') == '1':
    # All workers wait at the same expiry boundary. Both successful saves
    # and destructive vendor failure cleanup must touch only private files.
    barrier = pathlib.Path(sys.argv[1])
    (barrier / home.name).touch()
    while len(list(barrier.iterdir())) < 16:
        time.sleep(.005)
    stored = json.loads(token.read_bytes())
    stored['Token']['access_token'] = home.name
    token.unlink()
    token.write_text(json.dumps(stored))
else:
    # Model a destructive keychain save race: a second writer removes the
    # shared item. The owner lock must prevent reaching that branch.
    target = shared.resolve()
    active = target.with_suffix('.active')
    try:
        fd = os.open(active, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    except FileExistsError:
        target.unlink(missing_ok=True)
        sys.exit(45)
    try:
        time.sleep(.01)
        stored = json.loads(target.read_bytes())
        stored['generation'] = stored.get('generation', 0) + 1
        target.write_text(json.dumps(stored))
    finally:
        os.close(fd)
        active.unlink()
'''


class CredentialOwnerTests(unittest.TestCase):
    def test_concurrent_owners_and_worker_refreshes_preserve_shared_item(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            binary = root / 'agy'
            binary.write_text(CLI)
            binary.chmod(0o700)
            homes = [root / f'worker-{index}' for index in range(16)]

            def seed(home):
                subprocess.run([sys.executable, '-c', SEED, str(HELPER), str(binary),
                                str(root / 'owner'), str(source), str(home)], check=True,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)

            with ThreadPoolExecutor(max_workers=16) as pool:
                list(pool.map(seed, homes))
            shared = source.read_bytes()
            self.assertEqual(json.loads(shared)['generation'], 16)
            for home in homes:
                token = home / owner.TOKEN
                self.assertEqual(token.stat().st_mode & 0o777, 0o600)
                self.assertEqual(token.stat().st_nlink, 1)
                self.assertNotEqual(token.stat().st_ino, source.stat().st_ino)
                # Keep the ordinary host-tool bridge available, as production does.
                bridge = home / owner.KEYCHAIN
                bridge.parent.mkdir(parents=True)
                bridge.symlink_to(source)
            barrier = root / 'barrier'
            barrier.mkdir()

            def refresh(home):
                subprocess.run([str(binary), str(barrier)], check=True,
                               env=dict(os.environ, HOME=str(home), **{owner.FILE_MODE: '1'}))

            with ThreadPoolExecutor(max_workers=16) as pool:
                list(pool.map(refresh, homes))
            self.assertEqual(source.read_bytes(), shared)
            for home in homes:
                private = (home / owner.TOKEN).read_bytes()
                self.assertEqual(json.loads(private)['Token']['access_token'], home.name)
                seed(home)
                self.assertEqual((home / owner.TOKEN).read_bytes(), private)
            self.assertEqual(source.read_bytes(), shared)

    def test_keyring_encodings_and_invalid_tokens(self):
        for encoded in [RAW, b'go-keyring-encoded:' + RAW.hex().encode(),
                        b'go-keyring-base64:' + base64.b64encode(RAW)]:
            self.assertEqual(owner.validate_token(owner.decode_keyring(encoded)), RAW)
        for invalid in [b'{}', b'[]', b'{"Token":null}', b'not json']:
            with self.assertRaises((ValueError, AttributeError)):
                owner.validate_token(invalid)

    def test_refuses_symlinks_and_hardlinks_without_changing_target(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'source'
            source.write_bytes(RAW)
            for name, link in [('symlink', os.symlink), ('hardlink', os.link)]:
                destination = root / name
                link(source, destination)
                with self.assertRaises(owner.OwnerError) as raised:
                    owner.atomic_seed(destination, b'overwrite')
                self.assertEqual(raised.exception.code, owner.ALIASED)
                self.assertEqual(source.read_bytes(), RAW)
                destination.unlink()
            (root / 'alias').symlink_to(root, target_is_directory=True)
            with self.assertRaises(owner.OwnerError) as raised:
                owner.atomic_seed(root / 'alias' / 'new-token', RAW)
            self.assertEqual(raised.exception.code, owner.ALIASED)

    def test_failed_owner_does_not_publish_a_seed(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            binary = root / 'agy'
            binary.write_text('#!/bin/sh\nexit 45\n')
            binary.chmod(0o700)
            with patch.object(owner, 'read_keychain', side_effect=lambda source: owner.validate_token(source.read_bytes())):
                with self.assertRaises(owner.OwnerError) as raised:
                    owner.seed(binary, root / 'owner', source, root / 'worker')
            self.assertEqual(raised.exception.code, owner.VENDOR)
            self.assertFalse((root / 'worker' / owner.TOKEN).exists())
            self.assertEqual(source.read_bytes(), RAW)

    def test_owner_fallback_is_copied_and_never_shared(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(b'absent item')
            fallback = root / 'owner' / 'home' / owner.TOKEN
            fallback.parent.mkdir(parents=True)
            fallback.write_bytes(RAW)
            binary = root / 'agy'
            binary.write_text('#!/bin/sh\nexit 0\n')
            binary.chmod(0o700)
            with patch.object(owner, 'read_keychain',
                              side_effect=subprocess.CalledProcessError(1, 'security')):
                owner.seed(binary, root / 'owner', source, root / 'worker')
            private = root / 'worker' / owner.TOKEN
            self.assertEqual(private.read_bytes(), RAW)
            self.assertNotEqual(private.stat().st_ino, fallback.stat().st_ino)
            private.unlink()
            self.assertEqual(fallback.read_bytes(), RAW)
            self.assertEqual(source.read_bytes(), b'absent item')

    def test_accessor_is_read_only_and_errors_do_not_echo_credentials(self):
        result = subprocess.CompletedProcess([], 0, b'go-keyring-encoded:' + RAW.hex().encode())
        with patch.object(owner.subprocess, 'run', return_value=result) as run:
            self.assertEqual(owner.read_keychain(Path('/host/login.keychain-db')), RAW)
            self.assertEqual(run.call_args.args[0], [
                '/usr/bin/security', 'find-generic-password', '-s', 'gemini',
                '-a', 'antigravity', '-w', '/host/login.keychain-db',
            ])
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            token = root / 'worker' / owner.TOKEN
            token.parent.mkdir(parents=True)
            token.write_text('malformed secret sentinel')
            result = subprocess.run([sys.executable, '-I', str(HELPER), '/unused/agy',
                                     str(source), str(root / 'worker')], capture_output=True)
            self.assertEqual(result.returncode, owner.VALIDATE)
            self.assertEqual(result.stdout, b'')
            self.assertEqual(result.stderr, b'')

    def test_timeout_kills_keychain_writing_descendant(self):
        grandchild = r'''#!/usr/bin/env python3
import os, pathlib, time
marker = pathlib.Path(os.environ["GRANDCHILD_MARKER"])
pid_marker = pathlib.Path(os.environ["GRANDCHILD_PID"])
target = pathlib.Path(os.environ["HOME"]) / "Library/Keychains/login.keychain-db"
os.closerange(3, 256)
child = os.fork()
if child == 0:
    pid_marker.write_text(str(os.getpid()))
    time.sleep(1.0)
    target.resolve().write_bytes(b"grandchild-overwrite")
    marker.write_text("wrote")
    os._exit(0)
time.sleep(30)
'''

        def pid_alive(pid):
            try:
                os.kill(pid, 0)
            except OSError:
                return False
            return True

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            marker = root / 'grandchild-wrote'
            pid_marker = root / 'grandchild.pid'
            binary = root / 'agy'
            binary.write_text(grandchild)
            binary.chmod(0o700)
            os.environ['GRANDCHILD_MARKER'] = str(marker)
            os.environ['GRANDCHILD_PID'] = str(pid_marker)
            real_wait = owner.wait_supervised_vendor

            def wait_after_fork(pid, writer):
                wait_deadline = time.monotonic() + 5
                while not pid_marker.exists() and time.monotonic() < wait_deadline:
                    time.sleep(0.01)
                self.assertTrue(pid_marker.exists(), 'descendant did not fork before timeout')
                return real_wait(pid, writer)

            try:
                with patch.object(owner, 'VENDOR_TIMEOUT_S', 0.05), patch.object(
                    owner, 'wait_supervised_vendor', side_effect=wait_after_fork
                ), patch.object(
                    owner, 'read_keychain', side_effect=lambda source: owner.validate_token(source.read_bytes())
                ):
                    with self.assertRaises(owner.OwnerError) as raised:
                        owner.seed(binary, root / 'owner', source, root / 'worker')
                self.assertEqual(raised.exception.code, owner.VENDOR)
                self.assertTrue(pid_marker.exists())
                child_pid = int(pid_marker.read_text())
                dead_deadline = time.monotonic() + 2
                while time.monotonic() < dead_deadline and pid_alive(child_pid):
                    time.sleep(0.02)
                self.assertFalse(pid_alive(child_pid))
                self.assertFalse((root / 'worker' / owner.TOKEN).exists())
                binary.write_text('#!/bin/sh\nexit 0\n')
                binary.chmod(0o700)
                with patch.object(owner, 'read_keychain',
                                  side_effect=lambda source: owner.validate_token(source.read_bytes())):
                    owner.seed(binary, root / 'owner', source, root / 'worker-two')
                self.assertFalse(marker.exists())
                self.assertEqual(source.read_bytes(), RAW)
                self.assertNotEqual((root / 'worker-two' / owner.TOKEN).read_bytes(), b'grandchild-overwrite')
            finally:
                os.environ.pop('GRANDCHILD_MARKER', None)
                os.environ.pop('GRANDCHILD_PID', None)

    def test_keychain_wins_over_stale_fallback(self):
        stale = b'{"Token":{"access_token":"stale","refresh_token":"token-a"}}'
        fresh = b'{"Token":{"access_token":"fresh","refresh_token":"token-b"}}'
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(fresh)
            fallback = root / 'owner' / 'home' / owner.TOKEN
            fallback.parent.mkdir(parents=True)
            fallback.write_bytes(stale)
            binary = root / 'agy'
            binary.write_text('#!/bin/sh\necho vendor-ran > "$HOME/vendor-ran"\nexit 0\n')
            binary.chmod(0o700)
            with patch.object(owner, 'read_keychain',
                              side_effect=lambda source: owner.validate_token(source.read_bytes())):
                owner.seed(binary, root / 'owner', source, root / 'worker')
            self.assertEqual((root / 'worker' / owner.TOKEN).read_bytes(), fresh)
            self.assertFalse(fallback.exists())

    def test_skips_vendor_when_expiry_is_far(self):
        expiry = (datetime.datetime.now(datetime.timezone.utc)
                  + datetime.timedelta(hours=2)).strftime('%Y-%m-%dT%H:%M:%SZ')
        far = json.dumps({"Token": {"access_token": "a", "refresh_token": "b", "expiry": expiry}}).encode()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(far)
            binary = root / 'agy'
            binary.write_text('#!/bin/sh\necho ran > "$HOME/vendor-ran"\nexit 0\n')
            binary.chmod(0o700)
            with patch.object(owner, 'read_keychain',
                              side_effect=lambda source: owner.validate_token(source.read_bytes())):
                owner.seed(binary, root / 'owner', source, root / 'worker')
            self.assertEqual((root / 'worker' / owner.TOKEN).read_bytes(), far)
            self.assertFalse((root / 'owner' / 'home' / 'vendor-ran').exists())

    def test_runs_vendor_when_expiry_is_near(self):
        expiry = (datetime.datetime.now(datetime.timezone.utc)
                  + datetime.timedelta(minutes=1)).strftime('%Y-%m-%dT%H:%M:%SZ')
        near = json.dumps({"Token": {"access_token": "a", "refresh_token": "b", "expiry": expiry}}).encode()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(near)
            binary = root / 'agy'
            binary.write_text('#!/bin/sh\necho ran > "$HOME/vendor-ran"\nexit 0\n')
            binary.chmod(0o700)
            with patch.object(owner, 'read_keychain',
                              side_effect=lambda source: owner.validate_token(source.read_bytes())):
                owner.seed(binary, root / 'owner', source, root / 'worker')
            self.assertTrue((root / 'owner' / 'home' / 'vendor-ran').exists())
            self.assertEqual((root / 'worker' / owner.TOKEN).read_bytes(), near)

    def test_exit_codes_name_stages_without_secrets(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            binary = root / 'agy'
            binary.write_text('#!/bin/sh\nexit 45\n')
            binary.chmod(0o700)
            token = root / 'existing' / owner.TOKEN
            token.parent.mkdir(parents=True)
            token.write_text('malformed secret sentinel')
            result = subprocess.run([sys.executable, '-I', str(HELPER), str(binary),
                                     str(source), str(root / 'existing')], capture_output=True)
            self.assertEqual(result.returncode, owner.VALIDATE)
            self.assertEqual(result.stdout, b'')
            self.assertEqual(result.stderr, b'')
            self.assertNotIn(b'secret sentinel', result.stdout + result.stderr)
            aliased = root / 'aliased'
            dest = aliased / owner.TOKEN
            dest.parent.mkdir(parents=True)
            dest.symlink_to(source)
            result = subprocess.run([sys.executable, '-I', str(HELPER), str(binary),
                                     str(source), str(aliased)], capture_output=True)
            self.assertEqual(result.returncode, owner.ALIASED)
            self.assertEqual(result.stdout, b'')
            self.assertEqual(result.stderr, b'')

    def test_parses_go_shaped_expiry_and_skips_vendor(self):
        far = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(hours=2)
        stamp = far.strftime('%Y-%m-%dT%H:%M:%S')
        for expiry in [stamp + '.123456789+00:00', stamp + '.1Z', stamp + '.123456789+0000']:
            raw = json.dumps({"Token": {"access_token": "a", "refresh_token": "b", "expiry": expiry}}).encode()
            self.assertFalse(owner.needs_refresh(raw), expiry)
        zero = json.dumps({"Token": {"access_token": "a", "refresh_token": "b",
                                     "expiry": "0001-01-01T00:00:00Z"}}).encode()
        self.assertTrue(owner.needs_refresh(zero))
        far_raw = json.dumps({"Token": {"access_token": "a", "refresh_token": "b",
                                        "expiry": stamp + '.123456789+00:00'}}).encode()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(far_raw)
            binary = root / 'agy'
            binary.write_text('#!/bin/sh\necho ran > "$HOME/vendor-ran"\nexit 0\n')
            binary.chmod(0o700)
            with patch.object(owner, 'read_keychain',
                              side_effect=lambda source: owner.validate_token(source.read_bytes())):
                owner.seed(binary, root / 'owner', source, root / 'worker')
            self.assertEqual((root / 'worker' / owner.TOKEN).read_bytes(), far_raw)
            self.assertFalse((root / 'owner' / 'home' / 'vendor-ran').exists())

    def test_missing_host_item_and_failed_vendor_is_keychain_item(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(b'absent item')
            binary = root / 'agy'
            binary.write_text('#!/bin/sh\nexit 45\n')
            binary.chmod(0o700)
            with patch.object(owner, 'read_keychain',
                              side_effect=subprocess.CalledProcessError(1, 'security')):
                with self.assertRaises(owner.OwnerError) as raised:
                    owner.seed(binary, root / 'owner', source, root / 'worker')
            self.assertEqual(raised.exception.code, owner.KEYCHAIN_ITEM)
            self.assertFalse((root / 'worker' / owner.TOKEN).exists())
            with patch.object(os, 'replace', side_effect=OSError('denied')):
                with self.assertRaises(owner.OwnerError) as raised:
                    owner.atomic_seed(root / 'worker' / owner.TOKEN, RAW)
            self.assertEqual(raised.exception.code, owner.OWNER_DIR)

    def test_queued_owner_waits_out_a_slow_vendor(self):
        slow = r'''#!/usr/bin/env python3
import json, os, pathlib, socket
shared = pathlib.Path(os.environ["HOME"]) / "Library/Keychains/login.keychain-db"
marker = pathlib.Path(os.environ["SLOW_MARKER"])
try:
    fd = os.open(str(marker), os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    os.close(fd)
    with socket.socket(socket.AF_UNIX) as ready:
        ready.connect(os.environ["OWNER_BARRIER"])
        ready.sendall(b'H')
        assert ready.recv(1) == b'!'
except FileExistsError:
    pass
target = shared.resolve()
stored = json.loads(target.read_bytes())
stored["generation"] = stored.get("generation", 0) + 1
target.write_text(json.dumps(stored))
'''
        # Advance only the queued owner's lock clock. The queued owner must
        # tolerate a wait longer than 20s (22 simulated seconds, within
        # LOCK_WAIT_S) without the test sleeping that long.
        queued_seed = SEED_SETUP + """
import socket, types
scope = seed.__globals__
real_time = scope['time']
real_lock = scope['lock_exclusive']
ticks = iter([0.0])
def waiting(_delay):
    with socket.socket(socket.AF_UNIX) as ready:
        ready.connect(sys.argv[-1])
        ready.sendall(b'W')
        assert ready.recv(1) == b'!'
def lock(handle):
    scope['time'] = types.SimpleNamespace(
        monotonic=lambda: next(ticks, 22.0), sleep=waiting)
    try:
        real_lock(handle)
    finally:
        scope['time'] = real_time
scope['lock_exclusive'] = lock
seed(*(Path(arg) for arg in sys.argv[2:-1]))
"""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            binary = root / 'agy'
            binary.write_text(slow)
            binary.chmod(0o700)
            marker = root / 'slow-first'
            os.environ['SLOW_MARKER'] = str(marker)
            barrier = root / 'barrier.sock'
            os.environ['OWNER_BARRIER'] = str(barrier)

            def seed(home, queued=False):
                subprocess.run([sys.executable, '-c', queued_seed if queued else SEED,
                                str(HELPER), str(binary), str(root / 'owner'), str(source), str(home)]
                               + ([str(barrier)] if queued else []), check=True,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)

            try:
                with socket.socket(socket.AF_UNIX) as server, ThreadPoolExecutor(max_workers=2) as pool:
                    server.bind(str(barrier))
                    server.listen()
                    server.settimeout(5)
                    first = pool.submit(seed, root / 'worker-one')
                    holding, _ = server.accept()
                    with holding:
                        holding.settimeout(5)
                        self.assertEqual(holding.recv(1), b'H')
                        second = pool.submit(seed, root / 'worker-two', True)
                        try:
                            waiting, _ = server.accept()
                        finally:
                            holding.sendall(b'!')
                        with waiting:
                            waiting.settimeout(5)
                            self.assertEqual(waiting.recv(1), b'W')
                            first.result()
                            waiting.sendall(b'!')
                        second.result()
            finally:
                os.environ.pop('SLOW_MARKER', None)
                os.environ.pop('OWNER_BARRIER', None)
            self.assertEqual(json.loads(source.read_bytes())['generation'], 2)
            for name in ('worker-one', 'worker-two'):
                self.assertTrue((root / name / owner.TOKEN).exists())

    def test_sigkill_helper_reaps_vendor_and_releases_lock(self):
        grandchild = r'''#!/usr/bin/env python3
import os, pathlib, time
marker = pathlib.Path(os.environ["VENDOR_PID"])
child_marker = pathlib.Path(os.environ["VENDOR_CHILD"])
late = pathlib.Path(os.environ["LATE_WRITE"])
target = pathlib.Path(os.environ["HOME"]) / "Library/Keychains/login.keychain-db"
marker.write_text(str(os.getpid()))
child = os.fork()
if child == 0:
    time.sleep(1.0)
    target.resolve().write_bytes(b"late-overwrite")
    late.write_text("wrote")
    os._exit(0)
child_marker.write_text(str(child))
time.sleep(30)
'''

        def pid_alive(pid):
            try:
                os.kill(pid, 0)
            except OSError:
                return False
            return True

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            binary = root / 'agy'
            binary.write_text(grandchild)
            binary.chmod(0o700)
            vendor_pid_path = root / 'vendor.pid'
            vendor_child_path = root / 'vendor.child'
            late = root / 'late-write'
            os.environ['VENDOR_PID'] = str(vendor_pid_path)
            os.environ['VENDOR_CHILD'] = str(vendor_child_path)
            os.environ['LATE_WRITE'] = str(late)
            try:
                proc = subprocess.Popen(
                    [sys.executable, '-c', SEED, str(HELPER), str(binary),
                     str(root / 'owner'), str(source), str(root / 'worker')],
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True,
                )
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    if vendor_pid_path.exists() and vendor_child_path.exists():
                        break
                    if proc.poll() is not None:
                        break
                    time.sleep(0.05)
                self.assertTrue(vendor_pid_path.exists(), proc.stderr.read() if proc.poll() is not None else b'')
                vendor_pid = int(vendor_pid_path.read_text())
                child_pid = int(vendor_child_path.read_text())
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait(timeout=5)
                proc.stdout.close()
                proc.stderr.close()
                deadline = time.monotonic() + 2
                while time.monotonic() < deadline and (pid_alive(vendor_pid) or pid_alive(child_pid)):
                    time.sleep(0.05)
                self.assertFalse(pid_alive(vendor_pid))
                self.assertFalse(pid_alive(child_pid))
                self.assertFalse(late.exists())
                self.assertEqual(source.read_bytes(), RAW)
                binary.write_text('#!/bin/sh\nexit 0\n')
                binary.chmod(0o700)
                with patch.object(owner, 'read_keychain',
                                  side_effect=lambda source: owner.validate_token(source.read_bytes())):
                    owner.seed(binary, root / 'owner', source, root / 'worker-two')
                self.assertTrue((root / 'worker-two' / owner.TOKEN).exists())
            finally:
                os.environ.pop('VENDOR_PID', None)
                os.environ.pop('VENDOR_CHILD', None)
                os.environ.pop('LATE_WRITE', None)

    def test_nonzero_vendor_exit_kills_descendant_and_releases_lock(self):
        crashing_vendor = r'''#!/usr/bin/env python3
import os, pathlib, time
child_marker = pathlib.Path(os.environ["VENDOR_CHILD"])
late = pathlib.Path(os.environ["LATE_WRITE"])
target = pathlib.Path(os.environ["HOME"]) / "Library/Keychains/login.keychain-db"
child = os.fork()
if child == 0:
    time.sleep(0.1)
    target.resolve().write_bytes(b"late-overwrite")
    late.write_text("wrote")
    os._exit(0)
child_marker.write_text(str(child))
os._exit(45)
'''

        def pid_alive(pid):
            try:
                os.kill(pid, 0)
            except OSError:
                return False
            return True

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            binary = root / 'agy'
            binary.write_text(crashing_vendor)
            binary.chmod(0o700)
            vendor_child_path = root / 'vendor.child'
            late = root / 'late-write'
            os.environ['VENDOR_CHILD'] = str(vendor_child_path)
            os.environ['LATE_WRITE'] = str(late)
            try:
                with patch.object(owner, 'read_keychain',
                                  side_effect=lambda source: owner.validate_token(source.read_bytes())):
                    with self.assertRaises(owner.OwnerError) as raised:
                        owner.seed(binary, root / 'owner', source, root / 'worker')
                self.assertEqual(raised.exception.code, owner.VENDOR)
                self.assertTrue(vendor_child_path.exists())
                child_pid = int(vendor_child_path.read_text())
                self.assertFalse(pid_alive(child_pid))
                binary.write_text('#!/bin/sh\nexit 0\n')
                binary.chmod(0o700)
                with patch.object(owner, 'read_keychain',
                                  side_effect=lambda source: owner.validate_token(source.read_bytes())):
                    owner.seed(binary, root / 'owner', source, root / 'worker-two')
                self.assertTrue((root / 'worker-two' / owner.TOKEN).exists())
                time.sleep(0.2)
                self.assertFalse(late.exists())
                self.assertEqual(source.read_bytes(), RAW)
            finally:
                os.environ.pop('VENDOR_CHILD', None)
                os.environ.pop('LATE_WRITE', None)

    def test_filesystem_and_lock_errors_map_to_stage_codes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            binary = root / 'agy'
            binary.write_text('#!/bin/sh\nexit 0\n')
            binary.chmod(0o700)
            fallback = root / 'owner' / 'home' / owner.TOKEN
            fallback.parent.mkdir(parents=True)
            fallback.write_bytes(RAW)
            with patch.object(owner, 'read_keychain',
                              side_effect=subprocess.CalledProcessError(1, 'security')), patch.object(
                Path, 'read_bytes', side_effect=OSError('unreadable fallback')
            ):
                with self.assertRaises(owner.OwnerError) as raised:
                    owner.publish(root / 'worker' / owner.TOKEN, source, fallback)
            self.assertEqual(raised.exception.code, owner.OWNER_DIR)
            existing = root / 'existing' / owner.TOKEN
            existing.parent.mkdir(parents=True)
            existing.write_bytes(RAW)
            with patch.object(Path, 'read_bytes', side_effect=OSError('unreadable token')):
                with self.assertRaises(owner.OwnerError) as raised:
                    owner.seed(binary, root / 'owner', source, root / 'existing')
            self.assertEqual(raised.exception.code, owner.OWNER_DIR)
            with patch.object(os, 'chmod', side_effect=OSError('chmod denied')):
                with self.assertRaises(owner.OwnerError) as raised:
                    owner.seed(binary, root / 'owner', source, root / 'existing')
            self.assertEqual(raised.exception.code, owner.OWNER_DIR)
            lock_file = root / 'refresh.lock'
            lock_file.write_text('')
            with open(lock_file, 'r+') as handle, patch.object(
                owner.fcntl, 'flock', side_effect=OSError('flock failed')
            ):
                with self.assertRaises(owner.OwnerError) as raised:
                    owner.lock_exclusive(handle)
            self.assertEqual(raised.exception.code, owner.LOCK)


if __name__ == '__main__':
    unittest.main()

