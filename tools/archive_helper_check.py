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
            if kind == 'file':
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
        }
        refused = {
            'dotdot.tar.gz': ([('../evil', 'file', b'x')], 'Unsafe archive entry'),
            'absolute.tar.gz': ([('/etc/evil', 'file', b'x')], 'Unsafe archive entry'),
            'link-out.tar.gz': ([('d/l', 'link', '../../etc')], 'points outside'),
            'link-parent.tar.gz': ([('l', 'link', '.'), ('l/x', 'file', b'x')], 'used as a folder'),
            'hard-link.tar.gz': ([('a', 'file', b'x'), ('b', 'hard', 'a')], 'hard link'),
            'duplicate.tar.gz': ([('a', 'file', b'x'), ('./a', 'file', b'y')], 'appears twice'),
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
        extracted = sorted(n for n in os.listdir(cases) if not n.endswith(('.tar.gz', '.zip')))
        expect(extracted == ['multi', 'pkg'], f'unexpected entries: {extracted}')
        expect(not (root / 'evil').exists() and not (root.parent / 'x').exists(), 'escaped write')
    print('archive helper checks passed')


if __name__ == '__main__':
    main()
