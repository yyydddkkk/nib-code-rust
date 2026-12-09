#!/usr/bin/env python3
"""Create a local, unsigned macOS arm64 Rust development archive; never install."""
import argparse
import gzip
import hashlib
import io
from pathlib import Path
import struct
import tarfile
import tempfile

from release_artifact import MAX_BINARY, asset_name, verify


def validate_binary(payload):
    # Thin, little-endian 64-bit Mach-O, ARM64, MH_EXECUTE.
    if not 32 <= len(payload) <= MAX_BINARY:
        raise ValueError('Invalid binary size')
    magic, cpu, _, kind = struct.unpack_from('<IIII', payload)
    if (magic, cpu, kind) != (0xfeedfacf, 0x0100000c, 2):
        raise ValueError('Expected an arm64 Mach-O executable')


def package(binary, destination):
    with binary.open('rb') as stream:
        payload = stream.read(MAX_BINARY + 1)
    validate_binary(payload)
    name = asset_name('macos', 'arm64')
    # Build and verify before publishing. Never overwrite an existing directory.
    if destination.exists() or destination.is_symlink():
        raise ValueError('Destination already exists')
    with tempfile.TemporaryDirectory(prefix='.nib-package-', dir=destination.parent) as tmp:
        staging = Path(tmp) / 'artifact'
        staging.mkdir()
        archive = staging / name
        with archive.open('wb') as raw, gzip.GzipFile(filename='', mode='wb', fileobj=raw, mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode='w', format=tarfile.USTAR_FORMAT) as tar:
                entry = tarfile.TarInfo('nib')
                entry.mode = 0o755
                entry.size = len(payload)
                tar.addfile(entry, io.BytesIO(payload))
        with archive.open('rb') as stream:
            digest = hashlib.file_digest(stream, 'sha256').hexdigest()
        (staging / 'SHA256SUMS').write_text(f'{digest}  {name}\n', encoding='ascii')
        if verify(staging, 'macos', 'arm64') != hashlib.sha256(payload).hexdigest():
            raise ValueError('Packaged executable mismatch')
        # Reserve the output directory exclusively; never replace user files.
        destination.mkdir()
        for filename in (name, 'SHA256SUMS'):
            with (destination / filename).open('xb') as output:
                with (staging / filename).open('rb') as source:
                    while chunk := source.read(65536):
                        output.write(chunk)
    return digest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('destination', type=Path)
    args = parser.parse_args()
    try:
        digest = package(args.binary, args.destination)
    except (OSError, ValueError) as error:
        parser.exit(1, f'Package: {error}\n')
    print(f'Local development archive: {args.destination} ({digest})')


if __name__ == '__main__':
    main()
