"""Hermetic credential ownership tests, invoked by the Bazel driver test."""

import base64
from concurrent.futures import ThreadPoolExecutor
import datetime
import importlib.util
import json
import os
from pathlib import Path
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
SEED = """
import runpy, sys
from pathlib import Path
namespace = runpy.run_path(sys.argv[1])
seed = namespace['seed']
seed.__globals__['read_keychain'] = lambda source: namespace['validate_token'](namespace['decode_keyring'](source.read_bytes()))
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
target = pathlib.Path(os.environ["HOME"]) / "Library/Keychains/login.keychain-db"
os.closerange(3, 256)
child = os.fork()
if child == 0:
    time.sleep(1.0)
    target.resolve().write_bytes(b"grandchild-overwrite")
    marker.write_text("wrote")
    os._exit(0)
time.sleep(30)
'''
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            marker = root / 'grandchild-wrote'
            binary = root / 'agy'
            binary.write_text(grandchild)
            binary.chmod(0o700)
            os.environ['GRANDCHILD_MARKER'] = str(marker)
            try:
                with patch.object(owner, 'VENDOR_TIMEOUT_S', 0.3), patch.object(
                    owner, 'read_keychain', side_effect=lambda source: owner.validate_token(source.read_bytes())
                ):
                    with self.assertRaises(owner.OwnerError) as raised:
                        owner.seed(binary, root / 'owner', source, root / 'worker')
                self.assertEqual(raised.exception.code, owner.VENDOR)
                self.assertFalse((root / 'worker' / owner.TOKEN).exists())
                binary.write_text('#!/bin/sh\nexit 0\n')
                binary.chmod(0o700)
                with patch.object(owner, 'read_keychain',
                                  side_effect=lambda source: owner.validate_token(source.read_bytes())):
                    owner.seed(binary, root / 'owner', source, root / 'worker-two')
                time.sleep(1.2)
                self.assertFalse(marker.exists())
                self.assertEqual(source.read_bytes(), RAW)
                self.assertNotEqual((root / 'worker-two' / owner.TOKEN).read_bytes(), b'grandchild-overwrite')
            finally:
                os.environ.pop('GRANDCHILD_MARKER', None)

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


if __name__ == '__main__':
    unittest.main()

