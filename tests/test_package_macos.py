"""Offline local archive tests, including installation into temporary directories."""
import hashlib
import platform
import stat
from pathlib import Path
import struct
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
from package_macos import package
from install_macos import install
from release_artifact import verify


class PackageMacos(unittest.TestCase):
    def test_deterministic_and_verified(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / 'nib'
            payload = struct.pack('<IIIIIIII', 0xfeedfacf, 0x0100000c, 0, 2, 0, 0, 0, 0) + b'fixture'
            binary.write_bytes(payload)
            self.assertEqual(package(binary, root / 'one'), package(binary, root / 'two'))
            self.assertEqual(verify(root / 'one', 'macos', 'arm64'), hashlib.sha256(payload).hexdigest())
            with self.assertRaisesRegex(ValueError, 'already exists'):
                package(binary, root / 'one')
            self.assertEqual(verify(root / 'one', 'macos', 'arm64'), hashlib.sha256(payload).hexdigest())

    def test_invalid_binary_does_not_create_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / 'nib'
            for payload in (b'bad', bytes(32), struct.pack('<IIIIIIII', 0xfeedfacf, 0x01000007, 0, 2, 0, 0, 0, 0)):
                binary.write_bytes(payload)
                with self.assertRaises(ValueError):
                    package(binary, root / 'output')
                self.assertFalse((root / 'output').exists())


@unittest.skipUnless((platform.system(), platform.machine()) == ('Darwin', 'arm64'),
                     'requires native macOS arm64')
class InstallMacos(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix='nib local install ')
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        binary = self.root / 'nib'
        self.payload = struct.pack('<IIIIIIII', 0xfeedfacf, 0x0100000c, 0, 2, 0, 0, 0, 0) + b'fixture'
        binary.write_bytes(self.payload)
        self.artifact = self.root / 'artifact'
        package(binary, self.artifact)
        self.dest = self.root / 'bin with spaces'
        self.dest.mkdir()
        self.target = self.dest / 'nib-rust'

    def test_verified_install_does_not_touch_zig_or_replace_existing(self):
        zig = self.dest / 'nib'
        zig.write_bytes(b'original Zig fixture')
        self.assertEqual(install(self.artifact, self.dest), self.target.resolve())
        self.assertEqual(self.target.read_bytes(), self.payload)
        self.assertEqual(stat.S_IMODE(self.target.stat().st_mode), 0o755)
        self.assertEqual(zig.read_bytes(), b'original Zig fixture')
        with self.assertRaisesRegex(ValueError, 'already exists'):
            install(self.artifact, self.dest)
        self.assertEqual(sorted(p.name for p in self.dest.iterdir()), ['nib', 'nib-rust'])

    def test_checksum_failure_and_existing_symlink_leave_destination_intact(self):
        sums = self.artifact / 'SHA256SUMS'
        original = sums.read_text()
        sums.write_text('0' * 64 + '  nib-aarch64-macos.tar.gz\n')
        with self.assertRaisesRegex(ValueError, 'Checksum mismatch'):
            install(self.artifact, self.dest)
        self.assertEqual(list(self.dest.iterdir()), [])
        sums.write_text(original)
        outside = self.root / 'untouched'
        outside.write_bytes(b'old')
        self.target.symlink_to(outside)
        with self.assertRaisesRegex(ValueError, 'already exists'):
            install(self.artifact, self.dest)
        self.assertTrue(self.target.is_symlink())
        self.assertEqual(outside.read_bytes(), b'old')


if __name__ == '__main__':
    unittest.main()
