import argparse
import unittest
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import image_viewer_metrics as metrics


class ImageViewerMetricsTests(unittest.TestCase):
    def test_classify_webview_identifies_chromium_roles(self):
        self.assertEqual(metrics.classify_webview(["msedgewebview2.exe"]), "browser")
        self.assertEqual(
            metrics.classify_webview(["msedgewebview2.exe", "--type=renderer", "--lang=en-US"]),
            "renderer",
        )
        self.assertEqual(
            metrics.classify_webview(["msedgewebview2.exe", "--type=gpu-process"]),
            "gpu-process",
        )
        self.assertEqual(
            metrics.classify_webview([
                "msedgewebview2.exe",
                "--type=utility",
                "--utility-sub-type=network.mojom.NetworkService",
            ]),
            "utility:NetworkService",
        )

    def test_summarize_growth_tracks_deltas_and_monotonicity(self):
        snaps = [
            dict(host_bytes=100, webview_bytes=500, tree_bytes=600, by_role={"renderer": 300, "gpu-process": 200}),
            dict(host_bytes=110, webview_bytes=650, tree_bytes=760, by_role={"renderer": 400, "gpu-process": 250}),
            dict(host_bytes=120, webview_bytes=600, tree_bytes=720, by_role={"renderer": 350, "gpu-process": 250}),
        ]
        summary = metrics.summarize_growth(snaps)
        self.assertEqual(summary["rounds"], 3)
        self.assertEqual(summary["deltas"], dict(host_bytes=20, webview_bytes=100, tree_bytes=120))
        self.assertTrue(summary["monotonic_increase"]["host_bytes"])
        self.assertFalse(summary["monotonic_increase"]["webview_bytes"])
        self.assertEqual(summary["role_deltas"], {"gpu-process": 50, "renderer": 50})

    def test_parse_helpers_validate_arguments(self):
        self.assertEqual(metrics.parse_delays("15, 1, 5, 15"), (1.0, 5.0, 15.0))
        self.assertEqual(metrics.parse_modes("all"), metrics.DEFAULT_MODES)
        self.assertEqual(metrics.parse_modes("baseline,multi-window"), ("baseline", "multi-window"))
        with self.assertRaises(argparse.ArgumentTypeError):
            metrics.parse_delays("-1")
        for bad in ("nan", "inf"):
            with self.assertRaises(argparse.ArgumentTypeError):
                metrics.parse_delays(bad)
        self.assertNotEqual(metrics.delay_key(1), metrics.delay_key(1.0000001))
        with self.assertRaises(argparse.ArgumentTypeError):
            metrics.parse_modes("unknown")


if __name__ == "__main__":
    unittest.main()
