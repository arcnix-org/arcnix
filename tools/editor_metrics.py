"""Measure Code Editor in an isolated Windows desktop with loopback SFTP."""
import argparse
import ctypes
import hashlib
import json
import platform
import statistics
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path

INTERVAL_MS = 10
SOURCE = b"arcnix_probe = 1\n"


@contextmanager
def working_set(pid):
    """Return current and process-lifetime peak bytes for one owned process."""
    from ctypes import wintypes

    class Counters(ctypes.Structure):
        _fields_ = [
            ("cb", wintypes.DWORD), ("faults", wintypes.DWORD),
            ("peak", ctypes.c_size_t), ("current", ctypes.c_size_t),
            ("quota_and_pagefile", ctypes.c_size_t * 6),
        ]

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel.OpenProcess.restype = wintypes.HANDLE
    kernel.CloseHandle.argtypes = [wintypes.HANDLE]
    memory = kernel.K32GetProcessMemoryInfo
    memory.argtypes = [wintypes.HANDLE, ctypes.POINTER(Counters), wintypes.DWORD]
    memory.restype = wintypes.BOOL
    handle = kernel.OpenProcess(0x0400 | 0x0010, False, pid)  # QUERY_INFORMATION | VM_READ
    if not handle:
        raise ctypes.WinError(ctypes.get_last_error())

    def read():
        counters = Counters(cb=ctypes.sizeof(Counters))
        if not memory(handle, ctypes.byref(counters), counters.cb):
            raise ctypes.WinError(ctypes.get_last_error())
        return counters.current, counters.peak

    try:
        yield read
    finally:
        kernel.CloseHandle(handle)


def measure(read, open_editor):
    stop = threading.Event()
    samples = [read()]

    def sample():
        while not stop.wait(INTERVAL_MS / 1000):
            samples.append(read())

    with ThreadPoolExecutor(max_workers=1) as pool:
        monitor = pool.submit(sample)
        try:
            started = time.perf_counter_ns()
            editor = open_editor()
            elapsed = time.perf_counter_ns() - started
        finally:
            stop.set()
        monitor.result()
    samples.append(read())
    return editor, {
        "ready_ms": round(elapsed / 1_000_000, 3),
        "baseline_bytes": samples[0][0],
        "sampled_peak_bytes": max(current for current, _ in samples),
        "process_peak_bytes": samples[-1][1],
        "samples": len(samples),
    }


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


def close_editor(app, code):
    host = app.page.locator(".app-code .desktop-window-titlebar")
    host.get_by_role("button", name="Close application", exact=True).click()
    app.page.locator(".app-code .editor-discard").get_by_role(
        "button", name="Discard changes", exact=True).click()
    host.wait_for(state="detached")
    if not code.is_closed():
        code.wait_for_event("close", timeout=10000)


def run(out, binary):
    from desktop_fixture import Desktop, Peer

    with Peer(out / "ssh") as peer:
        probe = peer.root / "editor_probe.py"
        probe.write_bytes(SOURCE)
        config = peer.config([peer.profile("Editor metrics")], out,
                             file_associations={"py": {"default": "code"}})
        with Desktop(out / "app", config, binary=binary) as app:
            app.connect()
            result = {"pid": app.process.pid, "webview": app.browser.version}
            with working_set(app.process.pid) as read:
                for phase in ("first", "reopen"):
                    app.workspace("Transfer files")
                    row = app.file(probe.name)
                    row.wait_for()
                    code, result[phase] = measure(read, lambda: open_file(app, row))
                    close_editor(app, code)
                    if probe.read_bytes() != SOURCE:
                        raise RuntimeError("The input file changed during the benchmark")
            return result


def artifact(path):
    path = path.resolve(strict=True)
    with path.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    return {"path": str(path), "bytes": path.stat().st_size, "sha256": digest}


def medians(runs):
    return {phase: {key: statistics.median(row[phase][key] for row in runs)
                    for key in ("ready_ms", "baseline_bytes", "sampled_peak_bytes", "process_peak_bytes")}
            for phase in ("first", "reopen")}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="Arcnix executable (default: workspace debug build)")
    parser.add_argument("--package", type=Path, help="Optional final installer or portable archive to measure")
    parser.add_argument("--runs", type=int, default=3, help="Fresh desktop sessions, each with two opens")
    parser.add_argument("--output", type=Path, help="New JSON report path (default: inside the run directory)")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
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
        "artifacts": str(out), "sample_interval_ms": INTERVAL_MS,
        "scope": "Arcnix host PID only, excluding WebView2 children. Process peak is cumulative since launch.",
        "timing": "Remote file double-click through visible inserted text. Reopen uses the same host.",
    }
    runs = [run(out / f"run-{index + 1}", binary) for index in range(args.runs)]
    report.update(runs=runs, medians=medians(runs))
    output.parent.mkdir(parents=True, exist_ok=True)
    with output.open("x", encoding="utf-8") as stream:
        json.dump(report, stream, indent=2)
        stream.write("\n")
    print(json.dumps({"report": str(output.resolve()), "medians": report["medians"]}))


if __name__ == "__main__":
    main()
