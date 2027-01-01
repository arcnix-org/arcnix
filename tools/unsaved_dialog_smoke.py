"""Exercise shared discard prompts against an isolated SSH peer."""
import time

from desktop_fixture import ROOT, Desktop, Peer, expect


def main():
    out = ROOT / 'artifacts' / 'unsaved-dialog' / str(time.time_ns())
    out.mkdir(parents=True)
    with Peer(out) as peer, Desktop(out, peer.config([peer.profile('Test')], out)) as app:
        page = app.page
        names = ['one.txt', 'two.txt', 'clean.txt']
        for name in names:
            (peer.root / name).write_text(name)
        app.connect()
        single = page.get_by_role('dialog', name='Discard unsaved changes?', exact=True)
        multiple = page.get_by_role('dialog', name='Discard unsaved changes in these files?', exact=True)
        app.file('one.txt').click(button='right')
        app.action('Open with')
        app.action('Code Editor')
        remote = page.locator('.remote-editor-modal')
        close = remote.get_by_role('button', name='Close dialog', exact=True)
        expect(remote.locator('.editor-code-lines')).to_contain_text('one.txt')
        app.replace_code('transfer draft')
        close.click()
        expect(single).to_contain_text('one.txt')
        page.keyboard.press('Escape')
        expect(remote.locator('.editor-code-lines')).to_contain_text('transfer draft')
        close.click()
        single.get_by_role('button', name='Discard changes').click()
        expect(single).to_have_count(0)
        expect(remote).to_have_count(0)

        editor = page.locator('.app-editor.active')
        for name in names:
            app.application('Files')
            app.file(name).dblclick()
            expect(editor.locator('.editor-code-lines:visible')).to_contain_text(name)
            if name != 'clean.txt':
                app.replace_code('draft for ' + name)
        close = editor.locator('.window-close')
        close.click()
        expect(multiple.locator('.unsaved-paths')).to_have_text('/one.txt\n/two.txt')
        keep = multiple.get_by_role('button', name='Keep editing')
        expect(keep).to_be_focused()
        keep.click()
        expect(multiple).to_have_count(0)
        close.click()
        multiple.get_by_role('button', name='Close dialog', exact=True).click()
        expect(multiple).to_have_count(0)
        tab = editor.get_by_role('button', name='Close file tab one.txt', exact=True)
        tab.click()
        expect(single.locator('.unsaved-paths')).to_have_text('/one.txt')
        page.keyboard.press('Escape')
        expect(editor.locator('.editor-code-lines:visible')).to_contain_text('draft for one.txt')
        editor.get_by_role('button', name='Close file tab clean.txt', exact=True).click()
        expect(editor.locator('.window-tab-item')).to_have_count(2)

        editor.locator('.window-tab-select').last.hover()
        page.mouse.down()
        canvas = page.locator('.desktop-canvas').bounding_box()
        page.mouse.move(canvas['x'] + 5, canvas['y'] + 5, steps=12)
        page.mouse.up()
        windows = page.locator('.desktop-window.app-editor:not(.hidden)')
        expect(windows).to_have_count(2)
        close.click()
        expect(single.locator('.unsaved-paths')).to_have_text('/two.txt')
        single.get_by_role('button', name='Discard changes').click()
        expect(windows).to_have_count(1)
        expect(editor.locator('.editor-code-lines:visible')).to_contain_text('draft for one.txt')
        close.click()
        expect(single.locator('.unsaved-paths')).to_have_text('/one.txt')
        single.get_by_role('button', name='Discard changes').click()
        expect(page.locator('.desktop-window.app-editor')).to_have_count(0)
        app.application('Code Editor')
        editor.get_by_role('button', name='File', exact=True).click()
        editor.locator('.editor-menu-popup:popover-open').get_by_role('button', name='New document', exact=True).click()
        app.replace_code('untitled draft')
        close.click()
        expect(single.locator('.unsaved-paths')).to_contain_text('Untitled')
        page.locator('.modal-scrim').click(position={'x': 5, 'y': 5})
        expect(editor.locator('.editor-code-lines:visible')).to_contain_text('untitled draft')
        close.click()
        single.get_by_role('button', name='Discard changes').click()
        expect(windows).to_have_count(0)
        for name in names:
            assert (peer.root / name).read_text() == name
    print('Transfer and desktop discard prompts preserved files and scoped drafts.')


if __name__ == '__main__':
    main()
