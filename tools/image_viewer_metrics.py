"""Measure raster switching, decode limits, and WebView2 subprocess memory in an isolated Windows SFTP desktop."""
import argparse
import json
import time
from collections import defaultdict
from pathlib import Path

from editor_metrics import INTERVAL_MS, artifact, measure, working_set

DEFAULT_MODES = ("baseline", "single-window", "multi-window")
DEFAULT_IDLE_DELAYS = (1, 5, 15, 30)


def classify_webview(cmdline):
    """Map an msedgewebview2.exe command line to its Chromium process role."""
    role = "browser"
    utility = None
    for arg in cmdline or ():
        if arg.startswith("--type="):
            role = arg.split("=", 1)[1] or "unknown"
        elif arg.startswith("--utility-sub-type="):
            utility = arg.split("=", 1)[1]
    if role == "utility" and utility:
        return f"utility:{utility.split('.')[-1]}"
    return role


def snapshot_subprocesses(pid):
    """Record host RSS and per-role WebView2 working sets for this isolated tree."""
    import psutil

    host = psutil.Process(pid)
    processes = []
    by_role = defaultdict(int)
    webview = tree = missed = 0
    for child in host.children(recursive=True):
        try:
            name = child.name().lower()
            size = child.memory_info().rss
            cmdline = child.cmdline() if name == "msedgewebview2.exe" else ()
        except psutil.NoSuchProcess:
            continue
        except psutil.AccessDenied:
            missed += 1
            continue
        tree += size
        if name == "msedgewebview2.exe":
            role = classify_webview(cmdline)
            webview += size
            by_role[role] += size
            processes.append(dict(pid=child.pid, role=role, rss_bytes=size))
    if missed or not processes:
        raise RuntimeError("Incomplete process tree")
    host_bytes = host.memory_info().rss
    processes.sort(key=lambda item: (item["role"], item["pid"]))
    return dict(
        host_bytes=host_bytes,
        webview_bytes=webview,
        tree_bytes=tree + host_bytes,
        webview_count=len(processes),
        by_role=dict(sorted(by_role.items())),
        processes=processes,
    )


def sample_idle(app, pid, delays):
    """Capture subprocess working sets at cumulative idle delays (in seconds)."""
    samples = {}
    elapsed = 0.0
    for delay in sorted(set(delays)):
        wait_ms = max(0, round((delay - elapsed) * 1000))
        if wait_ms:
            app.page.wait_for_timeout(wait_ms)
        elapsed = delay
        samples[f"{delay:g}s"] = snapshot_subprocesses(pid)
    return samples


def summarize_growth(snapshots):
    """Compare first and last round snapshots to detect monotonic memory growth."""
    if not snapshots:
        return {}
    first, last = snapshots[0], snapshots[-1]
    roles = sorted({role for snap in snapshots for role in snap.get("by_role", {})})
    series = {
        key: [snap[key] for snap in snapshots]
        for key in ("host_bytes", "webview_bytes", "tree_bytes")
    }
    return dict(
        rounds=len(snapshots),
        deltas={key: last[key] - first[key] for key in series},
        monotonic_increase={
            key: len(values) >= 2 and all(b > a for a, b in zip(values, values[1:]))
            for key, values in series.items()
        },
        role_deltas={
            role: last.get("by_role", {}).get(role, 0) - first.get("by_role", {}).get(role, 0)
            for role in roles
        },
    )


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


def _viewer_helpers(app):
    from desktop_fixture import expect

    window = app.page.locator(".desktop-window.app-image.active")
    viewer = window.locator(".image-viewer")
    image = viewer.locator("img")
    advance = viewer.get_by_role("button", name="Next image").click
    retreat = viewer.get_by_role("button", name="Previous image").click

    def show(name, action):
        action()
        expect(image).to_have_attribute("alt", name, timeout=35000)
        return image.evaluate("""async img => {
            await img.decode();
            if (!new URL(img.src).pathname.startsWith('/image/')) throw Error('Missing host asset');
            return img.src;
        }""")

    def rejected(message, step=advance):
        step()
        expect(viewer.locator(".viewer-placeholder")).to_contain_text(message, timeout=35000)
        expect(image).to_have_count(0)

    def expired(url):
        result = app.page.evaluate("""async url => {
            const response = await fetch(url, {cache:'no-store'});
            return [response.status, (await response.arrayBuffer()).byteLength];
        }""", url)
        if result != [404, 0]:
            raise RuntimeError(f"Expected expired preview, got {result}")

    return window, viewer, show, rejected, expired, advance, retreat


def run_baseline(app, idle_delays):
    """Measure idle subprocess working sets without ever opening the image viewer."""
    app.workspace("Transfer files")
    app.file("01-8k.png").wait_for()
    return dict(
        initial=snapshot_subprocesses(app.process.pid),
        idle=sample_idle(app, app.process.pid, idle_delays),
    )


def run_single_window(app, read, cycles, idle_delays):
    """Keep one image viewer window open across multiple switching rounds, then close it."""
    from desktop_fixture import expect

    app.workspace("Transfer files")
    first = app.file("01-8k.png")
    first.wait_for()
    before = snapshot_subprocesses(app.process.pid)
    window, viewer, show, rejected, expired, advance, retreat = _viewer_helpers(app)
    rounds = []
    last_src = None
    for index in range(cycles):
        if index == 0:
            src, opening = measure(read, lambda: show("01-8k.png", first.dblclick))
        else:
            # Step back across the two rejected entries to reopen 01-8k.png in the same window.
            rejected("Animation too large", step=retreat)
            rejected("Image too large", step=retreat)
            src, opening = measure(read, lambda: show("01-8k.png", retreat))
        expect(viewer.locator(".viewer-status")).to_contain_text("1 / 4")
        _, png = measure(read, lambda: rejected("Image too large"))
        expired(src)
        _, gif = measure(read, lambda: rejected("Animation too large"))
        last_src, recovery = measure(read, lambda: show("04-small.gif", advance))
        end_snap = snapshot_subprocesses(app.process.pid)
        rounds.append(dict(
            opening=opening,
            rejected_png=png,
            rejected_gif=gif,
            recovery=recovery,
            end_of_round=end_snap,
        ))
    window.locator(".window-close").click()
    window.wait_for(state="detached")
    expired(last_src)
    after_close = sample_idle(app, app.process.pid, idle_delays)
    return dict(
        before=before,
        rounds=rounds,
        growth=summarize_growth([r["end_of_round"] for r in rounds]),
        after_close=after_close,
    )


def cycle(app, read, idle_delays=(1,)):
    from desktop_fixture import expect

    app.workspace("Transfer files")
    first = app.file("01-8k.png")
    first.wait_for()
    window, viewer, show, rejected, expired, advance, _ = _viewer_helpers(app)

    src, opening = measure(read, lambda: show("01-8k.png", first.dblclick))
    expect(viewer.locator(".viewer-status")).to_contain_text("1 / 4")
    _, png = measure(read, lambda: rejected("Image too large"))
    expired(src)
    _, gif = measure(read, lambda: rejected("Animation too large"))
    src, recovery = measure(read, lambda: show("04-small.gif", advance))
    window.locator(".window-close").click()
    window.wait_for(state="detached")
    expired(src)
    after_close = sample_idle(app, app.process.pid, idle_delays)
    first_delay = f"{min(idle_delays):g}s"
    first_snap = after_close[first_delay]
    return dict(
        opening=opening,
        rejected_png=png,
        rejected_gif=gif,
        recovery=recovery,
        after_close_1s=dict(
            host_bytes=first_snap["host_bytes"],
            webview_bytes=first_snap["webview_bytes"],
            tree_bytes=first_snap["tree_bytes"],
        ),
        after_close=after_close,
    )


def parse_delays(raw):
    values = tuple(float(part.strip()) for part in raw.split(",") if part.strip())
    if not values or any(v < 0 for v in values):
        raise argparse.ArgumentTypeError("Idle delays must be non-negative numbers")
    return tuple(sorted(set(values)))


def parse_modes(raw):
    if raw == "all":
        return DEFAULT_MODES
    modes = tuple(part.strip() for part in raw.split(",") if part.strip())
    if not modes or any(mode not in DEFAULT_MODES for mode in modes):
        raise argparse.ArgumentTypeError(f"Choose 'all' or a subset of {', '.join(DEFAULT_MODES)}")
    return modes


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--cycles", type=int, default=3)
    parser.add_argument("--modes", type=parse_modes, default=DEFAULT_MODES)
    parser.add_argument("--idle-delays", type=parse_delays, default=DEFAULT_IDLE_DELAYS)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if args.cycles < 1:
        parser.error("Use at least one cycle")
    from desktop_fixture import Desktop, Peer, ROOT, executable

    out = ROOT / "artifacts/image-viewer-metrics" / str(time.time_ns())
    binary = (args.binary or executable()).resolve(strict=True)
    report = dict(
        binary=artifact(binary),
        sampling_pause_ms=INTERVAL_MS,
        idle_delays_s=list(args.idle_delays),
        scenarios={},
    )
    with Peer(out / "peer", browser_web=False) as peer:
        folder = peer.root / "Pictures"
        fixtures(folder)
        report["files"] = {p.name: artifact(p) for p in sorted(folder.iterdir()) if p.is_file()}
        profile = {**peer.profile("Pictures"), "initial_remote_path": "/Pictures"}
        for mode in args.modes:
            with Desktop(out / f"app-{mode}", peer.config([profile], out), binary=binary) as app:
                app.connect()
                read = working_set(app.process.pid)
                entry = dict(pid=app.process.pid, webview=app.browser.version)
                if mode == "baseline":
                    entry.update(run_baseline(app, args.idle_delays))
                elif mode == "single-window":
                    entry.update(run_single_window(app, read, args.cycles, args.idle_delays))
                elif mode == "multi-window":
                    rounds = [cycle(app, read, args.idle_delays) for _ in range(args.cycles)]
                    last_key = f"{max(args.idle_delays):g}s"
                    entry.update(
                        cycles=rounds,
                        growth=summarize_growth([r["after_close"][last_key] for r in rounds]),
                    )
                report["scenarios"][mode] = entry
                dest = args.output or (out / "results.json")
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(args.output or (out / "results.json"))


if __name__ == "__main__":
    main()
