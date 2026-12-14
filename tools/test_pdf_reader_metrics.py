"""Offline checks for the PDF workload and post-close working sets."""
from pathlib import Path
import tempfile
import unittest

from pdf_reader_metrics import fixture, light_fixture, recovery, snapshot


class PdfMetricsTests(unittest.TestCase):
    def test_reproducible_image_and_four_embedded_fonts(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "first.pdf"
            first = fixture(path, size=(96, 54))
            second = fixture(path.with_name("second.pdf"), size=(96, 54))
            self.assertEqual(first["sha256"], second["sha256"])
            self.assertEqual(first["bytes"], path.stat().st_size)
            data = path.read_bytes()
            self.assertEqual(data.count(b"/FontFile2"), 4)
            self.assertIn(b"/Subtype /Image", data)
            self.assertEqual(first["image_width_pt"], 720)
            large = fixture(path, size=(96, 54), width=1000)
            self.assertEqual(large["image_width_pt"], 1000)
            self.assertNotEqual(large["sha256"], first["sha256"])

    def test_interrupt_fixture_adds_a_small_navigation_target(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "turn.pdf"
            first = fixture(path, size=(96, 54), second_page=True)
            self.assertEqual(path.read_bytes().count(b"/Type /Page\n"), 2)
            self.assertEqual(first["sha256"], fixture(path, size=(96, 54), second_page=True)["sha256"])

    def test_light_fixture_is_deterministic_single_page(self):
        with tempfile.TemporaryDirectory() as directory:
            first = light_fixture(Path(directory) / "a.pdf")
            second = light_fixture(Path(directory) / "b.pdf")
            self.assertEqual(first["sha256"], second["sha256"])
            self.assertEqual((Path(directory) / "a.pdf").read_bytes().count(b"/Type /Page\n"), 1)

    def test_incomplete_tree_is_rejected(self):
        for count, missed in ((0, 0), (4, 1)):
            with self.assertRaises(RuntimeError):
                snapshot(lambda: (10, 12, 20, 30, count, missed))

    def test_recovery_ignores_early_dips_and_requires_two_final_samples(self):
        before = snapshot(lambda: (100, 100, 200, 300, 2, 0))
        peaks = dict(sampled_peak_bytes=200, webview_peak_bytes=300, tree_peak_bytes=500)
        samples = [dict(elapsed_ms=i * 100, host_bytes=h, webview_bytes=w, tree_bytes=h + w)
                   for i, (h, w) in enumerate([(90, 230), (111, 210), (110, 211), (99, 200)], 1)]
        result = recovery(before, peaks, samples)
        self.assertEqual(result["host_bytes"], dict(peak_increase_bytes=100, peak_to_final_bytes=101,
                                                    final_minus_baseline_bytes=-1, recovery_ms=300))
        self.assertIsNone(result["webview_bytes"]["recovery_ms"])
        self.assertIsNone(result["tree_bytes"]["recovery_ms"])

    def test_no_observed_increase_is_not_a_recovery(self):
        row = snapshot(lambda: (10, 12, 20, 30, 2, 0))
        peaks = dict(sampled_peak_bytes=10, webview_peak_bytes=20, tree_peak_bytes=30)
        result = recovery(row, peaks, [dict(row, elapsed_ms=i) for i in (100, 200)])
        for measurement in result.values():
            self.assertIsNone(measurement["recovery_ms"])


if __name__ == "__main__":
    unittest.main()
