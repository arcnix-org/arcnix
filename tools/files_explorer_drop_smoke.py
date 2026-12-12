"""Exercise a real Windows Explorer drop from Files using an isolated SFTP peer."""
import argparse
import ctypes
import json
from ctypes import wintypes
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import uuid


def read_events(probe):
    trace = probe / 'events.jsonl'
    if not trace.exists():
        return []
    return [json.loads(line) for line in trace.read_text(encoding='utf-8').splitlines()]


def read_peak(events):
    active = set()
    peak = 0
    for event in events:
        stream = (event['handle'], event['name'])
        if event['event'] == 'start':
            if stream in active:
                raise AssertionError('Duplicate SFTP read start')
            active.add(stream)
            peak = max(peak, len(active))
        elif event['event'] == 'end' and stream in active:
            active.remove(stream)
        else:
            raise AssertionError('Unmatched SFTP read event')
    if active:
        raise AssertionError(f'SFTP reads still active: {active}')
    return peak


def staging_directory(root, unique_name):
    # Only inspect the exact per-run file under the first drag slot. Never
    # modify the OS temporary directory or remove another process's files.
    return next((folder for folder in root.glob('.tmp*')
                 if (folder / '0' / unique_name).is_file()), None)


def window_info(hwnd):
    user32 = ctypes.windll.user32
    title = ctypes.create_unicode_buffer(1024)
    kind = ctypes.create_unicode_buffer(256)
    user32.GetWindowTextW(hwnd, title, len(title))
    user32.GetClassNameW(hwnd, kind, len(kind))
    return kind.value, title.value


def windows_matching(matches):
    user32 = ctypes.windll.user32
    found = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def find(hwnd, _):
        if matches(hwnd, *window_info(hwnd)):
            found.append(hwnd)
        return True

    user32.EnumWindows(find, 0)
    return found


def drag(start, end, shell, target, *, cancel=False, via=None, copy=False):
    user32 = ctypes.windll.user32

    def root(point):
        return user32.GetAncestor(user32.WindowFromPoint(wintypes.POINT(*point)), 2)

    def check():
        if user32.GetForegroundWindow() not in (shell, target) or root(end) != target:
            raise RuntimeError("Another window intervened. Aborting the fixture gesture.")

    origin = start
    check()
    if any(user32.GetAsyncKeyState(key) < 0 for key in (1, 2, 0x10, 0x11, 0x12, 0x1B)):
        raise RuntimeError("Release the mouse and modifier keys before running this interactive fixture")
    assert root(start) == shell
    assert user32.SetCursorPos(*start)
    time.sleep(.15)
    check()
    assert root(start) == shell
    if copy:
        user32.keybd_event(0x11, 0, 0, 0)
    user32.mouse_event(2, 0, 0, 0, 0)
    try:
        for destination in ([via, end] if via else [end]):
            for step in range(1, 31):
                point = [round(a + (b - a) * step / 30) for a, b in zip(start, destination)]
                check()
                assert user32.SetCursorPos(*point)
                time.sleep(.025)
            start = destination
            time.sleep(.25)
        check()
        current = wintypes.POINT()
        if not user32.GetCursorPos(ctypes.byref(current)) or (current.x, current.y) != tuple(end):
            raise RuntimeError("Pointer moved outside the fixture gesture")
        if cancel:
            user32.keybd_event(0x1B, 0, 0, 0)
            try:
                time.sleep(.15)
            finally:
                user32.keybd_event(0x1B, 0, 2, 0)
            time.sleep(.2)
    except BaseException:
        # Return to our own window before releasing the button.
        if root(origin) == shell:
            user32.SetCursorPos(*origin)
        raise
    finally:
        released = time.monotonic_ns()
        user32.mouse_event(4, 0, 0, 0, 0)
        if copy:
            user32.keybd_event(0x11, 0, 2, 0)
    return released


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, help='Arcnix executable (default: workspace debug build)')
    args = parser.parse_args()
    if sys.platform != "win32":
        parser.error("An interactive Windows desktop is required")
    if not __debug__:
        parser.error('This interactive test requires assertions')
    from desktop_fixture import Desktop, Peer, ROOT, eventually, executable, expect
    from windows_shortcuts_smoke import window_process

    user32 = ctypes.windll.user32
    ctypes.windll.shcore.SetProcessDpiAwareness(2)
    user32.SetWindowPos.argtypes = [wintypes.HWND, wintypes.HWND, ctypes.c_int, ctypes.c_int,
                                    ctypes.c_int, ctypes.c_int, wintypes.UINT]
    user32.WindowFromPoint.argtypes = [wintypes.POINT]
    user32.WindowFromPoint.restype = wintypes.HWND
    user32.GetAncestor.argtypes = [wintypes.HWND, wintypes.UINT]
    user32.GetAncestor.restype = wintypes.HWND
    user32.GetForegroundWindow.restype = wintypes.HWND
    user32.GetAsyncKeyState.restype = ctypes.c_short
    user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    binary = (args.binary or executable()).resolve(strict=True)
    screen = wintypes.RECT()
    assert user32.SystemParametersInfoW(48, 0, ctypes.byref(screen), 0)
    width = min(1560, screen.right - screen.left)
    height = min(850, screen.bottom - screen.top)
    left, top = screen.right - width, screen.top
    app_width = width * 3 // 5

    out = ROOT / 'artifacts' / f'files-explorer-drop-{time.time_ns()}'
    local = out / 'local'
    local.mkdir(parents=True)
    destination = out / f'Arcnix-drop-{time.time_ns()}'
    destination.mkdir()
    token = uuid.uuid4().hex[:12]
    name = f'dragged-文件-{token}.yml'
    payload = bytes(range(256)) * (9 * 1024 * 1024 // 256 + 1)
    other = f'second-文件-{token}.txt'
    normal = 'ordinary-download.bin'
    measurements = {}
    files = {name: payload, other: b'second remote file'}
    original_cursor = wintypes.POINT()
    user32.GetCursorPos(ctypes.byref(original_cursor))
    previous = set(windows_matching(lambda _, kind, title: kind == 'CabinetWClass'))

    def owned(hwnd, kind, title):
        return (hwnd not in previous and kind == 'CabinetWClass'
                and destination.name in title and user32.IsWindowVisible(hwnd))

    subprocess.Popen(['explorer.exe', '/n,' + str(destination)])
    explorer, = eventually(lambda: windows_matching(owned))
    explorer_pid = window_process(explorer)
    try:
        with Peer(out / 'peer', io_delay=.002) as peer:
            for filename, data in files.items():
                (peer.root / filename).write_bytes(data)
            (peer.root / 'drop-target').mkdir()
            (peer.root / normal).write_bytes(payload)
            probe = peer.root.parent / 'read-probe'
            probe.mkdir()
            for filename in [name, other, normal]:
                (probe / (filename + '.trace')).touch()
            config = peer.config([peer.profile('Explorer drop')], local, transfer_concurrency=1)
            with Desktop(out / 'app', config, binary=binary, viewport=None) as app:
                page = app.page
                app.connect()
                app.application('Files')
                pane = page.locator('.files-pane:visible')
                source = pane.get_by_role('button', name=name, exact=True)
                expect(source).to_be_visible()
                expect(source.locator('xpath=ancestor::*[contains(@class,"file-exportable")]')).to_have_count(1)
                page.evaluate("""() => document.addEventListener('pointermove', e => {
                    window.arcnixTestPointer = [e.clientX, e.clientY,
                        e.target.closest('.file-row')?.getAttribute('aria-label')];
                }, true)""")
                shell, = eventually(lambda: windows_matching(
                    lambda hwnd, kind, title: window_process(hwnd) == app.process.pid
                    and user32.IsWindowVisible(hwnd) and title.startswith('Arcnix')))
                page.evaluate("""() => {
                    const end = window.arcnixEndNativeFileDrag;
                    if (!end) throw Error('Missing native drag completion hook');
                    window.dragCompletions = 0;
                    window.arcnixEndNativeFileDrag = id => {
                        ++window.dragCompletions;
                        return end(id);
                    };
                }""")
                user32.ShowWindow(explorer, 9)
                user32.ShowWindow(shell, 9)
                user32.SetForegroundWindow(shell)
                assert user32.SetWindowPos(explorer, -1, left + app_width, top, width - app_width, height, 0x40)
                assert user32.SetWindowPos(shell, -1, left, top, app_width, height, 0x40)
                end = (left + app_width + (width - app_width) * 3 // 4, top + height // 2)

                def begin():
                    pos = source.evaluate('''node => {
                        const rect = node.getBoundingClientRect();
                        return [Math.round((rect.left + Math.min(35, rect.width / 2)) * devicePixelRatio),
                                Math.round((rect.top + rect.height / 2) * devicePixelRatio)];
                    }''')
                    point = wintypes.POINT(*pos)
                    assert user32.ClientToScreen(shell, ctypes.byref(point))
                    return point.x, point.y

                def arrange():
                    if not owned(explorer, *window_info(explorer)) or window_process(explorer) != explorer_pid:
                        raise RuntimeError("The dedicated Explorer window changed")
                    user32.SetWindowPos(explorer, -1, 0, 0, 0, 0, 0x53)
                    user32.SetWindowPos(shell, -1, 0, 0, 0, 0, 0x53)
                    start = begin()
                    assert user32.GetAncestor(user32.WindowFromPoint(wintypes.POINT(*start)), 2) == shell
                    assert user32.GetAncestor(user32.WindowFromPoint(wintypes.POINT(*end)), 2) == explorer
                    # The WebView client can be offset from its native window's client origin.
                    user32.SetCursorPos(start[0] - 12, start[1])
                    user32.SetCursorPos(*start)
                    page.wait_for_timeout(80)
                    observed = page.evaluate('window.arcnixTestPointer')
                    assert observed
                    x, y, scale, source_path = source.evaluate('''node => {
                        const rect = node.getBoundingClientRect();
                        return [rect.left + Math.min(35, rect.width / 2),
                                rect.top + rect.height / 2, devicePixelRatio,
                                node.closest('.file-row').getAttribute('aria-label')];
                    }''')
                    start = (start[0] + round((x - observed[0]) * scale),
                             start[1] + round((y - observed[1]) * scale))
                    user32.SetCursorPos(*start)
                    page.wait_for_timeout(80)
                    assert page.evaluate('window.arcnixTestPointer?.[2]') == source_path
                    return start

                def perform(*, cancel=False, abandon=False):
                    start = eventually(arrange)
                    count = page.evaluate('window.dragCompletions')
                    release = drag(start, start if abandon else end, shell, shell if abandon else explorer,
                                   via=end if abandon else None, cancel=cancel)
                    return count, release

                def complete(label, gesture):
                    count, release = gesture
                    page.wait_for_function('n => window.dragCompletions > n', arg=count, timeout=30000)
                    measurements[label + '_return_ms'] = round((time.monotonic_ns() - release) / 1e6, 2)

                start = eventually(arrange)
                origin = source.bounding_box()
                folder = pane.get_by_role('button', name='drop-target', exact=True).bounding_box()
                scale = page.evaluate('devicePixelRatio')
                internal = (start[0] + round((folder['x'] - origin['x']) * scale),
                            start[1] + round((folder['y'] - origin['y']) * scale))
                drag(start, internal, shell, shell, copy=True)
                eventually(lambda: (peer.root / 'drop-target' / name).read_bytes() == payload)
                assert (peer.root / name).read_bytes() == payload

                baseline = read_events(probe)
                assert read_peak(baseline) <= 1
                for label in ('cancel', 'abandon'):
                    complete(label, perform(cancel=label == 'cancel', abandon=label == 'abandon'))
                    page.wait_for_timeout(400)
                    assert not list(destination.iterdir()) and read_events(probe) == baseline

                # Hold a normal download inside its first SFTP read until
                # Explorer has attempted a drop against the occupied slot.
                gate = probe / (normal + '.hold')
                gate.touch()
                try:
                    app.workspace('Transfer files')
                    app.file(normal).click()
                    page.locator('.remote-slot:visible').get_by_role('button', name='Download', exact=True).click()
                    eventually(lambda: any(e['name'] == normal and e['event'] == 'start' for e in read_events(probe)))
                    app.application('Files')
                    expect(source).to_be_visible()
                    held = read_events(probe)
                    assert held[-1]['name'] == normal and held[-1]['event'] == 'start'
                    complete('busy', perform())
                    page.wait_for_timeout(600)
                    assert read_events(probe) == held and not list(destination.iterdir())
                finally:
                    gate.unlink(missing_ok=True)
                eventually(lambda: (local / normal).read_bytes() == payload, timeout=30)
                assert not list(destination.iterdir())
                single = perform()
                complete('single', single)
                eventually(lambda: (destination / name).read_bytes() == payload, timeout=30)
                measurements['single_copy_ms'] = round((time.monotonic_ns() - single[1]) / 1e6, 2)
                (destination / name).rename(out / name)

                source.click()
                pane.get_by_role('button', name=other, exact=True).click(modifiers=['Control'])
                expect(pane.locator('.row-selected')).to_have_count(2)
                gate = probe / (other + '.hold')
                gate.touch()
                try:
                    multiple = perform()
                    eventually(lambda: any(e['name'] == other for e in read_events(probe)), timeout=20)
                    stage = eventually(lambda: staging_directory(Path(tempfile.gettempdir()), name), timeout=3)
                finally:
                    gate.unlink(missing_ok=True)
                complete('multiple', multiple)
                eventually(lambda: all(
                    (destination / filename).read_bytes() == data for filename, data in files.items()
                ), timeout=30)
                measurements['multiple_copy_ms'] = round((time.monotonic_ns() - multiple[1]) / 1e6, 2)
                eventually(lambda: not stage.exists())
                measurements['multiple_cleanup_ms'] = round((time.monotonic_ns() - multiple[1]) / 1e6, 2)
                events = read_events(probe)[len(baseline):]
                assert [e['name'] for e in events if e['event'] == 'start'] == [normal, name, name, other], events
                measurements['peak_active_sftp_reads'] = read_peak(events)
                assert measurements['peak_active_sftp_reads'] == 1
                assert (peer.root / normal).read_bytes() == payload
                assert {item.name for item in destination.iterdir()} == set(files)
                assert all((peer.root / filename).read_bytes() == data for filename, data in files.items())
    finally:
        if owned(explorer, *window_info(explorer)) and window_process(explorer) == explorer_pid:
            user32.PostMessageW(explorer, 0x10, 0, 0)
        user32.SetCursorPos(original_cursor.x, original_cursor.y)
    report = dict(artifacts=str(out), concurrency=1, measurements=measurements, reads=events)
    (out / 'results.json').write_text(json.dumps(report, indent=2), encoding='utf-8')
    print(json.dumps(report))


if __name__ == '__main__':
    main()
