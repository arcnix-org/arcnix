"""Exercise the shared Devet explorer and Glitty panel against an isolated SSH peer."""
import time
from desktop_fixture import Desktop, Peer, ROOT, eventually, expect


def main():
    out = ROOT / 'artifacts/editor-workspace' / str(time.time_ns())
    out.mkdir(parents=True)
    with Peer(out / 'peer') as peer:
        project = peer.root / 'my project'
        project.mkdir()
        (project / 'README.md').write_text('# Project')
        with Desktop(out / 'desktop', peer.config([peer.profile('Workspace')], out)) as app:
            page = app.page
            page.set_default_timeout(5000)
            errors = []
            page.on('pageerror', lambda error: errors.append(str(error)))
            app.connect()
            app.application('Code Editor')
            editor = page.locator('.app-editor.active')
            tree = editor.locator('.explorer-tree')
            area = editor.locator('.editor-sheet textarea')
            root = editor.locator('.explorer-root')

            def node(name):
                return tree.get_by_role('button', name=name, exact=True)

            def run(target, action, name=None):
                target.click(button='right')
                editor.locator(f'.explorer-context:popover-open [data-action="{action}"]').click()
                if name:
                    prompt = editor.locator('.explorer-prompt input')
                    prompt.fill(name)
                    prompt.press('Enter')

            editor.locator('.editor-open-folder').click()
            picker = page.get_by_role('dialog', name='Open Folder…', exact=True)
            picker.get_by_role('button', name='my project', exact=True).click()
            expect(picker.locator('.breadcrumbs')).to_contain_text('my project')
            picker.get_by_role('button', name='Open', exact=True).click()
            expect(root).to_have_text('/my project')
            expect(node('README.md')).to_be_visible()
            run(root, 'mkdir', 'src')
            expect(node('src')).to_be_visible()
            run(node('src'), 'file', 'hello.rs')
            expect(node('hello.rs')).to_be_visible()
            expect(area).to_be_enabled()
            area.fill('fn main() {}')
            run(node('src'), 'delete')
            expect(page.locator('.file-delete-dialog')).to_have_count(0)
            expect(area).to_have_value('fn main() {}')
            expect(editor.locator('.editor-tab.dirty')).to_be_visible()
            area.press('Control+s')
            eventually(lambda: (project / 'src/hello.rs').read_text() == 'fn main() {}')
            expect(editor.locator('.editor-tab.dirty')).to_have_count(0)
            run(node('hello.rs'), 'rename', 'main.rs')
            expect(node('main.rs')).to_be_visible()
            expect(editor.locator('.editor-tab-label')).to_have_text('main.rs')
            run(node('src'), 'rename', 'source')
            node('source').click()
            expect(node('main.rs')).to_be_visible()
            expect(editor.locator('.editor-crumbs')).to_contain_text('source')
            area.fill('fn main() { println!("Glitty"); }')
            expect(editor.locator('.editor-tab.dirty')).to_be_visible()
            area.press('Control+s')
            eventually(lambda: 'Glitty' in (project / 'source/main.rs').read_text())
            expect(editor.locator('.editor-tab.dirty')).to_have_count(0)
            run(node('source'), 'shell')
            lines = editor.locator('.editor-terminal .glitty-lines')
            expect(lines).to_contain_text('Arcnix terminal fixture', timeout=15000)
            lines.click()
            page.keyboard.type('pwd')
            page.keyboard.press('Enter')
            expect(lines).to_contain_text('/my project/source')
            app.screenshot('workspace.png')
            app.application('Terminal')
            expect(page.locator('.app-terminal.active .glitty-lines')).to_contain_text('/my project/source')
            app.application('Code Editor')
            expect(lines).to_contain_text('/my project/source')
            lines.click()
            page.keyboard.type('ec')
            expect(editor.locator('.editor-terminal .glitty-suggestion')).to_have_text('ho')
            page.keyboard.press('ArrowRight')
            expect(lines).to_contain_text('$ echo')
            page.keyboard.type(' docked')
            page.keyboard.press('Enter')
            eventually(lambda: any(line == 'docked' for line in lines.inner_text().splitlines()))
            expect(page.locator('.terminal-input-bridge')).to_have_count(1)
            editor.locator('.editor-panel-hide').click()
            expect(lines).to_have_count(0)
            editor.locator('.editor-terminal-toggle').click()
            expect(lines).to_contain_text('/my project/source')
            run(node('source'), 'delete')
            review = page.get_by_role('dialog', name='Delete permanently', exact=True)
            review.get_by_role('button', name='Cancel', exact=True).click()
            assert (project / 'source/main.rs').exists()
            run(node('source'), 'delete')
            review.get_by_role('button', name='Delete permanently', exact=True).click()
            expect(node('source')).to_have_count(0)
            expect(editor.locator('.editor-tab-label')).to_have_count(0)
            assert not (project / 'source').exists()
            assert not errors, errors


if __name__ == '__main__':
    main()
