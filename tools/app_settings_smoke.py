"""Check per-app settings, persistence and folder-to-terminal window routing."""
import re
import subprocess
import time
import winreg

from desktop_fixture import Desktop, Peer, ROOT, eventually, expect


def contrast(foreground, background):
    def luminance(rgb):
        channels = [int(n) / 255 for n in re.fullmatch(r'rgb\((\d+), (\d+), (\d+)\)', rgb).groups()]
        linear = [c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4 for c in channels]
        return sum(c * weight for c, weight in zip(linear, (0.2126, 0.7152, 0.0722)))
    light, dark = sorted((luminance(foreground), luminance(background)), reverse=True)
    return (light + 0.05) / (dark + 0.05)


def check_windows_ssh_profile(out):
    with Peer(out / 'peer') as peer:
        profile = peer.profile('Windows server')
        profile.update(username='arcnix-windows', auth='Password', private_key=None)
        with Desktop(out / 'app', peer.config([profile], out)) as app:
            page = app.page
            page.locator('.host-select').click()
            page.locator('.overview-connect').click()
            connect = page.get_by_role('dialog', name='Connect to server', exact=True)
            connect.get_by_role('textbox', name='Password or key passphrase', exact=True).fill('arcnix-test')
            connect.get_by_role('button', name='Connect', exact=True).click()
            expect(page.locator('.connection-state')).to_have_text('SSH connected')
            app.application('Terminal')
            window = page.locator('.desktop-window.app-terminal.active')
            window.get_by_role('button', name='Settings', exact=True).click()
            chooser = window.get_by_role('combobox', name='Default profile', exact=True)
            expect(chooser).to_contain_text('System default')
            chooser.click()
            expect(page.get_by_role('option')).to_have_count(3)
            for name in ('System default', 'Windows PowerShell', 'Command Prompt'):
                expect(page.get_by_role('option', name=name, exact=True)).to_be_visible()
            page.get_by_role('option', name='Command Prompt', exact=True).click()
            expect(chooser).to_contain_text('Command Prompt')
            window.get_by_role('button', name='Close terminal settings', exact=True).click()
            window.locator('.terminal-new-tab').click()
            eventually(lambda: (peer.root / 'windows-terminal-profile.txt').read_text() == 'cmd')
            eventually(lambda: '"default_profile": "cmd"' in (peer.root / 'windows-desktop.v1').read_text())


def check_short_app_drawers(out):
    config = dict(version=1, config=dict(groups=[], servers=[], trusted_hosts=[], settings=dict(
        language='English', default_ssh_import_prompt_seen=True,
        show_hidden_files=True, resource_interval_seconds=3)))
    with Desktop(out, config) as app:
        page = app.page
        page.emulate_media(reduced_motion='reduce')
        page.get_by_role('button', name='Try the local desktop', exact=True).click()
        page.get_by_role('dialog', name='Try the local desktop', exact=True).get_by_role(
            'button', name='Read-write mode', exact=True).click()
        expect(page.locator('.connection-state')).to_have_text('Connected locally', timeout=30000)
        for label, app_class in (
            ('Terminal', 'terminal'), ('Files', 'files'), ('Code Editor', 'editor'), ('Player', 'player'),
        ):
            app.application(label)
            window = page.locator(f'.desktop-window.active.app-{app_class}')
            window.get_by_role('button', name='Settings', exact=True).click()
            drawer = window.locator('.app-settings-drawer')
            expect(drawer).to_be_visible()
            corner = window.locator('.edge-se')
            assert corner.evaluate('''handle => {
                const rect = handle.getBoundingClientRect();
                const hit = document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2);
                return hit === handle && getComputedStyle(hit).cursor === 'nwse-resize';
            }'''), label
            if app_class == 'terminal':
                before = window.bounding_box()
                box = corner.bounding_box()
                x, y = box['x'] + box['width'] / 2, box['y'] + box['height'] / 2
                page.mouse.move(x, y)
                page.mouse.down()
                page.mouse.move(x - 45, y - 35, steps=8)
                page.mouse.up()
                def resized():
                    after = window.bounding_box()
                    return after['width'] < before['width'] - 20 and after['height'] < before['height'] - 20
                eventually(resized)
                expect(drawer).to_be_visible()
            height = window.evaluate('el => el.style.height')
            window.evaluate("el => el.style.setProperty('height', '180px', 'important')")
            try:
                layout = drawer.evaluate('''drawer => {
                    const heading = drawer.querySelector('.app-settings-heading');
                    const list = drawer.querySelector('.app-settings-rows');
                    const top = heading.getBoundingClientRect().top;
                    const bounds = list.getBoundingClientRect();
                    const rows = list.querySelectorAll(':scope > *, .desktop-setting-row, .folder-default-row');
                    const clippedRows = [...rows]
                        .filter(row => row.scrollHeight > row.clientHeight + 1)
                        .map(row => row.innerText);
                    list.scrollTop = list.scrollHeight;
                    return {
                        clippedRows,
                        scrollable: list.scrollTop > 0,
                        reachesEnd: list.scrollHeight - list.clientHeight - list.scrollTop <= 1,
                        headingFixed: Math.abs(heading.getBoundingClientRect().top - top) < 1,
                        contained: bounds.top >= heading.getBoundingClientRect().bottom - 1
                            && bounds.bottom <= drawer.getBoundingClientRect().bottom + 1,
                    };
                }''')
                clipped_rows = layout.pop('clippedRows')
                assert not clipped_rows and all(layout.values()), (label, clipped_rows, layout)
                drawer.locator('.app-settings-dismiss').click()
                expect(drawer).to_be_hidden()
            finally:
                window.evaluate('(el, height) => el.style.height = height', height)


def main():
    out = ROOT / 'artifacts/app-settings' / str(time.time_ns())
    with Peer(out / 'peer') as peer:
        (peer.root / 'Projects').mkdir()
        (peer.root / 'Notes').mkdir()
        (peer.root / 'note.txt').write_text('First line\nSecond line')
        subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i',
                        'color=size=160x90:rate=6', '-t', '6', '-c:v', 'libx264',
                        '-pix_fmt', 'yuv420p', str(peer.root / 'sample.mp4')], check=True)
        with Desktop(out / 'app', peer.config([peer.profile('App settings')], out)) as app:
            app.connect()
            page = app.page
            dialog = None

            def settings(app_class):
                nonlocal dialog
                window = page.locator(f'.desktop-window.active.app-{app_class}')
                surface_selector = {'editor': 'textarea.remote-editor-content', 'player': '.remote-player-screen'}.get(app_class)
                surface = window.locator(surface_selector) if surface_selector else None
                layout = 'el => [el.offsetLeft, el.offsetTop, el.offsetWidth, el.offsetHeight]'
                before = surface.evaluate(layout) if surface else None
                window.locator('.desktop-window-actions').get_by_role('button', name='Settings', exact=True).click()
                dialog = window.locator('.app-settings-drawer')
                expect(dialog).to_be_visible()
                expect(page.get_by_role('dialog')).to_have_count(0)
                def fits():
                    return dialog.evaluate("""el => {
                        const r = el.getBoundingClientRect();
                        return Math.abs(r.right - el.parentElement.getBoundingClientRect().right) < 1;
                    }""")
                eventually(fits)
                if surface:
                    assert surface.evaluate(layout) == before, f'{app_class} layout changed when settings opened'

            def close_settings():
                dialog.locator('.app-settings-dismiss').click()
                expect(dialog).not_to_be_visible()

            def choose(label, value):
                dialog.get_by_role('combobox', name=label, exact=True).click()
                page.get_by_role('option', name=value, exact=True).click()

            def terminal(folder='Projects'):
                app.application('Files')
                app.file(folder).click(button='right')
                menu = page.locator('.file-context-menu:visible')
                expect(menu.get_by_role('button', name='Open folder', exact=True)).to_have_count(0)
                menu.get_by_role('button', name='Open in', exact=True).hover()
                expect(menu.locator('.file-open-submenu:visible button')).to_have_text(
                    ['New tab', 'New window'])
                app.action('Terminal here')
                check_directory(folder)

            def check_directory(folder):
                active = page.locator('.desktop-window.app-terminal.active')
                expect(active.locator('.terminal-status')).to_have_text('Interactive SSH')
                active.locator('.glitty textarea').focus()
                page.keyboard.type('pwd')
                page.keyboard.press('Enter')
                expect(active.locator('.glitty-lines')).to_contain_text('/' + folder)

            terminal()
            first = page.locator('.tab-window-app-terminal-0')
            surface = first.locator('.terminal-surface')
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER,
                                r'Software\Microsoft\Windows\CurrentVersion\Themes\Personalize') as key:
                native = 'light' if winreg.QueryValueEx(key, 'AppsUseLightTheme')[0] else 'dark'
            expect(surface).to_have_attribute('data-terminal-scheme', native)
            surface.locator('.glitty textarea').focus()
            page.keyboard.type('ansi')
            page.keyboard.press('Enter')
            rows = surface.locator('.glitty-lines')
            red = rows.get_by_text('RED', exact=True)
            parameter = rows.get_by_text('--version', exact=True)
            expect(red).to_be_visible()
            full_width = surface.bounding_box()['width']
            settings('terminal')
            expect(page.get_by_role('dialog', name='Settings', exact=True)).to_have_count(0)
            expect(red).to_be_visible()
            expect(first.locator('.terminal-tab')).to_have_count(1)
            def drawer_fits():
                shell, drawer = surface.bounding_box(), dialog.bounding_box()
                return (0 < shell['width'] < full_width and shell['x'] + shell['width'] <= drawer['x'] + 1
                        and 0 < drawer['width'] <= 260 and dialog.evaluate('el => el.scrollWidth <= el.clientWidth'))
            eventually(drawer_fits)
            follow_system = dialog.get_by_text('Follow system', exact=True)
            assert follow_system.evaluate("""el => {
                const range = document.createRange();
                range.selectNodeContents(document.createTreeWalker(el, NodeFilter.SHOW_TEXT).nextNode());
                return new Set([...range.getClientRects()].map(rect => rect.top)).size === 1;
            }""")
            first.locator('.app-settings-button').click()
            expect(dialog).to_be_hidden()
            eventually(lambda: surface.bounding_box()['width'] == full_width)
            settings('terminal')
            expect(dialog.get_by_role('radio', name='Follow system')).to_be_checked()
            expect(dialog.get_by_role('radio', name='At the end')).to_be_checked()
            expect(dialog.get_by_role('radio', name='Arcnix')).to_be_checked()
            for palette, colors in [
                ('Arcnix', ['rgb(237, 241, 245)', 'rgb(25, 33, 43)']),
                ('Solarized', ['rgb(253, 246, 227)', 'rgb(0, 43, 54)']),
            ]:
                dialog.get_by_role('radio', name=palette, exact=True).check()
                for scheme, color in zip(('Light', 'Dark'), colors):
                    dialog.get_by_role('radio', name=scheme, exact=True).check()
                    expect(surface).to_have_css('background-color', color)
                    for token in (red, parameter):
                        eventually(lambda: contrast(token.evaluate("e => getComputedStyle(e).color"), color) >= 4.5)
                    surface.locator('.glitty textarea').press('Control+Shift+a')
                    eventually(lambda: parameter.evaluate("e => getSelection().containsNode(e,true)"))
                    fg, bg = parameter.evaluate("e => {const s=getComputedStyle(e,'::selection');return [s.color,s.backgroundColor]}")
                    assert contrast(fg, bg) >= 4.5 and contrast(bg, color) >= 3, (palette, scheme, fg, bg)
                    surface.locator('.glitty-lines').click(position={'x': 12, 'y': 10})
                    eventually(lambda: parameter.evaluate("e => getSelection().isCollapsed"))
            choose('Font size', '18 px')
            expect(dialog.get_by_role('combobox', name='Font family', exact=True)).to_have_text('Default')
            choose('Font family', 'Consolas')
            dialog.get_by_role('radio', name='Underline', exact=True).check()
            dialog.get_by_role('radiogroup', name='Blink cursor', exact=True).get_by_role('radio', name='Off', exact=True).check()
            close_settings()
            expect(first.locator('.glitty-lines')).to_have_css('font-size', '18px')
            page.locator('.desktop-dock').get_by_role('button', name='Terminal', exact=True).click(button='right')
            page.locator('.desktop-context-menu').get_by_role('button', name='New window', exact=True).click()
            second = page.locator('.tab-window-app-terminal-1')
            expect(page.locator('.tab-window-app-terminal-1.active')).to_be_visible()
            check_directory('Projects')
            expect(second.locator('.terminal-tab')).to_have_count(1)
            settings('terminal')
            expect(first.locator('.app-settings-drawer')).to_be_hidden()
            second.locator('.app-settings-dismiss').press('Escape')
            expect(dialog).to_be_hidden()
            expect(second.locator('.glitty textarea')).to_be_focused()
            expect(second.locator('.glitty-lines')).to_contain_text('/Projects')
            settings('terminal')
            terminal()
            expect(second.locator('.terminal-tab')).to_have_count(2)
            expect(dialog).to_be_visible()
            second.locator('.terminal-tab').first.click()
            expect(second.locator('.terminal-tab').first).to_have_attribute('aria-pressed', 'true')
            expect(dialog).to_be_visible()
            dialog.get_by_role('radio', name='Arcnix').press('Control+Tab')
            expect(second.locator('.terminal-tab').last).to_have_attribute('aria-pressed', 'true')
            expect(dialog).to_be_visible()
            close_settings()
            # Minimize the overlapping second window and explicitly activate the first.
            second.locator('.window-minimize').click()
            page.locator('.desktop-window.app-files.active .window-minimize').click()
            first.locator('.terminal-tab').first.click()
            terminal()
            expect(first.locator('.terminal-tab')).to_have_count(2)
            expect(second.locator('.terminal-tab')).to_have_count(2)
            tabs = first.locator('.terminal-tab')
            tabs.first.click()
            terminal('Notes')
            expect(tabs).to_have_text(['/Projects', '/Projects', '/Notes'])
            tabs.first.click()
            settings('terminal')
            dialog.get_by_role('radio', name='After current tab').check()
            close_settings()
            terminal('Notes')
            expect(tabs).to_have_text(['/Projects', '/Notes', '/Projects', '/Notes'])
            expect(second.locator('.terminal-tab')).to_have_count(2)

            app.application('Files')
            app.file('note.txt').dblclick()
            editor = page.locator('.desktop-window.app-editor.active')
            expect(editor.locator('textarea.remote-editor-content')).to_be_visible()
            settings('editor')
            choose('Editor theme', 'Midnight')
            expect(editor).to_have_attribute('data-editor-theme', 'midnight')
            choose('Font family', 'Consolas')
            dialog.get_by_role('radiogroup', name='Tab width').get_by_role('radio', name='2', exact=True).check()
            choose('Font size', '20 px')
            dialog.get_by_role('radiogroup', name='Line numbers', exact=True).get_by_role('radio', name='Off', exact=True).check()
            close_settings()
            expect(editor.locator('textarea.remote-editor-content')).to_have_css('font-size', '20px')
            expect(editor.locator('.editor-gutter')).to_be_hidden()
            expect(editor.locator('.editor-sheet')).to_have_css('background-color', 'rgb(22, 28, 42)')
            expect(editor.locator('textarea.remote-editor-content')).to_have_css('tab-size', '2')

            app.application('Files')
            app.file('sample.mp4').dblclick()
            video = page.locator('.remote-player video')
            eventually(lambda: video.evaluate('v => v.readyState >= 2'))
            settings('player')
            choose('Default volume', '40%')
            choose('Playback speed', '1.5×')
            close_settings()
            eventually(lambda: video.evaluate('v => v.volume === .4 && v.playbackRate === 1.5'))

            app.stop()
            app.launch()
            app.connect()
            page = app.page
            dialog = None
            # Keep both Color scheme controls mounted when opening Terminal settings.
            app.application('Settings')
            appearance = page.locator('.desktop-window.app-settings.active')
            appearance.get_by_role('button', name='Appearance', exact=True).click()
            expect(appearance.get_by_role('radiogroup', name='Color scheme')).to_be_visible()
            app.application('Terminal')
            expect(page.locator('.terminal-tab')).to_have_text(
                ['/Projects', '/Notes', '/Projects', '/Notes', '/Projects', '/Projects'])
            settings('terminal')
            expect(dialog.get_by_role('radio', name='After current tab')).to_be_checked()
            expect(dialog.get_by_role('radio', name='Solarized')).to_be_checked()
            expect(dialog.get_by_role('radio', name='Dark', exact=True)).to_be_checked()
            dialog.get_by_role('radio', name='Follow system').check()
            expect(page.locator('.terminal-surface')).to_have_attribute('data-terminal-scheme', native)
            expect(dialog.get_by_role('combobox', name='Font size')).to_have_text('18 px')
            expect(dialog.get_by_role('radiogroup', name='Blink cursor', exact=True).get_by_role('radio', name='Off', exact=True)).to_be_checked()
            close_settings()
            app.application('Files')
            app.file('note.txt').dblclick()
            settings('editor')
            expect(dialog.get_by_role('combobox', name='Editor theme')).to_have_text('Midnight')
            expect(dialog.get_by_role('combobox', name='Font size')).to_have_text('20 px')
            expect(dialog.get_by_role('radiogroup', name='Line numbers', exact=True).get_by_role('radio', name='Off', exact=True)).to_be_checked()
            close_settings()
            app.application('Files')
            app.file('sample.mp4').dblclick()
            video = page.locator('.remote-player video')
            eventually(lambda: video.evaluate('v => v.readyState >= 2 && v.volume === .4 && v.playbackRate === 1.5'))
            app.application('Terminal')
            settings('terminal')
            window = page.locator('.desktop-window.active.app-terminal')
            close_session = window.locator('.terminal-tab-item .terminal-tab-close')
            for remaining in reversed(range(close_session.count())):
                close_session.last.click()
                expect(close_session).to_have_count(remaining)
            expect(page.locator('.desktop-window.app-terminal:visible')).to_have_count(0)
            app.application('Terminal')
            expect(window.locator('.glitty textarea')).to_be_visible()
            expect(window.locator('.app-settings-drawer')).to_be_hidden()
            print('Verified terminal settings drawer, live terminal preview, folder routing and persistence after relaunch.')


if __name__ == '__main__':
    check_short_app_drawers(ROOT / 'artifacts/app-settings' / str(time.time_ns()))
    main()
    check_windows_ssh_profile(ROOT / 'artifacts/app-settings' / str(time.time_ns()))
