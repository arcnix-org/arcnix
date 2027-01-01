"""Exercise the shared two-row launcher on an isolated SSH desktop."""
import re
import time
from desktop_fixture import Desktop, Peer, ROOT, expect


def main():
    out = ROOT / 'artifacts/file-tools' / str(time.time_ns())
    with Peer(out / 'peer') as peer:
        folder = peer.root / 'project folder'
        folder.mkdir()
        (folder / 'source.txt').write_text('a project file')
        (peer.root / 'readme.txt').write_text('hello from root')
        with Desktop(out / 'desktop', peer.config([peer.profile('Files')], out)) as app:
            app.connect()
            page = app.page
            editor = page.locator('.desktop-window.app-editor.active')
            menu = page.locator('.file-context-menu:visible')
            files = page.locator('.desktop-window.app-files.active')
            primary = menu.get_by_role('button', name='Terminal here', exact=True)
            submenu = menu.locator('.file-open-submenu:visible')
            app.application('Files')
            app.file('project folder').click(button='right')
            expect(menu.get_by_role('button', name='Code Editor here', exact=True)).to_be_enabled()
            expect(menu.locator('.file-tool')).to_have_count(2)
            expect(primary.locator('.glyph-chevron-right')).to_have_count(0)
            expect(primary.locator('xpath=ancestor::*[contains(@class,"file-open-branch")]')).to_have_count(0)
            primary.hover()
            expect(submenu).to_have_count(0)
            primary.press('ArrowRight')
            expect(submenu).to_have_count(0)
            expect(primary).to_be_focused()
            primary.press('ArrowUp')
            expect(menu.get_by_role('button', name='Code Editor here', exact=True)).to_be_focused()
            page.keyboard.press('ArrowDown')
            expect(primary).to_be_focused()
            menu.screenshot(path=out / 'folder.png')
            app.action('Code Editor here')
            expect(editor.locator('.explorer-root')).to_have_text('/project folder')
            expect(editor.locator('.explorer-tree')).to_contain_text('source.txt')
            app.application('Files')
            app.file('readme.txt').click(button='right')
            app.action('Open in Code Editor')
            expect(editor.locator('textarea.remote-editor-content')).to_have_value('hello from root')
            app.application('Files')
            listing = files.locator('.files-pane .file-list-container')
            box = listing.bounding_box()
            listing.click(button='right', position=dict(x=box['width'] - 12, y=box['height'] - 12))
            expect(menu.get_by_role('button', name='Code Editor here', exact=True)).to_be_enabled()
            primary.hover()
            menu.screenshot(path=out / 'blank.png')
            gaps = menu.evaluate("""menu => [...menu.querySelectorAll(':scope > .file-menu-group')].slice(1)
                .map(group => {
                    const rect=group.getBoundingClientRect();
                    return [rect.top-group.previousElementSibling.getBoundingClientRect().bottom,
                            group.firstElementChild.getBoundingClientRect().top-rect.top-1];
                })""")
            assert gaps and all(abs(a-4)<0.2 and abs(b-4)<0.2 for a,b in gaps), gaps
            labels = menu.get_by_role('button').all_text_contents()
            expect(menu.get_by_role('button', name='Visible columns')).to_have_count(0)
            page.keyboard.press('Escape')
            current = files.get_by_role('button', name='Current folder actions', exact=True)
            view = files.get_by_role('button', name='File view options', exact=True)
            app.file('readme.txt').click()
            current.click()
            expect(menu.get_by_role('button')).to_have_text(labels)
            expect(menu.get_by_role('button', name='Open with')).to_have_count(0)
            expect(app.file('readme.txt').locator('..')).to_have_class(re.compile('row-selected'))
            page.keyboard.press('Escape')
            expect(current).to_be_focused()
            expect(app.file('readme.txt').locator('..')).to_have_class(re.compile('row-selected'))
            view.click()
            settings = files.locator('.file-actions-menu')
            def check_sizes():
                slider = settings.get_by_role('slider', name='File icon size')
                slider.focus()
                expect(slider).to_be_focused()
                assert settings.evaluate('menu => menu.scrollWidth <= menu.clientWidth')
                buttons = settings.locator('.file-size-presets button')
                expect(buttons).to_have_count(4)
                for button in buttons.all():
                    expect(button).to_be_in_viewport(ratio=0.99)
                    assert button.evaluate('b => b.scrollWidth <= b.clientWidth')
                gaps = settings.locator('.file-view-sizes').evaluate('''group => {
                    const rect = selector => group.querySelector(selector).getBoundingClientRect();
                    const slider = rect('.icon-size-slider');
                    const buttons = [...group.querySelectorAll('.file-size-presets button')]
                        .map(button => button.getBoundingClientRect());
                    return [slider.top - rect('.file-view-heading').bottom,
                            rect('.icon-size-value').left - slider.right,
                            buttons[0].top - slider.bottom,
                            ...buttons.slice(1).map((button, i) => button.left - buttons[i].right)];
                }''')
                assert len(gaps) == 6 and min(gaps[:3]) >= 8 and min(gaps[3:]) >= 5, gaps

            expect(settings.get_by_role('button', name='Visible columns')).to_be_visible()
            check_sizes()
            expect(settings.get_by_role('button', name='Icon grid')).to_have_count(0)
            page.keyboard.press('Escape')
            original = files.evaluate('el => el.style.width')
            files.evaluate("el => el.style.setProperty('width', '560px', 'important')")
            try:
                expect(files.locator('.view-switch')).to_be_hidden()
                view.click()
                expect(settings.get_by_role('button', name='Icon grid', exact=True)).to_be_visible()
                expect(settings.get_by_role('button', name='Detailed list', exact=True)).to_be_visible()
                check_sizes()
                files.screenshot(path=out / 'compact.png')
                page.keyboard.press('Escape')
            finally:
                files.evaluate('(el, width) => el.style.width = width', original)
            app.file('project folder').click()
            current.click()
            expect(menu.get_by_role('button')).to_have_text(labels)
            files.screenshot(path=out / 'actions.png')
            app.action('Code Editor here')
            expect(editor.locator('.explorer-root')).to_have_text('/')
            expect(editor.locator('.explorer-tree')).to_contain_text('readme.txt')
            expect(editor.locator('textarea.remote-editor-content')).to_have_value('hello from root')
            app.application('Files')
            app.file('project folder').click(button='right')
            bounds = primary.bounding_box()
            primary.click(position=dict(x=bounds['width'] - 8, y=bounds['height'] / 2))
            terminal = page.locator('.desktop-window.app-terminal.active')
            expect(terminal.locator('.glitty-lines')).to_contain_text('Arcnix terminal fixture')
            terminal.locator('.glitty textarea').focus()
            page.keyboard.type('pwd')
            page.keyboard.press('Enter')
            expect(terminal.locator('.glitty-lines')).to_contain_text('/project folder')
            print('Verified folder, file and blank space, keyboard, hover and separator gaps', gaps)


if __name__ == '__main__':
    main()
