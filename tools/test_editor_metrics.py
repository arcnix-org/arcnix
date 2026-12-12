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

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "artifacts/python"))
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
                return 600, 1000, 100, 700, 2, 0
            return 100, 1000, 800, 900, 3, 0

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
        self.assertEqual(result["webview_peak_bytes"], 800)
        self.assertEqual(result["tree_peak_bytes"], 900)
        self.assertEqual(result["webview_count"], 3)
        self.assertGreaterEqual(result["samples"], 3)

    def test_failed_open_propagates_without_a_partial_measurement(self):
        with self.assertRaisesRegex(RuntimeError, "missing editor"):
            metrics.measure(lambda: (10, 100, 0, 10, 0, 0), Mock(side_effect=RuntimeError("missing editor")))

    def test_reports_independent_medians_and_actual_package_bytes(self):
        def phase(ms):
            return dict(ready_ms=ms, baseline_bytes=50, sampled_peak_bytes=100, process_peak_bytes=110,
                        webview_peak_bytes=800, tree_peak_bytes=900)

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

    def test_comparison_alternates_builds_and_keeps_samples_separate(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            first, second = root.resolve() / "first.exe", root.resolve() / "second.exe"
            first.write_bytes(b"a")
            second.write_bytes(b"bb")
            output = root / "results.json"
            argv = ["editor_metrics.py", "--binary", str(first), "--compare-binary", str(second),
                    "--runs", "2", "--output", str(output)]
            with (patch.object(sys, "platform", "win32"), patch.object(sys, "argv", argv),
                  patch.dict(sys.modules, desktop_fixture=Mock(ROOT=root)),
                  patch.object(metrics.platform, "platform", return_value="offline"),
                  patch.object(metrics, "medians", return_value={}),
                  patch.object(metrics, "run", side_effect=[1, 2, 3, 4]) as run, patch("builtins.print")):
                metrics.main()
            self.assertEqual([call.args[1] for call in run.call_args_list], [first, second] * 2)
            self.assertEqual(len({call.args[0] for call in run.call_args_list}), 4)
            report = json.loads(output.read_bytes())
            self.assertEqual(report["runs"], [1, 3])
            self.assertEqual(report["comparison"]["runs"], [2, 4])

    def test_only_owned_webviews_contribute_and_missing_children_are_reported(self):
        api = Mock(NoSuchProcess=ProcessLookupError, AccessDenied=PermissionError)
        host = api.Process.return_value
        host.memory_info.return_value = Mock(rss=10, peak_wset=50)
        def child(name, size):
            proc = Mock()
            proc.name.return_value = name
            proc.memory_info.return_value = Mock(rss=size)
            return proc
        gone, denied = Mock(), Mock()
        gone.name.side_effect = ProcessLookupError
        denied.memory_info.side_effect = PermissionError
        denied.name.return_value = "msedgewebview2.exe"
        host.children.return_value = [child("msedgewebview2.EXE", 100), child("other.exe", 7), gone, denied]
        with patch.dict(sys.modules, psutil=api):
            self.assertEqual(metrics.working_set(123)(), (10, 50, 100, 117, 1, 1))
        host.children.assert_called_once_with(recursive=True)

    @unittest.skipUnless(sys.platform == "win32", "Windows host counters")
    def test_native_counter_for_this_process(self):
        current, peak, _, tree, _, _ = metrics.working_set(os.getpid())()
        self.assertGreaterEqual(tree, current)
        self.assertGreater(current, 0)
        self.assertGreaterEqual(peak, current)
