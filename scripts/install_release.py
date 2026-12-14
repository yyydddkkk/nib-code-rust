#!/usr/bin/env python3
"""Offline install/update of a trusted local release into an explicit private directory."""
import argparse
import os
from pathlib import Path
import platform
import stat

import release_artifact as artifact


def existing(path, limit):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    if info.st_nlink != 1 or not stat.S_ISREG(info.st_mode):
        raise ValueError(f"Expected single-link regular file: {path}")
    return artifact.read_file(path, limit)


def read_install(target, previous, receipt, name):
    current = existing(target, artifact.MAX_BINARY)
    backup = existing(previous, artifact.MAX_BINARY)
    record = existing(receipt, 1024)
    if current is None and backup is None and record is None:
        return None
    if current is None or record is None:
        raise ValueError("Not a managed nib-rust installation")
    lines = record.splitlines(keepends=True)
    if len(lines) != 1 + (backup is not None):
        raise ValueError("Invalid installation receipt")
    versions = []
    for line, payload in zip(lines, (current, backup)):
        fields = line.decode("ascii").split()
        if len(fields) != 4:
            raise ValueError("Invalid installation receipt")
        version = artifact.stable_version(fields[1])
        artifact.validate_binary(payload, name)
        if line != artifact.manifest(version, name, artifact.sha(payload)):
            raise ValueError("Installed executable or receipt changed")
        versions.append(version)
    return current, backup, record, versions


def stage(path, data, executable, created):
    with path.open("xb") as stream:
        created.append(path)
        stream.write(data)
        stream.flush()
        if executable and os.name != "nt":
            os.fchmod(stream.fileno(), 0o755)
        os.fsync(stream.fileno())
    if artifact.read_file(path, len(data)) != data:
        raise ValueError("Staged file changed")
    return path


class RecoveryRequired(RuntimeError):
    """Do not discard staged originals if undo itself failed."""


def commit(tmp, changes, created):
    # Current executable is always last: readers see either complete version.
    # Prepare undo copies before mutating anything. No rename-away window.
    target = changes[-1][0]
    actions = []
    for path, data, old, executable in changes:
        new = stage(tmp / path.name, data, executable, created)
        undo = None
        if old is not None and path != target:
            undo = stage(tmp / (path.name + ".undo"), old, executable, created)
        actions.append((path, new, undo, old))
    done = []
    try:
        for path, new, undo, old in actions:
            if old is None:
                os.link(new, path)
            else:
                if existing(path, len(old)) != old:
                    raise ValueError(f"Installation changed during update: {path}")
                os.replace(new, path)
            if path != target:
                done.append((path, undo))
    except BaseException:
        failures = []
        for path, undo in reversed(done):
            try:
                if undo is None:
                    path.unlink()
                else:
                    os.replace(undo, path)
            except OSError as error:
                failures.append(str(error))
        if failures:
            raise RecoveryRequired(f"Restore failed; inspect {tmp}: {'; '.join(failures)}")
        raise


def install(source, destination, version, action="install"):
    if action not in ("install", "update", "rollback"):
        raise ValueError("Unknown installation action")
    version = artifact.stable_version(version)
    system, machine = platform.system(), platform.machine()
    name = artifact.asset_name(system, machine)
    if not stat.S_ISDIR(artifact.check_path(destination).st_mode):
        raise ValueError("Destination must be an existing directory")
    target = destination / ("nib-rust.exe" if name.endswith(".zip") else "nib-rust")
    previous = destination / (target.name + ".previous")
    receipt = destination / ".nib-rust.receipt"
    lock = destination / ".nib-rust.lock"
    try:
        lock.mkdir(mode=0o700)
    except FileExistsError:
        raise ValueError("Installation locked; refusing concurrent changes") from None
    created = []
    cleanup = True
    try:
        state = read_install(target, previous, receipt, name)
        if action == "install" and state is not None:
            raise ValueError("Already installed; use update")
        if action != "install" and state is None:
            raise ValueError("No managed installation")
        current, backup, record, versions = state or (None, None, None, [])
        if action == "rollback":
            if backup is None or version != versions[1]:
                raise ValueError("No matching previous version")
            payload = backup
        else:
            artifact.check_path(source)
            if source.samefile(destination):
                raise ValueError("Use a separate installation directory")
            payload = artifact.verified_payload(source, system, machine, version)
        changes = []
        metadata = artifact.manifest(version, name, artifact.sha(payload))
        if state is not None:
            if action == "update" and artifact.newer(versions[0], version):
                raise ValueError("Downgrade refused; use rollback")
            changes.append((previous, current, backup, True))
            metadata += artifact.manifest(versions[0], name, artifact.sha(current))
        changes.extend([(receipt, metadata, record, False), (target, payload, current, True)])
        commit(lock, changes, created)
        return target
    except RecoveryRequired:
        cleanup = False
        raise
    finally:
        if cleanup:
            for path in created:
                path.unlink(missing_ok=True)
            lock.rmdir()


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False,
        formatter_class=argparse.RawDescriptionHelpFormatter, epilog="""Examples:
  python3 scripts/install_release.py install ./release ./bin --version 0.1.0
  python3 scripts/install_release.py update ./new-release ./bin --version 0.2.0
  python3 scripts/install_release.py rollback ./bin --version 0.1.0

Use existing, separate, trusted local directories without links. Native target only.
Install creates nib-rust[.exe] and a receipt; update requires that receipt, accepts
same or newer versions and saves .previous. Rollback swaps with the named previous
version. Checksums detect corruption, not forgery. No downloads or binary execution.
Requires hard links and atomic replace. Do not modify the directory concurrently;
after abrupt termination inspect any stale .nib-rust.lock and files manually.""")
    commands = parser.add_subparsers(dest="action", required=True)
    for action in ("install", "update", "rollback"):
        command = commands.add_parser(action, allow_abbrev=False)
        if action != "rollback":
            command.add_argument("source", type=Path, help="package_release.py output")
        command.add_argument("destination", type=Path)
        command.add_argument("--version", required=True, help="expected resulting X.Y.Z or vX.Y.Z")
    args = parser.parse_args()
    try:
        path = install(getattr(args, "source", None), args.destination, args.version, args.action)
    except artifact.ERRORS as error:
        parser.exit(1, f"Install: {error}\n")
    print(f"Installed {args.version}: {path}")


if __name__ == "__main__":
    main()
