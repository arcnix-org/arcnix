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

        editor, result = metrics.measure(read, launch)
        self.assertEqual(editor, "editor")
        self.assertGreater(result["ready_ms"], 0)
        self.assertEqual(result["baseline_bytes"], 100)
        self.assertEqual(result["sampled_peak_bytes"], 600)
        self.assertEqual(result["process_peak_bytes"], 1000)
        self.assertEqual(result["webview_peak_bytes"], 800)
        self.assertEqual(result["tree_peak_bytes"], 900)
        self.assertEqual(result["webview_count"], 3)
        self.assertGreaterEqual(result["samples"], 3)

    def test_boundary_and_straddling_samples_are_not_counted_as_in_phase(self):
        def sample(begin, end, value):
            return begin * 1_000_000, end * 1_000_000, (value, 500, value * 2, value * 3, 2, 0)

        samples = [sample(0, 3, 300), sample(8, 12, 400), sample(15, 17, 80),
                   sample(27, 29, 100), sample(29, 32, 200), sample(33, 35, 250)]
        result = metrics.phase_metrics(samples, 10_000_000, 30_000_000)
        self.assertEqual(result["ready_ms"], 20)
        self.assertEqual(result["tree_peak_bytes"], 1200)
        self.assertEqual(result["in_phase_peaks"], dict(sampled_peak_bytes=100, webview_peak_bytes=200,
                                                       tree_peak_bytes=300))
        self.assertEqual(result["in_phase_samples"], 2)
        self.assertEqual(result["max_gap_ms"], 12)
        brief = metrics.phase_metrics(samples[:2], 5_000_000, 7_000_000)
        self.assertEqual(brief["in_phase_samples"], 0)
        self.assertEqual(brief["max_gap_ms"], 2)
        self.assertTrue(all(value is None for value in brief["in_phase_peaks"].values()))

    def test_peak_dispersion_is_median_absolute_deviation(self):
        self.assertEqual(metrics.spread([10, 10, 14, 500]), dict(min=10, median=12, max=500, mad=2))
        self.assertEqual(metrics.spread([17]), dict(min=17, median=17, max=17, mad=0))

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
            self.assertEqual(report["order"], ["A"] * 3)
            self.assertEqual([row["position"] for row in report["runs"]], [1] * 3)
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
                    "--runs", "6", "--output", str(output)]
            def sample(index):
                phase = dict(ready_ms=index, baseline_bytes=50, sampled_peak_bytes=100,
                             process_peak_bytes=110, webview_peak_bytes=800, tree_peak_bytes=index * 10)
                return dict(first=phase, reopen=phase)

            with (patch.object(sys, "platform", "win32"), patch.object(sys, "argv", argv),
                  patch.dict(sys.modules, desktop_fixture=Mock(ROOT=root)),
                  patch.object(metrics.platform, "platform", return_value="offline"),
                  patch.object(metrics, "run", side_effect=[sample(i) for i in range(1, 13)]) as run,
                  patch("builtins.print")):
                metrics.main()
            self.assertEqual([call.args[1] for call in run.call_args_list], [first, second, second, first] * 3)
            self.assertEqual(len({call.args[0] for call in run.call_args_list}), 12)
            report = json.loads(output.read_bytes())
            self.assertEqual([list(order) for order in report["order"]], [["A", "B"], ["B", "A"]] * 3)
            for build, result, expected in [("A", report, [1, 4, 5, 8, 9, 12]),
                                            ("B", report["comparison"], [2, 3, 6, 7, 10, 11])]:
                rows = result["runs"]
                self.assertEqual([row["first"]["ready_ms"] for row in rows], expected)
                self.assertEqual([row["round"] for row in rows], list(range(1, 7)))
                self.assertEqual([row["build"] for row in rows], [build] * 6)
                for row in rows:
                    self.assertEqual(report["order"][row["round"] - 1][row["position"] - 1], build)
                self.assertEqual(result["peak_spread"]["reopen"]["tree_peak_bytes"],
                                 metrics.spread([i * 10 for i in expected]))

    def test_unpaired_final_round_preserves_every_run(self):
        builds = {"A": ("a", {}), "B": ("b", {})}
        with (patch.object(metrics, "run", side_effect=lambda *_: {}),
              patch.object(metrics, "summarize")):
            order = metrics.benchmark(builds, 3, Path("unused"))
            self.assertEqual([pair[0] for pair in order], ["A", "B", "A"])
        self.assertEqual([len(result["runs"]) for _, result in builds.values()], [3, 3])

    def test_same_host_cycles_preserve_the_first_two_opens_and_signed_idle_deltas(self):
        app, probe, code = Mock(), Mock(), Mock()
        probe.read_bytes.return_value = metrics.SOURCE
        code.locator.return_value.count.return_value = 0

        def point(size):
            return dict(host_bytes=size, webview_bytes=size * 2, tree_bytes=size * 3)

        # Initial idle followed by ready, immediately closed, and settled for each open.
        points = [point(size) for size in [10, 40, 32, 15, 30, 26, 17, 20, 25, 23]]
        opens = [(code, dict(webview_count=2, inaccessible_samples=0, ready_ms=ms)) for ms in (15, 10, 8)]
        with (patch.object(metrics, "snapshot", side_effect=points),
              patch.object(metrics, "measure", side_effect=opens),
              patch.object(metrics, "close_editor") as close):
            report = metrics.editor_cycles(app, probe, Mock(), cycles=3, idle_ms=123)
        self.assertEqual(report["initial_idle"], point(10))
        self.assertEqual(report["first"]["ready_ms"], 15)
        self.assertEqual(report["reopen"]["ready_ms"], 10)
        self.assertEqual([row["cycle"] for row in report["cycles"]], [1, 2, 3])
        self.assertEqual(report["cycles"][0]["from_first_close"], point(0))
        final = report["cycles"][-1]
        self.assertEqual(final["closed"], point(25))
        self.assertEqual(final["idle"], point(23))
        self.assertEqual(final["released"], point(-3))
        self.assertEqual(final["from_initial_idle"], point(13))
        self.assertEqual(final["from_first_close"], point(8))
        self.assertTrue(final["editor_page_closed"])
        self.assertEqual(close.call_count, 3)
        self.assertEqual(probe.read_bytes.call_count, 3)
        self.assertEqual([call.args[0] for call in app.page.wait_for_timeout.call_args_list], [123] * 4)

    def test_snapshots_count_only_live_editor_pages_and_reject_incomplete_reads(self):
        app = Mock()
        app.page.locator.return_value.count.return_value = 1
        app.browser.contexts = [
            Mock(pages=[Mock(url="http://arcnix.localhost/", is_closed=lambda: False),
                        Mock(url="http://arcnix.localhost/old", is_closed=lambda: True)]),
            Mock(pages=[Mock(url="http://arcnix.localhost/", is_closed=lambda: False)]),
        ]

        def read(webview_pids):
            webview_pids.extend([22, 10])
            return 12, 90, 20, 32, 2, 0

        result = metrics.snapshot(app, read)
        self.assertEqual(result["pages"], 2)
        self.assertEqual(result["editor_pages"], 1)
        self.assertEqual(result["webview_pids"], [10, 22])
        self.assertEqual(result["host_bytes"], 12)
        with self.assertRaisesRegex(RuntimeError, "Incomplete"):
            metrics.snapshot(app, Mock(return_value=(12, 90, 20, 32, 2, 1)))

    def test_idle_page_retention_is_recorded_before_waiting_for_final_close(self):
        app, probe, code = Mock(), Mock(), Mock()
        probe.read_bytes.return_value = metrics.SOURCE
        code.locator.return_value.count.side_effect = [1, 0]
        row = dict(host_bytes=1, webview_bytes=2, tree_bytes=3)
        opened = (code, dict(webview_count=2, inaccessible_samples=0))
        with (patch.object(metrics, "snapshot", return_value=row),
              patch.object(metrics, "measure", return_value=opened),
              patch.object(metrics, "close_editor")):
            report = metrics.editor_cycles(app, probe, Mock(), cycles=2)
        self.assertEqual([item["editor_page_closed"] for item in report["cycles"]], [False, True])
        self.assertEqual(code.locator.return_value.wait_for.call_count, 2)

    def test_cli_rejects_invalid_retention_settings_before_starting_the_desktop(self):
        for args in (["--cycles", "1"], ["--idle-ms", "20"], ["--cycles", "3", "--idle-ms", "0"]):
            with (self.subTest(args=args), patch.object(sys, "argv", ["editor_metrics.py", *args]),
                  patch.object(sys, "stderr"), self.assertRaises(SystemExit) as error):
                metrics.main()
            self.assertEqual(error.exception.code, 2)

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
