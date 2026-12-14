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


def fixture(path, size=IMAGE_SIZE, width=720, *, second_page=False):
    """Image-heavy opening page and optional lightweight navigation target."""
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
    if second_page:
        pdf.setPageSize((360, 480))
        pdf.setFont(FONTS[0], 18)
        pdf.drawString(30, 430, "Navigation target")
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
    image = app.page.locator(".desktop-window.app-document.active .pdf-reader .pdf-sheet .pdf-strips img").first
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
        const strips = [...img.closest('.pdf-sheet').querySelectorAll('.pdf-strips img')];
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


def set_zoom(app, win, percent):
    zoom = win.locator(".pdf-zoom-input")
    zoom.fill(str(percent))
    zoom.press("Enter")
    app.page.wait_for_function("""scale => {
        const sheet = document.querySelector('.app-document.active .pdf-sheet');
        return sheet && Math.abs(sheet.getBoundingClientRect().width -
            Number(sheet.querySelector('.pdf-page-width').textContent) * scale) < 2;
    }""", arg=percent / 100, timeout=10000)


def zoom_probe(app, win):
    start = time.perf_counter()
    set_zoom(app, win, 400)
    return win.locator(".pdf-reader").evaluate("""async (reader, zoomMs) => {
        const sheet = reader.querySelector('.pdf-sheet');
        const stage = reader.querySelector('.pdf-stage');
        const detail = !!reader.querySelector('.pdf-region-command');
        const frame = () => new Promise(resolve => requestAnimationFrame(resolve));
        async function overlay() {
            const start = performance.now();
            while (performance.now() - start < 20000) {
                await frame();
                const img = sheet.querySelector('img.pdf-detail');
                if (!img?.complete || !img.naturalWidth) continue;
                const r = img.getBoundingClientRect(), s = sheet.getBoundingClientRect();
                const v = stage.getBoundingClientRect();
                const x = v.left + stage.clientLeft, y = v.top + stage.clientTop;
                if (r.left > Math.max(x, s.left) + 3 || r.top > Math.max(y, s.top) + 3 ||
                    r.right < Math.min(x + stage.clientWidth, s.right) - 3 ||
                    r.bottom < Math.min(y + stage.clientHeight, s.bottom) - 3) continue;
                const src = img.currentSrc;
                try { await img.decode(); } catch { continue; }
                if (img.isConnected && img.currentSrc === src) return img;
            }
            throw Error("Missing decoded overlay at current PDF viewport");
        }
        stage.scrollTo(0, 0);
        const start = performance.now();
        const top = detail ? await overlay() : null;
        const result = {};
        if (top) result.zoom_to_detail_ms = zoomMs + performance.now() - start;
        // Sample identical CSS pixels around the first Vera line, in PDF points.
        const page = sheet.getBoundingClientRect();
        const x = page.width / 1080, y = page.height / 840;
        const c = document.createElement('canvas');
        c.width = Math.round(90 * x);
        c.height = Math.round(26 * y);
        const ctx = c.getContext('2d', {willReadFrequently: true});
        function sample(img) {
            const r = img.getBoundingClientRect();
            const left = r.left - page.left - 38 * x, above = r.top - page.top - 24 * y;
            if (left > 0 || above > 0 || left + r.width < c.width || above + r.height < c.height)
                throw Error("PDF sample outside raster");
            ctx.fillStyle = 'white';
            ctx.fillRect(0, 0, c.width, c.height);
            ctx.drawImage(img, left, above, r.width, r.height);
            const pixels = ctx.getImageData(0, 0, c.width, c.height).data;
            let gray = 0, black = 0;
            for (let i = 0; i < pixels.length; i += 4) {
                if (pixels[i] === 0) black++;
                else if (pixels[i] < 255) gray++;
            }
            if (!gray && !black) throw Error("Blank zoomed text");
            return {gray, black};
        }
        result.sample_pixels = [c.width, c.height];
        result.base = sample(sheet.querySelector('.pdf-strips img'));
        if (top) result.detail = sample(top);
        const scrolling = performance.now();
        const distance = stage.scrollHeight - stage.clientHeight;
        if (distance <= 0) throw Error("PDF stage cannot scroll");
        for (let i = 1; i <= 30; i++) {
            await frame();
            stage.scrollTop = distance * i / 30;
        }
        const stopped = performance.now();
        result.scroll_ms = stopped - scrolling;
        if (detail) {
            await overlay();
            result.scroll_to_detail_ms = performance.now() - stopped;
        }
        return result;
    }""", (time.perf_counter() - start) * 1000)


def light_fixture(path):
    """Lightweight single-page PDF used to measure cross-document render wait."""
    import reportlab
    from reportlab.pdfbase import pdfmetrics
    from reportlab.pdfbase.ttfonts import TTFont
    from reportlab.pdfgen.canvas import Canvas

    fonts = Path(reportlab.__file__).parent / "fonts"
    pdf = Canvas(str(path), pagesize=(360, 480), pageCompression=1, invariant=1)
    pdfmetrics.registerFont(TTFont(FONTS[0], str(fonts / (FONTS[0] + ".ttf"))))
    pdf.setFont(FONTS[0], 18)
    pdf.drawString(30, 430, "Other document target")
    pdf.showPage()
    pdf.save()
    return artifact(path)


def scroll_debounce_probe(app, win, pause_ms=100):
    """Compare continuous scrolling vs short-pause scrolling request counts and visible latency."""
    set_zoom(app, win, 400)
    return win.locator(".pdf-reader").evaluate("""async (reader, pauseMs) => {
        const sheet = reader.querySelector('.pdf-sheet');
        const stage = reader.querySelector('.pdf-stage');
        const bridge = reader.querySelector('.pdf-region-command');
        if (!bridge) throw Error("Missing viewport refinement bridge");
        const frame = () => new Promise(resolve => requestAnimationFrame(resolve));
        async function overlay() {
            const start = performance.now();
            while (performance.now() - start < 20000) {
                await frame();
                const img = sheet.querySelector('img.pdf-detail');
                if (!img?.complete || !img.naturalWidth) continue;
                const r = img.getBoundingClientRect(), s = sheet.getBoundingClientRect();
                const v = stage.getBoundingClientRect();
                const x = v.left + stage.clientLeft, y = v.top + stage.clientTop;
                if (r.left > Math.max(x, s.left) + 3 || r.top > Math.max(y, s.top) + 3 ||
                    r.right < Math.min(x + stage.clientWidth, s.right) - 3 ||
                    r.bottom < Math.min(y + stage.clientHeight, s.bottom) - 3) continue;
                const src = img.currentSrc;
                try { await img.decode(); } catch { continue; }
                if (img.isConnected && img.currentSrc === src) return;
            }
            throw Error("Missing decoded overlay at current PDF viewport");
        }
        const distance = stage.scrollHeight - stage.clientHeight;
        if (distance <= 0) throw Error("PDF stage cannot scroll");

        async function runPattern(withPause) {
            stage.scrollTo(0, 0);
            await overlay();
            let requests = 0;
            const onInput = () => { requests++; };
            bridge.addEventListener('input', onInput);
            try {
                const start = performance.now();
                for (let i = 1; i <= 15; i++) {
                    await frame();
                    stage.scrollTop = distance * i / 30;
                }
                if (withPause) {
                    await new Promise(resolve => setTimeout(resolve, pauseMs));
                }
                for (let i = 16; i <= 30; i++) {
                    await frame();
                    stage.scrollTop = distance * i / 30;
                }
                const stopped = performance.now();
                await overlay();
                const ready = performance.now();
                return {
                    scroll_ms: stopped - start,
                    scroll_to_detail_ms: ready - stopped,
                    request_count: requests,
                };
            } finally {
                bridge.removeEventListener('input', onInput);
            }
        }

        const continuous = await runPattern(false);
        const short_pause = await runPattern(true);
        return {pause_ms: pauseMs, continuous, short_pause};
    }""", pause_ms)


def other_document_probe(app, win, other_name):
    """Time opening a second lightweight PDF while an image-heavy viewport render is in flight."""
    from desktop_fixture import expect

    # Trigger a bottom-of-page viewport refinement request on the active heavy PDF.
    issued = win.locator(".pdf-reader").evaluate("""async reader => {
        const stage = reader.querySelector('.pdf-stage');
        const bridge = reader.querySelector('.pdf-region-command');
        stage.scrollTop = 0;
        await new Promise(r => setTimeout(r, 250));
        return await new Promise((resolve, reject) => {
            const timeout = setTimeout(() => reject(Error("No bottom viewport request")), 5000);
            bridge.addEventListener('input', function observe() {
                const [, page, , height, , top, , rows] = bridge.value.split(':').map(Number);
                if (page !== 1 || !top || top + rows !== height) return;
                clearTimeout(timeout);
                bridge.removeEventListener('input', observe);
                resolve(performance.now());
            });
            stage.scrollTop = stage.scrollHeight;
        });
    }""")
    app.page.wait_for_timeout(15)
    started = time.perf_counter()
    app.workspace("Transfer files")
    app.file(other_name).dblclick()
    img = app.page.locator(".desktop-window.app-document.active .pdf-reader .pdf-sheet .pdf-strips img").first
    expect(img).to_have_attribute("alt", f"{other_name} · 1", timeout=30000)
    img.evaluate("img => img.decode()")
    contended_ms = (time.perf_counter() - started) * 1000
    # Close the second document tab/window and return.
    app.page.locator(".desktop-window.app-document.active .window-close").click()
    app.page.locator(".desktop-window.app-document").wait_for(state="detached")
    return dict(issued_ms=issued, other_document_ms=round(contended_ms, 3))


def interrupt_probe(win, action):
    """Time a UI action after a new image-region request, not after its completion."""
    button = (win.get_by_role("button", name="Next page", exact=True)
              if action == "turn" else win.locator(".window-close"))
    return button.evaluate("""async (button, action) => {
        const win = button.closest('.desktop-window');
        const stage = win.querySelector('.pdf-stage');
        const bridge = win.querySelector('.pdf-region-command');
        if (!bridge || stage.scrollHeight <= stage.clientHeight)
            throw Error("A scrollable PDF with viewport refinement is required");
        const issued = await new Promise((resolve, reject) => {
            const timeout = setTimeout(() => reject(Error("No bottom viewport request")), 5000);
            bridge.addEventListener('input', function observe() {
                const [, page, , height, , top, , rows] = bridge.value.split(':').map(Number);
                if (page !== 1 || !top || top + rows !== height) return;
                clearTimeout(timeout);
                bridge.removeEventListener('input', observe);
                resolve(performance.now());
            });
            stage.scrollTop = stage.scrollHeight;
        });
        // Allow the bridge to deliver the command. The worker may still be queued.
        await new Promise(resolve => setTimeout(resolve, 15));
        const started = performance.now();
        button.click();
        while (performance.now() - started < 15000) {
            await new Promise(resolve => requestAnimationFrame(resolve));
            if (action === 'close') {
                if (win.isConnected) continue;
            } else {
                const page = win.querySelector('.pdf-region-page');
                const img = win.querySelector('.pdf-strips img');
                if (page?.textContent !== '2' || !img?.naturalWidth) continue;
                await img.decode();
                if (!img.isConnected) throw Error("Stale page after navigation");
            }
            return {action, dispatch_ms: started - issued, ready_ms: performance.now() - started};
        }
        throw Error("PDF interrupt timed out");
    }""", action)


def cycle(app, name, read, observe_ms, probe_zoom=False, interrupt=None, probe_scroll=False, pause_ms=100, other_name=None):
    app.workspace("Transfer files")
    app.file(name).wait_for()
    app.page.wait_for_timeout(1000)
    before = snapshot(read)
    dimensions, opening = measure(read, lambda: rendered(app, name))
    if opening["inaccessible_samples"] or not opening["webview_count"]:
        raise RuntimeError("Incomplete PDF reader opening measurement")
    after = snapshot(read)
    win = app.page.locator(".desktop-window.app-document.active")
    extra = {}
    if probe_scroll:
        extra["scroll_probe"] = scroll_debounce_probe(app, win, pause_ms=pause_ms)
        if other_name:
            extra["other_document"] = other_document_probe(app, win, other_name)
    elif probe_zoom:
        probe, peak = measure(read, lambda: zoom_probe(app, win))
        if peak["inaccessible_samples"] or not peak["webview_count"]:
            raise RuntimeError("Incomplete PDF zoom measurement")
        extra["zoom_probe"] = dict(probe, measurement=peak)
    else:
        set_zoom(app, win, 400)
    strips = []
    if not (probe_scroll and other_name):
        strips = win.locator(".pdf-sheet .pdf-strips img").evaluate_all("""images => images.map((img, i) => {
            const rect = img.getBoundingClientRect();
            if (i && Math.abs(rect.top - images[i-1].getBoundingClientRect().bottom) > 0.5)
                throw Error("Gap between zoomed PDF strips");
            return [img.naturalWidth, img.naturalHeight];
        })""")
    if probe_zoom:
        set_zoom(app, win, 100)
        win.locator(".pdf-sheet img.pdf-detail").wait_for(state="detached", timeout=10000)
    if interrupt:
        extra["interrupt"] = interrupt_probe(win, interrupt)
    if interrupt == "close":
        close_ms = extra["interrupt"]["ready_ms"]
    elif probe_scroll and other_name:
        close_ms = 0.0
    else:
        started = time.perf_counter_ns()
        win.locator(".window-close").click()
        app.page.locator(".desktop-window.app-document").wait_for(state="detached")
        close_ms = (time.perf_counter_ns() - started) / 1_000_000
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
    return dict(**extra, before=before, opening=opening, rendered_pixels=dimensions, rendered=after, zoom_400_strips=strips,
                close_ms=round(close_ms, 3), closed=immediate,
                after_close=samples, recovery=recovery(before, opening, samples))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="Arcnix executable (default: workspace debug build)")
    parser.add_argument("--cycles", type=int, default=1, help="Opens in the same desktop process")
    parser.add_argument("--observe-ms", type=int, default=10000, help="Post-close observation window")
    parser.add_argument("--image-width-pt", type=int, default=720, choices=[720, 1000],
                        help="Width of the 4K image on the page in PDF points")
    probes = parser.add_mutually_exclusive_group()
    probes.add_argument("--interrupt", choices=["turn", "close"],
                        help="Turn or close just after requesting an image-heavy viewport")
    probes.add_argument("--probe-zoom", action="store_true", help="Sample zoomed text and scroll to the final detail")
    probes.add_argument("--probe-scroll", action="store_true",
                        help="Compare continuous vs short-pause scrolling and cross-document wait")
    parser.add_argument("--pause-ms", type=int, default=100,
                        help="Mid-scroll pause duration in ms for --probe-scroll")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if args.cycles < 1 or args.observe_ms < 1000 or args.pause_ms < 1:
        parser.error("Use at least one cycle, 1000 ms post-close observation, and positive pause-ms")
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
        report["fixture"] = fixture(pdf, width=args.image_width_pt, second_page=bool(args.interrupt))
        report["fixture"].pop("path")
        other_name = None
        if args.probe_scroll:
            other = peer.root / "other-doc.pdf"
            report["other_fixture"] = light_fixture(other)
            report["other_fixture"].pop("path")
            other_name = other.name
        print(f"PDF metrics directory: {out}", flush=True, file=sys.stderr)
        config = peer.config([peer.profile("PDF metrics")], out)
        with Desktop(out / "app", config, binary=binary) as app:
            app.connect()
            report.update(pid=app.process.pid, webview=app.browser.version)
            read = working_set(app.process.pid)
            try:
                for _ in range(args.cycles):
                    report["cycles"].append(cycle(app, pdf.name, read, args.observe_ms,
                                                  args.probe_zoom, args.interrupt,
                                                  args.probe_scroll, args.pause_ms, other_name))
            finally:
                dest = args.output or (out / "results.json")
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"report": str(args.output or (out / "results.json")), "cycles": len(report["cycles"])}))


if __name__ == "__main__":
    main()
