"""Read Mach-O LC_UUID values and fail a signed release that shares one."""

import argparse
from pathlib import Path
import struct
import sys


MH_MAGIC = 0xFEEDFACE
MH_MAGIC_64 = 0xFEEDFACF
FAT_MAGIC = 0xCAFEBABE
FAT_CIGAM = 0xBEBAFECA
FAT_MAGIC_64 = 0xCAFEBABF
FAT_CIGAM_64 = 0xBFBAFECA
LC_UUID = 0x1B
UUID_COMMAND_SIZE = 24


def format_uuid(raw):
    hex_value = raw.hex().upper()
    return f"{hex_value[0:8]}-{hex_value[8:12]}-{hex_value[12:16]}-{hex_value[16:20]}-{hex_value[20:32]}"


def _thin_layout(magic_bytes):
    magic_le = struct.unpack_from("<I", magic_bytes)[0]
    magic_be = struct.unpack_from(">I", magic_bytes)[0]
    if magic_le in (MH_MAGIC, MH_MAGIC_64):
        return "<", magic_le == MH_MAGIC_64
    if magic_be in (MH_MAGIC, MH_MAGIC_64):
        return ">", magic_be == MH_MAGIC_64
    return None


def _uuid_commands(blob, offset, size):
    if size < 4 or offset < 0 or offset + size > len(blob):
        raise ValueError("truncated Mach-O")
    layout = _thin_layout(blob[offset:offset + 4])
    if layout is None:
        raise ValueError("not a Mach-O")
    endian, is_64 = layout
    header_size = 32 if is_64 else 28
    if size < header_size:
        raise ValueError("truncated Mach-O header")
    header = struct.unpack(endian + ("IIIIIIII" if is_64 else "IIIIIII"),
                           blob[offset:offset + header_size])
    ncmds = header[4]
    sizeofcmds = header[5]
    cursor = offset + header_size
    end = cursor + sizeofcmds
    if end > offset + size or end > len(blob):
        raise ValueError("truncated Mach-O load commands")
    found = []
    for _ in range(ncmds):
        if cursor + 8 > end:
            raise ValueError("truncated load command")
        cmd, cmdsize = struct.unpack(endian + "II", blob[cursor:cursor + 8])
        if cmdsize < 8 or cursor + cmdsize > end:
            raise ValueError("invalid load command size")
        if cmd == LC_UUID:
            if cmdsize < UUID_COMMAND_SIZE:
                raise ValueError("truncated LC_UUID")
            found.append(format_uuid(blob[cursor + 8:cursor + 24]))
        cursor += cmdsize
    return found


def _fat_offsets(blob, magic):
    big = magic in (FAT_MAGIC, FAT_MAGIC_64)
    endian = ">" if big else "<"
    if len(blob) < 8:
        raise ValueError("truncated fat Mach-O")
    nfat = struct.unpack(endian + "I", blob[4:8])[0]
    wide = magic in (FAT_MAGIC_64, FAT_CIGAM_64)
    entry_size = 32 if wide else 20
    cursor = 8
    slices = []
    for _ in range(nfat):
        if cursor + entry_size > len(blob):
            raise ValueError("truncated fat architecture list")
        if wide:
            _cputype, _subtype, offset, size, _align, _reserved = struct.unpack(
                endian + "IIQQII", blob[cursor:cursor + 32])
        else:
            _cputype, _subtype, offset, size, _align = struct.unpack(
                endian + "IIIII", blob[cursor:cursor + 20])
        slices.append((offset, size))
        cursor += entry_size
    return slices


def read_uuids(path):
    path = Path(path)
    if not path.is_file() or path.is_symlink():
        raise ValueError(f"expected a regular file: {path}")
    blob = path.read_bytes()
    if len(blob) < 4:
        raise ValueError(f"not a Mach-O: {path}")
    magic = struct.unpack(">I", blob[:4])[0]
    if magic in (FAT_MAGIC, FAT_CIGAM, FAT_MAGIC_64, FAT_CIGAM_64):
        found = []
        for offset, size in _fat_offsets(blob, magic):
            found.extend(_uuid_commands(blob, offset, size))
        return found
    if _thin_layout(blob[:4]) is not None:
        return _uuid_commands(blob, 0, len(blob))
    raise ValueError(f"not a Mach-O: {path}")


def require_uuid(path):
    try:
        found = read_uuids(path)
    except ValueError as error:
        raise RuntimeError(
            f"{path} has no LC_UUID ({error}); macOS Local Network privacy "
            f"requires a unique Mach-O UUID (TN3179)"
        ) from error
    if not found:
        raise RuntimeError(
            f"{path} has no LC_UUID; macOS Local Network privacy requires a "
            f"unique Mach-O UUID (TN3179)"
        )
    return found


def require_distinct(signed, unsigned_paths):
    signed_uuids = require_uuid(signed)
    signed_set = set(signed_uuids)
    collisions = []
    for unsigned in unsigned_paths:
        try:
            found = read_uuids(unsigned)
        except ValueError:
            # A non-Mach-O unsigned baseline still must not be compared; it
            # cannot share an LC_UUID. The signed artifact already has one.
            continue
        if not found:
            continue
        overlap = signed_set.intersection(found)
        if overlap:
            collisions.append((unsigned, sorted(overlap)))
    if collisions:
        details = "; ".join(
            f"{path} shares {', '.join(uuids)}" for path, uuids in collisions
        )
        raise RuntimeError(
            f"signed nativelink LC_UUID {', '.join(signed_uuids)} matches an "
            f"unsigned/ad-hoc build ({details}). Code signing does not change "
            f"LC_UUID; macOS Local Network privacy would attribute the signed "
            f"worker to the unsigned identity (TN3179)"
        )
    return signed_uuids


def _print_uuids(path):
    for value in require_uuid(path):
        print(f"UUID: {value} {path}")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    read = commands.add_parser("read")
    read.add_argument("path", type=Path)
    check = commands.add_parser("check")
    check.add_argument("--signed", required=True, type=Path)
    check.add_argument("--unsigned", required=True, nargs="+", type=Path)
    args = parser.parse_args(argv)
    try:
        if args.command == "read":
            _print_uuids(args.path)
        else:
            uuids = require_distinct(args.signed, args.unsigned)
            print(f"signed LC_UUID {' '.join(uuids)} is distinct from unsigned builds")
    except (OSError, RuntimeError, ValueError) as error:
        print(f"macho_uuid: error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
