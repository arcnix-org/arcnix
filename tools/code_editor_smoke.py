"""Exercise Devet through the desktop and the loopback SSH file transport."""
import time
from desktop_fixture import Desktop, Peer, ROOT, eventually, expect


def main():
    out = ROOT / 'artifacts/devet' / str(time.time_ns())
    out.mkdir(parents=True)
    with Peer(out / 'peer') as peer:
        source = peer.root / 'example.rs'
        source.write_bytes(b'\xef\xbb\xbf// original\r\nfn main() {}\r\n')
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
            app.screenshot('devet.png')
            assert not errors, errors


if __name__ == '__main__':
    main()
