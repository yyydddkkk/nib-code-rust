"""Offline local archive tests; no install or execution."""
import hashlib
from pathlib import Path
import struct
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
from package_macos import package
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


if __name__ == '__main__':
    unittest.main()
