"""Offline release artifact check: no download, extraction, install or execution."""
import argparse
import hashlib
import io
import os
from pathlib import Path
import re
import stat
import struct
import tarfile
import zipfile
import zlib

ASSETS = {
    ("linux", "x86_64"): "nib-x86_64-linux.tar.gz",
    ("linux", "aarch64"): "nib-aarch64-linux.tar.gz",
    ("macos", "aarch64"): "nib-aarch64-macos.tar.gz",
    ("windows", "x86_64"): "nib-x86_64-windows-preview.zip",
}
MAX_BINARY = 64 * 1024 * 1024


def asset_name(os_name, arch):
    os_name = {"Darwin": "macos", "Linux": "linux", "Windows": "windows"}.get(os_name, os_name)
    arch = {"amd64": "x86_64", "AMD64": "x86_64", "arm64": "aarch64"}.get(arch, arch)
    try:
        return ASSETS[os_name, arch]
    except KeyError:
        raise ValueError(f"Unsupported platform: {os_name}/{arch}") from None


def stable_version(version):
    version = version.removeprefix("v")
    if len(version) > 64 or not re.fullmatch(r"(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}", version):
        raise ValueError("Invalid stable version")
    return version


def newer(candidate, installed):
    return tuple(map(int, stable_version(candidate).split("."))) > tuple(map(int, stable_version(installed).split(".")))


def checksum(text, name):
    matches = []
    for line in text.splitlines():
        words = line.split()
        if len(words) >= 2 and words[1].removeprefix("*") == name:
            if len(words) != 2 or not re.fullmatch(r"[0-9a-fA-F]{64}", words[0]):
                raise ValueError("Invalid checksum")
            matches.append(words[0].lower())
    if len(matches) != 1:
        raise ValueError("Missing or duplicate checksum")
    return matches[0]


MAX_ARCHIVE = MAX_BINARY + 1024 * 1024
MAX_METADATA = 65536
ERRORS = (ValueError, OSError, EOFError, tarfile.TarError, zipfile.BadZipFile,
          RuntimeError, zlib.error, struct.error)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def local_path(path):
    if ".." in path.parts or (os.name == "nt" and (
            path.drive.startswith("\\\\") or any(":" in p for p in path.parts if p != path.anchor))):
        raise ValueError("Expected local path without traversal")


def check_path(path):
    """Require local paths without parent traversal, symlinks or junctions."""
    local_path(path)
    for part in (*reversed(path.parents), path):
        info = part.lstat()
        if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
            raise ValueError(f"Link or reparse point not allowed: {part}")
    return info


def read_file(path, limit, *, strict=True):
    info = check_path(path) if strict else path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_size > limit:
        raise ValueError(f"Expected bounded regular file: {path}")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    with os.fdopen(os.open(path, flags | getattr(os, "O_BINARY", 0)), "rb") as stream:
        opened = os.fstat(stream.fileno())
        if not os.path.samestat(info, opened):
            raise ValueError("File changed before open")
        data = stream.read(limit + 1)
    if len(data) != info.st_size:
        raise ValueError("File changed during read")
    return data


def inflate(data, window, limit):
    decoder = zlib.decompressobj(window)
    result = decoder.decompress(data, limit + 1)
    if len(result) > limit or not decoder.eof or decoder.unused_data:
        raise ValueError("Invalid archive: oversized, truncated or trailing compressed data")
    return result


def unpack_zip(data):
    # Bound the central directory before ZipFile can allocate a list of entries.
    # Only the simple single-file layout produced by package_release is supported.
    if len(data) < 22 or data[-22:-10] != b"PK\x05\x06\0\0\0\0\1\0\1\0":
        raise ValueError("Invalid archive: expected one executable")
    size, offset, comment = struct.unpack_from("<IIH", data, len(data) - 10)
    if (comment or size != 53 or offset + size + 22 != len(data)
            or data[-42:-38] == b"PK\x06\x07"):  # No ZIP64 directory override.
        raise ValueError("Invalid archive: unexpected ZIP directory")
    with zipfile.ZipFile(io.BytesIO(data)) as archive:
        entry, = archive.infolist()
        mode = stat.S_IFMT(entry.external_attr >> 16)
        if (entry.orig_filename != "nib.exe" or mode not in (0, stat.S_IFREG)
                or entry.external_attr & 0x410 or entry.header_offset or entry.flag_bits
                or entry.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED)
                or not 0 < entry.file_size <= MAX_BINARY or offset != 37 + entry.compress_size
                or data[:4] != b"PK\x03\x04" or data[30:37] != b"nib.exe"
                or data[4:30] != data[offset+6:offset+32]):
            raise ValueError("Invalid archive: expected nib.exe")
        # ZipExtFile truncates to the advertised size; check actual expansion too.
        payload = data[37:offset]
        if entry.compress_type == zipfile.ZIP_DEFLATED:
            payload = inflate(payload, -15, entry.file_size)
        if len(payload) != entry.file_size or zlib.crc32(payload) != entry.CRC:
            raise ValueError("Invalid archive: ZIP size or CRC mismatch")
        return payload


def unpack(name, data):
    if name.endswith(".zip"):
        return unpack_zip(data)
    # Parse a single plain header, never PAX/longname/sparse extension streams.
    raw = inflate(data, 31, MAX_BINARY + 65536)
    if len(raw) < 512 or len(raw) % 512:
        raise ValueError("Invalid archive: incomplete tar")
    entry = tarfile.TarInfo.frombuf(raw[:512], "ascii", "strict")
    end = 512 + entry.size
    if (raw[:100] != b"nib".ljust(100, b"\0") or entry.name != "nib"
            or entry.type not in (tarfile.REGTYPE, tarfile.AREGTYPE)
            or not entry.mode & 0o111 or not 0 < entry.size <= MAX_BINARY
            or len(raw) < end + 1024 or raw.count(b"\0", end) != len(raw) - end):
        raise ValueError("Invalid archive: expected one executable nib")
    return raw[512:end]


def validate_archive(path):
    return sha(unpack(path.name, read_file(path, MAX_ARCHIVE, strict=False)))


def manifest(version, name, digest):
    return f"nib-rust {stable_version(version)} {name} {digest}\n".encode("ascii")


def verified_payload(directory, os_name, arch, version=None):
    name = asset_name(os_name, arch)
    strict = version is not None
    sums = read_file(directory / "SHA256SUMS", MAX_METADATA, strict=strict).decode("ascii")
    expected = checksum(sums, name)
    if strict:
        metadata = read_file(directory / "RELEASE", 512)
        if sha(metadata) != checksum(sums, "RELEASE") or metadata != manifest(version, name, expected):
            raise ValueError("Release version, target or checksum mismatch")
    data = read_file(directory / name, MAX_ARCHIVE, strict=strict)
    if sha(data) != expected:
        raise ValueError("Checksum mismatch")
    payload = unpack(name, data)
    if strict:
        validate_binary(payload, name)
    return payload


def verify(directory, os_name, arch, version=None):
    return sha(verified_payload(directory, os_name, arch, version))


def validate_binary(data, name):
    """Check executable header and CPU, not ABI, provenance or runtime behavior."""
    if not 32 <= len(data) <= MAX_BINARY:
        raise ValueError("Invalid executable size")
    if name.endswith(".zip"):
        pe = int.from_bytes(data[60:64], "little")
        valid = (data[:2] == b"MZ" and 64 <= pe <= len(data) - 26
                 and data[pe:pe+6] == b"PE\0\0\x64\x86"
                 and data[pe+24:pe+26] == b"\x0b\x02"
                 and int.from_bytes(data[pe+22:pe+24], "little") & 0x2002 == 2)
    elif "macos" in name:
        magic, cpu, _, kind = struct.unpack_from("<IIII", data)
        valid = (magic, cpu, kind) == (0xfeedfacf, 0x0100000c, 2)
    else:
        kind, machine = struct.unpack_from("<HH", data, 16)
        valid = (len(data) >= 64 and data[:7] == b"\x7fELF\x02\x01\x01"
                 and kind in (2, 3) and machine == (62 if "x86_64" in name else 183))
    if not valid:
        raise ValueError(f"Executable does not match target: {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("os")
    parser.add_argument("arch")
    parser.add_argument("--version", help="require package_release.py metadata matching X.Y.Z "
                        "and check executable target; omit for legacy archive-only verification")
    args = parser.parse_args()
    try:
        digest = verify(args.directory, args.os, args.arch, args.version)
    except ERRORS as error:
        parser.exit(1, f"Release artifact: {error}\n")
    print(f"Verified {asset_name(args.os, args.arch)}: executable SHA256 {digest}")


if __name__ == "__main__":
    main()
