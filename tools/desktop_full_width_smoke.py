"""Check floating window edges during continuous resizing of the real WebView."""
import json
import time

from desktop_fixture import Desktop, ROOT, expect
from server_apps_fixture import read_desktop_settings


def main():
    out = ROOT / 'artifacts' / 'desktop-full-width' / str(time.time_ns())
    prefs = out / 'self-demo-server' / 'local-windows' / 'desktop.json'
    prefs.parent.mkdir(parents=True)
    saved = dict(x=275, y=284, width=1096, height=711,
                 reference=dict(width=1096, height=847))
    files_saved = dict(x=250, y=210, width=1048, height=766,
                       reference=dict(width=1220, height=945))
    prefs.write_text(json.dumps(dict(version=1, windows={
        'settings': {'bounds': saved}, 'files': {'bounds': files_saved},
    })))
    config = dict(version=1, config=dict(servers=[], groups=[], trusted_hosts=[]))
    with Desktop(out, config, viewport=(1840, 1100)) as app:
        page = app.page
        page.emulate_media(reduced_motion='reduce')
        page.get_by_role('button', name='Try the local desktop', exact=True).click()
        page.get_by_role('button', name='Read-only mode', exact=True).click()
        app.application('Settings')
        settings = page.locator('.desktop-window.app-settings[data-positioned]')
        expect(settings).to_be_visible()
        layer = page.locator('.desktop-window-layer')
        chrome = round(1840 - layer.bounding_box()['width'])

        def resize(width):
            page.set_viewport_size(dict(width=width + chrome, height=1100))
            page.evaluate('() => new Promise(done => requestAnimationFrame(() => requestAnimationFrame(done)))')
            return settings.bounding_box(), layer.bounding_box()

        sweep = [1440, 1371, 1358, 1240, 1114, 1097, 1096, 1095, 960]
        positions = {}
        for width in sweep + list(reversed(sweep)):
            rect, desktop = resize(width)
            x = rect['x'] - desktop['x']
            assert abs(desktop['width'] - width) <= 1, desktop
            assert abs(rect['width'] - min(width, saved['width'])) <= 1, rect
            assert abs(x - max(0, width - saved['width'])) <= 1, (width, x)
            if width in positions:
                assert abs(x - positions[width]) <= 1
            positions[width] = x
        assert read_desktop_settings(prefs)['windows']['settings']['bounds'] == saved

        # Manually moving a full-width window may clip it at the current size.
        # Shrink spends the margin, while growth spends the remaining overhang.
        rect, desktop = resize(1096)
        title = settings.locator('.desktop-window-mark').bounding_box()
        x, y = title['x'] + title['width'] / 2, title['y'] + title['height'] / 2
        page.mouse.move(x, y)
        page.mouse.down()
        page.mouse.move(x + 90, y, steps=5)
        page.mouse.up()
        assert abs(settings.bounding_box()['x'] - desktop['x'] - 90) <= 2
        fixed_y = settings.bounding_box()['y']
        for width, blank, hidden, visible in (
                (1095, 89, 90, 1006), (1076, 70, 90, 1006),
                (1086, 70, 80, 1016), (1076, 60, 80, 1016),
                (1016, 0, 80, 1016), (1006, 0, 80, 1006),
                (1016, 0, 70, 1016), (1086, 0, 0, 1086),
                (1156, 60, 0, 1096), (1096, 0, 0, 1096)):
            rect, desktop = resize(width)
            left = rect['x'] - desktop['x']
            right = left + rect['width']
            assert abs(left - blank) <= 1, (width, left, blank)
            assert abs(max(0, right - desktop['width']) - hidden) <= 1, (width, right, hidden)
            assert abs(min(right, desktop['width']) - left - visible) <= 1
            assert abs(rect['y'] - fixed_y) <= 1

        resize(1546)
        app.application('Files')
        files = page.locator('.desktop-window.app-files[data-positioned]')
        expect(files).to_be_visible()
        # Observe actual rectangles in resize delivery, before a deferred animation
        # frame could hide a single painted frame with clipped content.
        files.evaluate('''win => {
            const layer = win.closest('.desktop-window-layer');
            window.filesResizeSamples = [];
            new ResizeObserver(() => {
                const area = layer.getBoundingClientRect();
                const box = win.getBoundingClientRect();
                window.filesResizeSamples.push({
                    width: area.width, height: area.height,
                    left: box.left - area.left, right: area.right - box.right,
                    top: box.top - area.top, bottom: area.bottom - box.bottom,
                    windowWidth: box.width, windowHeight: box.height,
                });
            }).observe(layer);
        }''')
        sizes = [(1546, 1100), (1440, 1070), (1358, 1040), (1280, 1025),
                 (1220, 1015), (1219, 1014), (1060, 900), (1048, 850), (960, 740)]
        for width, height in sizes + sizes[-2::-1] + [(1820, 1340)]:
            page.set_viewport_size(dict(width=width + chrome, height=height))
            page.evaluate('() => new Promise(done => requestAnimationFrame(() => requestAnimationFrame(done)))')
            assert abs(page.evaluate('window.filesResizeSamples.at(-1).width') - width) <= 1
        samples = page.evaluate('window.filesResizeSamples')
        opening = samples[0]
        for sample in samples:
            assert min(sample[edge] for edge in ('left', 'right', 'top', 'bottom')) >= -1, sample
            for dimension, actual, offset in [('width', 'windowWidth', 'left'), ('height', 'windowHeight', 'top')]:
                assert abs(sample[actual] - min(sample[dimension], files_saved[dimension])) <= 1, sample
                center = (opening[offset] + opening[actual] / 2) / opening[dimension]
                position = center * sample[dimension] - sample[actual] / 2
                assert abs(sample[offset] - min(max(0, position), sample[dimension] - sample[actual])) <= 2, sample
        assert read_desktop_settings(prefs)['windows']['files']['bounds'] == files_saved
    print('Settings left offsets across desktop widths:', positions)
    print(f'Files stayed within all four edges in {len(samples)} resize observations.')


if __name__ == '__main__':
    main()
