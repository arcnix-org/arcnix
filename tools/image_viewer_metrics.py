"""Measure raster switching and decode limits in an isolated Windows SFTP desktop."""
import argparse
import json
import time
from pathlib import Path

from editor_metrics import INTERVAL_MS, artifact, measure, working_set


def fixtures(folder):
    from PIL import Image

    folder.mkdir(exist_ok=True)
    Image.new("RGB", (7680, 4320), "teal").save(folder / "01-8k.png")
    Image.new("1", (8192, 8192)).save(folder / "02-large.png")
    # Three distinct frames with tiny update rectangles on a large canvas.
    frames = [Image.new("P", (16, 16), i) for i in range(3)]
    for frame in frames:
        frame.putpalette([0, 0, 0, 255, 0, 0, 0, 255, 0])
    for name, width, height in (("03-large.gif", 8192, 4096), ("04-small.gif", 16, 16)):
        path = folder / name
        frames[0].save(path, save_all=True, append_images=frames[1:], duration=200, loop=0)
        with path.open("r+b") as stream:
            stream.seek(6)
            stream.write(width.to_bytes(2, "little") + height.to_bytes(2, "little"))


def cycle(app, read):
    from desktop_fixture import expect

    app.workspace("Transfer files")
    first = app.file("01-8k.png")
    first.wait_for()
    window = app.page.locator(".desktop-window.app-image.active")
    viewer = window.locator(".image-viewer")
    image = viewer.locator("img")
    advance = viewer.get_by_role("button", name="Next image").click

    def show(name, action):
        action()
        expect(image).to_have_attribute("alt", name, timeout=35000)
        return image.evaluate("""async img => {
            await img.decode();
            if (!new URL(img.src).pathname.startsWith('/image/')) throw Error('Missing host asset');
            return img.src;
        }""")

    def rejected(message):
        advance()
        expect(viewer.locator(".viewer-placeholder")).to_contain_text(message, timeout=35000)
        expect(image).to_have_count(0)

    def expired(url):
        result = app.page.evaluate("""async url => {
            const response = await fetch(url, {cache:'no-store'});
            return [response.status, (await response.arrayBuffer()).byteLength];
        }""", url)
        if result != [404, 0]:
            raise RuntimeError(f"Expected expired preview, got {result}")

    src, opening = measure(read, lambda: show("01-8k.png", first.dblclick))
    expect(viewer.locator(".viewer-status")).to_contain_text("1 / 4")
    _, png = measure(read, lambda: rejected("Image too large"))
    expired(src)
    _, gif = measure(read, lambda: rejected("Animation too large"))
    src, recovery = measure(read, lambda: show("04-small.gif", advance))
    window.locator(".window-close").click()
    window.wait_for(state="detached")
    expired(src)
    app.page.wait_for_timeout(1000)
    host, _, webview, tree, count, missed = read()
    if missed or not count:
        raise RuntimeError("Incomplete process tree")
    return dict(opening=opening, rejected_png=png, rejected_gif=gif, recovery=recovery,
                after_close_1s=dict(host_bytes=host, webview_bytes=webview, tree_bytes=tree))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--cycles", type=int, default=2)
    args = parser.parse_args()
    if args.cycles < 1:
        parser.error("Use at least one cycle")
    from desktop_fixture import Desktop, Peer, ROOT, executable

    out = ROOT / "artifacts/image-viewer-metrics" / str(time.time_ns())
    binary = (args.binary or executable()).resolve(strict=True)
    report = dict(binary=artifact(binary), sampling_pause_ms=INTERVAL_MS, cycles=[])
    with Peer(out / "peer", browser_web=False) as peer:
        folder = peer.root / "Pictures"
        fixtures(folder)
        report["files"] = {p.name: artifact(p) for p in sorted(folder.iterdir()) if p.is_file()}
        profile = {**peer.profile("Pictures"), "initial_remote_path": "/Pictures"}
        with Desktop(out / "app", peer.config([profile], out), binary=binary) as app:
            app.connect()
            report.update(pid=app.process.pid, webview=app.browser.version)
            read = working_set(app.process.pid)
            for _ in range(args.cycles):
                report["cycles"].append(cycle(app, read))
                (out / "results.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(out / "results.json")


if __name__ == "__main__":
    main()
