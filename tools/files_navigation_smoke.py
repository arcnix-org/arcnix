"""Verify Files locations, committed navigation history and inline search."""
from datetime import datetime, timedelta
import json
import os
import time

from desktop_fixture import Desktop, Peer, ROOT, eventually, expect
from server_apps_fixture import desktop_settings_dir, read_desktop_settings


def main():
    out = ROOT / 'artifacts/files-navigation' / f'run-{time.time_ns()}'
    out.mkdir(parents=True)
    with Peer(out / 'peer') as peer:
        home = peer.root / 'home/arcnix'
        desktop = home / 'Desktop'
        desktop.mkdir(parents=True, exist_ok=True)
        (home / 'Documents').mkdir(exist_ok=True)
        (desktop / 'notes-today.txt').write_text('sample notes')
        (desktop / 'notes-old.PDF').write_text('sample document')
        (desktop / 'floorplan.png').write_text('sample picture')
        (desktop / '歌词-gyp.docx').touch()
        long_name = '00-' + '无空格长文件名' * 8 + '.txt'
        (desktop / long_name).touch()
        for index in range(16):
            (desktop / f'x{index:02}.txt').touch()
        noon = datetime.now().replace(hour=12, minute=0, second=0, microsecond=0)
        for filename, day in [('notes-today.txt', noon), ('notes-old.PDF', noon - timedelta(days=1))]:
            timestamp = day.timestamp()
            os.utime(desktop / filename, (timestamp, timestamp))
        with Desktop(out / 'desktop', peer.config([peer.profile('File navigation')], out)) as app:
            page = app.page
            errors = []
            page.on('pageerror', lambda error: errors.append(str(error)))
            app.connect()
            app.application('Files')
            files = page.locator('.desktop-window.app-files.active')
            sidebar = files.locator('.files-sidebar')
            pathbar = files.locator('.pathbar')
            crumb = pathbar.locator('.breadcrumb.current')
            back = pathbar.get_by_role('button', name='Back', exact=True)
            forward = pathbar.get_by_role('button', name='Forward', exact=True)
            up = pathbar.get_by_role('button', name='Parent folder', exact=True)

            def go(label, path):
                sidebar.get_by_role('button', name=label, exact=True).click()
                expect(crumb).to_have_attribute('aria-label', path)

            go('Filesystem', '/')
            expect(back).to_be_disabled()
            expect(up).to_be_disabled()
            go('Home', '/home/arcnix')
            go('Desktop', '/home/arcnix/Desktop')
            separators = pathbar.locator('.breadcrumbs .glyph-chevron-right')
            expect(separators).to_have_count(3)
            separator = separators.nth(1)
            size = separator.evaluate('el => [el.offsetWidth, el.offsetHeight]')
            assert size == [18, 18], size
            assert 'data:image/svg+xml' in separator.evaluate('el => getComputedStyle(el).maskImage')
            home_crumb = pathbar.get_by_role('button', name='/home', exact=True)
            expect(home_crumb).to_have_css('font-size', '14px')
            background = home_crumb.evaluate('el => getComputedStyle(el).backgroundColor')
            separator_color = separator.evaluate('el => getComputedStyle(el).color')
            home_crumb.hover()
            expect(home_crumb).not_to_have_css('background-color', background)
            expect(separator).to_have_css('color', separator_color)
            box = separator.bounding_box()
            page.mouse.move(box['x'] + box['width'] / 2, box['y'] + box['height'] / 2)
            expect(home_crumb).to_have_css('background-color', background)
            back.click()
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix')
            back.click()
            expect(crumb).to_have_attribute('aria-label', '/')
            expect(back).to_be_disabled()
            forward.click()
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix')
            forward.click()
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix/Desktop')
            expect(forward).to_be_disabled()
            pathbar.get_by_role('button', name='Refresh remote directory', exact=True).click()
            expect(back).to_be_enabled()
            crumb.press('Control+l')
            edit_path = pathbar.locator('.path-input:visible')
            edit_path.fill('/home/arcnix/Documents')
            edit_path.click()
            expect(edit_path).to_have_value('/home/arcnix/Documents')
            app.file('notes-today.txt').click()
            expect(files.locator('.file-row.row-selected .file-label')).to_have_text('notes-today.txt')
            expect(crumb).to_be_visible()
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix/Desktop')
            crumb.press('Control+l')
            expect(edit_path).to_have_value('/home/arcnix/Desktop')
            edit_path.fill('/not-a-real-directory')
            edit_path.press('Enter')
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix/Desktop')
            page.get_by_role('button', name='Dismiss notification', exact=True).click()
            back.click()
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix')
            go('Documents', '/home/arcnix/Documents')
            expect(forward).to_be_disabled()
            crumb.dblclick()
            edit_path.fill('/home/arcnix')
            files.locator('.file-empty').click()
            expect(crumb).to_be_visible()
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix/Documents')
            crumb.press('Control+l')
            expect(edit_path).to_have_value('/home/arcnix/Documents')
            edit_path.fill('/home/arcnix/Desktop')
            edit_path.press('Enter')
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix/Desktop')

            up.click()
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix')
            back.click()
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix/Desktop')

            for view, pane_class in [('Icon grid', 'icons-view'), ('Detailed list', 'details-view')]:
                files.get_by_role('button', name='File view options', exact=True).click()
                page.locator('.file-actions-menu').get_by_role('button', name=view, exact=True).click()
                row = files.locator(f'.files-pane.{pane_class} .file-row').filter(has_text='notes-today.txt')
                expect(row.locator('.file-label')).to_have_css('font-size', '14px')
                if pane_class == 'icons-view':
                    expect(row.locator('.file-size')).to_be_hidden()
                    sample = files.locator('.icons-view .file-row').filter(has_text=long_name)
                    files.get_by_role('button', name='File view options', exact=True).click()
                    menu = page.locator('.file-actions-menu')
                    for pixels in (24, 64, 96, 48):
                        menu.get_by_role('button', name=f'{pixels} px', exact=True).click()
                        icon = sample.locator('.file-entry-icon')
                        eventually(lambda: abs(icon.bounding_box()['width'] - pixels) < 0.1)
                        label = sample.locator('.file-label')
                        height, line = label.evaluate(
                            'el => [el.getBoundingClientRect().height, parseFloat(getComputedStyle(el).lineHeight)]')
                        assert abs(height - 4 * line) < 1, (pixels, height, line)
                        bounds = sample.bounding_box()
                        label_box = label.bounding_box()
                        assert label_box['y'] + height <= bounds['y'] + bounds['height'] + 0.5, (pixels, bounds, label_box)
                        tiles = files.locator('.icons-view .file-row').evaluate_all(
                            'rows => rows.map(row => row.getBoundingClientRect().toJSON())')
                        below = [tile for tile in tiles if tile['y'] > bounds['y']]
                        assert min(tile['y'] for tile in below) >= bounds['y'] + bounds['height']
                        assert min(tile['height'] for tile in below) < bounds['height']
                    menu.get_by_role('slider', name='File icon size').press('Escape')
                else:
                    expect(row.locator('.file-size')).to_be_visible()
                    expect(row.locator('.file-size')).to_have_css('font-size', '14px')

            expect(pathbar.get_by_role('button', name='Search files', exact=True)).to_be_enabled()
            crumb.press('Control+f')
            query = pathbar.get_by_role('textbox', name='Search current folder', exact=True)
            expect(query).to_be_focused()
            expect(pathbar.locator('.breadcrumbs')).to_be_hidden()
            query.fill('notes')
            expect(app.file('notes-today.txt')).to_be_visible()
            expect(app.file('notes-old.PDF')).to_be_visible()
            expect(app.file('floorplan.png')).to_have_count(0)
            pathbar.get_by_role('button', name='Search filters', exact=True).click()
            options = files.locator('.files-search-options')
            options.get_by_role('button', name='PDF', exact=True).click()
            expect(app.file('notes-today.txt')).to_have_count(0)
            expect(app.file('notes-old.PDF')).to_be_visible()
            options.get_by_role('button', name='Today', exact=True).click()
            expect(files.locator('.file-empty')).to_contain_text('No matching items')
            options.get_by_role('button', name='Yesterday', exact=True).click()
            expect(app.file('notes-old.PDF')).to_be_visible()
            options.get_by_role('button', name='Reset filters', exact=True).click()
            expect(app.file('notes-today.txt')).to_be_visible()
            expect(query).to_have_value('notes')

            page.set_viewport_size(dict(width=900, height=650))
            popup, window = options.bounding_box(), files.bounding_box()
            assert popup['x'] >= window['x'] and popup['x'] + popup['width'] <= window['x'] + window['width']
            app.screenshot('files-search-filters.png')
            width = query.bounding_box()['width']
            assert width >= 100, width
            page.keyboard.press('Escape')
            expect(options).to_have_count(0)
            expect(query).to_be_visible()
            page.keyboard.press('Escape')
            expect(query).to_have_count(0)
            expect(crumb).to_have_attribute('aria-label', '/home/arcnix/Desktop')
            expect(app.file('floorplan.png')).to_be_visible()

            page.set_viewport_size(dict(width=1440, height=980))
            go('Home', '/home/arcnix')
            app.file('Documents').click(button='right')
            menu = files.locator('.file-context-menu')
            expect(menu.locator('.file-color-menu').get_by_role('button', name='Red', exact=True)).to_be_visible()
            expect(menu.get_by_role('button', name='Customize folder…', exact=True)).to_be_visible()
            expect(menu.get_by_role('button', name='Open in', exact=True)).to_be_enabled()
            menu.evaluate("""element => {
                window.filesMenuChanges = [];
                const observer = new MutationObserver(records => {
                    for (const record of records) {
                        for (const node of [...record.addedNodes, ...record.removedNodes]) {
                            if (node.textContent.trim()) window.filesMenuChanges.push(node.textContent);
                        }
                    }
                });
                observer.observe(element, {childList:true, subtree:true});
            }""")
            # Confirm a real periodic settings read occurred while the menu was open.
            settings = home / '.arcnix/desktop.json'
            settings.parent.mkdir(exist_ok=True)
            preferences = read_desktop_settings(settings) or {
                'version': 1, 'theme': 'System',
            }
            preferences.setdefault('files', {})['favorites'] = ['/home/arcnix/Documents']
            directory = desktop_settings_dir(settings)
            if directory is None:
                settings.write_text(json.dumps(preferences), encoding='utf-8')
            else:
                path = directory / 'apps/files.json'
                files = json.loads(path.read_bytes())
                files['settings'] = preferences['files']
                path.write_text(json.dumps(files), encoding='utf-8')
            favorite = sidebar.locator('.files-favorite-row button[aria-label="Open favorite /home/arcnix/Documents"]')
            expect(favorite).to_be_visible(timeout=22000)
            expect(menu.get_by_role('button', name='Customize folder…', exact=True)).to_be_enabled()
            assert page.evaluate('window.filesMenuChanges') == []
            menu.locator('.file-color-menu').get_by_role('button', name='Red', exact=True).click()
            expect(menu).to_have_count(0)
            sidebar.get_by_role('button', name='All tags', exact=True).click()
            window = page.locator('.desktop-window.app-files.active')
            expect(window.locator('.files-tab.selected .tag-all')).to_be_visible()
            expect(window.locator('.files-tag-item .tag-red')).to_be_visible()
            path_header = window.locator('.files-tag-columns').get_by_text('Original path', exact=True)
            original = window.locator('.files-tag-item-path')
            expect(path_header).to_be_visible()
            expect(original).to_have_text('/home/arcnix/Documents')
            assert abs(path_header.bounding_box()['x'] - original.bounding_box()['x']) < 1
            query = window.get_by_role('textbox', name='Search tagged items')
            query.fill('/HOME/ARCNIX/DOC')
            expect(window.locator('.files-tag-item')).to_have_count(1)
            query.fill('missing-tagged-path')
            expect(path_header).to_be_hidden()
            expect(window.locator('.files-empty-title:visible')).to_have_text('No matching items')
            page.keyboard.press('Control+t')
            sidebar.get_by_role('button', name='Orange', exact=True).click()
            expect(window.locator('.files-tab.selected .tag-orange')).to_be_visible()
            expect(window.locator('.files-empty-title:visible')).to_have_text('No tagged items')
            expect(query).to_have_value('')
            window.locator('.files-tabs').get_by_role('button', name='All tags', exact=True).click()
            expect(query).to_have_value('missing-tagged-path')
            query.fill('')
            expect(window.locator('.files-tag-item')).to_have_count(1)
            assert not errors, errors
    print('Files navigation, search filters and menu stability during settings sync passed.')


if __name__ == '__main__':
    main()
