"""Open a deterministic image-heavy PDF in the Windows SFTP desktop."""
import argparse
import json
import platform
import random
import subprocess
import sys
import time
from pathlib import Path

from editor_metrics import INTERVAL_MS, artifact, measure, working_set

IMAGE_SIZE = (3840, 2160)
FONTS = ("Vera", "VeraBd", "VeraIt", "VeraBI")
PEAK_KEYS = {"host_bytes": "sampled_peak_bytes", "webview_bytes": "webview_peak_bytes",
             "tree_bytes": "tree_peak_bytes"}
RECOVERY_INTERVAL_MS = 100


def fixture(path, size=IMAGE_SIZE, width=720):
    """Incompressible RGB data plus four embedded TrueType subsets on one page."""
    import reportlab
    import PIL
    from PIL import Image
    from reportlab.lib.utils import ImageReader
    from reportlab.pdfbase import pdfmetrics
    from reportlab.pdfbase.ttfonts import TTFont
    from reportlab.pdfgen.canvas import Canvas

    fonts = Path(reportlab.__file__).parent / "fonts"
    pdf = Canvas(str(path), pagesize=(1080, 840), pageCompression=1, invariant=1)
    for index, face in enumerate(FONTS):
        pdfmetrics.registerFont(TTFont(face, str(fonts / (face + ".ttf"))))
        pdf.setFont(face, 21)
        pdf.drawString(40, 796 - 33 * index,
                       f"{face}   ABCDEFGHIJKLMNOPQRSTUVWXYZ   abcdefghijklmnopqrstuvwxyz   0123456789")
    pixels = random.Random(20261213).randbytes(size[0] * size[1] * 3)
    image = Image.frombytes("RGB", size, pixels)
    # Control displayed area independently of source resolution and entropy.
    height = width * 9 / 16
    pdf.drawImage(ImageReader(image), (1080 - width) / 2, 40 if width == 1000 else 130, width, height)
    pdf.showPage()
    pdf.save()
    return dict(image_size=size, image_width_pt=width, embedded_fonts=FONTS, reportlab=reportlab.Version,
                pillow=PIL.__version__, **artifact(path))


def snapshot(read):
    host, _, webview, tree, count, missed = read()
    if not count or missed:
        raise RuntimeError("Incomplete PDF reader process tree")
    return dict(host_bytes=host, webview_bytes=webview, tree_bytes=tree, webview_count=count)


def rendered(app, filename):
    from desktop_fixture import expect

    app.file(filename).dblclick()
    image = app.page.locator(".desktop-window.app-document.active .pdf-reader .pdf-sheet img").first
    try:
        expect(image).to_have_attribute("alt", f"{filename} · 1", timeout=60000)
    except AssertionError:
        # Give the host time to flush its crash report before Desktop tears it down.
        if app.page.is_closed():
            try:
                app.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        raise
    # Decode before sampling. An empty page or missing raster must not count as ready.
    return image.evaluate("""async img => {
        const strips = [...img.closest('.pdf-sheet').querySelectorAll('img')];
        await Promise.all(strips.map(strip => strip.decode()));
        const height = strips.reduce((sum, strip) => sum + strip.naturalHeight, 0);
        const c = document.createElement('canvas');
        c.width = 270;
        c.height = 210;
        const ctx = c.getContext('2d');
        let offset = 0;
        for (const strip of strips) {
            if (strip.naturalWidth !== img.naturalWidth) throw Error('Inconsistent PDF strip width');
            ctx.drawImage(strip, 0, offset * c.height / height, c.width, strip.naturalHeight * c.height / height);
            offset += strip.naturalHeight;
        }
        const red = (y, h) => ctx.getImageData(0, y, c.width, h).data.filter((_, i) => i % 4 === 0);
        if (!red(0, 45).some(v => v < 160) || !red(70, 100).some(v => v < 180))
            throw Error('Missing rendered text or image');
        return [img.naturalWidth, height];
    }""")


def recovery(baseline, opening, samples):
    """First observed return within 10% of the peak increase, sustained through the last sample."""
    result = {}
    for key, peak in PEAK_KEYS.items():
        increase = opening[peak] - baseline[key]
        threshold = baseline[key] + max(increase, 0) // 10
        start = len(samples)
        for i in reversed(range(len(samples))):
            if samples[i][key] > threshold:
                break
            start = i
        result[key] = {
            "peak_increase_bytes": increase,
            "peak_to_final_bytes": opening[peak] - samples[-1][key],
            "final_minus_baseline_bytes": samples[-1][key] - baseline[key],
            "recovery_ms": samples[start]["elapsed_ms"] if increase > 0 and len(samples) - start >= 2 else None,
        }
    return result


def cycle(app, name, read, observe_ms):
    app.workspace("Transfer files")
    app.file(name).wait_for()
    app.page.wait_for_timeout(1000)
    before = snapshot(read)
    dimensions, opening = measure(read, lambda: rendered(app, name))
    if opening["inaccessible_samples"] or not opening["webview_count"]:
        raise RuntimeError("Incomplete PDF reader opening measurement")
    after = snapshot(read)
    win = app.page.locator(".desktop-window.app-document.active")
    zoom = win.locator(".pdf-zoom-input")
    zoom.fill("400")
    zoom.press("Enter")
    app.page.wait_for_function("""() => {
        const sheet = document.querySelector('.app-document.active .pdf-sheet');
        return sheet && Math.abs(sheet.getBoundingClientRect().width -
            Number(sheet.querySelector('.pdf-page-width').textContent) * 4) < 2;
    }""", timeout=10000)
    strips = win.locator(".pdf-sheet img").evaluate_all("""images => images.map((img, i) => {
        const rect = img.getBoundingClientRect();
        if (i && Math.abs(rect.top - images[i-1].getBoundingClientRect().bottom) > 0.5)
            throw Error("Gap between zoomed PDF strips");
        return [img.naturalWidth, img.naturalHeight];
    })""")
    started = time.perf_counter_ns()
    win.locator(".window-close").click()
    app.page.locator(".desktop-window.app-document").wait_for(state="detached")
    closed = time.perf_counter_ns()
    immediate = snapshot(read)
    app.workspace("Transfer files")
    app.file(name).wait_for()
    samples = []
    while True:
        sample = snapshot(read)
        elapsed = (time.perf_counter_ns() - closed) / 1_000_000
        samples.append(dict(elapsed_ms=round(elapsed, 3), **sample))
        if elapsed >= observe_ms:
            break
        app.page.wait_for_timeout(RECOVERY_INTERVAL_MS)
    return dict(before=before, opening=opening, rendered_pixels=dimensions, rendered=after, zoom_400_strips=strips,
                close_ms=round((closed - started) / 1_000_000, 3), closed=immediate,
                after_close=samples, recovery=recovery(before, opening, samples))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="Arcnix executable (default: workspace debug build)")
    parser.add_argument("--cycles", type=int, default=1, help="Opens in the same desktop process")
    parser.add_argument("--observe-ms", type=int, default=10000, help="Post-close observation window")
    parser.add_argument("--image-width-pt", type=int, default=720, choices=[720, 1000],
                        help="Width of the 4K image on the page in PDF points")
    args = parser.parse_args()
    if args.cycles < 1 or args.observe_ms < 1000:
        parser.error("Use at least one cycle and at least 1000 ms of post-close observation")
    if sys.platform != "win32":
        parser.error("An interactive Windows desktop is required")

    from desktop_fixture import Desktop, Peer, ROOT, executable

    out = ROOT / "artifacts/pdf-reader-metrics" / str(time.time_ns())
    binary = (args.binary or executable()).resolve(strict=True)
    report = dict(binary=artifact(binary), system=platform.platform(), python=platform.python_version(),
                  sampling_pause_ms=INTERVAL_MS, post_close_pause_ms=RECOVERY_INTERVAL_MS,
                  observe_ms=args.observe_ms, requested_cycles=args.cycles, cycles=[])
    with Peer(out / "peer") as peer:
        pdf = peer.root / "image-fonts.pdf"
        report["fixture"] = fixture(pdf, width=args.image_width_pt)
        report["fixture"].pop("path")
        print(f"PDF metrics directory: {out}", flush=True, file=sys.stderr)
        config = peer.config([peer.profile("PDF metrics")], out)
        with Desktop(out / "app", config, binary=binary) as app:
            app.connect()
            report.update(pid=app.process.pid, webview=app.browser.version)
            read = working_set(app.process.pid)
            try:
                for _ in range(args.cycles):
                    report["cycles"].append(cycle(app, pdf.name, read, args.observe_ms))
            finally:
                (out / "results.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"report": str(out / "results.json"), "cycles": len(report["cycles"])}))


if __name__ == "__main__":
    main()
