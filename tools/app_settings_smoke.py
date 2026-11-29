"""Check per-app settings, persistence and folder-to-terminal window routing."""
import subprocess
import time
import winreg

from desktop_fixture import Desktop, Peer, ROOT, eventually, expect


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
            dialog = page.get_by_role('dialog', name='Settings', exact=True)

            def settings(app_class):
                nonlocal dialog
                page.locator(f'.desktop-window.active.app-{app_class} .desktop-window-actions').get_by_role(
                    'button', name='Settings', exact=True).click()
                dialog = (page.locator('.app-terminal.active .terminal-settings-page') if app_class == 'terminal'
                          else page.get_by_role('dialog', name='Settings', exact=True))
                expect(dialog).to_be_visible()

            def close_settings():
                if page.locator('.app-terminal.active .terminal-settings-page').is_visible():
                    page.locator('.app-terminal.active').get_by_role('button', name='Close settings tab', exact=True).click()
                else:
                    dialog.get_by_role('button', name='Close dialog', exact=True).click()
                expect(dialog).not_to_be_visible()

            def choose(label, value):
                dialog.get_by_role('combobox', name=label, exact=True).click()
                page.get_by_role('option', name=value, exact=True).click()

            def terminal(destination, folder='Projects'):
                app.application('Files')
                app.file(folder).click(button='right')
                menu = page.locator('.file-context-menu:visible')
                expect(menu.get_by_role('button', name='Open folder', exact=True)).to_have_count(0)
                menu.get_by_role('button', name='Open in', exact=True).hover()
                expect(menu.locator('.file-open-submenu button')).to_have_text(
                    ['New tab', 'New window', 'New Terminal tab', 'New Terminal window'])
                app.open_in(destination)
                active = page.locator('.desktop-window.app-terminal.active')
                expect(active.locator('.terminal-status')).to_have_text('Interactive SSH')
                active.locator('.xterm-helper-textarea').focus()
                page.keyboard.type('pwd')
                page.keyboard.press('Enter')
                expect(active.locator('.xterm-accessibility-tree')).to_contain_text('/' + folder)

            terminal('New Terminal tab')
            first = page.locator('.tab-window-app-terminal-0')
            surface = first.locator('.terminal-surface')
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER,
                                r'Software\Microsoft\Windows\CurrentVersion\Themes\Personalize') as key:
                native = 'light' if winreg.QueryValueEx(key, 'AppsUseLightTheme')[0] else 'dark'
            expect(surface).to_have_attribute('data-terminal-scheme', native)
            surface.locator('.xterm-helper-textarea').focus()
            page.keyboard.type('ansi')
            page.keyboard.press('Enter')
            red = surface.locator('.xterm-rows .xterm-fg-1').first
            expect(red).to_be_visible()
            settings('terminal')
            settings('terminal')
            expect(first.locator('.terminal-settings-tab')).to_have_count(1)
            expect(page.get_by_role('dialog', name='Settings', exact=True)).to_have_count(0)
            expect(surface).to_be_hidden()
            first.locator('.terminal-settings-tab .terminal-tab').press('Control+Tab')
            expect(red).to_be_visible()
            surface.locator('.xterm-helper-textarea').press('Control+Shift+Tab')
            expect(dialog).to_be_visible()
            expect(first.locator('.terminal-tab-id')).to_have_count(1)
            expect(dialog.get_by_role('radio', name='Follow system')).to_be_checked()
            expect(dialog.get_by_role('radio', name='At the end')).to_be_checked()
            expect(dialog.get_by_role('radio', name='Arcnix')).to_be_checked()
            for scheme, color in [('Light', 'rgb(237, 241, 245)'), ('Dark', 'rgb(25, 33, 43)')]:
                dialog.get_by_role('radio', name=scheme, exact=True).check()
                expect(surface).to_have_css('background-color', color)
                expect(surface.locator('.xterm-viewport')).to_have_css('background-color', color)
            dialog.get_by_role('radio', name='Solarized').check()
            for scheme, color in [('Light', 'rgb(253, 246, 227)'), ('Dark', 'rgb(0, 43, 54)')]:
                dialog.get_by_role('radio', name=scheme, exact=True).check()
                expect(surface.locator('.xterm-viewport')).to_have_css('background-color', color)
                expect(red).to_have_css('color', 'rgb(220, 50, 47)')
            choose('Font size', '18 px')
            choose('Font family', 'Consolas')
            dialog.get_by_role('radio', name='Underline', exact=True).check()
            dialog.get_by_role('radio', name='Off', exact=True).check()
            close_settings()
            expect(first.locator('.xterm-rows')).to_have_css('font-size', '18px')
            terminal('New Terminal window')
            second = page.locator('.tab-window-app-terminal-1')
            expect(second.locator('.terminal-tab')).to_have_count(1)
            settings('terminal')
            expect(first.locator('.terminal-settings-tab')).to_have_count(0)
            second.locator('.terminal-settings-tab .terminal-tab').press('Control+Shift+w')
            expect(second.locator('.terminal-settings-tab')).to_have_count(0)
            expect(second.locator('.xterm-accessibility-tree')).to_contain_text('/Projects')
            terminal('New Terminal tab')
            expect(second.locator('.terminal-tab')).to_have_count(2)
            # Minimize the overlapping second window and explicitly activate the first.
            second.locator('.window-minimize').click()
            page.locator('.desktop-window.app-files.active .window-minimize').click()
            first.locator('.terminal-tab').first.click()
            terminal('New Terminal tab')
            expect(first.locator('.terminal-tab')).to_have_count(2)
            expect(second.locator('.terminal-tab')).to_have_count(2)
            tabs = first.locator('.terminal-tab')
            tabs.first.click()
            terminal('New Terminal tab', 'Notes')
            expect(tabs).to_have_text(['/Projects', '/Projects', '/Notes'])
            tabs.first.click()
            settings('terminal')
            dialog.get_by_role('radio', name='After current tab').check()
            close_settings()
            terminal('New Terminal tab', 'Notes')
            expect(tabs).to_have_text(['/Projects', '/Notes', '/Projects', '/Notes'])
            expect(second.locator('.terminal-tab')).to_have_count(2)

            app.application('Files')
            app.file('note.txt').dblclick()
            editor = page.locator('.desktop-window.app-editor.active')
            expect(editor.locator('textarea.remote-editor-content')).to_be_visible()
            settings('editor')
            choose('Font size', '20 px')
            dialog.get_by_role('radio', name='Off', exact=True).check()
            close_settings()
            expect(editor.locator('textarea.remote-editor-content')).to_have_css('font-size', '20px')
            expect(editor.locator('.editor-gutter')).to_be_hidden()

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
            dialog = page.get_by_role('dialog', name='Settings', exact=True)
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
            expect(dialog.get_by_role('radio', name='Off', exact=True)).to_be_checked()
            close_settings()
            app.application('Files')
            app.file('note.txt').dblclick()
            settings('editor')
            expect(dialog.get_by_role('combobox', name='Font size')).to_have_text('20 px')
            expect(dialog.get_by_role('radio', name='Off', exact=True)).to_be_checked()
            close_settings()
            app.application('Files')
            app.file('sample.mp4').dblclick()
            video = page.locator('.remote-player video')
            eventually(lambda: video.evaluate('v => v.readyState >= 2 && v.volume === .4 && v.playbackRate === 1.5'))
            app.application('Terminal')
            settings('terminal')
            window = page.locator('.desktop-window.active.app-terminal')
            close_session = window.locator('.terminal-tab-item:not(.terminal-settings-tab) .terminal-tab-close')
            for remaining in reversed(range(close_session.count())):
                close_session.last.click()
                expect(close_session).to_have_count(remaining)
            expect(dialog).to_be_visible()
            settings_tab = window.locator('.terminal-settings-tab .terminal-tab')
            settings_tab.press('Control+Shift+t')
            expect(window.locator('.xterm-helper-textarea')).to_be_visible()
            expect(close_session).to_have_count(1)
            close_session.click()
            expect(dialog).to_be_visible()
            settings_tab.press('Control+Shift+w')
            expect(page.locator('.desktop-window.app-terminal:visible')).to_have_count(0)
            print('Verified terminal settings tabs, folder routing, live preferences and persistence after relaunch.')


if __name__ == '__main__':
    main()
