#!/usr/bin/env python3
"""Install a verified local arm64 development archive as nib-rust, without overwrite."""
import argparse
import hashlib
import os
from pathlib import Path
import platform
import tarfile
import tempfile

from package_macos import validate_binary
from release_artifact import MAX_BINARY, asset_name, verify


def install(artifact, destination):
    if (platform.system(), platform.machine()) != ('Darwin', 'arm64'):
        raise ValueError('Native macOS arm64 is required')
    # The user chooses an existing directory. Never discover an installed nib,
    # infer a home path, read credentials, or overwrite a file (including links).
    destination = destination.resolve(strict=True)
    if not destination.is_dir():
        raise ValueError('Installation destination must be an existing directory')
    target = destination / 'nib-rust'
    if target.exists() or target.is_symlink():
        raise ValueError('nib-rust already exists; choose an empty destination')
    digest = verify(artifact, 'macos', 'arm64')
    archive = artifact / asset_name('macos', 'arm64')
    with tarfile.open(archive, 'r:gz') as tar:
        entry = tar.next()
        if (entry is None or entry.name != 'nib' or not entry.isreg()
                or not entry.mode & 0o111 or not 0 < entry.size <= MAX_BINARY):
            raise ValueError('Invalid archive: expected executable nib')
        with tar.extractfile(entry) as stream:
            payload = stream.read(MAX_BINARY + 1)
        if len(payload) != entry.size or tar.next() is not None:
            raise ValueError('Invalid archive: expected one complete executable')
    # Check again before publication in case the source changed since verify.
    if hashlib.sha256(payload).hexdigest() != digest:
        raise ValueError('Executable changed after verification')
    validate_binary(payload)
    with tempfile.TemporaryDirectory(prefix='.nib-install-', dir=destination) as tmp:
        staged = Path(tmp) / 'nib-rust'
        with staged.open('xb') as stream:
            stream.write(payload)
            os.fchmod(stream.fileno(), 0o755)
            stream.flush()
            os.fsync(stream.fileno())
        # Hard-link publication is atomic on this volume and refuses existing
        # destinations even if another installer raced the initial check.
        os.link(staged, target)
    return target


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('artifact', type=Path)
    parser.add_argument('destination', type=Path)
    args = parser.parse_args()
    try:
        target = install(args.artifact, args.destination)
    except (OSError, ValueError, EOFError, tarfile.TarError, RuntimeError) as error:
        parser.exit(1, f'Install: {error}\n')
    print(f'Installed local development executable: {target}')


if __name__ == '__main__':
    main()
