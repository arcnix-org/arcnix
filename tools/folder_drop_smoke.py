"""Exercise external directory drops through WebView2 and loopback SFTP."""
import re
import time

from desktop_fixture import Desktop, Peer, ROOT, eventually, expect


def drop(page, target, *paths):
    expect(target).to_have_class(re.compile('files-upload-ready'))
    # Window opening can animate the target after its first layout.
    target.hover(trial=True)
    box = target.bounding_box()
    session = page.context.new_cdp_session(page)
    data = dict(items=[], files=[str(path) for path in paths], dragOperationsMask=1)
    try:
        for event in ('dragEnter', 'dragOver', 'drop'):
            session.send('Input.dispatchDragEvent', dict(type=event, data=data,
                         x=box['x'] + box['width'] / 2, y=box['y'] + box['height'] / 2))
            if event == 'dragOver':
                expect(target.locator('> .file-drop-hint')).to_contain_text('folders will be merged')
                expect(target.locator('> .file-drop-hint')).to_be_visible()
    finally:
        session.detach()


def main():
    out = ROOT / 'artifacts/folder-drop' / f'run-{time.time_ns()}'
    local = out / 'local'
    tree = local / '目录'
    nested = tree / 'nested'
    (nested / 'empty').mkdir(parents=True)
    (nested / 'same.txt').write_bytes(b'incoming')
    (tree / 'same.txt').write_bytes(b'top level')
    # Chromium returns at most 100 entries per directory read.
    for index in range(102):
        (tree / f'empty-{index:03}').mkdir()
    loose = local / 'loose.txt'
    loose.write_bytes(b'loose')
    empty = local / 'empty folder'
    empty.mkdir()
    with Peer(out / 'peer') as peer:
        remote = peer.root / tree.name
        (remote / 'nested').mkdir(parents=True)
        old = remote / 'nested/same.txt'
        old.write_bytes(b'original')
        untouched = remote / 'remote-only.txt'
        untouched.write_bytes(b'retain')
        home = peer.root / 'home/arcnix'
        home.mkdir(parents=True, exist_ok=True)
        with Desktop(out / 'desktop', peer.config([peer.profile('Folder drops')], local)) as app:
            page = app.page
            page.emulate_media(reduced_motion='reduce')
            errors = []
            page.on('pageerror', lambda err: errors.append(str(err)))
            app.connect()
            pane = page.locator('.remote-slot:visible .file-pane')
            drop(page, pane, tree, loose)
            conflict = page.get_by_role('dialog', name='Destination file exists')
            expect(conflict).to_be_visible(timeout=60000)
            expect(conflict).to_contain_text('/目录/nested/same.txt')
            assert 'arcnix-upload-' not in conflict.inner_text()
            assert old.read_bytes() == b'original'
            conflict.get_by_role('button', name='Skip file', exact=True).click()
            eventually(lambda: (remote / 'same.txt').read_bytes() == b'top level')
            eventually(lambda: (peer.root / loose.name).read_bytes() == b'loose')
            assert old.read_bytes() == b'original' and untouched.read_bytes() == b'retain'
            assert (remote / 'nested/empty').is_dir()
            assert {p.name for p in remote.glob('empty-*')} == {p.name for p in tree.glob('empty-*')}
            expect(page.locator('.queue-job').filter(has_text=tree.name)).to_contain_text('Merged into the existing folder')

            expect(app.file(loose.name)).to_be_visible()

            # A file cannot replace a directory or vice versa.
            clash = local / 'type clash'
            clash.mkdir()
            (peer.root / clash.name).write_bytes(b'keep file')
            (peer.root / empty.name).mkdir()
            child = peer.root / empty.name / 'keep'
            child.write_bytes(b'keep child')
            wrong_type = out / empty.name
            wrong_type.write_bytes(b'file')
            drop(page, pane, clash, wrong_type)
            for source in (clash, wrong_type):
                job = page.locator('.queue-job').filter(has_text=source.name)
                expect(job.locator('.job-status')).to_contain_text('Failed')
            assert (peer.root / clash.name).read_bytes() == b'keep file'
            assert child.read_bytes() == b'keep child'

            app.workspace('Desktop')
            canvas = page.locator('.desktop-canvas:visible')
            drop(page, canvas, empty, loose)
            desktop = home / 'Desktop'
            eventually(lambda: (desktop / loose.name).read_bytes() == b'loose')
            assert (desktop / empty.name).is_dir()
            expect(canvas.locator('.desktop-shortcut.desktop-file').filter(has_text=empty.name)).to_be_visible()
            app.application('Files')
            files = page.locator('.files-pane:visible')
            incoming = local / 'Files drop'
            incoming.mkdir()
            (incoming / 'zero').touch()
            (peer.root / incoming.name).mkdir()
            existing = peer.root / incoming.name / 'zero'
            existing.write_bytes(b'old bytes')
            drop(page, files, incoming)
            expect(conflict).to_be_visible()
            expect(conflict).to_contain_text('/Files drop/zero')
            conflict.get_by_role('button', name='Conflict action: Overwrite', exact=True).click()
            conflict.get_by_role('button', name='Overwrite file', exact=True).click()
            expect(conflict).to_be_hidden()
            page.locator('.workspace-header .desktop-transfers').get_by_role('button', name=re.compile('^Upload details')).click()
            job = page.get_by_role('dialog', name='Upload details').locator('.queue-job').filter(has_text=incoming.name)
            expect(job.locator('.job-status')).to_have_text('Completed', timeout=20000)
            assert existing.read_bytes() == b''
            assert not errors, errors
    print('External folder drops, merge, skip, overwrite and both type conflicts passed.')


if __name__ == '__main__':
    main()
