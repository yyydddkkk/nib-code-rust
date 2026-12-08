"""Offline release artifact check: no download, extraction, install or execution."""
import argparse
import hashlib
from pathlib import Path
import re
import stat
import tarfile
import zipfile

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
    if not re.fullmatch(r"(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}", version):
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


def check_payload(stream, size):
    if not 0 < size <= MAX_BINARY:
        raise ValueError("Invalid archive: executable size")
    digest = hashlib.sha256()
    count = 0
    while chunk := stream.read(65536):
        count += len(chunk)
        if count > size:
            raise ValueError("Invalid archive: executable size")
        digest.update(chunk)
    if count != size:
        raise ValueError("Invalid archive: truncated executable")
    return digest.hexdigest()


def validate_archive(path):
    """Return the contained executable's digest without materializing any files."""
    if path.name.endswith(".zip"):
        with zipfile.ZipFile(path) as archive:
            entries = archive.infolist()
            if len(entries) != 1:
                raise ValueError("Invalid archive: expected one executable")
            entry = entries[0]
            mode = stat.S_IFMT(entry.external_attr >> 16)
            if entry.filename != "nib.exe" or entry.is_dir() or mode not in (0, stat.S_IFREG):
                raise ValueError("Invalid archive: expected nib.exe")
            with archive.open(entry) as stream:
                return check_payload(stream, entry.file_size)
    with tarfile.open(path, "r:gz") as archive:
        entry = archive.next()
        if entry is None or entry.name != "nib" or not entry.isreg() or not entry.mode & 0o111:
            raise ValueError("Invalid archive: expected executable nib")
        with archive.extractfile(entry) as stream:
            digest = check_payload(stream, entry.size)
        if archive.next() is not None:
            raise ValueError("Invalid archive: expected one executable")
        return digest


def verify(directory, os_name, arch):
    name = asset_name(os_name, arch)
    path = directory / name
    expected = checksum((directory / "SHA256SUMS").read_text(encoding="ascii"), name)
    with path.open("rb") as stream:
        actual = hashlib.file_digest(stream, "sha256").hexdigest()
    if actual != expected:
        raise ValueError("Checksum mismatch")
    return validate_archive(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("os")
    parser.add_argument("arch")
    args = parser.parse_args()
    try:
        digest = verify(args.directory, args.os, args.arch)
    except (ValueError, OSError, EOFError, tarfile.TarError, zipfile.BadZipFile, RuntimeError) as error:
        parser.exit(1, f"Release artifact: {error}\n")
    print(f"Verified {asset_name(args.os, args.arch)}: executable SHA256 {digest}")


if __name__ == "__main__":
    main()
