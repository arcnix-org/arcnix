"""Drive Source Control against an isolated nested local worktree in WebView2."""
from pathlib import Path
import subprocess
import tempfile
import time

from desktop_fixture import Desktop, Peer, ROOT, expect


def main():
    out = ROOT / 'artifacts/editor-git' / str(time.time_ns())
    out.mkdir(parents=True)
    cfg = dict(version=1, config=dict(servers=[], groups=[], trusted_hosts=[],
        local_directory=str(out / 'transfer'), settings=dict(language='English', theme='Light')))
    with tempfile.TemporaryDirectory(prefix='arcnix-git-', dir=Path.home()) as temp:
        root = Path(temp)

        def git(*args):
            return subprocess.check_output(['git', *args], cwd=root, text=True, encoding='utf-8').strip()

        git('init', '--quiet', '--initial-branch=main')
        for key, value in [('user.name', 'Editor Git fixture'), ('user.email', 'test@example.invalid'),
                           ('commit.gpgSign', 'false'), ('core.hooksPath', '.git/no-hooks'),
                           ('core.autocrlf', 'false')]:
            git('config', key, value)
        folder = root / 'src'
        folder.mkdir()
        original = folder / 'sample.rs'
        original.write_text('fn original() {}\n', encoding='utf-8')
        git('add', '--', 'src/sample.rs')
        git('commit', '--quiet', '-m', 'Original')
        original.write_text('fn edited() {}\n', encoding='utf-8')
        extra = root / "other file.txt"
        extra.write_text('Untracked\n', encoding='utf-8')
        with Desktop(out, cfg) as app:
            page = app.page
            errors = []
            page.on('pageerror', lambda error: errors.append(str(error)))
            page.locator('.server-explorer').get_by_role('button', name='Try the local desktop', exact=True).click()
            page.get_by_role('button', name='Read-write mode', exact=True).click()
            expect(page.locator('.connection-state')).to_have_text('Connected locally', timeout=30000)
            app.application('Code Editor')
            editor = page.locator('.app-editor.active')
            editor.locator('.editor-scm-toggle').click()
            pane = editor.locator('.scm-pane')
            expect(pane.locator('.scm-feedback')).to_contain_text('not in a Git repository', timeout=20000)
            expect(pane.locator('.scm-open')).to_be_visible()
            expect(pane.locator('.scm-branch')).to_be_hidden()
            expect(pane.locator('.scm-message')).to_be_hidden()
            expect(pane.locator('.scm-commit')).to_be_hidden()
            pane.screenshot(path=out / 'empty.png')
            editor.locator('.explorer-toggle').click()
            tree = editor.locator('.explorer-tree')
            tree.get_by_role('button', name=root.name, exact=True).click(button='right')
            editor.locator('.explorer-context:popover-open [data-action="folder"]').click()
            tree.get_by_role('button', name='src', exact=True).click(button='right')
            editor.locator('.explorer-context:popover-open [data-action="folder"]').click()
            expect(tree.get_by_role('button', name='sample.rs', exact=True)).to_be_visible()
            editor.locator('.editor-scm-toggle').click()
            pane = editor.locator('.scm-pane')
            expect(pane.locator('.scm-branch-name')).to_have_text('main', timeout=20000)
            expect(pane.locator('.scm-file')).to_have_count(2)
            tracked = pane.locator('.scm-file').filter(has_text='sample.rs')
            tracked.locator('.scm-path').click()
            diff = editor.locator('.scm-diff')
            expect(diff.locator('.scm-added')).to_contain_text('fn edited')
            expect(diff.locator('.scm-removed')).to_contain_text('fn original')
            app.screenshot('changes.png')
            diff.locator('.scm-close').click()
            tracked.locator('.scm-stage').click()
            expect(tracked.locator('.scm-unstage')).to_be_enabled()
            assert git('diff', '--cached', '--name-only') == 'src/sample.rs'
            tracked.locator('.scm-unstage').click()
            expect(tracked.locator('.scm-stage')).to_be_enabled()
            assert not git('diff', '--cached', '--name-only')
            tracked.locator('.scm-stage').click()
            expect(tracked.locator('.scm-unstage')).to_be_enabled()
            pane.locator('.scm-message').fill('Review staged edits')
            git('add', '--', extra.name)
            pane.locator('.scm-commit').click()
            expect(pane.locator('.scm-feedback')).to_contain_text('Index changed')
            assert git('log', '-1', '--format=%s') == 'Original'
            git('reset', '--quiet', '--', extra.name)
            pane.locator('.scm-refresh').click()
            expect(pane.locator('.scm-commit')).to_be_enabled()
            pane.locator('.scm-commit').click()
            expect(pane.locator('.scm-feedback')).to_have_text('Commit created', timeout=15000)
            assert git('log', '-1', '--format=%s') == 'Review staged edits'
            assert git('ls-files') == 'src/sample.rs'
            pane.locator('.scm-history-toggle').click()
            entries = pane.locator('.scm-entry')
            expect(entries).to_have_count(2, timeout=15000)
            expect(entries.first).to_contain_text('Review staged edits')
            expect(entries.first).to_contain_text('Editor Git fixture')
            expect(pane.locator('.scm-message')).to_be_hidden()
            entries.first.click()
            expect(diff.locator('.scm-added')).to_contain_text('fn edited')
            expect(diff.locator('.scm-removed')).to_contain_text('fn original')
            page.locator('.desktop-window.app-editor.active').screenshot(path=out / 'history.png')
            entries.last.click()
            expect(diff.locator('.scm-added')).to_contain_text('fn original')
            pane.locator('.scm-history-toggle').click()
            expect(pane.locator('.scm-message')).to_be_visible()
            expect(diff).to_be_hidden()
            assert not errors, errors
            print('Source Control diff, stage, unstage, stale index and explicit local commit passed')


    with Peer(out / 'peer') as peer, Desktop(out / 'remote', peer.config([peer.profile('Git')], out)) as app:
        app.connect()
        app.application('Code Editor')
        app.page.locator('.editor-scm-toggle').click()
        pane = app.page.locator('.scm-pane')
        expect(pane.locator('.scm-feedback')).to_contain_text('Git was not found on the server', timeout=15000)
        expect(pane.locator('.scm-commit')).to_be_hidden()
        expect(pane.locator('.scm-refresh')).to_be_enabled()


if __name__ == '__main__':
    main()
