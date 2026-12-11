"""Exercise a real Windows Explorer drop from Files using an isolated SFTP peer."""
import ctypes
from ctypes import wintypes
import subprocess
import time

from desktop_fixture import Desktop, Peer, ROOT, eventually, expect
from windows_shortcuts_smoke import window_process


def visible_window(matches):
    user32 = ctypes.windll.user32
    found = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def find(hwnd, _):
        title = ctypes.create_unicode_buffer(512)
        if user32.IsWindowVisible(hwnd) and user32.GetWindowTextW(hwnd, title, len(title)):
            if matches(hwnd, title.value):
                found.append(hwnd)
        return True

    user32.EnumWindows(find, 0)
    return found[0] if found else None


def drag(start, end, *, cancel=False):
    user32 = ctypes.windll.user32
    assert user32.SetCursorPos(*start)
    time.sleep(.15)
    user32.mouse_event(2, 0, 0, 0, 0)
    try:
        for step in range(1, 31):
            point = [round(a + (b - a) * step / 30) for a, b in zip(start, end)]
            assert user32.SetCursorPos(*point)
            time.sleep(.025)
        time.sleep(.25)
        if cancel:
            user32.keybd_event(0x1B, 0, 0, 0)
            time.sleep(.15)
            user32.keybd_event(0x1B, 0, 2, 0)
            time.sleep(.2)
    finally:
        user32.mouse_event(4, 0, 0, 0, 0)


def main():
    user32 = ctypes.windll.user32
    ctypes.windll.shcore.SetProcessDpiAwareness(2)
    user32.SetWindowPos.argtypes = [wintypes.HWND, wintypes.HWND, ctypes.c_int, ctypes.c_int,
                                    ctypes.c_int, ctypes.c_int, wintypes.UINT]
    user32.WindowFromPoint.argtypes = [wintypes.POINT]
    user32.WindowFromPoint.restype = wintypes.HWND
    user32.GetAncestor.argtypes = [wintypes.HWND, wintypes.UINT]
    user32.GetAncestor.restype = wintypes.HWND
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
    name = 'dragged-文件.yml'
    payload = bytes(range(256)) * (9 * 1024 * 1024 // 256 + 1)
    other = 'second-文件.txt'
    files = {name: payload, other: b'second remote file'}
    original_cursor = wintypes.POINT()
    user32.GetCursorPos(ctypes.byref(original_cursor))
    subprocess.Popen(['explorer.exe', '/n,' + str(destination)])
    explorer = eventually(lambda: visible_window(lambda _, title: destination.name in title))
    try:
        with Peer(out / 'peer') as peer:
            for filename, data in files.items():
                (peer.root / filename).write_bytes(data)
            (peer.root / 'drop-target').mkdir()
            config = peer.config([peer.profile('Explorer drop')], local)
            with Desktop(out / 'app', config, viewport=None) as app:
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
                shell = eventually(lambda: visible_window(
                    lambda hwnd, title: window_process(hwnd) == app.process.pid and title.startswith('Arcnix')))
                user32.ShowWindow(explorer, 9)
                user32.ShowWindow(shell, 9)
                user32.keybd_event(0x12, 0, 0, 0)
                user32.SetForegroundWindow(explorer)
                user32.keybd_event(0x12, 0, 2, 0)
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

                start = eventually(arrange)
                origin = source.bounding_box()
                folder = pane.get_by_role('button', name='drop-target', exact=True).bounding_box()
                scale = page.evaluate('devicePixelRatio')
                internal = (start[0] + round((folder['x'] - origin['x']) * scale),
                            start[1] + round((folder['y'] - origin['y']) * scale))
                user32.keybd_event(0x11, 0, 0, 0)
                try:
                    drag(start, internal)
                finally:
                    user32.keybd_event(0x11, 0, 2, 0)
                eventually(lambda: (peer.root / 'drop-target' / name).read_bytes() == payload)
                assert (peer.root / name).read_bytes() == payload

                drag(eventually(arrange), end, cancel=True)
                page.wait_for_timeout(700)
                assert not list(destination.iterdir())
                drag(eventually(arrange), end)
                eventually(lambda: (destination / name).read_bytes() == payload, timeout=30)
                (destination / name).rename(out / name)

                source.click()
                pane.get_by_role('button', name=other, exact=True).click(modifiers=['Control'])
                expect(pane.locator('.row-selected')).to_have_count(2)
                drag(eventually(arrange), end)
                eventually(lambda: all(
                    (destination / filename).read_bytes() == data for filename, data in files.items()
                ), timeout=30)
                assert {item.name for item in destination.iterdir()} == set(files)
                assert all((peer.root / filename).read_bytes() == data for filename, data in files.items())
    finally:
        user32.PostMessageW(explorer, 0x10, 0, 0)
        user32.SetCursorPos(original_cursor.x, original_cursor.y)
    print('Explorer copied one file and then two files with exact names and bytes. Escape copied nothing.')


if __name__ == '__main__':
    main()
