"""Mixed Office tabs, PDF edits, save safety and history on owned local/SFTP files."""
from pathlib import Path
import tempfile
import time

import fitz  # PyMuPDF, independent of Syntra

from desktop_fixture import Desktop, Peer, ROOT, eventually, expect
from office_reader_smoke import fixtures, office_page
from pdf_reader_smoke import fixture


def check_saved(path):
    with fitz.open(path) as pdf:
        assert len(pdf) == 3
        assert '中文 PDF' in pdf[0].get_text(), pdf[0].get_text()
        assert any(abs((item.get('fill_opacity') or 1) - .35) < .01
                   for item in pdf[0].get_drawings())


def exercise(app, folder, remote):
    p = app.page
    app.file('Notes.pdf').dblclick()
    win = p.locator('.desktop-window.app-office.active')
    reader = win.locator('.pdf-reader')
    sheet = reader.locator('.pdf-sheet')
    original = folder / 'Notes.pdf'
    source = original.read_bytes()

    def button(key):
        return reader.locator('.pdf-' + key)

    def edit(key):
        previous = sheet.locator('.pdf-strips img').first.get_attribute('src')
        button(key).click()
        eventually(lambda: sheet.locator('.pdf-strips img').first.get_attribute('src') != previous)
        expect(button('right')).to_be_enabled()

    def place(key):
        previous = sheet.locator('.pdf-strips img').first.get_attribute('src')
        button(key).click()
        box = sheet.bounding_box()
        x, y = box['x'] + box['width']*.2, box['y'] + box['height']*.52
        p.mouse.move(x, y)
        p.mouse.down()
        if key == 'highlight':
            p.mouse.move(x+90, y+16, steps=5)
        p.mouse.up()
        if key == 'text':
            field = button('note-text')
            expect(field).to_be_focused()
            field.fill('中文 PDF')
            reader.get_by_label('Font size').select_option('18')
            win.screenshot(path=str(app.out/'pdf-note.png'))
            field.press('Enter')
        else:
            button(key).click()
        eventually(lambda: sheet.locator('.pdf-strips img').first.get_attribute('src') != previous)

    try:
        expect(sheet).to_be_visible(timeout=30000)
        expect(reader.get_by_role('toolbar')).to_be_visible()
        reader.get_by_role('menubar').get_by_role('menuitem', name='Edit', exact=True).click()
        expect(reader.get_by_role('menuitem', name='Undo')).to_be_disabled()
        p.keyboard.press('Escape')
        expect(reader.get_by_role('menuitem', name='Undo')).to_be_hidden()
        edit('right')
        assert sheet.bounding_box()['width'] > sheet.bounding_box()['height']
        edit('undo')
        expect(button('save')).to_be_disabled()
        edit('redo')
        edit('left')
        edit('later')
        expect(button('page-number')).to_have_value('2')
        expect(reader.locator('.textLayer')).to_contain_text('Field notes  /  1')
        edit('earlier')
        edit('delete')
        expect(button('total')).to_have_text('/ 2')
        edit('undo')
        expect(button('total')).to_have_text('/ 3')
        place('highlight')
        place('text')
        expect(reader.locator('.textLayer')).to_contain_text('中文 PDF')
        win.screenshot(path=str(app.out/'pdf-edit.png'))
        win.locator('.window-close').click()
        confirm = p.get_by_role('dialog', name='Discard unsaved changes?')
        expect(confirm).to_contain_text('Notes.pdf')
        confirm.get_by_role('button', name='Keep editing').click()
        win.locator('.office-open').click()
        picker = p.get_by_role('dialog', name='Open Office document')
        picker.get_by_role('button', name='预算.xlsx', exact=True).click()
        picker.get_by_role('button', name='Open', exact=True).click()
        expect(office_page(app, '/document', '.reader-paper').locator('.reader-paper')).to_contain_text('First sheet')
        expect(win.locator('.window-tab-select')).to_have_count(2)
        win.locator('.window-tab-select').filter(has_text='Notes.pdf').click()
        expect(reader.locator('.textLayer')).to_contain_text('中文 PDF')
        expect(button('undo')).to_be_enabled()
        if remote:
            button('save').click()
            expect(win.locator('.office-message')).to_contain_text('Saved to server', timeout=30000)
            assert original.read_bytes() != source
            check_saved(original)
            edit('delete')
            original.write_bytes(source)
            button('save').click()
            expect(win).to_contain_text('Local copy pending upload', timeout=30000)
            assert original.read_bytes() == source
            # Save a distinct copy without overwriting the conflicted server file.
            button('copy').click()
            picker = p.get_by_role('dialog', name='Save as…')
            picker.get_by_role('textbox', name='File name').fill('Remote copy')
            picker.get_by_role('button', name='Save', exact=True).click()
            expect(win.locator('.office-message')).to_have_text('Saved PDF copy.', timeout=30000)
            assert (folder/'Remote copy.pdf').read_bytes() != source
            assert original.read_bytes() == source
            return
        button('copy').click()
        picker = p.get_by_role('dialog', name='Save as…')
        picker.get_by_role('textbox', name='File name').fill('Saved')
        picker.get_by_role('button', name='Save', exact=True).click()
        copy = folder / 'Saved.pdf'
        expect(win.locator('.office-message')).to_contain_text('Saved PDF copy.')
        assert original.read_bytes() == source and copy.read_bytes() != source
        check_saved(copy)
        edit('delete')
        button('save').click()
        p.get_by_role('dialog', name='Save to the current file?').get_by_role('button', name='Save', exact=True).click()
        expect(win.locator('.office-message')).to_have_text('Document saved.')
        win.locator('.window-close').click()
        expect(win).to_have_count(0)
        app.file('Saved.pdf').dblclick()
        expect(button('total')).to_have_text('/ 2')
        expect(reader.get_by_role('toolbar')).to_be_visible()
        reader.get_by_role('menubar').get_by_role('menuitem', name='Edit', exact=True).click()
        expect(reader.get_by_role('menuitem', name='Undo')).to_be_disabled()
        p.keyboard.press('Escape')
        expect(reader.get_by_role('menuitem', name='Undo')).to_be_hidden()
        edit('right')
        copy.write_bytes(source)
        button('save').click()
        p.get_by_role('dialog', name='Save to the current file?').get_by_role('button', name='Save', exact=True).click()
        expect(win.locator('.office-message')).to_contain_text('changed since it was opened')
        assert copy.read_bytes() == source
        win.locator('.window-close').click()
        confirm.get_by_role('button', name='Discard changes').click()
        expect(win).to_have_count(0)
    except Exception:
        if not p.is_closed():
            p.screenshot(path=str(app.out/'failure.png'))
            print(p.locator('body').inner_text()[-850:].encode('ascii','replace'), flush=True)
        raise


def main():
    out = ROOT/'artifacts/office-pdf'/str(time.time_ns())
    print(out, flush=True)
    config = dict(version=1, config=dict(servers=[], groups=[], trusted_hosts=[],
                  settings=dict(language='English', default_ssh_import_prompt_seen=True)))
    with tempfile.TemporaryDirectory(dir=Path.home()) as d:
        folder = Path(d)
        fixtures(folder)
        fixture(folder/'Notes.pdf')
        with Desktop(out/'local', config) as app:
            p = app.page
            p.get_by_role('button', name='Try the local desktop', exact=True).click()
            p.get_by_role('button', name='Read-write mode', exact=True).click()
            expect(p.locator('.connection-state')).to_have_text('Connected locally')
            app.application('Files')
            app.file(folder.name).dblclick()
            exercise(app, folder, False)
    with Peer(out/'peer') as peer:
        fixtures(peer.root)
        fixture(peer.root/'Notes.pdf')
        with Desktop(out/'remote', peer.config([peer.profile('Office')], out)) as app:
            app.connect()
            exercise(app, peer.root, True)


if __name__ == '__main__':
    main()
