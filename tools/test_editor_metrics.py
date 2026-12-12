"""Offline checks for editor metrics. No WebView or SSH process required."""
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
from unittest.mock import Mock, patch

import editor_metrics as metrics


class EditorMetricsTests(unittest.TestCase):
    def test_ready_requires_rendered_input(self):
        app, row = Mock(), Mock()
        code = metrics.open_file(app, row)
        row.dblclick.assert_called_once()
        code.keyboard.insert_text.assert_called_once_with("ready_")
        self.assertEqual([call.kwargs["arg"] for call in code.wait_for_function.call_args_list],
                         ["arcnix_probe", "ready_arcnix_probe"])

    def test_phase_peak_is_independent_of_earlier_process_peak(self):
        during_open = threading.Event()
        sampled = threading.Event()

        def read():
            if during_open.is_set():
                sampled.set()
                return 600, 1000
            return 100, 1000

        def launch():
            during_open.set()
            self.assertTrue(sampled.wait(3))
            during_open.clear()
            return "editor"

        with patch.object(metrics.time, "perf_counter_ns", side_effect=[10, 12_345_010]):
            editor, result = metrics.measure(read, launch)
        self.assertEqual(editor, "editor")
        self.assertEqual(result["ready_ms"], 12.345)
        self.assertEqual(result["baseline_bytes"], 100)
        self.assertEqual(result["sampled_peak_bytes"], 600)
        self.assertEqual(result["process_peak_bytes"], 1000)
        self.assertGreaterEqual(result["samples"], 3)

    def test_failed_open_propagates_without_a_partial_measurement(self):
        with self.assertRaisesRegex(RuntimeError, "missing editor"):
            metrics.measure(lambda: (10, 100), Mock(side_effect=RuntimeError("missing editor")))

    def test_reports_independent_medians_and_actual_package_bytes(self):
        def phase(ms):
            return dict(ready_ms=ms, baseline_bytes=50, sampled_peak_bytes=100, process_peak_bytes=110)

        runs = [dict(first=phase(first), reopen=phase(reopen)) for first, reopen in
                [(70, 20), (140, 10), (40, 25)]]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary, package = root / "app.exe", root / "setup.exe"
            binary.write_bytes(b"binary")
            package.write_bytes(b"final package")
            output = root / "measurement.json"
            argv = ["editor_metrics.py", "--binary", str(binary), "--package", str(package),
                    "--runs", "3", "--output", str(output)]
            with (patch.object(sys, "platform", "win32"), patch.object(sys, "argv", argv),
                  patch.dict(sys.modules, desktop_fixture=Mock(ROOT=root)),
                  patch.object(metrics.platform, "platform", return_value="offline"),
                  patch.object(metrics, "run", side_effect=runs) as run, patch("builtins.print")):
                metrics.main()
            self.assertEqual(run.call_count, 3)
            self.assertEqual(len({call.args[0] for call in run.call_args_list}), 3)
            report = json.loads(output.read_bytes())
            self.assertEqual(report["runs"], runs)
            self.assertEqual(report["medians"]["first"]["ready_ms"], 70)
            self.assertEqual(report["medians"]["reopen"]["ready_ms"], 20)
            self.assertEqual(report["binary"]["bytes"], 6)
            self.assertEqual(report["package"]["bytes"], len(b"final package"))
            self.assertEqual(report["package"]["sha256"], hashlib.sha256(b"final package").hexdigest())

    @unittest.skipUnless(sys.platform == "win32", "Windows host counters")
    def test_native_counter_for_this_process(self):
        with metrics.working_set(os.getpid()) as read:
            current, peak = read()
        self.assertGreater(current, 0)
        self.assertGreaterEqual(peak, current)
