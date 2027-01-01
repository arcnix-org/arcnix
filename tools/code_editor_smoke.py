"""Exercise Devet through the desktop and the loopback SSH file transport."""
import time
from desktop_fixture import Desktop, Peer, ROOT, eventually, expect


def main():
    out = ROOT / 'artifacts/devet' / str(time.time_ns())
    out.mkdir(parents=True)
    with Peer(out / 'peer') as peer:
        source = peer.root / 'example.rs'
        source.write_bytes(b'\xef\xbb\xbf// original\r\nfn main() {}\r\n')
        folder = peer.root / 'src'
        folder.mkdir()
        (folder / 'lib.rs').write_text('pub fn hello() {}')
        config = peer.config([peer.profile('Devet')], out)
        config['config']['settings']['file_associations'] = {'rs': {'default': 'text_editor'}}
        with Desktop(out / 'desktop', config) as app:
            page = app.page
            errors = []
            page.on('pageerror', lambda error: errors.append(str(error)))
            app.connect()
            app.application('Files')
            app.file(source.name).dblclick()
            sheet = page.locator('.app-editor.active .editor-sheet')
            area = sheet.locator('textarea')
            expect(area).to_have_value('// original\nfn main() {}\n')
            expect(sheet.locator('.tok-keyword').first).to_have_text('fn')
            area.press('Control+End')
            page.keyboard.insert_text('// 中文 🦀')
            expect(area).to_have_value('// original\nfn main() {}\n// 中文 🦀')
            area.press('Control+z')
            expect(area).to_have_value('// original\nfn main() {}\n')
            area.press('Control+y')
            expect(area).to_have_value('// original\nfn main() {}\n// 中文 🦀')
            area.press('Control+f')
            find = sheet.locator('.devet-find')
            find.fill('main')
            find.press('Enter')
            eventually(lambda: area.evaluate('el => el.value.slice(el.selectionStart,el.selectionEnd)') == 'main')
            find.press('Escape')
            area.press('Control+s')
            eventually(lambda: source.read_bytes().endswith('\r\n// 中文 🦀'.encode()))
            assert source.read_bytes().startswith(b'\xef\xbb\xbf// original\r\n')
            tree = page.locator('.app-editor.active .explorer-tree')
            tree.get_by_role('button', name='src', exact=True).click()
            tree.get_by_role('button', name='lib.rs', exact=True).click()
            expect(area).to_have_value('pub fn hello() {}')
            expect(tree.locator('.current')).to_contain_text('lib.rs')
            expect(page.locator('.editor-tab-item')).to_have_count(2)
            app.screenshot('devet.png')
            page.locator('.explorer-search').click()
            page.locator('.explorer-filter').fill('lib')
            expect(tree.locator('.explorer-row')).to_have_count(1)
            page.locator('.explorer-toggle').click()
            tree.get_by_role('button', name='example.rs', exact=True).click()
            expect(area).to_have_value('// original\nfn main() {}\n// 中文 🦀')
            tree.get_by_role('button', name='src', exact=True).click()
            expect(tree.get_by_role('button', name='lib.rs', exact=True)).to_have_count(0)
            page.locator('.explorer-toggle').click()
            expect(tree).to_be_hidden()
            page.locator('.explorer-toggle').click()
            expect(tree).to_be_visible()
            assert not errors, errors


if __name__ == '__main__':
    main()
