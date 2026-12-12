"""Measure Code Editor in an isolated Windows desktop with loopback SFTP."""
import argparse
import hashlib
import json
import platform
import statistics
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

INTERVAL_MS = 10
PHASES = ("first", "reopen")
SAMPLED = {"sampled_peak_bytes": 0, "webview_peak_bytes": 2, "tree_peak_bytes": 3}
PEAKS = (*SAMPLED, "process_peak_bytes")
SOURCE = b"arcnix_probe = 1\n"


def working_set(pid):
    """Sample descendants of this isolated host only, never unrelated browsers."""
    import psutil

    host = psutil.Process(pid)

    def read(*, webview_pids=None):
        webview = tree = count = missed = 0
        for child in host.children(recursive=True):
            try:
                is_webview = child.name().lower() == "msedgewebview2.exe"
                size = child.memory_info().rss
            except psutil.NoSuchProcess:
                continue
            except psutil.AccessDenied:
                missed += 1
                continue
            tree += size
            if is_webview:
                webview += size
                count += 1
                if webview_pids is not None:
                    webview_pids.append(child.pid)
        info = host.memory_info()
        return info.rss, info.peak_wset, webview, tree + info.rss, count, missed

    return read


def phase_metrics(samples, started, ended):
    """Preserve boundary-inclusive peaks and expose fully in-phase samples separately."""
    rows = [row for _, _, row in samples]
    interior = [(begin, end, row) for begin, end, row in samples[1:-1] if started <= begin <= end <= ended]
    midpoints = [started, *((begin + end) // 2 for begin, end, _ in interior), ended]
    gap = max(right - left for left, right in zip(midpoints, midpoints[1:]))
    return {
        "ready_ms": round((ended - started) / 1_000_000, 3),
        "baseline_bytes": rows[0][0],
        **{key: max(row[column] for row in rows) for key, column in SAMPLED.items()},
        "webview_count": max(row[4] for row in rows),
        "inaccessible_samples": sum(row[5] > 0 for row in rows),
        "process_peak_bytes": rows[-1][1],
        "samples": len(rows),
        "in_phase_samples": len(interior),
        "max_gap_ms": round(gap / 1_000_000, 3),
        "in_phase_peaks": {
            key: max((row[column] for _, _, row in interior), default=None)
            for key, column in SAMPLED.items()
        },
    }


def measure(read, open_editor):
    stop = threading.Event()

    def capture():
        before = time.perf_counter_ns()
        row = read()
        return before, time.perf_counter_ns(), row

    samples = [capture()]

    def sample():
        while not stop.wait(INTERVAL_MS / 1000):
            samples.append(capture())

    with ThreadPoolExecutor(max_workers=1) as pool:
        monitor = pool.submit(sample)
        try:
            started = time.perf_counter_ns()
            editor = open_editor()
            ended = time.perf_counter_ns()
        finally:
            stop.set()
        monitor.result()
    samples.append(capture())
    return editor, phase_metrics(samples, started, ended)


def open_file(app, row):
    row.dblclick()
    code = app.code(poll_ms=INTERVAL_MS)
    # Prove that the requested document renders and accepts a real edit.
    rendered = """text => Array.from(document.querySelectorAll('.monaco-editor .view-line'))
        .some(line => line.getClientRects().length && line.textContent.includes(text))"""
    code.wait_for_function(rendered, arg="arcnix_probe", timeout=30000)
    area = code.locator(".monaco-editor:visible textarea.inputarea").first
    area.press("Control+Home")
    code.keyboard.insert_text("ready_")
    code.wait_for_function(rendered, arg="ready_arcnix_probe")
    return code


def close_editor(app):
    host = app.page.locator(".app-code .desktop-window-titlebar")
    host.get_by_role("button", name="Close application", exact=True).click()
    app.page.locator(".app-code .editor-discard").get_by_role(
        "button", name="Discard changes", exact=True).click()
    host.wait_for(state="detached")


def snapshot(app, read):
    pids = []
    host, _, webview, tree, count, missed = read(webview_pids=pids)
    if missed or not count:
        raise RuntimeError("Incomplete process tree during editor lifetime snapshot")
    pages = [page for context in app.browser.contexts for page in context.pages if not page.is_closed()]
    return {
        "host_bytes": host, "webview_bytes": webview, "tree_bytes": tree,
        "webview_count": count, "webview_pids": sorted(pids),
        "pages": len(pages),
        "editor_pages": sum(page.url.startswith("http://arcnixcode.localhost/") for page in pages),
    }


def difference(after, before):
    return {key: after[key] - before[key] for key in ("host_bytes", "webview_bytes", "tree_bytes")}


def editor_cycles(app, probe, read, *, cycles=None, idle_ms=1000):
    result = {}
    history = []
    for index in range(cycles or len(PHASES)):
        app.workspace("Transfer files")
        row = app.file(probe.name)
        row.wait_for()
        if cycles and not history:
            app.page.wait_for_timeout(idle_ms)
            result["initial_idle"] = snapshot(app, read)

        code, opening = measure(read, lambda: open_file(app, row))
        if index < len(PHASES):
            result[PHASES[index]] = opening
        if not opening["webview_count"] or opening["inaccessible_samples"]:
            raise RuntimeError(f"Incomplete process tree measurement during open {index + 1}")
        if cycles:
            ready = snapshot(app, read)
        close_editor(app)
        if cycles:
            closed = snapshot(app, read)
            app.workspace("Transfer files")
            row.wait_for()
            app.page.wait_for_timeout(idle_ms)
            idle = snapshot(app, read)
            first_idle = history[0]["idle"] if history else idle
            history.append({
                "cycle": index + 1, "opening": opening,
                "ready": ready, "closed": closed, "idle": idle,
                "editor_page_closed": code.is_closed(),
                "released": difference(ready, idle),
                "from_initial_idle": difference(idle, result["initial_idle"]),
                "from_first_close": difference(idle, first_idle),
            })
        # Never mistake the previous editor page for a newly opened one.
        if not code.is_closed():
            code.wait_for_event("close", timeout=10000)
        if probe.read_bytes() != SOURCE:
            raise RuntimeError("The input file changed during the benchmark")
    if history:
        result["cycles"] = history
    return result


def run(out, binary, **settings):
    from desktop_fixture import Desktop, Peer

    with Peer(out / "ssh") as peer:
        probe = peer.root / "editor_probe.py"
        probe.write_bytes(SOURCE)
        config = peer.config([peer.profile("Editor metrics")], out,
                             file_associations={"py": {"default": "code"}})
        with Desktop(out / "app", config, binary=binary) as app:
            app.connect()
            result = {"pid": app.process.pid, "webview": app.browser.version}
            result.update(editor_cycles(app, probe, working_set(app.process.pid), **settings))
            return result


def artifact(path):
    path = path.resolve(strict=True)
    with path.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    return {"path": str(path), "bytes": path.stat().st_size, "sha256": digest}


def spread(values):
    center = statistics.median(values)
    return {"min": min(values), "max": max(values), "median": center,
            "mad": statistics.median(abs(value - center) for value in values)}


def summarize(result):
    runs = result["runs"]
    result["medians"] = {}
    result["peak_spread"] = {}
    for phase in PHASES:
        rows = [run[phase] for run in runs]
        result["medians"][phase] = {
            key: statistics.median(row[key] for row in rows)
            for key in ("ready_ms", "baseline_bytes", *PEAKS)
        }
        result["peak_spread"][phase] = {
            key: spread([row[key] for row in rows]) for key in PEAKS
        }


def benchmark(builds, rounds, out, **settings):
    order = []
    for index in range(rounds):
        sequence = list(builds)
        if index % 2:
            sequence.reverse()
        order.append("".join(sequence))
        for position, label in enumerate(sequence, 1):
            path, result = builds[label]
            sample = run(out / f"round-{index + 1}-{label}", path, **settings)
            sample.update(round=index + 1, position=position, build=label)
            result.setdefault("runs", []).append(sample)
    for _, result in builds.values():
        summarize(result)
    return order


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="Arcnix executable (default: workspace debug build)")
    parser.add_argument("--package", type=Path, help="Optional final installer or portable archive to measure")
    parser.add_argument("--compare-binary", type=Path, help="Alternate which build starts each round")
    parser.add_argument("--compare-package", type=Path, help="Package for the second build")
    parser.add_argument("--runs", type=int, default=3, help="Rounds per build (use an even number for balanced order)")
    parser.add_argument("--cycles", type=int, help="Track this many open/close cycles in each host (minimum 2)")
    parser.add_argument("--idle-ms", type=int, help="Idle wait before the first open and after every close (default 1000 ms)")
    parser.add_argument("--output", type=Path, help="New JSON report path (default: inside the run directory)")
    args = parser.parse_args()
    if args.compare_package and not args.compare_binary:
        parser.error("--compare-package requires --compare-binary")
    if args.runs < 1:
        parser.error("--runs must be positive")
    if args.cycles is not None and args.cycles < 2:
        parser.error("--cycles must be at least 2")
    if args.idle_ms is not None and (not args.cycles or args.idle_ms < 1):
        parser.error("--idle-ms requires --cycles and a positive wait")
    if sys.platform != "win32":
        parser.error("Interactive Windows desktop required")

    from desktop_fixture import ROOT, executable

    out = ROOT / "artifacts/editor-metrics" / str(time.time_ns())
    output = args.output or out / "results.json"
    if output.exists():
        parser.error(f"Output already exists: {output}")
    binary = (args.binary or executable()).resolve()
    report = {
        "system": platform.platform(), "python": platform.python_version(),
        "binary": artifact(binary), "package": artifact(args.package) if args.package else None,
        "artifacts": str(out), "sampling_pause_ms": INTERVAL_MS,
        "scope": "Working sets of the host, its WebView2 descendants and the whole tree. Shared pages may count multiple times. Process peak is cumulative for the host.",
        "timing": "Remote file double-click through visible inserted text. Reopen uses the same host.",
    }
    builds = {"A": (binary, report)}
    if args.compare_binary:
        other = args.compare_binary.resolve()
        report["comparison"] = {
            "binary": artifact(other),
            "package": artifact(args.compare_package) if args.compare_package else None,
        }
        builds["B"] = (other, report["comparison"])
    settings = {}
    if args.cycles:
        settings = {"cycles": args.cycles, "idle_ms": args.idle_ms or 1000}
        report["retention"] = settings
    report["order"] = benchmark(builds, args.runs, out, **settings)
    output.parent.mkdir(parents=True, exist_ok=True)
    with output.open("x", encoding="utf-8") as stream:
        json.dump(report, stream, indent=2)
        stream.write("\n")
    print(json.dumps({"report": str(output.resolve()), "medians": [r["medians"] for _, r in builds.values()]}))


if __name__ == "__main__":
    main()
