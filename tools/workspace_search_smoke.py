"""Search, navigate and safely replace across SSH or native desktop workspaces."""
import argparse
from contextlib import ExitStack
from pathlib import Path
import tempfile
import time
from desktop_fixture import Desktop, Peer, ROOT, eventually, expect


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--native', action='store_true', help='Use a temporary folder in the local home directory')
    native = parser.parse_args().native
    out = ROOT / 'artifacts/workspace-search' / str(time.time_ns())
    out.mkdir(parents=True)
    with ExitStack() as stack:
        peer = stack.enter_context(Peer(out / 'peer'))
        project = peer.root / 'project'
        if native:
            project = Path(stack.enter_context(tempfile.TemporaryDirectory(
                prefix='arcnix-search-', dir=Path.home())))
        (project / 'src').mkdir(parents=True)
        (project / '.git').mkdir()
        ignored = project / '.git/config'
        ignored.write_bytes(b'needle99')
        (project / 'binary').write_bytes(b'\0needle99')
        main_file = project / 'main.txt'
        other = project / 'src/other.txt'
        before = '\ufeffHello\r\n🙂 needle42\r\n'.encode()
        main_file.write_bytes(before)
        other.write_bytes(b'needle24')
        with Desktop(out / 'desktop', peer.config([peer.profile('Search')], out)) as app:
            page = app.page
            page.set_default_timeout(5000)
            errors = []
            page.on('pageerror', lambda error: errors.append(str(error)))
            if native:
                page.locator('.server-explorer').get_by_role(
                    'button', name='Try the local desktop', exact=True).click()
                page.get_by_role('dialog', name='Try the local desktop', exact=True).get_by_role(
                    'button', name='Read-write mode', exact=True).click()
                expect(page.locator('.desktop-dock')).to_be_visible()
            else:
                app.connect()
            app.application('Code Editor')
            editor = page.locator('.app-editor.active')
            area = editor.locator('.editor-sheet textarea')
            editor.locator('.editor-open-folder').click()
            picker = page.get_by_role('dialog', name='Open Folder…', exact=True)
            picker.get_by_role('button', name=project.name, exact=True).click()
            expect(picker.get_by_role('button', name=project.name, exact=True)).to_have_attribute('aria-pressed', 'true')
            picker.get_by_role('button', name='Open', exact=True).click()
            expect(editor.locator('.explorer-root')).to_contain_text(project.name)

            editor.locator('.editor-search-workspace').click()
            pane = editor.locator('.workspace-search')
            pane.locator('.ws-option').last.click()
            query = pane.locator('.ws-query')
            query.fill(r'needle(\d+)')
            expect(pane.locator('.ws-run')).to_be_enabled()
            query.press('Enter')
            expect(pane.locator('.ws-file')).to_have_count(2)
            expect(pane.locator('.ws-path')).to_have_text(['main.txt', 'src/other.txt'])
            for index, expected in [(1, 'needle24'), (0, 'needle42')]:
                pane.locator('.ws-hit').nth(index).click()
                expect(area).to_be_enabled()
                eventually(lambda: area.evaluate(
                    'el => el.value.slice(el.selectionStart,el.selectionEnd)') == expected)

            editor.locator('.editor-tab-item').filter(has_text='other.txt').locator('.editor-tab-close').click()
            expect(editor.locator('.editor-tab')).to_have_count(1)
            replacement = pane.locator('.ws-replacement')
            area.press('Control+Shift+f')
            expect(query).to_be_focused()
            query.press('Control+Shift+h')
            expect(replacement).to_be_focused()
            replacement.fill('pin$1')
            replacement.press('Enter')
            apply = pane.locator('.ws-apply')
            summary = pane.locator('.ws-summary')
            expect(apply).to_contain_text('(2)')
            expect(pane.locator('.ws-inserted')).to_have_text(['pin42', 'pin24'])
            assert main_file.read_bytes() == before
            app.screenshot('preview.png')
            other.write_bytes(b'changed needle24')
            apply.click()
            expect(summary).to_contain_text('changed')
            assert main_file.read_bytes() == before

            pane.locator('.ws-preview').click()
            expect(apply).to_contain_text('(2)')
            pane.locator('.ws-include').last.uncheck()
            expect(apply).to_contain_text('(1)')
            apply.click()
            expect(summary).to_contain_text('1 file updated')
            assert main_file.read_bytes() == before.replace(b'needle', b'pin')
            assert other.read_bytes() == b'changed needle24'
            expect(area).to_have_value('Hello\n🙂 pin42\n')
            area.fill('needle123')
            expect(editor.locator('.editor-tab.dirty')).to_be_visible()
            pane.locator('.ws-preview').click()
            expect(pane.locator('.ws-include').first).to_be_disabled()
            expect(pane.locator('.ws-original').first).to_have_text('needle123')
            expect(apply).to_contain_text('(1)')
            apply.click()
            expect(summary).to_contain_text('1 file updated')
            expect(area).to_have_value('needle123')
            assert main_file.read_bytes() == before.replace(b'needle', b'pin')
            assert other.read_bytes() == b'changed pin24'
            assert ignored.read_bytes() == b'needle99'
            assert not errors, errors


if __name__ == '__main__':
    main()
