"""Offline tests for the macOS process benchmark."""
import pathlib
import sys
import tempfile
import unittest
from unittest.mock import patch
import subprocess

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / 'scripts'))
import bench_macos


class BenchMacos(unittest.TestCase):
    def test_nearest_rank(self):
        self.assertEqual(bench_macos.summary(list(range(1, 21))),
                         {'min': 1, 'p50': 10, 'p95': 19, 'max': 20})

    def test_sample_isolated_and_rss(self):
        with tempfile.TemporaryDirectory() as directory:
            home = pathlib.Path(directory)
            response = subprocess.CompletedProcess([], 0, '{"logs":"42\\n"}',
                                                   '  12345 maximum resident set size\n')
            with patch.object(bench_macos.subprocess, 'run', return_value=response) as run:
                elapsed, rss = bench_macos.sample(pathlib.Path('/fixture/nib'), ['js', 'console.log(40+2)'], '42\n', home)
                self.assertGreaterEqual(elapsed, 0)
                self.assertEqual(rss, 12345)
                self.assertEqual(run.call_args.kwargs['env']['HOME'], directory)
                self.assertEqual(run.call_args.kwargs['cwd'], home)
                self.assertNotIn('NIB_API_KEY', run.call_args.kwargs['env'])

    def test_missing_metrics_and_bad_result(self):
        for stdout, stderr in [('nib 0.1.0', ''), ('wrong', '1 maximum resident set size')]:
            with patch.object(bench_macos.subprocess, 'run', return_value=subprocess.CompletedProcess([], 0, stdout, stderr)):
                with self.assertRaises(ValueError):
                    bench_macos.sample(pathlib.Path('/fixture/nib'), ['--version'], None, pathlib.Path('/fixture'))


if __name__ == '__main__':
    unittest.main()
