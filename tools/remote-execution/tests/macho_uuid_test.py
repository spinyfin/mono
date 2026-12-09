"""LC_UUID uniqueness checks for the signed NativeLink Mac worker."""

import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest

REPO = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
SOURCE = REPO / "tools/remote-execution/nativelink"
sys.path.insert(0, str(SOURCE / "release"))
import macho_uuid


MH_MAGIC_64 = 0xFEEDFACF
LC_UUID = 0x1B
CPU_TYPE_ARM64 = 0x0100000C


def write_macho64(path, uuid_bytes=None):
    ncmds = 1 if uuid_bytes is not None else 0
    sizeofcmds = 24 if uuid_bytes is not None else 0
    header = struct.pack("<IIIIIIII", MH_MAGIC_64, CPU_TYPE_ARM64, 0, 2,
                         ncmds, sizeofcmds, 0, 0)
    body = b""
    if uuid_bytes is not None:
        body = struct.pack("<II", LC_UUID, 24) + uuid_bytes
    Path(path).write_bytes(header + body)


class MachOUuidTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def test_read_and_require_uuid(self):
        raw = bytes(range(16))
        path = self.root / "with-uuid"
        write_macho64(path, raw)
        self.assertEqual(macho_uuid.read_uuids(path), [macho_uuid.format_uuid(raw)])
        self.assertEqual(macho_uuid.require_uuid(path), [macho_uuid.format_uuid(raw)])

    def test_architecture_filter_handles_fat_slices_and_endianness(self):
        path = self.root / "universal"
        for endian, magic in [(">", macho_uuid.FAT_MAGIC), ("<", macho_uuid.FAT_CIGAM)]:
            with self.subTest(endian=endian):
                slices = []
                for cpu, raw in [(CPU_TYPE_ARM64, b"\xaa" * 16), (0x01000007, b"\xbb" * 16)]:
                    slices.append(struct.pack(endian + "IIIIIIII", MH_MAGIC_64, cpu, 0, 2, 1, 24, 0, 0)
                                  + struct.pack(endian + "II", LC_UUID, 24) + raw)
                header = struct.pack(">I", magic) + struct.pack(endian + "I", 2)
                entries = b"".join(struct.pack(endian + "IIIII", cpu, 0, 48 + index * 56, 56, 0)
                                   for index, cpu in enumerate([CPU_TYPE_ARM64, 0x01000007]))
                path.write_bytes(header + entries + b"".join(slices))
                self.assertEqual(macho_uuid.read_uuids(path),
                                 [macho_uuid.format_uuid(b"\xaa" * 16),
                                  macho_uuid.format_uuid(b"\xbb" * 16)])
                self.assertEqual(macho_uuid.require_uuid(path, cputype=CPU_TYPE_ARM64),
                                 [macho_uuid.format_uuid(b"\xaa" * 16)])
                with self.assertRaisesRegex(RuntimeError, "no LC_UUID"):
                    macho_uuid.require_uuid(path, cputype=7)

    def test_missing_uuid_fails_loudly(self):
        path = self.root / "no-uuid"
        write_macho64(path, None)
        with self.assertRaisesRegex(RuntimeError, "has no LC_UUID"):
            macho_uuid.require_uuid(path)
        result = subprocess.run(
            [sys.executable, "-B", str(SOURCE / "release/macho_uuid.py"),
             "check", "--signed", str(path), "--unsigned", str(path)],
            capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("has no LC_UUID", result.stderr)
        self.assertIn("TN3179", result.stderr)

    def test_not_macho_fails_loudly(self):
        path = self.root / "text"
        path.write_text("not a macho")
        with self.assertRaisesRegex(RuntimeError, "has no LC_UUID"):
            macho_uuid.require_uuid(path)

    def test_check_rejects_shared_uuid(self):
        raw = b"\x11" * 16
        signed = self.root / "signed"
        unsigned = self.root / "unsigned"
        write_macho64(signed, raw)
        write_macho64(unsigned, raw)
        with self.assertRaisesRegex(RuntimeError, "matches an unsigned"):
            macho_uuid.require_distinct(signed, [unsigned])
        result = subprocess.run(
            [sys.executable, "-B", str(SOURCE / "release/macho_uuid.py"),
             "check", "--signed", str(signed), "--unsigned", str(unsigned)],
            capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("matches an unsigned", result.stderr)
        self.assertIn("TN3179", result.stderr)

    def test_check_accepts_distinct_uuids(self):
        signed = self.root / "signed"
        unsigned = self.root / "unsigned"
        write_macho64(signed, b"\x22" * 16)
        write_macho64(unsigned, b"\x33" * 16)
        found = macho_uuid.require_distinct(signed, [unsigned])
        self.assertEqual(found, [macho_uuid.format_uuid(b"\x22" * 16)])
        result = subprocess.run(
            [sys.executable, "-B", str(SOURCE / "release/macho_uuid.py"),
             "check", "--signed", str(signed), "--unsigned", str(unsigned)],
            capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("is distinct", result.stdout)

    def test_unsigned_non_macho_is_rejected(self):
        signed = self.root / "signed"
        unsigned = self.root / "unsigned-text"
        write_macho64(signed, b"\x44" * 16)
        unsigned.write_text("adhoc-placeholder")
        with self.assertRaisesRegex(RuntimeError, "has no LC_UUID"):
            macho_uuid.require_distinct(signed, [unsigned])

    def test_unsigned_missing_file_is_rejected(self):
        signed = self.root / "signed"
        write_macho64(signed, b"\x55" * 16)
        missing = self.root / "no-such-binary"
        with self.assertRaisesRegex(RuntimeError, "has no LC_UUID"):
            macho_uuid.require_distinct(signed, [missing])

    def test_unsigned_truncated_macho_is_rejected(self):
        signed = self.root / "signed"
        unsigned = self.root / "truncated"
        write_macho64(signed, b"\x66" * 16)
        unsigned.write_bytes(struct.pack("<I", MH_MAGIC_64))
        with self.assertRaisesRegex(RuntimeError, "has no LC_UUID"):
            macho_uuid.require_distinct(signed, [unsigned])

    def test_unsigned_macho_without_uuid_is_rejected(self):
        signed = self.root / "signed"
        unsigned = self.root / "no-uuid"
        write_macho64(signed, b"\x77" * 16)
        write_macho64(unsigned, None)
        with self.assertRaisesRegex(RuntimeError, "has no LC_UUID"):
            macho_uuid.require_distinct(signed, [unsigned])

    def test_build_worker_stamps_signed_variant_and_checks_uuid(self):
        script = (SOURCE / "build-worker.sh").read_text()
        self.assertIn("NATIVELINK_DEVELOPER_ID", script)
        self.assertIn("__DATA,__nlsign", script)
        self.assertIn("com.brianduff.nativelink", script)
        self.assertIn("macho_uuid.py", script)
        self.assertIn("--signed", script)
        self.assertIn("--unsigned", script)
        self.assertIn("nativelink.unsigned", script)
        self.assertNotRegex(script, r"sign-tool .*nativelink\.unsigned")
        self.assertIn("#[used]", script)
        self.assertIn('#[unsafe(link_section = "__DATA,__nlsign")]', script)
        self.assertNotIn("#[no_mangle]", script)
        self.assertNotIn('#[link_section = "__DATA,__nlsign"]', script)
        self.assertIn("nativelink.rs.pre-stamp", script)
        self.assertIn("leftover Developer ID stamp", script)
        self.assertIn('rm -f "$src/bazel-bin/nativelink"', script)
        self.assertNotIn('git -C "$src" checkout -- src/bin/nativelink.rs', script)

    def test_developer_id_stamp_compiles_with_edition_2024(self):
        script = (SOURCE / "build-worker.sh").read_text()
        marker = 'cat >> "$rs" << EOF\n'
        start = script.index(marker) + len(marker)
        end = script.index("\nEOF\n", start)
        rust_src = (
            script[start:end]
            .replace("${MACOS_SIGNING_IDENTIFIER}", "com.brianduff.nativelink")
            .replace("${team}", "ABCDE12345")
            .replace("\\\\n", "\\n")
        )
        self.assertIn("#[used]", rust_src)
        self.assertIn('#[unsafe(link_section = "__DATA,__nlsign")]', rust_src)
        rustc = self._host_tool("rustc") or shutil.which("rustc")
        if rustc is None:
            self.skipTest("rustc is not available")
        snippet = self.root / "stamp.rs"
        snippet.write_text(rust_src)
        obj = self.root / "stamp.o"
        result = subprocess.run(
            [rustc, "--edition", "2024", "--crate-type", "lib", "--emit=obj",
             "-o", str(obj), str(snippet)],
            capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        self.assertTrue(obj.is_file())

    def test_release_readme_documents_uuid_uniqueness(self):
        text = (SOURCE / "release/README.md").read_text()
        self.assertIn("TN3179", text)
        self.assertIn("LC_UUID", text)
        self.assertIn("com.brianduff.nativelink", text)
        self.assertIn("__nlsign", text)

    def _host_tool(self, name):
        candidate = Path("/usr/bin") / name
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
        return None

    def test_parser_matches_dwarfdump_on_darwin(self):
        if sys.platform != "darwin":
            self.skipTest("dwarfdump is Darwin-only")
        dwarfdump = self._host_tool("dwarfdump")
        if dwarfdump is None:
            self.skipTest("dwarfdump is not available in this sandbox")
        binary = Path("/usr/bin/true")
        if not binary.is_file():
            self.skipTest("/usr/bin/true is not readable in this sandbox")
        parsed = macho_uuid.require_uuid(binary)
        dump = subprocess.run([dwarfdump, "--uuid", str(binary)],
                              capture_output=True, text=True, check=True)
        for value in parsed:
            self.assertIn(value, dump.stdout)

    def test_clang_sectcreate_changes_uuid_on_darwin(self):
        if sys.platform != "darwin":
            self.skipTest("clang Mach-O link is Darwin-only")
        cc = self._host_tool("cc")
        dwarfdump = self._host_tool("dwarfdump")
        if cc is None:
            self.skipTest("cc is not available in this sandbox")
        identity = self.root / "identity.txt"
        identity.write_text("com.brianduff.nativelink\nABCDE12345\n")
        source = self.root / "hello.c"
        source.write_text("int main(void) { return 0; }\n")
        unsigned = self.root / "hello-unsigned"
        signed = self.root / "hello-signed"
        try:
            subprocess.run([cc, "-o", str(unsigned), str(source)],
                           check=True, capture_output=True, text=True)
            subprocess.run(
                [cc, "-o", str(signed), str(source),
                 "-Wl,-sectcreate,__DATA,__nlsign," + str(identity)],
                check=True, capture_output=True, text=True)
        except (OSError, subprocess.CalledProcessError) as error:
            self.skipTest(f"cc is not usable: {error}")
        unsigned_uuids = macho_uuid.read_uuids(unsigned)
        signed_uuids = macho_uuid.read_uuids(signed)
        self.assertTrue(unsigned_uuids)
        self.assertTrue(signed_uuids)
        self.assertNotEqual(unsigned_uuids, signed_uuids)
        macho_uuid.require_distinct(signed, [unsigned])
        if dwarfdump is not None:
            dump = subprocess.run(
                [dwarfdump, "--uuid", str(unsigned), str(signed)],
                capture_output=True, text=True, check=True)
            for value in unsigned_uuids + signed_uuids:
                self.assertIn(value, dump.stdout)
        result = subprocess.run(
            [sys.executable, "-B", str(SOURCE / "release/macho_uuid.py"),
             "check", "--signed", str(unsigned), "--unsigned", str(unsigned)],
            capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("matches an unsigned", result.stderr)


if __name__ == "__main__":
    unittest.main()
