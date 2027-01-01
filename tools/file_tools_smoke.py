"""Exercise the shared two-row launcher on an isolated SSH desktop."""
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
            primary = menu.locator('.file-terminal-primary')
            options = menu.locator('.file-terminal-options')
            submenu = menu.locator('.file-terminal-split .file-open-submenu')
            app.application('Files')
            app.file('project folder').click(button='right')
            expect(menu.get_by_role('button', name='Code Editor here', exact=True)).to_be_enabled()
            primary.hover()
            expect(submenu).to_be_hidden()
            options.hover()
            expect(submenu.locator('button')).to_have_text(['New Terminal tab', 'New Terminal window'])
            primary.hover()
            expect(submenu).to_be_hidden()
            primary.press('ArrowRight')
            expect(submenu.locator('button').first).to_be_focused()
            page.keyboard.press('Escape')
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
            app.action('Code Editor here')
            expect(editor.locator('.explorer-root')).to_have_text('/')
            expect(editor.locator('.explorer-tree')).to_contain_text('readme.txt')
            expect(editor.locator('textarea.remote-editor-content')).to_have_value('hello from root')
            print('Verified folder, file and blank space, keyboard, hover and separator gaps', gaps)


if __name__ == '__main__':
    main()
