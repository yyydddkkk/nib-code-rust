"""Disposable offline delivery fixtures. Never execute a packaged file."""
import gzip
import io
import os
from pathlib import Path
import platform
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
import install_release as installer
import package_release as packager
import release_artifact as artifact


def fixture(system="linux", machine="x86_64", suffix=b""):
    data = bytearray(512)
    if system == "windows":
        data[:2] = b"MZ"
        struct.pack_into("<I", data, 60, 128)
        struct.pack_into("<4sH16xHH", data, 128, b"PE\0\0", 0x8664, 2, 0x20b)
    elif system == "macos":
        struct.pack_into("<IIII", data, 0, 0xfeedfacf, 0x0100000c, 0, 2)
    else:
        data[:7] = b"\x7fELF\x02\x01\x01"
        struct.pack_into("<HH", data, 16, 3, 62 if machine == "x86_64" else 183)
    return bytes(data) + suffix


def snapshot(directory):
    return {p.name: p.read_bytes() for p in directory.iterdir()}


class Delivery(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.binary = self.root / "build"
        self.dest = self.root / "separate 安装 bin"
        self.dest.mkdir()
        self.host("linux", "x86_64")

    def host(self, system, machine):
        self.system, self.machine = system, machine
        self.enterContext(patch.object(platform, "system", return_value=system))
        self.enterContext(patch.object(platform, "machine", return_value=machine))

    def package(self, version="1.0.0", label="one"):
        self.binary.write_bytes(fixture(self.system, self.machine, label.encode()))
        source = self.root / label
        packager.package(self.binary, source, self.system, self.machine, version)
        return source

    def install(self, source, version="1.0.0", action="install"):
        return installer.install(source, self.dest, version, action)

    def test_all_targets_update_rollback_and_same_version(self):
        for system, machine in artifact.ASSETS:
            with self.subTest(system=system, machine=machine):
                self.host(system, machine)
                label = system + machine
                self.dest = self.root / label
                self.dest.mkdir()
                stable = self.dest / ("nib.exe" if system == "windows" else "nib")
                stable.write_bytes(b"stable fixture")
                source = self.package(label=label + "a")
                first = self.binary.read_bytes()
                duplicate = self.root / (label + "copy")
                packager.package(self.binary, duplicate, system, machine, "v1.0.0")
                self.assertEqual(snapshot(source), snapshot(duplicate))
                target = self.install(source, "v1.0.0")
                self.assertEqual(target.name, "nib-rust.exe" if system == "windows" else "nib-rust")
                self.assertEqual(target.read_bytes(), first)
                if os.name != "nt":
                    self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o755)
                backup = self.dest / (target.name + ".previous")
                second = self.package("1.1.0", label + "b")
                self.install(second, "1.1.0", "update")
                self.assertEqual(backup.read_bytes(), first)
                self.assertEqual(target.read_bytes(), self.binary.read_bytes())
                before = snapshot(self.dest)
                for args in [(source,), (source, "1.0.0", "update"), (None, "1.1.0", "rollback")]:
                    with self.assertRaises(ValueError):
                        self.install(*args)
                    self.assertEqual(snapshot(self.dest), before)
                self.install(None, "1.0.0", "rollback")
                self.assertEqual(target.read_bytes(), first)
                self.assertEqual(backup.read_bytes(), self.binary.read_bytes())
                self.install(self.package(label=label + "c"), action="update")
                self.assertEqual(target.read_bytes(), self.binary.read_bytes())
                self.assertEqual(backup.read_bytes(), first)
                self.assertEqual(stable.read_bytes(), b"stable fixture")
                self.assertEqual(len(list(self.dest.iterdir())), 4)

    def test_version_checksum_and_limits(self):
        source = self.package()
        for version in ("1.0.1", "01.0.0", "../1.0.0", "latest", "1.0.0-rc1"):
            with self.assertRaises(ValueError):
                self.install(source, version)
        for path in source.iterdir():
            data = path.read_bytes()
            path.write_bytes(data * 2)
            with self.assertRaises(ValueError):
                self.install(source)
            path.write_bytes(data)
        for limit in ("MAX_METADATA", "MAX_ARCHIVE", "MAX_BINARY"):
            with patch.object(artifact, limit, 10), self.assertRaises(ValueError):
                self.install(source)
        self.assertEqual(snapshot(self.dest), {})
        with self.assertRaises(FileExistsError):
            packager.package(self.binary, source, "linux", "amd64", "1.0.0")
        with patch.object(artifact, "verified_payload", return_value=b"bad"), self.assertRaises(ValueError):
            self.package(label="failed")
        self.assertFalse((self.root / "failed").exists())

    def test_wrong_machine_at_build_and_after_repacking(self):
        source = self.package()
        name = artifact.asset_name("linux", "x86_64")
        self.binary.write_bytes(fixture("linux", "aarch64"))
        with self.assertRaises(ValueError):
            packager.package(self.binary, self.root / "bad", "linux", "amd64", "1.0.0")
        data = packager.encode(name, self.binary.read_bytes())
        self.replace_archive(source, name, data)
        with self.assertRaisesRegex(ValueError, "target"):
            self.install(source)
        self.host("windows", "AMD64")
        with self.assertRaises(ValueError):
            self.install(source)
        self.assertEqual(snapshot(self.dest), {})

    def replace_archive(self, source, name, data):
        digest = artifact.sha(data)
        meta = artifact.manifest("1.0.0", name, digest)
        (source / name).write_bytes(data)
        (source / "RELEASE").write_bytes(meta)
        (source / "SHA256SUMS").write_text(
            f"{digest}  {name}\n{artifact.sha(meta)}  RELEASE\n", encoding="ascii")

    def test_rechecksummed_hostile_members(self):
        for system in ("linux", "windows"):
            self.host(system, "x86_64")
            source = self.package(label=system)
            name = artifact.asset_name(system, "x86_64")
            payload = self.binary.read_bytes()
            good = (source / name).read_bytes()
            bad = [good[:-1], good + good]
            for kind in ("link", "extra", "traversal"):
                out = io.BytesIO()
                if system == "windows":
                    with zipfile.ZipFile(out, "w") as archive:
                        info = zipfile.ZipInfo("../bad" if kind == "traversal" else "nib.exe")
                        if kind == "link":
                            info.external_attr = 0o120777 << 16
                        archive.writestr(info, payload)
                        if kind == "extra":
                            archive.writestr("x", b"x")
                else:
                    with tarfile.open(fileobj=out, mode="w:gz") as archive:
                        info = tarfile.TarInfo("../bad" if kind == "traversal" else "nib")
                        info.size, info.mode = len(payload), 0o755
                        if kind == "link":
                            info.type = tarfile.SYMTYPE
                        archive.addfile(info, io.BytesIO(payload))
                        if kind == "extra":
                            archive.addfile(tarfile.TarInfo("x"))
                    bad.append(gzip.compress(bytes(70000)))
                bad.append(out.getvalue())
            for data in bad:
                self.replace_archive(source, name, data)
                with patch.object(artifact, "MAX_BINARY", 1024), self.assertRaises(artifact.ERRORS):
                    self.install(source)
                self.assertEqual(snapshot(self.dest), {})
                self.assertFalse((self.root / "bad").exists())

    def test_unmanaged_or_modified_files_never_replaced(self):
        source = self.package()
        target = self.dest / "nib-rust"
        target.write_bytes(self.binary.read_bytes())
        with self.assertRaises(ValueError):
            self.install(source, action="update")
        target.unlink()
        self.install(source)
        self.install(source, action="update")
        for path in self.dest.iterdir():
            data = path.read_bytes()
            path.write_bytes(data + b"changed")
            before = snapshot(self.dest)
            for action in ("update", "rollback"):
                with self.assertRaises(ValueError):
                    self.install(source, action=action)
                self.assertEqual(snapshot(self.dest), before)
            path.write_bytes(data)

    def test_links_rejected(self):
        source = self.package()
        outside = self.root / "outside"
        outside.write_bytes(b"untouched")
        alias = self.root / "alias"
        try:
            alias.symlink_to(self.dest, target_is_directory=True)
        except OSError as error:
            self.skipTest(str(error))
        with self.assertRaises(ValueError):
            installer.install(source, alias, "1.0.0")
        for path in [self.dest / "nib-rust", self.dest / "nib-rust.previous",
                     self.dest / ".nib-rust.receipt", *source.iterdir()]:
            old = path.read_bytes() if path.exists() else None
            path.unlink(missing_ok=True)
            path.symlink_to(outside)
            with self.assertRaises(ValueError):
                self.install(source)
            self.assertTrue(path.is_symlink())
            path.unlink()
            if old is not None:
                path.write_bytes(old)
        self.assertEqual(outside.read_bytes(), b"untouched")
        self.assertEqual(snapshot(self.dest), {})

    def test_concurrent_and_interrupted_install(self):
        source = self.package()
        original = installer.commit

        def competing(*args):
            with self.assertRaisesRegex(ValueError, "locked"):
                self.install(source)
            original(*args)

        with patch.object(installer, "commit", competing):
            self.install(source)
        before = snapshot(self.dest)
        with patch.object(os, "fsync", side_effect=OSError), self.assertRaises(OSError):
            self.install(source, action="update")
        self.assertEqual(snapshot(self.dest), before)

    def test_racing_creator_and_hardlink_alias(self):
        source = self.package()
        target = self.dest / "nib-rust"
        link = os.link

        def race(src, dst):
            if dst == target:
                target.write_bytes(b"racing creator")
            link(src, dst)

        with patch.object(os, "link", race), self.assertRaises(FileExistsError):
            self.install(source)
        self.assertEqual(snapshot(self.dest), {"nib-rust": b"racing creator"})
        target.unlink()
        self.install(source)
        os.link(target, self.dest / "nib")
        before = snapshot(self.dest)
        with self.assertRaises(ValueError):
            self.install(source, action="update")
        self.assertEqual(snapshot(self.dest), before)

    def test_restore_failure_preserves_recovery_material_and_lock(self):
        target = self.install(self.package())
        before = snapshot(self.dest)
        source = self.package(label="other")
        replace = os.replace

        def fail(src, dst):
            if dst == target or src.name.endswith(".undo"):
                raise PermissionError("injected failure")
            replace(src, dst)

        with patch.object(os, "replace", fail), self.assertRaises(installer.RecoveryRequired):
            self.install(source, action="update")
        lock = self.dest / ".nib-rust.lock"
        self.assertEqual(target.read_bytes(), before[target.name])
        self.assertEqual((lock / ".nib-rust.receipt.undo").read_bytes(), before[".nib-rust.receipt"])
        with self.assertRaisesRegex(ValueError, "locked"):
            self.install(source, action="update")

    def test_publication_failures_restore_every_file(self):
        source = self.package()
        target = self.dest / "nib-rust"
        link, replace = os.link, os.replace

        def fail_target(operation):
            def publish(src, dst):
                if dst == target:
                    raise PermissionError("injected failure")
                operation(src, dst)
            return publish

        with patch.object(os, "link", fail_target(link)), self.assertRaises(PermissionError):
            self.install(source)
        self.assertEqual(snapshot(self.dest), {})
        self.install(source)
        second = self.package(label="second")
        for index in range(2):
            before = snapshot(self.dest)
            with patch.object(os, "replace", fail_target(replace)), self.assertRaises(PermissionError):
                self.install(second, action="update")
            self.assertEqual(snapshot(self.dest), before)
            self.install(second, action="update")
            second = source


class CommandLine(unittest.TestCase):
    def test_native_selection_and_explicit_arguments(self):
        system, machine = platform.system(), platform.machine()
        try:
            name = artifact.asset_name(system, machine)
        except ValueError:
            self.skipTest("unsupported host")
        host = next(pair for pair, asset in artifact.ASSETS.items() if asset == name)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "binary").write_bytes(fixture(*host))
            (root / "bin").mkdir()

            def cli(script, *args, code=0):
                result = subprocess.run([sys.executable, "-B", SCRIPTS / script, *args],
                                        cwd=root, capture_output=True, text=True, timeout=15)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertNotIn("Traceback", result.stderr)

            cli("package_release.py", "binary", "dist", "--os", system, "--arch", machine,
                "--version", "1.0.0")
            cli("release_artifact.py", "dist", system, machine, "--version", "1.0.0")
            cli("release_artifact.py", "dist", system, machine, "--version", "1.0.1", code=1)
            cli("install_release.py", "install", "dist", "--version", "1.0.0", code=2)
            cli("install_release.py", "install", "dist", "bin", "--version", "1.0.1", code=1)
            for action in ("install", "update"):
                cli("install_release.py", action, "dist", "bin", "--version", "1.0.0")
            cli("install_release.py", "rollback", "bin", "--version", "1.0.0")


if __name__ == "__main__":
    unittest.main()
