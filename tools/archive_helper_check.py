"""Checks the server-side archive helper without SSH.

Runs crates/arcnix-core/src/connection/remote_file_admin.py in user mode, the
way Arcnix does over SSH, on a temporary folder: ZIP and tar.gz round trips,
free names, and refusal of unsafe archives.

Run: python3 tools/archive_helper_check.py
"""
import hashlib
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import types
import zipfile
from pathlib import Path

CONNECTION = Path(__file__).resolve().parents[1] / 'crates/arcnix-core/src/connection'
HELPER = CONNECTION / 'remote_file_admin.py'
ARCHIVE = (CONNECTION / 'remote_archive.py').read_text(encoding='utf-8')


def call(root, action, targets):
    data = json.dumps({'operation': 'manage', 'action': action, 'targets': targets,
                       'archive': ARCHIVE}).encode()
    request = root / '.request'
    fd = os.open(request, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, 'wb') as output:
        output.write(data)
    try:
        result = subprocess.run([sys.executable, '-I', str(HELPER), '--user', str(request),
                                 hashlib.sha256(data).hexdigest()],
                                capture_output=True, text=True, timeout=60)
    finally:
        request.unlink()
    return result.returncode, result.stderr.strip()


def target(path):
    info = path.lstat()
    return {'path': str(path), 'directory': path.is_dir(), 'symlink': False,
            'size': info.st_size, 'modified': int(info.st_mtime)}


def tar_gz(path, members):
    with tarfile.open(path, 'w:gz') as archive:
        for name, kind, value in members:
            entry = tarfile.TarInfo(name)
            if kind == 'dir':
                entry.type = tarfile.DIRTYPE
                archive.addfile(entry)
            elif kind == 'file':
                entry.size = len(value)
                archive.addfile(entry, io.BytesIO(value))
            else:
                entry.type = tarfile.SYMTYPE if kind == 'link' else tarfile.LNKTYPE
                entry.linkname = value
                archive.addfile(entry)


def expect(condition, message):
    if not condition:
        raise SystemExit(f'FAIL: {message}')


def main():
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder).resolve()
        project = root / 'project'
        (project / 'sub').mkdir(parents=True)
        (project / 'a.txt').write_text('hello\n')
        (project / 'sub' / 'run.sh').write_text('#!/bin/sh\n')
        (project / 'sub' / 'run.sh').chmod(0o755)
        out = root / 'out'
        out.mkdir()
        for kind in ('compress', 'compress_tar_gz'):
            code, error = call(root, {'kind': kind, 'destination': str(out)}, [target(project)])
            expect(code == 0, f'{kind}: {error}')
        expect(sorted(os.listdir(out)) == ['project.tar.gz', 'project.zip'], 'archive names')
        for name in ('project.zip', 'project.tar.gz'):
            dest = root / ('x-' + name)
            dest.mkdir()
            for _ in range(2):
                code, error = call(root, {'kind': 'extract', 'destination': str(dest)},
                                   [target(out / name)])
                expect(code == 0, f'extract {name}: {error}')
            expect(sorted(os.listdir(dest)) == ['project', 'project (1)'], f'{name} free names')
            expect((dest / 'project' / 'a.txt').read_text() == 'hello\n', f'{name} content')
            expect((dest / 'project' / 'sub' / 'run.sh').stat().st_mode & 0o100, f'{name} mode')

        cases = root / 'cases'
        cases.mkdir()
        accepted = {
            'multi.tar.gz': [('one.txt', 'file', b'1'), ('two.txt', 'file', b'2')],
            'linked.tar.gz': [('pkg/bin/tool', 'file', b'#'), ('pkg/latest', 'link', 'bin/tool')],
            # `tar -C dir .` starts with a './' entry for the archive root.
            'dotted.tar.gz': [('./', 'dir', None), ('./dotted-a.txt', 'file', b'a'),
                              ('./dotted-b.txt', 'file', b'b')],
        }
        refused = {
            'dotdot.tar.gz': ([('../evil', 'file', b'x')], 'Unsafe archive entry'),
            'absolute.tar.gz': ([('/etc/evil', 'file', b'x')], 'Unsafe archive entry'),
            'link-out.tar.gz': ([('d/l', 'link', '../../etc')], 'points outside'),
            'link-parent.tar.gz': ([('l', 'link', '.'), ('l/x', 'file', b'x')], 'used as a folder'),
            'hard-link.tar.gz': ([('a', 'file', b'x'), ('b', 'hard', 'a')], 'hard link'),
            'duplicate.tar.gz': ([('a', 'file', b'x'), ('./a', 'file', b'y')], 'appears twice'),
            # Each link looks inside on its own; following l2 leads out.
            'link-chain.tar.gz': ([('a/b/l2', 'link', '../..'), ('l1', 'link', 'a/b/l2/../../etc'),
                                   ('x', 'file', b'x')], 'points outside'),
            # A single top folder is published as itself; a link may not leave it.
            'top-escape.tar.gz': ([('proj/readme', 'file', b'x'), ('proj/secret', 'link', '../.ssh')],
                                  'points outside'),
            'link-loop.tar.gz': ([('l1', 'link', 'l2/x'), ('l2', 'link', 'l1/x'), ('f', 'file', b'')],
                                 'loop'),
        }
        for name, members in accepted.items():
            tar_gz(cases / name, members)
            code, error = call(root, {'kind': 'extract', 'destination': str(cases)},
                               [target(cases / name)])
            expect(code == 0, f'{name}: {error}')
        for name, (members, reason) in refused.items():
            tar_gz(cases / name, members)
            code, error = call(root, {'kind': 'extract', 'destination': str(cases)},
                               [target(cases / name)])
            expect(code != 0 and reason in error, f'{name} was not refused: {error}')
        slip = cases / 'slip.zip'
        with zipfile.ZipFile(slip, 'w') as archive:
            archive.writestr('../../x', 'x')
        code, error = call(root, {'kind': 'extract', 'destination': str(cases)}, [target(slip)])
        expect(code != 0 and 'Unsafe archive entry' in error, f'zip slip was not refused: {error}')
        # Permission bits without a file type are a regular file.
        typeless = cases / 'typeless.zip'
        with zipfile.ZipFile(typeless, 'w') as archive:
            entry = zipfile.ZipInfo('typeless.txt')
            entry.external_attr = 0o644 << 16
            archive.writestr(entry, 'ok')
        code, error = call(root, {'kind': 'extract', 'destination': str(cases)}, [target(typeless)])
        expect(code == 0, f'typeless ZIP entry: {error}')
        # An unsupported compression method is a readable error, not a traceback.
        method = cases / 'method.zip'
        with zipfile.ZipFile(method, 'w') as archive:
            archive.writestr('m.txt', 'data')
        data = bytearray(method.read_bytes())
        for signature, offset in ((b'PK\x03\x04', 8), (b'PK\x01\x02', 10)):
            at = data.find(signature)
            data[at + offset:at + offset + 2] = (9).to_bytes(2, 'little')  # Deflate64
        method.write_bytes(bytes(data))
        code, error = call(root, {'kind': 'extract', 'destination': str(cases)}, [target(method)])
        expect(code != 0 and 'damaged or unsupported' in error and 'Traceback' not in error,
               f'unsupported method: {error}')
        extracted = sorted(n for n in os.listdir(cases) if not n.endswith(('.tar.gz', '.zip')))
        expect(extracted == ['dotted', 'multi', 'pkg', 'typeless.txt'], f'unexpected entries: {extracted}')
        expect(sorted(os.listdir(cases / 'dotted')) == ['dotted-a.txt', 'dotted-b.txt'], 'dotted')
        expect(not (root / 'evil').exists() and not (root.parent / 'x').exists(), 'escaped write')
        check_publish_without_renameat2(root)
    print('archive helper checks passed')


def check_publish_without_renameat2(root):
    """Folders publish under free names when libc has no no-replace rename."""
    import ctypes
    helper = {'__name__': 'arcnix_helper'}
    exec(compile(HELPER.read_text(encoding='utf-8'), str(HELPER), 'exec'), helper)
    dest = root / 'publish'
    dest.mkdir()
    (dest / 'proj').mkdir()
    original = ctypes.CDLL
    ctypes.CDLL = lambda *args, **kwargs: types.SimpleNamespace()
    try:
        for expected in ('proj (1)', 'proj (2)'):
            work = root / 'work'
            (work / 'candidate').mkdir(parents=True)
            (work / 'candidate' / 'file').write_text(expected)
            work_fd, dest_fd = os.open(work, os.O_RDONLY), os.open(dest, os.O_RDONLY)
            try:
                helper['publish'](work_fd, dest_fd, 'proj', '', '')
            finally:
                os.close(work_fd)
                os.close(dest_fd)
            expect((dest / expected / 'file').read_text() == expected, f'publish {expected}')
            work.rmdir()
    finally:
        ctypes.CDLL = original


if __name__ == '__main__':
    main()
