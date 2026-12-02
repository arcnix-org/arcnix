"""Exercise external directory drops through WebView2 and loopback SFTP."""
import hashlib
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
            if event == 'drop':
                released = time.perf_counter()
            session.send('Input.dispatchDragEvent', dict(type=event, data=data,
                         x=box['x'] + box['width'] / 2, y=box['y'] + box['height'] / 2))
            if event == 'dragOver':
                expect(target.locator('> .file-drop-hint')).to_contain_text('folders will be merged')
                expect(target.locator('> .file-drop-hint')).to_be_visible()
    finally:
        session.detach()
    return released


def verify_direct_uploads(app, peer, local):
    page = app.page
    # External drops should only transfer top-level File handles across the WebView boundary.
    page.evaluate("""() => {
        window.uploadReads = 0;
        const count = (prototype, method) => {
            const original = prototype[method];
            if (original) prototype[method] = function(...args) {
                window.uploadReads++;
                return original.apply(this, args);
            };
        };
        count(Blob.prototype, 'arrayBuffer');
        count(Blob.prototype, 'slice');
        count(DataTransferItem.prototype, 'webkitGetAsEntry');
    }""")
    bulk = local / 'bulk folder'
    bulk.mkdir()
    for i in range(128):
        (bulk / f'dir-{i:03}').mkdir()
    marker = bulk / 'first.txt'
    marker.write_bytes(b'before drop')
    large = bulk / 'large.bin'
    chunk = bytes(range(256)) * 4096
    digest = hashlib.sha256()
    with large.open('wb') as stream:
        for _ in range(96):
            stream.write(chunk)
            digest.update(chunk)
    app.workspace('Transfer files')
    page.get_by_role('button', name='Pause queue', exact=True).click()
    remote_pane = page.locator('.remote-slot:visible .file-pane')
    released = drop(page, remote_pane, bulk)
    job = page.locator('.queue-job').filter(has_text=bulk.name)
    expect(job.locator('.job-status')).to_have_text('Queued')
    queued = time.perf_counter() - released
    # Resuming must read the original path, including changes since the drop.
    marker.write_bytes(b'changed after drop, before resume')
    target = peer.root / bulk.name
    assert not target.exists()
    resumed = time.perf_counter()
    page.get_by_role('button', name='Resume queue', exact=True).click()
    eventually(lambda: (target / marker.name).read_bytes() == marker.read_bytes(), timeout=90)
    first = time.perf_counter() - resumed
    expect(job.locator('.job-status')).to_have_text('Completed', timeout=180000)
    with (target / large.name).open('rb') as stream:
        assert hashlib.file_digest(stream, 'sha256').digest() == digest.digest()
    assert {p.name for p in target.iterdir()} == {p.name for p in bulk.iterdir()}
    print(f'96 MiB and 128 empty directories: queued in {queued:.2f}s; '
          f'first file verified {first:.2f}s after resume; SHA-256 matched.', flush=True)

    small = local / 'small files'
    small.mkdir()
    for group in range(40):
        folder = small / f'group-{group:02}'
        folder.mkdir()
        for index in range(30):
            (folder / f'{index:02}.txt').write_bytes(f'{group}/{index}'.encode() * 64)
    app.workspace('Desktop')
    # Close the Files window used by the overwrite scenario so the desktop receives the drop.
    page.locator('.desktop-window.app-files:visible .window-minimize').click()
    desktop = page.locator('.desktop-canvas:visible')
    released = drop(page, desktop, small)
    target = peer.root / 'home/arcnix/Desktop' / small.name
    eventually(lambda: (target / 'group-00/00.txt').is_file(), timeout=90)
    first = time.perf_counter() - released
    page.locator('.workspace-header .desktop-transfers').get_by_role('button', name=re.compile('^Upload details')).click()
    job = page.get_by_role('dialog', name='Upload details').locator('.queue-job').filter(has_text=small.name)
    expect(job.locator('.job-status')).to_have_text('Completed', timeout=300000)
    elapsed = time.perf_counter() - released
    expected = {p.relative_to(small): p.read_bytes() for p in small.rglob('*.txt')}
    assert {p.relative_to(target): p.read_bytes() for p in target.rglob('*.txt')} == expected
    assert page.evaluate('window.uploadReads') == 0
    print(f'{len(expected)} small files: first file verified {first:.2f}s after drop; '
          f'completed in {elapsed:.2f}s; every path and byte matched.', flush=True)


def main():
    out = ROOT / 'artifacts/folder-drop' / f'run-{time.time_ns()}'
    local = out / 'local'
    tree = local / '目录'
    nested = tree / 'nested'
    (nested / 'empty').mkdir(parents=True)
    (nested / 'same.txt').write_bytes(b'incoming')
    (tree / 'same.txt').write_bytes(b'top level')
    # Include more entries than a browser directory reader returns in one batch.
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
            expect(conflict).to_contain_text(str(nested / 'same.txt'))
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
            page.get_by_role('dialog', name='Upload details').get_by_role('button', name='Close dialog', exact=True).click()
            verify_direct_uploads(app, peer, local)
            assert not errors, errors
    print('External folder drops, merge, skip, overwrite and both type conflicts passed.')


if __name__ == '__main__':
    main()
