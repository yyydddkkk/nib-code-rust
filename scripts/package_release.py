#!/usr/bin/env python3
"""Package a trusted local nib-rust build without running it. Output must be new."""
import argparse
import gzip
import io
from pathlib import Path
import tarfile
import zipfile

import release_artifact as artifact


def encode(name, payload):
    output = io.BytesIO()
    if name.endswith(".zip"):
        with zipfile.ZipFile(output, "w") as archive:
            entry = zipfile.ZipInfo("nib.exe")
            entry.create_system = 3
            entry.external_attr = 0o100755 << 16
            archive.writestr(entry, payload, compress_type=zipfile.ZIP_DEFLATED)
    else:
        with gzip.GzipFile(fileobj=output, mode="wb", mtime=0) as gz:
            with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as archive:
                entry = tarfile.TarInfo("nib")
                entry.mode = 0o755
                entry.size = len(payload)
                archive.addfile(entry, io.BytesIO(payload))
    return output.getvalue()


def package(binary, destination, os_name, arch, version):
    name = artifact.asset_name(os_name, arch)
    version = artifact.stable_version(version)
    artifact.local_path(destination)
    artifact.check_path(destination.parent)
    payload = artifact.read_file(binary, artifact.MAX_BINARY)
    artifact.validate_binary(payload, name)
    data = encode(name, payload)
    digest = artifact.sha(data)
    metadata = artifact.manifest(version, name, digest)
    sums = f"{digest}  {name}\n{artifact.sha(metadata)}  RELEASE\n".encode("ascii")
    # Reserve exclusively. Only remove files we created, never a directory tree.
    destination.mkdir()
    created = []
    try:
        for filename, contents in ((name, data), ("RELEASE", metadata), ("SHA256SUMS", sums)):
            path = destination / filename
            with path.open("xb") as stream:
                created.append(path)
                stream.write(contents)
        if artifact.verified_payload(destination, os_name, arch, version) != payload:
            raise ValueError("Packaged executable mismatch")
    except BaseException:
        for path in created:
            path.unlink(missing_ok=True)
        destination.rmdir()
        raise
    return digest


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False, epilog=(
        "Example: python3 scripts/package_release.py build/nib ./release "
        "--os linux --arch x86_64 --version 0.1.0. Targets: linux x86_64/aarch64, "
        "macos aarch64, windows x86_64. Writes one archive, RELEASE and SHA256SUMS. "
        "Version is the builder's declaration, not probed. Unsigned; use trusted local paths only."))
    parser.add_argument("binary", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--os", required=True)
    parser.add_argument("--arch", required=True)
    parser.add_argument("--version", required=True, help="stable X.Y.Z or vX.Y.Z")
    args = parser.parse_args()
    try:
        digest = package(args.binary, args.destination, args.os, args.arch, args.version)
    except artifact.ERRORS as error:
        parser.exit(1, f"Package: {error}\n")
    print(f"Packaged {args.destination}: archive SHA256 {digest}")


if __name__ == "__main__":
    main()
