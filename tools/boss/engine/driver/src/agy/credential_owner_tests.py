"""Hermetic credential ownership tests, invoked by the Bazel driver test."""

import base64
from concurrent.futures import ThreadPoolExecutor
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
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
                with self.assertRaises(ValueError):
                    owner.atomic_seed(destination, b'overwrite')
                self.assertEqual(source.read_bytes(), RAW)
                destination.unlink()
            (root / 'alias').symlink_to(root, target_is_directory=True)
            with self.assertRaises(ValueError):
                owner.atomic_seed(root / 'alias' / 'new-token', RAW)

    def test_failed_owner_does_not_publish_a_seed(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'keychain'
            source.write_bytes(RAW)
            binary = root / 'agy'
            binary.write_text('#!/bin/sh\nexit 45\n')
            binary.chmod(0o700)
            with self.assertRaises(subprocess.CalledProcessError):
                owner.seed(binary, root / 'owner', source, root / 'worker')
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
            with patch.object(owner, 'read_keychain', side_effect=AssertionError('must use fallback')):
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
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stdout, b'')
            self.assertEqual(result.stderr, b'')


unittest.main()
